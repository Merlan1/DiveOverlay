use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;

use dive_overlay_core::csv_data::{
    format_duration, format_signed_duration_precise, parse_column_map, parse_duration_to_seconds, parse_fields,
};
use dive_overlay_core::dives::{place_clips, ClipPlacement, ClipSync, DiveLog, DiveSpan};
use dive_overlay_core::ffprobe::probe_video;
use dive_overlay_core::merge::{finish_merge, plan_merge, MergePlan};
use dive_overlay_core::overlay::{build_overlay_lines, draw_depth_graph, draw_overlay, OverlayCache};
use dive_overlay_core::pipeline::{
    extract_frame_at, process_clip, Codec, EncoderInfo, OutputMode, OutputResolution, Preset, ProcessingOptions,
    OUTPUT_RESOLUTIONS,
};
use dive_overlay_core::sync::derive_output_path;
use dive_overlay_core::{ClipJob, RgbImage};

mod update_check;
use update_check::UpdateStatus;

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1000.0, 700.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Dive Data Overlay",
        options,
        Box::new(|cc| {
            let mut app = App::default();
            let (tx, rx) = std::sync::mpsc::channel();
            app.update_rx = Some(rx);
            update_check::spawn_check(tx, cc.egui_ctx.clone());
            Ok(Box::new(app))
        }),
    )
}

#[derive(Clone)]
struct ClipEntry {
    video_path: PathBuf,
    /// For a hand-synced clip, the video half of its sync point. Otherwise
    /// just the position the preview shows.
    video_sync_sec: f64,
    /// The dive time read off the computer at `video_sync_sec`. Empty until
    /// the user syncs this clip by hand.
    csv_sync_mmss: String,
    output_path: PathBuf,
    /// Which dive the clip belongs to and where in it, kept up to date by
    /// `App::update_clips`. `placement.dive` indexes `App::logs`.
    placement: ClipPlacement,
}

impl ClipEntry {
    /// Dive time of the frame at `video_sync_sec`. An unsynced clip is shown
    /// as if the dive began with it.
    fn preview_dive_sec(&self) -> f64 {
        self.placement.sync.map_or(0.0, |sync| sync.dive_start_sec) + self.video_sync_sec
    }
}

/// One dive of a log file the user added. A log that can't be read stays in
/// the list with the reason, rather than disappearing.
struct LogEntry {
    path: PathBuf,
    /// Which of the file's dives this is, if it has several.
    label: Option<String>,
    log: Result<Arc<DiveLog>, String>,
}

