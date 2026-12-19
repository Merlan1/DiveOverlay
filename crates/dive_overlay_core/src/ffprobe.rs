use std::collections::HashMap;
use std::path::Path;

use chrono::{DateTime, Local, NaiveDateTime, Offset, Utc};
use serde::Deserialize;

use crate::clip_clock::{RecordingStart, Timecode};
use crate::dives::ClipPlacement;
use crate::error::CoreError;
use crate::tools::command;

#[derive(Debug, Deserialize)]
struct FfprobeOutput {
    #[serde(default)]
    streams: Vec<StreamInfo>,
    format: Option<FormatInfo>,
}

#[derive(Debug, Deserialize)]
struct StreamInfo {
    codec_type: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    pix_fmt: Option<String>,
    color_range: Option<String>,
    color_space: Option<String>,
    color_primaries: Option<String>,
    color_transfer: Option<String>,
    r_frame_rate: Option<String>,
    avg_frame_rate: Option<String>,
    nb_frames: Option<String>,
    duration: Option<String>,
    #[serde(default)]
    side_data_list: Vec<SideData>,
    #[serde(default)]
    tags: HashMap<String, String>,
}

/// Only the "Display Matrix" entry is of interest: its `rotation` (in
/// degrees, e.g. 90/-90/180) tells us that ffmpeg's decoder will auto-rotate
/// the frames, so their pixel dimensions differ from the stream's coded
/// `width`/`height` for +-90 degree rotations. ffprobe reports `rotation`
/// as a number; it is read as f64 so both `90` and `-90.0` deserialize.
#[derive(Debug, Deserialize)]
struct SideData {
    side_data_type: Option<String>,
    rotation: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct FormatInfo {
    duration: Option<String>,
    #[serde(default)]
    tags: HashMap<String, String>,
}

/// How a file says its colors are to be read, by ffmpeg's names. `None` where
/// it doesn't say.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ColorTags {
    pub space: Option<String>,
    pub primaries: Option<String>,
    pub transfer: Option<String>,
}

impl ColorTags {
    fn of(stream: &StreamInfo) -> Self {
        // RGB footage reaches the encoder as YUV, so its tags no longer fit.
        if stream.color_space.as_deref() == Some("gbr") {
            return Self::default();
        }
        let known = |tag: &Option<String>| tag.clone().filter(|tag| tag != "unknown" && tag != "reserved");
        Self {
            space: known(&stream.color_space),
            primaries: known(&stream.color_primaries),
            transfer: known(&stream.color_transfer),
        }
    }

