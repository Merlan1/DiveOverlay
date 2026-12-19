# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project overview

DiveOverlay overlays dive-computer telemetry from CSV, UDDF or Subsurface files (depth, temperature, pressure, heart rate, elapsed dive time) onto video. It was originally a Python/OpenCV script and is now a Rust workspace that shells out to `ffmpeg`/`ffprobe` (no OpenCV/libav linking). All user-facing strings (CLI help, error messages, GUI labels) are in English.

## Tests

Requires `ffmpeg`/`ffprobe` on PATH. Many tests in `dive_overlay_core` (pipeline, sync) synthesize clips at runtime via `ffmpeg -f lavfi` and a couple hit the real GitHub API (marked `#[ignore]`) — they need working `ffmpeg` to pass.

## Workspace layout

- `crates/dive_overlay_core` — all domain logic: CSV parsing, sample lookup, overlay drawing, ffprobe wrapper, ffmpeg pipeline, subtitle generation, multi-clip/auto-sync. CLI and GUI are both thin shells over this crate; new dive-processing logic belongs here, not duplicated in either frontend.

The notes on the core's modules are in `crates/dive_overlay_core/CLAUDE.md` and those on the GUI in `crates/dive_overlay_gui/CLAUDE.md`. Read the core's before using its modules from another crate. In every crate:

- Start `ffmpeg`/`ffprobe` only through the core's `tools::command`; the GUI has no console, and each process would open one.
- Clips get their dive and sync only from `dives::place_clips`. Never apply a sync point from raw wall clocks by yourself, only suggest it.

## Processing modes

Three mutually exclusive `OutputMode`s (`OUTPUT_MODES`) selected by `--mode`/GUI toggle:
- **Overlay** (default): burns telemetry into pixels via full decode→draw→encode; supports `--codec`, `--resolution` (downscale) and `--show-graph` (depth-profile mini-graph).
- **Subtitles**: writes a soft `mov_text` subtitle track (+ `.srt` sidecar) via lossless remux; no re-encode, no codec/graph/resolution options (subtitles can't render a graph, and resizing would mean re-encoding, defeating the mode).
- **Transparent**: only the overlay, as a ProRes 4444 `.mov` with alpha and no sound, for editing programs. Takes the layout, graph and resolution options, but no codec ones. Output paths are planned as `.mp4`; `batch::set_extension` corrects them once the mode is known.
