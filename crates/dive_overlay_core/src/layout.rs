//! Where the info box and the depth graph go, as fractions of the picture, so
//! that a layout looks the same at every resolution. Pure geometry: the
//! drawing in [`crate::overlay`] and the editor in the GUI both use it.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Horizontal {
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vertical {
    Top,
    Middle,
    Bottom,
}

/// An edge, corner or the center of the picture, and how far from it. An
/// element that grows does so away from there, so it stays in the picture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Position {
    pub horizontal: Horizontal,
    pub vertical: Vertical,
    /// Distance from the left or right edge towards the middle, as a fraction
    /// of the picture's width. From the center, it's how far to the right.
    pub x: f64,
    /// The same for the height, and how far down from the middle.
    pub y: f64,
}

/// The positions with a name, in reading order.
pub const POSITIONS: [(&str, &str, Horizontal, Vertical); 9] = [
    ("top-left", "Top left", Horizontal::Left, Vertical::Top),
    ("top", "Top", Horizontal::Center, Vertical::Top),
    ("top-right", "Top right", Horizontal::Right, Vertical::Top),
    ("left", "Left", Horizontal::Left, Vertical::Middle),
    ("center", "Center", Horizontal::Center, Vertical::Middle),
    ("right", "Right", Horizontal::Right, Vertical::Middle),
    ("bottom-left", "Bottom left", Horizontal::Left, Vertical::Bottom),
    ("bottom", "Bottom", Horizontal::Center, Vertical::Bottom),
    ("bottom-right", "Bottom right", Horizontal::Right, Vertical::Bottom),
];

impl Position {
    /// One of `POSITIONS`, at the usual distance from the edges.
    pub fn at(horizontal: Horizontal, vertical: Vertical, margin: (f64, f64)) -> Position {
        Position {
            horizontal,
            vertical,
            x: if horizontal == Horizontal::Center {
                0.0
            } else {
                margin.0
            },
            y: if vertical == Vertical::Middle { 0.0 } else { margin.1 },
        }
    }

    /// Takes a name from `POSITIONS`, optionally followed by the distances in
    /// percent: `top-right:2,5`.
    pub fn parse(text: &str, margin: (f64, f64)) -> Option<Position> {
        let (name, distances) = match text.trim().split_once(':') {
            Some((name, distances)) => (name, Some(distances)),
            None => (text.trim(), None),
        };
        let (_, _, horizontal, vertical) = *POSITIONS.iter().find(|(known, ..)| known.eq_ignore_ascii_case(name))?;
        let mut position = Position::at(horizontal, vertical, margin);
        if let Some(distances) = distances {
            let (x, y) = distances.split_once(',')?;
            let fraction = |text: &str| {
                let percent = text.trim().parse::<f64>().ok()?;
                (-100.0..=100.0).contains(&percent).then_some(percent / 100.0)
            };
            (position.x, position.y) = (fraction(x)?, fraction(y)?);
        }
        Some(position)
    }

    /// What `parse` takes, always with the distances.
    pub fn name(&self) -> String {
        let percent = |fraction: f64| (fraction * 10_000.0).round() / 100.0;
        let (name, ..) = self.named();
        format!("{name}:{},{}", percent(self.x), percent(self.y))
    }

    /// The entry of `POSITIONS` this one is measured from.
    pub fn named(&self) -> (&'static str, &'static str, Horizontal, Vertical) {
        *POSITIONS
            .iter()
            .find(|(_, _, horizontal, vertical)| (*horizontal, *vertical) == (self.horizontal, self.vertical))
            .expect("every combination is listed")
    }

    /// The position of something that is at `area`, measured from the edges
    /// it's closest to.
    pub fn of(area: &Area, frame: (u32, u32)) -> Position {
        let third = |start: i32, size: i32, frame: u32| ((start * 2 + size).max(0) as u32 * 3 / (frame * 2)).min(2);
        let horizontal = match third(area.x, area.width, frame.0) {
            0 => Horizontal::Left,
            1 => Horizontal::Center,
            _ => Horizontal::Right,
        };
        let vertical = match third(area.y, area.height, frame.1) {
            0 => Vertical::Top,
            1 => Vertical::Middle,
            _ => Vertical::Bottom,
        };
        Position::from(horizontal, vertical, area, frame)
    }

