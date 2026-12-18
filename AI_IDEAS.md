# Notes on the `ai/issue-sprint` branch

What was added beyond the issues, what was decided along the way, and what still needs a person. Delete this file once it's settled.

## Added without an issue

Each is a commit of its own. The last two can be dropped with `git revert <commit>` (tried). Reverting the first conflicts with later changes next to it; delete the `app.add_dropped(std::env::args_os()...)` line and its comment in `main` of the GUI instead, and the sentence in the README.

| Commit subject | What it does | Why | Worth knowing |
|---|---|---|---|
| `feat: add files given to the GUI as arguments` | Files and folders passed to `dive_overlay_gui` are added on start | "Open with" in Explorer, dropping files onto the icon, shortcuts to a project | Uses the same code as drag and drop (#27) |
| `perf: decode on the graphics card with hardware acceleration` | `--hw-accel` also decodes in hardware | With NVENC 14% less time at 1080p, 6% at 4K, about 6% at 5.3K H.264 | **4% slower** for 5.3K to HEVC, where decoder and encoder share the chip. Only measured on an RTX 2070. Same pixels |
| `feat: no console window next to the GUI on Windows` | Release builds of the GUI open no console | It looks unfinished | Warnings that went to the console are gone. Debug builds still show them |

Part of other commits, so not revertible by themselves: saved layouts under a name (asked for in #42 as presets), the timecode and recording time in transparent exports (#37), a default size for the preview window, which opened far too small.

## Not built, but worth a thought

- **Depth profile without the info box.** Unticking every value already gives this; a checkbox would make it easier to find.
- **Ctrl+S and Ctrl+O** for projects, and a warning when closing with unsaved changes.
- **A collapsible settings panel.** The top of the window has grown to ten rows.
- **Playing the preview.** It shows single pictures. The overlay is its own layer now, so playing a low resolution version is within reach.
- **Reading the gas from CSV files.** Only UDDF and Subsurface files provide it so far.
- **The web app.** This branch is based on `main`, so `experimental/webapp` has none of this. Merging needs work there: `draw_overlay` and `draw_depth_graph` have become `draw`, and `ProcessingOptions` has changed.

## Decisions to check

- **#29, update check:** stays on GitHub. The Forgejo is on a private network, so users can't reach its releases. Publishing a version on GitHub therefore remains a step by hand.
- **#29, Windows build:** cross-compiled with MinGW in the existing Linux container instead of a Windows runner.
- **#37:** the transparent video has no sound, and clips of different sizes can't be combined in that mode.
- **#40:** built, although the gain is small: 16% less time at 5.3K with HEVC, 5% at 1080p and 3% at 4K, all with NVENC. Nothing with software encoders.
- **#41:** not built, see below.

## Not verified

- **#29:** the workflow has only been checked for syntax. It runs for the first time when it's pushed, and the release job only on a tag.
- **#37:** not opened in DaVinci Resolve, Premiere or Final Cut. ffmpeg reads the transparency back correctly.
- **#34:** deco and gas in UDDF follow the specification, not a real export. The test dives contain neither.
- **#36:** the quality levels of AMD and Intel encoders. Only their arguments are tested.
- **#27, #30:** dragging real files with a mouse and the file dialogs. The code behind them is tested.

## #41: reading the dive time with OCR

Tried with the OCR built into Windows, which works locally, on GX010046 from the lake footage. It's the one clip known to show the computer: a Shearwater Peregrine reading 0:36 at 4.5 s.

| Input | Read |
|---|---|
| 12 frames from 3 s to 9 s: whole, cropped, straightened, contrast raised | nothing |
| Best frame, display straightened and cropped by hand | `0200` |
| The same with the background subtracted | `99`, `21`, `39`; never the time |
| The time cell by itself, 16 variants | nothing |
| Control: black text on white | correct |

The seconds are about 35 pixels tall in a 5.3K picture and barely lighter than the display. The computer also shows other values that look like times, `0:00` for one, so a wrong suggestion is likelier than none.

**Recommendation: close it.** Since auto-sync, only one clip per camera has to be synced, and typing one time takes seconds. A recognizer trained on this computer's digits could work, but would need far more footage. This was one OCR engine and one clip; a display that's brighter or closer might do better.
