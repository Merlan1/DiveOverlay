//! Sorting a pile of clips into the dives they were filmed on, and placing
//! each one within its dive.
//!
//! Pure logic with no file access, shared by the desktop GUI and the browser
//! app: the frontends read the files, fill in a [`ClipPlacement`] per clip and
//! call [`place_clips`] after every change.

use std::collections::HashMap;

use chrono::DateTime;

use crate::clip_clock::RecordingStart;
use crate::error::CoreError;
use crate::import::load_dives;
use crate::model::DiveSample;

/// How far outside a dive, by the clocks, a clip may lie and still be assigned
/// to it. Covers cameras and dive computers not agreeing on the time, without
/// reaching into the next dive.
const CLOCK_TOLERANCE_SEC: f64 = 120.0;

/// One dive's samples. A log file may hold several.
#[derive(Debug, Clone)]
pub struct DiveLog {
    /// Tells this dive from the others in its file: the dive number, else the
    /// start time or position. `None` if it's the only one. Safe to use in a
    /// file name.
    pub label: Option<String>,
    pub samples: Vec<DiveSample>,
    /// Each sample's `elapsed_sec`, for lookups.
    pub times: Vec<f64>,
    /// Wall-clock start as seconds since 1970-01-01 00:00 *local*, if the
    /// file has it.
    pub start_local_sec: Option<f64>,
}

impl DiveLog {
    /// Loads every dive in a log file; never returns an empty list.
    pub fn load_all(bytes: &[u8], column_map: &HashMap<String, String>) -> Result<Vec<Self>, CoreError> {
        let mut dives = load_dives(bytes, column_map)?;
        // Dive logs also export one-line-per-dive summaries, whose `time` and
        // `maxdepth` columns pass for a single sample at, say, 13:50:12.
        dives.retain(|dive| dive.samples.len() >= 2);
        if dives.is_empty() {
            return Err(CoreError::Other(
                "It has only one sample per dive, so it looks like a dive summary. Export the dives' samples (their profiles) instead."
                    .to_string(),
            ));
        }
        let several = dives.len() > 1;
        let mut logs: Vec<Self> = Vec::with_capacity(dives.len());
        for (i, dive) in dives.into_iter().enumerate() {
            let label = several.then(|| {
                let name = dive
                    .number
                    .or_else(|| dive.start.map(|start| start.format("%Y-%m-%d %H-%M").to_string()))
                    .unwrap_or_else(|| format!("#{}", i + 1));
                let safe = name.replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|'], "-");
                // Numbering can start over, for example with a new computer.
                if logs.iter().any(|log| log.label.as_ref() == Some(&safe)) {
                    format!("{safe} #{}", i + 1)
                } else {
                    safe
                }
            });
            logs.push(Self {
                label,
                times: dive.samples.iter().map(|s| s.elapsed_sec).collect(),
                samples: dive.samples,
                start_local_sec: dive.start.map(|t| t.and_utc().timestamp() as f64),
            });
        }
        Ok(logs)
    }

    /// Dive-elapsed time of the last sample.
    pub fn end_sec(&self) -> f64 {
        self.times.last().copied().unwrap_or(0.0)
    }