    /// The same, measured from a given edge or the center.
    fn from(horizontal: Horizontal, vertical: Vertical, area: &Area, frame: (u32, u32)) -> Position {
        let distance = |from_start: bool, from_end: bool, start: i32, size: i32, frame: u32| {
            // The middle of the pixel, or rounding could end up in the one before.
            let start = start as f64 + 0.5;
            let pixels = if from_start {
                start
            } else if from_end {
                (frame as i32 - size) as f64 - start
            } else {
                start - (frame as i32 - size) as f64 / 2.0
            };
            // As precise as it's written down.
            (pixels / frame as f64 * 10_000.0).round() / 100.0 / 100.0
        };
        Position {
            horizontal,
            vertical,
            x: distance(
                horizontal == Horizontal::Left,
                horizontal == Horizontal::Right,
                area.x,
                area.width,
                frame.0,
            ),
            y: distance(
                vertical == Vertical::Top,
                vertical == Vertical::Bottom,
                area.y,
                area.height,
                frame.1,
            ),
        }
    }

    /// The top left corner of an element of this size, inside the picture as
    /// far as it fits.
    fn place(&self, size: (f64, f64), frame: (u32, u32)) -> (i32, i32) {
        let along = |start: bool, end: bool, distance: f64, size: f64, frame: f64| {
            let position = if start {
                frame * distance
            } else if end {
                frame * (1.0 - distance) - size
            } else {
                (frame - size) / 2.0 + frame * distance
            };
            // 0.9 - 0.18 comes out a hair under 0.72.
            let pixel = (position.clamp(0.0, (frame - size).max(0.0)) + 1e-6) as i32;
            align_to_chroma_grid(pixel)
        };
        let (h, v) = (self.horizontal, self.vertical);
        (
            along(
                h == Horizontal::Left,
                h == Horizontal::Right,
                self.x,
                size.0,
                frame.0 as f64,
            ),
            along(
                v == Vertical::Top,
                v == Vertical::Bottom,
                self.y,
                size.1,
                frame.1 as f64,
            ),
        )
    }
}

/// Rounds a tile's placement down to an even coordinate.
///
/// 4:2:0 stores one chroma sample per 2x2 luma block, so a tile starting on
/// an odd row or column would straddle those blocks and its chroma would
/// bleed a pixel outside its own edges. Costs at most one pixel of position.
fn align_to_chroma_grid(value: i32) -> i32 {
    value & !1
}

/// One part of the overlay.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Element {
    pub position: Position,
    /// 1 is the usual size.
    pub scale: f64,
    /// Of the background only; text and curve are always solid.
    pub opacity: f64,
}

impl Element {
    pub const SCALE: std::ops::RangeInclusive<f64> = 0.5..=3.0;

    /// Moves it to `area`, or to the nearest of the usual places within
    /// `tolerance` pixels: the margins and the middle, for each direction on
    /// its own. Returns the lines it was caught by, for showing them.
    pub fn move_to(&mut self, area: Area, frame: (u32, u32), margin: (f64, f64), tolerance: f64) -> SnapLines {
        let caught = |start: i32, size: i32, frame: u32, margin: f64| {
            let (frame, size) = (frame as f64, size as f64);
            let places = [
                (frame * margin, frame * margin),
                ((frame - size) / 2.0, frame / 2.0),
                (frame * (1.0 - margin) - size, frame * (1.0 - margin)),
            ];
            let distance = |place: &(f64, f64)| (place.0 - start as f64).abs();
            places
                .into_iter()
                .filter(|place| distance(place) <= tolerance)
                .min_by(|a, b| distance(a).total_cmp(&distance(b)))
        };
        let x = caught(area.x, area.width, frame.0, margin.0);
        let y = caught(area.y, area.height, frame.1, margin.1);
        self.position = Position::of(
            &Area {
                x: x.map_or(area.x, |(start, _)| start.round() as i32),
                y: y.map_or(area.y, |(start, _)| start.round() as i32),
                ..area
            },
            frame,
        );
        // Rounding to pixels must not leave it a hair off.
        let usual = Position::at(self.position.horizontal, self.position.vertical, margin);
        if x.is_some() && (self.position.x - usual.x).abs() * frame.0 as f64 <= 1.0 {
            self.position.x = usual.x;
        }
        if y.is_some() && (self.position.y - usual.y).abs() * frame.1 as f64 <= 1.0 {
            self.position.y = usual.y;
        }
        SnapLines {
            x: x.map(|(_, line)| line),
            y: y.map(|(_, line)| line),
        }
    }

