use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

use assert_cmd::Command;

fn make_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("dive_overlay_cli_test").join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn synth_clip(dir: &Path, name: &str, duration_secs: u32, fps: u32) -> PathBuf {
    let path = dir.join(name);
    let video_src = format!("testsrc=size=160x120:rate={fps}:duration={duration_secs}");
    let status = StdCommand::new("ffmpeg")
        .args(["-y", "-f", "lavfi", "-i", &video_src])
        .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
        .arg(&path)
        .status()
        .expect("failed to run ffmpeg");
    assert!(status.success());
    path
}

fn synth_clip_with_timecode(
    dir: &Path,
    name: &str,
    duration_secs: u32,
    fps: u32,
    creation_time: &str,
    timecode: &str,
) -> PathBuf {
    let path = dir.join(name);
    let video_src = format!("testsrc=size=160x120:rate={fps}:duration={duration_secs}");
    let status = StdCommand::new("ffmpeg")
        .args(["-y", "-f", "lavfi", "-i", &video_src])
        .args(["-metadata", &format!("creation_time={creation_time}")])
        .args(["-timecode", timecode])
        .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
        .arg(&path)
        .status()
        .expect("failed to run ffmpeg");
    assert!(status.success());
    path
}

fn write_csv(dir: &Path) -> PathBuf {
    let csv_path = dir.join("dive.csv");
    std::fs::write(
        &csv_path,
        "sample time (min),sample depth (m)\n0:00,1.0\n0:01,2.0\n0:02,3.0\n",
    )
    .unwrap();
    csv_path
}

#[test]
fn single_clip_produces_output() {
    let dir = make_dir("single");
    let clip = synth_clip(&dir, "input.mp4", 1, 5);
    let csv = write_csv(&dir);
    let output = dir.join("out.mp4");

    let mut cmd = Command::cargo_bin("dive_overlay_cli").unwrap();
    cmd.args(["--csv"])
        .arg(&csv)
        .args(["--video"])
        .arg(&clip)
        .args(["--video-sync-sec", "0", "--csv-sync-mmss", "0:00"])
        .args(["--output"])
        .arg(&output);
    cmd.assert().success();
    assert!(output.exists());
}

#[test]
fn multi_clip_via_repeated_clip_flag() {
    let dir = make_dir("multi");
    let clip1 = synth_clip(&dir, "c1.mp4", 1, 5);
    let clip2 = synth_clip(&dir, "c2.mp4", 1, 5);
    let csv = write_csv(&dir);

    let clip1_spec = format!("{}|0|0:00", clip1.display());
    let clip2_spec = format!("{}|0|0:01", clip2.display());

    let mut cmd = Command::cargo_bin("dive_overlay_cli").unwrap();
    cmd.args(["--csv"])
        .arg(&csv)
        .args(["--clip", &clip1_spec])
        .args(["--clip", &clip2_spec]);
    cmd.assert().success();

    assert!(clip1.with_file_name("c1_overlay.mp4").exists());
    assert!(clip2.with_file_name("c2_overlay.mp4").exists());
}

#[test]
fn auto_sync_end_to_end() {
    let dir = make_dir("auto_sync");
    // Timecodes 5 minutes apart but creation_times 9 minutes apart, so the
    // derived sync below only comes out at 5:00 if auto-sync read the
    // timecode -- which is what it must do when every clip has one.
    let clip1 = synth_clip_with_timecode(&dir, "c1.mp4", 1, 5, "2025-07-05T08:00:00Z", "10:00:00:00");
    let clip2 = synth_clip_with_timecode(&dir, "c2.mp4", 1, 5, "2025-07-05T08:09:00Z", "10:05:00:00");
    // An elapsed-time-only CSV: auto-sync no longer needs date/clock columns.
    let csv = write_csv(&dir);

    let clip1_spec = format!("{}|0|0:00", clip1.display());
    let clip2_spec = format!("{}|0|0:00", clip2.display());

    let mut cmd = Command::cargo_bin("dive_overlay_cli").unwrap();
    cmd.args(["--csv"])
        .arg(&csv)
        .args(["--clip", &clip1_spec])
        .args(["--clip", &clip2_spec])
        .arg("--auto-sync")
        .args(["--base-clip"])
        .arg(&clip1);
    let assert = cmd.assert().success();
    let stdout = String::from_utf8_lossy(&assert.get_output().stdout).to_string();
    assert!(stdout.contains("placed by start timecode"), "stdout: {stdout}");
    // Second clip started 5 minutes after the base, which opens at 0:00.
    assert!(
        stdout.contains("c2.mp4 -> starts at dive time 05:00"),
        "stdout: {stdout}"
    );

    assert!(clip1.with_file_name("c1_overlay.mp4").exists());
    assert!(clip2.with_file_name("c2_overlay.mp4").exists());
}

