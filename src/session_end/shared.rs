//! What the desktop asks to be done when the session ends, on any system.
use std::sync::Arc;
use std::time::Duration;

/// Longest the end of the session is held for the saves, from when Windows first asked.
pub const HOLD: Duration = Duration::from_secs(15);

/// What is done when the session ends.
#[cfg_attr(not(windows), allow(dead_code))]
pub struct Steps {
    /// Windows asked. At once, before `prepare` has a thread, so `cancelled` always comes after it.
    pub asked: Box<dyn Fn() + Send>,
    /// Begun on a thread of its own when Windows asks, as the app may be ended soon after.
    pub prepare: Arc<dyn Fn() + Send + Sync>,
    /// The session goes on after all.
    pub cancelled: Box<dyn Fn() + Send>,
    /// A setup program asked for the app to be closed, and was refused.
    pub refused: Box<dyn Fn() + Send>,
    /// Whether the session is ending now, whatever a message says of it.
    pub shutting_down: Box<dyn Fn() -> bool + Send>,
    /// It ends now. Told whether `prepare` had finished.
    pub end: Box<dyn Fn(bool) + Send>,
}