    /// Resizes it by dragging one corner to `to`, with the opposite one staying
    /// where it is. `before` and `area` are how it was when the drag began.
    pub fn resize(&mut self, before: &Element, area: &Area, corner: Corner, to: (f64, f64), frame: (u32, u32)) {
        let reach = |start: i32, size: i32, towards_end: bool, to: f64| {
            if towards_end {
                to - start as f64
            } else {
                (start + size) as f64 - to
            }
        };
        let wider = reach(area.x, area.width, corner.right, to.0) / area.width.max(1) as f64;
        let taller = reach(area.y, area.height, corner.bottom, to.1) / area.height.max(1) as f64;
        let scale = before.scale * wider.max(taller);
        self.scale = (scale.clamp(*Self::SCALE.start(), *Self::SCALE.end()) * 100.0).round() / 100.0;
        let horizontal = if corner.right {
            Horizontal::Left
        } else {
            Horizontal::Right
        };
        let vertical = if corner.bottom { Vertical::Top } else { Vertical::Bottom };
        self.position = Position::from(horizontal, vertical, area, frame);
    }
}

/// Where an element snapped to, in picture pixels.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SnapLines {
    pub x: Option<f64>,
    pub y: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Corner {
    pub right: bool,
    pub bottom: bool,
}

pub const CORNERS: [Corner; 4] = [
    Corner {
        right: false,
        bottom: false,
    },
    Corner {
        right: true,
        bottom: false,
    },
    Corner {
        right: false,
        bottom: true,
    },
    Corner {
        right: true,
        bottom: true,
    },
];

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Layout {
    pub info: Element,
    pub graph: Element,
}

impl Layout {
    /// Distances from the edges the named positions stand for.
    pub const INFO_MARGIN: (f64, f64) = (0.04, 0.06);
    pub const GRAPH_MARGIN: (f64, f64) = (0.04, 0.10);
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            info: Element {
                position: Position::at(Horizontal::Left, Vertical::Top, Self::INFO_MARGIN),
                scale: 1.0,
                opacity: 0.45,
            },
            graph: Element {
                position: Position::at(Horizontal::Left, Vertical::Bottom, Self::GRAPH_MARGIN),
                scale: 1.0,
                opacity: 0.35,
            },
        }
    }
}

/// A rectangle in picture pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Area {
    fn overlaps(&self, other: &Area) -> bool {
        self.x < other.x + other.width
            && other.x < self.x + self.width
            && self.y < other.y + other.height
            && other.y < self.y + self.height
    }

    fn fits(&self, frame: (u32, u32)) -> bool {
        self.x >= 0 && self.y >= 0 && self.x + self.width <= frame.0 as i32 && self.y + self.height <= frame.1 as i32
    }
}