#[test]
fn missing_csv_fails_with_clear_error() {
    let dir = make_dir("missing_csv");
    let clip = synth_clip(&dir, "input.mp4", 1, 5);

    let mut cmd = Command::cargo_bin("dive_overlay_cli").unwrap();
    cmd.args(["--csv"])
        .arg(dir.join("does_not_exist.csv"))
        .args(["--video"])
        .arg(&clip);
    cmd.assert().failure();
}

fn write_dives(path: &Path, dives: &[(u32, &str)]) {
    let mut csv = "dive number,date,time,sample time (min),sample depth (m)\n".to_string();
    for (number, start) in dives {
        for (elapsed, depth) in [("0:00", 1), ("5:00", 5), ("60:00", 0)] {
            csv += &format!("{number},2026-09-06,{start},{elapsed},{depth}\n");
        }
    }
    std::fs::write(path, csv).unwrap();
}

/// Two dives' clips, filmed with a camera 3 minutes ahead of the dive
/// computer, and one clip from between the dives.
fn make_day(name: &str) -> PathBuf {
    let dir = make_dir(name);
    for (clip, clock) in [
        ("a.mp4", "10:05:00"),
        ("b.mp4", "10:10:00"),
        ("between.mp4", "12:00:00"),
        ("c.mp4", "14:13:00"),
    ] {
        synth_clip_with_timecode(
            &dir,
            clip,
            1,
            5,
            &format!("2026-09-06T{clock}Z"),
            &format!("{clock}:00"),
        );
    }
    dir
}

fn run(args: &[&str], paths: &[(&str, &Path)]) -> (bool, String, String) {
    let mut cmd = Command::cargo_bin("dive_overlay_cli").unwrap();
    cmd.args(args);
    for (flag, path) in paths {
        cmd.arg(flag).arg(path);
    }
    let output = cmd.output().unwrap();
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).to_string();
    (output.status.success(), text(&output.stdout), text(&output.stderr))
}

fn file_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    names
}

#[test]
fn a_folder_is_synced_from_one_clip_and_combined_per_dive() {
    let dir = make_day("folder");
    write_dives(&dir.join("day.csv"), &[(7, "10:00:00"), (8, "14:00:00")]);
    std::fs::write(dir.join("shopping.csv"), "item,price\nmask,50\n").unwrap();
    let before = file_names(&dir);
    let merged = dir.join("out.mp4");
    let args = ["--clip", "a.mp4|0.5|2:00.5", "--mode", "subtitles"];
    let paths = [("--folder", dir.as_path()), ("--merge-output", merged.as_path())];

    let (ok, stdout, stderr) = run(&[&args[..], &["--dry-run"]].concat(), &paths);
    assert!(ok, "{stderr}");
    for expected in [
        "a.mp4 -> starts at dive time 02:00 (day.csv, dive 7)",
        "b.mp4 -> starts at dive time 07:00 (day.csv, dive 7, auto-sync)",
        "c.mp4 -> starts at dive time 10:00 (day.csv, dive 8, auto-sync)",
        "Skipped between.mp4: it matches no dive log",
        "out_day_7.mp4 (2 clip(s), day.csv, dive 7)",
    ] {
        assert!(stdout.contains(expected), "missing {expected:?} in:\n{stdout}");
    }
    assert!(stderr.contains("left out shopping.csv"), "{stderr}");
    assert_eq!(file_names(&dir), before);

    let (ok, _, stderr) = run(&args, &paths);
    assert!(ok, "{stderr}");
    let srt = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
    assert!(srt("out_day_7.srt").contains("Dive time: 07:00\nDepth: 5.0 m"));
    assert!(srt("out_day_8.srt").contains("Dive time: 10:00\nDepth: 5.0 m"));
    assert!(dir.join("out_day_7.mp4").exists() && dir.join("out_day_8.mp4").exists());
    assert!(!dir.join("a_overlay.mp4").exists());
}

