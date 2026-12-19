use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use anyhow::{anyhow, bail, Result};
use clap::Parser;

use dive_overlay_core::batch::{
    file_label, format_remaining, plan_runs, probe_clips, process_runs, scan_folder, set_extension, test_run,
    BatchClip, BatchEvent, DiveRun, LogEntry,
};
use dive_overlay_core::csv_data::{
    format_duration, format_signed_duration_precise, load_samples, parse_column_map, parse_duration_to_seconds,
    parse_fields,
};
use dive_overlay_core::dives::{place_clips, ClipSync, DiveLog, DiveSpan};
use dive_overlay_core::ffprobe::ensure_ffmpeg_available;
use dive_overlay_core::ffprobe::Rotation;
use dive_overlay_core::layout::{Element, Layout, Position, POSITIONS};
use dive_overlay_core::overlay::{GraphStyle, Look};
use dive_overlay_core::pipeline::{Codec, Excerpt, OutputMode, OutputResolution, Preset, ProcessingOptions, Quality};
use dive_overlay_core::project::Project;
use dive_overlay_core::settings::percent_to_factor;
use dive_overlay_core::sync::{compute_auto_sync, derive_output_path, parse_clip_spec, AutoSyncParams};
use dive_overlay_core::units::UnitSystem;
use dive_overlay_core::{ClipJob, CoreError};

/// Overlays dive telemetry from a CSV onto a video.
#[derive(Parser, Debug)]
#[command(about = "Overlays dive telemetry from a dive log onto a video", version = dive_overlay_core::version())]
struct Args {
    /// Path to the dive log: CSV, UDDF or Subsurface (.ssrf/.xml). Can be
    /// used multiple times, and a file may hold several dives; each clip is
    /// then assigned to its dive by the clocks.
    /// Optional with --folder, which otherwise uses every log in the folder
    #[arg(long, visible_alias = "log", required_unless_present_any = ["folder", "project"])]
    csv: Vec<PathBuf>,