/// Places both elements. The graph's size is passed unrounded, as a fraction
/// of a pixel decides where it goes.
///
/// If they would cover each other, the info box gives way: it changes its
/// size during a dive, and the graph would jump around with it.
pub(crate) fn arrange(
    layout: &Layout,
    info: Option<(u32, u32)>,
    graph: Option<(f64, f64)>,
    frame: (u32, u32),
) -> (Option<Area>, Option<Area>) {
    let area = |element: &Element, size: (f64, f64)| {
        let (x, y) = element.position.place(size, frame);
        Area {
            x,
            y,
            width: size.0 as i32,
            height: size.1 as i32,
        }
    };
    let graph = graph.map(|size| area(&layout.graph, size));
    let info = info.map(|(w, h)| area(&layout.info, (w as f64, h as f64)));
    let (Some(blocked), Some(wanted)) = (graph, info) else {
        return (info, graph);
    };
    if !wanted.overlaps(&blocked) {
        return (info, graph);
    }

    let gap = (frame.1 / 50) as i32;
    let above = Area {
        y: align_to_chroma_grid(blocked.y - gap - wanted.height),
        ..wanted
    };
    let below = Area {
        y: align_to_chroma_grid(blocked.y + blocked.height + gap + 1),
        ..wanted
    };
    let left = Area {
        x: align_to_chroma_grid(blocked.x - gap - wanted.width),
        ..wanted
    };
    let right = Area {
        x: align_to_chroma_grid(blocked.x + blocked.width + gap + 1),
        ..wanted
    };
    // Away from the edge both are at, or past the side if there's no room.
    let candidates = match (layout.graph.position.vertical, layout.graph.position.horizontal) {
        (Vertical::Top, Horizontal::Right) => [below, left, right, above],
        (Vertical::Top, _) => [below, right, left, above],
        (_, Horizontal::Right) => [above, left, right, below],
        _ => [above, right, left, below],
    };
    let free = candidates.into_iter().find(|area| area.fits(frame));
    (Some(free.unwrap_or(wanted)), graph)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAMES: [(u32, u32); 6] = [
        (1920, 1080),
        (3840, 2160),
        (5312, 2988),
        (1280, 720),
        (1080, 1920),
        (640, 480),
    ];

    /// The formulas the overlay was drawn with before it could be moved.
    #[test]
    fn the_default_is_where_it_always_was() {
        for frame in FRAMES {
            let (w, h) = (frame.0 as f64, frame.1 as f64);
            let (info, graph) = arrange(&Layout::default(), Some((200, 160)), Some((w * 0.32, h * 0.18)), frame);
            let (info, graph) = (info.unwrap(), graph.unwrap());
            let even = |value: f64| value as i32 & !1;
            assert_eq!((info.x, info.y), (even(w * 0.04), even(h * 0.06)), "{frame:?}");
            assert_eq!((graph.x, graph.y), (even(w * 0.04), even(h * 0.72)), "{frame:?}");
            assert_eq!((graph.width, graph.height), ((w * 0.32) as i32, (h * 0.18) as i32));
        }
    }

    #[test]
    fn elements_never_overlap_or_leave_the_picture() {
        for frame in FRAMES {
            for (_, _, h1, v1) in POSITIONS {
                for (_, _, h2, v2) in POSITIONS {
                    for scale in [0.5, 1.0, 1.5] {
                        let mut layout = Layout::default();
                        layout.info.position = Position::at(h1, v1, Layout::INFO_MARGIN);
                        layout.graph.position = Position::at(h2, v2, Layout::GRAPH_MARGIN);
                        let size = |w: f64, h: f64| (frame.0 as f64 * w * scale, frame.1 as f64 * h * scale);
                        let (info_w, info_h) = size(0.15, 0.25);
                        let info_size = (info_w as u32, info_h as u32);
                        let (info, graph) = arrange(&layout, Some(info_size), Some(size(0.32, 0.18)), frame);
                        let (info, graph) = (info.unwrap(), graph.unwrap());
                        let place = format!("{layout:?} {scale} {frame:?}: {info:?} {graph:?}");
                        assert!(!info.overlaps(&graph), "{place}");
                        assert!(info.fits(frame) && graph.fits(frame), "{place}");
                        assert!([info.x, info.y, graph.x, graph.y].iter().all(|v| v % 2 == 0), "{place}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_growing_box_keeps_its_distance_to_the_edge() {
        let mut layout = Layout::default();
        layout.info.position = Position::parse("bottom-right", Layout::INFO_MARGIN).unwrap();
        let corner = |size: (u32, u32)| {
            let area = arrange(&layout, Some(size), None, (1920, 1080)).0.unwrap();
            (area.x + area.width, area.y + area.height)
        };
        assert_eq!(corner((200, 100)), corner((400, 300)));
    }

    /// Moving something anywhere has to leave it there, within the two pixels
    /// that rounding and the chroma grid cost.
    #[test]
    fn an_element_stays_where_it_was_dragged() {
        for frame in FRAMES {
            let size = (frame.0 as i32 / 5, frame.1 as i32 / 7);
            for step_x in 0..=16 {
                for step_y in 0..=16 {
                    let area = Area {
                        x: (frame.0 as i32 - size.0) * step_x / 16,
                        y: (frame.1 as i32 - size.1) * step_y / 16,
                        width: size.0,
                        height: size.1,
                    };
                    let mut layout = Layout::default();
                    layout.info.move_to(area, frame, Layout::INFO_MARGIN, 0.0);
                    let drawn = arrange(&layout, Some((size.0 as u32, size.1 as u32)), None, frame)
                        .0
                        .unwrap();
                    let off = (drawn.x - area.x).abs().max((drawn.y - area.y).abs());
                    assert!(off <= 2, "{frame:?} {area:?} {drawn:?}");
                    // And it can be written down.
                    let position = layout.info.position;
                    assert_eq!(Position::parse(&position.name(), (0.0, 0.0)), Some(position));
                }
            }
        }
    }

    #[test]
    fn dragging_near_a_usual_place_snaps_to_it() {
        let frame = (1920, 1080);
        let mut element = Layout::default().info;
        let mut drag = |x, y| {
            let area = Area {
                x,
                y,
                width: 301,
                height: 201,
            };
            let lines = element.move_to(area, frame, Layout::INFO_MARGIN, 12.0);
            (element.position.name(), lines.x.is_some(), lines.y.is_some())
        };
        assert_eq!(drag(80, 60), ("top-left:4,6".to_string(), true, true));
        assert_eq!(drag(1920 - 301 - 70, 400), ("right:4,-3.61".to_string(), true, false));
        assert_eq!(drag(805, 445), ("center:0,0".to_string(), true, true));
        assert_eq!(
            drag(300, 1080 - 201 - 60),
            ("bottom-left:15.65,6".to_string(), false, true)
        );
    }

    #[test]
    fn resizing_keeps_the_opposite_corner_in_place() {
        let frame = (1920, 1080);
        let before = Layout::default().graph;
        let area = Area {
            x: 600,
            y: 400,
            width: 614,
            height: 194,
        };
        for corner in CORNERS {
            let mut element = before;
            let x = if corner.right { area.x + 921 } else { area.x - 307 };
            element.resize(&before, &area, corner, (x as f64, 500.0), frame);
            assert_eq!(element.scale, 1.5);
            let layout = Layout {
                graph: element,
                ..Layout::default()
            };
            let drawn = arrange(&layout, None, Some((921.0, 291.0)), frame).1.unwrap();
            let fixed = |area: &Area| {
                (
                    if corner.right { area.x } else { area.x + area.width },
                    if corner.bottom { area.y } else { area.y + area.height },
                )
            };
            let (one, two) = (fixed(&area), fixed(&drawn));
            assert!((one.0 - two.0).abs() <= 2 && (one.1 - two.1).abs() <= 2, "{corner:?}");
        }
        let mut element = before;
        element.resize(&before, &area, CORNERS[3], (9999.0, 0.0), frame);
        assert_eq!(element.scale, *Element::SCALE.end());
    }

    #[test]
    fn positions_read_back_what_they_write() {
        let parse = |text: &str| Position::parse(text, Layout::INFO_MARGIN);
        assert_eq!(parse("Top-Right"), parse("top-right:4,6"));
        assert_eq!(parse("center"), parse("center:0,0"));
        for text in ["top-left:4,6", "bottom:-12.5,3.25", "right:0,-40"] {
            assert_eq!(parse(text).unwrap().name(), text);
        }
        for text in ["", "middle", "top-left:4", "top:a,b", "top:NaN,0", "top:0,101"] {
            assert_eq!(parse(text), None, "{text}");
        }
    }
}
