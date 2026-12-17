//! Enumerate capturable top-level windows (for the "Window" capture mode).

use std::ffi::c_void;

use windows::core::{BOOL, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::*;

#[derive(Clone, Debug, PartialEq)]
pub struct WinInfo {
    /// Raw HWND value.
    pub hwnd: isize,
    pub title: String,
    pub exe: String,
}

impl WinInfo {
    pub fn label(&self) -> String {
        let mut t: String = self.title.chars().take(60).collect();
        if self.title.chars().count() > 60 {
            t.push('…');
        }
        if self.exe.is_empty() {
            t
        } else {
            format!("{t}  —  {}", self.exe)
        }
    }
}

unsafe fn exe_name(hwnd: HWND) -> String {
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid == 0 {
        return String::new();
    }
    let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
        return String::new();
    };
    let mut buf = [0u16; 520];
    let mut len = buf.len() as u32;
    let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
    let _ = CloseHandle(h);
    if !ok {
        return String::new();
    }
    let full = String::from_utf16_lossy(&buf[..len as usize]);
    full.rsplit(['\\', '/']).next().unwrap_or("").to_string()
}

unsafe extern "system" fn enum_cb(hwnd: HWND, lp: LPARAM) -> BOOL {
    let out = &mut *(lp.0 as *mut Vec<WinInfo>);

    if !IsWindowVisible(hwnd).as_bool() {
        return BOOL(1);
    }
    // Skip our own windows.
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid == std::process::id() {
        return BOOL(1);
    }
    // Tool windows, owned popups and cloaked (virtual-desktop / UWP background) windows.
    let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
    if ex & WS_EX_TOOLWINDOW.0 != 0 {
        return BOOL(1);
    }
    if GetWindow(hwnd, GW_OWNER).map(|h| !h.0.is_null()).unwrap_or(false) {
        return BOOL(1);
    }
    let mut cloaked = 0u32;
    let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut c_void, 4);
    if cloaked != 0 {
        return BOOL(1);
    }
    let mut r = RECT::default();
    let _ = GetWindowRect(hwnd, &mut r);
    if (r.right - r.left) < 80 || (r.bottom - r.top) < 60 {
        // minimized windows report a tiny rect; keep them out of the list
        if !IsIconic(hwnd).as_bool() {
            return BOOL(1);
        }
    }

    let len = GetWindowTextLengthW(hwnd);
    if len <= 0 {
        return BOOL(1);
    }
    let mut buf = vec![0u16; len as usize + 1];
    let n = GetWindowTextW(hwnd, &mut buf);
    let title = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
    if title.trim().is_empty() || title == "Program Manager" {
        return BOOL(1);
    }
    out.push(WinInfo {
        hwnd: hwnd.0 as isize,
        title,
        exe: exe_name(hwnd),
    });
    BOOL(1)
}

pub fn enumerate() -> Vec<WinInfo> {
    let mut v: Vec<WinInfo> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(&mut v as *mut Vec<WinInfo> as isize));
    }
    v.sort_by_key(|w| w.title.to_lowercase());
    v
}

/// Case-insensitive substring match on the window title (for `--window "Silksong"`).
pub fn find_by_title(needle: &str) -> Option<WinInfo> {
    let n = needle.to_lowercase();
    enumerate().into_iter().find(|w| w.title.to_lowercase().contains(&n))
}
