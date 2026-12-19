use std::collections::BTreeSet;
use std::sync::OnceLock;

use ab_glyph::{FontRef, PxScale};
use image::{Rgb, RgbImage, Rgba, RgbaImage};
use imageproc::drawing::{
    draw_filled_circle_mut, draw_filled_rect_mut, draw_hollow_rect_mut, draw_text_mut, text_size,
};
use imageproc::rect::Rect;

use crate::csv_data::format_duration;
use crate::layout::{arrange, Area, Element, Layout};
use crate::lookup::choose_sample_index;
use crate::model::{field_raw_value, format_field_value, value_for_field, DiveSample, Field};
use crate::units::UnitSystem;
use crate::yuv::{ColorRange, Yuv420Frame, NEUTRAL_CHROMA};

const FONT_BYTES: &[u8] = include_bytes!("../assets/fonts/DejaVuSans.ttf");

static FONT: OnceLock<FontRef<'static>> = OnceLock::new();

/// Parses the bundled font once and caches it -- `draw_overlay`/`draw_depth_graph`
/// call this every frame, and re-parsing the same static bytes on every call
/// was pure repeated work.
pub fn font() -> &'static FontRef<'static> {
    FONT.get_or_init(|| FontRef::try_from_slice(FONT_BYTES).expect("bundled DejaVuSans.ttf must be a valid font"))
}

/// Builds the display lines for the info box at `dive_sec`: the elapsed dive
/// time (if requested) plus, for every other requested field, either the
/// latest known value (carried forward) or a value linearly interpolated
/// between the nearest bracketing samples (if `interpolate` is set),
/// falling back to "No data" if nothing is available yet. Centralizing this
/// (the original duplicated it between the CLI's frame loop and the GUI's
/// preview code) keeps CLI/GUI rendering identical.
pub fn build_overlay_lines(
    fields: &[Field],
    samples: &[DiveSample],
    times: &[f64],
    dive_sec: f64,
    interpolate: bool,
    units: UnitSystem,
) -> Vec<String> {
    let mut lines = Vec::new();
    if fields.contains(&Field::Time) {
        lines.push(dive_time_line(dive_sec));
    }

    if let Some(idx) = choose_sample_index(times, dive_sec) {
        for &field in fields {
            if field == Field::Time {
                continue;
            }
            let value = match field {
                Field::MaxDepth => max_depth_so_far(samples, times, dive_sec, idx, interpolate)
                    .and_then(|depth| format_field_value(field, depth, units)),
                Field::MeanDepth => mean_depth_so_far(samples, times, dive_sec)
                    .and_then(|depth| format_field_value(field, depth, units)),
                Field::Rate => {
                    ascent_rate(samples, times, dive_sec).and_then(|rate| format_field_value(field, rate, units))
                }
                // Nothing to interpolate between two gases or stops.
                Field::Deco | Field::Gas => last_known_value(&samples[..=idx], field, units),
                _ if interpolate => interpolated_value(samples, times, dive_sec, idx, field, units),
                _ => last_known_value(&samples[..=idx], field, units),
            };
            if let Some(value) = value {
                lines.push(value);
            }
        }
    }

    if lines.is_empty() {
        lines.push("No data".to_string());
    }
    lines
}

/// The deepest point up to sample `idx`. When the depth is interpolated, the
/// way to the next sample counts too, or it would show more than the maximum.
fn max_depth_so_far(
    samples: &[DiveSample],
    times: &[f64],
    dive_sec: f64,
    idx: usize,
    interpolate: bool,
) -> Option<f64> {
    let now = interpolate.then(|| depth_on_curve(samples, times, dive_sec)).flatten();
    let logged = samples[..=idx].iter().filter_map(|sample| sample.depth_m);
    logged.chain(now).reduce(f64::max)
}

/// The average depth from the first sample on. Weighted by time, as samples
/// needn't be evenly spaced.
fn mean_depth_so_far(samples: &[DiveSample], times: &[f64], dive_sec: f64) -> Option<f64> {
    let split = times.partition_point(|&t| t <= dive_sec);
    let logged = samples[..split]
        .iter()
        .filter_map(|s| Some((s.elapsed_sec, s.depth_m?)));
    let now = depth_on_curve(samples, times, dive_sec).map(|depth| (dive_sec, depth));
    let mut points = logged.chain(now);
    let first = points.next()?;
    let (mut last, mut area) = (first, 0.0);
    for point in points {
        area += (point.0 - last.0) * (point.1 + last.1) / 2.0;
        last = point;
    }
    let duration = last.0 - first.0;
    Some(if duration > 0.0 { area / duration } else { first.1 })
}

/// Every text the info box can show during the dive, with all digits as 0:
/// they are equally wide, which leaves a handful of texts to measure.
fn possible_lines(fields: &[Field], samples: &[DiveSample], times: &[f64], units: UnitSystem) -> BTreeSet<String> {
    let mut lines = BTreeSet::new();
    let mut add = |line: Option<String>| {
        lines.extend(line.map(|line| line.replace(|c: char| c.is_ascii_digit(), "0")));
    };
    for sample in samples {
        for &field in fields {
            match field {
                Field::Time => add(Some(dive_time_line(sample.elapsed_sec))),
                // Neither gets deeper than the samples.
                Field::MaxDepth | Field::MeanDepth => {
                    add(sample.depth_m.and_then(|depth| format_field_value(field, depth, units)));
                }
                // Fastest when one end of the averaged time is at a sample.
                Field::Rate => {
                    for sec in [-RATE_EACH_WAY_SEC, 0.0, RATE_EACH_WAY_SEC].map(|by| sample.elapsed_sec + by) {
                        add(ascent_rate(samples, times, sec).and_then(|rate| format_field_value(field, rate, units)));
                    }
                }
                _ => add(value_for_field(sample, field, units)),
            }
        }
    }
    lines
}

fn dive_time_line(dive_sec: f64) -> String {
    format!("Dive time: {}", format_duration(dive_sec))
}

const RATE_EACH_WAY_SEC: f64 = 10.0;

/// The ascent rate in m/min, averaged over the seconds around `dive_sec`:
/// depth is logged in steps of 0.1 m, so from one sample to the next it jumps.
fn ascent_rate(samples: &[DiveSample], times: &[f64], dive_sec: f64) -> Option<f64> {
    let with_depth = |sample: &&DiveSample| sample.depth_m.is_some();
    let first = samples.iter().find(with_depth)?.elapsed_sec;
    let last = samples.iter().rev().find(with_depth)?.elapsed_sec;
    if !(first..=last).contains(&dive_sec) {
        return None;
    }
    let from = (dive_sec - RATE_EACH_WAY_SEC).max(first);
    let to = (dive_sec + RATE_EACH_WAY_SEC).min(last);
    let risen = depth_on_curve(samples, times, from)? - depth_on_curve(samples, times, to)?;
    (to > from).then(|| risen / (to - from) * 60.0)
}

/// Fields like temperature aren't logged every sample, so walk backward from
/// the current sample to the most recent one that actually has this field.
fn last_known_value(samples_up_to_now: &[DiveSample], field: Field, units: UnitSystem) -> Option<String> {
    samples_up_to_now
        .iter()
        .rev()
        .find_map(|sample| value_for_field(sample, field, units))
}

/// Interpolates `field` at `dive_sec` between the nearest samples at-or-before
/// and after `idx` that actually carry this field (skipping over sparse gaps
/// the same way `last_known_value` does), using a cubic Hermite spline so the
/// curve isn't kinked at each sample like linear interpolation. Never
/// extrapolates: before the first logged value there's nothing to show, and
/// after the last one this carries it forward, same as the non-interpolated
/// path.
fn interpolated_value(
    samples: &[DiveSample],
    times: &[f64],
    dive_sec: f64,
    idx: usize,
    field: Field,
    units: UnitSystem,
) -> Option<String> {
    let before_idx = (0..=idx)
        .rev()
        .find(|&j| field_raw_value(&samples[j], field).is_some())?;
    let before = (times[before_idx], field_raw_value(&samples[before_idx], field).unwrap());
    let after_idx = (idx + 1..times.len()).find(|&j| field_raw_value(&samples[j], field).is_some());

    let value = match after_idx {
        Some(after_idx) if times[after_idx] > before.0 => {
            let after = (times[after_idx], field_raw_value(&samples[after_idx], field).unwrap());
            let prev = (0..before_idx)
                .rev()
                .find_map(|j| field_raw_value(&samples[j], field).map(|v| (times[j], v)));
            let next =
                (after_idx + 1..times.len()).find_map(|j| field_raw_value(&samples[j], field).map(|v| (times[j], v)));
            cubic_hermite(dive_sec, prev, before, after, next)
        }
        _ => before.1,
    };
    format_field_value(field, value, units)
}

/// Cubic Hermite interpolation between `p0` and `p1` at time `t`, with
/// tangents estimated Catmull-Rom style from each endpoint's other neighbor
/// (`prev`/`next`) over the *actual* elapsed time to that neighbor -- this
/// keeps tangents sane when samples are irregularly spaced, unlike a
/// standard uniform-spacing Catmull-Rom spline. Falls back to the `p0`-`p1`
/// secant slope at whichever end has no neighbor (start/end of the series
/// for this field), which degrades to plain linear interpolation there.
fn cubic_hermite(t: f64, prev: Option<(f64, f64)>, p0: (f64, f64), p1: (f64, f64), next: Option<(f64, f64)>) -> f64 {
    let (t0, v0) = p0;
    let (t1, v1) = p1;
    let dt = t1 - t0;
    let secant = (v1 - v0) / dt;

    let m0 = match prev {
        Some((tp, vp)) if t1 > tp => (v1 - vp) / (t1 - tp),
        _ => secant,
    };
    let m1 = match next {
        Some((tn, vn)) if tn > t0 => (vn - v0) / (tn - t0),
        _ => secant,
    };

    let s = (t - t0) / dt;
    let s2 = s * s;
    let s3 = s2 * s;
    let h00 = 2.0 * s3 - 3.0 * s2 + 1.0;
    let h10 = s3 - 2.0 * s2 + s;
    let h01 = -2.0 * s3 + 3.0 * s2;
    let h11 = s3 - s2;

    h00 * v0 + h10 * dt * m0 + h01 * v1 + h11 * dt * m1
}

