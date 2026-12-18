#![cfg_attr(not(test), windows_subsystem = "windows")]
//! The Ark Server Hub desktop program.

fn main() -> eframe::Result {
    if std::env::args_os().skip(1).eq([std::ffi::OsStr::new("--version")]) && stdout_redirected() {
        println!(
            "{} {} ({} {})",
            env!("CARGO_BIN_NAME"),
            env!("CARGO_PKG_VERSION"),
            env!("HUB_GIT_HASH"),
            env!("HUB_BUILD_TARGET")
        );
        return Ok(());
    }
    // The staged updater: no window, no settings, no single copy lock.
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--apply-update")) {
        ark_server_hub::updater::main(std::env::args_os().skip(1).collect());
        return Ok(());
    }
    ark_server_hub::desktop::main()
}

#[cfg(windows)]
fn stdout_redirected() -> bool {
    use std::io::{self, IsTerminal};
    use std::os::windows::io::AsRawHandle;

    let stdout = io::stdout();
    let handle = stdout.as_raw_handle();
    // A GUI process without a console can have no stdout handle at all.
    !handle.is_null() && handle as isize != -1 && !stdout.is_terminal()
}

/// A Linux program always has a usable stdout, so the version is printed wherever it goes.
#[cfg(not(windows))]
fn stdout_redirected() -> bool {
    true
}