impl LogEntry {
    /// One entry per dive in the file, or a single one with the error.
    fn load(path: &Path, column_map: &str) -> Vec<Self> {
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

    fn name(&self) -> String {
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

    fn span(&self) -> Option<DiveSpan> {
        self.log.as_ref().ok().map(|log| log.span())
    }
}

fn file_label(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default()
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

/// One dive's share of a run.
struct DiveRun {
    name: String,
    log: Arc<DiveLog>,
    jobs: Vec<ClipJob>,
    /// When set, the clips are joined into this one file and their
    /// individual outputs are demoted to scratch parts.
    merge_output: Option<PathBuf>,
}

/// Everything the background worker needs for one run, bundled up so a new
/// setting doesn't mean threading another positional argument through the
/// spawn site.
struct WorkerConfig {
    dives: Vec<DiveRun>,
    options: ProcessingOptions,
}

enum WorkerEvent {
    Log(String),
    Progress(f32),
    /// Replaces the label next to the Start button. Used for phases that
    /// are not per-frame processing (combining clips), which would
    /// otherwise leave the UI reading "Processing..." with a still bar.
    Status(String),
    Fps(f64),
    Encoder(String),
    /// `Ok(true)` = every clip finished, `Ok(false)` = stopped early via the
    /// cancel flag (the partial output is still a valid file), `Err` = failed.
    Done(Result<bool, String>),
}

/// The per-clip editor. Clips are only ever *added* in bulk (see
/// `add_clips_bulk`), so this dialog exists solely to edit one existing
/// entry -- hence a plain index rather than an optional one.
struct ClipDialogState {
    editing_index: usize,
    video: String,
    video_sync: String,
    csv_sync: String,
    output: String,
    error: Option<String>,
}

impl ClipDialogState {
    fn new_edit(idx: usize, entry: &ClipEntry) -> Self {
        Self {
            editing_index: idx,
            video: entry.video_path.display().to_string(),
            video_sync: format!("{}", entry.video_sync_sec),
            csv_sync: entry.csv_sync_mmss.clone(),
            output: entry.output_path.display().to_string(),
            error: None,
        }
    }

    /// The edited clip, still without a placement: that depends on the file,
    /// which may have changed.
    fn validate(&self) -> Result<ClipEntry, String> {
        let video = self.video.trim();
        if video.is_empty() {
            return Err("Please select a video file.".to_string());
        }
        let output = self.output.trim();
        if output.is_empty() {
            return Err("Please specify an output path.".to_string());
        }
        let video_sync_sec: f64 = self
            .video_sync
            .trim()
            .parse()
            .map_err(|_| "Video sync must be a number.".to_string())?;
        if !self.csv_sync.trim().is_empty() {
            parse_duration_to_seconds(self.csv_sync.trim()).map_err(|e| format!("CSV sync invalid: {e}"))?;
        }

        Ok(ClipEntry {
            video_path: PathBuf::from(video),
            video_sync_sec,
            csv_sync_mmss: self.csv_sync.trim().to_string(),
            output_path: PathBuf::from(output),
            placement: ClipPlacement::default(),
        })
    }
}

struct PreviewState {
    clip_index: usize,
    /// The decoded frame *without* the overlay drawn on it. Typing in the
    /// CSV sync field redraws the info box straight from this, so only
    /// moving the video position pays for another ffmpeg seek and decode.
    frame: RgbImage,
    texture: egui::TextureHandle,
    size: egui::Vec2,
    lines: Vec<String>,
    /// Clip length, so the scrub buttons can't walk off the end of the
    /// video into an opaque "could not read a frame" error.
    duration_sec: f64,
    /// The clip's dive, cached alongside the frame.
    log: Arc<DiveLog>,
    /// Edit buffer for the CSV sync field. Half-typed values like `1:` are
    /// held here and only written back to the clip once they parse.
    csv_sync_edit: String,
    csv_sync_error: Option<String>,
}

/// Applies one scrub step to a video sync point, keeping it inside the clip.
/// `duration_sec` of 0 means ffprobe didn't report one, in which case only
/// the lower bound is enforced.
fn scrubbed_video_sync(current: f64, delta: f64, duration_sec: f64) -> f64 {
    let moved = current + delta;
    if duration_sec > 0.0 {
        // A hair short of the end: seeking to exactly the duration lands
        // past the last frame and decodes nothing.
        moved.clamp(0.0, (duration_sec - 0.05).max(0.0))
    } else {
        moved.max(0.0)
    }
}

struct App {
    logs: Vec<LogEntry>,
    fields: String,
    codec: String,
    preset: String,
    hw_accel: bool,
    column_map: String,
    resolution: OutputResolution,
    show_graph: bool,
    interpolate: bool,
    mode: OutputMode,
    merge_enabled: bool,
    merge_output: String,
    auto_sync: bool,
    entries: Vec<ClipEntry>,
    selected: Option<usize>,
    status: String,
    progress: f32,
    fps: f64,
    encoder_info: String,
    log_lines: Vec<String>,
    running: bool,
    cancel_flag: Arc<AtomicBool>,
    worker_rx: Option<Receiver<WorkerEvent>>,
    worker_handle: Option<JoinHandle<()>>,
    dialog: Option<ClipDialogState>,
    preview: Option<PreviewState>,
    update_rx: Option<Receiver<UpdateStatus>>,
    update_available: Option<(String, String)>,
}

impl Default for App {
    fn default() -> Self {
        Self {
            logs: Vec::new(),
            fields: "time,depth,temp,pressure,hr".to_string(),
            codec: "auto".to_string(),
            preset: "veryfast".to_string(),
            hw_accel: true,
            column_map: String::new(),
            resolution: OutputResolution::Original,
            show_graph: false,
            interpolate: false,
            mode: OutputMode::Overlay,
            merge_enabled: false,
            merge_output: String::new(),
            auto_sync: true,
            entries: Vec::new(),
            selected: None,
            status: "Ready".to_string(),
            progress: 0.0,
            fps: 0.0,
            encoder_info: String::new(),
            log_lines: Vec::new(),
            running: false,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            worker_rx: None,
            worker_handle: None,
            dialog: None,
            preview: None,
            update_rx: None,
            update_available: None,
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_worker(&ctx);
        self.poll_update_check();

        egui::Panel::top("general").show(ui, |ui| {
            self.ui_update_banner(ui);
            self.ui_general(ui);
            self.ui_multi_clip(ui);
        });
        egui::Panel::bottom("execution").show(ui, |ui| {
            self.ui_execution(ui, &ctx);
        });
        egui::CentralPanel::default().show(ui, |ui| {
            self.ui_clip_table(ui);
        });

        self.ui_clip_dialog(&ctx);
        self.ui_preview_window(&ctx);

        if self.running {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
    }
}

impl App {
    fn poll_worker(&mut self, ctx: &egui::Context) {
        let mut done = None;
        if let Some(rx) = &self.worker_rx {
            while let Ok(event) = rx.try_recv() {
                match event {
                    WorkerEvent::Log(line) => self.log_lines.push(line),
                    WorkerEvent::Progress(p) => self.progress = p,
                    WorkerEvent::Status(text) => self.status = text,
                    WorkerEvent::Fps(f) => self.fps = f,
                    WorkerEvent::Encoder(desc) => self.encoder_info = desc,
                    WorkerEvent::Done(result) => done = Some(result),
                }
            }
        }
        if let Some(result) = done {
            self.running = false;
            self.worker_rx = None;
            if let Some(handle) = self.worker_handle.take() {
                let _ = handle.join();
            }
            match result {
                Ok(true) => {
                    self.status = "Done".to_string();
                    self.progress = 100.0;
                }
                Ok(false) => {
                    self.status = "Cancelled".to_string();
                    self.fps = 0.0;
                }
                Err(e) => {
                    self.status = "Error".to_string();
                    self.log_lines.push(format!("Error: {e}"));
                }
            }
            ctx.request_repaint();
        }
    }

    fn poll_update_check(&mut self) {
        let Some(rx) = &self.update_rx else { return };
        let Ok(status) = rx.try_recv() else { return };
        self.update_rx = None;
        match status {
            UpdateStatus::Available { version, url } => {
                self.update_available = Some((version, url));
            }
            UpdateStatus::UpToDate => {}
            UpdateStatus::Error(e) => {
                self.log_lines.push(format!("Update check failed: {e}"));
            }
        }
    }

    fn ui_update_banner(&mut self, ui: &mut egui::Ui) {
        let Some((version, url)) = &self.update_available else {
            return;
        };
        ui.horizontal(|ui| {
            ui.colored_label(
                egui::Color32::from_rgb(184, 92, 0),
                format!("New version available: {version}"),
            );
            ui.hyperlink_to("Download", url);
        });
        ui.separator();
    }

    fn ui_general(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Dive Data Overlay");
            let button = ui.button("Add folder...");
            if button
                .on_hover_text("Adds all videos and dive logs in a folder")
                .clicked()
            {
                if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                    self.add_folder(&folder);
                }
            }
        });
        ui.horizontal(|ui| {
            ui.label("Dive logs (CSV):");
            if ui.button("Add logs...").clicked() {
                if let Some(paths) = rfd::FileDialog::new().add_filter("CSV", &["csv"]).pick_files() {
                    self.add_logs(paths);
                }
            }
            ui.checkbox(&mut self.interpolate, "Interpolate between samples");
        });
        self.ui_log_list(ui);
        ui.horizontal(|ui| {
            ui.label("Fields (time,depth,temp,pressure,hr):");
            ui.text_edit_singleline(&mut self.fields);
        });
        ui.horizontal(|ui| {
            ui.label("Column mapping (e.g. time=TIME,depth=Depth):");
            // On leaving the field, not per keystroke: half a mapping would
            // make every log unreadable for a moment.
            if ui.text_edit_singleline(&mut self.column_map).lost_focus() {
                self.reload_logs();
            }
        });
        ui.horizontal(|ui| {
            ui.label("Mode:");
            egui::ComboBox::from_id_salt("mode")
                .selected_text(match self.mode {
                    OutputMode::Overlay => "Overlay (burned-in)",
                    OutputMode::Subtitles => "Subtitles (toggle on/off)",
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.mode, OutputMode::Overlay, "Overlay (burned-in)");
                    ui.selectable_value(&mut self.mode, OutputMode::Subtitles, "Subtitles (toggle on/off)");
                });

            ui.add_enabled_ui(self.mode == OutputMode::Overlay, |ui| {
                ui.checkbox(&mut self.show_graph, "Show depth profile");
            });
        });
        let subtitle_mode = self.mode == OutputMode::Subtitles;
        ui.horizontal(|ui| {
            // Subtitle mode re-muxes losslessly, so there is nothing to
            // resize -- greyed out for the same reason as codec and preset.
            ui.add_enabled_ui(!subtitle_mode, |ui| {
                ui.label("Resolution:");
                egui::ComboBox::from_id_salt("resolution")
                    .selected_text(self.resolution.label())
                    .show_ui(ui, |ui| {
                        for opt in OUTPUT_RESOLUTIONS {
                            ui.selectable_value(&mut self.resolution, opt, opt.label());
                        }
                    });
            })
            .response
            .on_hover_text(
                "Downscales the output. Footage already at or below the chosen size is left                  untouched, and the aspect ratio is always preserved. Smaller frames encode                  much faster, and can bring a hardware encoder into range that the original                  resolution was too large for.",
            );
        });
        ui.horizontal(|ui| {
            ui.add_enabled_ui(!subtitle_mode, |ui| {
                ui.label("Codec:");
                egui::ComboBox::from_id_salt("codec")
                    .selected_text(self.codec.clone())
                    .show_ui(ui, |ui| {
                        for opt in ["auto", "avc1", "H264", "hevc", "mp4v", "XVID", "MJPG"] {
                            ui.selectable_value(&mut self.codec, opt.to_string(), opt);
                        }
                    });

                let hw_applies = Codec::parse(&self.codec).is_some_and(Codec::supports_preset);
                ui.add_enabled_ui(hw_applies, |ui| {
                    ui.label("Preset:");
                    egui::ComboBox::from_id_salt("preset")
                        .selected_text(self.preset.clone())
                        .show_ui(ui, |ui| {
                            for opt in [
                                "ultrafast",
                                "superfast",
                                "veryfast",
                                "faster",
                                "fast",
                                "medium",
                                "slow",
                                "slower",
                                "veryslow",
                                "placebo",
                            ] {
                                ui.selectable_value(&mut self.preset, opt.to_string(), opt);
                            }
                        });
                });
            });
        });
        ui.horizontal(|ui| {
            ui.add_enabled_ui(!subtitle_mode, |ui| {
                let hw_applies = Codec::parse(&self.codec).is_some_and(Codec::supports_preset);
                ui.add_enabled_ui(hw_applies, |ui| {
                    ui.checkbox(&mut self.hw_accel, "Hardware acceleration (if available)");
                });
            });
        });
        if subtitle_mode {
            ui.label("Note: subtitle mode copies video/audio losslessly and additionally writes a .srt file next to the output.");
        }
        if !self.encoder_info.is_empty() {
            ui.label(format!("Encoder: {}", self.encoder_info));
        }
    }

    fn ui_log_list(&mut self, ui: &mut egui::Ui) {
        let mut remove = None;
        egui::ScrollArea::vertical()
            .id_salt("logs")
            .max_height(90.0)
            .show(ui, |ui| {
                for (i, entry) in self.logs.iter().enumerate() {
                    ui.horizontal(|ui| {
                        if ui.small_button("Remove").clicked() {
                            remove = Some(i);
                        }
                        ui.strong(entry.name());
                        match &entry.log {
                            Ok(log) => {
                                let length = format_duration(log.end_sec());
                                ui.label(format!("{length} long, {} samples", log.samples.len()));
                            }
                            Err(e) => {
                                ui.colored_label(egui::Color32::RED, format!("Couldn't read this. {e}"));
                            }
                        }
                    });
                }
            });
        if let Some(index) = remove {
            self.remove_log(index);
        }
    }

    fn add_logs(&mut self, paths: Vec<PathBuf>) {
        for path in paths {
            if !self.logs.iter().any(|entry| entry.path == path) {
                self.logs.extend(LogEntry::load(&path, &self.column_map));
            }
        }
        self.update_clips();
    }

    /// Adds every video and CSV in a folder, leaving out subfolders and the
    /// videos an earlier run put there.
    fn add_folder(&mut self, folder: &Path) {
        let files = match std::fs::read_dir(folder) {
            Ok(entries) => entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.is_file()),
            Err(e) => {
                self.log_lines
                    .push(format!("Error: couldn't read {}: {e}", folder.display()));
                return;
            }
        };
        let mut paths: Vec<PathBuf> = files.collect();
        paths.sort();
        let with_extension = |wanted: &[&str]| -> Vec<PathBuf> {
            let matches = |path: &&PathBuf| {
                path.extension()
                    .is_some_and(|ext| wanted.iter().any(|wanted| ext.eq_ignore_ascii_case(wanted)))
            };
            paths.iter().filter(matches).cloned().collect()
        };
        let logs = with_extension(&["csv"]);
        let videos = with_extension(&["mp4", "mov"]);
        let outputs: Vec<PathBuf> = videos.iter().map(|path| derive_output_path(path, None)).collect();
        let (earlier, videos): (Vec<_>, Vec<_>) = videos.into_iter().partition(|path| outputs.contains(path));

        if logs.is_empty() && videos.is_empty() {
            self.log_lines
                .push(format!("No videos or dive logs found in {}.", folder.display()));
            return;
        }
        if !earlier.is_empty() {
            self.log_lines
                .push(format!("Left out {} video(s) made by an earlier run.", earlier.len()));
        }
        self.add_logs(logs);
        self.add_clips(videos);
    }