    /// When the dive was, for picking one out of a whole logbook.
    pub fn start_text(&self) -> Option<String> {
        let start = DateTime::from_timestamp(self.start_local_sec? as i64, 0)?;
        Some(start.format("%Y-%m-%d %H:%M").to_string())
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

impl DiveSpan {
    /// How far a clip lies outside the dive, 0 if they overlap. `None` if the
    /// log doesn't say when the dive was.
    fn gap_to(&self, clip_start_local_sec: f64, clip_duration_sec: f64) -> Option<f64> {
        let start = clip_start_local_sec - self.start_local_sec?;
        Some((-(start + clip_duration_sec)).max(start - self.end_sec).max(0.0))
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClipSync {
    /// Dive-elapsed time at video second zero; see `ClipJob::dive_start_sec`.
    pub dive_start_sec: f64,
    /// Index of the hand-synced clip this was derived from, possibly one from
    /// another dive, or `None` if this clip was itself synced by hand.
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
    /// Set while `dive` is `None` because several dives fit equally well.
    pub ambiguous: bool,
    pub sync: Option<ClipSync>,
}

impl ClipPlacement {
    pub fn is_synced_by_hand(&self) -> bool {
        self.sync.is_some_and(|sync| sync.from.is_none())
    }

    fn set_match(&mut self, matched: DiveMatch) {
        self.ambiguous = matched == DiveMatch::Several;
        self.dive = match matched {
            DiveMatch::One(dive) => Some(dive),
            DiveMatch::None | DiveMatch::Several => None,
        };
    }

    /// Whether the synced clip misses the logged dive entirely, which usually
    /// means a wrong sync point or the wrong dive.
    pub fn is_outside(&self, dive: &DiveSpan) -> bool {
        self.sync
            .is_some_and(|sync| sync.dive_start_sec + self.duration_sec < 0.0 || sync.dive_start_sec > dive.end_sec)
    }

    /// Where an unsynced clip would start if the camera's and the dive
    /// computer's clocks agreed. They rarely do (3 min 37 s apart on the
    /// footage this was built with), so this is only ever something to offer
    /// the user, never a sync point to apply.
    pub fn suggested_start_sec(&self, dive: &DiveSpan) -> Option<f64> {
        if self.sync.is_some() {
            return None;
        }
        let start = self.recording.local_start_sec(self.fallback_utc_offset_sec)?;
        // Far off means a clock was never set, and the guess is worthless.
        (dive.gap_to(start, self.duration_sec)? <= CLOCK_TOLERANCE_SEC).then_some(start - dive.start_local_sec?)
    }
}

/// Assigns every clip to a dive and derives the sync points that weren't set
/// by hand. Anything the user decided is kept, so this is safe to call after
/// any change. `dives` holds `None` for logs that couldn't be read, so the
/// caller's indices stay valid.
pub fn place_clips(dives: &[Option<DiveSpan>], clips: &mut [ClipPlacement], auto_sync: bool) {
    for clip in clips.iter_mut().filter(|clip| clip.dive_fixed) {
        clip.ambiguous = false;
    }
    // Hand-synced clips first: they tell how far the clocks are apart, which
    // the others are then matched with. A sync point is a time in one
    // particular dive, so a clip that has both keeps that dive.
    for clip in clips.iter_mut().filter(|clip| clip.is_synced_by_hand()) {
        if !clip.dive_fixed && clip.dive.is_none() {
            let start = clip.recording.local_start_sec(clip.fallback_utc_offset_sec);
            clip.set_match(match_dive(dives, start, clip.duration_sec));
        }
    }
    for index in 0..clips.len() {
        let clip = &clips[index];
        if !clip.dive_fixed && !clip.is_synced_by_hand() {
            let start = dive_clock_start(dives, clips, index)
                .or_else(|| clip.recording.local_start_sec(clip.fallback_utc_offset_sec));
            let matched = match_dive(dives, start, clip.duration_sec);
            clips[index].set_match(matched);
        }
    }
    for index in 0..clips.len() {
        if !clips[index].is_synced_by_hand() {
            clips[index].sync = if auto_sync {
                derive_sync(dives, clips, index)
            } else {
                None
            };
        }
    }
}

fn dive_start(dives: &[Option<DiveSpan>], dive: Option<usize>) -> Option<f64> {
    dives.get(dive?).copied().flatten()?.start_local_sec
}

/// When a clip started recording by the *dive computer's* clock, going by the
/// nearest hand-synced clip of any dive. However far the camera's clock is
/// off, it's off by the same amount for both clips.
fn dive_clock_start(dives: &[Option<DiveSpan>], clips: &[ClipPlacement], index: usize) -> Option<f64> {
    clips
        .iter()
        .filter(|base| base.is_synced_by_hand())
        .filter_map(|base| {
            let dive = dives.get(base.dive?).copied().flatten()?;
            // A sync point that misses its own dive is most likely a typo, and
            // mustn't drag the clips around it out of theirs.
            if base.is_outside(&dive) {
                return None;
            }
            let base_start = dive.start_local_sec? + base.sync?.dive_start_sec;
            Some((base_start, clips[index].recording.delta_from(&base.recording)?))
        })
        .min_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
        .map(|(base_start, delta)| base_start + delta)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum DiveMatch {
    None,
    One(usize),
    Several,
}

/// The dive a clip was filmed on, given its wall-clock start. Clips that fit
/// none, or several, are left to the user rather than being guessed at.
fn match_dive(dives: &[Option<DiveSpan>], start_local_sec: Option<f64>, duration_sec: f64) -> DiveMatch {
    let usable = || dives.iter().enumerate().filter_map(|(i, dive)| Some((i, (*dive)?)));
    // With one dive there's nothing to tell apart, and the clocks may be unset.
    if usable().count() == 1 {
        return usable().next().map_or(DiveMatch::None, |(i, _)| DiveMatch::One(i));
    }
    let Some(start) = start_local_sec else {
        return DiveMatch::None;
    };
    let mut near: Vec<(usize, DiveSpan, f64)> = usable()
        .filter_map(|(i, dive)| Some((i, dive, dive.gap_to(start, duration_sec)?)))
        .filter(|&(_, _, gap)| gap <= CLOCK_TOLERANCE_SEC)
        .collect();
    // A dive the clip falls into beats one it merely comes close to.
    if near.iter().any(|&(_, _, gap)| gap == 0.0) {
        near.retain(|&(_, _, gap)| gap == 0.0);
    }
    match near.first() {
        None => DiveMatch::None,
        // The same dive loaded twice, say on its own and in a file with the
        // whole day, is no reason to ask.
        Some(&(i, dive, _)) if near.iter().all(|&(_, other, _)| other == dive) => DiveMatch::One(i),
        Some(_) => DiveMatch::Several,
    }
}

/// Places a clip by how long after (or before) the nearest hand-synced clip it
/// was recorded. Nearest, so that a correction made late in the dive moves the
/// clips around it and not the ones already right.
///
/// Clips of the same dive always win: across dives, the time between the two
/// dive starts comes in as well, which logs only give in whole seconds.
fn derive_sync(dives: &[Option<DiveSpan>], clips: &[ClipPlacement], index: usize) -> Option<ClipSync> {
    let clip = &clips[index];
    clip.dive?;
    clips
        .iter()
        .enumerate()
        .filter(|(_, base)| base.is_synced_by_hand())
        .filter_map(|(i, base)| {
            let delta = clip.recording.delta_from(&base.recording)?;
            let other_dive = base.dive != clip.dive;
            let between_dives = if other_dive {
                dive_start(dives, clip.dive)? - dive_start(dives, base.dive)?
            } else {
                0.0
            };
            let sync = ClipSync {
                dive_start_sec: base.sync?.dive_start_sec + delta - between_dives,
                from: Some(i),
            };
            Some((other_dive, delta.abs(), sync))
        })
        .min_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)))
        .map(|(_, _, sync)| sync)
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
    fn clips_that_fit_several_dives_are_left_to_the_user() {
        // A buddy's log overlaps the first dive's second half.
        let mut overlapping = dives();
        overlapping.push(Some(DiveSpan {
            start_local_sec: Some(10.5 * HOUR),
            end_sec: HOUR,
        }));
        let mut clips = [clip(10.2), clip(10.7), clip(11.2), clip(12.0)];
        place_clips(&overlapping, &mut clips, true);
        assert_eq!(clips.map(|c| c.dive), [Some(0), None, Some(2), None]);
        assert_eq!(clips.map(|c| c.ambiguous), [false, true, false, false]);

        // Settled once the user picks one, or the other log is gone.
        clips[1].dive = Some(2);
        clips[1].dive_fixed = true;
        place_clips(&overlapping, &mut clips, true);
        assert_eq!((clips[1].dive, clips[1].ambiguous), (Some(2), false));
        clips[1].dive_fixed = false;
        place_clips(&dives(), &mut clips, true);
        assert_eq!((clips[1].dive, clips[1].ambiguous), (Some(0), false));
    }

    #[test]
    fn the_same_dive_loaded_twice_is_not_ambiguous() {
        let twice = [dives(), dives()].concat();
        let mut clips = [clip(10.5), clip(13.5)];
        place_clips(&twice, &mut clips, true);
        assert_eq!(clips.map(|c| c.dive), [Some(0), Some(1)]);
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
    fn auto_sync_follows_the_recording_times() {
        let mut clips = [by_hand(10.1, 400.0), clip(10.2)];
        place_clips(&dives(), &mut clips, true);
        let derived = clips[1].sync.unwrap();
        assert!((derived.dive_start_sec - 760.0).abs() < 1e-6);
        assert_eq!(derived.from, Some(0));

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

    /// The camera runs 200 s ahead: at 10:06 by its clock the dive computer
    /// read 160 s, not 360.
    #[test]
    fn one_synced_clip_places_every_dive() {
        let mut clips = [by_hand(10.1, 160.0), clip(13.5), clip(13.6)];
        place_clips(&dives(), &mut clips, true);
        assert_eq!(clips.map(|c| c.dive), [Some(0), Some(1), Some(1)]);
        for (clip, expected) in clips[1..].iter().zip([1600.0, 1960.0]) {
            let sync = clip.sync.unwrap();
            assert!((sync.dive_start_sec - expected).abs() < 1e-6, "{sync:?}");
            assert_eq!(sync.from, Some(0));
        }

        // The dive's own sync point wins, though the other is nearer in time.
        let mut clips = [by_hand(10.99, 3564.0), clip(13.01), by_hand(16.0, 10700.0)];
        let mut near = dives();
        near[1].as_mut().unwrap().end_sec = 4.0 * HOUR;
        place_clips(&near, &mut clips, true);
        assert_eq!(clips[1].sync.unwrap().from, Some(2));
    }

    #[test]
    fn logs_without_a_date_are_not_synced_across() {
        let mut undated = dives();
        undated[1].as_mut().unwrap().start_local_sec = None;
        let mut clips = [by_hand(10.1, 160.0), clip(13.5)];
        clips[1].dive = Some(1);
        clips[1].dive_fixed = true;
        place_clips(&undated, &mut clips, true);
        assert_eq!(clips[1].sync, None);
        assert_eq!(clips[1].suggested_start_sec(&undated[1].unwrap()), None);
    }

    #[test]
    fn the_clock_offset_corrects_the_matching() {
        // By the camera this is 200 s after the first dive ended.
        let late = clip(11.0 + 200.0 / HOUR);
        let mut clips = [clip(10.1), late];
        place_clips(&dives(), &mut clips, true);
        assert_eq!(clips[1].dive, None);

        let mut clips = [by_hand(10.1, 160.0), late];
        place_clips(&dives(), &mut clips, true);
        assert_eq!(clips[1].dive, Some(0));
    }

    #[test]
    fn a_hand_synced_clip_keeps_the_dive_it_was_synced_in() {
        let mut clips = [by_hand(13.5, 100.0)];
        clips[0].dive = Some(0);
        place_clips(&dives(), &mut clips, true);
        assert_eq!(clips[0].dive, Some(0));
    }

    #[test]
    fn clocks_only_suggest_a_start() {
        let mut clips = [clip(10.1), clip(2.0)];
        let one_dive = [dives()[0]];
        place_clips(&one_dive, &mut clips, true);
        assert_eq!(clips.map(|c| c.sync), [None, None]);
        let suggested = clips[0].suggested_start_sec(&one_dive[0].unwrap()).unwrap();
        assert!((suggested - 360.0).abs() < 1e-6);
        // Eight hours off is an unset clock, not a suggestion.
        assert_eq!(clips[1].suggested_start_sec(&one_dive[0].unwrap()), None);
    }

    #[test]
    fn dive_summaries_are_rejected_with_an_explanation() {
        let summary = b"dive number,date,time,duration [min],maxdepth [m]\n49,2026-09-06,13:50:12,13:44,8.3\n";
        let err = DiveLog::load_all(summary, &HashMap::new()).unwrap_err();
        assert!(err.to_string().contains("dive summary"), "{err}");
        let two = b"dive number,date,time,maxdepth [m]\n49,2026-09-06,13:50:12,8.3\n50,2026-09-06,15:11:06,9\n";
        let err = DiveLog::load_all(two, &HashMap::new()).unwrap_err();
        assert!(err.to_string().contains("dive summary"), "{err}");
    }

    #[test]
    fn dives_of_one_file_get_distinct_labels() {
        let labels = |csv: &str| -> Vec<Option<String>> {
            let logs = DiveLog::load_all(csv.as_bytes(), &HashMap::new()).unwrap();
            logs.into_iter().map(|log| log.label).collect()
        };
        assert_eq!(labels("dive number,sample time,depth\n7,0:02,1\n7,0:04,2\n"), [None]);
        assert_eq!(
            labels("dive number,sample time,depth\n1/a,0:02,1\n1/a,0:04,2\n8,0:02,3\n8,0:04,4\n"),
            [Some("1-a".to_string()), Some("8".to_string())]
        );
        assert_eq!(
            labels("date,time,sample time,depth\n2026-09-06,12:00,0:02,1\n2026-09-06,12:00,0:04,2\n2026-09-06,15:00,0:02,1\n2026-09-06,15:00,0:04,2\n"),
            [Some("2026-09-06 12-00".to_string()), Some("2026-09-06 15-00".to_string())]
        );
    }
}
