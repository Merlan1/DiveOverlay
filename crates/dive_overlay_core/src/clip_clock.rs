//! Placing clips in time from the clocks a camera writes into each file.
//!
//! Pure arithmetic with no file access, so the browser build can use it too.

const DAY_SEC: f64 = 86_400.0;

/// A `tmcd` track's start value, as stored: a frame count, not a time of day.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Timecode {
    frames: u32,
    frame_sec: f64,
}

impl Timecode {
    /// `None` for frame 0, which is what a camera with an unset clock writes,
    /// and for a nonsensical frame duration.
    pub fn new(frames: u32, frame_sec: f64) -> Option<Self> {
        (frames > 0 && frame_sec.is_finite() && frame_sec > 0.0).then_some(Self { frames, frame_sec })
    }

    /// Real seconds since the counter's zero.
    ///
    /// At 30000/1001 fps the counter advances 29.97 times a second while its
    /// `HH:MM:SS:FF` label assumes 30, so the label loses 3.6 s per hour.
    /// Measured on 22 HERO clips spanning 4 h 21 min: label differences drift
    /// 15.9 s from `creation_time`, frame count times real frame duration
    /// stays within its one-second rounding.
    fn elapsed_sec(self) -> f64 {
        self.frames as f64 * self.frame_sec
    }

    /// How long the counter takes to wrap from 23:59:59 to 00:00:00.
    fn wrap_sec(self) -> f64 {
        DAY_SEC * (1.0 / self.frame_sec).round() * self.frame_sec
    }

    /// The time of day the label shows.
    fn label_sec(self) -> f64 {
        self.frames as f64 / (1.0 / self.frame_sec).round()
    }
}

/// When a clip started recording, by whichever clocks its file carries.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RecordingStart {
    /// `creation_time` as Unix seconds. Whole seconds only.
    pub creation_sec: Option<f64>,
    pub timecode: Option<Timecode>,
}

impl RecordingStart {
    /// How many seconds later than `base` this clip started recording, or
    /// `None` when the two files share no clock. A difference is never taken
    /// across the two clocks, which sit most of a minute apart.
    pub fn delta_from(&self, base: &RecordingStart) -> Option<f64> {
        let by_creation = self.creation_sec.zip(base.creation_sec).map(|(clip, base)| clip - base);
        let Some((clip, base)) = self.timecode.zip(base.timecode) else {
            return by_creation;
        };
        // The timecode has no date. `creation_time` says how many days apart
        // the clips are; without it, assume less than half a day.
        let raw = clip.elapsed_sec() - base.elapsed_sec();
        let wrap = base.wrap_sec();
        Some(raw + ((by_creation.unwrap_or(0.0) - raw) / wrap).round() * wrap)
    }

    /// Local wall-clock start, as seconds since 1970-01-01 00:00 *local*.
    ///
    /// `creation_time` is UTC while dive computers log local time. The
    /// timecode shows local time, so the two together give the camera's UTC
    /// offset; `fallback_utc_offset_sec` is used for files without one. Only
    /// good for telling dives apart, not for syncing: nobody sets a camera
    /// and a dive computer to the same second.
    pub fn local_start_sec(&self, fallback_utc_offset_sec: f64) -> Option<f64> {
        const QUARTER_HOUR: f64 = 900.0;
        let creation = self.creation_sec?;
        let offset = match self.timecode {
            Some(timecode) => {
                let diff = timecode.label_sec() - creation.rem_euclid(DAY_SEC);
                let wrapped = diff - (diff / DAY_SEC).round() * DAY_SEC;
                (wrapped / QUARTER_HOUR).round() * QUARTER_HOUR
            }
            None => fallback_utc_offset_sec,
        };
        Some(creation + offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NTSC: f64 = 1001.0 / 30000.0;

    fn at(h: u32, m: u32, s: u32, f: u32, creation_sec: Option<f64>) -> RecordingStart {
        RecordingStart {
            creation_sec,
            timecode: Timecode::new((h * 3600 + m * 60 + s) * 30 + f, NTSC),
        }
    }

    /// First and last clip of one real day: GX010044 and GX010065.
    #[test]
    fn ntsc_timecode_does_not_drift_from_creation_time() {
        let first = at(11, 51, 25, 1, Some(35527.0));
        let last = at(16, 12, 55, 5, Some(51233.0));
        let delta = last.delta_from(&first).unwrap();
        assert!((delta - 15706.0).abs() < 1.0, "{delta}");
        assert_eq!(first.delta_from(&last).unwrap(), -delta);
    }

    #[test]
    fn timecode_wraps_at_midnight() {
        let before = at(23, 59, 0, 0, None);
        let after = at(0, 1, 0, 0, None);
        assert!((after.delta_from(&before).unwrap() - 120.12).abs() < 0.01);
    }

    #[test]
    fn creation_time_resolves_days_the_timecode_cannot() {
        let monday = at(10, 0, 0, 0, Some(36_000.0));
        let tuesday = at(10, 0, 0, 0, Some(36_000.0 + 86_486.0));
        assert!((tuesday.delta_from(&monday).unwrap() - 86_486.4).abs() < 0.01);
    }

    #[test]
    fn clocks_are_never_mixed() {
        let creation_only = at(0, 0, 0, 0, Some(100.0));
        assert_eq!(creation_only.timecode, None);
        assert_eq!(at(1, 0, 0, 0, Some(150.0)).delta_from(&creation_only), Some(50.0));
        assert_eq!(at(1, 0, 0, 0, None).delta_from(&creation_only), None);
    }

    #[test]
    fn local_start_takes_the_utc_offset_from_the_timecode() {
        // 10:41:10 UTC, timecode 12:40:24 -> UTC+2, whatever the fallback.
        let clip = at(12, 40, 24, 19, Some(38_470.0));
        assert_eq!(clip.local_start_sec(0.0), Some(38_470.0 + 7200.0));
        let untimed = at(0, 0, 0, 0, Some(38_470.0));
        assert_eq!(untimed.local_start_sec(3600.0), Some(38_470.0 + 3600.0));
        // 23:30 UTC on day 0 is 01:30 local on day 1.
        assert_eq!(at(1, 30, 0, 0, Some(84_600.0)).local_start_sec(0.0), Some(91_800.0));
    }
}
