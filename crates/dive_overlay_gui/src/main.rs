// No console window next to the program. Debug builds keep it for their output.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Instant;

use dive_overlay_core::batch::{
    file_label, format_remaining, has_extension, plan_runs, probe_clips, process_runs, scan_folder, set_extension,
    test_run, BatchClip, BatchEvent, DiveRun, FolderContents, LogEntry, VIDEO_EXTENSIONS,
};
use dive_overlay_core::csv_data::{
    format_duration, format_signed_duration_precise, parse_column_map, parse_duration_to_seconds,
};
use dive_overlay_core::dives::{place_clips, ClipPlacement, ClipSync, DiveLog, DiveSpan};
use dive_overlay_core::ffprobe::{probe_video, Rotation, VideoInfo, ROTATIONS};
use dive_overlay_core::import::LOG_EXTENSIONS;
use dive_overlay_core::layout::{Area, Corner, Element, Layout, Position, SnapLines, CORNERS, POSITIONS};
use dive_overlay_core::model::FIELDS;
use dive_overlay_core::overlay::{build_overlay_lines, Graph, OverlayCache, GRAPH_STYLES};
use dive_overlay_core::pipeline::{
    Excerpt, OutputMode, OutputResolution, ProcessingOptions, CODECS, OUTPUT_MODES, OUTPUT_RESOLUTIONS, PRESETS,
    QUALITIES,
};
use dive_overlay_core::player::{Next, Player, PlayerFrame};
use dive_overlay_core::project::{Project, ProjectClip, ProjectLog, PROJECT_EXTENSION};
use dive_overlay_core::settings::{layout_from_json, layout_to_json, Settings};
use dive_overlay_core::units::UNIT_SYSTEMS;
use dive_overlay_core::RgbImage;

mod update_check;
use update_check::UpdateStatus;

fn main() -> eframe::Result {
    if !cfg!(debug_assertions) {
        dive_overlay_core::tools::run_without_console();
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1000.0, 700.0])
            .with_title(format!("Dive Data Overlay {}", dive_overlay_core::version())),
        ..Default::default()
    };
    eframe::run_native(
        "Dive Data Overlay",
        options,
        Box::new(|cc| {
            let mut app = App::default();
            app.restore_settings(cc.storage.and_then(|storage| storage.get_string(SETTINGS_KEY)));
            if let Some(saved) = cc.storage.and_then(|storage| storage.get_string(PRESETS_KEY)) {
                app.presets = LayoutPresets::from_json(&saved);
            }
            // Files opened with the program or dropped onto its icon.
            app.add_dropped(std::env::args_os().skip(1).map(PathBuf::from).collect());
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
    /// What the camera noted.
    noted_rotation: Rotation,
    /// What the user chose instead.
    rotation: Option<Rotation>,
}

impl ClipEntry {
    fn shown_rotation(&self) -> Rotation {
        self.rotation.unwrap_or(self.noted_rotation)
    }

    /// Dive time of the clip's frame at `second`. An unsynced clip is shown as
    /// if the dive began with it.
    fn dive_sec_at(&self, second: f64) -> f64 {
        self.placement.sync.map_or(0.0, |sync| sync.dive_start_sec) + second
    }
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
    Remaining(Option<f64>),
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

    /// The edited clip, still without a placement and rotation: they depend on
    /// the file, which may have changed.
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
            noted_rotation: Rotation::Original,
            rotation: None,
        })
    }
}

/// The preview window serves for both, one at a time.
#[derive(Clone, Copy, PartialEq)]
enum PreviewPurpose {
    Sync,
    Arrange,
}

struct PreviewState {
    purpose: PreviewPurpose,
    clip_index: usize,
    /// The clip as it is, and the size the overlay is laid out for, which is
    /// after turning it.
    info: VideoInfo,
    size: (u32, u32),
    player: Player,
    /// The player got to the end of the clip.
    ended: bool,
    /// Where in the clip we are. The sync point only follows when the user
    /// enters a dive time here.
    position: f64,
    /// The picture we're waiting for.
    target: Option<f64>,
    /// When playing began, and from where.
    playing: Option<(Instant, f64)>,
    /// Decoded, but not due yet.
    upcoming: Option<PlayerFrame>,
    /// The picture without the overlay, reduced to at most 1080p, and which
    /// second it shows. The overlay lies on top of it in separate textures, so
    /// moving it around doesn't touch the picture.
    picture: Option<(egui::TextureHandle, f64)>,
    overlay: OverlayCache,
    /// The info box and the depth graph, as in `PARTS`.
    tiles: [Option<ShownTile>; 2],
    selected: Option<usize>,
    drag: Option<Drag>,
    /// The clip's dive, cached alongside the frame.
    log: Arc<DiveLog>,
    /// Edit buffer for the CSV sync field. Half-typed values like `1:` are
    /// held here and only written back to the clip once they parse.
    csv_sync_edit: String,
    csv_sync_error: Option<String>,
}

impl PreviewState {
    /// So the scrub buttons can't walk off the end of the video. 0 if ffprobe
    /// didn't say.
    fn duration_sec(&self) -> f64 {
        self.info.duration_sec.unwrap_or(0.0)
    }

    /// Takes what the player has for now. Returns an error to show.
    fn advance(&mut self, ctx: &egui::Context) -> Option<String> {
        let due = match (self.target, self.playing) {
            (Some(target), _) => target,
            (None, Some((since, from))) => from + since.elapsed().as_secs_f64(),
            (None, None) => return None,
        };
        // Frames are this close to where they were asked for.
        let half_a_frame = 0.5 / self.info.fps;
        let mut newest = None;
        let mut error = None;
        loop {
            let frame = match self.upcoming.take().map_or_else(|| self.player.try_next(), Next::Frame) {
                Next::Frame(frame) => frame,
                Next::NotYet => {
                    // Decoding can't keep up: play slower instead of jumping.
                    if self.playing.is_some() && self.target.is_none() {
                        let reached = newest
                            .as_ref()
                            .map_or(self.position, |frame: &PlayerFrame| frame.second);
                        if due - reached > 0.2 {
                            self.playing = Some((Instant::now(), reached));
                        }
                    }
                    break;
                }
                Next::End => {
                    self.ended = true;
                    (self.playing, self.target) = (None, None);
                    break;
                }
                Next::Failed(e) => {
                    (self.playing, self.target) = (None, None);
                    error = Some(e.to_string());
                    break;
                }
            };
            if self.target.is_some() {
                if frame.second + half_a_frame >= due {
                    self.target = None;
                    // Not while it was still loading.
                    self.playing = self.playing.map(|_| (Instant::now(), frame.second));
                    newest = Some(frame);
                    break;
                }
            } else if frame.second > due {
                self.upcoming = Some(frame);
                break;
            } else {
                newest = Some(frame);
            }
        }
        if let Some(frame) = newest {
            if self.playing.is_some() {
                self.position = frame.second;
            }
            self.picture = Some((load_picture(ctx, &frame.image), frame.second));
        }
        if self.playing.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(half_a_frame));
        }
        error
    }
}

fn open_player(ctx: &egui::Context, entry: &ClipEntry, info: &VideoInfo, second: f64) -> Player {
    let ctx = ctx.clone();
    let on_frame = move || ctx.request_repaint();
    let resolution = OutputResolution::Fhd1080p;
    Player::open(&entry.video_path, info, second, entry.rotation, resolution, on_frame)
}

struct ShownTile {
    texture: egui::TextureHandle,
    rendering: u64,
    area: Area,
}

/// Moving a part of the overlay, or resizing it by a corner.
struct Drag {
    /// How the part was when the drag began.
    before: Element,
    area: Area,
    /// How far the pointer has come, in picture pixels.
    moved: egui::Vec2,
    snapped: SnapLines,
}

/// The parts of the overlay, with the distances from the edges their named
/// positions stand for.
const PARTS: [(&str, (f64, f64)); 2] = [
    ("Info box", Layout::INFO_MARGIN),
    ("Depth profile", Layout::GRAPH_MARGIN),
];

fn layout_part(layout: &mut Layout, part: usize) -> &mut Element {
    match part {
        0 => &mut layout.info,
        _ => &mut layout.graph,
    }
}

/// Applies one scrub step to a video sync point, keeping it inside the clip.
/// `duration_sec` of 0 means ffprobe didn't report one, in which case only
/// the lower bound is enforced.
fn scrubbed_position(current: f64, delta: f64, duration_sec: f64) -> f64 {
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
    settings: Settings,
    presets: LayoutPresets,
    merge_output: String,
    project_file: Option<PathBuf>,
    test_excerpt: Excerpt,
    entries: Vec<ClipEntry>,
    selected: Option<usize>,
    status: String,
    progress: f32,
    fps: f64,
    remaining_sec: Option<f64>,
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
            settings: Settings::default(),
            presets: LayoutPresets::default(),
            merge_output: String::new(),
            project_file: None,
            test_excerpt: Excerpt {
                start_sec: 0.0,
                duration_sec: Excerpt::DEFAULT_DURATION_SEC,
            },
            entries: Vec::new(),
            selected: None,
            status: "Ready".to_string(),
            progress: 0.0,
            fps: 0.0,
            remaining_sec: None,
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
        let dropped: Vec<PathBuf> = ctx.input(|input| {
            let files = input.raw.dropped_files.iter();
            files.filter_map(|file| file.path.clone()).collect()
        });
        if !dropped.is_empty() {
            self.add_dropped(dropped);
        }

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
        self.ui_drop_hint(&ctx);

        if self.running {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
    }

    /// Called now and then, and on closing.
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        storage.set_string(SETTINGS_KEY, self.settings.to_json().to_string());
        storage.set_string(PRESETS_KEY, self.presets.to_json());
    }
}

