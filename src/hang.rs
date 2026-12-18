//! Evidence for hangs, which Windows records without saying why: slow holds of the shared locks,
//! and a watchdog that notes when the window has been stuck in one frame for 3 seconds.

use crate::engine::lock;
use std::mem::ManuallyDrop;
use std::ops::{Deref, DerefMut};
use std::panic::Location;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

/// A hold longer than this is written to hub.log. Cheap enough to stay on in release builds.
const SLOW_HOLD: Duration = Duration::from_millis(100);
/// A frame taking longer than this is written to hub.log, well before Windows calls it not responding.
const STUCK_FRAME: Duration = Duration::from_secs(3);

static UI_THREAD: OnceLock<ThreadId> = OnceLock::new();
/// When the window's current frame began, in ms since START, or 0 between frames.
static FRAME_SINCE: AtomicU64 = AtomicU64::new(0);
static START: OnceLock<Instant> = OnceLock::new();
/// The lock the window is waiting for, and who holds each lock now: [config, live].
static UI_WAITING: Mutex<Option<(&'static str, &'static Location<'static>)>> = Mutex::new(None);
static HOLDERS: Mutex<Holders> = Mutex::new([None, None]);
/// Slow-hold notes being written now.
static WRITING: AtomicUsize = AtomicUsize::new(0);

fn now_ms() -> u64 {
    START.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

/// A lock guard that notes who holds it, and writes a hold over SLOW_HOLD to the app log.
pub struct Held<'a, T> {
    guard: ManuallyDrop<MutexGuard<'a, T>>,
    slot: usize,
    since: Instant,
    at: &'static Location<'static>,
}

/// Takes one of the shared locks (`slot` 0 is config, 1 is live), marking the window as waiting
/// on it while it does.
pub fn take<'a, T>(mutex: &'a Mutex<T>, slot: usize, at: &'static Location<'static>) -> Held<'a, T> {
    let ui = UI_THREAD.get().is_some_and(|id| *id == thread::current().id());
    if ui {
        *lock(&UI_WAITING) = Some((NAMES[slot], at));
    }
    let guard = lock(mutex);
    if ui {
        *lock(&UI_WAITING) = None;
    }
    let since = Instant::now();
    #[cfg(test)]
    if slot == 0 {
        drawing::HELD.with(|held| held.set(held.get() + 1));
    }
    lock(&HOLDERS)[slot] = Some((at, since));
    Held {
        guard: ManuallyDrop::new(guard),
        slot,
        since,
        at,
    }
}

/// One note per place a minute, with how many others at that place were skipped since.
const SAME_PLACE: Duration = Duration::from_secs(60);
static NOTED: Mutex<Vec<(&'static Location<'static>, Instant, u32)>> = Mutex::new(Vec::new());

/// None when `at` was noted within the last minute (counting this one as skipped), else how many were skipped since the last note.
fn due(at: &'static Location<'static>) -> Option<u32> {
    let mut noted = lock(&NOTED);
    let now = Instant::now();
    if let Some(entry) = noted.iter_mut().find(|(place, ..)| *place == at) {
        if now.duration_since(entry.1) < SAME_PLACE {
            entry.2 = entry.2.saturating_add(1);
            return None;
        }
        entry.1 = now;
        return Some(std::mem::take(&mut entry.2));
    }
    // Few places take these locks, so the list stays short.
    noted.push((at, now, 0));
    Some(0)
}

const NAMES: [&str; 2] = ["settings (config)", "server state (live)"];

impl<T> Deref for Held<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.guard
    }
}

/// Counts every time the settings could have been changed, so a copy of them knows when it is out of date.
static CONFIG_EDITS: AtomicU64 = AtomicU64::new(0);

pub fn config_edits() -> u64 {
    CONFIG_EDITS.load(Ordering::Acquire)
}

impl<T> DerefMut for Held<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        if self.slot == 0 {
            CONFIG_EDITS.fetch_add(1, Ordering::Release);
        }
        &mut self.guard
    }
}

