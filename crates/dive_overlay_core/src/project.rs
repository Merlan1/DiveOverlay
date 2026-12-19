//! Project files: the logs, clips, sync points and settings of a dive day, to
//! carry on with later or to render with the CLI. Plain JSON, with paths
//! relative to the file where possible, so that the whole folder can be moved.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::batch::{BatchClip, LogEntry};
use crate::csv_data::parse_duration_to_seconds;
use crate::dives::{place_clips, ClipSync, DiveSpan};
use crate::error::CoreError;
use crate::ffprobe::{probe_video, Rotation, VideoInfo};
use crate::settings::Settings;
use crate::sync::derive_output_path;

pub const PROJECT_EXTENSION: &str = "diveoverlay";

const FORMAT: &str = "dive-overlay-project";
/// Raised when older versions could no longer make sense of the file. Merely
/// adding something doesn't need it: what isn't known is skipped.
const VERSION: u64 = 1;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Project {
    pub settings: Settings,
    /// Where the combined video goes, whether or not combining is on.
    pub merge_output: Option<PathBuf>,
    pub logs: Vec<ProjectLog>,
    pub clips: Vec<ProjectClip>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectLog {
    pub path: PathBuf,
    /// Which of the file's dives, if it has several.
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectClip {
    pub video_path: PathBuf,
    pub output_path: PathBuf,
    pub video_sync_sec: f64,
    /// The dive time read off the computer at `video_sync_sec`, as typed.
    /// `None` if the clip follows from another one.
    pub dive_time: Option<String>,
    /// The dive the user settled on, as an index into `Project::logs`.
    /// `Some(None)` is "none of them", `None` leaves it to the clocks.
    pub dive: Option<Option<usize>>,
    /// `None` goes by what the camera noted.
    pub rotation: Option<Rotation>,
}

impl ProjectClip {
    fn sync(&self) -> Option<ClipSync> {
        let dive_sec = parse_duration_to_seconds(self.dive_time.as_deref()?).ok()?;
        Some(ClipSync {
            dive_start_sec: dive_sec - self.video_sync_sec,
            from: None,
        })
    }
}

impl Project {
    pub fn save(&self, file: &Path) -> Result<(), CoreError> {
        let folder = folder_of(file);
        let relative = |path: &Path| {
            let path = path.strip_prefix(&folder).unwrap_or(path);
            // Forward slashes work everywhere, backslashes only on Windows.
            let text = path.to_string_lossy().to_string();
            Value::from(if cfg!(windows) { text.replace('\\', "/") } else { text })
        };
        let logs = self.logs.iter().map(|log| {
            let mut json = json!({ "file": relative(&log.path) });
            if let Some(label) = &log.label {
                json["dive"] = json!(label);
            }
            json
        });
        let clips = self.clips.iter().map(|clip| {
            let mut json = json!({
                "video": relative(&clip.video_path),
                "output": relative(&clip.output_path),
                "video_sync_sec": clip.video_sync_sec,
            });
            if let Some(dive_time) = &clip.dive_time {
                json["dive_time"] = json!(dive_time);
            }
            if let Some(rotation) = clip.rotation {
                json["rotation"] = json!(rotation.as_str());
            }
            if let Some(dive) = clip.dive {
                json["log"] = json!(dive);
            }
            json
        });
        let json = json!({
            "format": FORMAT,
            "version": VERSION,
            "settings": self.settings.to_json(),
            "combined_video": self.merge_output.as_deref().map(relative),
            "logs": logs.collect::<Vec<_>>(),
            "clips": clips.collect::<Vec<_>>(),
        });
        // Written next to it first: a full disk mustn't cost the old version.
        let scratch = file.with_extension("tmp");
        std::fs::write(&scratch, serde_json::to_string_pretty(&json)?)?;
        std::fs::rename(&scratch, file)?;
        Ok(())
    }

    /// Also returns a line for everything the user should know about, such as
    /// files that are gone. They stay in the project.
    pub fn load(file: &Path) -> Result<(Project, Vec<String>), CoreError> {
        let error = |reason: String| CoreError::Other(format!("Couldn't open {}: {reason}", file.display()));
        let text = std::fs::read_to_string(file).map_err(|e| error(e.to_string()))?;
        let json: Value = serde_json::from_str(&text).map_err(|_| error("it isn't a project file.".to_string()))?;
        if json["format"] != FORMAT {
            return Err(error("it isn't a project file.".to_string()));
        }
        match json["version"].as_u64() {
            Some(1..=VERSION) => {}
            Some(_) => return Err(error("it was made by a newer version of this program.".to_string())),
            None => return Err(error("it doesn't say which version it is.".to_string())),
        }

        let folder = folder_of(file);
        let path = |value: &Value| value.as_str().map(|text| folder.join(text));
        let (settings, unusable) = Settings::from_json(&json["settings"]);
        let mut notes: Vec<String> = unusable
            .iter()
            .map(|setting| format!("Warning: unknown setting in the project, using the default instead of {setting}"))
            .collect();

        let mut logs = Vec::new();
        for log in json["logs"].as_array().into_iter().flatten() {
            let path = path(&log["file"]).ok_or_else(|| error("a dive log has no file.".to_string()))?;
            logs.push(ProjectLog {
                path,
                label: log["dive"].as_str().map(str::to_string),
            });
        }
        let mut clips = Vec::new();
        for clip in json["clips"].as_array().into_iter().flatten() {
            let video_path = path(&clip["video"]).ok_or_else(|| error("a clip has no video.".to_string()))?;
            let dive_time = clip["dive_time"].as_str().map(str::to_string);
            if let Some(time) = dive_time.as_deref().filter(|t| parse_duration_to_seconds(t).is_err()) {
                notes.push(format!(
                    "Warning: {}: can't read the dive time {time}",
                    video_path.display()
                ));
            }
            clips.push(ProjectClip {
                output_path: path(&clip["output"]).unwrap_or_else(|| derive_output_path(&video_path, None)),
                video_path,
                video_sync_sec: clip["video_sync_sec"].as_f64().unwrap_or(0.0),
                dive_time,
                rotation: clip["rotation"].as_str().and_then(Rotation::parse),
                dive: clip.get("log").map(|log| {
                    let index = log.as_u64().map(|index| index as usize);
                    index.filter(|index| *index < logs.len())
                }),
            });
        }

        let mut files: Vec<(&str, &Path)> = Vec::new();
        for log in &logs {
            if !files.contains(&("dive log", &log.path)) {
                files.push(("dive log", &log.path));
            }
        }
        files.extend(clips.iter().map(|clip| ("video", clip.video_path.as_path())));
        for (kind, path) in files {
            if !path.is_file() {
                notes.push(format!("Warning: {kind} not found: {}", path.display()));
            }
        }
        let project = Project {
            settings,
            merge_output: path(&json["combined_video"]),
            logs,
            clips,
        };
        Ok((project, notes))
    }

    /// Reads the logs and videos, and places the clips. Both lists have the
    /// project's order.
    pub fn open(&self) -> (Vec<LogEntry>, Vec<BatchClip>) {
        let logs = self.read_logs();
        let mut clips: Vec<BatchClip> = self
            .clips
            .iter()
            .map(|clip| {
                let info = probe_video(&clip.video_path).ok();
                let noted_rotation = info.as_ref().map_or(Rotation::Original, VideoInfo::rotation);
                let mut placement = info.map(|info| info.new_placement()).unwrap_or_default();
                placement.sync = clip.sync();
                placement.dive = clip.dive.flatten();
                placement.dive_fixed = clip.dive.is_some();
                BatchClip {
                    video_path: clip.video_path.clone(),
                    output_path: clip.output_path.clone(),
                    placement,
                    noted_rotation,
                    rotation: clip.rotation,
                }
            })
            .collect();
        let spans: Vec<Option<DiveSpan>> = logs.iter().map(LogEntry::span).collect();
        let mut placements: Vec<_> = clips.iter().map(|clip| clip.placement).collect();
        place_clips(&spans, &mut placements, self.settings.auto_sync);
        for (clip, placement) in clips.iter_mut().zip(placements) {
            clip.placement = placement;
        }
        (logs, clips)
    }

    fn read_logs(&self) -> Vec<LogEntry> {
        let mut files: Vec<(&Path, Vec<LogEntry>)> = Vec::new();
        let mut logs = Vec::new();
        for wanted in &self.logs {
            let known = files.iter().position(|(path, _)| *path == wanted.path);
            let index = known.unwrap_or_else(|| {
                files.push((&wanted.path, LogEntry::load(&wanted.path, &self.settings.column_map)));
                files.len() - 1
            });
            let dives = &files[index].1;
            let found = dives.iter().find(|dive| dive.label == wanted.label);
            let log = match (found, dives.first()) {
                (Some(dive), _) => dive.log.clone(),
                (None, Some(LogEntry { log: Err(e), .. })) => Err(e.clone()),
                (None, _) => Err("The file no longer contains this dive.".to_string()),
            };
            logs.push(LogEntry {
                path: wanted.path.clone(),
                label: wanted.label.clone(),
                log,
            });
        }
        logs
    }
}

fn folder_of(file: &Path) -> PathBuf {
    file.parent().map(Path::to_path_buf).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("dive_overlay_project_test").join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn project_in(dir: &Path, elsewhere: &Path) -> Project {
        let clip = |name: &str, dive_time: Option<&str>, dive| ProjectClip {
            video_path: dir.join("videos").join(name),
            output_path: elsewhere.join(name),
            video_sync_sec: 1.5,
            dive_time: dive_time.map(str::to_string),
            dive,
            rotation: dive_time.map(|_| Rotation::Half),
        };
        let log = |label: &str| ProjectLog {
            path: dir.join("day.csv"),
            label: Some(label.to_string()),
        };
        Project {
            settings: Settings {
                merge: true,
                ..Settings::default()
            },
            merge_output: Some(dir.join("day.mp4")),
            logs: vec![log("2"), log("1")],
            clips: vec![
                clip("a.mp4", Some("0:35.5"), Some(Some(1))),
                clip("b.mp4", None, Some(None)),
                clip("c.mp4", None, None),
            ],
        }
    }

    #[test]
    fn a_project_survives_saving_and_moving_its_folder() {
        let dir = make_dir("moved");
        let (old, new, elsewhere) = (dir.join("old"), dir.join("new"), dir.join("elsewhere"));
        std::fs::create_dir(&old).unwrap();
        std::fs::write(
            old.join("day.csv"),
            "dive number,sample time,sample depth\n1,0:00,1\n1,9:00,1\n2,0:00,2\n2,9:00,2\n",
        )
        .unwrap();
        let project = project_in(&old, &elsewhere);
        project.save(&old.join("day.diveoverlay")).unwrap();
        // Saving again replaces it.
        project.save(&old.join("day.diveoverlay")).unwrap();
        std::fs::rename(&old, &new).unwrap();

        let (read, notes) = Project::load(&new.join("day.diveoverlay")).unwrap();
        assert_eq!(read, project_in(&new, &elsewhere));
        assert_eq!(notes.len(), 3, "{notes:?}");
        assert!(notes[0].contains("video not found") && notes[0].contains("a.mp4"));

        let (logs, clips) = read.open();
        let depths: Vec<_> = logs
            .iter()
            .map(|log| log.log.as_ref().unwrap().samples[0].depth_m.unwrap())
            .collect();
        assert_eq!(depths, [2.0, 1.0], "in the project's order");
        assert_eq!(clips[0].placement.sync.unwrap().dive_start_sec, 34.0);
        assert_eq!((clips[0].placement.dive, clips[1].placement.dive), (Some(1), None));
    }

    #[test]
    fn explains_what_is_wrong_with_a_file() {
        let dir = make_dir("wrong");
        let file = dir.join("x.diveoverlay");
        let problem = |content: &str| {
            std::fs::write(&file, content).unwrap();
            Project::load(&file).unwrap_err().to_string()
        };
        assert!(problem("sample time,depth").contains("isn't a project file"));
        assert!(problem("{}").contains("isn't a project file"));
        assert!(problem(r#"{"format":"dive-overlay-project","version":2}"#).contains("newer version"));
        assert!(problem(r#"{"format":"dive-overlay-project","version":1,"clips":[{}]}"#).contains("no video"));
        assert!(Project::load(&dir.join("missing")).is_err());

        let odd = r#"{"format":"dive-overlay-project","version":1,"settings":{"codec":"av2"},
            "logs":[{"file":"gone.csv"}],"clips":[{"video":"gone.mp4","dive_time":"x","log":7}]}"#;
        std::fs::write(&file, odd).unwrap();
        let (project, notes) = Project::load(&file).unwrap();
        assert_eq!(project.clips[0].output_path, dir.join("gone_overlay.mp4"));
        assert_eq!(project.clips[0].dive, Some(None));
        assert_eq!(notes.len(), 4, "{notes:?}");
        assert!(project.open().0[0].log.is_err());
    }
}
