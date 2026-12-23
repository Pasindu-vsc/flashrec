//! One recording session: capture thread + audio thread + stats, shared by the CLI and the GUI.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW;

use crate::audio;
use crate::capture::{Capture, RunOpts, Stats, Target};
use crate::encoder::{Encoder, VideoParams};
use crate::log::log;
use crate::shot::ShotTarget;
use crate::util::{beep, stamped_path, Clock, Res};

#[derive(Clone)]
pub struct Config {
    pub monitor: usize,
    /// Raw HWND to capture instead of a whole monitor.
    pub window: Option<isize>,
    pub fps: u32,
    pub bitrate_mbps: u32,
    pub hevc: bool,
    /// Ignored (kept so old settings and scripts still load): recordings are always constant frame rate.
    pub cfr: bool,
    pub audio: bool,
    pub out_dir: String,
    pub start_now: bool,
    /// Downscale so the output is at most this tall (None = native resolution).
    pub max_height: Option<u32>,
    /// Stop automatically after this many minutes (0 = never).
    pub auto_stop_min: u32,
    /// Audible feedback on start / stop / screenshot.
    pub beep: bool,
    /// File-name prefix (window title or "display").
    pub name_prefix: String,
}

impl Config {
    pub fn target(&self) -> Target {
        match self.window {
            Some(h) => Target::Window(h),
            None => Target::Monitor(self.monitor),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            monitor: 0,
            window: None,
            fps: 60,
            bitrate_mbps: 25,
            hevc: false,
            cfr: false,
            audio: true,
            out_dir: ".".into(),
            start_now: false,
            max_height: None,
            auto_stop_min: 0,
            beep: false,
            name_prefix: "flashrec".into(),
        }
    }
}

pub struct Session {
    pub stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    enc: Arc<Encoder>,
    pub path: String,
    pub stats: Arc<Stats>,
    pub began: Instant,
    pub width: u32,
    pub height: u32,
}

/// Thread id of the UI / hotkey thread (CLI mode uses it to learn that capture died).
pub static MAIN_TID: AtomicU32 = AtomicU32::new(0);
pub const WM_STOP_REC: u32 = 0x8001; // WM_APP + 1
/// Last background error (capture/audio), shown by the GUI.
pub static LAST_ERROR: Mutex<String> = Mutex::new(String::new());

pub fn take_error() -> Option<String> {
    let mut g = LAST_ERROR.lock().ok()?;
    if g.is_empty() {
        None
    } else {
        Some(std::mem::take(&mut *g))
    }
}

/// Post a short message for the UI (screenshots saved, audio problems, ...).
pub fn note(msg: String) {
    set_error(msg);
}

fn set_error(msg: String) {
    log(&msg);
    if let Ok(mut g) = LAST_ERROR.lock() {
        *g = msg;
    }
}