    /// An ffmpeg filter that labels the frames with these tags, or `None` if
    /// there are none. The encoder options of the same name won't do: ffmpeg
    /// converts the picture to match `-colorspace`.
    pub fn filter(&self) -> Option<String> {
        let params: Vec<String> = [
            ("colorspace", &self.space),
            ("color_primaries", &self.primaries),
            ("color_trc", &self.transfer),
        ]
        .into_iter()
        .filter_map(|(name, tag)| Some(format!("{name}={}", tag.as_ref()?)))
        .collect();
        (!params.is_empty()).then(|| format!("setparams={}", params.join(":")))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct VideoInfo {
    /// Pixel dimensions of the frames ffmpeg's decoder will actually emit,
    /// i.e. already swapped for clips carrying a +-90 degree rotation tag
    /// (phone/action-cam portrait footage), which ffmpeg auto-rotates on
    /// decode. The container's coded `width`/`height` would be wrong for
    /// sizing raw frame buffers in that case.
    pub width: u32,
    pub height: u32,
    /// Rotation in degrees from the stream's display matrix (0 when absent).
    pub rotation_deg: i32,
    /// Frame rate the decode/encode pipeline runs at. Prefers ffprobe's
    /// `avg_frame_rate` (frames / duration) over `r_frame_rate`, which for
    /// variable-frame-rate sources is the timebase-derived *maximum* rate
    /// and can be far above the real average.
    pub fps: f64,
    /// Estimate only (from `nb_frames`, falling back to duration*fps) -- an
    /// unreliable value for mp4/mov, same as the original's tolerance of
    /// `CAP_PROP_FRAME_COUNT`. Must only be used for progress-bar display,
    /// never as a decode loop's termination condition.
    pub estimated_frames: Option<u64>,
    pub creation_time: Option<DateTime<Utc>>,
    /// Start-of-recording timecode from the file's `tmcd` track, as the
    /// seconds since local midnight its label shows. GoPro (and most
    /// action/cinema cameras) count frames here continuously, at frame
    /// resolution -- whereas `creation_time` is quantized to whole
    /// seconds, so this is the more precise of the two clocks for measuring
    /// how far apart two clips of the same dive started.
    ///
    /// `None` when the file has no timecode or the camera's clock was never
    /// set (`00:00:00:00`). Being a time of *day*, it carries no date and
    /// wraps at midnight -- callers comparing two clips must handle that.
    pub timecode_sec: Option<f64>,
    /// Real seconds that pass per second of `timecode_sec`: 1.001 for a
    /// non-drop timecode on NTSC-rate footage (29.97 etc.), otherwise 1. See
    /// `timecode_rate`.
    pub timecode_rate: f64,
    /// Container/stream duration in seconds, when ffprobe reports one.
    /// Independent of `estimated_frames` (which derives from `nb_frames`
    /// first) -- used for sizing subtitle-cue generation, where we need the
    /// actual runtime rather than a frame-count estimate.
    pub duration_sec: Option<f64>,
    /// Whether the decoder's luma/chroma samples span the full 0..255 range
    /// rather than the broadcast-legal 16..235 / 16..240.
    ///
    /// This is *not* cosmetic metadata: the overlay is drawn straight into
    /// the decoded planes, so its black and white points have to match the
    /// picture's. Writing Y=255 for white into limited-range footage clips
    /// into illegal super-white, and writing Y=235 into full-range footage
    /// gives visibly dull, grey "white" text. GoPro records full range
    /// (`yuvj420p` / `color_range=pc`), so both cases occur in practice.
    ///
    /// Read from `color_range`, falling back to the deprecated-but-still-
    /// emitted `yuvj*` pixel format names, which mean the same thing.
    pub full_range: bool,
    /// Carried over to the exported file, or players have to guess them.
    pub color_tags: ColorTags,
    /// Whether the file carries at least one audio stream. Merging needs it:
    /// clips with and without audio cannot be joined by a stream copy, and
    /// the re-encode path has to synthesize silence for the silent ones.
    pub has_audio: bool,
}

impl VideoInfo {
    /// The clip's clocks in the form the placement logic works with. Turns
    /// the timecode label ffprobe prints back into the frame count it came
    /// from; `timecode_rate` carries what the label lost.
    pub fn recording_start(&self) -> RecordingStart {
        let nominal_fps = self.fps.round().max(1.0);
        RecordingStart {
            creation_sec: self.creation_time.map(|t| t.timestamp_millis() as f64 / 1000.0),
            timecode: self.timecode_sec.and_then(|label| {
                Timecode::new((label * nominal_fps).round() as u32, self.timecode_rate / nominal_fps)
            }),
        }
    }

    /// A placement for a clip the user hasn't decided anything about yet.
    pub fn new_placement(&self) -> ClipPlacement {
        let fallback_utc_offset_sec = self
            .creation_time
            .map_or(0, |t| t.with_timezone(&Local).offset().fix().local_minus_utc());
        ClipPlacement {
            recording: self.recording_start(),
            duration_sec: self.duration_sec.unwrap_or(0.0),
            fallback_utc_offset_sec: fallback_utc_offset_sec as f64,
            ..Default::default()
        }
    }
}

/// Fails fast with a clear message if ffmpeg/ffprobe aren't on PATH, instead
/// of letting every downstream `Command::spawn` fail with an opaque ENOENT.
pub fn ensure_ffmpeg_available() -> Result<(), CoreError> {
    if which::which("ffmpeg").is_err() {
        return Err(CoreError::Ffmpeg(
            "ffmpeg was not found. Please install it and add it to PATH.".to_string(),
        ));
    }
    if which::which("ffprobe").is_err() {
        return Err(CoreError::Ffprobe(
            "ffprobe was not found. Please install it and add it to PATH.".to_string(),
        ));
    }
    Ok(())
}

fn parse_frame_rate(value: &str) -> Option<f64> {
    let (num, den) = value.split_once('/')?;
    let num: f64 = num.parse().ok()?;
    let den: f64 = den.parse().ok()?;
    if den == 0.0 {
        return None;
    }
    Some(num / den)
}

/// Tries a handful of datetime formats since ffprobe's `creation_time`
/// format varies slightly by camera/firmware (fractional seconds
/// present/absent, `Z` vs explicit offset).
pub fn parse_creation_time(text: &str) -> Result<DateTime<Utc>, CoreError> {
    let text = text.trim();

    if let Ok(dt) = DateTime::parse_from_rfc3339(text) {
        return Ok(dt.with_timezone(&Utc));
    }

    let normalized = text.replace('Z', "+00:00");
    if normalized != text {
        if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
            return Ok(dt.with_timezone(&Utc));
        }
    }

    for fmt in ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(text, fmt) {
            return Ok(DateTime::from_naive_utc_and_offset(naive, Utc));
        }
    }