/// Caches the rendered info-box tile (translucent background + text) across
/// frames, keyed on the exact lines shown. Given 1-10s dive-computer logging
/// intervals, the same lines are typically shown for many consecutive
/// frames, so re-rendering only on an actual content change turns most
/// frames' overlay cost into a cheap alpha-composite instead of glyph
/// rasterization.
#[derive(Default)]
pub struct OverlayCache {
    tile: Option<CachedTile>,
    graph: Option<CachedGraph>,
    /// Counts renderings, so that a frontend showing the tiles itself knows
    /// which ones are new.
    renderings: u64,
    info_width: Option<InfoWidth>,
}

/// What the info box has to have room for, and what that was worked out from.
struct InfoWidth {
    fields: Vec<Field>,
    samples: Vec<DiveSample>,
    units: UnitSystem,
    lines: BTreeSet<String>,
}

struct CachedTile {
    lines: Vec<String>,
    /// Part of the key, as a tile rendered for one frame size must not be
    /// reused at another. Where the tile goes isn't: moving it changes nothing
    /// about the picture in it.
    metrics: OverlayMetrics,
    rendering: u64,
    image: RgbaImage,
    /// The same tile converted for planar 4:2:0 compositing, built on first
    /// use and kept for as long as `image` is. This is what makes the YUV
    /// path cheap: the text changes about once a second, so the conversion
    /// is amortized over every frame in between and the per-frame cost is a
    /// pure blend. Tagged with the range it was built for, so a job on
    /// full-range footage can never reuse a limited-range conversion.
    yuv: Option<(ColorRange, YuvTile)>,
}

/// The depth graph's counterpart to `CachedTile`. It is keyed on a whole
/// `GraphPlan` rather than on the info box's line strings because the graph
/// has no equally cheap stand-in: its picture depends on every plotted point.
struct CachedGraph {
    plan: GraphPlan,
    rendering: u64,
    image: RgbaImage,
    /// Built on first use and kept as long as `image` is, tagged with the
    /// range it was built for -- exactly as `CachedTile::yuv` is.
    yuv: Option<(ColorRange, YuvTile)>,
}
impl OverlayCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Makes the info box wide enough for everything it shows during this
    /// dive, so that it doesn't change size with the text. Cheap to call again
    /// with the same dive. Without it, the box fits its current text.
    pub fn fix_info_width(&mut self, fields: &[Field], samples: &[DiveSample], times: &[f64], units: UnitSystem) {
        let known = self.info_width.as_ref();
        if known.is_some_and(|w| w.units == units && w.fields == fields && w.samples == samples) {
            return;
        }
        self.info_width = Some(InfoWidth {
            fields: fields.to_vec(),
            samples: samples.to_vec(),
            units,
            lines: possible_lines(fields, samples, times, units),
        });
        self.tile = None;
    }
}

/// Line height in pixels: 4.5% of the frame height, floored so a very small
/// frame still gets legible text. Every other overlay size is pinned to this
/// one, so it doubles as the frame-relative scale factor (see
/// `OverlayMetrics`).
fn line_height_for(height: u32) -> i32 {
    ((height as f64 * 0.045) as i32).max(MIN_LINE_HEIGHT)
}

const MIN_LINE_HEIGHT: i32 = 24;
/// What `line_height_for` returns at 1080p (1080 * 0.045, truncated), where
/// the overlay's sizes were originally hand-tuned.
const REFERENCE_LINE_HEIGHT: f32 = 48.0;

fn background_alpha(element: &Element) -> u8 {
    (element.opacity.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Frame-relative sizing for the info box.
///
/// The overlay's proportions were hand-tuned at roughly 1080p, but only the
/// line height was ever expressed as a fraction of the frame -- the font and
/// padding were hard-coded pixel counts. On 5.3K footage the box therefore
/// grew to 134px per line while the glyphs stayed 22px: far too small to
/// read, and mushy once a player scales the picture back down. Deriving
/// every size from one factor keeps the overlay the same fraction of the
/// picture at any resolution, and by construction leaves the 1080p rendering
/// byte-identical to what it was.
#[derive(Clone, Copy, PartialEq)]
struct OverlayMetrics {
    line_height: i32,
    font: PxScale,
    padding: i32,
    background_alpha: u8,
}

impl OverlayMetrics {
    fn for_frame(height: u32, element: &Element) -> Self {
        let line_height = line_height_for(height);
        let scale = line_height as f32 / REFERENCE_LINE_HEIGHT;
        // What the user asked for comes on top, so it may go below the floors.
        let chosen = element.scale as f32;
        Self {
            line_height: (line_height as f32 * chosen).round() as i32,
            // Floored for the same reason as the line height: below roughly
            // 800px tall, strict proportionality would shrink the text past
            // readable, so legibility wins over exact scaling there.
            font: PxScale::from((22.0 * scale).max(16.0) * chosen),
            padding: ((14.0 * scale).max(6.0) * chosen).round() as i32,
            background_alpha: background_alpha(element),
        }
    }
}

/// Renders `lines` into a standalone RGBA tile: a translucent background
/// (alpha baked in) with opaque text drawn on top. The tile carries its own
/// alpha channel so it can be composited onto any frame later without
/// redoing font/text work.
fn render_tile(lines: &[String], room_for: &BTreeSet<String>, metrics: &OverlayMetrics, rendering: u64) -> CachedTile {
    let padding = metrics.padding;
    let scale = metrics.font;
    let font = font();

    let box_w = lines
        .iter()
        .chain(room_for)
        .map(|line| text_size(scale, font, line).0 as i32)
        .max()
        .unwrap_or(0)
        + padding * 2;
    let box_h = metrics.line_height * lines.len() as i32 + padding;

    let background = Rgba([20, 20, 20, metrics.background_alpha]);
    let mut tile = RgbaImage::from_pixel(box_w.max(1) as u32, box_h.max(1) as u32, background);

    let mut text_y = padding / 2;
    for line in lines {
        draw_text_mut(
            &mut tile,
            Rgba([230, 245, 255, 255]),
            padding,
            text_y,
            scale,
            font,
            line,
        );
        text_y += metrics.line_height;
    }

    CachedTile {
        lines: lines.to_vec(),
        metrics: *metrics,
        rendering,
        image: tile,
        yuv: None,
    }
}

/// Alpha-composites `tile` (its own per-pixel alpha) onto `img` at `(x, y)`,
/// clipped to image bounds -- the per-frame counterpart to `render_tile`,
/// doing only the blend math with no font/text work.
///
/// Every overlay element -- the info box and the depth graph alike -- reaches
/// the frame through this and `composite_tile_yuv`, which is what lets one set
/// of drawing code serve both a packed-RGB frame (the GUI preview) and the
/// planar YUV frames the pipeline moves between its ffmpeg subprocesses: only
/// the two composites know anything about pixel layout.
fn composite_tile(img: &mut RgbImage, tile: &RgbaImage, x: i32, y: i32) {
    let (img_w, img_h) = img.dimensions();
    let (tile_w, tile_h) = tile.dimensions();
    let x0 = x.max(0) as u32;
    let y0 = y.max(0) as u32;
    let x1 = (x.saturating_add(tile_w as i32).max(0) as u32).min(img_w);
    let y1 = (y.saturating_add(tile_h as i32).max(0) as u32).min(img_h);

    for py in y0..y1 {
        for px in x0..x1 {
            let tile_px = tile.get_pixel((px as i32 - x) as u32, (py as i32 - y) as u32).0;
            let alpha = tile_px[3] as f32 / 255.0;
            if alpha <= 0.0 {
                continue;
            }
            let orig = img.get_pixel(px, py).0;
            let mut blended = [0u8; 3];
            for c in 0..3 {
                let v = alpha * tile_px[c] as f32 + (1.0 - alpha) * orig[c] as f32;
                blended[c] = v.round().clamp(0.0, 255.0) as u8;
            }
            img.put_pixel(px, py, Rgb(blended));
        }
    }
}

/// How the overlay looks, whatever it shows.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Look {
    pub units: UnitSystem,
    pub layout: Layout,
}

/// How much of the dive the depth graph shows, and how it marks "now".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GraphStyle {
    /// The profile up to the current moment, growing as the dive goes on.
    #[default]
    SoFar,
    /// The whole dive's profile, with a dot on the curve.
    Dot,
    /// The whole dive's profile, with a vertical line through it.
    Playhead,
}

/// Every style, in menu order.
pub const GRAPH_STYLES: [GraphStyle; 3] = [GraphStyle::SoFar, GraphStyle::Dot, GraphStyle::Playhead];

impl GraphStyle {
    /// Returns `None` for unrecognized names so callers can report a typo.
    pub fn parse(s: &str) -> Option<GraphStyle> {
        GRAPH_STYLES
            .into_iter()
            .find(|style| style.as_str().eq_ignore_ascii_case(s.trim()))
    }

    /// The name `parse` takes.
    pub fn as_str(self) -> &'static str {
        match self {
            GraphStyle::SoFar => "so-far",
            GraphStyle::Dot => "dot",
            GraphStyle::Playhead => "playhead",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            GraphStyle::SoFar => "Dive so far",
            GraphStyle::Dot => "Whole dive, dot",
            GraphStyle::Playhead => "Whole dive, playhead",
        }
    }
}

/// Frame-relative sizing for the depth graph, on the same factor as
/// `OverlayMetrics` -- its axis labels were a hard-coded 14px and its strokes
/// a single pixel, which is invisible on a 5K frame.
#[derive(PartialEq)]
struct GraphMetrics {
    background_alpha: u8,
    font: PxScale,
    inset: i32,
    stroke: i32,
    dot_radius: i32,
}