    /// Renders a project saved in the GUI, with the settings in it. Only
    /// --dry-run and --test can be added
    #[arg(long, value_name = "FILE", conflicts_with_all = [
        "csv", "dive", "folder", "video", "output", "video_sync_sec", "csv_sync_mmss", "fields", "column_map", "units", "codec", "preset", "quality", "hw_accel", "resolution", "show_graph", "info_position", "info_size", "info_opacity", "graph_position", "graph_size", "graph_opacity", "graph_style", "interpolate", "rotate", "mode", "auto_sync", "base_clip", "clip", "merge_output"
    ])]
    project: Option<PathBuf>,

    /// Of logs that hold several dives, only use this one: its number, or its
    /// start time ("2026-09-06 13-50") if it has none. Can be used multiple times
    #[arg(long)]
    dive: Vec<String>,

    /// Process every video in this folder (not its subfolders). Sync one or
    /// more of them with --clip; the others follow from their recording times
    #[arg(long, conflicts_with_all = ["video", "output"])]
    folder: Option<PathBuf>,

    /// Only shows which clip goes where and what would be written
    #[arg(long)]
    dry_run: bool,

    /// Path to the video file (single-clip mode)
    #[arg(long)]
    video: Option<PathBuf>,

    /// Output file (default: <video_stem>_overlay.mp4)
    #[arg(long)]
    output: Option<PathBuf>,

    /// Second in the video at which the CSV sync time applies
    #[arg(long, default_value_t = 0.0)]
    video_sync_sec: f64,

    /// Dive time at the sync point (format mm:ss or hh:mm:ss)
    #[arg(long, default_value = "0:00")]
    csv_sync_mmss: String,

    /// Fields to display: time,depth,temp,pressure,hr
    #[arg(long, default_value = "time,depth,temp,pressure,hr")]
    fields: String,

    /// CSV column mapping: time=...,depth=...,temp=...,pressure=...,hr=...,date=...,clock=...
    /// Add units=imperial if the values are in ft, F and psi but the headers
    /// don't say so
    #[arg(long, default_value = "")]
    column_map: String,

    /// Units to show values in: metric (m, C, bar) or imperial (ft, F, psi)
    #[arg(long, default_value = "metric")]
    units: String,

    /// Video codec: auto, avc1, H264, hevc/H265, mp4v, XVID, MJPG
    #[arg(long, default_value = "auto")]
    codec: String,

    /// Encoder preset for H264/H265 (speed vs. compression):
    /// ultrafast, superfast, veryfast, faster, fast, medium, slow, slower,
    /// veryslow, placebo. Ignored for other codecs.
    #[arg(long, default_value = "veryfast")]
    preset: String,

    /// Picture quality: small, standard, high, best, or a number from 10 (best)
    /// to 40 on x264's CRF scale, which is translated for other encoders
    #[arg(long, default_value = "standard")]
    quality: String,

    /// Tries to use hardware acceleration (Intel Quick Sync, NVIDIA NVENC,
    /// or AMD AMF) for H264/H265; falls back to software automatically if no
    /// matching hardware is found. Ignored for other codecs.
    #[arg(long)]
    hw_accel: bool,

    /// Output resolution: original, 4k, 1080p, 720p. Downscales only --
    /// footage already at or below the chosen size is left alone. Preserves
    /// the aspect ratio, and is ignored in subtitles mode (which re-muxes
    /// losslessly and cannot resize)
    #[arg(long, default_value = "original")]
    resolution: String,

    /// Shows a small depth profile (graph)
    #[arg(long)]
    show_graph: bool,

    /// Where the info box goes: top-left, top, top-right, left, center, right,
    /// bottom-left, bottom or bottom-right, optionally with the distances from
    /// there in percent of the picture, such as top-right:2,5
    #[arg(long, default_value = "top-left")]
    info_position: String,

    /// Size of the info box in percent, from 50 to 300
    #[arg(long, default_value_t = 100.0)]
    info_size: f64,

    /// How solid the info box's background is, from 0 (none) to 100
    #[arg(long, default_value_t = 45.0)]
    info_opacity: f64,

    /// Where the depth profile goes, like --info-position
    #[arg(long, default_value = "bottom-left")]
    graph_position: String,

    /// Size of the depth profile in percent, from 50 to 300
    #[arg(long, default_value_t = 100.0)]
    graph_size: f64,

    /// How solid the depth profile's background is, from 0 (none) to 100
    #[arg(long, default_value_t = 35.0)]
    graph_opacity: f64,

    /// What the depth profile shows: so-far (up to the current moment), dot
    /// or playhead (the whole dive, with a dot or a vertical line at the
    /// current position). Implies --show-graph [default: so-far]
    #[arg(long)]
    graph_style: Option<String>,

    /// Smoothly interpolates field values between samples (cubic spline)
    /// instead of carrying the last known reading forward
    #[arg(long)]
    interpolate: bool,

    /// Turns a video, as VIDEO=ROTATION: a file name or "all", and original
    /// (as recorded), 90cw (clockwise), 90ccw or 180. Without it, what the
    /// camera noted counts, which is often wrong under water. Can be used
    /// multiple times
    #[arg(long, value_name = "VIDEO=ROTATION")]
    rotate: Vec<String>,

    /// Output mode: overlay (burned into pixels), subtitles (soft
    /// subtitle track, toggleable on/off in the player, instead of overlay) or
    /// transparent (the overlay without the video, as ProRes 4444 in a .mov
    /// file, for editing programs)
    #[arg(long, default_value = "overlay")]
    mode: String,

    /// Only renders a few seconds of one clip, to try the settings out: the
    /// first clip, for 10 seconds unless you give a number. Written next to the
    /// real output with _test appended
    #[arg(long, value_name = "SECONDS", num_args = 0..=1, default_missing_value = "10")]
    test: Option<f64>,

    /// Where in the clip the test starts, in seconds
    #[arg(long, default_value_t = 0.0, requires = "test")]
    test_start: f64,

    /// Derives every clip's CSV sync from one manually-synced base clip and
    /// how much later each clip started recording (from its start timecode,
    /// falling back to the MP4 creation time)
    #[arg(long)]
    auto_sync: bool,

    /// Clip path for auto-sync (must be one of the --clip paths). Its own
    /// --clip entry carries the sync point every other clip is offset from:
    /// both its video_sync_sec and its csv_sync_mmss
    #[arg(long, default_value = "")]
    base_clip: String,

    /// Process multiple clips. Format: video_path|video_sync_sec|csv_sync_mmss[|output_path].
    /// Can be used multiple times.
    #[arg(long = "clip")]
    clip: Vec<String>,

    /// Combine every clip into a single dive video at this path. The clips
    /// are sorted by dive time and joined back-to-back (no filler for the
    /// gaps between them), and only the combined file is kept -- the
    /// per-clip outputs become scratch files and are deleted afterwards.
    /// With several dives, each gets its own file with the log's name appended.
    #[arg(long)]
    merge_output: Option<PathBuf>,
}

