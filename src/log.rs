//! Tiny append-only log at %APPDATA%\flashrec\flashrec.log (for bug reports).

use std::io::Write;
use std::path::PathBuf;

use windows::core::{w, PCWSTR};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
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
    log(&format!(
        "---- flashrec {} started on {} ----",
        env!("CARGO_PKG_VERSION"),
        os_description()
    ));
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

fn reg_string(name: PCWSTR) -> Option<String> {
    let mut buf = [0u16; 256];
    let mut size = (buf.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion"),
            name,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
            Some(&mut size),
        )
    };
    if r.is_err() {
        return None;
    }
    let len = (size as usize / 2).saturating_sub(1).min(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// e.g. "Windows 11 Pro 23H2 (build 22631)".
pub fn os_description() -> String {
    let name = reg_string(w!("ProductName")).unwrap_or_else(|| "Windows".into());
    let build = reg_string(w!("CurrentBuildNumber")).unwrap_or_default();
    let ver = reg_string(w!("DisplayVersion")).unwrap_or_default();
    // Windows 11 still reports "Windows 10" as its product name.
    let name = if build.parse::<u32>().unwrap_or(0) >= 22000 {
        name.replace("Windows 10", "Windows 11")
    } else {
        name
    };
    format!("{name} {ver} (build {build})").replace("  ", " ")
}