impl<T> Drop for Held<'_, T> {
    fn drop(&mut self) {
        let held = self.since.elapsed();
        #[cfg(test)]
        if self.slot == 0 {
            drawing::HELD.with(|held| held.set(held.get() - 1));
        }
        lock(&HOLDERS)[self.slot] = None;
        // SAFETY: dropped once, here, and never used again.
        unsafe { ManuallyDrop::drop(&mut self.guard) };
        // A few writers at most: when the disk itself is what's slow, more would only pile up.
        if held > SLOW_HOLD && WRITING.fetch_add(1, Ordering::Relaxed) < 4 {
            let Some(skipped) = due(self.at) else {
                WRITING.fetch_sub(1, Ordering::Relaxed);
                return;
            };
            let mut line = format!("The {} lock was held for {} ms at {}", NAMES[self.slot], held.as_millis(), self.at);
            if skipped > 0 {
                line = format!("{line}, and {skipped} more like it since");
            }
            // The log write touches the disk, so it never holds up whoever let go.
            let spawned = thread::Builder::new().spawn(move || {
                crate::engine::write_app_log_as(crate::engine::LogLevel::Debug, "app", &line);
                WRITING.fetch_sub(1, Ordering::Relaxed);
            });
            if spawned.is_err() {
                WRITING.fetch_sub(1, Ordering::Relaxed);
            }
        } else if held > SLOW_HOLD {
            WRITING.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// For tests: whether this thread laid out a settings row while it held the settings.
#[cfg(test)]
pub mod drawing {
    use std::cell::Cell;
    thread_local! {
        pub static HELD: Cell<usize> = const { Cell::new(0) };
        static ROWS: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    }

    pub fn row() {
        let held = usize::from(HELD.with(Cell::get) > 0);
        ROWS.with(|rows| rows.set((rows.get().0 + 1, rows.get().1 + held)));
    }

    /// The rows drawn since the last call, and how many of them were drawn while the settings were held.
    pub fn rows() -> (usize, usize) {
        ROWS.with(Cell::take)
    }
}

/// Called on the window's thread before it first draws; starts the watchdog.
pub fn watch_window() {
    if UI_THREAD.set(thread::current().id()).is_err() {
        return;
    }
    thread::spawn(|| {
        let mut reported = false;
        loop {
            thread::sleep(Duration::from_secs(1));
            let began = FRAME_SINCE.load(Ordering::Relaxed);
            let stuck = began != 0 && now_ms().saturating_sub(began) >= STUCK_FRAME.as_millis() as u64;
            if stuck && !reported {
                reported = true;
                let (waiting, holders) = (*lock(&UI_WAITING), *lock(&HOLDERS));
                crate::engine::write_app_log_as(
                    crate::engine::LogLevel::Warning,
                    "app",
                    &stuck_text(now_ms().saturating_sub(began), waiting, holders),
                );
            } else if !stuck && reported {
                reported = false;
                crate::engine::write_app_log("app", "The window is drawing again");
            }
        }
    });
}

type Holders = [Option<(&'static Location<'static>, Instant)>; 2];

fn stuck_text(ms: u64, waiting: Option<(&str, &Location)>, holders: Holders) -> String {
    let waiting = match waiting {
        Some((name, at)) => format!("waiting for the {name} lock (taken at {at})"),
        None => "not waiting on a shared lock".to_string(),
    };
    let holders: Vec<String> = holders
        .iter()
        .zip(NAMES)
        .filter_map(|(holder, name)| holder.map(|(at, since)| format!("{name} held for {} ms at {at}", since.elapsed().as_millis())))
        .collect();
    let holders = if holders.is_empty() {
        "no shared lock held".to_string()
    } else {
        holders.join("; ")
    };
    format!("The window has been stuck in one frame for {} s, {waiting}; {holders}", ms / 1000)
}

/// Who holds the shared locks now, for a watchdog to write down before systemd ends a stuck daemon.
#[cfg(all(target_os = "linux", any(feature = "headless", test)))]
pub(crate) fn holders() -> String {
    let holders: Vec<String> = lock(&HOLDERS)
        .iter()
        .zip(NAMES)
        .filter_map(|(holder, name)| holder.map(|(at, since)| format!("{name} held for {} ms at {at}", since.elapsed().as_millis())))
        .collect();
    if holders.is_empty() {
        "no shared lock held".to_string()
    } else {
        holders.join("; ")
    }
}

/// Marks the start and end of the window's work on a frame.
pub fn frame(busy: bool) {
    FRAME_SINCE.store(if busy { now_ms() } else { 0 }, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stuck_window_names_the_lock_it_waits_for_and_its_holder() {
        let text = stuck_text(
            4000,
            Some((NAMES[1], Location::caller())),
            [None, Some((Location::caller(), Instant::now()))],
        );
        assert!(text.contains("stuck in one frame for 4 s"), "{text}");
        assert!(text.contains("waiting for the server state (live) lock"), "{text}");
        assert!(text.contains("server state (live) held for"), "{text}");
    }
}
