//! flashrec - an ultra-light, GPU-only game recorder for Windows.
//!
//! No arguments  -> small native GUI.
//! Any argument  -> command-line mode (attaches to the parent console).

#![windows_subsystem = "windows"]

mod audio;
mod capture;
mod cli;
mod ctl;
mod encoder;
mod log;
mod session;
mod settings;
mod shot;
mod ui;
mod util;
mod winlist;

use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};

fn main() {
    log::init();
    let result = if std::env::args().len() > 1 {
        unsafe {
            // We are a GUI-subsystem exe; re-attach so console output is visible.
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
        cli::run()
    } else {
        ui::run()
    };
    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}