impl GraphMetrics {
    fn for_frame(height: u32, element: &Element) -> Self {
        let scale = line_height_for(height) as f32 / REFERENCE_LINE_HEIGHT;
        let chosen = element.scale as f32;
        Self {
            background_alpha: background_alpha(element),
            font: PxScale::from((14.0 * scale).max(11.0) * chosen),
            inset: ((4.0 * scale).max(2.0) * chosen).round() as i32,
            stroke: ((scale * chosen).round() as i32).max(1),
            dot_radius: ((5.0 * scale).max(3.0) * chosen).round().max(3.0) as i32,
        }
    }
}

/// Draws the depth curve with smooth edges, equally wide in every direction.
///
/// Each pixel keeps the highest coverage any segment gives it and is blended
/// once at the end, so the joints between segments don't come out heavier.
fn draw_curve(img: &mut RgbaImage, points: &[(i32, i32)], grey: u8, width: f32) {
    let (img_w, img_h) = (img.width() as i32, img.height() as i32);
    let reach = (width / 2.0 + 1.0).ceil() as i32;
    let mut coverage = vec![0.0f32; (img_w * img_h) as usize];
    for pair in points.windows(2) {
        let ((ax, ay), (bx, by)) = (pair[0], pair[1]);
        let (dx, dy) = ((bx - ax) as f32, (by - ay) as f32);
        let length_sq = (dx * dx + dy * dy).max(f32::EPSILON);
        for y in (ay.min(by) - reach).max(0)..=(ay.max(by) + reach).min(img_h - 1) {
            for x in (ax.min(bx) - reach).max(0)..=(ax.max(bx) + reach).min(img_w - 1) {
                let (px, py) = ((x - ax) as f32, (y - ay) as f32);
                let along = ((px * dx + py * dy) / length_sq).clamp(0.0, 1.0);
                let distance = (px - along * dx).hypot(py - along * dy);
                let covered = (width / 2.0 + 0.5 - distance).clamp(0.0, 1.0);
                let slot = &mut coverage[(y * img_w + x) as usize];
                *slot = slot.max(covered);
            }
        }
    }
    for (pixel, covered) in img.pixels_mut().zip(coverage).filter(|(_, covered)| *covered > 0.0) {
        let below = f32::from(pixel[3]) / 255.0 * (1.0 - covered);
        let alpha = covered + below;
        for channel in &mut pixel.0[..3] {
            *channel = ((f32::from(grey) * covered + f32::from(*channel) * below) / alpha).round() as u8;
        }
        pixel[3] = (alpha * 255.0).round() as u8;
    }
}

/// The graph's border: nested one-pixel rectangles, inset one
/// step at a time, so it stays visible as the frame grows.
fn draw_thick_hollow_rect(img: &mut RgbaImage, x: i32, y: i32, w: u32, h: u32, color: Rgba<u8>, thickness: i32) {
    for i in 0..thickness {
        let inset = i as u32;
        if w <= inset * 2 || h <= inset * 2 {
            break;
        }
        let rect = Rect::at(x + i, y + i).of_size(w - inset * 2, h - inset * 2);
        draw_hollow_rect_mut(img, rect, color);
    }
}

/// An RGBA tile converted once into the planes and resolutions a 4:2:0
/// composite needs, so the per-frame blend does no colour math at all.
///
/// The info box's tile only re-renders when its text changes -- roughly once
/// a second -- so this conversion is amortized across every frame in between,
/// which is what keeps the drawing stage at a few percent of the runtime.
pub(crate) struct YuvTile {
    width: u32,
    height: u32,
    /// Luma and coverage at full resolution, one entry per tile pixel.
    luma: Vec<u8>,
    alpha: Vec<u8>,
    chroma_w: u32,
    chroma_h: u32,
    /// Chroma and *mean* coverage per 2x2 luma block. The mean matters: a
    /// block half covered by the tile's edge must blend the frame's colour
    /// halfway, or the overlay gets a hard chroma fringe its luma does not have.
    u: Vec<u8>,
    v: Vec<u8>,
    chroma_alpha: Vec<u8>,
}

/// BT.709 luma weights. Only the faint blue tint of the info box's text is
/// chromatic at all -- every other colour in the overlay is a neutral grey,
/// for which every matrix agrees -- so picking 709 here (correct for the HD
/// and UHD footage this tool targets) can at worst shift that one tint
/// imperceptibly on SD sources.
const KR: f32 = 0.2126;
const KG: f32 = 0.7152;
const KB: f32 = 0.0722;

impl YuvTile {
    pub(crate) fn from_rgba(tile: &RgbaImage, range: ColorRange) -> Self {
        let (width, height) = tile.dimensions();
        let (chroma_w, chroma_h) = (width.div_ceil(2), height.div_ceil(2));

        let mut luma = vec![0u8; (width * height) as usize];
        let mut alpha = vec![0u8; (width * height) as usize];
        let mut u = vec![NEUTRAL_CHROMA; (chroma_w * chroma_h) as usize];
        let mut v = vec![NEUTRAL_CHROMA; (chroma_w * chroma_h) as usize];
        let mut chroma_alpha = vec![0u8; (chroma_w * chroma_h) as usize];

        for py in 0..height {
            for px in 0..width {
                let rgba = tile.get_pixel(px, py).0;
                let idx = (py * width + px) as usize;
                luma[idx] = rgb_to_luma(rgba[0], rgba[1], rgba[2], range);
                alpha[idx] = rgba[3];
            }
        }

        // Average each 2x2 block into one chroma sample, weighting colour by
        // coverage so fully transparent pixels contribute no colour.
        for cy in 0..chroma_h {
            for cx in 0..chroma_w {
                let mut sum_u = 0.0f32;
                let mut sum_v = 0.0f32;
                let mut sum_a = 0.0f32;
                let mut count = 0.0f32;
                for dy in 0..2 {
                    for dx in 0..2 {
                        let (px, py) = (cx * 2 + dx, cy * 2 + dy);
                        if px >= width || py >= height {
                            continue;
                        }
                        let rgba = tile.get_pixel(px, py).0;
                        let a = rgba[3] as f32 / 255.0;
                        let (cu, cv) = rgb_to_chroma(rgba[0], rgba[1], rgba[2], range);
                        sum_u += cu * a;
                        sum_v += cv * a;
                        sum_a += a;
                        count += 1.0;
                    }
                }
                let idx = (cy * chroma_w + cx) as usize;
                if sum_a > 0.0 {
                    u[idx] = (sum_u / sum_a).round().clamp(0.0, 255.0) as u8;
                    v[idx] = (sum_v / sum_a).round().clamp(0.0, 255.0) as u8;
                }
                if count > 0.0 {
                    chroma_alpha[idx] = ((sum_a / count) * 255.0).round().clamp(0.0, 255.0) as u8;
                }
            }
        }

        Self {
            width,
            height,
            luma,
            alpha,
            chroma_w,
            chroma_h,
            u,
            v,
            chroma_alpha,
        }
    }
}

/// Converts an sRGB triple to a luma sample in `range`.
fn rgb_to_luma(r: u8, g: u8, b: u8, range: ColorRange) -> u8 {
    let y = KR * r as f32 + KG * g as f32 + KB * b as f32;
    range.luma_for_grey(y.round().clamp(0.0, 255.0) as u8)
}

/// Converts an sRGB triple to `(U, V)` chroma samples centred on
/// `NEUTRAL_CHROMA`. A neutral input returns exactly neutral chroma in both
/// ranges, which is what keeps the grey palette matrix-independent.
fn rgb_to_chroma(r: u8, g: u8, b: u8, range: ColorRange) -> (f32, f32) {
    let (r, g, b) = (r as f32, g as f32, b as f32);
    let y = KR * r + KG * g + KB * b;
    // Chroma excursion: full range uses all 256 codes, limited uses 224.
    let span = match range {
        ColorRange::Full => 255.0,
        ColorRange::Limited => 224.0,
    };
    let u = (b - y) / (2.0 * (1.0 - KB)) * (span / 255.0) + NEUTRAL_CHROMA as f32;
    let v = (r - y) / (2.0 * (1.0 - KR)) * (span / 255.0) + NEUTRAL_CHROMA as f32;
    (u, v)
}

/// Alpha-composites a pre-converted tile into a planar 4:2:0 frame.
///
/// The luma pass is an ordinary per-pixel blend over the full-resolution Y
/// plane; the chroma pass walks the half-resolution grid once, blending U and
/// V together. Both are clipped to the frame, and pixels the tile does not
/// cover are never read or written -- untouched picture stays bit-exact,
/// which the old `yuv420p -> rgb24 -> yuv420p` round-trip could not promise.
pub(crate) fn composite_tile_yuv(frame: &mut Yuv420Frame, tile: &YuvTile, x: i32, y: i32) {
    let (frame_w, frame_h) = (frame.width(), frame.height());
    let (chroma_frame_w, chroma_frame_h) = frame.chroma_dimensions();

    // --- luma ---
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + tile.width as i32).min(frame_w as i32);
    let y1 = (y + tile.height as i32).min(frame_h as i32);
    if x1 > x0 && y1 > y0 {
        let plane = frame.y_plane_mut();
        for py in y0..y1 {
            for px in x0..x1 {
                let t_idx = ((py - y) as u32 * tile.width + (px - x) as u32) as usize;
                let alpha = tile.alpha[t_idx];
                if alpha == 0 {
                    continue;
                }
                let f_idx = py as usize * frame_w as usize + px as usize;
                plane[f_idx] = blend_u8(tile.luma[t_idx], plane[f_idx], alpha);
            }
        }
    }

    // --- chroma, at half resolution on both axes ---
    // `x` and `y` are even (see `layout::align_to_chroma_grid`), so the tile's own
    // 2x2 blocks line up exactly with the frame's chroma grid and the mapping
    // is a plain halving of the offset.
    let cx_off = x / 2;
    let cy_off = y / 2;
    let cx0 = cx_off.max(0);
    let cy0 = cy_off.max(0);
    let cx1 = (cx_off + tile.chroma_w as i32).min(chroma_frame_w as i32);
    let cy1 = (cy_off + tile.chroma_h as i32).min(chroma_frame_h as i32);
    if cx1 <= cx0 || cy1 <= cy0 {
        return;
    }
    let (u_plane, v_plane) = frame.chroma_planes_mut();
    for cy in cy0..cy1 {
        for cx in cx0..cx1 {
            let t_idx = ((cy - cy_off) as u32 * tile.chroma_w + (cx - cx_off) as u32) as usize;
            let alpha = tile.chroma_alpha[t_idx];
            if alpha == 0 {
                continue;
            }
            let f_idx = cy as usize * chroma_frame_w as usize + cx as usize;
            u_plane[f_idx] = blend_u8(tile.u[t_idx], u_plane[f_idx], alpha);
            v_plane[f_idx] = blend_u8(tile.v[t_idx], v_plane[f_idx], alpha);
        }
    }
}