    Err(CoreError::Ffprobe(format!("Unknown creation_time format: {text}")))
}

/// Parses an `HH:MM:SS:FF` (or `;FF` for drop-frame) SMPTE timecode into
/// seconds since midnight, using `nominal_fps` for the frames field.
///
/// The frames field is counted at the *nominal* rate (30 for 30000/1001
/// footage), hence the caller rounding its real fps. The result is what the
/// label says, not real time; see `timecode_rate` for the difference.
///
/// `00:00:00:00` returns `None`: that is what a camera with an unset clock
/// writes, and treating it as "midnight" would place the clip 12 hours from
/// every real timecode.
pub fn parse_timecode_seconds(text: &str, nominal_fps: f64) -> Option<f64> {
    let text = text.trim();
    let parts: Vec<&str> = text.split([':', ';']).collect();
    if parts.len() != 4 {
        return None;
    }
    let hours: u32 = parts[0].parse().ok()?;
    let minutes: u32 = parts[1].parse().ok()?;
    let seconds: u32 = parts[2].parse().ok()?;
    let frames: u32 = parts[3].parse().ok()?;
    if hours > 23 || minutes > 59 || seconds > 59 {
        return None;
    }
    if hours == 0 && minutes == 0 && seconds == 0 && frames == 0 {
        return None;
    }
    let fps = if nominal_fps.is_finite() && nominal_fps >= 1.0 {
        nominal_fps
    } else {
        30.0
    };
    Some((hours * 3600 + minutes * 60 + seconds) as f64 + frames as f64 / fps)
}

/// Real seconds that pass while `timecode`'s label advances by one second.
///
/// Cameras keep one frame counter running across clips rather than stamping
/// each clip from a clock. At 30000/1001 fps that counter advances 29.97
/// times a second, but a non-drop label turns every 30 frames into a second
/// and so falls 3.6 s behind per hour. Measured on 22 HERO clips spanning
/// 4 h 21 min: label differences drift 15.9 s from `creation_time`, corrected
/// ones stay within its one-second rounding.
///
/// Drop-frame labels (written with a `;`) skip numbers to make up for exactly
/// this, and integer frame rates never had the problem.
fn timecode_rate(timecode: &str, fps: f64) -> f64 {
    const NTSC: f64 = 1001.0 / 1000.0;
    let is_ntsc = (fps.round() / fps - NTSC).abs() < 1e-4;
    if is_ntsc && !timecode.contains(';') {
        NTSC
    } else {
        1.0
    }
}