fn build_jobs(args: &Args) -> Result<Vec<ClipJob>> {
    if !args.clip.is_empty() {
        return args
            .clip
            .iter()
            .map(|s| parse_clip_spec(s).map_err(Into::into))
            .collect();
    }

    let video = args
        .video
        .clone()
        .ok_or_else(|| anyhow!("Please specify --video or at least one --clip"))?;
    let output = derive_output_path(&video, args.output.clone());
    let csv_sync_sec = parse_duration_to_seconds(&args.csv_sync_mmss)?;

    Ok(vec![ClipJob {
        video_path: video,
        output_path: output,
        // The pair the diver observed collapses here into the one number
        // the job needs: the dive time at the clip's first frame.
        dive_start_sec: csv_sync_sec - args.video_sync_sec,
        video_start_utc: None,
        rotation: None,
    }])
}

/// A log that holds exactly one dive, the way the CLI has always taken it:
/// every clip belongs to it, whatever the clocks say.
fn plan_single_dive(args: &Args, csv: &Path, log: DiveLog, mut jobs: Vec<ClipJob>) -> Result<Vec<DiveRun>> {
    if args.auto_sync {
        if args.clip.is_empty() {
            bail!("Auto-sync requires --clip entries");
        }
        if args.base_clip.is_empty() {
            bail!("Auto-sync requires --base-clip");
        }

        let base_clip = PathBuf::from(&args.base_clip);
        let params = AutoSyncParams { base_clip: &base_clip };
        let report = compute_auto_sync(&mut jobs, &log.times, &params)?;
        println!("Auto-sync: clips placed by {}.", report.source.label());
        for job in &jobs {
            println!(
                "  {} -> starts at dive time {}",
                file_label(&job.video_path),
                format_signed_duration_precise(job.dive_start_sec),
            );
        }
        for warning in &report.warnings {
            eprintln!("Warning: {warning}");
        }
    }
    for job in jobs.iter_mut() {
        job.output_path = job.output_path.with_extension("mp4");
    }
    Ok(vec![DiveRun {
        name: file_label(csv),
        log: Arc::new(log),
        jobs,
        merge_output: args.merge_output.as_ref().map(|path| path.with_extension("mp4")),
    }])
}

