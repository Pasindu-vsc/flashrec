//! Recording controller thread.
//!
//! Owns the active session and the global hotkeys, so recording can be started,
//! stopped or screenshotted with the GUI minimised, hidden, or not repainting at all.

use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use windows::Win32::Media::MediaFoundation::{MFShutdown, MFStartup, MFSTARTUP_FULL, MF_VERSION};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey, MOD_NOREPEAT};
use windows::Win32::UI::WindowsAndMessaging::{
    GetMessageW, PeekMessageW, PostThreadMessageW, SetTimer, MSG, PM_NOREMOVE, PM_REMOVE, WM_HOTKEY, WM_TIMER, WM_USER,
};

use crate::capture::Stats;
use crate::log::log;
use crate::session::{finish, screenshot, start, take_error, Config, Session, MAIN_TID, WM_STOP_REC};
use crate::util::beep;

const WM_TOGGLE: u32 = 0x8010;
const WM_SHUTDOWN: u32 = 0x8011;
const WM_REHOTKEY: u32 = 0x8012;
const WM_SHOT: u32 = 0x8013;

const HK_REC: i32 = 1;
const HK_SHOT: i32 = 2;

pub struct RecInfo {
    pub stats: Arc<Stats>,
    pub began: Instant,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

#[derive(Default)]
pub struct Shared {
    /// Config the next recording will use; None = the UI is not ready (e.g. no window chosen).
    pub cfg: Option<Config>,
    pub rec: Option<RecInfo>,
    /// Last status / error line.
    pub message: String,
    /// Path of the last finished recording.
    pub saved: Option<String>,
    /// Wanted hotkeys as F-key numbers (record, screenshot; 0 = off).
    pub hotkeys: (u8, u8),
    /// False if a hotkey could not be registered (used by another program).
    pub hotkeys_ok: bool,
    /// Set while starting / saving, so the UI can show it immediately.
    pub busy: Option<&'static str>,
}

pub struct Controller {
    pub shared: Arc<Mutex<Shared>>,
    tid: u32,
    handle: Option<JoinHandle<()>>,
}

impl Controller {
    pub fn spawn(repaint: impl Fn() + Send + 'static) -> Self {
        let shared = Arc::new(Mutex::new(Shared {
            hotkeys: (9, 8),
            ..Default::default()
        }));
        let (tx, rx) = mpsc::channel::<u32>();
        let sh = shared.clone();
        let handle = std::thread::Builder::new()
            .name("controller".into())
            .spawn(move || thread_main(sh, repaint, tx))
            .expect("controller thread");
        let tid = rx.recv().unwrap_or(0);
        Self {
            shared,
            tid,
            handle: Some(handle),
        }
    }

    fn post(&self, msg: u32) {
        unsafe {
            let _ = PostThreadMessageW(self.tid, msg, Default::default(), Default::default());
        }
    }

    /// Start or stop recording (same as the record hotkey).
    pub fn toggle(&self) {
        self.post(WM_TOGGLE);
    }

    /// Take a screenshot (same as the screenshot hotkey).
    pub fn screenshot(&self) {
        self.post(WM_SHOT);
    }

    /// Change the global hotkeys (F-key numbers 1..=12, shot 0 = off).
    pub fn set_hotkeys(&self, rec: u8, shot: u8) {
        if let Ok(mut g) = self.shared.lock() {
            if g.hotkeys == (rec, shot) {
                return;
            }
            g.hotkeys = (rec, shot);
        }
        self.post(WM_REHOTKEY);
    }