fn parse_ffprobe_json(bytes: &[u8]) -> Result<VideoInfo, CoreError> {
    let parsed: FfprobeOutput = serde_json::from_slice(bytes)?;

    let video_stream = parsed
        .streams
        .iter()
        .find(|s| s.codec_type.as_deref() == Some("video"))
        .ok_or_else(|| CoreError::Ffprobe("No video stream found".to_string()))?;

    let coded_width = video_stream.width.unwrap_or(0);
    let coded_height = video_stream.height.unwrap_or(0);

    let rotation_deg = video_stream
        .side_data_list
        .iter()
        .find(|sd| sd.side_data_type.as_deref() == Some("Display Matrix"))
        .and_then(|sd| sd.rotation)
        .map(|r| r.round() as i32)
        .unwrap_or(0);
    let swaps_dimensions = (rotation_deg.rem_euclid(180)) == 90;
    let (width, height) = if swaps_dimensions {
        (coded_height, coded_width)
    } else {
        (coded_width, coded_height)
    };

    let valid_rate = |s: &str| parse_frame_rate(s).filter(|f| f.is_finite() && *f > 0.0);
    let fps = video_stream
        .avg_frame_rate
        .as_deref()
        .and_then(valid_rate)
        .or_else(|| video_stream.r_frame_rate.as_deref().and_then(valid_rate))
        .unwrap_or(30.0);

    let estimated_frames = video_stream
        .nb_frames
        .as_deref()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n > 0)
        .or_else(|| {
            let duration = video_stream
                .duration
                .as_deref()
                .or_else(|| parsed.format.as_ref().and_then(|f| f.duration.as_deref()))
                .and_then(|s| s.parse::<f64>().ok())?;
            Some((duration * fps).round() as u64)
        });

    let creation_time = parsed
        .format
        .as_ref()
        .and_then(|f| f.tags.get("creation_time"))
        .and_then(|s| parse_creation_time(s).ok());

    // The timecode tag is normally written to every stream (video, audio
    // and the `tmcd` track itself), but only the video stream's nominal
    // frame rate is meaningful for the frames field, so prefer that one and
    // fall back to whichever other stream carries it.
    let nominal_fps = fps.round();
    let timecode = video_stream
        .tags
        .get("timecode")
        .or_else(|| parsed.streams.iter().find_map(|s| s.tags.get("timecode")))
        .or_else(|| parsed.format.as_ref().and_then(|f| f.tags.get("timecode")));
    let timecode_sec = timecode.and_then(|tc| parse_timecode_seconds(tc, nominal_fps));
    let timecode_rate = timecode.map_or(1.0, |tc| timecode_rate(tc, fps));

    let duration_sec = video_stream
        .duration
        .as_deref()
        .or_else(|| parsed.format.as_ref().and_then(|f| f.duration.as_deref()))
        .and_then(|s| s.parse::<f64>().ok());

    let has_audio = parsed.streams.iter().any(|s| s.codec_type.as_deref() == Some("audio"));

    let full_range = video_stream.color_range.as_deref() == Some("pc")
        || video_stream
            .pix_fmt
            .as_deref()
            .is_some_and(|fmt| fmt.starts_with("yuvj"));

    Ok(VideoInfo {
        width,
        height,
        rotation_deg,
        full_range,
        color_tags: ColorTags::of(video_stream),
        fps,
        estimated_frames,
        creation_time,
        timecode_sec,
        timecode_rate,
        duration_sec,
        has_audio,
    })
}

/// How far the recorded picture is turned to be shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rotation {
    Original,
    Clockwise,
    Counterclockwise,
    Half,
}