    /// Re-reads every log, picking up a changed column mapping or file.
    /// Entries stay where they are, since clips refer to them by index.
    fn reload_logs(&mut self) {
        let mut files: HashMap<PathBuf, Vec<LogEntry>> = HashMap::new();
        let mut added = Vec::new();
        for entry in &mut self.logs {
            let dives = files
                .entry(entry.path.clone())
                .or_insert_with(|| LogEntry::load(&entry.path, &self.column_map));
            // The only entry of its file takes whatever is in there now. With
            // several entries, dives that match none were removed by the user.
            if entry.label.is_none() {
                *entry = dives.remove(0);
                added.append(dives);
                continue;
            }
            match dives.iter().position(|dive| dive.label == entry.label) {
                Some(i) => *entry = dives.swap_remove(i),
                None => {
                    let unreadable = dives.first().and_then(|dive| dive.log.as_ref().err());
                    entry.log = Err(unreadable
                        .cloned()
                        .unwrap_or_else(|| "The file no longer contains this dive.".to_string()));
                }
            }
        }
        self.logs.extend(added);
        self.update_clips();
    }

    fn remove_log(&mut self, index: usize) {
        self.logs.remove(index);
        for entry in &mut self.entries {
            let Some(dive) = entry.placement.dive else { continue };
            if dive == index {
                // A sync point says where in *this* dive the clip sits.
                entry.placement.dive = None;
                entry.placement.dive_fixed = false;
                entry.csv_sync_mmss.clear();
            } else if dive > index {
                entry.placement.dive = Some(dive - 1);
            }
        }
        self.preview = None;
        self.update_clips();
    }

    /// Brings every clip's dive and sync up to date. Call after any change to
    /// the logs, the clips or their sync fields.
    fn update_clips(&mut self) {
        let spans: Vec<Option<DiveSpan>> = self.logs.iter().map(LogEntry::span).collect();
        let mut placements: Vec<ClipPlacement> = self
            .entries
            .iter()
            .map(|entry| ClipPlacement {
                sync: parse_duration_to_seconds(&entry.csv_sync_mmss)
                    .ok()
                    .map(|csv_sync_sec| ClipSync {
                        dive_start_sec: csv_sync_sec - entry.video_sync_sec,
                        from: None,
                    }),
                ..entry.placement
            })
            .collect();
        place_clips(&spans, &mut placements, self.auto_sync);
        for (entry, mut placement) in self.entries.iter_mut().zip(placements) {
            // Synced against this dive, so a log added later mustn't move it.
            placement.dive_fixed |= placement.is_synced_by_hand() && placement.dive.is_some();
            entry.placement = placement;
        }
    }

    /// A clip's place in its dive for the table, and whether that looks wrong.
    fn describe_clip(&self, entry: &ClipEntry) -> (String, bool) {
        let Some(span) = entry.placement.dive.and_then(|dive| self.logs.get(dive)?.span()) else {
            let text = if entry.placement.ambiguous {
                "Fits several dives, pick one"
            } else {
                "-"
            };
            return (text.to_string(), entry.placement.ambiguous);
        };
        let Some(sync) = entry.placement.sync else {
            let text = match entry.placement.suggested_start_sec(&span) {
                Some(start) => format!(
                    "Not synced (clocks say {})",
                    format_signed_duration_precise(start.round())
                ),
                None => "Not synced".to_string(),
            };
            return (text, false);
        };
        let start = sync.dive_start_sec;
        let end = start + entry.placement.duration_sec;
        // Whole seconds are plenty here, but the sign has to survive.
        let short = |sec: f64| format_signed_duration_precise(sec.round());
        let auto = if sync.from.is_some() { " (auto)" } else { "" };
        let outside = entry.placement.is_outside(&span);
        let warning = if outside { ", outside the log" } else { "" };
        (format!("{} to {}{auto}{warning}", short(start), short(end)), outside)
    }

    /// Names the clips that need the user to pick their dive, if any.
    fn unassigned_clips(&self) -> Vec<String> {
        // Without logs, or if the user chose "None", there's nothing to say.
        if self.logs.iter().all(|entry| entry.log.is_err()) {
            return Vec::new();
        }
        [(true, "Fits several dives"), (false, "No matching dive")]
            .iter()
            .filter_map(|(ambiguous, reason)| {
                let names: Vec<String> = self
                    .entries
                    .iter()
                    .filter(|e| e.placement.dive.is_none() && !e.placement.dive_fixed)
                    .filter(|e| e.placement.ambiguous == *ambiguous)
                    .map(|e| file_label(&e.video_path))
                    .collect();
                (!names.is_empty()).then(|| format!("{reason} ({}): {}", names.len(), names.join(", ")))
            })
            .collect()
    }

    /// The dive time in an unsynced clip's current frame if the camera's and
    /// the dive computer's clocks agreed, ready for the CSV sync field.
    fn suggested_dive_time(&self, clip_index: usize) -> Option<String> {
        let entry = self.entries.get(clip_index)?;
        let span = self.logs.get(entry.placement.dive?)?.span()?;
        let dive_sec = entry.placement.suggested_start_sec(&span)? + entry.video_sync_sec;
        (dive_sec >= 0.0).then(|| format_duration(dive_sec.round()))
    }

    /// The settings that only mean anything across several clips of one
    /// dive: joining them into a single file, and deriving their sync
    /// points from one another instead of entering each by hand.
    fn ui_multi_clip(&mut self, ui: &mut egui::Ui) {
        ui.separator();

        ui.horizontal(|ui| {
            ui.checkbox(&mut self.merge_enabled, "Combine each dive's clips into one video");
            ui.add_enabled_ui(self.merge_enabled, |ui| {
                ui.label("Output:");
                ui.text_edit_singleline(&mut self.merge_output);
                if ui.button("Save as").clicked() {
                    if let Some(path) = rfd::FileDialog::new().add_filter("MP4", &["mp4"]).save_file() {
                        self.merge_output = path.display().to_string();
                    }
                }
            });
        });
        if self.merge_enabled {
            ui.weak(
                "Sorted by dive time, joined back-to-back with no filler for the gaps. Only the combined file is kept. With several dives, each gets its own file with the log's name appended.",
            );
        }

        if ui
            .checkbox(
                &mut self.auto_sync,
                "Auto-sync the other clips from their recording times",
            )
            .changed()
        {
            self.update_clips();
        }
        if self.auto_sync {
            ui.weak("Sync one clip by hand (Sync preview); the others follow from how much later they started recording, also on other dives if the logs have a date and time. If a dive is off, sync one of its clips by hand too.");
        }
    }

    /// Adds several clips at once, in the order they were recorded.
    ///
    /// A dive is normally one camera's worth of consecutive chapters, so the
    /// per-clip dialog's sync fields are pure repetition here: every entry
    /// starts unsynced and the user syncs one clip per dive, letting auto-sync
    /// place the rest. Sorting uses `creation_time` rather than the start
    /// timecode auto-sync prefers, because it carries a date and so cannot
    /// wrap at midnight; ordering is cosmetic either way, since `plan_merge`
    /// re-sorts by dive time before joining.
    fn add_clips_bulk(&mut self) {
        let Some(paths) = rfd::FileDialog::new()
            .add_filter("Video", &["mp4", "MP4", "mov", "MOV"])
            .pick_files()
        else {
            return;
        };

        self.add_clips(paths);
    }

    fn add_clips(&mut self, paths: Vec<PathBuf>) {
        let mut probed: Vec<(Option<i64>, String, PathBuf, ClipPlacement)> = paths
            .into_iter()
            .map(|path| {
                let info = probe_video(&path).ok();
                let recorded_at = info
                    .as_ref()
                    .and_then(|info| info.creation_time)
                    .map(|t| t.timestamp_millis());
                let placement = info.map(|info| info.new_placement()).unwrap_or_default();
                (recorded_at, file_label(&path), path, placement)
            })
            .collect();
        // Files whose timestamp could not be read fall back to name order
        // rather than being scattered through the list.
        probed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        let mut added = 0;
        for (_, _, video_path, placement) in probed {
            if self.entries.iter().any(|e| e.video_path == video_path) {
                continue;
            }
            self.entries.push(ClipEntry {
                output_path: derive_output_path(&video_path, None),
                video_path,
                video_sync_sec: 0.0,
                csv_sync_mmss: String::new(),
                placement,
            });
            added += 1;
        }
        self.update_clips();
        if added > 0 {
            self.log_lines.push(format!("Added {added} clip(s)."));
        }
    }

    fn ui_clip_table(&mut self, ui: &mut egui::Ui) {
        ui.heading("Clips");
        ui.horizontal(|ui| {
            if ui.button("Add clips...").clicked() {
                self.add_clips_bulk();
            }
            if ui.button("Edit clip").clicked() {
                if let Some(idx) = self.selected {
                    self.dialog = Some(ClipDialogState::new_edit(idx, &self.entries[idx]));
                }
            }
            if ui.button("Remove clip").clicked() {
                if let Some(idx) = self.selected {
                    self.entries.remove(idx);
                    self.selected = None;
                    self.update_clips();
                    // Keep an open preview pointing at the same clip (or close
                    // it if that clip is the one just removed) -- otherwise its
                    // +-buttons would silently edit whichever entry shifted
                    // into the removed slot.
                    if let Some(preview) = &mut self.preview {
                        if preview.clip_index == idx {
                            self.preview = None;
                        } else if preview.clip_index > idx {
                            preview.clip_index -= 1;
                        }
                    }
                }
            }
            if ui.button("Sync preview").clicked() {
                if let Some(idx) = self.selected {
                    let ctx = ui.ctx().clone();
                    self.render_preview(idx, &ctx);
                }
            }
        });

        for line in self.unassigned_clips() {
            ui.colored_label(egui::Color32::from_rgb(184, 92, 0), line);
        }

        struct Row {
            name: String,
            dive: Option<usize>,
            place: String,
            outside: bool,
            csv_sync: String,
            output: String,
        }
        let rows: Vec<Row> = self
            .entries
            .iter()
            .map(|e| {
                let (place, outside) = self.describe_clip(e);
                Row {
                    name: file_label(&e.video_path),
                    dive: e.placement.dive,
                    place,
                    outside,
                    csv_sync: if e.csv_sync_mmss.is_empty() {
                        "-".to_string()
                    } else {
                        format!("{} at {:.2} s", e.csv_sync_mmss, e.video_sync_sec)
                    },
                    output: e.output_path.display().to_string(),
                }
            })
            .collect();
        let dives: Vec<(usize, String)> = self
            .logs
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.log.is_ok())
            .map(|(i, entry)| (i, entry.name()))
            .collect();
        let mut chosen_dive: Option<(usize, Option<usize>)> = None;
        let selected = self.selected;
        let mut clicked_index: Option<usize> = None;

