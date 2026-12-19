//! Processing a whole day at once: collecting the files, grouping the placed
//! clips by dive, and rendering one dive after the other.
//!
//! Shared by the CLI and the GUI. Which clip belongs where is decided in
//! [`crate::dives`]; this is the part around it that touches files.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;

use crate::csv_data::{format_duration, format_signed_duration_precise, parse_column_map};
use crate::dives::{ClipPlacement, DiveLog, DiveSpan};
use crate::error::CoreError;
use crate::ffprobe::{probe_video, Rotation, VideoInfo};
use crate::import::{is_dive_xml, LOG_EXTENSIONS};
use crate::merge::{finish_merge, plan_merge, MergePlan};
use crate::model::ClipJob;
use crate::pipeline::{process_clip, OutputMode, ProcessingOptions};
use crate::sync::derive_output_path;

/// File extensions of the videos that can be added.
pub const VIDEO_EXTENSIONS: [&str; 2] = ["mp4", "mov"];

pub fn file_label(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default()
}

/// One dive of a log file. A log that can't be read is kept with the reason,
/// rather than disappearing.
pub struct LogEntry {
    pub path: PathBuf,
    /// Which of the file's dives this is, if it has several.
    pub label: Option<String>,
    pub log: Result<Arc<DiveLog>, String>,
}

impl LogEntry {
    /// One entry per dive in the file, or a single one with the error.
    pub fn load(path: &Path, column_map: &str) -> Vec<Self> {
        let logs = parse_column_map(column_map).and_then(|map| DiveLog::load_all(&std::fs::read(path)?, &map));
        let entry = |label, log| Self {
            path: path.to_path_buf(),
            label,
            log,
        };
        match logs {
            Ok(logs) => logs
                .into_iter()
                .map(|log| entry(log.label.clone(), Ok(Arc::new(log))))
                .collect(),
            Err(e) => vec![entry(None, Err(e.to_string()))],
        }
    }

    pub fn name(&self) -> String {
        match &self.label {
            Some(label) => format!("{}, dive {label}", file_label(&self.path)),
            None => file_label(&self.path),
        }
    }

    /// What to append to file names made from this dive.
    fn file_suffix(&self) -> String {
        let stem = self.path.file_stem().unwrap_or_default().to_string_lossy();
        match &self.label {
            Some(label) => format!("{stem}_{label}"),
            None => stem.to_string(),
        }
    }

    pub fn span(&self) -> Option<DiveSpan> {
        self.log.as_ref().ok().map(|log| log.span())
    }
}

/// Whether a path has one of these extensions, in any case.
pub fn has_extension(path: &Path, wanted: &[&str]) -> bool {
    path.extension()
        .is_some_and(|ext| wanted.iter().any(|wanted| ext.eq_ignore_ascii_case(wanted)))
}

/// What [`scan_folder`] found, sorted by name.
pub struct FolderContents {
    pub logs: Vec<PathBuf>,
    pub videos: Vec<PathBuf>,
    /// Videos left out because an earlier run wrote them next to their source.
    pub earlier_results: usize,
}

/// Finds every video and dive log in a folder, not looking into subfolders.
pub fn scan_folder(folder: &Path) -> Result<FolderContents, CoreError> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(folder)?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect();
    paths.sort();
    let with_extension = |wanted: &[&str]| -> Vec<PathBuf> {
        let matching = paths.iter().filter(|path| has_extension(path, wanted));
        matching.cloned().collect()
    };
    let mut videos = with_extension(&VIDEO_EXTENSIONS);
    let outputs: Vec<PathBuf> = videos
        .iter()
        .map(|path| derive_output_path(path, None))
        .flat_map(|output| [test_output_path(&output), output])
        .flat_map(|output| [output.with_extension(OutputMode::Transparent.extension()), output])
        .collect();
    let found = videos.len();
    videos.retain(|path| !outputs.contains(path));
    let mut logs = with_extension(&LOG_EXTENSIONS);
    logs.retain(|path| !has_extension(path, &["xml"]) || std::fs::read(path).is_ok_and(|bytes| is_dive_xml(&bytes)));
    Ok(FolderContents {
        logs,
        earlier_results: found - videos.len(),
        videos,
    })
}

/// A clip and where it belongs.
#[derive(Debug, Clone)]
pub struct BatchClip {
    pub video_path: PathBuf,
    pub output_path: PathBuf,
    pub placement: ClipPlacement,
    /// What the camera noted.
    pub noted_rotation: Rotation,
    /// What the user chose instead.
    pub rotation: Option<Rotation>,
}

