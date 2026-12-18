//! Hearing that the desktop session ends comes with the Linux desktop (spec PR 6b, logind's
//! PrepareForShutdown). Until then nothing listens, which the caller reports.
#[path = "shared.rs"]
mod shared;
pub use shared::*;

/// None: nothing listens on Linux yet.
pub fn watch(_steps: Steps, _hold: std::time::Duration) -> Option<isize> {
    None
}
