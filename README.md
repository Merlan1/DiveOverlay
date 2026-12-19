# Dive Data Overlay

Overlays dive-computer telemetry (depth, temperature, pressure, heart rate, dive time) onto video. Supports multiple clips with gaps, per-clip sync points, automatic sync via each MP4's recording time, and combining all of a dive's clips into one video.

![A pike filmed underwater, with dive time, depth and temperature in the top left corner and the dive's depth profile in the bottom left](screenshots/overlay.jpg)

## Output modes

- **Overlay** (default): values burned directly into the video pixels.
- **Subtitles**: values written as a soft subtitle track (SRT/`mov_text`), toggleable on/off in the player. Video/audio are copied losslessly (no re-encode); an `.srt` sidecar is also written.
- **Overlay only**: the values and the depth profile on a transparent background, as a ProRes 4444 `.mov` without sound. Lay it over the clip in an editing program (DaVinci Resolve, Premiere, Final Cut): it has the clip's exact length, frame rate, timecode and recording time.

## Download

Windows programs are on the [releases page](https://github.com/Merlan1/DiveOverlay/releases). To try what's coming next, get the **beta**, which is rebuilt with every change and may have bugs: [GUI](https://github.com/Merlan1/DiveOverlay/releases/download/beta/dive_overlay_gui.exe), [CLI](https://github.com/Merlan1/DiveOverlay/releases/download/beta/dive_overlay_cli.exe).

## Requirements

- Rust (stable, 2021 edition) via [rustup](https://rustup.rs/), only to build it yourself
- `ffmpeg` and `ffprobe` on PATH (e.g. `winget install Gyan.FFmpeg` on Windows)

## Building & testing

```bash
cargo build --release
cargo test --workspace
```

Binaries land in `target/release/dive_overlay_cli(.exe)` and `target/release/dive_overlay_gui(.exe)`.

## Workspace layout

- `crates/dive_overlay_core` — dive log import (CSV, UDDF, Subsurface), sample lookup, overlay drawing, ffprobe wrapper, ffmpeg pipeline, multi-clip/auto-sync
- `crates/dive_overlay_cli` — CLI binary (clap)
- `crates/dive_overlay_gui` — GUI binary (egui/eframe)

## Dive logs

| Format | Files | Notes |
| --- | --- | --- |
| CSV | `.csv` | See below |
| Subsurface | `.ssrf`, `.xml` | Your logbook file as it is, no export needed |
| UDDF | `.uddf`, `.xml` | Most dive log programs can export it |

Depth, temperature, tank pressure and heart rate are read if the file has them. A logbook with many dives is fine: clips find their dive by date and time, and you can choose another one in the GUI or with `--dive`. Dives without a depth profile are left out. If several tanks were recorded, the first one's pressure is shown; if several dive computers were, the first one that has samples is used. Garmin FIT files aren't supported yet.

### CSV format

Column names are recognized flexibly, e.g. `sample time (min)`, `sample depth (m)`, `sample temperature (C)`, `sample pressure (bar)`, `sample heartrate` (see `dive.csv` for a sample file). Columns may be separated by commas, semicolons or tabs, and decimals may use a point or a comma. Columns marked `(ft)`, `(F)` or `(psi)` are converted; if your headers don't name the unit, add `units=imperial` to `--column-map`. Elapsed time is `mm:ss` or `hh:mm:ss`; a plain number counts as minutes if the header contains `(min)`, otherwise as seconds. A file may hold several dives. Use `--column-map` to override auto-detection.

## Usage

### GUI

```bash
cargo run --release --bin dive_overlay_gui
```

Files and folders given on the command line, opened with the program or dropped onto its icon are added right away.

Add your dive logs and clips (drag them onto the window, or use **Add folder...** for every video and dive log in a folder at once), choose the values to show, the mode and the codec, sync one clip, then start processing.

![The main window with three dive logs and 22 clips: one clip is synced by hand, the others are placed automatically](screenshots/gui.png)

**More settings** holds what rarely needs changing: hardware acceleration, the encoder preset, interpolation, column mapping and **Reset settings**, which brings back the defaults. Your settings are kept for the next start.

**Save project...** keeps the logs, clips, sync points and settings in a `.diveoverlay` file; open it again with **Open project...** or by dropping it onto the window. Files in the same folder are stored relative to it, so you can move the folder. The CLI renders the same file, see below.

**Several dives at once:** add a whole day's CSVs and clips together. Each clip is assigned to the dive it was filmed on by comparing the camera's clock with the CSV's date and time columns (within 2 minutes; once a clip is synced, the difference between the two clocks is corrected for); change it in the clip table's **Dive** column if needed. Clips that match no dive, or several overlapping ones, are listed above the table for you to assign. Clips without a dive or a sync point are skipped, and the log says so. A CSV may hold several dives: they are told apart by dive number or start time and listed separately, and their combined videos are named after the dive number (`day_all_49.mp4`). It must contain the dives' samples (their profiles); one-line dive summaries are rejected.

**Test export** renders a few seconds of the selected clip with the current settings, as `<output>_test.mp4`.

If a clip can't be processed, the log says why and the run goes on with the next one. When clips are being combined, only that dive's video is left out.

**Sync preview** (double-click a clip's dive time, or select the clip → *Sync preview*) walks the two steps in order:

1. **Play** the clip, drag the slider or use the `-1 min … +1 min` buttons to get to a frame where the dive computer is readable.
2. Type the dive time the computer reads in that frame into the **CSV sync** field. The overlay redraws as you type, so you can check it against what's on screen — if the two agree, the clip is synced. Moving through the video afterwards doesn't change the sync, so you can also check it elsewhere; only entering a dive time does.

![The sync preview: the dive computer in the frame reads 0:35, the same as the CSV sync field and the overlay](screenshots/sync-preview.jpg)

**Arrange overlay...** opens an editor for the overlay on a picture from the selected clip: drag the info box or the depth profile to move it and its corners to resize it. It snaps to the margins and the middle (hold Alt to turn that off), the arrow keys move it in small steps, and you can save layouts under a name. What you see is what the video gets. Subtitles are placed by the video player, so there is nothing to arrange in that mode.

With several clips:

- **Combine each dive's clips into one video** — same behavior as `--merge-output` below: clips are sorted by dive time, joined back-to-back, and only the combined file is kept. With several dives, each gets its own file with the log's name appended (`day_Dive1.mp4`).
- **Auto-sync the other clips from their recording times** (on by default) — sync one clip by hand; the others follow from how much later they started recording. This reaches across dives if the logs have a date and time, to within about a second, as long as it's the same camera and dive computer and neither clock was changed in between. Syncing another clip by hand overrides it, and the clips recorded nearest to it in the same dive then follow that one; clear its **CSV sync** field to undo.
- **No synced clip yet?** The preview suggests the dive time according to the clocks, and **Use** accepts it. Camera and dive computer are easily minutes apart, so check it against the picture. Suggestions you haven't accepted are never exported.
- **Clip upside down or sideways?** Turn it in the table's **Rotation** column or in the sync preview. Each clip starts with what the camera noted about how it was held, which is often wrong under water; *Original* is the picture as it was recorded.
- **Add clips...** imports any number of clips at once, in recording order.

### CLI — a whole day at once

Point it at a folder, sync one clip, and the rest follows from the recording times, like in the GUI:

```bash
cargo run --release --bin dive_overlay_cli -- \
  --folder "D:/Dives/lake-day" \
  --clip "GX010046.MP4|3.0|0:35" \
  --merge-output D:/Dives/lake-day.mp4 --dry-run
```

`--dry-run` only shows which clip goes to which dive, at what time, and which files would be written. Check that, then run it again without the flag.

- All videos in the folder are used, except `<video_stem>_overlay.mp4` results of an earlier run. Subfolders are left out.
- All dive logs in the folder are used, unless you name the ones you want with `--csv` (repeatable). That also settles clips that fit several overlapping logs, such as a buddy's.
- `--clip` gives a clip's sync point, see below. Its path may be relative to the folder. Sync more clips if a dive is off: each of the others follows the nearest one, preferably of its own dive.
- With `--merge-output` and several dives, each gets its own file with the log's name appended (`lake-day_Dive1.mp4`).
- Clips without a dive or a sync point are skipped, and the output says why. If no clip is synced, nothing is rendered.
- If a clip can't be processed, the run goes on with the next one and the exit code is 1 at the end. When clips are being combined, only that dive's video is left out.

Several `--csv`, or one that holds several dives, work without `--folder` too: list the clips with `--clip`.

### CLI — a project from the GUI

```bash
cargo run --release --bin dive_overlay_cli -- --project D:/Dives/lake-day.diveoverlay
```

Everything comes from the project; only `--dry-run` and `--test` can be added. Handy for setting up several days in the GUI and rendering them overnight.

### CLI — single clip

```bash
cargo run --release --bin dive_overlay_cli -- \
  --csv dive.csv --video input.mp4 \
  --video-sync-sec 3.2 --csv-sync-mmss 0:10
```

Produces `input_overlay.mp4`. Add `--mode subtitles` for the subtitle variant, or `--codec hevc --hw-accel` for hardware-accelerated encoding.

### CLI — multiple clips (with gaps)

Each clip gets its own sync point: `video_path|video_sync_sec|csv_sync_mmss[|output_path]`.

```bash
cargo run --release --bin dive_overlay_cli -- \
  --csv dive.csv --fields time,depth,temp \
  --clip "clip1.mp4|2.1|0:10|clip1_overlay.mp4" \
  --clip "clip2.mp4|0.8|18:35|clip2_overlay.mp4" \
  --clip "clip3.mp4|5.0|31:20"
```

If `output_path` is omitted, `<video_stem>_overlay.mp4` is used.

### CLI — automatic sync

Instead of syncing every clip manually, sync one base clip and let the rest be derived from how much later each clip started recording:

```bash
cargo run --release --bin dive_overlay_cli -- \
  --csv dive.csv \
  --clip "clip1.mp4|0|10:00" --clip "clip2.mp4|0|0:00" \
  --auto-sync --base-clip clip1.mp4
```

The base clip's own `csv_sync_mmss` (`10:00` above) is the anchor; the other clips' values are ignored and recomputed. `video_sync_sec` is assumed identical across clips (e.g. "film the dive computer for the first few seconds of every clip") — only `csv_sync_sec` is shifted per clip.

Recording times come from each clip's **start timecode** (the `tmcd` track, which holds the camera's time of day at record start, at frame resolution), falling back to the container's `creation_time` when any clip has no timecode. The timecode is preferred because `creation_time` is quantized to whole seconds, so it can be most of a second off per clip. Nothing is read from the CSV but its elapsed-time column, so this also works with dive computers that export no wall-clock time at all.

Any clip landing outside the logged dive is reported as a warning — the usual cause is a clip from a *different* dive having been selected.

### CLI — one dive, one file

A dive usually arrives as several clips from the same CSV. `--merge-output` combines them into a single video:

```bash
cargo run --release --bin dive_overlay_cli -- \
  --csv dive.csv \
  --clip "clip3.mp4|0|31:20" --clip "clip1.mp4|0|0:10" --clip "clip2.mp4|0|18:35" \
  --merge-output dive_full.mp4
```

- Clips are sorted by **dive time**, not by the order you listed them — the example above still comes out as clip1 → clip2 → clip3.
- They are joined back-to-back with **no filler** for the surface intervals between them, so the overlay's dive time jumps at each seam (`12:30` → `18:35`). That's an honest rendering of footage that doesn't exist.
- Only the combined file is kept. The per-clip results are written to a `<output_stem>_parts/` scratch directory and deleted once the merge succeeds; if a clip fails or you cancel, the parts are left behind and the message says where.
- Clips that share resolution, frame rate and audio are joined losslessly (stream copy). Mismatched ones are re-encoded into the largest clip's frame, with silence synthesized for any clip without audio.
- In subtitle mode the embedded `mov_text` track comes along and the `.srt` sidecar is rebuilt on the merged timeline. Mismatched clips are rejected there rather than re-encoded, since that mode exists precisely to avoid touching pixels.

Combining works with `--auto-sync` too, which is the usual pairing: sync one base clip by hand and get one finished dive video out.

## Sync explained

`--video-sync-sec` is the point in the video (seconds) where the dive computer is filmed as a reference; `--csv-sync-mmss` is the dive time shown at that exact moment. E.g. if the computer reads `0:10` at `3.2s` into the video: `--video-sync-sec 3.2 --csv-sync-mmss 0:10`.

## Options reference

| Flag | Description |
| --- | --- |
| `--csv dive.csv` (or `--log`) | Dive log (CSV, UDDF or Subsurface); repeatable, optional with `--folder` |
| `--dive 49` | Of logs that hold several dives, only use this one; repeatable |
| `--folder DIR` | Process every video in a folder, see above |
| `--project FILE` | Render a project saved in the GUI, see above |
| `--dry-run` | Only show what would be done |
| `--output out.mp4` | Custom output filename |
| `--fields time,depth,temp,pressure,hr` | Which values are displayed |
| `--column-map time=TIME,depth=Depth` | Manual CSV column mapping (keys: `time`, `depth`, `temp`, `pressure`, `hr`, `ndl`, plus `date`/`clock` for the wall-clock columns). `units=imperial` says the CSV's numbers are in ft, F and psi |
| `--units metric\|imperial` | Units shown in the info box, the subtitles and the depth graph, default `metric` |
| `--clip "video\|video_sync\|csv_sync[\|out]"` | Repeatable, for multi-clip jobs |
| `--merge-output dive_full.mp4` | Combine every clip into this one dive video, see above |
| `--codec auto\|avc1\|H264\|hevc\|H265\|mp4v\|XVID\|MJPG` | Video codec (overlay mode only); `auto`/`H264`/`avc1` → `libx264`, `hevc`/`H265` → `libx265` |
| `--preset ultrafast…placebo` | H264/H265 encoder preset (speed vs. compression), default `veryfast` |
| `--quality small\|standard\|high\|best` | Picture quality against file size, or a number from 10 (best) to 40 on x264's CRF scale. Other encoders get the closest setting of their own |
| `--resolution original\|4k\|1080p\|720p` | Scales the output down to fit that size, never up (overlay mode only) |
| `--hw-accel` | Hardware encoding (Intel Quick Sync, NVIDIA NVENC, or AMD AMF) for H264/H265, falling back to software automatically; the actual encoder used is printed/shown |
| `--rotate VIDEO=ROTATION` | Turn a video: `original` (as recorded), `90cw`, `90ccw` or `180`, for a file name or `all`; repeatable. Otherwise what the camera noted counts |
| `--show-graph` | Small depth-profile graph (overlay mode only) |
| `--graph-style so-far\|dot\|playhead` | `so-far` (default) draws the profile up to the current moment; `dot` and `playhead` show the whole dive from the start and mark the current position with a dot or a vertical line. Implies `--show-graph` |
| `--info-position`, `--graph-position` | Where the info box and the depth profile go: `top-left`, `top`, `top-right`, `left`, `center`, `right`, `bottom-left`, `bottom` or `bottom-right`. Append distances in percent of the picture to fine-tune, such as `top-right:2,5`. If both want the same place, the info box moves next to the profile |
| `--info-size`, `--graph-size` | Size in percent, from 50 to 300 |
| `--info-opacity`, `--graph-opacity` | How solid the background is, from 0 to 100 percent |
| `--interpolate` | Smoothly interpolates field values between samples (cubic spline) instead of carrying the last known reading forward |
| `--test [SECONDS]`, `--test-start SECONDS` | Only render part of the first clip to check the settings, 10 seconds unless you say otherwise. Written as `<output>_test.mp4`, so the real output is never touched |
| `--mode overlay\|subtitles\|transparent` | See [Output modes](#output-modes) above |
| `--auto-sync`, `--base-clip` | Automatic sync, see above |

Fields for `--fields`, in the order they should appear:

| Field | Shows |
| --- | --- |
| `time`, `depth`, `temp`, `pressure`, `hr` | Dive time, depth, temperature, tank pressure and heart rate |
| `maxdepth` | Deepest point so far |
| `meandepth` | Average depth so far, weighted by time |
| `rate` | Ascent or descent rate, averaged over 20 seconds |
| `deco` | No-stop time, or the next deco stop |
| `gas` | Gas being breathed |

Maximum depth and rate are worked out from the depth, so every log has them. Deco and gas need a log that contains them: Subsurface and UDDF files can, and a CSV may have a no-stop time column (`NDL`, or `ndl=...` in `--column-map`).

## Notes

- If no CSV time has been reached yet at the start of the video, only the dive time is shown.
- Missing CSV values (e.g. temperature in individual rows) are skipped automatically.
- By default the last known measurement is carried forward.
- The original audio track is preserved , if present.