/// Reads the clips' clocks and returns them in recording order, not placed
/// yet. A file that can't be read is kept; processing it reports why.
pub fn probe_clips(paths: Vec<PathBuf>) -> Vec<BatchClip> {
    let mut probed: Vec<(Option<i64>, String, BatchClip)> = paths
        .into_iter()
        .map(|video_path| {
            let info = probe_video(&video_path).ok();
            let recorded_at = info
                .as_ref()
                .and_then(|info| info.creation_time)
                .map(|t| t.timestamp_millis());
            let clip = BatchClip {
                noted_rotation: info.as_ref().map_or(Rotation::Original, VideoInfo::rotation),
                rotation: None,
                output_path: derive_output_path(&video_path, None),
                placement: info.map(|info| info.new_placement()).unwrap_or_default(),
                video_path,
            };
            (recorded_at, file_label(&clip.video_path), clip)
        })
        .collect();
    // Files whose timestamp could not be read fall back to name order
    // rather than being scattered through the list.
    probed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    probed.into_iter().map(|(_, _, clip)| clip).collect()
}

/// One dive's share of a run.
pub struct DiveRun {
    pub name: String,
    pub log: Arc<DiveLog>,
    pub jobs: Vec<ClipJob>,
    /// When set, the clips are joined into this one file and their
    /// individual outputs are demoted to scratch parts.
    pub merge_output: Option<PathBuf>,
}

/// Where one dive's combined video goes. With several dives the one path the
/// user picked gets each dive's name appended, numbered if two share it.
fn merge_output_for(chosen: &Path, suffix: &str, taken: &[PathBuf], several: bool) -> PathBuf {
    if !several {
        return chosen.to_path_buf();
    }
    let stem = chosen.file_stem().unwrap_or_default().to_string_lossy();
    let base = format!("{stem}_{suffix}");
    let mut candidate = chosen.with_file_name(format!("{base}.mp4"));
    let mut number = 2;
    while taken.contains(&candidate) {
        candidate = chosen.with_file_name(format!("{base}_{number}.mp4"));
        number += 1;
    }
    candidate
}

/// Groups the synced clips by dive. Also returns one line per clip for the
/// user: where it was placed, or why it's left out. `ClipPlacement::dive` is
/// an index into `logs`.
pub fn plan_runs(logs: &[LogEntry], clips: &[BatchClip], merge_output: Option<&Path>) -> (Vec<DiveRun>, Vec<String>) {
    let mut lines = Vec::new();
    for clip in clips {
        let name = file_label(&clip.video_path);
        let placement = &clip.placement;
        if placement.ambiguous {
            lines.push(format!("Skipped {name}: it fits several dives."));
        } else if placement.dive.is_none() {
            lines.push(format!("Skipped {name}: it matches no dive log."));
        } else if placement.sync.is_none() {
            let log = placement.dive.and_then(|dive| logs.get(dive));
            let guess = log.and_then(|log| Some((log.name(), placement.suggested_start_sec(&log.span()?)?)));
            let guess = guess.map_or(String::new(), |(log, start)| {
                let start = format_signed_duration_precise(start.round());
                format!(" The clocks say it starts at dive time {start} ({log}), but they can be minutes off.")
            });
            lines.push(format!("Skipped {name}: it isn't synced.{guess}"));
        }
    }

    let mut runs = Vec::new();
    let mut suffixes = Vec::new();
    for (index, log_entry) in logs.iter().enumerate() {
        let Ok(log) = &log_entry.log else { continue };
        let log_name = log_entry.name();
        let mut jobs = Vec::new();
        for clip in clips.iter().filter(|clip| clip.placement.dive == Some(index)) {
            let Some(sync) = clip.placement.sync else { continue };
            let name = file_label(&clip.video_path);
            lines.push(format!(
                "{name} -> starts at dive time {} ({log_name}{})",
                format_signed_duration_precise(sync.dive_start_sec),
                if sync.from.is_some() { ", auto-sync" } else { "" },
            ));
            if clip.placement.is_outside(&log.span()) {
                lines.push(format!(
                    "Warning: {name} lies outside the logged dive. Is it from a different dive?"
                ));
            } else if sync.dive_start_sec < 0.0 {
                lines.push(format!(
                    "Warning: {name} starts before dive time 0:00; its first frames will show no telemetry."
                ));
            }
            jobs.push(ClipJob {
                video_path: clip.video_path.clone(),
                output_path: clip.output_path.with_extension("mp4"),
                dive_start_sec: sync.dive_start_sec,
                video_start_utc: None,
                rotation: clip.rotation,
            });
        }
        if !jobs.is_empty() {
            suffixes.push(log_entry.file_suffix());
            runs.push(DiveRun {
                name: log_name,
                log: log.clone(),
                jobs,
                merge_output: None,
            });
        }
    }

    // Only now is it known whether the combined files need telling apart.
    if let Some(chosen) = merge_output {
        let mut taken = Vec::new();
        for suffix in &suffixes {
            taken.push(merge_output_for(chosen, suffix, &taken, suffixes.len() > 1));
        }
        for (run, path) in runs.iter_mut().zip(taken) {
            run.merge_output = Some(path);
        }
    }
    (runs, lines)
}

