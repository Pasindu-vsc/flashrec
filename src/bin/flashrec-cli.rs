//! flashrec-cli.exe - command-line recorder (a normal console program: output is shown,
//! the shell waits for it, Ctrl+C stops and saves).

fn main() {
    flashrec::log::init();
    if let Err(e) = flashrec::cli::run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}