pub const ROTATIONS: [Rotation; 4] = [
    Rotation::Original,
    Rotation::Clockwise,
    Rotation::Counterclockwise,
    Rotation::Half,
];

impl Rotation {
    pub fn parse(name: &str) -> Option<Self> {
        ROTATIONS.into_iter().find(|rotation| rotation.as_str() == name)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Rotation::Original => "original",
            Rotation::Clockwise => "90cw",
            Rotation::Counterclockwise => "90ccw",
            Rotation::Half => "180",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Rotation::Original => "Original",
            Rotation::Clockwise => "90\u{b0} clockwise",
            Rotation::Counterclockwise => "90\u{b0} counterclockwise",
            Rotation::Half => "180\u{b0}",
        }
    }

    /// As in a file's display matrix, which counts counterclockwise.
    pub(crate) fn tag_deg(self) -> i32 {
        match self {
            Rotation::Original => 0,
            Rotation::Clockwise => -90,
            Rotation::Counterclockwise => 90,
            Rotation::Half => 180,
        }
    }

    fn from_tag(deg: i32) -> Self {
        match deg.rem_euclid(360) {
            45..=134 => Rotation::Counterclockwise,
            135..=224 => Rotation::Half,
            225..=314 => Rotation::Clockwise,
            _ => Rotation::Original,
        }
    }

    /// The ffmpeg filter that turns the picture.
    pub(crate) fn filter(self) -> Option<&'static str> {
        match self {
            Rotation::Original => None,
            Rotation::Clockwise => Some("transpose=clock"),
            Rotation::Counterclockwise => Some("transpose=cclock"),
            Rotation::Half => Some("hflip,vflip"),
        }
    }

    fn swaps_dimensions(self) -> bool {
        matches!(self, Rotation::Clockwise | Rotation::Counterclockwise)
    }
}

impl VideoInfo {
    /// What the camera noted about how it was held. Under water that's often
    /// wrong.
    pub fn rotation(&self) -> Rotation {
        Rotation::from_tag(self.rotation_deg)
    }

    /// The same clip with the rotation the user chose, if any, in place of the
    /// camera's.
    pub fn rotated(mut self, chosen: Option<Rotation>) -> Self {
        if let Some(chosen) = chosen {
            if chosen.swaps_dimensions() != self.rotation().swaps_dimensions() {
                std::mem::swap(&mut self.width, &mut self.height);
            }
            self.rotation_deg = chosen.tag_deg();
        }
        self
    }
}

pub fn probe_video(video_path: &Path) -> Result<VideoInfo, CoreError> {
    let output = command("ffprobe")
        .args(["-v", "error", "-print_format", "json", "-show_streams", "-show_format"])
        .arg(video_path)
        .output()
        .map_err(|e| CoreError::Ffprobe(format!("Failed to start ffprobe: {e}")))?;

    if !output.status.success() {
        return Err(CoreError::Ffprobe(String::from_utf8_lossy(&output.stderr).to_string()));
    }

    parse_ffprobe_json(&output.stdout)
}