/// `src` over `dst` at `alpha/255`, rounded. Kept in integer arithmetic: this
/// runs a few million times per frame.
fn blend_u8(src: u8, dst: u8, alpha: u8) -> u8 {
    let a = alpha as u32;
    (((src as u32 * a) + (dst as u32 * (255 - a)) + 127) / 255) as u8
}

/// Light grey for the depth curve, which used to be cyan (`[100, 220, 255]`).
///
/// The pipeline composites into 4:2:0 planes, where chroma is stored at half
/// resolution: a saturated line only a few pixels wide has its colour
/// averaged across 2x2 blocks, which makes it bleed and alias in a way the
/// old full-resolution RGB compositing hid. A neutral grey has no chroma to
/// subsample, so the curve stays exactly as crisp as its luma. Greys are also
/// identical under BT.601 and BT.709, so nothing here depends on correctly
/// detecting the footage's colour matrix.
const DEPTH_CURVE_GREY: u8 = 210;

/// Everything the graph's drawing step reads: the tile is a pure function of
/// this, which is what lets it double as the cache key. Unlike the info box --
/// whose text changes about once a second and can be compared as strings --
/// the graph's picture changes whenever a plotted point moves by a pixel, so
/// the key has to be the plotted geometry itself.
#[derive(PartialEq)]
struct GraphPlan {
    width: u32,
    height: u32,
    metrics: GraphMetrics,
    /// The polyline in tile-local pixels. Quantizing here rather than at draw
    /// time is what makes the key exact: two frames with the same plan
    /// rasterize identically because they rasterize from the same numbers.
    points: Vec<(i32, i32)>,
    marker: Option<GraphMarker>,
    min_label: String,
    max_label: String,
}

/// Where "now" is in a whole-dive graph, in tile-local pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
enum GraphMarker {
    Dot(i32, i32),
    Playhead(i32),
}

/// The depth at `sec` on the straight line between the logged depths around
/// it, which is how the curve is drawn. `None` outside of them.
fn depth_on_curve(samples: &[DiveSample], times: &[f64], sec: f64) -> Option<f64> {
    let split = times.partition_point(|&t| t <= sec);
    let logged = |s: &DiveSample| Some((s.elapsed_sec, s.depth_m?));
    let (t0, d0) = samples[..split].iter().rev().find_map(logged)?;
    if t0 == sec {
        return Some(d0);
    }
    let (t1, d1) = samples[split..].iter().find_map(logged)?;
    Some(d0 + (d1 - d0) * (sec - t0) / (t1 - t0))
}

/// Unrounded: where the graph goes depends on it.
fn graph_size(look: &Look, frame_w: u32, frame_h: u32) -> (f64, f64) {
    let scale = look.layout.graph.scale;
    (frame_w as f64 * 0.32 * scale, frame_h as f64 * 0.18 * scale)
}

/// Works out what the depth-profile graph should look like, or `None` when
/// there is nothing to plot.
///
/// With `GraphStyle::SoFar` the plot covers the dive up to `dive_sec` -- not
/// a trailing window, so the descent stays on screen for the entire dive and
/// the shape the viewer sees is the shape of the dive. The other styles plot
/// all of it, so that only the marker moves.
fn plan_graph(
    samples: &[DiveSample],
    times: &[f64],
    dive_sec: f64,
    style: GraphStyle,
    look: &Look,
    frame_w: u32,
    frame_h: u32,
) -> Option<GraphPlan> {
    if samples.is_empty() {
        return None;
    }

    let (graph_w, graph_h) = graph_size(look, frame_w, frame_h);
    let (graph_w, graph_h) = (graph_w as u32, graph_h as u32);
    if graph_w == 0 || graph_h == 0 {
        return None;
    }

    // A plot of the dive so far starts at elapsed zero
    // and its right edge is "now". The box is a fixed fraction of the frame,
    // so the seconds-per-pixel resolution drops as the dive gets longer --
    // that is the intent, a profile that grows rather than a window that
    // slides and loses the descent.
    //
    // The edge is snapped down to a whole second, the rate dive computers
    // actually log at and the rate the info box counts at, so the plot gains
    // its next second exactly when the displayed dive time does. It also
    // makes the plan stable within a second: without it the horizontal scale
    // creeps every frame and, across hundreds of points, a few always cross a
    // rounding boundary -- enough to miss the cache on nearly every frame
    // while changing nothing anyone can see.
    let now_sec = dive_sec.floor();
    let end_sec = match style {
        GraphStyle::SoFar => now_sec,
        GraphStyle::Dot | GraphStyle::Playhead => times.last().copied().unwrap_or(0.0),
    }
    .max(1.0);

    let end_idx = times.partition_point(|&t| t <= end_sec);
    let window = &samples[..end_idx];
    if window.is_empty() {
        return None;
    }

    let depths: Vec<f64> = window.iter().filter_map(|s| s.depth_m).collect();
    if depths.is_empty() {
        return None;
    }

    let mut max_depth = depths.iter().cloned().fold(f64::MIN, f64::max);
    let min_depth = depths.iter().cloned().fold(f64::MAX, f64::min);
    if (max_depth - min_depth).abs() < 1e-9 {
        max_depth = min_depth + 1.0;
    }

    // Tile-local coordinates: the frame offset is applied by the composite.
    let to_x = |t: f64| (t / end_sec * (graph_w as f64 - 2.0) + 1.0).round() as i32;
    let to_y =
        |depth: f64| ((depth - min_depth) / (max_depth - min_depth) * (graph_h as f64 - 2.0) + 1.0).round() as i32;

    let mut points: Vec<(i32, i32)> = Vec::new();
    for sample in window {
        let Some(depth) = sample.depth_m else { continue };
        let t = sample.elapsed_sec;
        if t < 0.0 || t > end_sec {
            continue;
        }
        let point = (to_x(t), to_y(depth));
        // A whole-dive plot puts thousands of samples into a box a few hundred
        // pixels wide, so long runs of samples land on one pixel. Dropping the
        // repeats bounds the segment count by the box size instead of the dive
        // length, and it is also what keeps the plan stable frame to frame:
        // late in a dive another 1/30 s moves no point, so the cache holds.
        if points.last() == Some(&point) {
            continue;
        }
        points.push(point);
    }

    let depth_label = |meters| {
        let (depth, unit) = look.units.depth(meters);
        format!("{depth}{unit}")
    };

    let metrics = GraphMetrics::for_frame(frame_h, &look.layout.graph);
    // Before and after the logged dive there is no position to show.
    let marker = match style {
        _ if !(0.0..=end_sec).contains(&now_sec) => None,
        GraphStyle::SoFar => None,
        GraphStyle::Dot => depth_on_curve(samples, times, now_sec).map(|depth| {
            // Kept fully inside the box, where the surface would cut it in half.
            let inside = |v: i32, size: u32| v.min(size as i32 - 1 - metrics.dot_radius).max(metrics.dot_radius);
            GraphMarker::Dot(inside(to_x(now_sec), graph_w), inside(to_y(depth), graph_h))
        }),
        GraphStyle::Playhead => Some(GraphMarker::Playhead(to_x(now_sec))),
    };

    Some(GraphPlan {
        width: graph_w,
        height: graph_h,
        metrics,
        points,
        marker,
        // min_depth (shallowest) plots at the top of the box, max_depth
        // (deepest) at the bottom.
        min_label: depth_label(min_depth),
        max_label: depth_label(max_depth),
    })
}

/// Renders a plan into its own tile.
///
/// The graph used to draw straight onto the frame. Rendering to a tile means
/// all the per-pixel work happens on a buffer a few percent of the frame's
/// size (better cache locality), and -- more importantly -- it leaves
/// compositing as the single operation that has to know the frame's pixel
/// format.
fn render_graph_tile(plan: &GraphPlan) -> RgbaImage {
    // The translucent background is baked into the tile's alpha channel
    // instead of being blended against the frame up front, so the frame is
    // read exactly once, during the composite.
    let background = Rgba([10, 10, 10, plan.metrics.background_alpha]);
    let mut tile = RgbaImage::from_pixel(plan.width, plan.height, background);

    draw_thick_hollow_rect(
        &mut tile,
        0,
        0,
        plan.width,
        plan.height,
        Rgba([90, 90, 90, 255]),
        plan.metrics.stroke,
    );

    const MARKER: Rgba<u8> = Rgba([255, 255, 255, 255]);
    if let Some(GraphMarker::Playhead(x)) = plan.marker {
        // Twice the curve's width, and under it, so the crossing stays visible.
        let width = plan.metrics.stroke * 2;
        let left = (x - width / 2).clamp(0, (plan.width as i32 - width).max(0));
        let rect = Rect::at(left, 0).of_size(width as u32, plan.height);
        draw_filled_rect_mut(&mut tile, rect, MARKER);
    }

    // Half as wide again as the border: a smooth line looks thinner than a
    // hard-edged one.
    let curve_width = plan.metrics.stroke as f32 * 1.5;
    draw_curve(&mut tile, &plan.points, DEPTH_CURVE_GREY, curve_width);

    if let Some(GraphMarker::Dot(x, y)) = plan.marker {
        // The dark rim sets it off from the curve it sits on.
        let radius = plan.metrics.dot_radius;
        draw_filled_circle_mut(&mut tile, (x, y), radius, Rgba([10, 10, 10, 255]));
        draw_filled_circle_mut(&mut tile, (x, y), radius - plan.metrics.stroke, MARKER);
    }

    let axis_scale = plan.metrics.font;
    let axis_font = font();
    let label_inset = plan.metrics.inset;
    let (_, min_label_h) = text_size(axis_scale, axis_font, &plan.min_label);
    draw_text_mut(
        &mut tile,
        Rgba([200, 200, 200, 255]),
        label_inset,
        label_inset / 2,
        axis_scale,
        axis_font,
        &plan.min_label,
    );
    draw_text_mut(
        &mut tile,
        Rgba([200, 200, 200, 255]),
        label_inset,
        plan.height as i32 - min_label_h as i32 - label_inset / 2,
        axis_scale,
        axis_font,
        &plan.max_label,
    );

    tile
}