/// Reduces a run to one clip, for trying the settings out on an excerpt of it.
/// The result gets a name of its own, next to where the real one goes. Takes
/// the first clip if `video` is `None`.
pub fn test_run(runs: Vec<DiveRun>, video: Option<&Path>) -> Option<DiveRun> {
    let wanted = |job: &ClipJob| video.is_none_or(|video| job.video_path == video);
    runs.into_iter().find_map(|run| {
        let mut job = run.jobs.into_iter().find(wanted)?;
        job.output_path = test_output_path(&job.output_path);
        Some(DiveRun {
            jobs: vec![job],
            merge_output: None,
            ..run
        })
    })
}

/// Gives the files a run writes the extension that goes with the mode.
pub fn set_extension(runs: &mut [DiveRun], mode: OutputMode) {
    for run in runs {
        let outputs = run.jobs.iter_mut().map(|job| &mut job.output_path);
        for path in outputs.chain(&mut run.merge_output) {
            path.set_extension(mode.extension());
        }
    }
}

fn test_output_path(output: &Path) -> PathBuf {
    let stem = output.file_stem().unwrap_or_default().to_string_lossy();
    output.with_file_name(format!("{stem}_test.mp4"))
}

/// What [`process_runs`] reports while it works.
#[derive(Debug, Clone, PartialEq)]
pub enum BatchEvent {
    Log(String),
    Encoder {
        clip: usize,
        clips: usize,
        description: String,
    },
    /// Sent for every frame.
    Frames {
        /// Counted from 1, within the dive.
        clip: usize,
        clips: usize,
        done: u64,
        /// 0 if unknown. Only an estimate until `done` reaches it.
        total: u64,
        /// Set about ten times a second.
        fps: Option<f64>,
        /// How much of the whole run is done.
        percent: f32,
        /// Until every clip of the run is rendered, not counting the time to
        /// combine them. `None` until it can be told.
        remaining_sec: Option<f64>,
    },
    /// Joining a dive's clips. `total_sec` is 0 until known.
    Combining {
        done_sec: f64,
        total_sec: f64,
    },
}

/// Frame counts across the whole run, for one continuous progress bar.
struct RunProgress {
    started: Instant,
    clip_frames: HashMap<PathBuf, u64>,
    total_frames: u64,
    done_frames: u64,
    /// `None` if some clip doesn't say how long it is.
    remaining: Option<RemainingTime>,
}

impl RunProgress {
    fn percent(&self, extra_frames: u64) -> f32 {
        ((self.done_frames + extra_frames) as f64 * 100.0 / self.total_frames.max(1) as f64) as f32
    }
}

/// Estimates how long a run still takes from the frames done so far.
#[derive(Debug, Default)]
struct RemainingTime {
    /// When progress was last looked at and how far it was.
    last: Option<(f64, u64)>,
    frames_per_sec: f64,
    observed_sec: f64,
}

impl RemainingTime {
    /// Speed is averaged over about this long, so that the estimate follows a
    /// clip that renders slower without jumping at every hiccup.
    const SMOOTHING_SEC: f64 = 30.0;
    /// The first frames are slow (the encoder starts up) and say little.
    const WARM_UP_SEC: f64 = 3.0;

    /// `now_sec` is any clock that only runs forward.
    fn update(&mut self, now_sec: f64, done: u64, total: u64) -> Option<f64> {
        let Some((then_sec, done_before)) = self.last else {
            self.last = Some((now_sec, done));
            return None;
        };
        let elapsed = now_sec - then_sec;
        if elapsed >= 0.5 {
            let speed = done.saturating_sub(done_before) as f64 / elapsed;
            self.observed_sec += elapsed;
            // A plain average at first, so the start isn't overrated.
            let weight = elapsed / self.observed_sec.min(Self::SMOOTHING_SEC);
            self.frames_per_sec += (speed - self.frames_per_sec) * weight.min(1.0);
            self.last = Some((now_sec, done));
        }
        let known = self.observed_sec >= Self::WARM_UP_SEC && self.frames_per_sec > 0.0;
        known.then(|| total.saturating_sub(done) as f64 / self.frames_per_sec)
    }
}

