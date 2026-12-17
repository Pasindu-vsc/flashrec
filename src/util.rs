//! Small helpers: error type, QPC clock, unit conversion.

use windows::Win32::System::Diagnostics::Debug::Beep;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::SystemInformation::GetLocalTime;

pub type Res<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Media Foundation uses 100 ns units.
pub const HNS_PER_SEC: i64 = 10_000_000;

pub fn qpc_freq() -> i64 {
    let mut f = 0i64;
    unsafe {
        let _ = QueryPerformanceFrequency(&mut f);
    }
    f.max(1)
}

pub fn qpc_now() -> i64 {
    let mut c = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut c);
    }
    c
}

/// Convert raw QPC ticks to 100 ns units (no overflow, no drift).
pub fn qpc_to_hns(ticks: i64, freq: i64) -> i64 {
    ((ticks as i128) * HNS_PER_SEC as i128 / freq as i128) as i64
}

/// One shared start point for audio and video so they stay in sync.
#[derive(Clone, Copy)]
pub struct Clock {
    pub freq: i64,
    pub t0_qpc: i64,
}

impl Clock {
    pub fn start() -> Self {
        Self {
            freq: qpc_freq(),
            t0_qpc: qpc_now(),
        }
    }
    /// Time since start in 100 ns units (may be slightly negative for old frames).
    pub fn since_start_hns(&self, qpc: i64) -> i64 {
        qpc_to_hns(qpc - self.t0_qpc, self.freq)
    }
    pub fn now_hns(&self) -> i64 {
        self.since_start_hns(qpc_now())
    }
    /// WASAPI reports positions already in 100 ns QPC units.
    pub fn t0_hns(&self) -> i64 {
        qpc_to_hns(self.t0_qpc, self.freq)
    }
}

/// `dir\\prefix_YYYYMMDD_HHMMSS.ext`
pub fn stamped_path(dir: &str, prefix: &str, ext: &str) -> String {
    let t = unsafe { GetLocalTime() };
    format!(
        "{}\\{}_{:04}{:02}{:02}_{:02}{:02}{:02}.{}",
        dir.trim_end_matches(['\\', '/']),
        prefix,
        t.wYear,
        t.wMonth,
        t.wDay,
        t.wHour,
        t.wMinute,
        t.wSecond,
        ext
    )
}

/// Turn a window title into something safe for a file name.
pub fn sanitize_name(s: &str) -> String {
    let t: String = s
        .chars()
        .filter_map(|c| match c {
            c if c.is_alphanumeric() => Some(c),
            ' ' | '-' | '_' => Some('_'),
            _ => None,
        })
        .take(40)
        .collect();
    let t = t.trim_matches('_').to_string();
    if t.is_empty() {
        "flashrec".into()
    } else {
        t
    }
}

/// Output size for an optional height limit: keeps the aspect ratio, never upscales,
/// and rounds both sides down to even numbers (NV12 requirement).
pub fn scaled_size(w: u32, h: u32, max_height: Option<u32>) -> (u32, u32) {
    let h2 = match max_height {
        Some(m) if m > 0 && m < h => m,
        _ => h,
    };
    let w2 = (w as u64 * h2 as u64 / h.max(1) as u64) as u32;
    ((w2 & !1).max(2), (h2 & !1).max(2))
}

/// Short, non-blocking audible feedback (useful when the game has focus).
pub fn beep(high: bool) {
    std::thread::spawn(move || unsafe {
        let _ = Beep(if high { 1100 } else { 600 }, 110);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaling_keeps_aspect_and_never_upscales() {
        assert_eq!(scaled_size(1920, 1080, None), (1920, 1080));
        assert_eq!(scaled_size(2560, 1440, Some(1080)), (1920, 1080));
        assert_eq!(scaled_size(1920, 1080, Some(720)), (1280, 720));
        assert_eq!(scaled_size(1280, 720, Some(1080)), (1280, 720));
        assert_eq!(scaled_size(1921, 1081, None), (1920, 1080));
    }

    #[test]
    fn names_are_filesystem_safe() {
        assert_eq!(sanitize_name("Hollow Knight: Silksong"), "Hollow_Knight_Silksong");
        assert_eq!(sanitize_name("///"), "flashrec");
        assert!(sanitize_name(&"a".repeat(100)).len() <= 40);
    }
}
