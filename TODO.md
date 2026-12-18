# TODO

- [x] Translate the entire program to English: CLI help text/flag descriptions, error messages (`CoreError` variants and all `format!`/`bail!` strings), and the GUI's labels, buttons, dropdowns, and status/log messages (all currently German). Also translate `README.md` to English.

- [x] Verify and implement NVIDIA/AMD Hardware acceleration (NVENC confirmed on RTX 2070; AMF confirmed on an AMD iGPU — all of QSV/NVENC/AMF are in `ENABLED_HW_CANDIDATES`)

- [x] ~~Replace linear interpolation with a Fourier or spline based one.~~ Evaluated and
  not worth it. Three real dives (2 s samples), thinned out and compared with the
  samples that were left out, root mean square error in cm:

  | Dive, samples kept | hold | linear | PCHIP | Akima | cubic spline | Fourier |
  |---|---|---|---|---|---|---|
  | TG1, every 2nd | 20.9 | 12.6 | 12.3 | 12.4 | 11.8 | 12.3 |
  | TG1, every 5th | 35.1 | 23.5 | 23.6 | 23.8 | 24.3 | 24.9 |
  | TG1, every 10th | 49.2 | 28.0 | 28.4 | 28.4 | 28.8 | 28.8 |
  | TG2, every 2nd | 19.3 | 12.6 | 12.4 | 12.7 | 12.2 | 13.3 |
  | TG2, every 5th | 29.4 | 19.7 | 20.0 | 19.8 | 20.4 | 21.6 |
  | TG2, every 10th | 43.0 | 24.5 | 25.7 | 25.8 | 26.2 | 27.2 |
  | TG3, every 2nd | 18.5 | 10.5 | 10.3 | 10.4 | 10.2 | 11.3 |
  | TG3, every 5th | 31.5 | 19.5 | 19.6 | 19.5 | 20.0 | 20.9 |
  | TG3, every 10th | 43.8 | 26.3 | 26.7 | 26.7 | 27.0 | 29.1 |

  At best a spline gains 8 mm where the display shows 10 cm steps, and it
  overshoots to depths above the surface.

- [x] Add an output-resolution toggle (`--resolution` / GUI dropdown): original (default), 4k, 1080p, 720p. Downscales only, preserves aspect ratio, applied in the decoder so the pipe, the drawing and the encode all shrink together.

- [x] Replace the rgb24 pipe with planar YUV 4:2:0. Frames now cross both
  pipes in the format the codecs already speak, halving the bytes (47.6 MB ->
  23.8 MB per frame at 5.3K, 24.9 MB -> 12.4 MB at 4K) and removing both
  swscale passes and the lossy `yuv420p -> rgb24 -> yuv420p` chroma
  round-trip. Every overlay element is rendered to an RGBA tile, so only
  `composite_tile`/`composite_tile_yuv` know about pixel layout; the depth
  curve became light grey because a saturated thin line subsamples badly at
  half-resolution chroma.

  Measured on `test_clip0.MP4` (210 frames), before -> after:

  | Configuration | before | after |
  |---|---|---|
  | original + veryfast | 4.16 fps | 4.52 fps |
  | `--resolution 4k --hw-accel` | 12.70 fps | **14.60 fps** |
  | `--resolution 1080p --hw-accel` | 21.80 fps | 21.87 fps |

  +15% where it mattered (4K with a hardware encoder). The 1080p row is flat
  because the bottleneck there has moved to the HEVC decode.

- [x] **Run the frame loop on several threads.** Reading, drawing and writing now
  overlap. 274 frames of 5.3K footage on an RTX 2070, four interleaved runs each,
  average seconds before -> after:

  | Configuration | before | after |
  |---|---|---|
  | original + hevc + `--hw-accel` | 14.7 | 12.3 |
  | `--resolution 1080p --hw-accel` | 6.3 | 5.9 |
  | `--resolution 4k --hw-accel` | 9.2 | 8.9 |
  | `--resolution 1080p` (libx264) | 7.5 | 7.7 (noise) |

  Benchmark on real footage, never on `lavfi` sources -- x264's speed collapses on
  real content while fixed-function encoders barely move, so synthetic clips rank
  the encoders backwards.
