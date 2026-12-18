//! Sorting a pile of clips into the dives they were filmed on, and placing
//! each one within its dive.
//!
//! Pure logic with no file access, shared by the desktop GUI and the browser
//! app: the frontends read the files, fill in a [`ClipPlacement`] per clip and
//! call [`place_clips`] after every change.

use std::collections::HashMap;

use crate::clip_clock::RecordingStart;
use crate::csv_data::{dive_start_from_bytes, load_samples_from_bytes};
use crate::error::CoreError;
use crate::model::DiveSample;

/// How far outside a dive, by the clocks, a clip may lie and still be assigned
/// to it. Covers cameras and dive computers not agreeing on the time, without
/// reaching into the next dive.
const CLOCK_TOLERANCE_SEC: f64 = 120.0;

/// One dive's samples.
#[derive(Debug, Clone)]
pub struct DiveLog {
    pub samples: Vec<DiveSample>,
    /// Each sample's `elapsed_sec`, for lookups.
    pub times: Vec<f64>,
    /// Wall-clock start as seconds since 1970-01-01 00:00 *local*, if the CSV
    /// has date and time columns.
    pub start_local_sec: Option<f64>,
}

impl DiveLog {
    pub fn from_bytes(csv: &[u8], column_map: &HashMap<String, String>) -> Result<Self, CoreError> {
        let samples = load_samples_from_bytes(csv, column_map)?;
        // Dive logs also export one-line-per-dive summaries, whose `time` and
        // `maxdepth` columns pass for a single sample at, say, 13:50:12.
        if samples.len() < 2 {
            return Err(CoreError::Other(
                "It has only one sample, so it looks like a dive summary. Export the dive's samples (its profile) instead."
                    .to_string(),
            ));
        }
        Ok(Self {
            times: samples.iter().map(|s| s.elapsed_sec).collect(),
            samples,
            start_local_sec: dive_start_from_bytes(csv, column_map).map(|t| t.and_utc().timestamp() as f64),
        })
    }

    /// Dive-elapsed time of the last sample.
    pub fn end_sec(&self) -> f64 {
        self.times.last().copied().unwrap_or(0.0)
    }

    pub fn span(&self) -> DiveSpan {
        DiveSpan {
            start_local_sec: self.start_local_sec,
            end_sec: self.end_sec(),
        }
    }
}

/// The part of a [`DiveLog`] that placing clips needs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DiveSpan {
    pub start_local_sec: Option<f64>,
    pub end_sec: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClipSync {
    /// Dive-elapsed time at video second zero; see `ClipJob::dive_start_sec`.
    pub dive_start_sec: f64,
    /// Index of the hand-synced clip this was derived from, or `None` if this
    /// clip was itself synced by hand.
    pub from: Option<usize>,
}

/// Where a clip belongs: what its file says, what the user decided, and what
/// [`place_clips`] worked out from the two.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ClipPlacement {
    pub recording: RecordingStart,
    pub duration_sec: f64,
    /// UTC offset to assume for files that don't reveal their own.
    pub fallback_utc_offset_sec: f64,
    pub dive: Option<usize>,
    /// The user settled which dive this is (`None` included), so it's kept.
    pub dive_fixed: bool,
    pub sync: Option<ClipSync>,
}

impl ClipPlacement {
    pub fn is_synced_by_hand(&self) -> bool {
        self.sync.is_some_and(|sync| sync.from.is_none())
    }

    /// Whether the synced clip misses the logged dive entirely, which usually
    /// means a wrong sync point or the wrong dive.
    pub fn is_outside(&self, dive: &DiveSpan) -> bool {
        self.sync
            .is_some_and(|sync| sync.dive_start_sec + self.duration_sec < 0.0 || sync.dive_start_sec > dive.end_sec)
    }
}

/// Assigns every clip to a dive and derives the sync points that weren't set
/// by hand. Anything the user decided is kept, so this is safe to call after
/// any change. `dives` holds `None` for logs that couldn't be read, so the
/// caller's indices stay valid.
pub fn place_clips(dives: &[Option<DiveSpan>], clips: &mut [ClipPlacement], auto_sync: bool) {
    for clip in clips.iter_mut() {
        if !clip.dive_fixed {
            clip.dive = match_dive(dives, clip);
        }
    }
    for index in 0..clips.len() {
        if !clips[index].is_synced_by_hand() {
            clips[index].sync = if auto_sync { derive_sync(clips, index) } else { None };
        }
    }
}

