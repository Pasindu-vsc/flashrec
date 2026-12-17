# flashrec

[![CI](https://github.com/YOUR-USERNAME/flashrec/actions/workflows/ci.yml/badge.svg)](https://github.com/YOUR-USERNAME/flashrec/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Platform: Windows 10/11](https://img.shields.io/badge/platform-Windows%2010%2F11-lightgrey)

**A tiny, GPU-only game recorder for Windows.**
Built for fast games (bullet-hell bosses, tight parry windows) where every frame counts,
and light enough for modest hardware such as Intel integrated graphics.

<!-- Add a screenshot of the window here:
![flashrec window](docs/screenshot.png)
-->

## Why flashrec?

- **Frames never leave the GPU.** Capture → GPU colour conversion → hardware encoder.
  CPU use stays close to zero, and the encoder runs on dedicated silicon
  (Intel Quick Sync, NVIDIA NVENC, AMD AMF), not on the game's shaders.
- **Every game frame, with its real timestamp** (variable frame rate), or a fixed frame rate if you prefer.
- **Display or single-window capture.** Window capture works even when other windows cover the game.
- **One small `.exe`.** No installer, no services, no overlays, no hooks or DLL injection:
  it only uses Windows' own capture APIs.
- **Crash-safe files.** Fragmented MP4, so a crash or power cut does not lose the clip.
- **Honest numbers.** The status line shows frames the capture missed and frames the encoder dropped,
  so you can see whether a recording was clean.

## Features

| | |
|---|---|
| Capture | Whole display (DXGI Desktop Duplication) or one window (Windows Graphics Capture) |
| Video | H.264 or HEVC, any frame rate up to 480 fps, adjustable bitrate, optional downscaling (1080p / 720p / 480p) |
| Audio | System audio (AAC) |
| Screenshots | PNG, from a hotkey or button, while recording or idle |
| Hotkeys | Record and screenshot, any F1–F12, work while a game has focus |
| Extras | Beep feedback, minimise-on-start, auto-stop timer, files named after the window |
| Interface | Small settings window with Light / Dark / Auto theme, or full command-line mode |
| Remembers | Your settings (`%APPDATA%\flashrec\settings.ini`) |

## Download

Get the latest `flashrec-…-windows-x64.zip` from the **[Releases](../../releases)** page,
unzip it, and run `flashrec.exe`. The zip contains two programs:

- `flashrec.exe` - the settings window (start here)
- `flashrec-cli.exe` - the same recorder for the command line, with no window

Requirements: Windows 10 (version 1903 or newer) or Windows 11, and a GPU with a hardware H.264 encoder
(practically every GPU since about 2012).

## Quick start

1. Run `flashrec.exe`.
2. Choose **Display** or **Window** (then pick the game's window) and an output folder.
3. Press **F9** to start recording, and **F9** again to stop. **F8** takes a screenshot.
   You can also use the buttons in the window.
4. Watch the status card: `missed` and `encoder-dropped` should stay at **0**.

> Run the game in **borderless / windowed-fullscreen** mode. Exclusive fullscreen cannot be duplicated;
> use **Window** capture as a fallback.

## Settings

| Setting | Notes |
|---|---|
| Frame rate | Your target rate. Presets 30 / 60 / 120 / 144, or type any value |
| Bitrate | 25 Mbit/s H.264 is a good start for 1080p60 (about 190 MB per minute) |
| Scale | Native, or at most 1080p / 720p / 480p tall. Scaling happens on the GPU and lightens the encode |
| Codec | H.264 (best compatibility) or HEVC. HEVC needs a hardware HEVC encoder; the option is greyed out without one, and a recording falls back to H.264 automatically if the encoder refuses |
| Timing | *Variable*: one output frame per game frame with its exact time. *Constant*: fixed rate (duplicates or skips frames) for editors that dislike variable frame rate |
| Audio | System audio on / off |
| Hotkeys | Record and screenshot (screenshot can be turned off) |
| Beep | Short tone on start, stop and screenshot, handy when the game has focus |
| Minimise | Hide this window when a recording starts |
| Auto-stop | Stop after N minutes (0 = never) |
| Theme | Auto (follows Windows), Light, Dark |

Recordings are named `<window title>_YYYYMMDD_HHMMSS.mp4` (or `flashrec_…` for display capture);
screenshots use the same pattern with `.png`.

## Command line

`flashrec-cli.exe` is a normal console program (no window). Open PowerShell or Command Prompt in the
folder that contains it, then for example:

```
.\flashrec-cli.exe --window "Silksong" --fps 60 --bitrate 25 --out D:\Clips --now
```

Press **Ctrl+C** (or **F10**) to stop and save. Run `.\flashrec-cli.exe --help` for the list.

| Option | Meaning |
|---|---|
| `--monitor N` | Monitor to record (default 0) |
| `--window TEXT` | Record the window whose title contains TEXT |
| `--fps N` | Target frame rate (default 60) |
| `--bitrate M` | Video bitrate in Mbit/s (default 25) |
| `--scale H` | Downscale to at most H pixels tall, e.g. `--scale 720` |
| `--hevc` | Use HEVC (falls back to H.264 if unsupported) |
| `--cfr` | Constant frame rate |
| `--no-audio` | Do not record system audio |
| `--out DIR` | Output folder (default: current folder) |
| `--beep` | Beep on start / stop / screenshot |
| `--auto-stop M` | Stop after M minutes |
| `--now` | Start recording immediately |

Hotkeys in console mode: **F9** start / stop, **F8** screenshot, **F10** quit.

## Tips for clean recordings

- **Intel integrated graphics (HD 530 etc.):** use H.264 at 20–30 Mbit/s, and try *Scale → 1080p or 720p*.
- Turn Windows **HDR off** (SDR only for now).
- Keep the flashrec window minimised while you play; it only redraws when something changes.
- Record to an SSD, and keep some free space.
- If `missed` or `encoder-dropped` climbs, lower the bitrate, frame rate or resolution.
- Window capture fixes the output size when recording starts. Resizing the window later crops it or pads it with black.

## Troubleshooting

| Problem | Try |
|---|---|
| "Could not start: … not supported (0x887A0004)" | The GPU or driver is too old for a needed feature. Update the graphics driver, then click **Hardware report** (or run `flashrec-cli --diagnose`) and attach it to a bug report |
| "Could not start: DuplicateOutput failed" | Use borderless mode, or switch to **Window** capture. Close other screen-capture tools |
| Black or empty picture in Window mode | Keep the window un-minimised; some protected windows cannot be captured |
| No audio | Set your output device to 44.1 or 48 kHz in Windows Sound settings |
| HEVC greyed out | Your GPU has no hardware HEVC encoder; use H.264 |
| Anything else | Click **Open log** and **Hardware report** in the status card (or open `%APPDATA%\flashrec\flashrec.log`) |

## How it works

```
Display: DXGI Desktop Duplication ─┐
Window:  Windows Graphics Capture ─┴─> GPU copy ─> D3D11 video processor (BGRA → NV12, scale)
                                       ─> hardware encoder (Media Foundation) ─> fragmented MP4 (+ AAC audio)
```

All buffers are preallocated before recording starts. If the encoder ever falls behind, frames are
dropped deliberately and counted, rather than stalling the game.

## Build from source

Install [Rust](https://rustup.rs) on Windows, then:

```
cargo build --release     # produces target\release\flashrec.exe
cargo test
```

Source layout (a library plus two small programs, `src/main.rs` and `src/bin/flashrec-cli.rs`): `capture.rs` (capture + GPU conversion), `encoder.rs` (hardware encode + MP4),
`audio.rs` (system audio), `session.rs` / `ctl.rs` (recording control), `ui.rs` (settings window),
`cli.rs` (console mode), `shot.rs` (screenshots).

## Roadmap

- Instant replay ("save the last 30 seconds")
- Microphone input and separate audio tracks
- HDR → SDR tone mapping
- Cursor capture in display mode, system-tray mode

## Status

Early version. The code is type-checked, linted and unit-tested in CI, but it has had limited real-world
testing across GPUs and drivers. Bug reports are very welcome; please include your GPU model, driver
version, Windows version and the log file.

## Contributing

Issues and pull requests are welcome. Please run `cargo fmt` and `cargo clippy` first.

## License

[MIT](LICENSE)