/// A whole logbook: the clocks find the dive, `--dive` overrules them.
#[test]
fn reads_a_subsurface_logbook_and_picks_a_dive_from_it() {
    let dir = make_day("logbook");
    let dive = |number: u32, time: &str, depth: u32| {
        format!(
            "<dive number='{number}' date='2026-09-06' time='{time}'><divecomputer>\
             <sample time='0:00 min' depth='{depth}.0 m'/><sample time='30:00 min' depth='{depth}.0 m'/>\
             </divecomputer></dive>"
        )
    };
    let dives = dive(7, "10:00:00", 5) + &dive(8, "14:00:00", 6);
    let log = dir.join("logbook.xml");
    std::fs::write(
        &log,
        format!("<divelog program='subsurface'><dives>{dives}</dives></divelog>"),
    )
    .unwrap();
    // What some cameras write next to each video.
    std::fs::write(dir.join("a.xml"), "<?xml version='1.0'?><NonRealTimeMeta/>").unwrap();

    let sync = ["--clip", "a.mp4|0|2:00"];
    let (ok, stdout, stderr) = run(&[&sync[..], &["--dry-run"]].concat(), &[("--folder", &dir)]);
    assert!(ok, "{stderr}");
    assert!(
        stdout.contains("a.mp4 -> starts at dive time 02:00 (logbook.xml, dive 7)"),
        "{stdout}"
    );
    assert!(stdout.contains("(logbook.xml, dive 8, auto-sync)"), "{stdout}");
    assert!(!stderr.contains("a.xml"), "{stderr}");

    let video = dir.join("a.mp4");
    let paths = [("--log", log.as_path()), ("--video", video.as_path())];
    let args = ["--csv-sync-mmss", "2:00", "--mode", "subtitles", "--dive"];
    let (ok, _, stderr) = run(&[&args[..], &["8"]].concat(), &paths);
    assert!(ok, "{stderr}");
    let srt = std::fs::read_to_string(dir.join("a_overlay.srt")).unwrap();
    assert!(srt.contains("Dive time: 02:00\nDepth: 6.0 m"), "{srt}");

    let (ok, _, stderr) = run(&[&args[..], &["9"]].concat(), &paths);
    assert!(!ok && stderr.contains("Dive 9 not found. Available: 7, 8"), "{stderr}");
}