const SETTINGS_KEY: &str = "settings";
const PRESETS_KEY: &str = "layouts";

impl App {
    /// Takes over the settings of the last session. Values from another
    /// version that mean nothing here are left at their default.
    fn restore_settings(&mut self, saved: Option<String>) {
        if let Some(json) = saved.and_then(|text| serde_json::from_str(&text).ok()) {
            self.settings = Settings::from_json(&json).0;
        }
    }

    fn poll_worker(&mut self, ctx: &egui::Context) {
        let mut done = None;
        if let Some(rx) = &self.worker_rx {
            while let Ok(event) = rx.try_recv() {
                match event {
                    WorkerEvent::Log(line) => self.log_lines.push(line),
                    WorkerEvent::Progress(p) => self.progress = p,
                    WorkerEvent::Status(text) => self.status = text,
                    WorkerEvent::Fps(f) => self.fps = f,
                    WorkerEvent::Remaining(sec) => self.remaining_sec = sec,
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
            if ui.button("Open project...").clicked() {
                let dialog = rfd::FileDialog::new().add_filter("Project", &[PROJECT_EXTENSION]);
                if let Some(file) = dialog.pick_file() {
                    self.open_project(&file);
                }
            }
            let button = ui.button("Save project...");
            if button
                .on_hover_text("Keeps the logs, clips, sync points and settings in a file")
                .clicked()
            {
                let mut dialog = rfd::FileDialog::new().add_filter("Project", &[PROJECT_EXTENSION]);
                if let Some(file) = &self.project_file {
                    dialog = dialog.set_file_name(file_label(file));
                    if let Some(folder) = file.parent() {
                        dialog = dialog.set_directory(folder);
                    }
                }
                if let Some(file) = dialog.save_file() {
                    self.save_project(&file);
                }
            }
        });
        ui.horizontal(|ui| {
            ui.label("Dive logs:");
            if ui.button("Add logs...").clicked() {
                let dialog = rfd::FileDialog::new().add_filter("Dive logs (CSV, UDDF, Subsurface)", &LOG_EXTENSIONS);
                if let Some(paths) = dialog.pick_files() {
                    self.add_logs(paths);
                }
            }
        });
        self.ui_log_list(ui);
        let arrange = self.ui_overlay_settings(ui);
        self.ui_output_settings(ui);
        egui::CollapsingHeader::new("More settings").show(ui, |ui| self.ui_more_settings(ui));
        match self.settings.options.mode {
            OutputMode::Overlay => {}
            OutputMode::Subtitles => {
                ui.label("Note: subtitle mode copies video/audio losslessly and additionally writes a .srt file next to the output.");
            }
            OutputMode::Transparent => {
                ui.label("Note: writes only the overlay, as a ProRes 4444 .mov file with a transparent background and no sound. Put it on a track above the clip in your editing program.");
            }
        }
        if !self.encoder_info.is_empty() {
            ui.label(format!("Encoder: {}", self.encoder_info));
        }
        if let Some(clip) = arrange {
            self.render_preview(clip, PreviewPurpose::Arrange, ui.ctx());
        }
    }

    /// What the overlay shows. Returns the clip to arrange it on if the user
    /// asked for that.
    fn ui_overlay_settings(&mut self, ui: &mut egui::Ui) -> Option<usize> {
        let clip_to_arrange_on = self.clip_to_arrange_on();
        let options = &mut self.settings.options;
        let mut arrange = false;
        ui.horizontal(|ui| {
            ui.label("Values:");
            let names: Vec<&str> = options.fields.iter().map(|field| field.label()).collect();
            egui::ComboBox::from_id_salt("fields")
                .selected_text(format!("{} of {} shown", names.len(), FIELDS.len()))
                // Stays open, as one usually wants to change several.
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                .height(400.0)
                .show_ui(ui, |ui| {
                    for field in FIELDS {
                        let mut shown = options.fields.contains(&field);
                        if ui.checkbox(&mut shown, field.label()).changed() {
                            let others = std::mem::take(&mut options.fields);
                            options.fields = FIELDS
                                .into_iter()
                                .filter(|other| if *other == field { shown } else { others.contains(other) })
                                .collect();
                        }
                    }
                })
                .response
                .on_hover_text(names.join(", "));
            egui::ComboBox::from_id_salt("units")
                .selected_text(options.look.units.label())
                .show_ui(ui, |ui| {
                    for units in UNIT_SYSTEMS {
                        ui.selectable_value(&mut options.look.units, units, units.label());
                    }
                });
            ui.add_enabled_ui(options.mode != OutputMode::Subtitles, |ui| {
                ui.label("Depth profile:");
                egui::ComboBox::from_id_salt("graph_style_combo")
                    .selected_text(options.graph.map_or("Off", |style| style.label()))
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut options.graph, None, "Off");
                        for style in GRAPH_STYLES {
                            ui.selectable_value(&mut options.graph, Some(style), style.label());
                        }
                    });
                if let Some(style) = options.graph {
                    self.settings.graph_style = style;
                }
            });
            arrange = ui
                .add_enabled(
                    options.mode != OutputMode::Subtitles && clip_to_arrange_on.is_some(),
                    egui::Button::new("Arrange overlay..."),
                )
                .on_hover_text("Move and resize the info box and the depth profile on a picture from your video")
                .on_disabled_hover_text(if options.mode == OutputMode::Subtitles {
                    "The video player decides where subtitles go"
                } else {
                    "Add a clip and its dive log first"
                })
                .clicked();
        });
        clip_to_arrange_on.filter(|_| arrange)
    }

    fn ui_output_settings(&mut self, ui: &mut egui::Ui) {
        let options = &mut self.settings.options;
        ui.horizontal(|ui| {
            ui.label("Mode:");
            egui::ComboBox::from_id_salt("mode")
                .selected_text(options.mode.label())
                .show_ui(ui, |ui| {
                    for mode in OUTPUT_MODES {
                        ui.selectable_value(&mut options.mode, mode, mode.label());
                    }
                });
            // Subtitle mode re-muxes losslessly, so there is nothing to
            // resize -- greyed out for the same reason as codec and quality.
            ui.add_enabled_ui(options.mode != OutputMode::Subtitles, |ui| {
                ui.label("Resolution:");
                egui::ComboBox::from_id_salt("resolution")
                    .selected_text(options.resolution.label())
                    .show_ui(ui, |ui| {
                        for opt in OUTPUT_RESOLUTIONS {
                            ui.selectable_value(&mut options.resolution, opt, opt.label());
                        }
                    });
            })
            .response
            .on_hover_text(
                "Downscales the output. Footage already at or below the chosen size is left untouched, and the aspect ratio is always preserved. Smaller frames encode much faster, and can bring a hardware encoder into range that the original resolution was too large for.",
            );
            ui.add_enabled_ui(options.mode == OutputMode::Overlay, |ui| {
                ui.label("Codec:");
                egui::ComboBox::from_id_salt("codec")
                    .selected_text(options.codec.label())
                    .show_ui(ui, |ui| {
                        for codec in CODECS {
                            ui.selectable_value(&mut options.codec, codec, codec.label());
                        }
                    });

                ui.label("Quality:");
                let level = QUALITIES.iter().find(|(_, quality, _)| *quality == options.quality);
                egui::ComboBox::from_id_salt("quality")
                    .selected_text(level.map_or(options.quality.name(), |(_, _, label)| label.to_string()))
                    .show_ui(ui, |ui| {
                        for (_, quality, label) in QUALITIES {
                            ui.selectable_value(&mut options.quality, quality, label);
                        }
                    });
            });
        });
    }

    /// What most people never need to change.
    fn ui_more_settings(&mut self, ui: &mut egui::Ui) {
        let options = &mut self.settings.options;
        let picks_preset = options.mode == OutputMode::Overlay && options.codec.supports_preset();
        ui.add_enabled_ui(picks_preset, |ui| {
            ui.horizontal(|ui| {
                ui.checkbox(&mut options.hw_accel, "Hardware acceleration (if available)");
                ui.label("Preset:");
                egui::ComboBox::from_id_salt("preset")
                    .selected_text(options.preset.as_str())
                    .show_ui(ui, |ui| {
                        for preset in PRESETS {
                            ui.selectable_value(&mut options.preset, preset, preset.as_str());
                        }
                    });
            });
        });
        ui.checkbox(&mut options.interpolate, "Interpolate between samples");
        ui.horizontal(|ui| {
            ui.label("Column mapping (e.g. time=TIME,depth=Depth):");
            // On leaving the field, not per keystroke: half a mapping would
            // make every log unreadable for a moment.
            if ui.text_edit_singleline(&mut self.settings.column_map).lost_focus() {
                self.reload_logs();
            }
        });
        let button = ui.add_enabled(
            self.settings != Settings::default(),
            egui::Button::new("Reset settings"),
        );
        if button
            .on_hover_text("Sets every setting back to how it was at first. Logs and clips stay.")
            .clicked()
        {
            self.settings = Settings::default();
            self.reload_logs();
        }
    }

    /// The clip whose picture the overlay is arranged on: the selected one, or
    /// the first that has a dive to show values from.
    fn clip_to_arrange_on(&self) -> Option<usize> {
        let has_dive = |entry: &ClipEntry| {
            let log = entry.placement.dive.and_then(|dive| self.logs.get(dive));
            log.is_some_and(|log| log.log.is_ok())
        };
        self.selected
            .filter(|index| self.entries.get(*index).is_some_and(has_dive))
            .or_else(|| self.entries.iter().position(has_dive))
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
                                let start = log.start_text().map_or(String::new(), |start| format!("{start}, "));
                                ui.label(format!("{start}{length} long, {} samples", log.samples.len()));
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
                self.logs.extend(LogEntry::load(&path, &self.settings.column_map));
            }
        }
        self.update_clips();
    }

    /// Adds every video and dive log in a folder, leaving out subfolders and the
    /// videos an earlier run put there.
    fn add_folder(&mut self, folder: &Path) {
        let FolderContents {
            logs,
            videos,
            earlier_results,
        } = match scan_folder(folder) {
            Ok(contents) => contents,
            Err(e) => {
                self.log_lines
                    .push(format!("Error: couldn't read {}: {e}", folder.display()));
                return;
            }
        };
        if logs.is_empty() && videos.is_empty() {
            self.log_lines
                .push(format!("No videos or dive logs found in {}.", folder.display()));
            return;
        }
        if earlier_results > 0 {
            self.log_lines
                .push(format!("Left out {earlier_results} video(s) made by an earlier run."));
        }
        self.add_logs(logs);
        self.add_clips(videos);
    }

    fn save_project(&mut self, file: &Path) {
        let project = Project {
            settings: self.settings.clone(),
            merge_output: Some(self.merge_output.trim())
                .filter(|path| !path.is_empty())
                .map(PathBuf::from),
            logs: self
                .logs
                .iter()
                .map(|log| ProjectLog {
                    path: log.path.clone(),
                    label: log.label.clone(),
                })
                .collect(),
            clips: self
                .entries
                .iter()
                .map(|clip| ProjectClip {
                    video_path: clip.video_path.clone(),
                    output_path: clip.output_path.clone(),
                    video_sync_sec: clip.video_sync_sec,
                    dive_time: Some(clip.csv_sync_mmss.clone()).filter(|time| !time.is_empty()),
                    dive: clip.placement.dive_fixed.then_some(clip.placement.dive),
                    rotation: clip.rotation,
                })
                .collect(),
        };
        match project.save(file) {
            Ok(()) => {
                self.log_lines.push(format!("Project saved: {}", file.display()));
                self.project_file = Some(file.to_path_buf());
            }
            Err(e) => self
                .log_lines
                .push(format!("Error: couldn't save {}: {e}", file.display())),
        }
    }

    /// Replaces everything that's loaded with the project.
    fn open_project(&mut self, file: &Path) {
        let (project, notes) = match Project::load(file) {
            Ok(loaded) => loaded,
            Err(e) => {
                self.log_lines.push(format!("Error: {e}"));
                return;
            }
        };
        let (logs, clips) = project.open();
        self.log_lines.push(format!("Project opened: {}", file.display()));
        self.log_lines.extend(notes);
        self.logs = logs;
        self.entries = project
            .clips
            .into_iter()
            .zip(clips)
            .map(|(saved, clip)| ClipEntry {
                video_path: saved.video_path,
                video_sync_sec: saved.video_sync_sec,
                csv_sync_mmss: saved.dive_time.unwrap_or_default(),
                output_path: saved.output_path,
                placement: clip.placement,
                noted_rotation: clip.noted_rotation,
                rotation: clip.rotation,
            })
            .collect();
        self.settings = project.settings;
        self.merge_output = project
            .merge_output
            .map_or(String::new(), |path| path.display().to_string());
        self.project_file = Some(file.to_path_buf());
        // All of these refer to clips that are gone.
        (self.selected, self.dialog, self.preview) = (None, None, None);
        self.update_clips();
    }

    /// Sorts files dropped onto the window by what they are.
    fn add_dropped(&mut self, paths: Vec<PathBuf>) {
        let (folders, files): (Vec<_>, Vec<_>) = paths.into_iter().partition(|path| path.is_dir());
        let (projects, files): (Vec<_>, Vec<_>) = files
            .into_iter()
            .partition(|path| has_extension(path, &[PROJECT_EXTENSION]));
        // First, as it replaces what's there.
        if let Some(project) = projects.last() {
            self.open_project(project);
        }
        let (logs, files): (Vec<_>, Vec<_>) = files.into_iter().partition(|path| has_extension(path, &LOG_EXTENSIONS));
        let (videos, others): (Vec<_>, Vec<_>) = files
            .into_iter()
            .partition(|path| has_extension(path, &VIDEO_EXTENSIONS));
        for folder in folders {
            self.add_folder(&folder);
        }
        if !logs.is_empty() {
            self.add_logs(logs);
        }
        if !videos.is_empty() {
            self.add_clips(videos);
        }
        if !others.is_empty() {
            let names: Vec<String> = others.iter().map(|path| file_label(path)).collect();
            self.log_lines.push(format!(
                "Can't use {}. Supported are videos ({}) and dive logs ({}).",
                names.join(", "),
                VIDEO_EXTENSIONS.join(", "),
                LOG_EXTENSIONS.join(", ")
            ));
        }
    }

    /// Re-reads every log, picking up a changed column mapping or file.
    /// Entries stay where they are, since clips refer to them by index.
    fn reload_logs(&mut self) {
        let mut files: HashMap<PathBuf, Vec<LogEntry>> = HashMap::new();
        let mut added = Vec::new();
        for entry in &mut self.logs {
            let dives = files
                .entry(entry.path.clone())
                .or_insert_with(|| LogEntry::load(&entry.path, &self.settings.column_map));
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
        place_clips(&spans, &mut placements, self.settings.auto_sync);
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
            ui.checkbox(&mut self.settings.merge, "Combine each dive's clips into one video")
                .on_hover_text("Sorted by dive time, joined back-to-back with no filler for the gaps. Only the combined file is kept. With several dives, each gets its own file with the log's name appended.");
            ui.add_enabled_ui(self.settings.merge, |ui| {
                ui.label("Output:");
                ui.text_edit_singleline(&mut self.merge_output);
                if ui.button("Save as").clicked() {
                    if let Some(path) = rfd::FileDialog::new().add_filter("MP4", &["mp4"]).save_file() {
                        self.merge_output = path.display().to_string();
                    }
                }
            });
        });
        if ui
            .checkbox(
                &mut self.settings.auto_sync,
                "Auto-sync the other clips from their recording times",
            )
            .on_hover_text("Sync one clip by hand (Sync preview); the others follow from how much later they started recording, also on other dives if the logs have a date and time. If a dive is off, sync one of its clips by hand too.")
            .changed()
        {
            self.update_clips();
        }
        if self.settings.auto_sync && self.entries.iter().all(|entry| entry.csv_sync_mmss.is_empty()) {
            ui.weak("Sync one clip by hand (Sync preview); the others follow from it.");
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
            .add_filter("Video", &VIDEO_EXTENSIONS)
            .pick_files()
        else {
            return;
        };

        self.add_clips(paths);
    }

    fn add_clips(&mut self, paths: Vec<PathBuf>) {
        let mut added = 0;
        for clip in probe_clips(paths) {
            if self.entries.iter().any(|e| e.video_path == clip.video_path) {
                continue;
            }
            self.entries.push(ClipEntry {
                output_path: clip.output_path,
                video_path: clip.video_path,
                video_sync_sec: 0.0,
                csv_sync_mmss: String::new(),
                placement: clip.placement,
                noted_rotation: clip.noted_rotation,
                rotation: clip.rotation,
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
                    self.render_preview(idx, PreviewPurpose::Sync, &ctx);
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
            rotation: Rotation,
            noted_rotation: Rotation,
            output: String,
        }
        let rows: Vec<Row> = self
            .entries
            .iter()
            .map(|e| {
                let extension = self.settings.options.mode.extension();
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
                    rotation: e.shown_rotation(),
                    noted_rotation: e.noted_rotation,
                    output: e.output_path.with_extension(extension).display().to_string(),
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
        let mut to_sync: Option<usize> = None;

        let mut turned: Option<(usize, Rotation)> = None;
        egui_extras::TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .column(egui_extras::Column::initial(180.0))
            .column(egui_extras::Column::initial(140.0))
            .column(egui_extras::Column::initial(185.0))
            .column(egui_extras::Column::initial(130.0))
            .column(egui_extras::Column::initial(170.0))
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
                    ui.strong("Rotation");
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
                            let mut text = egui::RichText::new(&entry.place);
                            if entry.outside {
                                text = text.color(egui::Color32::from_rgb(184, 92, 0));
                            }
                            // Not selectable, or a double click would select a word.
                            let label = egui::Label::new(text).selectable(false).sense(egui::Sense::click());
                            let response = ui.add(label).on_hover_text("Double-click to open the sync preview");
                            if response.clicked() {
                                clicked_index = Some(i);
                            }
                            if response.double_clicked() {
                                to_sync = Some(i);
                            }
                        });
                        row.col(|ui| {
                            ui.label(&entry.csv_sync);
                        });
                        row.col(|ui| {
                            let chosen = ui_rotation(ui, i, entry.rotation, entry.noted_rotation);
                            turned = chosen.map(|rotation| (i, rotation)).or(turned);
                        });
                        row.col(|ui| {
                            ui.add(egui::Label::new(&entry.output).truncate());
                        });
                    });
                }
            });

        if let Some((index, dive)) = chosen_dive {
            self.choose_dive(index, dive);
        }
        if let Some((index, rotation)) = turned {
            let ctx = ui.ctx().clone();
            self.rotate_clip(index, rotation, &ctx);
        }
        if let Some(i) = clicked_index {
            self.selected = Some(i);
        }
        if let Some(i) = to_sync {
            let ctx = ui.ctx().clone();
            self.render_preview(i, PreviewPurpose::Sync, &ctx);
        }
    }

    fn rotate_clip(&mut self, index: usize, rotation: Rotation, ctx: &egui::Context) {
        let entry = &mut self.entries[index];
        entry.rotation = Some(rotation).filter(|rotation| *rotation != entry.noted_rotation);
        if self.preview.as_ref().is_some_and(|preview| preview.clip_index == index) {
            self.reopen_preview(ctx);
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
                        let (placement, noted_rotation, rotation) = if slot.video_path == entry.video_path {
                            (slot.placement, slot.noted_rotation, slot.rotation)
                        } else {
                            let clip = probe_clips(vec![entry.video_path.clone()]).remove(0);
                            (clip.placement, clip.noted_rotation, clip.rotation)
                        };
                        *slot = ClipEntry {
                            placement,
                            noted_rotation,
                            rotation,
                            ..entry
                        };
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
        if let Some(error) = self.preview.as_mut().and_then(|preview| preview.advance(ctx)) {
            self.log_lines.push(format!("Preview failed: {error}"));
        }
        if let Some(preview) = self.preview.as_mut().filter(|preview| preview.playing.is_some()) {
            let entry = self.entries.get(preview.clip_index);
            if let Some(entry) = entry.filter(|entry| !entry.csv_sync_mmss.is_empty()) {
                preview.csv_sync_edit = format_duration(entry.dive_sec_at(preview.position));
            }
        }
        if self.preview.as_ref().unwrap().purpose == PreviewPurpose::Arrange {
            let mut open = true;
            egui::Window::new("Arrange overlay")
                .open(&mut open)
                .resizable(true)
                .default_size([900.0, 640.0])
                .show(ctx, |ui| self.ui_preview_picture(ui));
            if !open {
                self.preview = None;
            }
            return;
        }
        let clip_index = self.preview.as_ref().unwrap().clip_index;
        let mut go_to: Option<f64> = None;
        let mut play: Option<bool> = None;
        let playing = self.preview.as_ref().is_some_and(|preview| preview.playing.is_some());
        let mut reload = false;
        let mut csv_sync_edited = false;
        let mut turned: Option<Rotation> = None;
        let mut open = true;

        egui::Window::new("Sync preview")
            .open(&mut open)
            .resizable(true)
            .default_size([900.0, 680.0])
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
                    ui.horizontal(|ui| {
                        ui.label("Rotation:");
                        turned = ui_rotation(ui, usize::MAX, entry.shown_rotation(), entry.noted_rotation);
                    });
                }

                ui.weak("1. Play or scrub to a frame where the dive computer is readable.");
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
                            let preview = self.preview.as_ref();
                            go_to = preview.map(|p| scrubbed_position(p.position, delta, p.duration_sec()));
                        }
                    }
                    if ui.button("Reload").clicked() {
                        reload = true;
                    }
                });
                ui.horizontal(|ui| {
                    let Some(preview) = self.preview.as_mut() else { return };
                    let label = if playing { "Pause" } else { "Play" };
                    if ui.add_sized([50.0, 18.0], egui::Button::new(label)).clicked() {
                        play = Some(!playing);
                    }
                    let duration = preview.duration_sec();
                    if duration > 0.0 {
                        ui.spacing_mut().slider_width = (ui.available_width() - 170.0).max(100.0);
                        let mut second = preview.position;
                        let last = scrubbed_position(duration, 0.0, duration);
                        let slider = ui.add(egui::Slider::new(&mut second, 0.0..=last).show_value(false));
                        // While dragging, the next picture is only asked for
                        // once the last one is there.
                        if slider.changed() && (preview.target.is_none() || !slider.dragged()) {
                            go_to = Some(second);
                        } else if slider.changed() {
                            preview.position = second;
                        }
                        if slider.drag_stopped() {
                            go_to = Some(second);
                        }
                        ui.label(format!("{second:.2} s of {duration:.2} s"));
                    } else {
                        ui.label(format!("{:.2} s", preview.position));
                    }
                    if preview.target.is_some() {
                        ui.spinner();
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
                        if response.gained_focus() && playing {
                            play = Some(false);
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
                if let Some(dive_time) = self.suggested_dive_time(clip_index).filter(|_| !playing) {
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

                self.ui_preview_picture(ui);
            });

        if !open {
            self.preview = None;
            return;
        }

        if let Some(rotation) = turned {
            self.rotate_clip(clip_index, rotation, ctx);
        }
        if let Some(second) = go_to {
            self.show_second(second, ctx);
        } else if reload {
            let position = self.preview.as_ref().map(|preview| preview.position);
            self.render_preview(clip_index, PreviewPurpose::Sync, ctx);
            if let Some(position) = position {
                self.show_second(position, ctx);
            }
        } else if play == Some(true) {
            self.play_preview(ctx);
        } else if play == Some(false) && !csv_sync_edited {
            self.pause_preview();
        } else if csv_sync_edited {
            if let Some(preview) = self.preview.as_mut() {
                preview.playing = None;
            }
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
                    let position = self.preview.as_ref().map(|preview| preview.position);
                    if let (Some(entry), Some(position)) = (self.entries.get_mut(clip_index), position) {
                        entry.csv_sync_mmss = text.trim().to_string();
                        entry.video_sync_sec = position;
                    }
                    self.update_clips();
                    if let Some(preview) = self.preview.as_mut() {
                        preview.csv_sync_error = None;
                    }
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
    fn render_preview(&mut self, idx: usize, purpose: PreviewPurpose, ctx: &egui::Context) {
        self.reload_logs();
        match self.try_render_preview(idx, purpose, ctx) {
            Ok(preview) => self.preview = Some(preview),
            Err(e) => self.log_lines.push(format!("Preview failed: {e}")),
        }
    }

    /// Goes to another place in the clip. This doesn't change its sync.
    fn show_second(&mut self, second: f64, ctx: &egui::Context) {
        let Some(preview) = self.preview.as_mut() else { return };
        let Some(entry) = self.entries.get(preview.clip_index) else {
            return;
        };
        // Just ahead, it's faster to let the player get there.
        const NEAR_SEC: f64 = 1.0;
        let reached = preview.picture.as_ref().map_or(f64::INFINITY, |(_, shown)| *shown);
        let ahead = second - reached;
        if preview.ended || preview.target.is_some() || !(0.5 / preview.info.fps..=NEAR_SEC).contains(&ahead) {
            preview.player = open_player(ctx, entry, &preview.info, second);
            (preview.upcoming, preview.ended) = (None, false);
        }
        preview.position = second;
        preview.target = Some(second);
        self.pause_preview();
    }

    fn play_preview(&mut self, ctx: &egui::Context) {
        let Some(preview) = self.preview.as_ref() else { return };
        // From the end, start over.
        if preview.ended {
            self.show_second(0.0, ctx);
        }
        if let Some(preview) = self.preview.as_mut() {
            preview.playing = Some((Instant::now(), preview.position));
        }
    }

    /// Stays where playing got to, and shows the dive time there.
    fn pause_preview(&mut self) {
        let Some(preview) = self.preview.as_mut() else { return };
        preview.playing = None;
        let Some(entry) = self.entries.get_mut(preview.clip_index) else {
            return;
        };
        if entry.csv_sync_mmss.is_empty() {
            // Only where the preview opens the next time.
            entry.video_sync_sec = preview.position;
        } else if (preview.position - entry.video_sync_sec).abs() < 1e-3 {
            preview.csv_sync_edit = entry.csv_sync_mmss.clone();
        } else {
            preview.csv_sync_edit = format_signed_duration_precise(entry.dive_sec_at(preview.position));
        }
        preview.csv_sync_error = None;
    }

    /// The clip is turned differently now.
    fn reopen_preview(&mut self, ctx: &egui::Context) {
        let Some(preview) = self.preview.as_mut() else { return };
        let Some(entry) = self.entries.get(preview.clip_index) else {
            return;
        };
        let info = preview.info.clone().rotated(entry.rotation);
        preview.size = (info.width, info.height);
        preview.picture = None;
        let position = preview.position;
        self.show_second(position, ctx);
    }

    /// The preview's picture with the overlay on top. When arranging, both of
    /// its parts can be dragged around and resized there.
    fn ui_preview_picture(&mut self, ui: &mut egui::Ui) {
        let Some(preview) = self.preview.as_mut() else { return };
        let Some(entry) = self.entries.get(preview.clip_index) else {
            return;
        };
        let options = &mut self.settings.options;
        let arranging = preview.purpose == PreviewPurpose::Arrange;
        let editable = arranging && options.mode != OutputMode::Subtitles;
        if editable {
            ui_layout_controls(ui, &mut options.look.layout, &mut preview.selected, &mut self.presets);
        } else if arranging {
            ui.weak("Where subtitles go, how big they are and whether they show is up to the video player.");
        }

        let size = egui::vec2(preview.size.0 as f32, preview.size.1 as f32);
        // Room for the line of text below.
        let available = ui.available_size() - egui::vec2(0.0, 24.0);
        let scale = (available.x / size.x).min(available.y / size.y).clamp(0.05, 1.0);
        let (picture, response) = ui.allocate_exact_size(size * scale, egui::Sense::click());
        if editable {
            if response.clicked() {
                preview.selected = None;
            }
            edit_layout(ui, preview, picture, &mut options.look.layout);
        }

        let dive_sec = entry.dive_sec_at(preview.position);
        let (samples, times) = (&preview.log.samples[..], &preview.log.times[..]);
        let units = options.look.units;
        let lines = build_overlay_lines(&options.fields, samples, times, dive_sec, options.interpolate, units);
        let graph = options.graph.map(|style| Graph {
            samples,
            times,
            dive_sec,
            style,
        });
        preview.overlay.fix_info_width(&options.fields, samples, times, units);
        let tiles = preview.overlay.tiles(&lines, graph, &options.look, preview.size);

        let painter = ui.painter_at(picture);
        let whole = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
        match &preview.picture {
            Some((texture, _)) => painter.image(texture.id(), picture, whole, egui::Color32::WHITE),
            None => painter.rect_filled(picture, 0.0, egui::Color32::from_gray(40)),
        };
        for (part, (shown, tile)) in preview.tiles.iter_mut().zip(tiles).enumerate() {
            let Some(tile) = tile else {
                *shown = None;
                continue;
            };
            match shown {
                Some(shown) if shown.rendering == tile.rendering => shown.area = tile.area,
                _ => {
                    let (w, h) = tile.image.dimensions();
                    let pixels = tile.image.as_raw();
                    let image = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], pixels);
                    let texture = ui
                        .ctx()
                        .load_texture(PARTS[part].0, image, egui::TextureOptions::default());
                    *shown = Some(ShownTile {
                        texture,
                        rendering: tile.rendering,
                        area: tile.area,
                    });
                }
            }
            let Some(shown) = shown else { continue };
            let rect = on_screen(&shown.area, picture, scale);
            painter.image(shown.texture.id(), rect, whole, egui::Color32::WHITE);
            if editable && preview.selected == Some(part) {
                let accent = ui.visuals().selection.bg_fill;
                painter.rect_stroke(rect, 0.0, egui::Stroke::new(1.5, accent), egui::StrokeKind::Outside);
                for corner in CORNERS {
                    painter.circle(
                        corner_of(rect, corner),
                        5.0,
                        egui::Color32::WHITE,
                        egui::Stroke::new(1.5, accent),
                    );
                }
            }
        }
        if let Some(drag) = &preview.drag {
            let line = egui::Stroke::new(1.0, egui::Color32::from_rgb(255, 200, 0));
            if let Some(x) = drag.snapped.x {
                painter.vline(picture.left() + x as f32 * scale, picture.y_range(), line);
            }
            if let Some(y) = drag.snapped.y {
                painter.hline(picture.x_range(), picture.top() + y as f32 * scale, line);
            }
        }
        ui.label(lines.join(" | "));
    }

    fn try_render_preview(
        &self,
        idx: usize,
        purpose: PreviewPurpose,
        ctx: &egui::Context,
    ) -> anyhow::Result<PreviewState> {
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
        let info = probe_video(&entry.video_path)?;
        let shown = info.clone().rotated(entry.rotation);
        if shown.width == 0 || shown.height == 0 {
            anyhow::bail!("Could not determine video resolution: {}", entry.video_path.display());
        }
        let position = entry.video_sync_sec;
        Ok(PreviewState {
            purpose,
            clip_index: idx,
            player: open_player(ctx, entry, &info, position),
            info,
            size: (shown.width, shown.height),
            ended: false,
            position,
            target: Some(position),
            playing: None,
            upcoming: None,
            picture: None,
            overlay: OverlayCache::new(),
            tiles: [None, None],
            selected: None,
            drag: None,
            log,
            csv_sync_edit: entry.csv_sync_mmss.clone(),
            csv_sync_error: None,
        })
    }

    /// Covers the window while files are held over it.
    fn ui_drop_hint(&self, ctx: &egui::Context) {
        if ctx.input(|input| input.raw.hovered_files.is_empty()) {
            return;
        }
        let area = ctx.content_rect();
        let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("drop_hint")));
        painter.rect_filled(area, 0.0, egui::Color32::from_black_alpha(200));
        painter.text(
            area.center(),
            egui::Align2::CENTER_CENTER,
            "Drop videos, dive logs or folders here",
            egui::FontId::proportional(24.0),
            egui::Color32::WHITE,
        );
    }

    fn ui_execution(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!self.running, egui::Button::new("Start processing"))
                .clicked()
            {
                self.start_processing(ctx, None);
            }
            if ui.add_enabled(self.running, egui::Button::new("Cancel")).clicked() {
                self.cancel_flag.store(true, Ordering::Relaxed);
                self.log_lines.push("Cancel requested...".to_string());
                self.status = "Cancelling...".to_string();
            }
            ui.separator();
            let button = ui.add_enabled(!self.running, egui::Button::new("Test export"));
            if button
                .on_hover_text("Renders a few seconds of the selected clip with these settings, as a separate file")
                .clicked()
            {
                self.start_processing(ctx, Some(self.test_excerpt));
            }
            let seconds = |value| egui::DragValue::new(value).suffix(" s").speed(0.5);
            ui.label("from");
            ui.add(seconds(&mut self.test_excerpt.start_sec).range(0.0..=f64::MAX));
            ui.label("for");
            ui.add(seconds(&mut self.test_excerpt.duration_sec).range(1.0..=600.0));
            ui.separator();
            ui.label(&self.status);
        });

        let bar_text = if self.running && self.fps > 0.0 {
            let left = self
                .remaining_sec
                .map_or(String::new(), |sec| format!(", {}", format_remaining(sec)));
            format!("{}% ({:.1} fps{left})", self.progress as i32, self.fps)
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

    /// Renders everything, or with `test` just that part of the selected clip.
    fn start_processing(&mut self, ctx: &egui::Context, test: Option<Excerpt>) {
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

        if self.settings.options.fields.is_empty() {
            self.log_lines
                .push("Error: please choose at least one value to show.".to_string());
            return;
        }
        if let Err(e) = parse_column_map(&self.settings.column_map) {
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

        let merge_output = if self.settings.merge && test.is_none() {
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

        let mut dives = self.plan_dives(merge_output.as_deref());
        if test.is_some() && !dives.is_empty() {
            let selected = self.selected.and_then(|index| self.entries.get(index));
            let video = selected.map(|entry| entry.video_path.clone());
            dives = test_run(dives, video.as_deref()).into_iter().collect();
            if dives.is_empty() {
                self.log_lines
                    .push("Error: the selected clip isn't synced yet, so there is nothing to test.".to_string());
                return;
            }
        }
        if dives.is_empty() {
            self.log_lines
                .push("Error: no clip is synced. Select one, open Sync preview and enter its dive time.".to_string());
            return;
        }

        set_extension(&mut dives, self.settings.options.mode);
        let config = WorkerConfig {
            dives,
            options: ProcessingOptions {
                excerpt: test,
                ..self.settings.options.clone()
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
        self.remaining_sec = None;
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
        let clips: Vec<BatchClip> = self
            .entries
            .iter()
            .map(|entry| BatchClip {
                video_path: entry.video_path.clone(),
                output_path: entry.output_path.clone(),
                placement: entry.placement,
                noted_rotation: entry.noted_rotation,
                rotation: entry.rotation,
            })
            .collect();
        let (dives, lines) = plan_runs(&self.logs, &clips, merge_output);
        self.log_lines.extend(lines);
        dives
    }
}

/// Returns the rotation if the user chose another one.
fn ui_rotation(ui: &mut egui::Ui, salt: usize, shown: Rotation, noted: Rotation) -> Option<Rotation> {
    let mut chosen = shown;
    egui::ComboBox::from_id_salt(("rotation", salt))
        .width(150.0)
        .selected_text(shown.label())
        .show_ui(ui, |ui| {
            for rotation in ROTATIONS {
                ui.selectable_value(&mut chosen, rotation, rotation.label());
            }
        })
        .response
        .on_hover_text(format!(
            "How the recorded picture is turned. The camera noted: {}. Under water it often gets that wrong.",
            noted.label()
        ));
    (chosen != shown).then_some(chosen)
}

fn load_picture(ctx: &egui::Context, frame: &RgbImage) -> egui::TextureHandle {
    let (w, h) = frame.dimensions();
    let image = egui::ColorImage::from_rgb([w as usize, h as usize], frame.as_raw());
    ctx.load_texture("preview", image, egui::TextureOptions::default())
}

/// Where a part of the picture is in the window.
fn on_screen(area: &Area, picture: egui::Rect, scale: f32) -> egui::Rect {
    let corner = egui::vec2(area.x as f32, area.y as f32) * scale;
    let size = egui::vec2(area.width as f32, area.height as f32) * scale;
    egui::Rect::from_min_size(picture.min + corner, size)
}

fn corner_of(rect: egui::Rect, corner: Corner) -> egui::Pos2 {
    egui::pos2(
        if corner.right { rect.right() } else { rect.left() },
        if corner.bottom { rect.bottom() } else { rect.top() },
    )
}

/// Dragging and the arrow keys in the preview's picture. Works on the areas
/// shown last, which is what the user is pointing at.
fn edit_layout(ui: &mut egui::Ui, preview: &mut PreviewState, picture: egui::Rect, layout: &mut Layout) {
    /// On screen, so that it feels the same at every size of the window.
    const SNAP_DISTANCE: f32 = 8.0;
    const HANDLE_SIZE: f32 = 16.0;
    let frame = preview.size;
    let scale = picture.width() / frame.0 as f32;

    let mut grabbed = Vec::new();
    for (part, tile) in preview.tiles.iter().enumerate() {
        let Some(tile) = tile else { continue };
        let rect = on_screen(&tile.area, picture, scale);
        let id = ui.id().with(("part", part));
        let response = ui.interact(rect, id, egui::Sense::click_and_drag());
        grabbed.push((part, None, response.on_hover_cursor(egui::CursorIcon::Grab)));
        if preview.selected != Some(part) {
            continue;
        }
        for corner in CORNERS {
            let handle = egui::Rect::from_center_size(corner_of(rect, corner), egui::Vec2::splat(HANDLE_SIZE));
            let id = id.with((corner.right, corner.bottom));
            let cursor = if corner.right == corner.bottom {
                egui::CursorIcon::ResizeNwSe
            } else {
                egui::CursorIcon::ResizeNeSw
            };
            let response = ui.interact(handle, id, egui::Sense::drag());
            grabbed.push((part, Some(corner), response.on_hover_cursor(cursor)));
        }
    }

    for (part, corner, response) in grabbed {
        let Some(area) = preview.tiles[part].as_ref().map(|tile| tile.area) else {
            continue;
        };
        let element = layout_part(layout, part);
        if response.clicked() || response.drag_started() {
            preview.selected = Some(part);
        }
        if response.drag_started() {
            preview.drag = Some(Drag {
                before: *element,
                area,
                moved: egui::Vec2::ZERO,
                snapped: SnapLines::default(),
            });
        }
        let Some(drag) = preview.drag.as_mut() else { continue };
        if response.dragged() {
            drag.moved += response.drag_delta() / scale;
            match corner {
                None => {
                    let wanted = Area {
                        x: area_within(drag.area.x, drag.moved.x, area.width, frame.0),
                        y: area_within(drag.area.y, drag.moved.y, area.height, frame.1),
                        ..area
                    };
                    let exact = ui.input(|input| input.modifiers.alt);
                    let tolerance = if exact { 0.0 } else { SNAP_DISTANCE / scale };
                    drag.snapped = element.move_to(wanted, frame, PARTS[part].1, tolerance as f64);
                }
                Some(corner) => {
                    let start = on_screen(&drag.area, egui::Rect::ZERO, 1.0);
                    let to = corner_of(start, corner) + drag.moved;
                    element.resize(&drag.before, &drag.area, corner, (to.x as f64, to.y as f64), frame);
                }
            }
        }
        if response.drag_stopped() {
            // Resizing measures from the corner that stayed put.
            if corner.is_some() {
                element.position = Position::of(&area, frame);
            }
            preview.drag = None;
        }
    }

    let typing = ui.ctx().memory(|memory| memory.focused().is_some());
    let Some((part, tile)) = preview
        .selected
        .and_then(|part| Some((part, preview.tiles[part].as_ref()?)))
    else {
        return;
    };
    if typing || preview.drag.is_some() {
        return;
    }
    let (mut x, mut y, shift) = ui.input(|input| {
        let pressed = |key| input.num_presses(key) as i32;
        (
            pressed(egui::Key::ArrowRight) - pressed(egui::Key::ArrowLeft),
            pressed(egui::Key::ArrowDown) - pressed(egui::Key::ArrowUp),
            input.modifiers.shift,
        )
    });
    if (x, y) != (0, 0) {
        // Parts sit on even pixels, so anything less wouldn't move them.
        let step = (frame.1 as i32 / if shift { 100 } else { 1000 }).max(2);
        (x, y) = (x * step, y * step);
        let wanted = Area {
            x: area_within(tile.area.x, x as f32, tile.area.width, frame.0),
            y: area_within(tile.area.y, y as f32, tile.area.height, frame.1),
            ..tile.area
        };
        layout_part(layout, part).move_to(wanted, frame, PARTS[part].1, 0.0);
    }
}

/// `start` moved by `by`, without leaving the picture.
fn area_within(start: i32, by: f32, size: i32, frame: u32) -> i32 {
    (start + by.round() as i32).clamp(0, (frame as i32 - size).max(0))
}

/// The numbers behind the drag and drop, and the saved layouts.
fn ui_layout_controls(
    ui: &mut egui::Ui,
    layout: &mut Layout,
    selected: &mut Option<usize>,
    presets: &mut LayoutPresets,
) {
    ui.weak("Drag the info box or the depth profile to move it, or its corners to resize it. Alt turns off snapping, the arrow keys move it in small steps.");
    let part = selected.unwrap_or(0);
    ui.horizontal(|ui| {
        for (index, (name, _)) in PARTS.iter().enumerate() {
            if ui.selectable_label(part == index, *name).clicked() {
                *selected = Some(index);
            }
        }
        ui.separator();
        let (_, margin) = PARTS[part];
        let element = layout_part(layout, part);
        ui_position(ui, "editor", element, margin);
        for (distance, name) in [(&mut element.position.x, "x"), (&mut element.position.y, "y")] {
            let mut percent = *distance * 100.0;
            let drag = egui::DragValue::new(&mut percent).speed(0.1).max_decimals(2);
            if ui
                .add(drag.prefix(format!("{name} ")).suffix("%").range(-100.0..=100.0))
                .changed()
            {
                *distance = percent / 100.0;
            }
        }
        ui_percent(ui, &mut element.scale, Element::SCALE, "Size").on_hover_text("Size");
        let mut opacity = element.opacity * 100.0;
        let slider = egui::Slider::new(&mut opacity, 0.0..=100.0).integer().suffix("%");
        if ui.add(slider.text("background")).changed() {
            element.opacity = opacity / 100.0;
        }
    });
    ui.horizontal(|ui| {
        if ui
            .add_enabled(*layout != Layout::default(), egui::Button::new("Reset layout"))
            .clicked()
        {
            *layout = Layout::default();
        }
        ui.separator();
        let current = presets.saved.iter().find(|(_, saved)| saved == layout);
        egui::ComboBox::from_id_salt("layouts")
            .selected_text(current.map_or("Saved layouts", |(name, _)| name))
            .show_ui(ui, |ui| {
                for (name, saved) in &presets.saved {
                    if ui.selectable_label(saved == layout, name).clicked() {
                        *layout = *saved;
                        presets.name = name.clone();
                    }
                }
                if presets.saved.is_empty() {
                    ui.weak("None yet");
                }
            });
        ui.add(
            egui::TextEdit::singleline(&mut presets.name)
                .hint_text("Name")
                .desired_width(120.0),
        );
        let name = presets.name.trim().to_string();
        if ui.add_enabled(!name.is_empty(), egui::Button::new("Save")).clicked() {
            presets.save(name.clone(), *layout);
        }
        let exists = presets.saved.iter().any(|(saved, _)| *saved == name);
        if ui.add_enabled(exists, egui::Button::new("Delete")).clicked() {
            presets.saved.retain(|(saved, _)| *saved != name);
        }
    });
}

/// Layouts the user saved under a name, kept between sessions.
#[derive(Default)]
struct LayoutPresets {
    saved: Vec<(String, Layout)>,
    /// What's in the name field.
    name: String,
}

impl LayoutPresets {
    fn save(&mut self, name: String, layout: Layout) {
        match self.saved.iter_mut().find(|(saved, _)| *saved == name) {
            Some((_, saved)) => *saved = layout,
            None => self.saved.push((name, layout)),
        }
    }

    fn to_json(&self) -> String {
        let presets = self.saved.iter();
        let presets =
            presets.map(|(name, layout)| serde_json::json!({ "name": name, "layout": layout_to_json(layout) }));
        serde_json::Value::from_iter(presets).to_string()
    }

    fn from_json(text: &str) -> Self {
        let json: serde_json::Value = serde_json::from_str(text).unwrap_or_default();
        let presets = json.as_array().into_iter().flatten();
        let saved = presets.filter_map(|preset| {
            let name = preset["name"].as_str()?.to_string();
            Some((name, layout_from_json(&preset["layout"])))
        });
        Self {
            saved: saved.collect(),
            name: String::new(),
        }
    }
}

/// A drop-down with the named positions.
fn ui_position(ui: &mut egui::Ui, salt: &str, element: &mut Element, margin: (f64, f64)) {
    let at_usual_distance = |(_, _, horizontal, vertical)| Position::at(horizontal, vertical, margin);
    let current = element.position.named();
    let exact = element.position == at_usual_distance(current);
    egui::ComboBox::from_id_salt((salt, "position"))
        .width(95.0)
        .selected_text(if exact { current.1 } else { "Custom" })
        .show_ui(ui, |ui| {
            for position in POSITIONS {
                ui.selectable_value(&mut element.position, at_usual_distance(position), position.1);
            }
        });
}

/// A factor, shown as a percentage.
fn ui_percent(
    ui: &mut egui::Ui,
    factor: &mut f64,
    allowed: std::ops::RangeInclusive<f64>,
    name: &str,
) -> egui::Response {
    let mut percent = (*factor * 100.0).round();
    let allowed = allowed.start() * 100.0..=allowed.end() * 100.0;
    let drag = egui::DragValue::new(&mut percent).suffix("%").range(allowed);
    let response = ui.add(drag.prefix(format!("{name} ")));
    if response.changed() {
        *factor = percent / 100.0;
    }
    response
}

fn run_worker(
    config: WorkerConfig,
    cancel_flag: &Arc<AtomicBool>,
    tx: &Sender<WorkerEvent>,
    ctx: &egui::Context,
) -> Result<bool, String> {
    // Combining a dive's clips isn't per-frame work, so it gets its own label
    // and bar, which the next dive has to take back.
    let mut combining = false;
    process_runs(config.dives, &config.options, cancel_flag, |event| {
        let was_combining = std::mem::replace(&mut combining, matches!(event, BatchEvent::Combining { .. }));
        let send = |event| {
            let _ = tx.send(event);
        };
        match event {
            BatchEvent::Log(line) => send(WorkerEvent::Log(line)),
            BatchEvent::Encoder { description, .. } => send(WorkerEvent::Encoder(description)),
            BatchEvent::Frames {
                fps,
                percent,
                remaining_sec,
                ..
            } => {
                send(WorkerEvent::Progress(percent));
                send(WorkerEvent::Remaining(remaining_sec));
                if let Some(fps) = fps {
                    send(WorkerEvent::Fps(fps));
                }
            }
            BatchEvent::Combining { done_sec, total_sec } => {
                let position = if total_sec > 0.0 {
                    format!(" {} / {}", format_duration(done_sec), format_duration(total_sec))
                } else {
                    String::new()
                };
                send(WorkerEvent::Fps(0.0));
                send(WorkerEvent::Remaining(None));
                send(WorkerEvent::Progress((done_sec * 100.0 / total_sec.max(0.001)) as f32));
                send(WorkerEvent::Status(format!("Combining clips...{position}")));
            }
        }
        if was_combining && !combining {
            send(WorkerEvent::Status("Processing...".to_string()));
        }
        ctx.request_repaint();
    })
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
            ..Default::default()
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
    fn settings_come_back_unless_they_are_unusable() {
        let mut app = App::default();
        app.settings.auto_sync = false;
        app.settings.options.interpolate = true;
        let saved = app.settings.to_json().to_string();

        let mut next = App::default();
        next.restore_settings(Some(saved));
        assert_eq!(next.settings, app.settings);

        for unusable in [None, Some("{broken".to_string()), Some("[]".to_string())] {
            let mut app = App::default();
            app.restore_settings(unusable);
            assert_eq!(app.settings, Settings::default());
        }
    }

    #[test]
    fn a_project_brings_everything_back() {
        let dir = make_test_dir("project");
        let csv_path = dir.join("dive.csv");
        std::fs::write(&csv_path, "sample time (min),sample depth (m)\n0:00,1.0\n1:00,2.0\n").unwrap();
        let a = synth_clip(&dir, "a.mp4", 1, 5);
        let b = synth_clip(&dir, "b.mp4", 1, 5);
        let mut app = app_with(&csv_path, &[(&a, "0:10"), (&b, "")]);
        app.entries[0].video_sync_sec = 0.5;
        app.entries[0].rotation = Some(Rotation::Half);
        app.choose_dive(1, None);
        app.update_clips();
        app.settings.options.interpolate = true;
        app.merge_output = dir.join("all.mp4").display().to_string();
        let file = dir.join("day.diveoverlay");
        app.save_project(&file);

        let mut other = App::default();
        other.add_dropped(vec![file.clone()]);
        assert_eq!(other.settings, app.settings);
        assert_eq!(other.merge_output, app.merge_output);
        assert_eq!(other.logs.len(), 1);
        for (read, saved) in other.entries.iter().zip(&app.entries) {
            assert_eq!(read.video_path, saved.video_path);
            assert_eq!(read.output_path, saved.output_path);
            assert_eq!(read.csv_sync_mmss, saved.csv_sync_mmss);
            assert_eq!(read.video_sync_sec, saved.video_sync_sec);
            assert_eq!(read.placement, saved.placement);
            assert_eq!(read.rotation, saved.rotation);
        }
        assert_eq!(other.entries[0].placement.sync.unwrap().dive_start_sec, 9.5);
        assert_eq!(other.entries[1].placement.dive, None, "the user said none");
        assert_eq!(other.plan_dives(None)[0].jobs[0].rotation, Some(Rotation::Half));

        std::fs::remove_file(&b).unwrap();
        other.open_project(&file);
        let missing = |line: &String| line.contains("video not found") && line.contains("b.mp4");
        assert!(other.log_lines.iter().any(missing), "{:?}", other.log_lines);
        assert_eq!(other.entries.len(), 2);
    }

    /// Drives the preview window with a mouse and a keyboard that aren't there.
    #[test]
    fn the_overlay_is_edited_by_dragging_it() {
        let dir = make_test_dir("editor");
        let csv_path = dir.join("dive.csv");
        std::fs::write(&csv_path, "sample time (min),sample depth (m)\n0:00,1.0\n1:00,2.0\n").unwrap();
        let video = dir.join("big.mp4");
        let status = Command::new("ffmpeg")
            .args(["-y", "-v", "error", "-f", "lavfi", "-i", "color=gray:s=1920x1080:d=0.2"])
            .arg(&video)
            .status();
        assert!(status.unwrap().success());
        let mut app = app_with(&csv_path, &[(&video, "0:10")]);
        app.settings.options.graph = Some(app.settings.graph_style);
        let ctx = egui::Context::default();
        assert_eq!(app.clip_to_arrange_on(), Some(0));
        app.render_preview(0, PreviewPurpose::Arrange, &ctx);

        let mut time = 0.0;
        let mut frame = |app: &mut App, events: Vec<egui::Event>| {
            time += 0.1;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1400.0, 1000.0))),
                time: Some(time),
                events,
                ..Default::default()
            };
            let mut picture = egui::Rect::NOTHING;
            let output = ctx.run_ui(input, |ui| app.ui_preview_window(ui.ctx()));
            let wanted = app
                .preview
                .as_ref()
                .unwrap()
                .picture
                .as_ref()
                .map(|(texture, _)| texture.id());
            let Some(wanted) = wanted else { return picture };
            for shape in output.shapes {
                let is_picture = matches!(&shape.shape, egui::Shape::Mesh(mesh) if mesh.texture_id == wanted);
                if is_picture || shape.shape.texture_id() == wanted {
                    picture = shape.shape.visual_bounding_rect();
                }
            }
            picture
        };
        wait_for_picture(&mut app, &ctx);
        for _ in 0..3 {
            frame(&mut app, Vec::new());
        }
        let picture = frame(&mut app, Vec::new());
        assert!(picture.width() > 300.0, "{picture:?}");
        let scale = picture.width() / 1920.0;

        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let drag = |frame: &mut dyn FnMut(&mut App, Vec<egui::Event>) -> egui::Rect,
                    app: &mut App,
                    from: egui::Pos2,
                    to: egui::Pos2| {
            frame(app, vec![egui::Event::PointerMoved(from)]);
            frame(app, vec![button(from, true)]);
            for step in 1..=5 {
                let pos = from + (to - from) * (step as f32 / 5.0);
                frame(app, vec![egui::Event::PointerMoved(pos)]);
            }
            frame(app, vec![button(to, false)]);
            frame(app, Vec::new());
        };
        let shown = |app: &App, part: usize| {
            let area = app.preview.as_ref().unwrap().tiles[part].as_ref().unwrap().area;
            (area, on_screen(&area, picture, scale))
        };

        // Almost into the top right corner, where it snaps to the margins.
        let (_, rect) = shown(&app, 0);
        let target = egui::pos2(picture.right() - 0.04 * picture.width() - 4.0, rect.top() + 4.0);
        drag(
            &mut frame,
            &mut app,
            rect.center(),
            rect.center() + (target - rect.right_top()),
        );
        let layout = app.settings.options.look.layout;
        assert_eq!(layout.info.position.name(), "top-right:4,6");
        assert_eq!(layout.graph, Layout::default().graph);
        assert_eq!(app.preview.as_ref().unwrap().selected, Some(0));

        // Twice as big, by its lower left corner.
        let (before, rect) = shown(&app, 0);
        let corner = rect.left_bottom();
        drag(
            &mut frame,
            &mut app,
            corner,
            corner + egui::vec2(-rect.width(), rect.height()),
        );
        let (after, _) = shown(&app, 0);
        let info = app.settings.options.look.layout.info;
        assert!((info.scale - 2.0).abs() < 0.03, "{}", info.scale);
        assert!((before.x + before.width - after.x - after.width).abs() <= 2);
        assert_eq!(info.position.named().0, "top-right");

        // The depth profile to somewhere in between, then a step to the right.
        let (_, rect) = shown(&app, 1);
        drag(
            &mut frame,
            &mut app,
            rect.center(),
            rect.center() + egui::vec2(100.0, -60.0),
        );
        let (dragged, _) = shown(&app, 1);
        assert!((dragged.x as f32 - 76.0 - 100.0 / scale).abs() < 4.0, "{dragged:?}");
        let key = egui::Event::Key {
            key: egui::Key::ArrowRight,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        frame(&mut app, vec![key]);
        frame(&mut app, Vec::new());
        assert_eq!(shown(&app, 1).0.x, dragged.x + 2);

        // Nothing of it in subtitle mode, nor while syncing.
        let before = app.settings.options.look.layout;
        let (_, rect) = shown(&app, 1);
        app.preview.as_mut().unwrap().purpose = PreviewPurpose::Sync;
        drag(
            &mut frame,
            &mut app,
            rect.center(),
            rect.center() + egui::vec2(50.0, 50.0),
        );
        assert_eq!(app.settings.options.look.layout, before);
        app.preview.as_mut().unwrap().purpose = PreviewPurpose::Arrange;
        app.settings.options.mode = OutputMode::Subtitles;
        let (_, rect) = shown(&app, 1);
        drag(
            &mut frame,
            &mut app,
            rect.center(),
            rect.center() + egui::vec2(50.0, 50.0),
        );
        assert_eq!(app.settings.options.look.layout, before);
    }

    #[test]
    fn settings_are_changed_through_the_menus() {
        let ctx = egui::Context::default();

        let dir = make_test_dir("menus");
        let csv_path = dir.join("dive.csv");
        std::fs::write(&csv_path, "sample time (min),sample depth (m)\n0:00,1.0\n1:00,2.0\n").unwrap();
        let [plain, turned] = ["plain.mp4", "turned.mp4"].map(|name| synth_clip(&dir, name, 1, 5));
        let mut app = app_with(&csv_path, &[(&plain, "0:10"), (&turned, "")]);
        app.settings = Settings::default();
        app.entries[1].noted_rotation = Rotation::Half;

        let mut time = 0.0;
        // Every text on screen with its position.
        let mut frame = |app: &mut App, events: Vec<egui::Event>| {
            time += 0.1;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 700.0))),
                time: Some(time),
                events,
                ..Default::default()
            };
            let output = ctx.run_ui(input, |ui| {
                app.ui_general(ui);
                app.ui_clip_table(ui);
            });
            let texts = output.shapes.into_iter().filter_map(|shape| match shape.shape {
                egui::Shape::Text(text) => Some((text.galley.text().to_string(), text.visual_bounding_rect().center())),
                _ => None,
            });
            texts.collect::<Vec<_>>()
        };
        let mut click_times = |app: &mut App, wanted: &str, times: usize| {
            frame(app, Vec::new());
            let texts = frame(app, Vec::new());
            let found: Vec<_> = texts.iter().filter(|(text, _)| text == wanted).collect();
            assert_eq!(found.len(), 1, "{wanted} in {texts:?}");
            let pos = found[0].1;
            let button = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            frame(app, vec![egui::Event::PointerMoved(pos)]);
            for _ in 0..times {
                frame(app, vec![button(true)]);
                frame(app, vec![button(false)]);
            }
        };
        let mut click = |app: &mut App, wanted: &str| click_times(app, wanted, 1);

        // The list stays open for the second one.
        click(&mut app, "5 of 10 shown");
        click(&mut app, "Mean depth so far");
        click(&mut app, "Heart rate");
        use Field::*;
        assert_eq!(app.settings.options.fields, [Time, Depth, MeanDepth, Temp, Pressure]);
        click(&mut app, "Dive Data Overlay");

        click(&mut app, "Off");
        click(&mut app, GRAPH_STYLES[2].label());
        assert_eq!(app.settings.options.graph, Some(GRAPH_STYLES[2]));

        // Each clip starts with what its camera noted.
        click(&mut app, Rotation::Half.label());
        click(&mut app, Rotation::Counterclockwise.label());
        let rotations = |app: &App| app.entries.iter().map(|e| e.rotation).collect::<Vec<_>>();
        assert_eq!(rotations(&app), [None, Some(Rotation::Counterclockwise)]);
        click(&mut app, Rotation::Counterclockwise.label());
        click(&mut app, Rotation::Half.label());
        assert_eq!(rotations(&app), [None, None]);

        click(&mut app, "More settings");
        // Until it has unfolded.
        for _ in 0..5 {
            click(&mut app, "Dive Data Overlay");
        }
        click(&mut app, "Interpolate between samples");
        assert!(app.settings.options.interpolate);
        click(&mut app, "Reset settings");
        assert_eq!(app.settings, Settings::default());

        let (place, _) = app.describe_clip(&app.entries[0]);
        click_times(&mut app, &place, 1);
        assert_eq!(app.selected, Some(0));
        assert!(app.preview.is_none(), "one click only selects");
        click_times(&mut app, &place, 2);
        let preview = app.preview.as_ref().expect("opened by the double click");
        assert!(preview.clip_index == 0 && preview.purpose == PreviewPurpose::Sync);
    }

    #[test]
    fn saved_layouts_come_back() {
        let mut presets = LayoutPresets::default();
        let mut layout = Layout::default();
        presets.save("plain".to_string(), layout);
        layout.info.scale = 1.4;
        presets.save("big".to_string(), layout);
        layout.info.opacity = 0.0;
        presets.save("big".to_string(), layout);
        let read = LayoutPresets::from_json(&presets.to_json());
        assert_eq!(read.saved, presets.saved);
        assert_eq!(read.saved.len(), 2);
        assert!(LayoutPresets::from_json("{broken").saved.is_empty());
    }

    #[test]
    fn dropped_files_go_where_they_belong() {
        let dir = make_test_dir("dropped");
        let csv = "sample time (min),sample depth (m)\n0:00,1.0\n0:01,2.0\n";
        std::fs::write(dir.join("dive.CSV"), csv).unwrap();
        std::fs::write(dir.join("notes.txt"), "").unwrap();
        let day = dir.join("day");
        std::fs::create_dir(&day).unwrap();
        std::fs::write(day.join("other.csv"), csv).unwrap();
        synth_clip(&dir, "b.mp4", 1, 5);
        std::fs::rename(dir.join("b.mp4"), dir.join("b.MP4")).unwrap();
        synth_clip(&dir, "a.mov", 1, 5);

        let mut app = App::default();
        let names = ["b.MP4", "notes.txt", "dive.CSV", "a.mov", "day"];
        app.add_dropped(names.map(|name| dir.join(name)).to_vec());

        let clips: Vec<String> = app.entries.iter().map(|e| file_label(&e.video_path)).collect();
        assert_eq!(clips, ["a.mov", "b.MP4"], "in the order of Add clips...");
        let logs: Vec<String> = app.logs.iter().map(LogEntry::name).collect();
        assert_eq!(logs, ["other.csv", "dive.CSV"]);
        let complaints: Vec<&String> = app.log_lines.iter().filter(|line| line.contains("Can't")).collect();
        assert!(
            matches!(&complaints[..], [line] if line.contains("notes.txt")),
            "{complaints:?}"
        );
    }

    fn wait_for_picture(app: &mut App, ctx: &egui::Context) {
        let started = Instant::now();
        while app.preview.as_ref().unwrap().target.is_some() {
            assert!(started.elapsed().as_secs() < 20, "no picture: {:?}", app.log_lines);
            assert_eq!(app.preview.as_mut().unwrap().advance(ctx), None);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn moving_through_the_video_leaves_the_sync_alone() {
        let dir = make_test_dir("playing");
        let csv_path = dir.join("dive.csv");
        std::fs::write(&csv_path, "sample time (min),sample depth (m)\n0:00,1.0\n1:00,2.0\n").unwrap();
        let clip = synth_clip(&dir, "a.mp4", 3, 10);
        let mut app = app_with(&csv_path, &[(&clip, "0:10")]);
        let ctx = egui::Context::default();
        app.render_preview(0, PreviewPurpose::Sync, &ctx);
        wait_for_picture(&mut app, &ctx);
        let synced = app.entries[0].placement;
        let shown = |app: &App| app.preview.as_ref().unwrap().picture.as_ref().unwrap().1;

        // Far ahead, a bit further, and back.
        for (second, text) in [(2.0, "00:12"), (2.5, "00:12.5"), (1.0, "00:11"), (0.0, "0:10")] {
            app.show_second(second, &ctx);
            wait_for_picture(&mut app, &ctx);
            assert!((shown(&app) - second).abs() < 0.051, "{second}: {}", shown(&app));
            assert_eq!(app.preview.as_ref().unwrap().csv_sync_edit, text);
            assert_eq!(app.entries[0].placement, synced);
        }

        // In real time, and stopping where it's paused.
        app.play_preview(&ctx);
        let started = Instant::now();
        while app.preview.as_ref().unwrap().position < 1.0 {
            app.preview.as_mut().unwrap().advance(&ctx);
            assert!(started.elapsed().as_secs() < 20);
        }
        assert!(started.elapsed().as_secs_f64() > 0.9, "{:?}", started.elapsed());
        app.pause_preview();
        let position = app.preview.as_ref().unwrap().position;
        assert_eq!(shown(&app), position);
        app.preview.as_mut().unwrap().advance(&ctx);
        assert_eq!(shown(&app), position);
        assert_eq!(app.entries[0].placement, synced);
        assert_eq!(app.entries[0].video_sync_sec, 0.0);

        // To the end, where it stops, and from there once more.
        app.play_preview(&ctx);
        while app.preview.as_ref().unwrap().playing.is_some() {
            app.preview.as_mut().unwrap().advance(&ctx);
            assert!(started.elapsed().as_secs() < 20);
        }
        assert!(shown(&app) > 2.85, "{}", shown(&app));
        app.play_preview(&ctx);
        wait_for_picture(&mut app, &ctx);
        assert!(shown(&app) < 0.5, "{}", shown(&app));
    }

    #[test]
    fn scrubbing_stays_inside_the_clip() {
        // Ordinary steps in both directions.
        assert_eq!(scrubbed_position(10.0, 5.0, 60.0), 15.0);
        assert_eq!(scrubbed_position(10.0, -5.0, 60.0), 5.0);
        // Never before the first frame...
        assert_eq!(scrubbed_position(2.0, -60.0, 60.0), 0.0);
        // ...and never past the last one, where the seek would decode nothing.
        assert_eq!(scrubbed_position(59.0, 60.0, 60.0), 59.95);
        // No duration reported: only the lower bound can be enforced.
        assert_eq!(scrubbed_position(10.0, 600.0, 0.0), 610.0);
        assert_eq!(scrubbed_position(10.0, -600.0, 0.0), 0.0);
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
            settings: Settings {
                column_map: "time=nope".to_string(),
                ..Settings::default()
            },
            ..App::default()
        };
        app.add_clips(vec![synth_stamped(&dir, "a.mp4", "14:10:00")]);
        app.add_logs(vec![path.clone()]);
        assert_eq!(names(&app), ["all.csv"]);
        assert!(app.logs[0].log.is_err());

        app.settings.column_map = "time=when".to_string();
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