/// What the depth graph is drawn from.
#[derive(Clone, Copy)]
pub struct Graph<'a> {
    pub samples: &'a [DiveSample],
    pub times: &'a [f64],
    pub dive_sec: f64,
    pub style: GraphStyle,
}

/// Where the parts of the overlay ended up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Drawn {
    pub info: Option<Area>,
    pub graph: Option<Area>,
}

impl OverlayCache {
    /// Brings both tiles up to date and places them. A tile is only rendered
    /// again if its content changed: the text and the graph turn over about
    /// once a second, so 29 frames out of 30 pay a comparison and a blend
    /// instead of a rendering and a YUV conversion.
    fn prepare(&mut self, lines: &[String], graph: Option<Graph>, look: &Look, w: u32, h: u32) -> Drawn {
        if lines.is_empty() {
            self.tile = None;
        } else {
            let metrics = OverlayMetrics::for_frame(h, &look.layout.info);
            let current = matches!(&self.tile, Some(tile) if tile.metrics == metrics && tile.lines == lines);
            if !current {
                self.renderings += 1;
                let nothing = BTreeSet::new();
                let room_for = self.info_width.as_ref().map_or(&nothing, |width| &width.lines);
                self.tile = Some(render_tile(lines, room_for, &metrics, self.renderings));
            }
        }

        match graph.and_then(|g| plan_graph(g.samples, g.times, g.dive_sec, g.style, look, w, h)) {
            None => self.graph = None,
            Some(plan) if matches!(&self.graph, Some(cached) if cached.plan == plan) => {}
            Some(plan) => {
                let image = render_graph_tile(&plan);
                self.renderings += 1;
                self.graph = Some(CachedGraph {
                    plan,
                    image,
                    rendering: self.renderings,
                    yuv: None,
                });
            }
        }

        let info = self.tile.as_ref().map(|tile| tile.image.dimensions());
        let graph = self.graph.as_ref().map(|_| graph_size(look, w, h));
        let (info, graph) = arrange(&look.layout, info, graph, (w, h));
        Drawn { info, graph }
    }
}

/// A part of the overlay, ready to be shown on top of the picture.
pub struct Tile<'a> {
    pub area: Area,
    pub image: &'a RgbaImage,
    /// Differs from before if the image does.
    pub rendering: u64,
}

impl OverlayCache {
    /// The info box and the graph by themselves, exactly as `draw` would put
    /// them on a picture of this size. A frontend that keeps them apart can
    /// move them without redrawing the picture.
    pub fn tiles(
        &mut self,
        lines: &[String],
        graph: Option<Graph>,
        look: &Look,
        frame: (u32, u32),
    ) -> [Option<Tile<'_>>; 2] {
        let drawn = self.prepare(lines, graph, look, frame.0, frame.1);
        let info = self.tile.as_ref().zip(drawn.info).map(|(tile, area)| Tile {
            area,
            image: &tile.image,
            rendering: tile.rendering,
        });
        let graph = self.graph.as_ref().zip(drawn.graph).map(|(graph, area)| Tile {
            area,
            image: &graph.image,
            rendering: graph.rendering,
        });
        [info, graph]
    }
}

/// Draws the overlay onto a packed-RGB frame.
pub fn draw(
    img: &mut RgbImage,
    lines: &[String],
    graph: Option<Graph>,
    look: &Look,
    cache: &mut OverlayCache,
) -> Drawn {
    let (w, h) = img.dimensions();
    let drawn = cache.prepare(lines, graph, look, w, h);
    if let (Some(tile), Some(area)) = (&cache.tile, drawn.info) {
        composite_tile(img, &tile.image, area.x, area.y);
    }
    if let (Some(graph), Some(area)) = (&cache.graph, drawn.graph) {
        composite_tile(img, &graph.image, area.x, area.y);
    }
    drawn
}

/// Draws the overlay onto a planar YUV frame (the processing pipeline).
pub fn draw_yuv(
    frame: &mut Yuv420Frame,
    lines: &[String],
    graph: Option<Graph>,
    look: &Look,
    range: ColorRange,
    cache: &mut OverlayCache,
) -> Drawn {
    let drawn = cache.prepare(lines, graph, look, frame.width(), frame.height());
    if let (Some(tile), Some(area)) = (&mut cache.tile, drawn.info) {
        let yuv = converted(&mut tile.yuv, &tile.image, range);
        composite_tile_yuv(frame, yuv, area.x, area.y);
    }
    if let (Some(graph), Some(area)) = (&mut cache.graph, drawn.graph) {
        let yuv = converted(&mut graph.yuv, &graph.image, range);
        composite_tile_yuv(frame, yuv, area.x, area.y);
    }
    drawn
}

