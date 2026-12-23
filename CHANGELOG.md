# Changelog

## 0.5.1
- Speed test: adds a steady 60 fps run (like a recording) that reports how many frames the encoder keeps in flight
  and how long each write takes; removed a misleading "holds back N frames" remark from the flat-out run

## 0.5.0 - display / window capture rewritten
- One simple model replaces the pile of special cases (variable frame rate, adaptive pacing, direct conversion,
  repeat-frame timers): a fixed-rate scheduler decides when a frame is due, the newest captured picture is
  converted (or the previous converted frame is reused when the screen did not change) and sent to the encoder
- Timestamps come only from the schedule: exact, regular, no drift, independent of capture-API timestamps
- If the encoder falls behind, due frames wait (up to 1 s) instead of being dropped; after that the schedule jumps
  ahead and the skipped ticks are counted. A short stall is filled in with repeated frames, so audio and video stay in sync
- The desktop-capture frame is always handed back, even if copying it fails (a missed release used to break all later captures)
- The scheduler is a separate pure module with unit tests; "Timing" (variable / constant) and `--cfr` are gone
  (always constant frame rate)

## 0.4.8
- Speed test: no longer assumes how many frames the encoder holds back (it could stall and report FAILED); it sends
  frames, flushes the encoder and reports the end-to-end speed. Progress and the result now show in the window
- Frame-rate pacing now compares what the encoder finished with what it was fed (robust to an encoder's own
  latency) instead of looking at backlog size alone; the texture pool grew a little (16-32) for headroom

## 0.4.7
- New "Speed test" (`flashrec-cli --speedtest`, or the button in the status card): pushes synthetic frames through
  the same conversion + hardware-encoder path as a recording and reports the frames per second the encoder
  sustains, at native size and at 720p, independent of the screen and of any game
- The encoder's input type no longer carries extra colour tags (they can make Media Foundation insert a converter
  in front of the encoder); the log now lists every transform in the video pipeline and the encoder's texture hints

## 0.4.6
- The recorder now adapts to what the encoder can sustain: the frame rate fed to it is raised and lowered based on
  its backlog, so a slow or stalling encoder (seen on Intel HD 530 under load) gets an evenly spaced, lighter stream
  instead of a 60+ frame backlog, long gaps and a squeezed video timeline
- Much smaller pipeline (16-24 textures instead of 48-72) and a short backlog limit: less GPU memory pinned, no
  multi-second delay
- Display capture converts straight from the capture texture again (one full-frame GPU copy less per frame); static
  screens repeat the last encoded frame instead of copying again. `FLASHREC_NO_DIRECT=1` turns the shortcut off
- The window says when the encoder is limiting the frame rate

## 0.4.5
- Fix: the encoder keeps about 41 frames in flight (it only releases a frame when a new one arrives), which was
  almost exactly my "encoder is full" limit, so nearly every frame was dropped and the video timeline collapsed.
  The limit is now well above that (bigger frame pool, 32-72 textures), and static screens repeat a frame every 100 ms
- Each frame now gets its own sample object, so a queued frame's timestamp can never change
- The log names the encoder that was chosen, any encoder setting it refuses, and full encoder statistics

## 0.4.4
- The window shows the version, and stopping writes a summary line to the log comparing wall-clock time with
  the video and audio lengths

## 0.4.3
- The command-line recorder is now its own program, `flashrec-cli.exe` (a real console program:
  output is shown, the shell waits, Ctrl+C stops and saves). `flashrec.exe` is the window only
- `flashrec.exe` shows an error dialog if its window cannot be opened (for example no OpenGL)
- Older GPUs: the D3D11 device is now created with fallbacks (feature levels down to 10_0, without the
  video flag, ...) and every step reports a specific error instead of "not supported"
- New hardware report (`flashrec-cli --diagnose`, or "Hardware report" in the window): OS, GPUs, drivers,
  video-processor / NV12 support and hardware encoders, to attach to bug reports
- The log now starts with the Windows version and records which GPU setup was used
- Fix: recordings played back too fast ("fast forward"). Frames are now stamped with the real clock when they
  are captured instead of the capture API's own timestamp, which ran slower than real time on some systems
- Fix: about half the frames were dropped on Intel GPUs. Variable-bitrate mode makes Intel's encoder buffer
  ~40 frames (look-ahead), which my flow control mistook for overload. Video now uses constant bitrate
- Fix: screenshots were garbled (green stripes): 4-byte pixels were written as 3-byte
- The log now has a capture timing line every 5 s (frames/s, time spent copying and converting, missed and
  dropped frames); the capture thread runs at higher CPU priority and asks for higher GPU priority
  (the latter needs administrator rights)
- Fix: recording could stall at 0 fps with thousands of "encoder-dropped" frames. The encoder backlog was only
  refreshed when a frame was sent, so one "full" reading made every later frame drop. It is now refreshed
  continuously, statistics that stop advancing are ignored, the texture pool is larger, and the log shows
  encoder counters every 5 seconds
- Fix: with a static screen (or a game Windows does not hand to display capture) the video track ended
  early while the audio continued, so players showed a frozen picture. In variable-frame-rate mode the last
  picture is now repeated every 250 ms when nothing changes, and the window warns when no screen changes are captured
- Performance: encoder submission runs on its own thread behind a small queue and the encoder favours speed.
  The window warns when frames are being lost and has a "Low-load preset". (Converting directly from the
  capture texture is available as an experiment with `FLASHREC_DIRECT=1`; it is off because it showed a
  frozen picture on at least one Intel GPU.)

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
