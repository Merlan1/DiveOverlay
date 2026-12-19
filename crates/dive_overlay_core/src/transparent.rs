//! The overlay by itself, as a video with a transparent background: ProRes
//! 4444, which every editing program can lay over the original footage.
//!
//! The footage isn't decoded for this. All that matters of it is its frame
//! size, rate and count, because the two have to line up in the editor.

use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::error::CoreError;
use crate::ffprobe::{probe_video, VideoInfo};
use crate::model::{ClipJob, DiveSample};
use crate::overlay::{build_overlay_lines, Graph, OverlayCache, Tile};
use crate::pipeline::{
    ensure_output_differs_from_input, ffmpeg_failure, finish_stderr, spawn_stderr_capture, write_frame, EncoderInfo,
    Excerpt, ProcessingOptions,
};
use crate::tools::command;

/// A grey level and an alpha value for every pixel. The overlay has no other
/// colors, and frames this way are half the size of RGBA ones.
struct Canvas {
    width: i32,
    height: i32,
    data: Vec<u8>,
}

impl Canvas {
    fn new(width: u32, height: u32) -> Self {
        Self {
            width: width as i32,
            height: height as i32,
            data: vec![0; width as usize * height as usize * 2],
        }
    }

    /// Lays a tile over what's there, cut off at the edges.
    fn draw(&mut self, tile: &Tile) {
        for (x, y, pixel) in tile.image.enumerate_pixels() {
            let (x, y) = (tile.area.x + x as i32, tile.area.y + y as i32);
            if !(0..self.width).contains(&x) || !(0..self.height).contains(&y) {
                continue;
            }
            let start = (y as usize * self.width as usize + x as usize) * 2;
            let below = &mut self.data[start..start + 2];
            let [grey, _, _, alpha] = pixel.0;
            if below[1] == 0 || alpha == 255 {
                below.copy_from_slice(&[grey, alpha]);
                continue;
            }
            let (above_alpha, below_alpha) = (f32::from(alpha) / 255.0, f32::from(below[1]) / 255.0);
            let shining_through = below_alpha * (1.0 - above_alpha);
            let combined = above_alpha + shining_through;
            let mixed = (f32::from(grey) * above_alpha + f32::from(below[0]) * shining_through) / combined;
            below.copy_from_slice(&[mixed.round() as u8, (combined * 255.0).round() as u8]);
        }
    }
}

fn spawn_encoder(
    job: &ClipJob,
    (width, height): (u32, u32),
    info: &VideoInfo,
    excerpt: Option<Excerpt>,
) -> Result<Child, CoreError> {
    if let Some(parent) = job.output_path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let mut cmd = command("ffmpeg");
    cmd.args(["-y", "-v", "error", "-f", "rawvideo", "-pix_fmt", "ya8"])
        .args(["-s", &format!("{width}x{height}"), "-r", &info.fps.to_string()])
        .args(["-i", "pipe:0"]);
    if excerpt.is_none() {
        // The recording time and the timecode, which editors can line clips up
        // by. Both are those of the clip's first frame.
        cmd.arg("-i")
            .arg(&job.video_path)
            .args(["-map_metadata", "1", "-map_metadata:s:v:0", "1:s:v:0"]);
    }
    cmd.args(["-map", "0:v:0"])
        // A fixed quantizer, as searching for one takes six times as long.
        .args([
            "-c:v",
            "prores_ks",
            "-profile:v",
            "4444",
            "-q:v",
            "4",
            "-vendor",
            "apl0",
        ])
        .args(["-pix_fmt", "yuva444p10le", "-alpha_bits", "16"])
        .args([
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-colorspace",
            "bt709",
        ])
        .arg(&job.output_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| CoreError::Ffmpeg(format!("Failed to start encoder: {e}")))
}

fn unknown_length(video_path: &Path) -> CoreError {
    CoreError::Ffprobe(format!(
        "Could not determine how many frames the video has: {}",
        video_path.display()
    ))
}