        egui_extras::TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .column(egui_extras::Column::initial(180.0))
            .column(egui_extras::Column::initial(140.0))
            .column(egui_extras::Column::initial(210.0))
            .column(egui_extras::Column::initial(130.0))
            .column(egui_extras::Column::remainder())
            .header(20.0, |mut header| {
                header.col(|ui| {
                    ui.strong("Video");
                });
                header.col(|ui| {
                    ui.strong("Dive");
                });
                header.col(|ui| {
                    ui.strong("Dive time");
                });
                header.col(|ui| {
                    ui.strong("Synced by hand");
                });
                header.col(|ui| {
                    ui.strong("Output");
                });
            })
            .body(|mut body| {
                for (i, entry) in rows.iter().enumerate() {
                    body.row(20.0, |mut row| {
                        row.col(|ui| {
                            if ui.selectable_label(selected == Some(i), &entry.name).clicked() {
                                clicked_index = Some(i);
                            }
                        });
                        row.col(|ui| {
                            let mut dive = entry.dive;
                            let name = dives.iter().find(|(index, _)| Some(*index) == dive);
                            egui::ComboBox::from_id_salt(("dive", i))
                                .width(125.0)
                                .selected_text(name.map_or("None", |(_, name)| name.as_str()))
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut dive, None, "None");
                                    for (index, name) in &dives {
                                        ui.selectable_value(&mut dive, Some(*index), name);
                                    }
                                });
                            if dive != entry.dive {
                                chosen_dive = Some((i, dive));
                            }
                        });
                        row.col(|ui| {
                            if entry.outside {
                                ui.colored_label(egui::Color32::from_rgb(184, 92, 0), &entry.place);
                            } else {
                                ui.label(&entry.place);
                            }
                        });
                        row.col(|ui| {
                            ui.label(&entry.csv_sync);
                        });
                        row.col(|ui| {
                            ui.label(&entry.output);
                        });
                    });
                }
            });

        if let Some((index, dive)) = chosen_dive {
            self.choose_dive(index, dive);
        }
        if let Some(i) = clicked_index {
            self.selected = Some(i);
        }
    }

    /// Moves a clip to the dive the user picked, or to none.
    fn choose_dive(&mut self, index: usize, dive: Option<usize>) {
        let entry = &mut self.entries[index];
        entry.placement.dive = dive;
        entry.placement.dive_fixed = true;
        // The old sync point was a time in the other dive.
        entry.csv_sync_mmss.clear();
        if self.preview.as_ref().is_some_and(|preview| preview.clip_index == index) {
            self.preview = None;
        }
        self.update_clips();
    }

    fn ui_clip_dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = &mut self.dialog else {
            return;
        };
        let mut open = true;
        let mut submit = false;
        let mut cancel = false;
        egui::Window::new("Edit clip")
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Video:");
                    ui.text_edit_singleline(&mut dialog.video);
                    if ui.button("Browse").clicked() {
                        if let Some(path) = rfd::FileDialog::new()
                            .add_filter("Video", &["mp4", "mov", "avi", "mkv"])
                            .pick_file()
                        {
                            dialog.video = path.display().to_string();
                            if dialog.output.trim().is_empty() {
                                let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("output");
                                dialog.output =
                                    path.with_file_name(format!("{stem}_overlay.mp4")).display().to_string();
                            }
                        }
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("Video sync (seconds):");
                    ui.text_edit_singleline(&mut dialog.video_sync);
                });
                ui.horizontal(|ui| {
                    ui.label("CSV sync (mm:ss or hh:mm:ss, empty for auto-sync):");
                    ui.text_edit_singleline(&mut dialog.csv_sync);
                });
                ui.horizontal(|ui| {
                    ui.label("Output:");
                    ui.text_edit_singleline(&mut dialog.output);
                    if ui.button("Save as").clicked() {
                        if let Some(path) = rfd::FileDialog::new().add_filter("MP4", &["mp4"]).save_file() {
                            dialog.output = path.display().to_string();
                        }
                    }
                });
                if let Some(err) = &dialog.error {
                    ui.colored_label(egui::Color32::RED, err);
                }
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                    if ui.button("OK").clicked() {
                        submit = true;
                    }
                });
            });

        if submit {
            match dialog.validate() {
                Ok(entry) => {
                    let editing_index = dialog.editing_index;
                    self.dialog = None;
                    // The clip can have been removed while the dialog was
                    // open; writing back into a shifted slot would edit the
                    // wrong clip, so a stale index just drops the edit.
                    if let Some(slot) = self.entries.get_mut(editing_index) {
                        let placement = if slot.video_path == entry.video_path {
                            slot.placement
                        } else {
                            probe_video(&entry.video_path)
                                .map(|info| info.new_placement())
                                .unwrap_or_default()
                        };
                        *slot = ClipEntry { placement, ..entry };
                    }
                    self.update_clips();
                }
                Err(e) => dialog.error = Some(e),
            }
        } else if cancel || !open {
            self.dialog = None;
        }
    }

    /// Two steps, in the order a diver actually works: scrub the video until
    /// the dive computer is readable in frame (which moves the *video* sync
    /// point), then type the dive time it shows (the CSV sync point).
    fn ui_preview_window(&mut self, ctx: &egui::Context) {
        if self.preview.is_none() {
            return;
        }
        let clip_index = self.preview.as_ref().unwrap().clip_index;
        let mut scrub: Option<f64> = None;
        let mut reload = false;
        let mut csv_sync_edited = false;
        let mut open = true;

        egui::Window::new("Sync preview")
            .open(&mut open)
            .resizable(true)
            .show(ctx, |ui| {
                if let Some(entry) = self.entries.get(clip_index) {
                    ui.label(format!(
                        "Video: {}",
                        entry
                            .video_path
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default(),
                    ));
                }

                ui.weak("1. Scrub to the frame where the dive computer is readable.");
                ui.horizontal(|ui| {
                    for (label, delta) in [
                        ("-1 min", -60.0),
                        ("-30 s", -30.0),
                        ("-5 s", -5.0),
                        ("-0.5 s", -0.5),
                        ("+0.5 s", 0.5),
                        ("+5 s", 5.0),
                        ("+30 s", 30.0),
                        ("+1 min", 60.0),
                    ] {
                        if ui.button(label).clicked() {
                            scrub = Some(delta);
                        }
                    }
                    if ui.button("Reload").clicked() {
                        reload = true;
                    }
                });
                ui.horizontal(|ui| {
                    let position = self.entries.get(clip_index).map(|e| e.video_sync_sec).unwrap_or(0.0);
                    let duration = self.preview.as_ref().map(|p| p.duration_sec).unwrap_or(0.0);
                    if duration > 0.0 {
                        ui.label(format!("Video sync: {position:.2} s of {duration:.2} s"));
                    } else {
                        ui.label(format!("Video sync: {position:.2} s"));
                    }
                });

                ui.separator();

                ui.weak("2. Enter the dive time the computer reads in this frame.");
                ui.horizontal(|ui| {
                    ui.label("CSV sync (mm:ss or hh:mm:ss):");
                    if let Some(preview) = self.preview.as_mut() {
                        let response =
                            ui.add(egui::TextEdit::singleline(&mut preview.csv_sync_edit).desired_width(90.0));
                        if response.changed() {
                            csv_sync_edited = true;
                        }
                    }
                });
                let synced_from = self
                    .entries
                    .get(clip_index)
                    .and_then(|entry| self.entries.get(entry.placement.sync?.from?));
                if let Some(base) = synced_from {
                    let other_dive = self
                        .entries
                        .get(clip_index)
                        .is_some_and(|entry| entry.placement.dive != base.placement.dive);
                    ui.weak(format!(
                        "Synced automatically from {}{}. Enter the dive time only if the overlay is off.",
                        file_label(&base.video_path),
                        if other_dive { " (another dive)" } else { "" }
                    ));
                }
                if let Some(dive_time) = self.suggested_dive_time(clip_index) {
                    ui.horizontal(|ui| {
                        ui.weak(format!("The clocks say {dive_time}, but can be minutes off."));
                        if ui.button("Use").clicked() {
                            if let Some(preview) = self.preview.as_mut() {
                                preview.csv_sync_edit = dive_time;
                                csv_sync_edited = true;
                            }
                        }
                    });
                }
                if let Some(error) = self.preview.as_ref().and_then(|p| p.csv_sync_error.as_ref()) {
                    ui.colored_label(egui::Color32::RED, error);
                }

                ui.separator();

                if let Some(preview) = &self.preview {
                    let available = ui.available_size();
                    let scale = (available.x / preview.size.x).clamp(0.05, 1.0);
                    let display_size = preview.size * scale;
                    let sized = egui::load::SizedTexture::new(preview.texture.id(), display_size);
                    ui.add(egui::Image::from_texture(sized));
                    ui.label(preview.lines.join(" | "));
                }
            });

        if !open {
            self.preview = None;
            return;
        }

        if let Some(delta) = scrub {
            let duration = self.preview.as_ref().map(|p| p.duration_sec).unwrap_or(0.0);
            if let Some(entry) = self.entries.get_mut(clip_index) {
                entry.video_sync_sec = scrubbed_video_sync(entry.video_sync_sec, delta, duration);
            }
            self.update_clips();
            self.refresh_preview_frame(ctx);
        } else if reload {
            self.render_preview(clip_index, ctx);
        } else if csv_sync_edited {
            let text = self
                .preview
                .as_ref()
                .map(|p| p.csv_sync_edit.clone())
                .unwrap_or_default();
            // Emptying the field takes the sync point back.
            let parsed = if text.trim().is_empty() {
                Ok(0.0)
            } else {
                parse_duration_to_seconds(&text)
            };
            match parsed {
                Ok(_) => {
                    if let Some(entry) = self.entries.get_mut(clip_index) {
                        entry.csv_sync_mmss = text.trim().to_string();
                    }
                    self.update_clips();
                    if let Some(preview) = self.preview.as_mut() {
                        preview.csv_sync_error = None;
                    }
                    self.redraw_preview_overlay(ctx);
                }
                // Half-typed input is normal while someone is still typing,
                // so this only marks the field -- the clip keeps its last
                // value rather than being clobbered with garbage.
                Err(e) => {
                    if let Some(preview) = self.preview.as_mut() {
                        preview.csv_sync_error = Some(e.to_string());
                    }
                }
            }
        }
    }

    /// Opens (or fully reloads) the preview: re-reads the logs, re-probes the
    /// clip and seeks to the current video sync point.
    fn render_preview(&mut self, idx: usize, ctx: &egui::Context) {
        self.reload_logs();
        match self.try_render_preview(idx, ctx) {
            Ok(preview) => self.preview = Some(preview),
            Err(e) => self.log_lines.push(format!("Preview failed: {e}")),
        }
    }

    /// Re-seeks after the scrub buttons moved the video sync point, keeping
    /// the log already loaded for this preview.
    fn refresh_preview_frame(&mut self, ctx: &egui::Context) {
        let Some(preview) = self.preview.as_ref() else { return };
        let idx = preview.clip_index;
        let Some(entry) = self.entries.get(idx) else { return };
        let (video_path, second) = (entry.video_path.clone(), entry.video_sync_sec);

        let frame = match extract_frame_at(&video_path, second) {
            Ok(frame) => frame,
            Err(e) => {
                self.log_lines.push(format!("Preview failed: {e}"));
                return;
            }
        };

        let preview = self.preview.as_ref().expect("checked above");
        let drawn = self.draw_preview_frame(idx, &frame, &preview.log, ctx);
        match drawn {
            Ok((texture, size, lines)) => {
                let preview = self.preview.as_mut().expect("checked above");
                preview.frame = frame;
                preview.texture = texture;
                preview.size = size;
                preview.lines = lines;
            }
            Err(e) => self.log_lines.push(format!("Preview failed: {e}")),
        }
    }

    /// Redraws the info box on the frame already on screen -- what a
    /// keystroke in the CSV sync field triggers, with no ffmpeg call at all.
    fn redraw_preview_overlay(&mut self, ctx: &egui::Context) {
        let Some(preview) = self.preview.as_ref() else { return };
        let idx = preview.clip_index;
        let drawn = self.draw_preview_frame(idx, &preview.frame, &preview.log, ctx);
        match drawn {
            Ok((texture, size, lines)) => {
                let preview = self.preview.as_mut().expect("checked above");
                preview.texture = texture;
                preview.size = size;
                preview.lines = lines;
            }
            Err(e) => self.log_lines.push(format!("Preview failed: {e}")),
        }
    }

    /// Draws the clip's current CSV sync onto a copy of `frame` and uploads
    /// it as a texture. `frame` itself stays clean so it can be redrawn
    /// again with a different sync point.
    fn draw_preview_frame(
        &self,
        idx: usize,
        frame: &RgbImage,
        log: &DiveLog,
        ctx: &egui::Context,
    ) -> anyhow::Result<(egui::TextureHandle, egui::Vec2, Vec<String>)> {
        let entry = self
            .entries
            .get(idx)
            .ok_or_else(|| anyhow::anyhow!("Invalid clip index"))?;
        let fields = parse_fields(&self.fields)?;
        let dive_sec = entry.preview_dive_sec();
        let (samples, times) = (&log.samples, &log.times);

        let mut frame = frame.clone();
        let lines = build_overlay_lines(&fields, samples, times, dive_sec, self.interpolate);
        draw_overlay(&mut frame, &lines, &mut OverlayCache::new());
        if self.show_graph {
            draw_depth_graph(&mut frame, samples, times, dive_sec, &mut OverlayCache::new());
        }

        let (w, h) = frame.dimensions();
        let color_image = egui::ColorImage::from_rgb([w as usize, h as usize], frame.as_raw());
        let texture = ctx.load_texture(format!("preview-{idx}"), color_image, egui::TextureOptions::default());
        Ok((texture, egui::vec2(w as f32, h as f32), lines))
    }

    fn try_render_preview(&self, idx: usize, ctx: &egui::Context) -> anyhow::Result<PreviewState> {
        let entry = self
            .entries
            .get(idx)
            .ok_or_else(|| anyhow::anyhow!("Invalid clip index"))?;
        if !entry.video_path.exists() {
            anyhow::bail!("Video not found: {}", entry.video_path.display());
        }

        let log = entry
            .placement
            .dive
            .and_then(|dive| self.logs.get(dive)?.log.clone().ok())
            .ok_or_else(|| {
                anyhow::anyhow!("No dive log for this clip. Add its log, or pick its dive in the clip table.")
            })?;
        let duration_sec = probe_video(&entry.video_path)?.duration_sec.unwrap_or(0.0);

        let frame = extract_frame_at(&entry.video_path, entry.video_sync_sec)?;
        let (texture, size, lines) = self.draw_preview_frame(idx, &frame, &log, ctx)?;

        Ok(PreviewState {
            clip_index: idx,
            frame,
            texture,
            size,
            lines,
            duration_sec,
            log,
            csv_sync_edit: entry.csv_sync_mmss.clone(),
            csv_sync_error: None,
        })
    }

    fn ui_execution(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!self.running, egui::Button::new("Start processing"))
                .clicked()
            {
                self.start_processing(ctx);
            }
            if ui.add_enabled(self.running, egui::Button::new("Cancel")).clicked() {
                self.cancel_flag.store(true, Ordering::Relaxed);
                self.log_lines.push("Cancel requested...".to_string());
                self.status = "Cancelling...".to_string();
            }
            ui.label(&self.status);
        });

        let bar_text = if self.running && self.fps > 0.0 {
            format!("{}% ({:.1} fps)", self.progress as i32, self.fps)
        } else {
            format!("{}%", self.progress as i32)
        };
        ui.add(egui::ProgressBar::new(self.progress / 100.0).text(bar_text));

        egui::ScrollArea::vertical()
            .max_height(150.0)
            .stick_to_bottom(true)
            .show(ui, |ui| {
                for line in &self.log_lines {
                    ui.label(line);
                }
            });
    }

    fn start_processing(&mut self, ctx: &egui::Context) {
        if self.running {
            return;
        }

        self.reload_logs();
        if self.logs.is_empty() {
            self.log_lines.push("Error: please add a dive log (CSV).".to_string());
            return;
        }
        if self.entries.is_empty() {
            self.log_lines.push("Error: please add at least one clip.".to_string());
            return;
        }

        let fields = match parse_fields(&self.fields) {
            Ok(f) => f,
            Err(e) => {
                self.log_lines.push(format!("Error: invalid field list: {e}"));
                return;
            }
        };
        if let Err(e) = parse_column_map(&self.column_map) {
            self.log_lines.push(format!("Error: invalid column mapping: {e}"));
            return;
        }

        for entry in &self.entries {
            if !entry.video_path.exists() {
                self.log_lines
                    .push(format!("Error: video not found: {}", entry.video_path.display()));
                return;
            }
        }

        let codec = match Codec::parse(&self.codec) {
            Some(c) => c,
            None => {
                self.log_lines.push(format!("Error: unknown codec: {}", self.codec));
                return;
            }
        };
        let preset = Preset::parse(&self.preset).unwrap_or_default();

        let merge_output = if self.merge_enabled {
            let trimmed = self.merge_output.trim();
            if trimmed.is_empty() {
                self.log_lines
                    .push("Error: please specify an output path for the combined video.".to_string());
                return;
            }
            Some(PathBuf::from(trimmed).with_extension("mp4"))
        } else {
            None
        };

        let dives = self.plan_dives(merge_output.as_deref());
        if dives.is_empty() {
            self.log_lines
                .push("Error: no clip is synced. Select one, open Sync preview and enter its dive time.".to_string());
            return;
        }

        let config = WorkerConfig {
            dives,
            options: ProcessingOptions {
                fields,
                codec,
                preset,
                hw_accel: self.hw_accel,
                show_graph: self.show_graph,
                resolution: self.resolution,
                mode: self.mode,
                interpolate: self.interpolate,
            },
        };

        self.cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_flag = self.cancel_flag.clone();

        let (tx, rx) = std::sync::mpsc::channel();
        self.worker_rx = Some(rx);
        self.running = true;
        self.status = "Processing...".to_string();
        self.progress = 0.0;
        self.fps = 0.0;
        self.encoder_info = String::new();
        self.log_lines.push("Starting processing...".to_string());

        let worker_ctx = ctx.clone();
        let handle = std::thread::spawn(move || {
            let result = run_worker(config, &cancel_flag, &tx, &worker_ctx);
            let _ = tx.send(WorkerEvent::Done(result));
            worker_ctx.request_repaint();
        });
        self.worker_handle = Some(handle);
    }

    /// Groups the synced clips by dive, logging where each one was placed and
    /// which ones are left out.
    fn plan_dives(&mut self, merge_output: Option<&Path>) -> Vec<DiveRun> {
        let mut lines = Vec::new();
        for entry in &self.entries {
            let name = file_label(&entry.video_path);
            if entry.placement.ambiguous {
                lines.push(format!(
                    "Skipped {name}: it fits several dives. Pick one in the clip table."
                ));
            } else if entry.placement.dive.is_none() {
                lines.push(format!("Skipped {name}: it matches no dive log."));
            } else if entry.placement.sync.is_none() {
                lines.push(format!("Skipped {name}: it isn't synced."));
            }
        }

        let mut dives = Vec::new();
        let mut suffixes = Vec::new();
        for (index, log_entry) in self.logs.iter().enumerate() {
            let Ok(log) = &log_entry.log else { continue };
            let log_name = log_entry.name();
            let mut jobs = Vec::new();
            for entry in self.entries.iter().filter(|e| e.placement.dive == Some(index)) {
                let Some(sync) = entry.placement.sync else { continue };
                let name = file_label(&entry.video_path);
                lines.push(format!(
                    "{name} -> starts at dive time {} ({log_name}{})",
                    format_signed_duration_precise(sync.dive_start_sec),
                    if sync.from.is_some() { ", auto-sync" } else { "" },
                ));
                if entry.placement.is_outside(&log.span()) {
                    lines.push(format!(
                        "Warning: {name} lies outside the logged dive. Is it from a different dive?"
                    ));
                } else if sync.dive_start_sec < 0.0 {
                    lines.push(format!(
                        "Warning: {name} starts before dive time 0:00; its first frames will show no telemetry."
                    ));
                }
                jobs.push(ClipJob {
                    video_path: entry.video_path.clone(),
                    output_path: entry.output_path.with_extension("mp4"),
                    dive_start_sec: sync.dive_start_sec,
                    video_start_utc: None,
                });
            }
            if !jobs.is_empty() {
                suffixes.push(log_entry.file_suffix());
                dives.push(DiveRun {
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
            for (dive, path) in dives.iter_mut().zip(taken) {
                dive.merge_output = Some(path);
            }
        }
        self.log_lines.extend(lines);
        dives
    }
}

fn run_worker(
    config: WorkerConfig,
    cancel_flag: &Arc<AtomicBool>,
    tx: &Sender<WorkerEvent>,
    ctx: &egui::Context,
) -> Result<bool, String> {
    let WorkerConfig { mut dives, options } = config;

    // Probed up front, so the bar covers the whole run and not each dive.
    let mut progress = RunProgress::default();
    for job in dives.iter().flat_map(|dive| &dive.jobs) {
        // A clip that can't be read is reported when its turn comes.
        let info = probe_video(&job.video_path).ok();
        let frames = info.and_then(|info| info.estimated_frames).unwrap_or(0).max(1);
        progress.clip_frames.insert(job.video_path.clone(), frames);
        progress.total_frames += frames;
    }

    // A run can take hours, so one broken file mustn't cost the rest of it.
    let mut failed = Vec::new();
    let total = dives.len();
    let several = total > 1;
    for dive in &mut dives {
        if several {
            let _ = tx.send(WorkerEvent::Log(format!("Dive {}:", dive.name)));
        }
        // Combining the previous dive left its own label behind.
        let _ = tx.send(WorkerEvent::Status("Processing...".to_string()));
        let dive_frames: u64 = dive.jobs.iter().map(|job| progress.clip_frames[&job.video_path]).sum();
        let frames_after = progress.done_frames + dive_frames;
        match run_dive(dive, &options, &mut progress, cancel_flag, tx, ctx) {
            Ok(true) => {}
            Ok(false) => return Ok(false),
            Err(e) if several => {
                let _ = tx.send(WorkerEvent::Log(format!("Error: {e}")));
                failed.push(dive.name.clone());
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

/// Frame counts across the whole run, for one continuous progress bar.
#[derive(Default)]
struct RunProgress {
    clip_frames: HashMap<PathBuf, u64>,
    total_frames: u64,
    done_frames: u64,
}

/// Processes one dive's clips and combines them if asked to. `Ok(false)`
/// means cancelled. A clip that fails doesn't stop the dive's others, unless
/// they were to be combined: that video would have a hole in it.
fn run_dive(
    dive: &mut DiveRun,
    options: &ProcessingOptions,
    progress: &mut RunProgress,
    cancel_flag: &Arc<AtomicBool>,
    tx: &Sender<WorkerEvent>,
    ctx: &egui::Context,
) -> Result<bool, String> {
    let DiveRun {
        log,
        jobs,
        merge_output,
        ..
    } = dive;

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

    let total = jobs.len();
    let total_frames_all = progress.total_frames;
    let mut failed = Vec::new();

    for (idx, job) in jobs.iter().enumerate() {
        let _ = tx.send(WorkerEvent::Log(format!(
            "[{}/{}] {} -> {}",
            idx + 1,
            total,
            job.video_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default(),
            job.output_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default(),
        )));
        ctx.request_repaint();

        let clip_total = progress.clip_frames[&job.video_path];
        let base_done_frames = progress.done_frames;

        let tx_progress = tx.clone();
        let ctx_progress = ctx.clone();
        let tx_encoder = tx.clone();
        let mut last_instant = std::time::Instant::now();
        let mut last_done: u64 = 0;
        let result = process_clip(
            job,
            &log.samples,
            &log.times,
            options,
            cancel_flag,
            move |done, total_reported| {
                let effective_total = if total_reported > 0 { total_reported } else { clip_total };
                let effective_done = done.min(effective_total);
                let global_done = base_done_frames + effective_done;
                let percent = (global_done as f64 * 100.0 / total_frames_all as f64) as f32;
                let _ = tx_progress.send(WorkerEvent::Progress(percent));

                // Skip the final call: it fires after the encoder has been
                // awaited (mp4 finalization), so its elapsed time includes that
                // wait rather than just frame processing, which would read as a
                // bogus last-moment slowdown.
                let is_final_call = total_reported > 0 && done >= total_reported;
                let elapsed = last_instant.elapsed().as_secs_f64();
                if !is_final_call && elapsed >= 0.1 {
                    let fps = done.saturating_sub(last_done) as f64 / elapsed;
                    let _ = tx_progress.send(WorkerEvent::Fps(fps));
                    last_instant = std::time::Instant::now();
                    last_done = done;
                }

                ctx_progress.request_repaint();
            },
            move |info: &EncoderInfo| {
                let _ = tx_encoder.send(WorkerEvent::Encoder(info.describe()));
            },
        );
        let completed = match result {
            Ok(completed) => completed,
            Err(e) => {
                let name = file_label(&job.video_path);
                if plan.is_some() || total == 1 {
                    return Err(format!("{name}: {e}{}", parts_note(plan.as_ref())));
                }
                let _ = tx.send(WorkerEvent::Log(format!("Error: {name}: {e}")));
                failed.push(name);
                progress.done_frames += clip_total;
                continue;
            }
        };

        if !completed {
            let _ = tx.send(WorkerEvent::Log(format!(
                "Cancelled: processing stopped.{}",
                parts_note(plan.as_ref())
            )));
            return Ok(false);
        }

        progress.done_frames += clip_total;
        let percent = (progress.done_frames as f64 * 100.0 / total_frames_all as f64) as f32;
        let _ = tx.send(WorkerEvent::Progress(percent));
        let _ = tx.send(WorkerEvent::Log(format!(
            "[{}/{}] Done: {}",
            idx + 1,
            total,
            job.output_path.display()
        )));
    }

    if let (Some(plan), Some(merge_output)) = (&plan, &merge_output) {
        let _ = tx.send(WorkerEvent::Log(format!(
            "Combining {total} clip(s) into {}...",
            merge_output.display()
        )));
        let _ = tx.send(WorkerEvent::Fps(0.0));
        let _ = tx.send(WorkerEvent::Progress(0.0));
        let _ = tx.send(WorkerEvent::Status("Combining clips...".to_string()));
        ctx.request_repaint();

        let tx_merge = tx.clone();
        let ctx_merge = ctx.clone();
        let mut last_sent = std::time::Instant::now();
        // The merge reports its position ten times a second; repainting the
        // UI that often for a bar that moves slowly is wasted work.
        let merged = finish_merge(
            plan,
            merge_output,
            options.mode,
            options,
            cancel_flag,
            move |done, total| {
                if total <= 0.0 || (last_sent.elapsed().as_secs_f64() < 0.25 && done < total) {
                    return;
                }
                let _ = tx_merge.send(WorkerEvent::Progress((done * 100.0 / total).min(100.0) as f32));
                let _ = tx_merge.send(WorkerEvent::Status(format!(
                    "Combining clips... {} / {}",
                    format_duration(done.min(total)),
                    format_duration(total)
                )));
                ctx_merge.request_repaint();
                last_sent = std::time::Instant::now();
            },
        )
        .map_err(|e| format!("{e}{}", parts_note(Some(plan))))?;
        if !merged {
            let _ = tx.send(WorkerEvent::Log(format!(
                "Cancelled: combining stopped.{}",
                parts_note(Some(plan))
            )));
            return Ok(false);
        }
        let _ = tx.send(WorkerEvent::Log(format!("Done: {}", merge_output.display())));
    }

    if failed.is_empty() {
        Ok(true)
    } else {
        Err(format!(
            "{} of {total} clips failed: {}",
            failed.len(),
            failed.join(", ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dive_overlay_core::model::Field;
    use std::process::Command;

    fn make_test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("dive_overlay_gui_worker_test").join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn synth_clip(dir: &Path, name: &str, duration_secs: u32, fps: u32) -> PathBuf {
        let path = dir.join(name);
        let video_src = format!("testsrc=size=160x120:rate={fps}:duration={duration_secs}");
        let status = Command::new("ffmpeg")
            .args(["-y", "-f", "lavfi", "-i", &video_src])
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
            .arg(&path)
            .status()
            .expect("failed to run ffmpeg");
        assert!(status.success());
        path
    }

    fn options(fields: Vec<Field>) -> ProcessingOptions {
        ProcessingOptions {
            fields,
            codec: Codec::Auto,
            preset: Preset::VeryFast,
            hw_accel: false,
            show_graph: false,
            resolution: OutputResolution::Original,
            mode: OutputMode::Overlay,
            interpolate: false,
        }
    }

    /// An app as the user would have set it up: one log, and the given clips
    /// synced by hand at video second 0.
    fn app_with(csv_path: &Path, clips: &[(&Path, &str)]) -> App {
        let mut app = App::default();
        app.add_logs(vec![csv_path.to_path_buf()]);
        app.add_clips(clips.iter().map(|(path, _)| path.to_path_buf()).collect());
        for (path, csv_sync) in clips {
            let entry = app.entries.iter_mut().find(|e| e.video_path == *path).unwrap();
            entry.csv_sync_mmss = csv_sync.to_string();
        }
        app.update_clips();
        app
    }

    #[test]
    fn scrubbing_stays_inside_the_clip() {
        // Ordinary steps in both directions.
        assert_eq!(scrubbed_video_sync(10.0, 5.0, 60.0), 15.0);
        assert_eq!(scrubbed_video_sync(10.0, -5.0, 60.0), 5.0);
        // Never before the first frame...
        assert_eq!(scrubbed_video_sync(2.0, -60.0, 60.0), 0.0);
        // ...and never past the last one, where the seek would decode nothing.
        assert_eq!(scrubbed_video_sync(59.0, 60.0, 60.0), 59.95);
        // No duration reported: only the lower bound can be enforced.
        assert_eq!(scrubbed_video_sync(10.0, 600.0, 0.0), 610.0);
        assert_eq!(scrubbed_video_sync(10.0, -600.0, 0.0), 0.0);
    }

    /// Exercises the exact function `start_processing` spawns on its
    /// background thread, end to end, without going through the eframe UI.
    /// This is what a click-through of "Start processing" would
    /// ultimately trigger -- calling it directly gives deterministic proof
    /// that the worker/channel wiring produces progress + a finished output,
    /// which a screenshot of a dialog box would not.
    #[test]
    fn run_worker_processes_clip_and_reports_progress_and_completion() {
        let dir = make_test_dir("basic");
        let clip = synth_clip(&dir, "input.mp4", 1, 5);
        let csv_path = dir.join("dive.csv");
        std::fs::write(&csv_path, "sample time (min),sample depth (m)\n0:00,1.0\n0:01,2.0\n").unwrap();
        let output = dir.join("input_overlay.mp4");

        let config = WorkerConfig {
            dives: app_with(&csv_path, &[(&clip, "0:00")]).plan_dives(None),
            options: options(vec![Field::Time, Field::Depth]),
        };

        let ctx = egui::Context::default();
        let (tx, rx) = std::sync::mpsc::channel();
        let cancel_flag = Arc::new(AtomicBool::new(false));

        let result = run_worker(config, &cancel_flag, &tx, &ctx);

        assert_eq!(result, Ok(true), "run_worker failed: {result:?}");
        assert!(output.exists());

        let events: Vec<WorkerEvent> = rx.try_iter().collect();
        assert!(
            events.iter().any(|e| matches!(e, WorkerEvent::Progress(p) if *p > 0.0)),
            "expected at least one progress event"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, WorkerEvent::Log(l) if l.contains("Done"))),
            "expected a completion log line"
        );
    }

    #[test]
    fn run_worker_stops_early_when_cancel_flag_is_set_before_start() {
        let dir = make_test_dir("cancelled");
        let clip = synth_clip(&dir, "input.mp4", 2, 10);
        let csv_path = dir.join("dive.csv");
        std::fs::write(&csv_path, "sample time (min),sample depth (m)\n0:00,1.0\n0:01,2.0\n").unwrap();

        let config = WorkerConfig {
            dives: app_with(&csv_path, &[(&clip, "0:00")]).plan_dives(None),
            options: options(vec![Field::Depth]),
        };

        let ctx = egui::Context::default();
        let (tx, rx) = std::sync::mpsc::channel();
        let cancel_flag = Arc::new(AtomicBool::new(true));

        let result = run_worker(config, &cancel_flag, &tx, &ctx);

        assert_eq!(result, Ok(false), "a cancelled run must not report success");
        let events: Vec<WorkerEvent> = rx.try_iter().collect();
        assert!(events
            .iter()
            .any(|e| matches!(e, WorkerEvent::Log(l) if l.contains("Cancelled"))));
    }

    /// A clip stamped with a start timecode and the matching creation time.
    fn synth_stamped(dir: &Path, name: &str, clock: &str) -> PathBuf {
        let source = synth_clip(dir, &format!("src_{name}"), 1, 30);
        let path = dir.join(name);
        let status = Command::new("ffmpeg")
            .args(["-y", "-v", "error", "-i"])
            .arg(&source)
            .args(["-c", "copy", "-timecode", &format!("{clock}:00")])
            .args(["-metadata", &format!("creation_time=2026-09-06T{clock}Z")])
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success());
        path
    }

    fn write_dive(dir: &Path, name: &str, start: &str) -> PathBuf {
        let path = dir.join(name);
        let mut csv = "date,time,sample time (min),sample depth (m)\n".to_string();
        for (elapsed, depth) in [("0:00", 1), ("5:00", 5), ("15:00", 9), ("60:00", 0)] {
            csv += &format!("2026-09-06,{start},{elapsed},{depth}\n");
        }
        std::fs::write(&path, csv).unwrap();
        path
    }

    /// A day's worth of clips and logs dropped in together: each dive needs
    /// one hand-synced clip, and ends up in its own combined file.
    #[test]
    fn several_dives_are_sorted_synced_and_combined_separately() {
        let dir = make_test_dir("several_dives");
        let logs = vec![
            write_dive(&dir, "TG1.csv", "10:00:00"),
            write_dive(&dir, "TG2.csv", "14:00:00"),
        ];
        let clips = [
            ("a.mp4", "10:02:00"),
            ("b.mp4", "10:07:00"),
            ("between.mp4", "12:00:00"),
            ("c.mp4", "14:10:00"),
        ]
        .map(|(name, clock)| synth_stamped(&dir, name, clock));

        let mut app = App::default();
        app.add_clips(clips.to_vec());
        app.add_logs(logs);
        let dives: Vec<_> = app.entries.iter().map(|e| e.placement.dive).collect();
        assert_eq!(dives, [Some(0), Some(0), None, Some(1)]);

        app.entries[0].csv_sync_mmss = "2:30".to_string();
        app.entries[3].csv_sync_mmss = "10:00".to_string();
        app.update_clips();
        assert_eq!(app.describe_clip(&app.entries[1]).0, "07:30 to 07:31 (auto)");
        assert_eq!(app.describe_clip(&app.entries[2]).0, "-");

        let mut run_options = options(vec![Field::Time, Field::Depth]);
        run_options.mode = OutputMode::Subtitles;
        let config = WorkerConfig {
            dives: app.plan_dives(Some(&dir.join("day.mp4"))),
            options: run_options,
        };
        assert!(app.log_lines.iter().any(|l| l.contains("Skipped between.mp4")));

        let (tx, _rx) = std::sync::mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        assert!(run_worker(config, &cancel, &tx, &egui::Context::default()).unwrap());

        let srt = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
        let first = srt("day_TG1.srt");
        assert!(first.contains("Dive time: 02:30\nDepth: 1.0 m"), "{first}");
        assert!(first.contains("Dive time: 07:30\nDepth: 5.0 m"), "{first}");
        assert!(!first.contains("Dive time: 10:00"), "{first}");
        assert!(srt("day_TG2.srt").contains("Dive time: 10:00\nDepth: 5.0 m"));
        assert!(dir.join("day_TG1.mp4").exists() && dir.join("day_TG2.mp4").exists());
    }

    #[test]
    fn a_csv_with_several_dives_becomes_several_entries() {
        let dir = make_test_dir("combined_csv");
        let path = dir.join("all.csv");
        let mut csv = "dive number,date,time,when,sample depth (m)\n".to_string();
        for (number, start) in [(7, "10:00:00"), (8, "14:00:00"), (9, "17:00:00")] {
            csv += &format!("{number},2026-09-06,{start},0:00,1\n{number},2026-09-06,{start},60:00,{number}\n");
        }
        std::fs::write(&path, csv).unwrap();
        let names = |app: &App| app.logs.iter().map(LogEntry::name).collect::<Vec<_>>();

        // Unreadable until the elapsed-time column is mapped.
        let mut app = App {
            column_map: "time=nope".to_string(),
            ..App::default()
        };
        app.add_clips(vec![synth_stamped(&dir, "a.mp4", "14:10:00")]);
        app.add_logs(vec![path.clone()]);
        assert_eq!(names(&app), ["all.csv"]);
        assert!(app.logs[0].log.is_err());

        app.column_map = "time=when".to_string();
        app.reload_logs();
        assert_eq!(names(&app), ["all.csv, dive 7", "all.csv, dive 8", "all.csv, dive 9"]);
        assert_eq!(app.entries[0].placement.dive, Some(1));

        // A removed dive stays removed, and the others stay put.
        app.remove_log(0);
        app.reload_logs();
        assert_eq!(names(&app), ["all.csv, dive 8", "all.csv, dive 9"]);
        assert_eq!(app.entries[0].placement.dive, Some(0));
        assert_eq!(app.logs[0].log.as_ref().unwrap().samples[1].depth_m, Some(8.0));

        app.entries[0].csv_sync_mmss = "10:00".to_string();
        app.choose_dive(0, Some(1));
        app.entries[0].csv_sync_mmss = "10:00".to_string();
        app.update_clips();
        app.entries.push(app.entries[0].clone());
        app.entries[1].placement.dive = Some(0);
        let dives = app.plan_dives(Some(&dir.join("day.mp4")));
        let outputs: Vec<_> = dives
            .iter()
            .map(|d| file_label(d.merge_output.as_ref().unwrap()))
            .collect();
        assert_eq!(outputs, ["day_all_8.mp4", "day_all_9.mp4"]);
    }

    #[test]
    fn a_folder_is_added_without_earlier_results() {
        let dir = make_test_dir("folder");
        write_dive(&dir, "TG1.csv", "10:00:00");
        write_dive(&dir, "TG2.CSV", "14:00:00");
        // Overlaps the second dive, like a buddy's log.
        write_dive(&dir, "buddy.csv", "14:30:00");
        for (name, clock) in [("a.mp4", "10:10:00"), ("b.MP4", "14:40:00"), ("c.mov", "12:30:00")] {
            synth_stamped(&dir, name, clock);
        }
        std::fs::copy(dir.join("a.mp4"), dir.join("a_overlay.mp4")).unwrap();
        // No source next to it, so this one is the user's own file.
        std::fs::copy(dir.join("a.mp4"), dir.join("my_overlay.mp4")).unwrap();
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            if file_label(&entry.path()).starts_with("src_") {
                std::fs::remove_file(entry.path()).unwrap();
            }
        }
        std::fs::create_dir(dir.join("sub.mp4")).unwrap();

        let mut app = App::default();
        app.add_folder(&dir);
        app.add_folder(&dir);
        let mut clips: Vec<_> = app.entries.iter().map(|e| file_label(&e.video_path)).collect();
        clips.sort();
        assert_eq!(clips, ["a.mp4", "b.MP4", "c.mov", "my_overlay.mp4"]);
        assert_eq!(app.logs.len(), 3);
        assert_eq!(
            app.unassigned_clips(),
            ["Fits several dives (1): b.MP4", "No matching dive (1): c.mov"]
        );

        let b = app
            .entries
            .iter()
            .position(|e| e.video_path.ends_with("b.MP4"))
            .unwrap();
        app.choose_dive(b, Some(2));
        assert_eq!(app.unassigned_clips(), ["No matching dive (1): c.mov"]);
        assert_eq!(app.describe_clip(&app.entries[b]).0, "Not synced (clocks say 10:00)");
    }

    #[test]
    fn a_broken_clip_does_not_stop_the_rest() {
        let dir = make_test_dir("broken_clip");
        let logs = vec![
            write_dive(&dir, "TG1.csv", "10:00:00"),
            write_dive(&dir, "TG2.csv", "14:00:00"),
        ];
        let broken = dir.join("broken.mp4");
        std::fs::write(&broken, "not a video").unwrap();
        let good = synth_clip(&dir, "good.mp4", 1, 10);
        let other = synth_clip(&dir, "other.mp4", 1, 10);

        let run = |merge: Option<&Path>| {
            let mut app = App::default();
            app.add_logs(logs.clone());
            app.add_clips(vec![broken.clone(), good.clone(), other.clone()]);
            for entry in &mut app.entries {
                entry.placement.dive = Some(if entry.video_path == other { 1 } else { 0 });
                entry.placement.dive_fixed = true;
                entry.csv_sync_mmss = if entry.video_path == good { "2:00" } else { "1:00" }.to_string();
            }
            app.update_clips();
            let config = WorkerConfig {
                dives: app.plan_dives(merge),
                options: options(vec![Field::Depth]),
            };
            let (tx, rx) = std::sync::mpsc::channel();
            let result = run_worker(
                config,
                &Arc::new(AtomicBool::new(false)),
                &tx,
                &egui::Context::default(),
            );
            let events: Vec<WorkerEvent> = rx.try_iter().collect();
            let last = events.iter().rev().find_map(|e| match e {
                WorkerEvent::Progress(p) => Some(*p),
                _ => None,
            });
            (result.unwrap_err(), last)
        };

        let (error, last_progress) = run(None);
        assert!(
            error.contains("1 of 2 dives had errors") && error.contains("TG1.csv"),
            "{error}"
        );
        assert!(dir.join("good_overlay.mp4").exists() && dir.join("other_overlay.mp4").exists());
        assert_eq!(last_progress, Some(100.0));

        // Combined, a dive with a missing clip is left out, but only that one.
        run(Some(&dir.join("day.mp4")));
        assert!(!dir.join("day_TG1.mp4").exists());
        assert!(dir.join("day_TG2.mp4").exists());
    }

    #[test]
    fn choosing_a_dive_and_removing_its_log_reset_the_sync() {
        let dir = make_test_dir("choose_dive");
        let clip = synth_stamped(&dir, "a.mp4", "10:02:00");
        let mut app = app_with(&write_dive(&dir, "TG1.csv", "10:00:00"), &[(&clip, "2:30")]);
        app.add_logs(vec![write_dive(&dir, "TG2.csv", "14:00:00")]);
        assert_eq!(app.entries[0].placement.dive, Some(0));

        app.choose_dive(0, Some(1));
        assert_eq!(app.entries[0].placement.dive, Some(1));
        assert_eq!(app.entries[0].placement.sync, None);

        // Removing the *other* log shifts the index but not the choice.
        app.remove_log(0);
        assert_eq!(app.entries[0].placement.dive, Some(0));
        app.remove_log(0);
        assert_eq!(app.entries[0].placement.dive, None);
    }

    /// The combine path as the GUI drives it: clips handed over in the wrong
    /// order, joined into one file, with the scratch parts cleaned up.
    #[test]
    fn run_worker_combines_clips_into_one_file_in_dive_order() {
        let dir = make_test_dir("merged");
        let first = synth_clip(&dir, "first.mp4", 1, 10);
        let second = synth_clip(&dir, "second.mp4", 1, 10);
        let csv_path = dir.join("dive.csv");
        std::fs::write(&csv_path, "sample time (min),sample depth (m)\n0:00,1.0\n5:00,20.0\n").unwrap();
        let merged = dir.join("dive_full.mp4");

        // Listed later-clip-first on purpose: the merge has to reorder them.
        let mut app = app_with(&csv_path, &[(&second, "5:00"), (&first, "0:00")]);
        app.entries.sort_by(|a, b| b.video_path.cmp(&a.video_path));
        app.update_clips();
        let config = WorkerConfig {
            dives: app.plan_dives(Some(&merged)),
            options: options(vec![Field::Time, Field::Depth]),
        };

        let ctx = egui::Context::default();
        let (tx, rx) = std::sync::mpsc::channel();
        let cancel_flag = Arc::new(AtomicBool::new(false));

        let result = run_worker(config, &cancel_flag, &tx, &ctx);
        assert_eq!(result, Ok(true), "run_worker failed: {result:?}");

        assert!(merged.exists());
        // Only the combined file survives: no per-clip outputs, no scratch dir.
        assert!(!dir.join("first_overlay.mp4").exists());
        assert!(!dir.join("second_overlay.mp4").exists());
        assert!(!dir.join("dive_full_parts").exists());

        let info = probe_video(&merged).unwrap();
        let joined = info.duration_sec.unwrap_or(0.0);
        assert!(joined > 1.5, "expected both clips in the merged file, got {joined}s");

        let logged: Vec<String> = rx
            .try_iter()
            .filter_map(|e| match e {
                WorkerEvent::Log(line) => Some(line),
                _ => None,
            })
            .collect();
        let processed_first = logged.iter().position(|l| l.contains("first.mp4"));
        let processed_second = logged.iter().position(|l| l.contains("second.mp4"));
        assert!(
            processed_first < processed_second,
            "clips were not reordered by dive time: {logged:?}"
        );
        assert!(logged.iter().any(|l| l.contains("Combining 2 clip(s)")), "{logged:?}");
    }
}
