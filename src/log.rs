//! Tiny append-only log at %APPDATA%\flashrec\flashrec.log (for bug reports).

use std::io::Write;
use std::path::PathBuf;

use windows::Win32::System::SystemInformation::GetLocalTime;

pub fn path() -> Option<PathBuf> {
    Some(
        PathBuf::from(std::env::var("APPDATA").ok()?)
            .join("flashrec")
            .join("flashrec.log"),
    )
}

/// Call once at startup: keeps the file small and records crashes.
pub fn init() {
    if let Some(p) = path() {
        if std::fs::metadata(&p).map(|m| m.len() > 512 * 1024).unwrap_or(false) {
            let _ = std::fs::remove_file(&p);
        }
    }
    std::panic::set_hook(Box::new(|info| log(&format!("PANIC: {info}"))));
    log(&format!("---- flashrec {} started ----", env!("CARGO_PKG_VERSION")));
}

pub fn log(msg: &str) {
    let Some(p) = path() else { return };
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let t = unsafe { GetLocalTime() };
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
        let _ = writeln!(f, "[{:02}:{:02}:{:02}] {}", t.wHour, t.wMinute, t.wSecond, msg);
    }
}