impl Session {
    /// The capture thread ended on its own (error, resolution change...).
    pub fn is_dead(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
}

pub fn start(cfg: &Config, console: bool) -> Res<Session> {
    let path = stamped_path(&cfg.out_dir, &cfg.name_prefix, "mp4");
    log(&format!(
        "start: target={:?} {} fps {} Mbit/s hevc={} audio={} scale={:?}",
        cfg.target(),
        cfg.fps,
        cfg.bitrate_mbps,
        cfg.hevc,
        cfg.audio,
        cfg.max_height
    ));
    let cap = Capture::new(cfg.target(), cfg.max_height).inspect_err(|e| log(&format!("capture init failed: {e}")))?;
    log(&format!("capture ready {}x{}", cap.width, cap.height));
    let (w, h) = (cap.width, cap.height);
    let audio_params = if cfg.audio {
        match audio::probe() {
            Ok(p) => Some(p),
            Err(e) => {
                set_error(format!("audio disabled: {e}"));
                if console {
                    eprintln!("audio disabled: {e}");
                }
                None
            }
        }
    } else {
        None
    };

    let vp = VideoParams {
        width: w,
        height: h,
        fps: cfg.fps,
        bitrate_bps: cfg.bitrate_mbps * 1_000_000,
        hevc: cfg.hevc,
    };
    let enc = match Encoder::new(&cap.device, &path, &vp, audio_params) {
        Ok(e) => e,
        Err(e) if vp.hevc => {
            // Many GPUs (e.g. Intel before Kaby Lake) have no hardware HEVC encoder: use H.264 instead.
            log(&format!("HEVC encoder unavailable ({e}); falling back to H.264"));
            note("This GPU has no usable hardware HEVC encoder - recorded with H.264 instead.".into());
            let vp264 = VideoParams { hevc: false, ..vp };
            Encoder::new(&cap.device, &path, &vp264, audio_params)
                .inspect_err(|e| log(&format!("encoder init failed: {e}")))?
        }
        Err(e) => {
            log(&format!("encoder init failed: {e}"));
            return Err(e);
        }
    };
    let enc = Arc::new(enc);
    log("encoder ready, starting threads");
    let clock = Clock::start();
    let stop = Arc::new(AtomicBool::new(false));
    let stats = Arc::new(Stats::default());
    let mut threads = Vec::new();

    // Video thread.
    {
        let (enc, stop, stats) = (enc.clone(), stop.clone(), stats.clone());
        let fps = cfg.fps;
        let shot = ShotTarget {
            dir: cfg.out_dir.clone(),
            prefix: cfg.name_prefix.clone(),
        };
        threads.push(std::thread::Builder::new().name("capture".into()).spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            if let Err(e) = cap.run(enc, stop.clone(), stats, RunOpts { clock, fps, shot }) {
                set_error(format!("capture stopped: {e}"));
                if console {
                    eprintln!("\ncapture stopped: {e}");
                }
                stop.store(true, Ordering::Relaxed);
                unsafe {
                    let _ = PostThreadMessageW(
                        MAIN_TID.load(Ordering::Relaxed),
                        WM_STOP_REC,
                        Default::default(),
                        Default::default(),
                    );
                }
            }
        })?);
    }
    // Audio thread.
    if let Some(p) = audio_params {
        let (enc, stop) = (enc.clone(), stop.clone());
        threads.push(std::thread::Builder::new().name("audio".into()).spawn(move || {
            if let Err(e) = audio::run(enc, clock, p, stop) {
                set_error(format!("audio stopped: {e}"));
            }
        })?);
    }
    let began = Instant::now();
    // Console stats line (CLI only; the GUI reads `stats` itself).
    if console {
        let (stop, stats, enc) = (stop.clone(), stats.clone(), enc.clone());
        threads.push(std::thread::spawn(move || {
            let mut last = 0u64;
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_secs(1));
                let n = stats.encoded.load(Ordering::Relaxed);
                print!(
                    "\r REC {:>5.0}s | {:>3} fps | missed {:>4} | encoder-dropped {:>4} | skipped {:>3} | in-encoder {:>2}   ",
                    began.elapsed().as_secs_f32(),
                    n - last,
                    stats.missed_by_capture.load(Ordering::Relaxed),
                    stats.dropped_encoder.load(Ordering::Relaxed),
                    stats.skipped_ticks.load(Ordering::Relaxed),
                    enc.video_in_flight().unwrap_or(0),
                );
                use std::io::Write;
                let _ = std::io::stdout().flush();
                last = n;
            }
        }));
        println!("recording {w}x{h} @ {} fps -> {path}", cfg.fps);
    }
    Ok(Session {
        stop,
        threads,
        enc,
        path,
        stats,
        began,
        width: w,
        height: h,
    })
}

/// Stop, join the threads and finalize the file. Returns the saved path.
pub fn finish(s: Session) -> Res<String> {
    s.stop.store(true, Ordering::Relaxed);
    for t in s.threads {
        let _ = t.join();
    }
    let (v, a) = s.enc.last_times_secs();
    log(&format!(
        "stop: wall {:.1}s | last video frame at {v:.1}s | audio ends at {a:.1}s | frames sent {} | encoder-dropped {} | missed {}",
        s.began.elapsed().as_secs_f32(),
        s.stats.encoded.load(Ordering::Relaxed),
        s.stats.dropped_encoder.load(Ordering::Relaxed),
        s.stats.missed_by_capture.load(Ordering::Relaxed),
    ));
    s.enc.finalize()?;
    Ok(s.path)
}

/// Take a screenshot: during a recording the capture thread grabs its latest frame;
/// otherwise a one-shot capture of the configured target is made on a helper thread.
pub fn screenshot(session: Option<&Session>, cfg: &Config) {
    if cfg.beep {
        beep(true);
    }
    match session {
        Some(s) => s.stats.shot_req.store(true, Ordering::Relaxed),
        None => {
            let (target, dir, prefix) = (cfg.target(), cfg.out_dir.clone(), cfg.name_prefix.clone());
            std::thread::spawn(move || unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                match Capture::new(target, None).and_then(|c| c.snapshot()) {
                    Ok((w, h, data)) => crate::shot::save_async(stamped_path(&dir, &prefix, "png"), w, h, data),
                    Err(e) => note(format!("Screenshot failed: {e}")),
                }
            });
        }
    }
}