/// A tile's conversion for this color range, made if there isn't one yet.
fn converted<'a>(cached: &'a mut Option<(ColorRange, YuvTile)>, image: &RgbaImage, range: ColorRange) -> &'a YuvTile {
    if matches!(cached, Some((cached_range, _)) if *cached_range != range) {
        *cached = None;
    }
    let (_, tile) = cached.get_or_insert_with(|| (range, YuvTile::from_rgba(image, range)));
    tile
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::FIELDS;

    fn draw_overlay(img: &mut RgbImage, lines: &[String], cache: &mut OverlayCache) {
        draw(img, lines, None, &Look::default(), cache);
    }

    fn draw_overlay_yuv(frame: &mut Yuv420Frame, lines: &[String], cache: &mut OverlayCache, range: ColorRange) {
        draw_yuv(frame, lines, None, &Look::default(), range, cache);
    }

    fn graph_so_far<'a>(samples: &'a [DiveSample], times: &'a [f64], dive_sec: f64) -> Option<Graph<'a>> {
        Some(Graph {
            samples,
            times,
            dive_sec,
            style: GraphStyle::SoFar,
        })
    }

    fn draw_depth_graph(
        img: &mut RgbImage,
        samples: &[DiveSample],
        times: &[f64],
        dive_sec: f64,
        cache: &mut OverlayCache,
    ) {
        draw(
            img,
            &[],
            graph_so_far(samples, times, dive_sec),
            &Look::default(),
            cache,
        );
    }

    fn draw_depth_graph_yuv(
        frame: &mut Yuv420Frame,
        samples: &[DiveSample],
        times: &[f64],
        dive_sec: f64,
        range: ColorRange,
        cache: &mut OverlayCache,
    ) {
        let graph = graph_so_far(samples, times, dive_sec);
        draw_yuv(frame, &[], graph, &Look::default(), range, cache);
    }

    /// Builds a flat-grey YUV frame and the equivalent RGB frame, so the two
    /// composite paths start from identical pictures.
    fn matching_frames(w: u32, h: u32, grey: u8, range: ColorRange) -> (RgbImage, Yuv420Frame) {
        let rgb = RgbImage::from_pixel(w, h, Rgb([grey, grey, grey]));
        let mut data = vec![range.luma_for_grey(grey); (w * h) as usize];
        data.resize(Yuv420Frame::buffer_size(w, h), NEUTRAL_CHROMA);
        let yuv = Yuv420Frame::from_raw(w, h, data).expect("even dimensions");
        (rgb, yuv)
    }

    /// The load-bearing test for the planar-YUV pipeline: compositing the
    /// same tile through the RGB path and the YUV path must land on the same
    /// picture. A wrong colour matrix, a mis-set colour range, an off-by-one
    /// in the chroma grid or a bad blend all show up here as a divergence,
    /// where in production they would only surface as a subtly wrong-looking
    /// overlay in the encoded file.
    ///
    /// Compared on luma, at full resolution and pixel for pixel. Chroma is
    /// deliberately excluded: 4:2:0 stores one sample per 2x2 block, so at a
    /// glyph edge the reconstructed *colour* legitimately differs from the
    /// RGB reference by several levels. That loss is inherent to the format,
    /// not a defect in this code, and asserting on it would only pin the
    /// artefact in place. The chroma planes are covered instead by
    /// `grey_palette_leaves_chroma_neutral` and
    /// `chroma_planes_are_not_swapped`.
    #[test]
    fn yuv_and_rgb_composites_agree_on_luma() {
        for range in [ColorRange::Limited, ColorRange::Full] {
            for grey in [0u8, 64, 128, 200, 255] {
                let (mut rgb, mut yuv) = matching_frames(64, 64, grey, range);
                let lines = vec!["Depth: 12.3 m".to_string(), "Dive time: 01:23".to_string()];

                draw_overlay(&mut rgb, &lines, &mut OverlayCache::new());
                draw_overlay_yuv(&mut yuv, &lines, &mut OverlayCache::new(), range);

                let raw = yuv.as_raw();
                let mut worst = 0i32;
                for py in 0..64u32 {
                    for px in 0..64u32 {
                        let got = raw[(py * 64 + px) as usize] as i32;
                        let reference = rgb.get_pixel(px, py).0;
                        let want = rgb_to_luma(reference[0], reference[1], reference[2], range) as i32;
                        worst = worst.max((got - want).abs());
                    }
                }
                assert!(
                    worst <= 2,
                    "luma diverged by {worst} for {range:?} on grey {grey} (rounding allows 2)"
                );
            }
        }
    }

    /// Guards the one mistake an all-grey palette cannot catch by itself:
    /// with neutral colours, swapping the U and V planes changes nothing, so
    /// the swap would sit undetected until someone added a coloured element.
    /// Red must push V above neutral and U below it; blue the reverse.
    #[test]
    fn chroma_planes_are_not_swapped() {
        let range = ColorRange::Full;
        for (color, expect_u_above, expect_v_above) in [([255u8, 0, 0], false, true), ([0, 0, 255], true, false)] {
            let tile = RgbaImage::from_pixel(16, 16, Rgba([color[0], color[1], color[2], 255]));
            let (_, mut yuv) = matching_frames(64, 64, 128, range);
            composite_tile_yuv(&mut yuv, &YuvTile::from_rgba(&tile, range), 8, 8);

            let (cw, _) = yuv.chroma_dimensions();
            let luma_len = 64usize * 64;
            let chroma_len = (cw * cw) as usize;
            // Sample well inside the patch, away from any edge block.
            let c_idx = (8usize * cw as usize) + 8;
            let u = yuv.as_raw()[luma_len + c_idx];
            let v = yuv.as_raw()[luma_len + chroma_len + c_idx];

            assert_eq!(
                u > NEUTRAL_CHROMA,
                expect_u_above,
                "U plane wrong for {color:?} (got {u})"
            );
            assert_eq!(
                v > NEUTRAL_CHROMA,
                expect_v_above,
                "V plane wrong for {color:?} (got {v})"
            );
        }
    }

    /// Pixels the overlay does not cover must come back bit-identical. The
    /// old rgb24 round-trip could not promise this -- it resampled the chroma
    /// of every pixel in the frame, every frame -- and it is the quality half
    /// of the reason for moving the pipe to planar YUV.
    #[test]
    fn yuv_composite_leaves_uncovered_pixels_untouched() {
        let range = ColorRange::Limited;
        let (_, mut yuv) = matching_frames(320, 240, 100, range);
        let before = yuv.as_raw().to_vec();

        let lines = vec!["Depth: 1.0 m".to_string()];
        draw_overlay_yuv(&mut yuv, &lines, &mut OverlayCache::new(), range);
        let after = yuv.as_raw().to_vec();

        // The tile sits in the top-left; the bottom half of the luma plane is
        // nowhere near it and must be byte-for-byte unchanged.
        let luma_len = 320usize * 240;
        let bottom_half = luma_len / 2..luma_len;
        assert_eq!(
            before[bottom_half.clone()],
            after[bottom_half],
            "the composite touched pixels outside the overlay"
        );
        assert_ne!(before, after, "the overlay should have changed something");
    }

    /// A grey overlay must not tint the picture: every colour in the palette
    /// is neutral precisely so the chroma planes stay at 128 and the result
    /// is independent of the footage's BT.601/BT.709 matrix.
    #[test]
    fn grey_palette_leaves_chroma_neutral() {
        let range = ColorRange::Full;
        let (_, mut yuv) = matching_frames(320, 240, 128, range);
        let samples = vec![sample(0.0, 1.0), sample(10.0, 5.0), sample(20.0, 3.0)];
        let times: Vec<f64> = samples.iter().map(|s| s.elapsed_sec).collect();

        draw_depth_graph_yuv(&mut yuv, &samples, &times, 15.0, range, &mut OverlayCache::new());

        let (cw, ch) = yuv.chroma_dimensions();
        let raw = yuv.as_raw();
        let luma_len = 320usize * 240;
        let chroma_len = (cw * ch) as usize;
        for i in 0..chroma_len {
            assert_eq!(raw[luma_len + i], NEUTRAL_CHROMA, "U drifted at {i}");
            assert_eq!(raw[luma_len + chroma_len + i], NEUTRAL_CHROMA, "V drifted at {i}");
        }
    }

    /// White text has to hit the right code depending on the range, or it
    /// reads as clipped super-white on limited-range footage and dull grey on
    /// full-range footage.
    #[test]
    fn overlay_luma_respects_the_footage_range() {
        let lines = vec!["Depth: 9.9 m".to_string()];
        let brightest = |range: ColorRange| {
            let (_, mut yuv) = matching_frames(320, 240, 0, range);
            draw_overlay_yuv(&mut yuv, &lines, &mut OverlayCache::new(), range);
            let luma_len = 320usize * 240;
            *yuv.as_raw()[..luma_len].iter().max().expect("non-empty")
        };
        let limited = brightest(ColorRange::Limited);
        let full = brightest(ColorRange::Full);
        assert!(limited <= 235, "limited-range text hit illegal super-white: {limited}");
        assert!(limited >= 200, "limited-range text came out too dark: {limited}");
        assert!(
            full > limited,
            "full-range text should be brighter: {full} vs {limited}"
        );
    }

    fn sample(elapsed_sec: f64, depth_m: f64) -> DiveSample {
        DiveSample {
            elapsed_sec,
            depth_m: Some(depth_m),
            temp_c: None,
            pressure_bar: None,
            heart_rate: None,
            ..Default::default()
        }
    }

    /// Steep parts of the curve used to stay one pixel wide at any size.
    #[test]
    fn the_curve_is_equally_wide_in_every_direction_and_smooth() {
        let mut flat = RgbaImage::new(40, 40);
        draw_curve(&mut flat, &[(5, 20), (35, 20)], 220, 4.5);
        let mut steep = RgbaImage::new(40, 40);
        draw_curve(&mut steep, &[(20, 5), (20, 35)], 220, 4.5);

        let across_flat: Vec<u8> = (0..40).map(|y| flat.get_pixel(20, y)[3]).collect();
        let across_steep: Vec<u8> = (0..40).map(|x| steep.get_pixel(x, 20)[3]).collect();
        assert_eq!(across_flat, across_steep);
        let width: f32 = across_flat.iter().map(|&alpha| f32::from(alpha) / 255.0).sum();
        assert!((width - 4.5).abs() < 0.1, "{width} px wide");
        assert!(across_flat.iter().any(|&alpha| alpha > 0 && alpha < 255), "hard edges");
    }

    #[test]
    fn build_overlay_lines_falls_back_to_no_data() {
        let lines = build_overlay_lines(&[Field::Depth], &[], &[], 5.0, false, UnitSystem::Metric);
        assert_eq!(lines, vec!["No data".to_string()]);
    }

    #[test]
    fn build_overlay_lines_includes_time_and_depth() {
        let samples = vec![sample(0.0, 1.5)];
        let times: Vec<f64> = samples.iter().map(|s| s.elapsed_sec).collect();
        let lines = build_overlay_lines(
            &[Field::Time, Field::Depth],
            &samples,
            &times,
            10.0,
            false,
            UnitSystem::Metric,
        );
        assert_eq!(lines[0], "Dive time: 00:10");
        assert_eq!(lines[1], "Depth: 1.5 m");
    }

    #[test]
    fn build_overlay_lines_carries_forward_sparse_temperature() {
        let mut with_temp = sample(0.0, 1.0);
        with_temp.temp_c = Some(18.0);
        let samples = vec![with_temp, sample(10.0, 2.0), sample(20.0, 3.0)];
        let times: Vec<f64> = samples.iter().map(|s| s.elapsed_sec).collect();

        let lines = build_overlay_lines(&[Field::Temp], &samples, &times, 20.0, false, UnitSystem::Metric);
        assert_eq!(lines, vec!["Temp: 18.0 C".to_string()]);
    }

    #[test]
    fn build_overlay_lines_interpolates_between_samples() {
        let samples = vec![sample(0.0, 1.0), sample(10.0, 2.0)];
        let times: Vec<f64> = samples.iter().map(|s| s.elapsed_sec).collect();

        let lines = build_overlay_lines(&[Field::Depth], &samples, &times, 5.0, true, UnitSystem::Metric);
        assert_eq!(lines, vec!["Depth: 1.5 m".to_string()]);
    }

    #[test]
    fn build_overlay_lines_interpolation_skips_sparse_gaps_and_carries_last_value() {
        let mut with_temp = sample(0.0, 1.0);
        with_temp.temp_c = Some(10.0);
        let samples = vec![with_temp, sample(10.0, 2.0), sample(20.0, 3.0)];
        let times: Vec<f64> = samples.iter().map(|s| s.elapsed_sec).collect();

        // No later temperature reading to interpolate towards, so this
        // still carries the last known value forward instead of extrapolating.
        let lines = build_overlay_lines(&[Field::Temp], &samples, &times, 20.0, true, UnitSystem::Metric);
        assert_eq!(lines, vec!["Temp: 10.0 C".to_string()]);
    }

    #[test]
    fn cubic_hermite_matches_linear_when_tangents_equal_secant() {
        // Straight line through all four points: both endpoint tangents
        // equal the segment secant, so the cubic must reduce to the linear
        // value exactly, same as it does with no prev/next at all.
        let value = cubic_hermite(15.0, Some((0.0, 0.0)), (10.0, 1.0), (20.0, 2.0), Some((30.0, 3.0)));
        assert!((value - 1.5).abs() < 1e-9, "expected 1.5, got {value}");
    }

    #[test]
    fn cubic_hermite_curves_toward_neighbor_slope() {
        // p0's incoming slope (0..20, via prev) is shallower than the
        // segment's own secant (0..10 -> 10), so the curve should bow below
        // the segment's linear midpoint (5.0) rather than sitting on it.
        let value = cubic_hermite(15.0, Some((0.0, 0.0)), (10.0, 0.0), (20.0, 10.0), None);
        assert!(
            value < 5.0,
            "expected the fitted curve to diverge from the linear midpoint, got {value}"
        );
    }

    #[test]
    fn build_overlay_lines_interpolation_curves_through_neighbors() {
        // No sample after 20.0, so p1's tangent falls back to the segment
        // secant (1.0/sec) while p0's tangent is pulled shallower by the
        // flatter 0..20 run leading into it -- the cubic fit lands well
        // below the segment's own linear midpoint (5.0).
        let samples = vec![sample(0.0, 0.0), sample(10.0, 0.0), sample(20.0, 10.0)];
        let times: Vec<f64> = samples.iter().map(|s| s.elapsed_sec).collect();

        let lines = build_overlay_lines(&[Field::Depth], &samples, &times, 15.0, true, UnitSystem::Metric);
        assert_eq!(lines, vec!["Depth: 4.4 m".to_string()]);
    }

    #[test]
    fn mean_depth_counts_time_not_samples() {
        // 100 s at 10 m in one step, then up to the surface in many.
        let mut samples = vec![sample(0.0, 10.0), sample(100.0, 10.0)];
        samples.extend((1..=10).map(|i| sample(100.0 + f64::from(i) * 2.0, 10.0 - f64::from(i))));
        let times: Vec<f64> = samples.iter().map(|s| s.elapsed_sec).collect();
        let mean = |sec| mean_depth_so_far(&samples, &times, sec);
        assert_eq!(mean(-1.0), None);
        assert_eq!(mean(0.0), Some(10.0));
        assert_eq!(mean(50.0), Some(10.0));
        let whole = (1000.0 + 100.0) / 120.0;
        assert!((mean(120.0).unwrap() - whole).abs() < 1e-9);
        assert_eq!(mean(500.0), mean(120.0), "the dive is over");
    }

    #[test]
    fn the_info_box_keeps_its_width_during_a_dive() {
        let mut samples: Vec<DiveSample> = (0..=400)
            .map(|i| {
                let sec = f64::from(i) * 10.0;
                sample(
                    sec,
                    18.0 * (sec / 4000.0 * std::f64::consts::PI).sin() + 4.0 * (sec / 35.0).sin().abs(),
                )
            })
            .collect();
        for (i, sample) in samples.iter_mut().enumerate() {
            sample.temp_c = Some(12.0 - i as f64 * 0.01);
            sample.heart_rate = Some(80.0 + i as f64 * 0.1);
            sample.pressure_bar = Some(200.0 - i as f64 * 0.4);
        }
        let times: Vec<f64> = samples.iter().map(|s| s.elapsed_sec).collect();
        for (units, height) in [(UnitSystem::Metric, 1080), (UnitSystem::Imperial, 2988)] {
            let mut cache = OverlayCache::new();
            cache.fix_info_width(&FIELDS, &samples, &times, units);
            let mut widths = BTreeSet::new();
            let mut narrower = 0;
            for sec in (0..4000).step_by(7).map(f64::from) {
                let lines = build_overlay_lines(&FIELDS, &samples, &times, sec, false, units);
                let frame = (height * 16 / 9, height);
                let width = |cache: &mut OverlayCache| {
                    let [info, _] = cache.tiles(&lines, None, &Look::default(), frame);
                    info.unwrap().image.width()
                };
                let fixed = width(&mut cache);
                narrower += usize::from(width(&mut OverlayCache::new()) < fixed);
                widths.insert(fixed);
            }
            assert_eq!(widths.len(), 1, "{widths:?}");
            assert!(narrower > 100, "the text alone should have varied");
        }
    }

    #[test]
    fn draw_overlay_does_not_panic_on_small_image() {
        let mut img = RgbImage::new(320, 240);
        let mut cache = OverlayCache::new();
        draw_overlay(&mut img, &["Dive time: 00:10".to_string()], &mut cache);
    }

    #[test]
    fn draw_overlay_reuses_cached_tile_for_identical_lines_and_rerenders_on_change() {
        let mut img = RgbImage::new(320, 240);
        let mut cache = OverlayCache::new();
        let lines = vec!["Dive time: 00:10".to_string(), "Depth: 1.5 m".to_string()];

        draw_overlay(&mut img, &lines, &mut cache);
        let tile_ptr_before = cache.tile.as_ref().unwrap().image.as_raw().as_ptr();
        draw_overlay(&mut img, &lines, &mut cache);
        let tile_ptr_after = cache.tile.as_ref().unwrap().image.as_raw().as_ptr();
        assert_eq!(
            tile_ptr_before, tile_ptr_after,
            "unchanged lines must reuse the cached tile"
        );

        let other_lines = vec!["Dive time: 00:20".to_string(), "Depth: 2.0 m".to_string()];
        draw_overlay(&mut img, &other_lines, &mut cache);
        assert_eq!(cache.tile.as_ref().unwrap().lines, other_lines);
    }

    #[test]
    fn draw_depth_graph_does_not_panic() {
        let mut img = RgbImage::new(320, 240);
        let samples = vec![sample(0.0, 1.0), sample(5.0, 3.0), sample(10.0, 2.0)];
        let times: Vec<f64> = samples.iter().map(|s| s.elapsed_sec).collect();
        draw_depth_graph(&mut img, &samples, &times, 10.0, &mut OverlayCache::new());
    }

    /// The plot spans the whole dive so far, so a sample from the first
    /// minute still shapes the picture an hour in -- the old trailing
    /// 600 s window had scrolled the descent off the left edge by then.
    #[test]
    fn depth_graph_spans_the_whole_dive_not_a_trailing_window() {
        let tail: Vec<DiveSample> = (0..60).map(|i| sample(600.0 + i as f64 * 50.0, 5.0)).collect();

        let mut deep = vec![sample(30.0, 40.0)];
        deep.extend(tail.iter().cloned());
        let mut shallow = vec![sample(30.0, 5.5)];
        shallow.extend(tail.iter().cloned());

        let times: Vec<f64> = deep.iter().map(|s| s.elapsed_sec).collect();
        let with_spike = render_graph_tile(
            &plan_graph(&deep, &times, 3600.0, GraphStyle::SoFar, &Look::default(), 320, 240).unwrap(),
        );
        let without_spike = render_graph_tile(
            &plan_graph(&shallow, &times, 3600.0, GraphStyle::SoFar, &Look::default(), 320, 240).unwrap(),
        );

        assert_ne!(
            with_spike.as_raw(),
            without_spike.as_raw(),
            "a sample 30 s into the dive must still affect the plot at 60 minutes"
        );
    }

    /// The graph is the expensive tile to build, and late in a dive its
    /// picture is identical for many frames in a row, so the cache has to
    /// survive the frame-to-frame advance in `dive_sec` and still notice a
    /// step big enough to move the plot.
    #[test]
    fn depth_graph_reuses_its_tile_until_the_plotted_picture_changes() {
        let samples: Vec<DiveSample> = (0..2400)
            .map(|i| sample(i as f64, 10.0 + (i as f64 / 100.0).sin() * 5.0))
            .collect();
        let times: Vec<f64> = samples.iter().map(|s| s.elapsed_sec).collect();
        let mut img = RgbImage::new(1920, 1080);
        let mut cache = OverlayCache::new();

        draw_depth_graph(&mut img, &samples, &times, 2000.0, &mut cache);
        let first = cache.graph.as_ref().unwrap().image.as_raw().as_ptr();

        // One frame later at 30 fps: still the same whole second, so the plan
        // is identical and nothing may be re-rendered.
        draw_depth_graph(&mut img, &samples, &times, 2000.0 + 1.0 / 30.0, &mut cache);
        let next_frame = cache.graph.as_ref().unwrap().image.as_raw().as_ptr();
        assert_eq!(first, next_frame, "an unchanged plot must reuse the cached tile");

        // Far enough along that new samples have entered the plot.
        draw_depth_graph(&mut img, &samples, &times, 2300.0, &mut cache);
        let later = cache.graph.as_ref().unwrap().image.as_raw().as_ptr();
        assert_ne!(first, later, "a changed plot must re-render");
    }

    /// The YUV conversion is the other half of the graph's per-frame cost,
    /// and it is only worth caching the tile if the conversion rides along.
    #[test]
    fn depth_graph_reuses_its_yuv_conversion_with_the_tile() {
        let range = ColorRange::Full;
        let samples: Vec<DiveSample> = (0..2400).map(|i| sample(i as f64, 10.0)).collect();
        let times: Vec<f64> = samples.iter().map(|s| s.elapsed_sec).collect();
        let (_, mut yuv) = matching_frames(320, 240, 128, range);
        let mut cache = OverlayCache::new();

        draw_depth_graph_yuv(&mut yuv, &samples, &times, 2000.0, range, &mut cache);
        let first = cache.graph.as_ref().unwrap().yuv.as_ref().unwrap().1.luma.as_ptr();

        draw_depth_graph_yuv(&mut yuv, &samples, &times, 2000.0 + 1.0 / 30.0, range, &mut cache);
        let again = cache.graph.as_ref().unwrap().yuv.as_ref().unwrap().1.luma.as_ptr();
        assert_eq!(first, again, "an unchanged tile must not be reconverted");

        // A different colour range must not reuse the old conversion.
        draw_depth_graph_yuv(&mut yuv, &samples, &times, 2000.0, ColorRange::Limited, &mut cache);
        let converted = cache.graph.as_ref().unwrap().yuv.as_ref().unwrap();
        assert_eq!(converted.0, ColorRange::Limited);
    }

    /// 1080p is the resolution the overlay's sizes were hand-tuned at, so
    /// making them frame-relative must leave it exactly as it was.
    #[test]
    fn metrics_at_1080p_match_the_hand_tuned_originals() {
        let metrics = OverlayMetrics::for_frame(1080, &Layout::default().info);
        assert_eq!(metrics.line_height, 48);
        assert_eq!(metrics.font.x, 22.0);
        assert_eq!(metrics.padding, 14);

        let graph = GraphMetrics::for_frame(1080, &Layout::default().graph);
        assert_eq!(graph.font.x, 14.0);
        assert_eq!(graph.inset, 4);
        assert_eq!(graph.stroke, 1);
    }

    /// The regression: the font used to be a hard-coded 22px at every
    /// resolution, so a 5.3K frame got a 134px-tall line with 22px glyphs in
    /// it. Text must grow with the box, keeping the ratio it has at 1080p.
    #[test]
    fn text_scales_with_the_frame_instead_of_staying_22px() {
        let reference = OverlayMetrics::for_frame(1080, &Layout::default().info);
        let gopro_5k = OverlayMetrics::for_frame(2988, &Layout::default().info);

        let box_growth = gopro_5k.line_height as f32 / reference.line_height as f32;
        let font_growth = gopro_5k.font.x / reference.font.x;
        assert!(box_growth > 2.5, "fixture should be a much taller frame: {box_growth}");
        assert!(
            (font_growth - box_growth).abs() < 0.01,
            "font grew {font_growth}x while the box grew {box_growth}x -- they must stay in step"
        );
        assert!(gopro_5k.padding > reference.padding);

        // The graph's labels and strokes ride the same factor.
        let graph = GraphMetrics::for_frame(2988, &Layout::default().graph);
        assert!(
            (graph.font.x / GraphMetrics::for_frame(1080, &Layout::default().graph).font.x - box_growth).abs() < 0.01
        );
        assert!(graph.stroke >= 3, "a 1px stroke is invisible at 5K: {}", graph.stroke);
    }

    /// Below roughly 800px tall, strict proportionality would shrink the text
    /// past readable, so both fonts hold at a floor -- the same trade the
    /// line height already made with `MIN_LINE_HEIGHT`.
    #[test]
    fn text_stops_shrinking_on_very_small_frames() {
        let tiny = OverlayMetrics::for_frame(120, &Layout::default().info);
        assert_eq!(tiny.line_height, MIN_LINE_HEIGHT);
        assert_eq!(tiny.font.x, 16.0);
        assert!(tiny.padding >= 6);
        assert!(GraphMetrics::for_frame(120, &Layout::default().graph).font.x >= 11.0);
    }

    /// The cached tile is keyed on the frame's line height too: a tile
    /// rendered for one resolution has the wrong font baked into it for
    /// another.
    #[test]
    fn cached_tile_is_rerendered_when_the_frame_size_changes() {
        let lines = vec!["Depth: 1.5 m".to_string()];
        let mut cache = OverlayCache::new();

        let mut small = RgbImage::new(320, 240);
        draw_overlay(&mut small, &lines, &mut cache);
        let small_tile = cache.tile.as_ref().unwrap().image.dimensions();

        let mut large = RgbImage::new(5312, 2988);
        draw_overlay(&mut large, &lines, &mut cache);
        let large_tile = cache.tile.as_ref().unwrap().image.dimensions();

        assert!(
            large_tile.0 > small_tile.0 && large_tile.1 > small_tile.1,
            "tile was not re-rendered for the larger frame: {small_tile:?} -> {large_tile:?}"
        );
    }

    /// Surface to 20 m in 1000 s, back up by 2000 s.
    fn v_shaped_dive() -> (Vec<DiveSample>, Vec<f64>) {
        let samples: Vec<DiveSample> = (0..=200)
            .map(|i| sample(i as f64 * 10.0, 20.0 - (i as f64 - 100.0).abs() / 5.0))
            .collect();
        let times = samples.iter().map(|s| s.elapsed_sec).collect();
        (samples, times)
    }

    #[test]
    fn whole_dive_styles_only_move_the_marker() {
        let (samples, times) = v_shaped_dive();
        let plan = |style, sec| plan_graph(&samples, &times, sec, style, &Look::default(), 1000, 1000).unwrap();
        // The box is 320x180; halfway through, the dive is at its deepest.
        let expected = [
            (GraphStyle::Dot, 1000.0, Some(GraphMarker::Dot(160, 174))),
            // 5 m, halfway between two samples.
            (GraphStyle::Dot, 255.0, Some(GraphMarker::Dot(42, 46))),
            (GraphStyle::Playhead, 1000.0, Some(GraphMarker::Playhead(160))),
            (GraphStyle::Playhead, 2000.9, Some(GraphMarker::Playhead(319))),
            // Not diving yet, and not anymore.
            (GraphStyle::Dot, -0.1, None),
            (GraphStyle::Playhead, -0.1, None),
            (GraphStyle::Dot, 2001.0, None),
            (GraphStyle::Playhead, 2001.0, None),
        ];
        let reference = plan(GraphStyle::Dot, 0.0);
        for (style, sec, marker) in expected {
            let plan = plan(style, sec);
            assert_eq!(plan.marker, marker, "{style:?} at {sec}");
            assert!(plan.points == reference.points && plan.max_label == "20.0m");
        }
        let so_far = plan(GraphStyle::SoFar, 500.0);
        assert_eq!((so_far.marker, so_far.max_label.as_str()), (None, "10.0m"));
    }

    /// At the surface, at both ends of the dive and at every frame size, the
    /// marker has to be drawn and stay neutral grey.
    #[test]
    fn markers_show_up_at_every_size() {
        let (samples, times) = v_shaped_dive();
        for (w, h) in [(160, 120), (1280, 720), (1080, 1920), (3840, 2160), (5312, 2988)] {
            for style in [GraphStyle::Dot, GraphStyle::Playhead] {
                let blank =
                    render_graph_tile(&plan_graph(&samples, &times, -5.0, style, &Look::default(), w, h).unwrap());
                for sec in [0.0, 700.0, 1000.0, 2000.0] {
                    let tile =
                        render_graph_tile(&plan_graph(&samples, &times, sec, style, &Look::default(), w, h).unwrap());
                    let white = |tile: &RgbaImage| tile.pixels().filter(|p| p.0 == [255; 4]).count();
                    assert!(white(&tile) > white(&blank), "{style:?} at {sec} on {w}x{h}");
                    assert!(tile.pixels().all(|p| p.0[0] == p.0[1] && p.0[1] == p.0[2]));
                }
            }
        }
    }

    #[test]
    fn the_graph_uses_the_units_of_the_info_box() {
        let (samples, times) = v_shaped_dive();
        let look = Look {
            units: UnitSystem::Imperial,
            ..Look::default()
        };
        let plan = plan_graph(&samples, &times, 0.0, GraphStyle::Dot, &look, 1000, 1000).unwrap();
        assert_eq!((plan.min_label.as_str(), plan.max_label.as_str()), ("0ft", "66ft"));
        let lines = build_overlay_lines(&[Field::Depth], &samples, &times, 1000.0, false, look.units);
        assert_eq!(lines, ["Depth: 66 ft"]);
    }

    #[test]
    fn max_depth_and_rate_follow_the_profile() {
        let (samples, times) = v_shaped_dive();
        let lines = |sec, interpolate| {
            let fields = [Field::MaxDepth, Field::Rate];
            build_overlay_lines(&fields, &samples, &times, sec, interpolate, UnitSystem::Metric)
        };
        // 0.02 m/s each way, which is 1.2 m/min.
        assert_eq!(lines(505.0, false), ["Max: 10.0 m", "Descent: 1 m/min"]);
        assert_eq!(lines(505.0, true), ["Max: 10.1 m", "Descent: 1 m/min"]);
        assert_eq!(lines(1000.0, false), ["Max: 20.0 m", "Rate: 0 m/min"]);
        assert_eq!(lines(1900.0, true), ["Max: 20.0 m", "Ascent: 1 m/min"]);
        // At the very edges it averages over what there is.
        assert_eq!(lines(2000.0, false), ["Max: 20.0 m", "Ascent: 1 m/min"]);
        assert_eq!(lines(2010.0, false), ["Max: 20.0 m"]);
    }

    /// Both ways of drawing have to agree, and the text and the curve stay
    /// solid however see-through the background is.
    #[test]
    fn size_and_opacity_apply_to_the_preview_and_the_video() {
        let (samples, times) = v_shaped_dive();
        let graph = graph_so_far(&samples, &times, 900.0);
        let lines = ["Depth: 18.0 m".to_string()];
        let range = ColorRange::Full;
        let mut look = Look::default();
        let mut drawn = Vec::new();
        for (scale, opacity) in [(1.0, 1.0), (2.0, 0.0)] {
            for element in [&mut look.layout.info, &mut look.layout.graph] {
                (element.scale, element.opacity) = (scale, opacity);
            }
            let (mut rgb, mut yuv) = matching_frames(1280, 720, 100, range);
            let mut cache = OverlayCache::new();
            let areas = draw(&mut rgb, &lines, graph, &look, &mut cache);
            assert_eq!(draw_yuv(&mut yuv, &lines, graph, &look, range, &mut cache), areas);

            for area in [areas.info.unwrap(), areas.graph.unwrap()] {
                // Without the graph's border.
                let inside = rgb.enumerate_pixels().filter(|(x, y, _)| {
                    let (x, y) = (*x as i32 - area.x, *y as i32 - area.y);
                    (4..area.width - 4).contains(&x) && (4..area.height - 4).contains(&y)
                });
                let greys: Vec<u8> = inside.map(|(_, _, pixel)| pixel.0[1]).collect();
                assert!(greys.iter().any(|grey| *grey > 180), "the content is solid");
                let untouched = greys.iter().filter(|grey| **grey == 100).count() as f64 / greys.len() as f64;
                assert!(
                    if opacity == 0.0 {
                        untouched > 0.5
                    } else {
                        untouched < 0.01
                    },
                    "{untouched}"
                );
            }
            drawn.push(areas);
        }
        let (one, two) = (drawn[0].graph.unwrap(), drawn[1].graph.unwrap());
        assert!((two.width - one.width * 2).abs() <= 1 && (two.height - one.height * 2).abs() <= 1);
        assert!(drawn[1].info.unwrap().width > drawn[0].info.unwrap().width * 19 / 10);
    }

    #[test]
    fn the_marker_skips_samples_without_a_depth() {
        let mut gap = sample(10.0, 0.0);
        gap.depth_m = None;
        let samples = [sample(0.0, 2.0), gap, sample(20.0, 6.0)];
        assert_eq!(depth_on_curve(&samples, &[0.0, 10.0, 20.0], 15.0), Some(5.0));
        assert_eq!(depth_on_curve(&samples, &[0.0, 10.0, 20.0], 20.0), Some(6.0));
        assert_eq!(depth_on_curve(&samples[1..], &[10.0, 20.0], 15.0), None);
    }

    #[test]
    fn graph_style_names_round_trip() {
        for style in GRAPH_STYLES {
            assert_eq!(GraphStyle::parse(style.as_str()), Some(style));
        }
        assert_eq!(GraphStyle::parse("line"), None);
    }
}