/// `about 12:30 left`, in steps coarse enough not to flicker.
pub fn format_remaining(remaining_sec: f64) -> String {
    let step = match remaining_sec {
        sec if sec < 60.0 => 5.0,
        sec if sec < 600.0 => 10.0,
        _ => 60.0,
    };
    let rounded = (remaining_sec / step).ceil().max(1.0) * step;
    format!("about {} left", format_duration(rounded))
}

/// Renders every dive. `Ok(false)` means cancelled. A run can take hours, so
/// one broken file doesn't cost the rest of it: errors are reported as they
/// happen and summed up in the returned one.
pub fn process_runs(
    mut runs: Vec<DiveRun>,
    options: &ProcessingOptions,
    stop_flag: &Arc<AtomicBool>,
    mut events: impl FnMut(BatchEvent),
) -> Result<bool, String> {
    // Probed up front, so the progress covers the whole run, not each dive.
    let mut progress = RunProgress {
        started: Instant::now(),
        clip_frames: HashMap::new(),
        total_frames: 0,
        done_frames: 0,
        remaining: Some(RemainingTime::default()),
    };
    for job in runs.iter().flat_map(|run| &run.jobs) {
        // A clip that can't be read is reported when its turn comes.
        let info = probe_video(&job.video_path).ok();
        let estimated = info.and_then(|info| match options.excerpt {
            Some(excerpt) => excerpt.within(&info).ok().map(|excerpt| excerpt.frames(info.fps)),
            None => info.estimated_frames.filter(|frames| *frames > 0),
        });
        if estimated.is_none() {
            progress.remaining = None;
        }
        let frames = estimated.unwrap_or(1);
        progress.clip_frames.insert(job.video_path.clone(), frames);
        progress.total_frames += frames;
    }

    let mut failed = Vec::new();
    let total = runs.len();
    let several = total > 1;
    for run in &mut runs {
        if several {
            events(BatchEvent::Log(format!("Dive {}:", run.name)));
        }
        let run_frames: u64 = run.jobs.iter().map(|job| progress.clip_frames[&job.video_path]).sum();
        let frames_after = progress.done_frames + run_frames;
        match process_run(run, options, &mut progress, stop_flag, &mut events) {
            Ok(true) => {}
            Ok(false) => return Ok(false),
            Err(e) if several => {
                events(BatchEvent::Log(format!("Error: {e}")));
                failed.push(run.name.clone());
            }
            Err(e) => return Err(e),
        }
        progress.done_frames = frames_after;
    }
    if failed.is_empty() {
        Ok(true)
    } else {
        Err(format!(
            "{} of {total} dives had errors, see above: {}",
            failed.len(),
            failed.join("; ")
        ))
    }
}