    /// Stop any recording, finalize the file and end the thread.
    pub fn shutdown(&mut self) {
        if let Some(h) = self.handle.take() {
            self.post(WM_SHUTDOWN);
            let _ = h.join();
        }
    }
}

fn set_msg(shared: &Mutex<Shared>, f: impl FnOnce(&mut Shared)) {
    if let Ok(mut g) = shared.lock() {
        f(&mut g);
    }
}

fn stop_session(shared: &Mutex<Shared>, s: Session, note: Option<String>, beeps: bool) {
    if beeps {
        beep(false);
    }
    let msg = match finish(s) {
        Ok(p) => {
            set_msg(shared, |g| g.saved = Some(p.clone()));
            note.unwrap_or_else(|| "Saved.".into())
        }
        Err(e) => format!("Could not finalize the file: {e} (the fragmented MP4 is still playable)"),
    };
    set_msg(shared, |g| {
        g.rec = None;
        g.message = msg;
    });
}

/// (Re-)register the global hotkeys from `Shared::hotkeys`.
unsafe fn register_hotkeys(shared: &Mutex<Shared>) {
    let _ = UnregisterHotKey(None, HK_REC);
    let _ = UnregisterHotKey(None, HK_SHOT);
    let (rec, shot) = shared.lock().map(|g| g.hotkeys).unwrap_or((9, 8));
    // F1 = 0x70 ... F12 = 0x7B
    let vk = |n: u8| 0x70 + (n.clamp(1, 12) as u32 - 1);
    let mut ok = RegisterHotKey(None, HK_REC, MOD_NOREPEAT, vk(rec)).is_ok();
    if shot != 0 {
        ok &= RegisterHotKey(None, HK_SHOT, MOD_NOREPEAT, vk(shot)).is_ok();
    }
    set_msg(shared, |g| g.hotkeys_ok = ok);
}

fn thread_main(shared: Arc<Mutex<Shared>>, repaint: impl Fn(), tx: mpsc::Sender<u32>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
        let tid = GetCurrentThreadId();
        MAIN_TID.store(tid, Ordering::Relaxed);
        // Create this thread's message queue before anybody posts to it.
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
        let _ = tx.send(tid);

        register_hotkeys(&shared);
        SetTimer(None, 1, 500, None);
        repaint();

        let mut session: Option<Session> = None;
        let mut limit_min = 0u32; // auto-stop of the running session
        let mut beeps = false; // beep setting of the running session

        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            match msg.message {
                m if m == WM_HOTKEY && msg.wParam.0 as i32 == HK_SHOT || m == WM_SHOT => {
                    let cfg = shared.lock().ok().and_then(|g| g.cfg.clone());
                    match cfg {
                        Some(cfg) => screenshot(session.as_ref(), &cfg),
                        None => set_msg(&shared, |g| g.message = "Choose a window to capture first.".into()),
                    }
                    repaint();
                }
                m if m == WM_HOTKEY || m == WM_TOGGLE => {
                    match session.take() {
                        Some(s) => {
                            set_msg(&shared, |g| g.busy = Some("Saving…"));
                            repaint();
                            stop_session(&shared, s, None, beeps);
                        }
                        None => {
                            let cfg = shared.lock().ok().and_then(|g| g.cfg.clone());
                            match cfg {
                                None => set_msg(&shared, |g| g.message = "Choose a window to record first.".into()),
                                Some(cfg) => {
                                    // Starting takes a moment (hardware encoder start-up): show it NOW.
                                    set_msg(&shared, |g| {
                                        g.busy = Some("Starting…");
                                        g.message.clear();
                                    });
                                    repaint();
                                    match start(&cfg, false) {
                                        Ok(s) => {
                                            let info = RecInfo {
                                                stats: s.stats.clone(),
                                                began: s.began,
                                                width: s.width,
                                                height: s.height,
                                                fps: cfg.fps,
                                            };
                                            // Non-fatal notes from start-up (e.g. audio disabled).
                                            let note = take_error().unwrap_or_default();
                                            set_msg(&shared, |g| {
                                                g.rec = Some(info);
                                                g.saved = None;
                                                g.message = note;
                                            });
                                            limit_min = cfg.auto_stop_min;
                                            beeps = cfg.beep;
                                            if beeps {
                                                beep(true);
                                            }
                                            session = Some(s);
                                        }
                                        Err(e) => {
                                            log(&format!("could not start: {e}"));
                                            set_msg(&shared, |g| {
                                                g.message = format!(
                                                    "Could not start: {e}\nClick \"Hardware report\" below and send it together with the log."
                                                )
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }
                    set_msg(&shared, |g| g.busy = None);
                    // Clicks / key presses that arrived while we were busy are stale: drop them,
                    // otherwise a second click would stop the recording right after it started.
                    let mut stale = MSG::default();
                    while PeekMessageW(&mut stale, None, WM_TOGGLE, WM_TOGGLE, PM_REMOVE).as_bool() {}
                    while PeekMessageW(&mut stale, None, WM_HOTKEY, WM_HOTKEY, PM_REMOVE).as_bool() {}
                    repaint();
                }
                m if m == WM_REHOTKEY => {
                    register_hotkeys(&shared);
                    repaint();
                }
                m if m == WM_TIMER || m == WM_STOP_REC => {
                    let dead = session.as_ref().map(|s| s.is_dead()).unwrap_or(false);
                    let expired = limit_min > 0
                        && session
                            .as_ref()
                            .map(|s| s.began.elapsed().as_secs() >= limit_min as u64 * 60)
                            .unwrap_or(false);
                    if dead || expired {
                        let err = take_error();
                        let note = if expired && !dead {
                            format!("Auto-stopped after {limit_min} min.")
                        } else {
                            err.unwrap_or_else(|| "Recording stopped.".into())
                        };
                        if let Some(s) = session.take() {
                            stop_session(&shared, s, Some(note), beeps);
                        }
                        repaint();
                    } else if let Some(e) = take_error() {
                        // Notes from helper threads (screenshot saved, audio trouble, ...).
                        set_msg(&shared, |g| g.message = e);
                        repaint();
                    }
                }
                m if m == WM_SHUTDOWN => break,
                _ => {}
            }
        }
        if let Some(s) = session.take() {
            stop_session(&shared, s, None, false);
        }
        let _ = UnregisterHotKey(None, HK_REC);
        let _ = UnregisterHotKey(None, HK_SHOT);
        let _ = MFShutdown();
    }
}