#[test]
fn several_csvs_and_a_broken_clip() {
    let dir = make_day("several_csvs");
    write_dives(&dir.join("one.csv"), &[(1, "10:00:00")]);
    write_dives(&dir.join("two.csv"), &[(2, "14:00:00")]);
    let broken = dir.join("broken.mp4");
    std::fs::write(&broken, "not a video").unwrap();
    let spec = |name: &str, sync: &str| format!("{}|0|{sync}", dir.join(name).display());
    let logs = [("--csv", dir.join("one.csv")), ("--csv", dir.join("two.csv"))];
    let logs: Vec<(&str, &Path)> = logs.iter().map(|(flag, path)| (*flag, path.as_path())).collect();

    // With --auto-sync only the base clip's sync point counts.
    let (a, c) = (spec("a.mp4", "2:00"), spec("c.mp4", "0:00"));
    let base = dir.join("a.mp4").display().to_string();
    let args = [
        "--clip",
        &a,
        "--clip",
        &c,
        "--auto-sync",
        "--base-clip",
        &base,
        "--dry-run",
    ];
    let (ok, stdout, stderr) = run(&args, &logs);
    assert!(ok, "{stderr}");
    assert!(
        stdout.contains("c.mp4 -> starts at dive time 10:00 (two.csv, auto-sync)"),
        "{stdout}"
    );

    // One CSV, so every clip belongs to it; the broken one is reported.
    let (bad, good) = (spec("broken.mp4", "1:00"), spec("a.mp4", "2:00"));
    let (ok, _, stderr) = run(&["--clip", &bad, "--clip", &good], &logs[..1]);
    assert!(!ok);
    assert!(stderr.contains("1 of 2 clips failed: broken.mp4"), "{stderr}");
    assert!(dir.join("a_overlay.mp4").exists());
}

#[test]
fn without_a_synced_clip_nothing_is_rendered() {
    let dir = make_day("unsynced");
    write_dives(&dir.join("day.csv"), &[(7, "10:00:00"), (8, "14:00:00")]);
    let (ok, stdout, stderr) = run(&[], &[("--folder", &dir)]);
    assert!(!ok);
    assert!(
        stdout.contains("b.mp4: it isn't synced. The clocks say it starts at dive time 10:00"),
        "{stdout}"
    );
    assert!(stderr.contains("No clip is synced"), "{stderr}");
    assert!(!dir.join("b_overlay.mp4").exists());
}

/// Audio that ends early used to take the end of the video with it. Combining
/// must keep every frame and the color tags, both when the parts can be copied
/// and when they have to be re-encoded.
#[test]
fn combined_videos_keep_every_frame_and_the_color_tags() {
    let dir = make_dir("merge_tail");
    let csv = write_csv(&dir);
    let clip = |name: &str, size: &str| {
        let path = dir.join(name);
        let status = StdCommand::new("ffmpeg")
            .args(["-y", "-v", "error", "-f", "lavfi"])
            .args(["-i", &format!("testsrc=size={size}:rate=30:duration=2")])
            .args(["-f", "lavfi", "-i", "sine=duration=1"])
            .args([
                "-vf",
                "setparams=colorspace=bt709:color_primaries=bt709:color_trc=bt709",
            ])
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac"])
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success());
        format!("{}|0|", path.display())
    };
    let (a, b, large) = (
        clip("a.mp4", "160x120"),
        clip("b.mp4", "160x120"),
        clip("large.mp4", "320x240"),
    );
    for (name, second) in [("copied.mp4", b), ("reencoded.mp4", large)] {
        let merged = dir.join(name);
        let (first, second) = (format!("{a}0:00"), format!("{second}0:05"));
        let args = ["--clip", &first, "--clip", &second];
        let (ok, _, stderr) = run(&args, &[("--csv", &csv), ("--merge-output", &merged)]);
        assert!(ok, "{name}: {stderr}");
        let probe = StdCommand::new("ffprobe")
            .args(["-v", "error", "-count_packets", "-select_streams", "v"])
            .args([
                "-show_entries",
                "stream=color_space,color_transfer,color_primaries,nb_read_packets",
            ])
            .args(["-of", "csv=p=0"])
            .arg(&merged)
            .output()
            .unwrap();
        let found = String::from_utf8_lossy(&probe.stdout).trim().to_string();
        assert_eq!(found, "bt709,bt709,bt709,120", "{name}");
    }
}