pub fn get_video_creation_time_utc(video_path: &Path) -> Result<DateTime<Utc>, CoreError> {
    let info = probe_video(video_path)?;
    info.creation_time
        .ok_or_else(|| CoreError::Ffprobe(format!("No creation_time in MP4: {}", video_path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    const FIXTURE_JSON: &str = r#"
    {
        "streams": [
            {
                "codec_type": "video",
                "width": 1280,
                "height": 720,
                "r_frame_rate": "30/1",
                "nb_frames": "150",
                "duration": "5.000000"
            },
            {
                "codec_type": "audio"
            }
        ],
        "format": {
            "duration": "5.000000",
            "tags": {
                "creation_time": "2025-07-05T15:30:00.000000Z"
            }
        }
    }
    "#;

    #[test]
    fn color_tags_leave_out_what_the_file_does_not_say() {
        let tags = |fields: &str| {
            let json = format!(r#"{{"streams":[{{"codec_type":"video","width":64,"height":64{fields}}}]}}"#);
            parse_ffprobe_json(json.as_bytes()).unwrap().color_tags.filter()
        };
        assert_eq!(tags(""), None);
        assert_eq!(tags(r#","color_space":"unknown","color_primaries":"reserved""#), None);
        assert_eq!(tags(r#","color_space":"gbr","color_primaries":"bt709""#), None);
        assert_eq!(
            tags(r#","color_space":"bt2020nc","color_transfer":"arib-std-b67""#).unwrap(),
            "setparams=colorspace=bt2020nc:color_trc=arib-std-b67"
        );
    }

    #[test]
    fn parses_fixture_json() {
        let info = parse_ffprobe_json(FIXTURE_JSON.as_bytes()).unwrap();
        assert_eq!(info.width, 1280);
        assert_eq!(info.height, 720);
        assert_eq!(info.fps, 30.0);
        assert_eq!(info.estimated_frames, Some(150));
        assert!(info.creation_time.is_some());
        assert!(info.has_audio);
    }

    #[test]
    fn falls_back_to_duration_times_fps_when_nb_frames_missing() {
        let json = r#"{
            "streams": [{"codec_type":"video","width":640,"height":480,"r_frame_rate":"25/1","duration":"2.000000"}],
            "format": {"tags": {}}
        }"#;
        let info = parse_ffprobe_json(json.as_bytes()).unwrap();
        assert_eq!(info.estimated_frames, Some(50));
        assert!(info.creation_time.is_none());
        assert!(!info.has_audio);
    }

    #[test]
    fn swaps_dimensions_for_90_degree_rotation_tag() {
        let json = r#"{
            "streams": [{
                "codec_type":"video","width":1920,"height":1080,"r_frame_rate":"30/1",
                "side_data_list":[{"side_data_type":"Display Matrix","displaymatrix":"...","rotation":-90}]
            }],
            "format": {}
        }"#;
        let info = parse_ffprobe_json(json.as_bytes()).unwrap();
        assert_eq!((info.width, info.height), (1080, 1920));
        assert_eq!(info.rotation_deg, -90);

        let json_180 = json.replace("\"rotation\":-90", "\"rotation\":180");
        let info = parse_ffprobe_json(json_180.as_bytes()).unwrap();
        assert_eq!((info.width, info.height), (1920, 1080));
        assert_eq!(info.rotation_deg, 180);
    }

    #[test]
    fn prefers_avg_frame_rate_over_r_frame_rate() {
        // VFR-style source: r_frame_rate is the timebase-derived maximum,
        // avg_frame_rate the real frames/duration.
        let json = r#"{
            "streams": [{"codec_type":"video","width":64,"height":48,"r_frame_rate":"30/1","avg_frame_rate":"14/1"}],
            "format": {}
        }"#;
        let info = parse_ffprobe_json(json.as_bytes()).unwrap();
        assert_eq!(info.fps, 14.0);

        let json_bad_avg = json.replace("\"avg_frame_rate\":\"14/1\"", "\"avg_frame_rate\":\"0/0\"");
        let info = parse_ffprobe_json(json_bad_avg.as_bytes()).unwrap();
        assert_eq!(info.fps, 30.0);
    }

    #[test]
    fn probes_rotated_synthetic_clip_with_decoder_dimensions() {
        let dir = std::env::temp_dir().join("dive_overlay_ffprobe_test");
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("probe_rotated.mp4");

        let status = Command::new("ffmpeg")
            .args(["-y", "-f", "lavfi", "-i", "testsrc=size=64x48:rate=10:duration=1"])
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
            .arg(&clip)
            .status()
            .expect("failed to run ffmpeg");
        assert!(status.success());
        let rotated = dir.join("probe_rotated_90.mp4");
        let status = Command::new("ffmpeg")
            .args(["-y", "-display_rotation", "90", "-i"])
            .arg(&clip)
            .args(["-c", "copy"])
            .arg(&rotated)
            .status()
            .expect("failed to run ffmpeg");
        assert!(status.success());

        let info = probe_video(&rotated).unwrap();
        assert_eq!((info.width, info.height), (48, 64));
        assert_eq!(info.rotation_deg.abs(), 90);
    }

    #[test]
    fn parses_tolerant_creation_time_variants() {
        assert!(parse_creation_time("2025-07-05T15:30:00.000000Z").is_ok());
        assert!(parse_creation_time("2025-07-05T15:30:00+00:00").is_ok());
        assert!(parse_creation_time("2025-07-05 15:30:00").is_ok());
        assert!(parse_creation_time("not-a-date").is_err());
    }

    #[test]
    fn parses_timecode_at_the_nominal_frame_rate() {
        // The HERO11 footage this was built against: 29.97 fps rounds to a
        // nominal 30 for the frames field.
        let tc = parse_timecode_seconds("12:40:24:19", 30.0).unwrap();
        assert!((tc - (12.0 * 3600.0 + 40.0 * 60.0 + 24.0 + 19.0 / 30.0)).abs() < 1e-6);

        // Drop-frame notation uses a semicolon before the frames field.
        assert_eq!(parse_timecode_seconds("01:00:00;00", 30.0), Some(3600.0));

        // An unset camera clock writes all zeroes; treating that as midnight
        // would place the clip 12 hours from every real timecode.
        assert_eq!(parse_timecode_seconds("00:00:00:00", 30.0), None);

        assert_eq!(parse_timecode_seconds("not a timecode", 30.0), None);
        assert_eq!(parse_timecode_seconds("10:00:00", 30.0), None);
        assert_eq!(parse_timecode_seconds("25:00:00:00", 30.0), None);
    }

    #[test]
    fn reads_the_start_timecode_from_a_real_clip() {
        let dir = std::env::temp_dir().join("dive_overlay_ffprobe_test_timecode");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tc.mp4");

        let status = std::process::Command::new("ffmpeg")
            .args(["-y", "-f", "lavfi", "-i", "testsrc=size=64x64:rate=30:duration=1"])
            .args(["-timecode", "12:40:24:19"])
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success());

        let info = probe_video(&path).unwrap();
        let tc = info.timecode_sec.expect("no timecode read back");
        assert!((tc - (12.0 * 3600.0 + 40.0 * 60.0 + 24.0 + 19.0 / 30.0)).abs() < 0.05);
    }

    #[test]
    fn ffmpeg_and_ffprobe_are_available() {
        // This machine has ffmpeg installed specifically to support this port;
        // fail loudly (not skip) if that regresses.
        ensure_ffmpeg_available().expect("ffmpeg/ffprobe should be installed and on PATH");
    }

    #[test]
    fn probes_a_real_synthetic_clip() {
        let dir = std::env::temp_dir().join("dive_overlay_ffprobe_test");
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("probe_test.mp4");

        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=64x64:rate=10:duration=1",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&clip)
            .status()
            .expect("failed to run ffmpeg");
        assert!(status.success());

        let info = probe_video(&clip).unwrap();
        assert_eq!(info.width, 64);
        assert_eq!(info.height, 64);
        assert!((info.fps - 10.0).abs() < 0.01);
    }

    #[test]
    fn only_non_drop_ntsc_timecodes_run_slow() {
        let ntsc = 30000.0 / 1001.0;
        assert_eq!(timecode_rate("12:40:24:19", ntsc), 1.001);
        assert_eq!(timecode_rate("12:40:24:19", 24000.0 / 1001.0), 1.001);
        assert_eq!(timecode_rate("12:40:24;19", ntsc), 1.0);
        assert_eq!(timecode_rate("12:40:24:19", 30.0), 1.0);
        assert_eq!(timecode_rate("12:40:24:19", 25.0), 1.0);
    }
}