/// Several dives, or a whole folder: assigns the clips to their dives and
/// derives the sync points that weren't given.
fn plan_several_dives(args: &Args, synced: Vec<ClipJob>) -> Result<Vec<DiveRun>> {
    let mut csvs = args.csv.clone();
    let mut videos = Vec::new();
    if let Some(folder) = &args.folder {
        let contents = scan_folder(folder).map_err(|e| anyhow!("Couldn't read {}: {e}", folder.display()))?;
        if contents.earlier_results > 0 {
            println!("Left out {} video(s) made by an earlier run.", contents.earlier_results);
        }
        videos = contents.videos;
        if csvs.is_empty() {
            csvs = contents.logs;
        }
    }

    let mut logs = Vec::new();
    for (i, csv) in csvs.iter().enumerate() {
        if csvs[..i].contains(csv) {
            continue;
        }
        for log in LogEntry::load(csv, &args.column_map) {
            match &log.log {
                Ok(_) => logs.push(log),
                // A folder may well hold files that aren't dive logs.
                Err(e) if args.csv.is_empty() => eprintln!("Warning: left out {}: {e}", file_label(csv)),
                Err(e) => bail!("{}: {e}", csv.display()),
            }
        }
    }
    if logs.is_empty() {
        bail!("No dive logs found");
    }
    keep_chosen_dives(&mut logs, &args.dive)?;

    // The same file may be spelled differently in --clip than in the folder.
    let same_file = |a: &Path, b: &Path| match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    };
    for job in &synced {
        if !videos.iter().any(|video| same_file(video, &job.video_path)) {
            videos.push(job.video_path.clone());
        }
    }
    if videos.is_empty() {
        bail!("No videos found");
    }

    let base_clip = args.auto_sync.then(|| PathBuf::from(&args.base_clip));
    if let Some(base) = &base_clip {
        let base = resolve_in_folder(args, base);
        if !synced.iter().any(|job| same_file(&job.video_path, &base)) {
            bail!("Auto-sync requires --base-clip to be one of the --clip paths");
        }
    }
    let mut clips = probe_clips(videos);
    for clip in &mut clips {
        // As everywhere, the last of two entries for one clip wins.
        let Some(job) = synced
            .iter()
            .rev()
            .find(|job| same_file(&job.video_path, &clip.video_path))
        else {
            continue;
        };
        clip.output_path = job.output_path.clone();
        // With a base clip, the others' sync values are placeholders.
        if base_clip
            .as_ref()
            .is_none_or(|base| same_file(&resolve_in_folder(args, base), &clip.video_path))
        {
            clip.placement.sync = Some(ClipSync {
                dive_start_sec: job.dive_start_sec,
                from: None,
            });
        }
    }

    place(&logs, &mut clips);
    let merge_output = args.merge_output.as_ref().map(|path| path.with_extension("mp4"));
    plan_placed(&logs, &clips, merge_output.as_deref())
}

/// Groups the clips by dive, saying where each one went.
fn plan_placed(logs: &[LogEntry], clips: &[BatchClip], merge_output: Option<&Path>) -> Result<Vec<DiveRun>> {
    let (runs, lines) = plan_runs(logs, clips, merge_output);
    for line in lines {
        print_line(&line);
    }
    if clips.iter().any(|clip| clip.placement.ambiguous) {
        println!("To settle clips that fit several dives, pass only the logs you want with --csv.");
    }
    if runs.is_empty() {
        bail!(
            "No clip is synced. Find a moment in one clip where the dive computer is readable and pass it as \
             --clip \"video|second in the video|dive time\"; the others follow from it"
        );
    }
    Ok(runs)
}

/// Drops the dives `--dive` doesn't name. A file's only dive has no label to
/// go by and always stays.
fn keep_chosen_dives(logs: &mut Vec<LogEntry>, wanted: &[String]) -> Result<()> {
    if wanted.is_empty() {
        return Ok(());
    }
    let labels: Vec<&str> = logs.iter().filter_map(|log| log.label.as_deref()).collect();
    if let Some(missing) = wanted.iter().find(|wanted| !labels.contains(&wanted.trim())) {
        const SHOWN: usize = 20;
        let newest = labels[labels.len().saturating_sub(SHOWN)..].join(", ");
        match labels.len() {
            0 => bail!("--dive {missing}: no log holds several dives to choose from"),
            n if n > SHOWN => bail!("Dive {missing} not found. The last of the {n} dives: {newest}"),
            _ => bail!("Dive {missing} not found. Available: {newest}"),
        }
    }
    logs.retain(|log| {
        log.label
            .as_deref()
            .is_none_or(|label| wanted.iter().any(|wanted| wanted.trim() == label))
    });
    Ok(())
}