#[test]
fn a_test_run_renders_an_excerpt_to_its_own_file() {
    let dir = make_dir("test_export");
    let clip = synth_clip(&dir, "input.mp4", 3, 10);
    let csv = write_csv(&dir);
    let output = dir.join("input_overlay.mp4");
    std::fs::write(&output, "the real one").unwrap();

    // Copying can't cut as exactly as encoding.
    for (mode, tolerance) in [("overlay", 0.11), ("subtitles", 0.35)] {
        let args = ["--mode", mode, "--test=1", "--test-start=1"];
        let (ok, _, err) = run(&args, &[("--csv", &csv), ("--video", &clip)]);
        assert!(ok, "{err}");
        let info = dive_overlay_core::ffprobe::probe_video(&dir.join("input_overlay_test.mp4")).unwrap();
        assert!(
            (info.duration_sec.unwrap() - 1.0).abs() < tolerance,
            "{mode}: {:?}",
            info.duration_sec
        );
    }
    let subtitles = std::fs::read_to_string(dir.join("input_overlay_test.srt")).unwrap();
    assert!(
        subtitles.contains("Dive time: 00:01") && !subtitles.contains("00:00\n"),
        "{subtitles}"
    );
    assert_eq!(std::fs::read_to_string(&output).unwrap(), "the real one");
}

#[test]
fn renders_a_project_with_its_own_settings() {
    let dir = make_dir("project");
    synth_clip(&dir, "input.mp4", 2, 10);
    write_csv(&dir);
    let project = dir.join("day.diveoverlay");
    let content = r#"{"format": "dive-overlay-project", "version": 1,
        "settings": {"mode": "subtitles", "units": "imperial", "fields": ["depth"]},
        "logs": [{"file": "dive.csv"}],
        "clips": [{"video": "input.mp4", "output": "out/result.mp4", "video_sync_sec": 1, "dive_time": "0:02"}]}"#;
    std::fs::write(&project, content).unwrap();

    let (ok, stdout, stderr) = run(&[], &[("--project", &project)]);
    assert!(ok, "{stderr}");
    assert!(stdout.contains("input.mp4 -> starts at dive time 00:01"), "{stdout}");
    let srt = std::fs::read_to_string(dir.join("out/result.srt")).unwrap();
    // Two and three metres.
    assert!(
        srt.contains("\nDepth: 7 ft\n") && srt.contains("\nDepth: 10 ft\n"),
        "{srt}"
    );

    let (ok, _, stderr) = run(&["--codec", "hevc"], &[("--project", &project)]);
    assert!(!ok && stderr.contains("cannot be used with"), "{stderr}");
    std::fs::remove_file(dir.join("input.mp4")).unwrap();
    let (ok, _, stderr) = run(&[], &[("--project", &project)]);
    assert!(!ok && stderr.contains("Video not found"), "{stderr}");
}

#[test]
fn only_the_named_clip_is_rotated() {
    let dir = make_dir("rotation");
    let csv = write_csv(&dir);
    let upright = synth_clip(&dir, "upright.mp4", 1, 5);
    let turned = ["a.mp4", "b.mp4"].map(|name| {
        let status = StdCommand::new("ffmpeg")
            .args(["-y", "-display_rotation", "90", "-i"])
            .arg(&upright)
            .args(["-c", "copy"])
            .arg(dir.join(name))
            .status()
            .unwrap();
        assert!(status.success());
        dir.join(name)
    });
    let render = |rotate: &str| {
        let mut cmd = Command::cargo_bin("dive_overlay_cli").unwrap();
        cmd.arg("--csv").arg(&csv).args(["--rotate", rotate]);
        for clip in &turned {
            cmd.args(["--clip", &format!("{}|0|0:00", clip.display())]);
        }
        cmd.assert()
    };
    let width = |name: &str| {
        let info = dive_overlay_core::ffprobe::probe_video(&dir.join(name)).unwrap();
        info.width
    };
    render("B.mp4=original").success();
    assert_eq!((width("a_overlay.mp4"), width("b_overlay.mp4")), (120, 160));
    render("all=180").success();
    assert_eq!((width("a_overlay.mp4"), width("b_overlay.mp4")), (160, 160));
    render("a.mp4=45").failure();
    let refused = render("c.mp4=180").failure();
    assert!(String::from_utf8_lossy(&refused.get_output().stderr).contains("c.mp4 isn't one of the videos"));
}
