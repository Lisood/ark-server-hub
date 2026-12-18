//! Mesa is fetched only for Windows, which may otherwise draw the window on the CPU with WARP. Linux
//! draws with its own OpenGL driver (Mesa from the distribution included), so nothing is fetched and
//! the screens never offer it.
#[path = "shared.rs"]
mod shared;
pub use shared::*;

pub fn state() -> Fetch {
    Fetch::Idle
}

/// The screens offer this only where Windows draws in software, which never happens here.
pub fn fetch_in_background(_changed: fn()) {
    crate::engine::write_app_log("app", "Mesa is only downloaded on Windows; Linux uses the system's own OpenGL.");
}
