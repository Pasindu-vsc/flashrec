//! flashrec - an ultra-light, GPU-only game recorder for Windows.
//!
//! Two programs share this library:
//! * `flashrec.exe`     - the settings window (GUI subsystem)
//! * `flashrec-cli.exe` - the command-line recorder (console subsystem)

pub mod audio;
pub mod capture;
pub mod cli;
pub mod ctl;
pub mod diag;
pub mod encoder;
pub mod log;
pub mod sched;
pub mod session;
pub mod settings;
pub mod shot;
pub mod ui;
pub mod util;
pub mod winlist;
