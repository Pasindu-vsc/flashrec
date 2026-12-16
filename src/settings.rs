//! Tiny key=value settings file in %APPDATA%\flashrec\settings.ini (no extra dependencies).

use std::path::PathBuf;

#[derive(Clone, PartialEq, Debug)]
pub struct Settings {
    /// 0 = follow system, 1 = light, 2 = dark
    pub theme: u8,
    /// false = display capture, true = window capture
    pub window_mode: bool,
    pub monitor: usize,
    pub window_title: String,
    pub fps: u32,
    pub bitrate_mbps: u32,
    pub audio: bool,
    pub cfr: bool,
    pub hevc: bool,
    pub folder: String,
    /// 0 = native, 1 = max 1080p, 2 = max 720p, 3 = max 480p
    pub scale: u8,
    /// F-key number (1..=12) that starts / stops recording.
    pub hotkey_rec: u8,
    /// F-key number for screenshots, 0 = off.
    pub hotkey_shot: u8,
    pub beep: bool,
    /// Minimise this window when a recording starts.
    pub minimize: bool,
    /// 0 = never
    pub auto_stop_min: u32,
}

fn default_folder() -> String {
    if let Ok(p) = std::env::var("USERPROFILE") {
        let v = format!("{p}\\Videos");
        if std::path::Path::new(&v).is_dir() {
            return v;
        }
        return p;
    }
    ".".into()
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: 0,
            window_mode: false,
            monitor: 0,
            window_title: String::new(),
            fps: 60,
            bitrate_mbps: 25,
            audio: true,
            cfr: false,
            hevc: false,
            folder: default_folder(),
            scale: 0,
            hotkey_rec: 9,
            hotkey_shot: 8,
            beep: true,
            minimize: true,
            auto_stop_min: 0,
        }
    }
}

fn path() -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var("APPDATA").ok()?).join("flashrec");
    Some(dir.join("settings.ini"))
}

impl Settings {
    pub fn max_height(&self) -> Option<u32> {
        match self.scale {
            1 => Some(1080),
            2 => Some(720),
            3 => Some(480),
            _ => None,
        }
    }

    pub fn load() -> Self {
        match path().and_then(|p| std::fs::read_to_string(p).ok()) {
            Some(text) => Self::parse(&text),
            None => Self::default(),
        }
    }

    pub fn parse(text: &str) -> Self {
        let mut s = Self::default();
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let (k, v) = (k.trim(), v.trim());
            let b = |v: &str| v == "1" || v.eq_ignore_ascii_case("true");
            match k {
                "theme" => s.theme = v.parse().unwrap_or(0).min(2),
                "window_mode" => s.window_mode = b(v),
                "monitor" => s.monitor = v.parse().unwrap_or(0),
                "window_title" => s.window_title = v.to_string(),
                "fps" => s.fps = v.parse().unwrap_or(60).clamp(1, 480),
                "bitrate_mbps" => s.bitrate_mbps = v.parse().unwrap_or(25).clamp(1, 500),
                "audio" => s.audio = b(v),
                "cfr" => s.cfr = b(v),
                "hevc" => s.hevc = b(v),
                "folder" if !v.is_empty() => s.folder = v.to_string(),
                "scale" => s.scale = v.parse().unwrap_or(0).min(3),
                "hotkey_rec" => s.hotkey_rec = v.parse().unwrap_or(9).clamp(1, 12),
                "hotkey_shot" => s.hotkey_shot = v.parse().unwrap_or(8).min(12),
                "beep" => s.beep = b(v),
                "minimize" => s.minimize = b(v),
                "auto_stop_min" => s.auto_stop_min = v.parse().unwrap_or(0).min(24 * 60),
                _ => {}
            }
        }
        if s.hotkey_shot == s.hotkey_rec {
            s.hotkey_shot = 0; // the same key cannot do both
        }
        s
    }

    pub fn serialize(&self) -> String {
        let t = |b: bool| if b { 1 } else { 0 };
        format!(
            "theme={}\nwindow_mode={}\nmonitor={}\nwindow_title={}\nfps={}\nbitrate_mbps={}\naudio={}\ncfr={}\nhevc={}\nfolder={}\nscale={}\nhotkey_rec={}\nhotkey_shot={}\nbeep={}\nminimize={}\nauto_stop_min={}\n",
            self.theme,
            t(self.window_mode),
            self.monitor,
            self.window_title.replace('\n', " "),
            self.fps,
            self.bitrate_mbps,
            t(self.audio),
            t(self.cfr),
            t(self.hevc),
            self.folder.replace('\n', " "),
            self.scale,
            self.hotkey_rec,
            self.hotkey_shot,
            t(self.beep),
            t(self.minimize),
            self.auto_stop_min,
        )
    }

    pub fn save(&self) {
        let Some(p) = path() else { return };
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(p, self.serialize());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let s = Settings {
            theme: 2,
            window_mode: true,
            fps: 120,
            scale: 2,
            hotkey_shot: 0,
            auto_stop_min: 30,
            ..Settings::default()
        };
        assert_eq!(Settings::parse(&s.serialize()), s);
    }

    #[test]
    fn garbage_is_ignored_and_values_are_clamped() {
        let s = Settings::parse("fps=99999\nhotkey_rec=77\nnonsense\nscale=9\n");
        assert_eq!(s.fps, 480);
        assert_eq!(s.hotkey_rec, 12);
        assert_eq!(s.scale, 3);
    }
}