/// Processes one dive's clips and combines them if asked to. A clip that
/// fails doesn't stop the dive's others, unless they were to be combined:
/// that video would have a hole in it.
fn process_run(
    run: &mut DiveRun,
    options: &ProcessingOptions,
    progress: &mut RunProgress,
    stop_flag: &Arc<AtomicBool>,
    events: &mut dyn FnMut(BatchEvent),
) -> Result<bool, String> {
    let DiveRun {
        log,
        jobs,
        merge_output,
        ..
    } = run;
    // `process_clip` takes two callbacks, and both report through this.
    let events = RefCell::new(events);
    let emit = |event: BatchEvent| (events.borrow_mut())(event);

    // Planning the merge both orders the jobs by dive time and redirects
    // them to scratch part files, so the loop below already writes the
    // parts in the order they will be joined.
    let plan = match &merge_output {
        Some(path) => Some(plan_merge(jobs, path).map_err(|e| e.to_string())?),
        None => None,
    };
    // A failed or cancelled merged run keeps its finished parts rather than
    // deleting them, so the message has to say where they ended up.
    let parts_note = |plan: Option<&MergePlan>| match plan {
        Some(plan) => format!("\nPartial results kept in: {}", plan.parts_dir.display()),
        None => String::new(),
    };

    let clips = jobs.len();
    let started = progress.started;
    let mut failed = Vec::new();
    for (index, job) in jobs.iter().enumerate() {
        let clip = index + 1;
        let name = file_label(&job.video_path);
        emit(BatchEvent::Log(format!(
            "[{clip}/{clips}] {name} -> {}",
            file_label(&job.output_path)
        )));

        let clip_total = progress.clip_frames[&job.video_path];
        let mut last_instant = Instant::now();
        let mut last_done: u64 = 0;
        let mut remaining = progress.remaining.take();
        let result = process_clip(
            job,
            &log.samples,
            &log.times,
            options,
            stop_flag,
            |done, total| {
                let expected = if total > 0 { total } else { clip_total };
                // The final call fires after the encoder has been awaited (mp4
                // finalization), so its elapsed time includes that wait, which
                // would read as a bogus last-moment slowdown.
                let is_final_call = total > 0 && done >= total;
                let elapsed = last_instant.elapsed().as_secs_f64();
                let fps = (!is_final_call && elapsed >= 0.1).then(|| done.saturating_sub(last_done) as f64 / elapsed);
                if fps.is_some() {
                    last_instant = Instant::now();
                    last_done = done;
                }
                // `total` and `clip_total` may differ; stay within the clip's share.
                let share = clip_total * done.min(expected) / expected;
                let remaining_sec = remaining.as_mut().and_then(|remaining| {
                    let now = started.elapsed().as_secs_f64();
                    remaining.update(now, progress.done_frames + share, progress.total_frames)
                });
                emit(BatchEvent::Frames {
                    clip,
                    clips,
                    done,
                    total,
                    fps,
                    percent: progress.percent(share),
                    remaining_sec,
                });
            },
            |info| {
                emit(BatchEvent::Encoder {
                    clip,
                    clips,
                    description: info.describe(),
                })
            },
        );
        progress.remaining = remaining;
        match result {
            Ok(true) => {}
            Ok(false) => {
                emit(BatchEvent::Log(format!(
                    "Cancelled: processing stopped.{}",
                    parts_note(plan.as_ref())
                )));
                return Ok(false);
            }
            Err(e) if plan.is_some() || clips == 1 => {
                return Err(format!("{name}: {e}{}", parts_note(plan.as_ref())));
            }
            Err(e) => {
                emit(BatchEvent::Log(format!("Error: {name}: {e}")));
                failed.push(name);
                progress.done_frames += clip_total;
                continue;
            }
        }
        progress.done_frames += clip_total;
        emit(BatchEvent::Log(format!(
            "[{clip}/{clips}] Done: {}",
            job.output_path.display()
        )));
    }

    if let (Some(plan), Some(merge_output)) = (&plan, &merge_output) {
        emit(BatchEvent::Log(format!(
            "Combining {clips} clip(s) into {}...",
            merge_output.display()
        )));
        emit(BatchEvent::Combining {
            done_sec: 0.0,
            total_sec: 0.0,
        });
        let mut last_sent = Instant::now();
        // The merge reports its position ten times a second, far more often
        // than a slowly moving display needs.
        let merged = finish_merge(
            plan,
            merge_output,
            options.mode,
            options,
            stop_flag,
            |done_sec, total_sec| {
                if total_sec <= 0.0 || (last_sent.elapsed().as_secs_f64() < 0.25 && done_sec < total_sec) {
                    return;
                }
                emit(BatchEvent::Combining {
                    done_sec: done_sec.min(total_sec),
                    total_sec,
                });
                last_sent = Instant::now();
            },
        )
        .map_err(|e| format!("{e}{}", parts_note(Some(plan))))?;
        if !merged {
            emit(BatchEvent::Log(format!(
                "Cancelled: combining stopped.{}",
                parts_note(Some(plan))
            )));
            return Ok(false);
        }
        emit(BatchEvent::Log(format!("Done: {}", merge_output.display())));
    }

    if failed.is_empty() {
        Ok(true)
    } else {
        Err(format!(
            "{} of {clips} clips failed: {}",
            failed.len(),
            failed.join(", ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remaining_time_settles_and_does_not_jump() {
        let mut remaining = RemainingTime::default();
        // 10 frames/s, with a hiccup of 2 s in which nothing happens.
        let mut done = 0;
        let mut shown = Vec::new();
        for tick in 0..120 {
            if !(60..64).contains(&tick) {
                done += 5;
            }
            shown.push(remaining.update(tick as f64 * 0.5, done, 2000));
        }
        assert!(shown[..6].iter().all(Option::is_none), "too early to tell");
        let shown: Vec<f64> = shown.into_iter().flatten().collect();
        assert!((shown[0] - 196.0).abs() < 3.0, "{}", shown[0]);
        for pair in shown.windows(2) {
            assert!(
                (pair[1] - pair[0]).abs() < 6.0,
                "jumped from {} to {}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn remaining_time_is_shown_in_coarse_steps() {
        assert_eq!(format_remaining(0.0), "about 00:05 left");
        assert_eq!(format_remaining(61.0), "about 01:10 left");
        assert_eq!(format_remaining(3601.0), "about 01:01:00 left");
    }
}
