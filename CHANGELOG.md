# Changelog

## 0.4.2
- HEVC: the option is greyed out when no hardware HEVC encoder exists, and a recording falls back to
  H.264 automatically if the encoder refuses HEVC (e.g. Intel HD 530 and older)

## 0.4.1
- Fix: the Start button looked unresponsive while the encoder initialised, and a second click
  could stop the recording immediately. The button now shows "Starting…" / "Saving…" at once and
  stale clicks are ignored
- Add a log file (`%APPDATA%\flashrec\flashrec.log`) and an "Open log" button for bug reports

## 0.4.0
- Output scaling (Native / 1080p / 720p / 480p), done on the GPU
- Screenshot hotkey (PNG), works while recording or idle
- Configurable record / screenshot hotkeys (F1-F12)
- Beep feedback, minimise-on-start, auto-stop timer
- Files are named after the captured window
- `cargo fmt`, clippy and unit tests in CI; release workflow builds a zip on tag

## 0.3.0
- Window capture (Windows Graphics Capture)
- New egui interface with Light / Dark / Auto theme, settings remembered

## 0.2.0
- Simple native GUI

## 0.1.0
- First version: DXGI capture, GPU colour conversion, hardware H.264 / HEVC encode,
  fragmented MP4, system audio, command line
