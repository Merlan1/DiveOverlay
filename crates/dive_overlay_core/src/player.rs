//! Shows a clip's pictures to the user, one at a time or playing.
//!
//! Going somewhere is slow: ffmpeg has to start and to decode everything since
//! the last key frame, about a second with 5.3K footage. What follows is fast.
//! So a `Player` decodes in the background and, once it's where the user wants
//! to be, simply continues if they press play.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Stdio};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;

use image::RgbImage;

use crate::error::CoreError;
use crate::ffprobe::{probe_video, Rotation, VideoInfo};
use crate::pipeline::{spawn_stderr_capture, OutputResolution};
use crate::tools::command;

/// How many pictures wait to be shown. Bounds the memory, and when they aren't
/// taken ffmpeg simply waits.
const FRAMES_AHEAD: usize = 8;

pub struct PlayerFrame {
    /// Where in the clip it is.
    pub second: f64,
    pub image: RgbImage,
}

pub enum Next {
    Frame(PlayerFrame),
    /// It's still being decoded.
    NotYet,
    End,
    Failed(CoreError),
}

/// Stops decoding when dropped.
pub struct Player {
    frames: Receiver<Result<PlayerFrame, CoreError>>,
    decoder: Arc<Mutex<Decoder>>,
}

#[derive(Default)]
struct Decoder {
    child: Option<Child>,
    closed: bool,
}

struct Source {
    video_path: PathBuf,
    second: f64,
    fps: f64,
    size: (u32, u32),
    scaled: bool,
    rotation: Option<Rotation>,
}

impl Player {
    /// Starts at `second`. `info` is the clip's own, not yet rotated.
    /// `on_frame` is called in the background when there's something new.
    pub fn open(
        video_path: &Path,
        info: &VideoInfo,
        second: f64,
        rotation: Option<Rotation>,
        resolution: OutputResolution,
        on_frame: impl Fn() + Send + 'static,
    ) -> Player {
        let info = info.clone().rotated(rotation);
        let size = resolution.target_dimensions(info.width, info.height);
        let source = Source {
            video_path: video_path.to_path_buf(),
            second: second.max(0.0),
            fps: info.fps,
            size,
            scaled: size != (info.width, info.height),
            rotation,
        };
        let (sender, frames) = sync_channel(FRAMES_AHEAD);
        let decoder = Arc::new(Mutex::new(Decoder::default()));
        let shared = Arc::clone(&decoder);
        thread::spawn(move || {
            if let Err(e) = source.decode(&shared, &sender, &on_frame) {
                let _ = sender.send(Err(e));
            }
            drop(sender);
            on_frame();
        });
        Player { frames, decoder }
    }

    pub fn try_next(&self) -> Next {
        match self.frames.try_recv() {
            Ok(Ok(frame)) => Next::Frame(frame),
            Ok(Err(e)) => Next::Failed(e),
            Err(TryRecvError::Empty) => Next::NotYet,
            Err(TryRecvError::Disconnected) => Next::End,
        }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let mut decoder = self.decoder.lock().unwrap_or_else(PoisonError::into_inner);
        decoder.closed = true;
        if let Some(child) = &mut decoder.child {
            let _ = child.kill();
        }
    }
}

impl Source {
    fn decode(
        &self,
        decoder: &Mutex<Decoder>,
        sender: &SyncSender<Result<PlayerFrame, CoreError>>,
        on_frame: &dyn Fn(),
    ) -> Result<(), CoreError> {
        let (width, height) = self.size;
        if width == 0 || height == 0 {
            return Err(CoreError::Ffprobe(format!(
                "Could not determine video resolution: {}",
                self.video_path.display()
            )));
        }
        // Seeking in the input is fast but can miss the last pictures of a
        // clip. Decoding up to them doesn't.
        for seek_in_input in [true, false] {
            let Some((mut stdout, stderr)) = self.spawn(decoder, seek_in_input)? else {
                return Ok(());
            };
            let mut sent = 0;
            loop {
                let mut pixels = vec![0; width as usize * height as usize * 3];
                if stdout.read_exact(&mut pixels).is_err() {
                    break;
                }
                let Some(image) = RgbImage::from_raw(width, height, pixels) else {
                    break;
                };
                let second = self.second + f64::from(sent) / self.fps;
                if sender.send(Ok(PlayerFrame { second, image })).is_err() {
                    break;
                }
                sent += 1;
                on_frame();
            }
            // Before waiting: with ffmpeg behind a launcher, killing that one
            // leaves the real one blocked on this pipe.
            drop(stdout);
            let mut decoder = decoder.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(mut child) = decoder.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            if sent > 0 || decoder.closed {
                return Ok(());
            }
            drop(decoder);
            let reason = stderr.join().unwrap_or_default();
            if !seek_in_input {
                let reason = reason.trim();
                return Err(CoreError::Ffmpeg(
                    format!("Could not read a frame at {:.2} s. {reason}", self.second)
                        .trim_end()
                        .to_string(),
                ));
            }
        }
        Ok(())
    }

