//! flashrec.exe - the settings window. (The command-line version is `flashrec-cli.exe`.)

#![windows_subsystem = "windows"]

use windows::core::{w, HSTRING};
use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};

fn main() {
    flashrec::log::init();
    if let Err(e) = flashrec::ui::run() {
        flashrec::log::log(&format!("fatal: {e}"));
        // A windowed program has no console, so tell the user in a dialog.
        let text = format!(
            "flashrec could not open its window:\n\n{e}\n\nTry flashrec-cli.exe (command line) instead.\nDetails are in %APPDATA%\\flashrec\\flashrec.log"
        );
        unsafe {
            MessageBoxW(None, &HSTRING::from(text), w!("flashrec"), MB_OK | MB_ICONERROR);
        }
        std::process::exit(1);
    }
}