fn place(logs: &[LogEntry], clips: &mut [BatchClip]) {
    let spans: Vec<Option<DiveSpan>> = logs.iter().map(LogEntry::span).collect();
    let mut placements: Vec<_> = clips.iter().map(|clip| clip.placement).collect();
    place_clips(&spans, &mut placements, true);
    for (clip, placement) in clips.iter_mut().zip(placements) {
        clip.placement = placement;
    }
}

/// Lets --clip name a video in --folder without repeating the folder.
fn resolve_in_folder(args: &Args, video: &Path) -> PathBuf {
    match &args.folder {
        Some(folder) if folder.join(video).exists() => folder.join(video),
        _ => video.to_path_buf(),
    }
}

fn print_line(line: &str) {
    if line.starts_with("Warning:") || line.starts_with("Error:") {
        eprintln!("{line}");
    } else {
        println!("{line}");
    }
}

fn parse_layout(args: &Args) -> Result<Layout> {
    let element = |name: &str, position: &str, margin, size, opacity| {
        Ok::<_, anyhow::Error>(Element {
            position: Position::parse(position, margin).ok_or_else(|| {
                let names: Vec<&str> = POSITIONS.iter().map(|(name, ..)| *name).collect();
                anyhow!(
                    "Invalid --{name}-position value: {position} (expected: {}, optionally with distances in percent, such as top-right:2,5)",
                    names.join(", ")
                )
            })?,
            scale: percent_to_factor(size, Element::SCALE)
                .ok_or_else(|| anyhow!("Invalid --{name}-size value: {size} (expected: 50 to 300)"))?,
            opacity: percent_to_factor(opacity, 0.0..=1.0)
                .ok_or_else(|| anyhow!("Invalid --{name}-opacity value: {opacity} (expected: 0 to 100)"))?,
        })
    };
    let (info, graph) = (Layout::INFO_MARGIN, Layout::GRAPH_MARGIN);
    Ok(Layout {
        info: element("info", &args.info_position, info, args.info_size, args.info_opacity)?,
        graph: element(
            "graph",
            &args.graph_position,
            graph,
            args.graph_size,
            args.graph_opacity,
        )?,
    })
}

/// Prints a run's progress, rewriting one terminal line for the counters.
#[derive(Default)]
struct ProgressPrinter {
    /// The cursor is at the end of a counter line.
    mid_line: bool,
    /// How long the last counter was.
    width: usize,
}

impl ProgressPrinter {
    fn counter(&mut self, text: String) {
        // A shorter text has to cover the one before it.
        let width = std::mem::replace(&mut self.width, text.chars().count());
        print!("\r{text:width$}");
        let _ = std::io::stdout().flush();
        self.mid_line = true;
    }

    fn line(&mut self, text: &str) {
        if std::mem::take(&mut self.mid_line) {
            println!();
        }
        print_line(text);
    }

    fn show(&mut self, event: BatchEvent) {
        match event {
            BatchEvent::Log(line) => self.line(&line),
            BatchEvent::Encoder {
                clip,
                clips,
                description,
            } => self.line(&format!("[{clip}/{clips}] Encoder: {description}")),
            BatchEvent::Frames {
                clip,
                clips,
                done,
                total,
                fps,
                remaining_sec,
                ..
            } => {
                let of_total = if total > 0 { format!("/{total}") } else { String::new() };
                if total > 0 && done >= total {
                    self.counter(format!("[{clip}/{clips}] Frame {done}{of_total} (done)"));
                } else if let Some(fps) = fps {
                    let left = remaining_sec.map_or(String::new(), |sec| format!(", {}", format_remaining(sec)));
                    self.counter(format!("[{clip}/{clips}] Frame {done}{of_total} ({fps:.1} fps{left})"));
                }
            }
            BatchEvent::Combining { done_sec, total_sec } if total_sec > 0.0 => self.counter(format!(
                "Combining {} / {} ({:.0}%)",
                format_duration(done_sec),
                format_duration(total_sec),
                done_sec * 100.0 / total_sec
            )),
            BatchEvent::Combining { .. } => {}
        }
    }
}