    /// `None` if the player was closed in the meantime.
    fn spawn(
        &self,
        decoder: &Mutex<Decoder>,
        seek_in_input: bool,
    ) -> Result<Option<(ChildStdout, thread::JoinHandle<String>)>, CoreError> {
        let mut decoder = decoder.lock().unwrap_or_else(PoisonError::into_inner);
        if decoder.closed {
            return Ok(None);
        }
        let seek = self.second.to_string();
        let mut cmd = command("ffmpeg");
        // Falls back to software by itself where there's no such hardware.
        cmd.args(["-nostdin", "-v", "error", "-hwaccel", "auto"]);
        if self.rotation.is_some() {
            cmd.arg("-noautorotate");
        }
        if seek_in_input {
            cmd.args(["-ss", &seek]);
        }
        cmd.arg("-i").arg(&self.video_path);
        if !seek_in_input {
            cmd.args(["-ss", &seek]);
        }
        let (width, height) = self.size;
        // Shrunk first, as turning a large picture is slow.
        let swapped = matches!(self.rotation, Some(Rotation::Clockwise | Rotation::Counterclockwise));
        let (w, h) = if swapped { (height, width) } else { (width, height) };
        let scale = self.scaled.then(|| format!("scale={w}:{h}"));
        let turn = self.rotation.and_then(Rotation::filter).map(str::to_string);
        let filters: Vec<String> = scale.into_iter().chain(turn).collect();
        if !filters.is_empty() {
            cmd.args(["-vf", &filters.join(",")]);
        }
        let mut child = cmd
            .args(["-an", "-sn", "-dn", "-fps_mode", "cfr", "-r", &self.fps.to_string()])
            .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| CoreError::Ffmpeg(format!("Failed to start ffmpeg: {e}")))?;
        let stdout = child.stdout.take().expect("stdout was piped");
        let stderr = spawn_stderr_capture(child.stderr.take().expect("stderr was piped"));
        decoder.child = Some(child);
        Ok(Some((stdout, stderr)))
    }
}

/// One picture in full resolution. Takes as long as it takes.
pub fn extract_frame_at(video_path: &Path, second: f64, rotation: Option<Rotation>) -> Result<RgbImage, CoreError> {
    let info = probe_video(video_path)?;
    let player = Player::open(video_path, &info, second, rotation, OutputResolution::Original, || {});
    match player.frames.recv() {
        Ok(frame) => frame.map(|frame| frame.image),
        Err(_) => Err(CoreError::Ffmpeg("Could not read a frame".to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::{Duration, Instant};

    /// Two seconds at 10 fps, each picture brighter than the one before.
    fn brightening_clip(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("dive_overlay_player_test").join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("clip.mp4");
        let status = Command::new("ffmpeg")
            .args(["-y", "-v", "error", "-f", "lavfi", "-i"])
            .arg("color=black:s=160x120:r=10:d=2,geq=lum='20+N*10':cb=128:cr=128")
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-g", "10"])
            .arg(&path)
            .status();
        assert!(status.unwrap().success());
        path
    }

    fn all_frames(player: &Player) -> Vec<PlayerFrame> {
        player.frames.iter().map(Result::unwrap).collect()
    }

    #[test]
    fn plays_from_anywhere_to_the_end_with_the_right_times() {
        let path = brightening_clip("play");
        let info = probe_video(&path).unwrap();
        let open = |second| Player::open(&path, &info, second, None, OutputResolution::Original, || {});
        let whole = all_frames(&open(0.0));
        assert_eq!(whole.len(), 20);
        let part = all_frames(&open(1.3));
        assert_eq!(part.len(), 7);
        for (frame, same) in part.iter().zip(&whole[13..]) {
            assert!((frame.second - same.second).abs() < 1e-6);
            assert!(frame.image.get_pixel(80, 60)[0].abs_diff(same.image.get_pixel(80, 60)[0]) < 4);
        }
        assert!(matches!(open(5.0).frames.recv(), Ok(Err(_))), "past the end");
    }

    /// Nobody takes the pictures, so ffmpeg is blocked when the player goes.
    #[test]
    fn stops_decoding_when_dropped() {
        let path = brightening_clip("drop");
        let info = probe_video(&path).unwrap();
        let player = Player::open(&path, &info, 0.0, None, OutputResolution::Original, || {});
        player.frames.recv().unwrap().unwrap();
        let decoder = Arc::clone(&player.decoder);
        drop(player);
        let started = Instant::now();
        // The thread lets go of its half once ffmpeg is gone.
        while Arc::strong_count(&decoder) > 1 {
            assert!(started.elapsed() < Duration::from_secs(10), "still decoding");
            thread::sleep(Duration::from_millis(10));
        }
    }
}