/// `pipeline::process_clip` for `OutputMode::Transparent`.
pub(crate) fn process_clip_transparent(
    job: &ClipJob,
    samples: &[DiveSample],
    times: &[f64],
    options: &ProcessingOptions,
    stop_flag: &Arc<AtomicBool>,
    mut progress: impl FnMut(u64, u64),
    mut on_encoder: impl FnMut(&EncoderInfo),
) -> Result<bool, CoreError> {
    if !job.video_path.exists() {
        return Err(CoreError::VideoNotFound(job.video_path.clone()));
    }
    ensure_output_differs_from_input(&job.video_path, &job.output_path)?;
    let info = probe_video(&job.video_path)?.rotated(job.rotation);
    if info.width == 0 || info.height == 0 {
        return Err(CoreError::Ffprobe(format!(
            "Could not determine video resolution: {}",
            job.video_path.display()
        )));
    }
    let size = options.resolution.target_dimensions(info.width, info.height);
    let excerpt = options.excerpt.map(|excerpt| excerpt.within(&info)).transpose()?;
    let total = match excerpt {
        Some(excerpt) => excerpt.frames(info.fps),
        None => info
            .estimated_frames
            .filter(|frames| *frames > 0)
            .ok_or_else(|| unknown_length(&job.video_path))?,
    };
    let start_sec = job.dive_start_sec + excerpt.map_or(0.0, |excerpt| excerpt.start_sec);

    let mut encoder = spawn_encoder(job, size, &info, excerpt)?;
    on_encoder(&EncoderInfo::Software {
        ffmpeg_name: "prores_ks",
        preset: None,
    });
    let mut stdin = encoder.stdin.take().expect("stdin was piped");
    let stderr = spawn_stderr_capture(encoder.stderr.take().expect("stderr was piped"));

    let mut canvas = Canvas::new(size.0, size.1);
    let mut cache = OverlayCache::new();
    cache.fix_info_width(&options.fields, samples, times, options.look.units);
    let mut on_canvas = [None, None];
    let mut done = 0;
    let mut written = Ok(());
    progress(0, total);
    while done < total && !stop_flag.load(Ordering::Relaxed) {
        let dive_sec = start_sec + done as f64 / info.fps;
        let units = options.look.units;
        let lines = build_overlay_lines(&options.fields, samples, times, dive_sec, options.interpolate, units);
        let graph = options.graph.map(|style| Graph {
            samples,
            times,
            dive_sec,
            style,
        });
        let tiles = cache.tiles(&lines, graph, &options.look, size);
        // About once a second. All the frames in between are the same.
        let wanted = tiles
            .each_ref()
            .map(|tile| tile.as_ref().map(|tile| (tile.area, tile.rendering)));
        if wanted != on_canvas {
            canvas.data.fill(0);
            for tile in tiles.iter().flatten() {
                canvas.draw(tile);
            }
            on_canvas = wanted;
        }
        written = write_frame(&mut stdin, &canvas.data);
        if written.is_err() {
            break;
        }
        done += 1;
        if done.is_multiple_of(10) {
            progress(done, total);
        }
    }

    // ffmpeg finishes the file once its stdin is closed.
    drop(stdin);
    let status = encoder
        .wait()
        .map_err(|e| CoreError::Ffmpeg(format!("Encoder process failed: {e}")))?;
    let stderr_text = finish_stderr(stderr, "ffmpeg-encode", status.success() && written.is_ok());
    if !status.success() {
        return Err(ffmpeg_failure("Encoder", status, &stderr_text));
    }
    written.map_err(|e| CoreError::Ffmpeg(format!("Error writing frames: {e}")))?;
    progress(done, total);
    Ok(done == total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{Area, Layout};
    use crate::overlay::GraphStyle;
    use crate::pipeline::{process_clip, OutputMode};
    use image::{Rgba, RgbaImage};
    use std::process::Command;

    #[test]
    fn overlapping_tiles_are_blended() {
        let mut canvas = Canvas::new(2, 1);
        let half = RgbaImage::from_pixel(2, 1, Rgba([0, 0, 0, 128]));
        let white = RgbaImage::from_pixel(2, 1, Rgba([255, 255, 255, 128]));
        let tile = |image, x| Tile {
            area: Area {
                x,
                y: 0,
                width: 2,
                height: 1,
            },
            image,
            rendering: 0,
        };
        canvas.draw(&tile(&half, 0));
        canvas.draw(&tile(&white, 1));
        assert_eq!(canvas.data, [0, 128, 170, 192]);
    }

    fn ffprobe(path: &Path, entries: &str) -> String {
        let output = Command::new("ffprobe")
            .args(["-v", "error", "-count_packets", "-select_streams", "v:0"])
            .args(["-show_entries", entries, "-of", "csv=p=0"])
            .arg(path)
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    #[test]
    fn the_overlay_lines_up_with_its_footage() {
        let dir = std::env::temp_dir().join("dive_overlay_transparent_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("clip.mp4");
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=red:s=640x360:r=30000/1001",
            ])
            .args(["-frames:v", "47", "-timecode", "10:11:12:13", "-metadata"])
            .args(["creation_time=2026-09-06T12:04:35Z", "-pix_fmt", "yuv420p"])
            .arg(&video)
            .status();
        assert!(status.unwrap().success());
        let original = std::fs::read(&video).unwrap();

        let samples: Vec<DiveSample> = (0..10)
            .map(|second| DiveSample {
                elapsed_sec: f64::from(second),
                depth_m: Some(f64::from(second)),
                ..Default::default()
            })
            .collect();
        let times: Vec<f64> = samples.iter().map(|sample| sample.elapsed_sec).collect();
        let job = ClipJob {
            video_path: video.clone(),
            output_path: dir.join("clip_overlay.mov"),
            dive_start_sec: 2.0,
            video_start_utc: None,
            rotation: None,
        };
        let mut options = ProcessingOptions {
            mode: OutputMode::Transparent,
            graph: Some(GraphStyle::Dot),
            ..Default::default()
        };
        let stop = Arc::new(AtomicBool::new(false));
        assert!(process_clip(&job, &samples, &times, &options, &stop, |_, _| {}, |_| {}).unwrap());

        let entries = "stream=codec_name,r_frame_rate,nb_read_packets,duration";
        let [theirs, ours] = [&video, &job.output_path].map(|path| ffprobe(path, entries));
        assert_eq!(theirs.split_once(',').unwrap().1, ours.split_once(',').unwrap().1);
        assert!(ours.starts_with("prores,30000/1001,"), "{ours}");
        let start = |path: &Path| ffprobe(path, "stream_tags=timecode:format_tags=creation_time");
        assert_eq!(start(&video), start(&job.output_path));
        assert!(start(&video).contains("10:11:12:13"), "{}", start(&video));
        assert_eq!(std::fs::read(&video).unwrap(), original);

        // Compared with the overlay's own pixels, in the last frame.
        let frame = Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&job.output_path)
            .args(["-vf", "select=eq(n\\,46)", "-frames:v", "1"])
            .args(["-pix_fmt", "rgba", "-f", "rawvideo", "pipe:1"])
            .output()
            .unwrap();
        let frame = RgbaImage::from_raw(640, 360, frame.stdout).unwrap();
        let dive_sec = 2.0 + 46.0 * 1001.0 / 30000.0;
        let lines = build_overlay_lines(&options.fields, &samples, &times, dive_sec, false, options.look.units);
        let graph = Graph {
            samples: &samples,
            times: &times,
            dive_sec,
            style: GraphStyle::Dot,
        };
        let mut cache = OverlayCache::new();
        cache.fix_info_width(&options.fields, &samples, &times, options.look.units);
        let mut expected = Canvas::new(640, 360);
        for tile in cache
            .tiles(&lines, Some(graph), &options.look, (640, 360))
            .iter()
            .flatten()
        {
            expected.draw(tile);
        }
        let mut seen = [0; 3];
        for (pixel, wanted) in frame.pixels().zip(expected.data.chunks(2)) {
            assert!(pixel[3].abs_diff(wanted[1]) <= 1, "{pixel:?} {wanted:?}");
            match wanted {
                [_, 0] => seen[0] += 1,
                [255, 255] => seen[1] += usize::from(pixel[0] > 225),
                _ => seen[2] += 1,
            }
        }
        assert!(seen[0] > 100_000 && seen[1] > 20 && seen[2] > 1000, "{seen:?}");

        // An excerpt that starts later has no use for the clip's timecode.
        options.excerpt = Some(Excerpt {
            start_sec: 1.0,
            duration_sec: 0.3,
        });
        options.look.layout = Layout::default();
        assert!(process_clip(&job, &samples, &times, &options, &stop, |_, _| {}, |_| {}).unwrap());
        assert_eq!(ffprobe(&job.output_path, "stream=nb_read_packets"), "9");
        assert!(!start(&job.output_path).contains("10:11:12:13"));

        stop.store(true, Ordering::Relaxed);
        assert!(!process_clip(&job, &samples, &times, &options, &stop, |_, _| {}, |_| {}).unwrap());
    }
}