fn print_dry_run(runs: &[DiveRun]) {
    println!("Dry run, nothing is written. Without --dry-run this would produce:");
    for run in runs {
        match &run.merge_output {
            Some(path) => println!("  {} ({} clip(s), {})", path.display(), run.jobs.len(), run.name),
            None => {
                for job in &run.jobs {
                    println!("  {} ({})", job.output_path.display(), run.name);
                }
            }
        }
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    ensure_ffmpeg_available()?;
    if args.test.is_some_and(|duration| duration <= 0.0) || args.test_start < 0.0 {
        bail!("--test and --test-start must be positive numbers of seconds");
    }

    let (mut runs, mut options) = match &args.project {
        Some(file) => plan_project(file)?,
        None => plan_from_flags(&args)?,
    };
    if let Some(duration_sec) = args.test {
        options.excerpt = Some(Excerpt {
            start_sec: args.test_start,
            duration_sec,
        });
        runs = test_run(runs, None).into_iter().collect();
    }
    set_extension(&mut runs, options.mode);

    if args.dry_run {
        print_dry_run(&runs);
        return Ok(());
    }

    let mut printer = ProgressPrinter::default();
    let result = process_runs(runs, &options, &Arc::new(AtomicBool::new(false)), |event| {
        printer.show(event)
    });
    if printer.mid_line {
        println!();
    }
    result.map(|_| ()).map_err(|e| anyhow!("Processing failed: {e}"))
}

/// A project knows everything the flags would say.
fn plan_project(file: &Path) -> Result<(Vec<DiveRun>, ProcessingOptions)> {
    let (project, notes) = Project::load(file)?;
    for note in &notes {
        print_line(note);
    }
    if let Some(clip) = project.clips.iter().find(|clip| !clip.video_path.exists()) {
        bail!("Video not found: {}", clip.video_path.display());
    }
    let (logs, clips) = project.open();
    for log in &logs {
        if let Err(e) = &log.log {
            print_line(&format!("Warning: left out {}: {e}", log.name()));
        }
    }
    let merge_output = match &project.merge_output {
        _ if !project.settings.merge => None,
        Some(path) => Some(path.with_extension("mp4")),
        None => bail!("The project combines the clips but doesn't say where to. Set it in the GUI and save again"),
    };
    let runs = plan_placed(&logs, &clips, merge_output.as_deref())?;
    Ok((runs, project.settings.options))
}

fn plan_from_flags(args: &Args) -> Result<(Vec<DiveRun>, ProcessingOptions)> {
    for csv in &args.csv {
        if !csv.exists() {
            bail!("CSV not found: {}", csv.display());
        }
    }

    let fields = parse_fields(&args.fields)?;
    let column_map = parse_column_map(&args.column_map)?;
    let mut jobs = match (&args.folder, args.clip.is_empty()) {
        (Some(_), true) => Vec::new(),
        _ => build_jobs(args)?,
    };
    for job in &mut jobs {
        let resolved = resolve_in_folder(args, &job.video_path);
        // An output derived from the video's path has to move along with it.
        if job.output_path == derive_output_path(&job.video_path, None) {
            job.output_path = derive_output_path(&resolved, None);
        }
        job.video_path = resolved;
        if !job.video_path.exists() {
            bail!("Video not found: {}", job.video_path.display());
        }
    }

    let mode = OutputMode::parse(&args.mode).ok_or_else(|| {
        anyhow!(
            "Invalid --mode value: {} (expected: overlay, subtitles, transparent)",
            args.mode
        )
    })?;
    let preset = Preset::parse(&args.preset).ok_or_else(|| {
        anyhow!(
            "Invalid --preset value: {} (expected: ultrafast, superfast, veryfast, faster, fast, medium, slow, slower, veryslow, placebo)",
            args.preset
        )
    })?;

    let codec = Codec::parse(&args.codec).ok_or_else(|| {
        anyhow!(
            "Invalid --codec value: {} (expected: auto, avc1, H264, hevc, H265, mp4v, XVID, MJPG)",
            args.codec
        )
    })?;

    let quality = Quality::parse(&args.quality).ok_or_else(|| {
        anyhow!(
            "Invalid --quality value: {} (expected: small, standard, high, best or a number from 10 to 40)",
            args.quality
        )
    })?;

    let resolution = OutputResolution::parse(&args.resolution).ok_or_else(|| {
        anyhow!(
            "Invalid --resolution value: {} (expected: original, 4k, 1080p, 720p)",
            args.resolution
        )
    })?;

    let units = UnitSystem::parse(&args.units)
        .ok_or_else(|| anyhow!("Invalid --units value: {} (expected: metric, imperial)", args.units))?;

    let graph = match &args.graph_style {
        Some(name) => Some(
            GraphStyle::parse(name)
                .ok_or_else(|| anyhow!("Invalid --graph-style value: {name} (expected: so-far, dot, playhead)"))?,
        ),
        None => args.show_graph.then(GraphStyle::default),
    };

    let options = ProcessingOptions {
        fields,
        codec,
        preset,
        quality,
        hw_accel: args.hw_accel,
        graph,
        mode,
        interpolate: args.interpolate,
        look: Look {
            units,
            layout: parse_layout(args)?,
        },
        resolution,
        excerpt: None,
    };

    let single = match (&args.folder, args.csv.as_slice()) {
        (None, [csv]) => match load_samples(csv, &column_map) {
            Ok(samples) if args.dive.is_empty() => Some((csv, samples)),
            Ok(_) | Err(CoreError::SeveralDives(_)) => {
                let mut logs = LogEntry::load(csv, &args.column_map);
                keep_chosen_dives(&mut logs, &args.dive)?;
                // Left with one dive, the clips belong to it whatever the clocks say.
                match logs.as_slice() {
                    [LogEntry { log: Ok(log), .. }] => Some((csv, log.samples.clone())),
                    _ => None,
                }
            }
            Err(e) => return Err(e.into()),
        },
        _ => None,
    };
    let mut runs = match single {
        Some((csv, samples)) => {
            let log = DiveLog {
                label: None,
                times: samples.iter().map(|s| s.elapsed_sec).collect(),
                samples,
                start_local_sec: None,
            };
            plan_single_dive(args, csv, log, jobs)?
        }
        None => plan_several_dives(args, jobs)?,
    };
    rotate(&args.rotate, &mut runs)?;

    Ok((runs, options))
}

fn rotate(wishes: &[String], runs: &mut [DiveRun]) -> Result<()> {
    for wish in wishes {
        let (video, rotation) = wish
            .rsplit_once('=')
            .and_then(|(video, rotation)| Some((video, Rotation::parse(rotation)?)))
            .ok_or_else(|| {
                anyhow!(
                    "Invalid --rotate value: {wish} (expected: VIDEO=original, VIDEO=90cw, VIDEO=90ccw or VIDEO=180)"
                )
            })?;
        let mut found = false;
        for job in runs.iter_mut().flat_map(|run| &mut run.jobs) {
            let name = file_label(&job.video_path);
            if video == "all" || name.eq_ignore_ascii_case(video) || job.video_path == Path::new(video) {
                (job.rotation, found) = (Some(rotation), true);
            }
        }
        if !found {
            bail!("--rotate: {video} isn't one of the videos to process");
        }
    }
    Ok(())
}