/// The dive a clip was filmed on, by the camera's and dive computer's clocks.
/// Clips that fit none stay unassigned rather than being guessed at.
fn match_dive(dives: &[Option<DiveSpan>], clip: &ClipPlacement) -> Option<usize> {
    let usable = || dives.iter().enumerate().filter_map(|(i, dive)| Some((i, (*dive)?)));
    // With one dive there's nothing to tell apart, and the clocks may be unset.
    if usable().count() == 1 {
        return usable().next().map(|(i, _)| i);
    }
    let start = clip.recording.local_start_sec(clip.fallback_utc_offset_sec)?;
    let end = start + clip.duration_sec;
    usable()
        .filter_map(|(i, dive)| {
            let dive_start = dive.start_local_sec?;
            let gap = (dive_start - end).max(start - (dive_start + dive.end_sec)).max(0.0);
            Some((i, gap))
        })
        .filter(|&(_, gap)| gap <= CLOCK_TOLERANCE_SEC)
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(i, _)| i)
}

/// Places a clip by how long after (or before) the nearest hand-synced clip of
/// the same dive it was recorded. Nearest, so that a correction made late in
/// the dive moves the clips around it and not the ones already right.
fn derive_sync(clips: &[ClipPlacement], index: usize) -> Option<ClipSync> {
    let clip = &clips[index];
    clip.dive?;
    clips
        .iter()
        .enumerate()
        .filter(|(_, base)| base.dive == clip.dive && base.is_synced_by_hand())
        .filter_map(|(i, base)| Some((i, base.sync?, clip.recording.delta_from(&base.recording)?)))
        .min_by(|a, b| a.2.abs().total_cmp(&b.2.abs()))
        .map(|(i, base, delta)| ClipSync {
            dive_start_sec: base.dive_start_sec + delta,
            from: Some(i),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: f64 = 3600.0;

    /// Two one-hour dives, at 10:00 and 13:00 local.
    fn dives() -> Vec<Option<DiveSpan>> {
        [10.0, 13.0]
            .map(|hour| {
                Some(DiveSpan {
                    start_local_sec: Some(hour * HOUR),
                    end_sec: HOUR,
                })
            })
            .to_vec()
    }

    /// A one-minute clip recorded at `hour` (UTC and local alike).
    fn clip(hour: f64) -> ClipPlacement {
        ClipPlacement {
            recording: RecordingStart {
                creation_sec: Some(hour * HOUR),
                timecode: None,
            },
            duration_sec: 60.0,
            ..Default::default()
        }
    }

    fn by_hand(hour: f64, dive_start_sec: f64) -> ClipPlacement {
        ClipPlacement {
            sync: Some(ClipSync {
                dive_start_sec,
                from: None,
            }),
            ..clip(hour)
        }
    }

    #[test]
    fn clips_go_to_the_dive_they_were_filmed_on() {
        let mut clips = [clip(10.5), clip(13.5), clip(12.0), clip(9.96)];
        place_clips(&dives(), &mut clips, true);
        // 12:00 is between the dives; 09:57:36 ends 84 s before the first.
        assert_eq!(clips.map(|c| c.dive), [Some(0), Some(1), None, Some(0)]);
    }

    #[test]
    fn a_single_usable_dive_takes_every_clip() {
        let mut clips = [clip(2.0), ClipPlacement::default()];
        place_clips(&[None, dives()[0]], &mut clips, true);
        assert_eq!(clips.map(|c| c.dive), [Some(1), Some(1)]);
    }

    #[test]
    fn the_users_choice_of_dive_is_kept() {
        let mut clips = [clip(10.5), clip(10.5)];
        clips[0].dive = Some(1);
        clips[0].dive_fixed = true;
        clips[1].dive_fixed = true;
        place_clips(&dives(), &mut clips, true);
        assert_eq!(clips.map(|c| c.dive), [Some(1), None]);
    }

    #[test]
    fn auto_sync_stays_within_the_dive() {
        let mut clips = [by_hand(10.1, 400.0), clip(10.2), clip(13.5)];
        place_clips(&dives(), &mut clips, true);
        let derived = clips[1].sync.unwrap();
        assert!((derived.dive_start_sec - 760.0).abs() < 1e-6);
        assert_eq!(derived.from, Some(0));
        assert_eq!(clips[2].sync, None);

        place_clips(&dives(), &mut clips, false);
        assert_eq!(clips[1].sync, None);
        assert!(clips[0].is_synced_by_hand());
    }

    #[test]
    fn clips_follow_the_nearest_hand_synced_one() {
        let mut clips = [by_hand(10.0, 0.0), clip(10.1), clip(10.8), by_hand(10.9, 5000.0)];
        place_clips(&dives(), &mut clips, true);
        assert_eq!(clips[1].sync.unwrap().from, Some(0));
        assert_eq!(clips[2].sync.unwrap().from, Some(3));
        assert_eq!(clips[0].sync.unwrap().dive_start_sec, 0.0);
    }

    #[test]
    fn dive_summaries_are_rejected_with_an_explanation() {
        let summary = b"dive number,date,time,duration [min],maxdepth [m]\n49,2026-09-06,13:50:12,13:44,8.3\n";
        let err = DiveLog::from_bytes(summary, &HashMap::new()).unwrap_err();
        assert!(err.to_string().contains("dive summary"), "{err}");
    }
}
