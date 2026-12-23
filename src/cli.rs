//! Command-line mode (`flashrec-cli.exe`): global hotkeys, console stats.

use std::sync::atomic::Ordering;
use std::time::Duration;

use windows::core::BOOL;
use windows::Win32::Media::MediaFoundation::{MFShutdown, MFStartup, MFSTARTUP_FULL, MF_VERSION};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::Console::{SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT, CTRL_C_EVENT};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, MOD_NOREPEAT, VK_F10, VK_F8, VK_F9,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetMessageW, PostThreadMessageW, SetTimer, MSG, WM_HOTKEY, WM_QUIT, WM_TIMER,
};

use crate::session::{finish, screenshot, start, take_error, Config, Session, MAIN_TID, WM_STOP_REC};
use crate::util::{beep, Res};

fn usage() -> ! {
    println!(
        "flashrec - ultra-light GPU game recorder\n\n\
         USAGE: flashrec-cli [options]      (the window version is flashrec.exe)\n\n\
         \x20 --monitor N     monitor index to record (default 0)\n\
         \x20 --window TEXT   record the window whose title contains TEXT instead of a monitor\n\
         \x20 --fps N         target frame rate (default 60)\n\
         \x20 --bitrate M     video bitrate in Mbit/s (default 25)\n\
         \x20 --hevc          use HEVC instead of H.264\n\
         \x20 --scale H       downscale to at most H pixels tall (e.g. 1080, 720)\n\
         \x20 --no-audio      do not record system audio\n\
         \x20 --beep          play a short beep on start / stop / screenshot\n\
         \x20 --auto-stop M   stop automatically after M minutes\n\
         \x20 --out DIR       output folder (default: current folder)\n\
         \x20 --now           start recording immediately\n\
         \x20 --diagnose      print a hardware report (GPU, driver, encoders) for bug reports\n\
         \x20 --speedtest     measure how fast this PC's encoder runs (needs no game; ~15 s)\n\n\
         HOTKEYS: F9 start/stop recording, F8 screenshot, F10 quit"
    );
    std::process::exit(0);
}

fn parse_args() -> Config {
    let mut c = Config::default();
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut num = |name: &str| -> u32 {
            it.next().and_then(|v| v.parse().ok()).unwrap_or_else(|| {
                eprintln!("{name} needs a number");
                std::process::exit(2)
            })
        };
        match a.as_str() {
            "--monitor" => c.monitor = num("--monitor") as usize,
            "--window" => {
                let t = it.next().unwrap_or_else(|| usage());
                match crate::winlist::find_by_title(&t) {
                    Some(w) => {
                        c.window = Some(w.hwnd);
                        c.name_prefix = crate::util::sanitize_name(&w.title);
                    }
                    None => {
                        eprintln!("no visible window with a title containing \"{t}\"");
                        std::process::exit(2);
                    }
                }
            }
            "--fps" => c.fps = num("--fps").clamp(1, 480),
            "--bitrate" => c.bitrate_mbps = num("--bitrate").max(1),
            "--hevc" => c.hevc = true,
            "--cfr" => {} // accepted for old scripts: recordings are always constant frame rate
            "--no-audio" => c.audio = false,
            "--beep" => c.beep = true,
            "--speedtest" => {
                println!("{}", crate::diag::speed_test());
                std::process::exit(0);
            }
            "--diagnose" => {
                println!("{}", crate::diag::report());
                std::process::exit(0);
            }
            "--scale" => c.max_height = Some(num("--scale").max(120)),
            "--auto-stop" => c.auto_stop_min = num("--auto-stop"),
            "--now" => c.start_now = true,
            "--out" => c.out_dir = it.next().unwrap_or_else(|| usage()),
            _ => usage(),
        }
    }
    c
}

fn done(s: Session) {
    match finish(s) {
        Ok(p) => println!("\nsaved {p}"),
        Err(e) => eprintln!("\nfinalize failed: {e} (the fragmented MP4 is still playable)"),
    }
}

unsafe extern "system" fn ctrl_handler(ev: u32) -> BOOL {
    if ev == CTRL_C_EVENT || ev == CTRL_BREAK_EVENT || ev == CTRL_CLOSE_EVENT {
        let _ = PostThreadMessageW(
            MAIN_TID.load(Ordering::Relaxed),
            WM_QUIT,
            Default::default(),
            Default::default(),
        );
        // Give the main thread time to finalize the file before the process is killed.
        std::thread::sleep(Duration::from_secs(5));
        return BOOL(1);
    }
    BOOL(0)
}

pub fn run() -> Res<()> {
    let cfg = parse_args();
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
        MAIN_TID.store(GetCurrentThreadId(), Ordering::Relaxed);
        let _ = SetConsoleCtrlHandler(Some(ctrl_handler), true);
        RegisterHotKey(None, 1, MOD_NOREPEAT, VK_F9.0 as u32)?;
        RegisterHotKey(None, 2, MOD_NOREPEAT, VK_F10.0 as u32)?;
        let _ = RegisterHotKey(None, 3, MOD_NOREPEAT, VK_F8.0 as u32);
        SetTimer(None, 1, 500, None);
    }
    println!("flashrec ready - F9 start/stop, F8 screenshot, F10 quit (flashrec-cli --help for options)");

    let mut session: Option<Session> = None;
    let begin = |cfg: &Config| -> Option<Session> {
        match start(cfg, true) {
            Ok(s) => {
                if cfg.beep {
                    beep(true);
                }
                Some(s)
            }
            Err(e) => {
                eprintln!("could not start: {e}");
                None
            }
        }
    };
    let end = |s: Session| {
        if cfg.beep {
            beep(false);
        }
        done(s);
    };
    if cfg.start_now {
        session = begin(&cfg);
    }

    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let hot = |id: usize| msg.message == WM_HOTKEY && msg.wParam.0 == id;
            if hot(2) {
                break;
            }
            if hot(3) {
                screenshot(session.as_ref(), &cfg);
            } else if msg.message == WM_STOP_REC {
                if let Some(s) = session.take() {
                    end(s);
                }
            } else if msg.message == WM_TIMER {
                let expired = cfg.auto_stop_min > 0
                    && session
                        .as_ref()
                        .map(|s| s.began.elapsed().as_secs() >= cfg.auto_stop_min as u64 * 60)
                        .unwrap_or(false);
                if expired {
                    if let Some(s) = session.take() {
                        println!("\nauto-stop after {} min", cfg.auto_stop_min);
                        end(s);
                    }
                }
                if let Some(n) = take_error() {
                    println!("\n{n}");
                }
            } else if hot(1) {
                match session.take() {
                    Some(s) => end(s),
                    None => session = begin(&cfg),
                }
            }
        }
        if let Some(s) = session.take() {
            done(s);
        }
        let _ = UnregisterHotKey(None, 1);
        let _ = UnregisterHotKey(None, 2);
        let _ = UnregisterHotKey(None, 3);
        let _ = MFShutdown();
    }
    Ok(())
}
