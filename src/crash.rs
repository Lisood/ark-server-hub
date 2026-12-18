//! What happens after a bug: nothing waits while a panic is still holding the engine's locks, a window
//! that broke comes back by itself.
use crate::engine::{self, Engine, LogLevel};
use crate::host_runtime::within;
pub(crate) use crate::notices::DISK_THREAD;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicIsize, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// A copy opened after a break that breaks again this soon isn't opened another time.
const AGAIN: Duration = Duration::from_secs(5 * 60);
/// However long each one ran, the app opens itself again at most this often in an hour.
const MOST_AN_HOUR: usize = 3;
/// How long the window stays away for work that reopening would cut short.
const WORK_WAIT: Duration = Duration::from_secs(10 * 60);
/// How much longer for a restart or an update part way, whose server nothing else would bring back.
const CHAIN_WAIT: Duration = Duration::from_secs(4 * 60 * 60);
/// How long the last save may take before the app goes on without it, as a dead share answers no sooner.
const SAVE_WAIT: Duration = Duration::from_secs(5);
/// The lock held while a copy whose window broke finishes what is under way, so a second one can say so.
pub const REOPENING: &str = "Local\\ArkServerHubReopening";
static ENGINE: OnceLock<Arc<Engine>> = OnceLock::new();
static WINDOW: AtomicIsize = AtomicIsize::new(0);
/// Whether the window was on the desktop as it broke. None of both until it is known, which it isn't while opening.
static SEEN: AtomicU8 = AtomicU8::new(UNKNOWN);
const UNKNOWN: u8 = 0;
const HIDDEN: u8 = 1;
const SHOWN: u8 = 2;

/// The engine to wait for, should the window break, and the window itself.
pub fn watch(engine: &Arc<Engine>, window: Option<isize>) {
    let _ = ENGINE.set(engine.clone());
    WINDOW.store(window.unwrap_or(0), Ordering::Relaxed);
}

/// Whether the window is on the desktop, hidden or not by whoever. False before there is one.
pub fn window_shown() -> bool {
    let window = WINDOW.load(Ordering::Relaxed);
    window != 0 && crate::process::window_visible(window)
}

/// Whether the window is there but hidden, by Run in the background or a --background start. winit on Windows
/// doesn't say so.
pub fn window_hidden() -> bool {
    let window = WINDOW.load(Ordering::Relaxed);
    window != 0 && !crate::process::window_visible(window)
}

/// Records window visibility before the panic unwinds.
pub fn noted(on_window: bool, _thread: &str) {
    if on_window {
        // While it still exists: one hidden on purpose comes back hidden.
        let window = WINDOW.load(Ordering::Relaxed);
        if window != 0 {
            SEEN.store(
                if crate::process::window_visible(window) { SHOWN } else { HIDDEN },
                Ordering::Relaxed,
            );
        }
    }
}

/// Waits until `busy` is over, or `limit`.
fn wait_while(busy: impl Fn() -> bool, limit: Duration) {
    let until = Instant::now() + limit;
    while busy() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// When the app opened itself again within the last hour, in seconds since 1970, as `record` has it.
fn reopened_lately(record: &Path, now: u64) -> Vec<u64> {
    let text = std::fs::read_to_string(record).unwrap_or_default();
    // A time ahead of the clock, as after it is set back, counts too.
    text.split_whitespace()
        .filter_map(|at| at.parse().ok())
        .filter(|at| now.saturating_sub(*at) < 3600)
        .collect()
}

/// Whether this copy may open another, counted in `record`, which outlives both. One that can't be counted isn't.
fn may_reopen(record: &Path, opened_for_break: bool, ran_for: Duration, again: Duration) -> bool {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let mut lately = reopened_lately(record, now);
    if (opened_for_break && ran_for < again) || lately.len() >= MOST_AN_HOUR {
        return false;
    }
    lately.push(now);
    let text: Vec<String> = lately.iter().map(u64::to_string).collect();
    record.parent().is_some_and(|dir| std::fs::create_dir_all(dir).is_ok())
        && crate::config::atomic_write(record, text.join(" ").as_bytes()).is_ok()
}

/// How this copy was started, and what a broken window comes to. `main` runs the window by it.
pub struct Window<'a> {
    /// Opened by a copy whose window broke.
    pub opened_for_break: bool,
    /// Started hidden.
    pub background: bool,
    /// Counts the reopenings of the last hour.
    pub record: PathBuf,
    /// Opens a new copy, hidden or not. False when it couldn't.
    pub reopen: &'a dyn Fn(bool) -> bool,
    /// Tells the person, and waits for them.
    pub tell: &'a dyn Fn(&str),
    again: Duration,
    work_wait: Duration,
    chain_wait: Duration,
    engine: Option<Arc<Engine>>,
    /// Only shows what a Hub service does, as the Linux desktop does: nothing is under way in this
    /// copy, so a broken window opens again at once, at most MOST_AN_HOUR times an hour.
    client: bool,
}

impl<'a> Window<'a> {
    pub fn new(
        opened_for_break: bool,
        background: bool,
        record: PathBuf,
        reopen: &'a dyn Fn(bool) -> bool,
        tell: &'a dyn Fn(&str),
    ) -> Self {
        Self {
            opened_for_break,
            background,
            record,
            reopen,
            tell,
            again: AGAIN,
            work_wait: WORK_WAIT,
            chain_wait: CHAIN_WAIT,
            engine: None,
            client: false,
        }
    }

    /// As a pure client of a Hub service: no wait for work and no rule against a copy that breaks
    /// soon after it opened, only the hour's limit.
    #[cfg(any(target_os = "linux", test))]
    pub fn client(self) -> Self {
        Self {
            client: true,
            again: Duration::ZERO,
            ..self
        }
    }

    /// Runs the window. A panic in it is caught once it has unwound and so let go of every lock, and is settled
    /// here: None is then the end of this copy.
    pub fn run<T>(&self, window: impl FnOnce() -> T) -> Option<T> {
        let began = Instant::now();
        self.run_timed(window, || began.elapsed())
    }

    fn run_timed<T>(&self, window: impl FnOnce() -> T, elapsed: impl FnOnce() -> Duration) -> Option<T> {
        match std::panic::catch_unwind(AssertUnwindSafe(window)) {
            Ok(ended) => Some(ended),
            Err(_) => {
                // Before any of the waiting below, which is no part of how long it ran.
                let ran_for = elapsed();
                self.broke(self.engine.as_ref().or_else(|| ENGINE.get()), ran_for);
                None
            }
        }
    }

    /// The engine's threads carry on meanwhile, so schedules, crash recovery and alerts do too, and a new copy
    /// takes over once nothing would be cut short.
    fn broke(&self, engine: Option<&Arc<Engine>>, ran_for: Duration) {
        crate::hang::frame(false);
        if let Some(engine) = engine {
            let saver = engine.clone();
            let saved = within(SAVE_WAIT, move || {
                saver.save();
                let _ = saver.save_notices();
            });
            if !saved {
                engine::write_app_log("app", "The settings couldn't be saved in time after the window stopped working.");
            }
        }
        // Settled first, so a copy that won't be opened again cuts nothing short.
        if may_reopen(&self.record, self.opened_for_break, ran_for, self.again) {
            let _held = crate::process::hold_lock(REOPENING);
            if self.client {
                engine::write_app_log_as(
                    LogLevel::Error,
                    "app",
                    "The window stopped working, so it opens again at once. The Hub service carries on with the servers meanwhile.",
                );
            } else {
                engine::write_app_log_as(LogLevel::Error, "app", &format!("The window stopped working, so the app is closing to open again by itself, once what is under way is done (after {} minutes at most, or {} more hours for a restart or an update part way).", self.work_wait.as_secs() / 60, self.chain_wait.as_secs() / 3600));
            }
            if let Some(engine) = engine.filter(|_| !self.client) {
                wait_while(|| engine.close_cuts_short(), self.work_wait);
                wait_while(|| engine.restart_under_way(), self.chain_wait);
                let _ = engine.save_notices();
            }
            // One started hidden and brought up since comes back as it was.
            let hidden = match SEEN.load(Ordering::Relaxed) {
                HIDDEN => true,
                SHOWN => false,
                _ => self.background,
            };
            if (self.reopen)(hidden) {
                return;
            }
        }
        if self.client {
            engine::write_app_log_as(
                LogLevel::Error,
                "app",
                "The window stopped working and isn't opened again by itself.",
            );
            engine::flush_app_log();
            (self.tell)("Ark Server Hub's window ran into a problem and closed. The Hub service carries on with the servers, and opening the app again shows them. The details are in the app log, hub.log.");
            return;
        }
        engine::write_app_log_as(
            LogLevel::Error,
            "app",
            "The window stopped working and isn't opened again by itself. Servers are looked after until its message is closed.",
        );
        engine::flush_app_log();
        (self.tell)("Ark Server Hub ran into a problem and has to close. Servers that are running stay running, and they are looked after until you close this message. Opening the app again picks them up. The details are in the app log, hub.log.");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::State;
    use std::cell::RefCell;

    fn own_record(name: &str) -> PathBuf {
        let record = std::env::temp_dir()
            .join(format!("hub-crash-{name}-{}", std::process::id()))
            .join("reopened.txt");
        let _ = std::fs::remove_file(&record);
        record
    }

    fn engine(state: State) -> Arc<Engine> {
        let engine = Engine::new(
            crate::config::Config {
                servers: vec![crate::config::Server::default()],
                no_save: true,
                ..Default::default()
            },
            false,
        );
        engine.live()[0].state = state;
        engine
    }

    /// Opens the window as `main` does, breaks it `copies` times over, and says how many copies were opened and
    /// how many messages shown. Each copy is started the way the one before it opened it.
    fn breaks(record: &Path, engine: &Arc<Engine>, copies: usize, again: Duration, work_wait: Duration) -> (usize, usize) {
        let (opened, told) = (RefCell::new(0), RefCell::new(0));
        let reopen = |_: bool| {
            *opened.borrow_mut() += 1;
            true
        };
        let tell = |_: &str| *told.borrow_mut() += 1;
        for copy in 0..copies {
            let before = *opened.borrow();
            let window = Window {
                again,
                work_wait,
                engine: Some(engine.clone()),
                ..Window::new(copy > 0, false, record.to_path_buf(), &reopen, &tell)
            };
            let held = engine.clone();
            let ended = window.run_timed(
                || -> () {
                    let _settings = held.config();
                    let _live = held.live();
                    panic!("a page broke");
                },
                || Duration::ZERO,
            );
            assert_eq!(ended, None);
            if *opened.borrow() == before {
                break;
            }
        }
        (opened.into_inner(), told.into_inner())
    }

    #[test]
    fn a_window_that_breaks_at_once_is_opened_again_only_once() {
        // With work under way each time, waiting for it is longer than the break counts as "at once".
        let record = own_record("atonce");
        let busy = engine(State::Starting);
        assert_eq!(
            breaks(&record, &busy, 6, Duration::from_millis(200), Duration::from_millis(500)),
            (1, 1),
            "the wait for work isn't time the window ran"
        );
        assert_eq!(
            busy.live().len(),
            1,
            "and the engine is free for whoever looks after the servers meanwhile"
        );
    }

    #[test]
    fn however_long_each_ran_the_hour_is_bounded_across_copies() {
        let record = own_record("hour");
        let idle = engine(State::Stopped);
        // Each ran long enough to be another matter.
        assert_eq!(breaks(&record, &idle, 10, Duration::ZERO, Duration::ZERO), (MOST_AN_HOUR, 1));
        // An hour later it may again. The record is all that is left of those copies.
        let old = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() - 3700;
        std::fs::write(&record, format!("{old} {old} {old} {old}")).unwrap();
        assert_eq!(breaks(&record, &idle, 1, Duration::ZERO, Duration::ZERO), (1, 0));
        // What can't be counted isn't done: a folder stands where the record goes.
        let record = own_record("stuck");
        std::fs::create_dir_all(&record).unwrap();
        assert_eq!(breaks(&record, &idle, 1, Duration::ZERO, Duration::ZERO), (0, 1));
        std::fs::remove_dir_all(record).unwrap();
    }

    #[test]
    fn a_client_window_opens_again_at_once_and_at_most_three_times_an_hour() {
        let record = own_record("client");
        // Work under way in this copy's engine is the service's to finish, so nothing waits for it.
        let busy = engine(State::Starting);
        let (opened, told) = (RefCell::new(0), RefCell::new(Vec::new()));
        let reopen = |_: bool| {
            *opened.borrow_mut() += 1;
            true
        };
        let tell = |text: &str| told.borrow_mut().push(text.to_string());
        let began = Instant::now();
        for copy in 0..6 {
            let window = Window {
                work_wait: Duration::from_secs(60),
                chain_wait: Duration::from_secs(60),
                engine: Some(busy.clone()),
                ..Window::new(copy > 0, false, record.clone(), &reopen, &tell).client()
            };
            // Each broke the moment it opened.
            assert_eq!(window.run_timed(|| -> () { panic!("a page broke") }, || Duration::ZERO), None);
        }
        assert!(began.elapsed() < Duration::from_secs(30), "it waited for the engine's work");
        assert_eq!(*opened.borrow(), MOST_AN_HOUR, "at once each time, and three times in the hour");
        let told = told.into_inner();
        assert_eq!(told.len(), 6 - MOST_AN_HOUR);
        assert!(told
            .iter()
            .all(|text| text.contains("Hub service") && !text.contains("until you close this message")));
    }

    #[cfg(windows)]
    #[test]
    fn run_settles_a_broken_window_after_its_locks_are_free() {
        let record = own_record("run");
        let engine = engine(State::Stopped);
        let held = engine.clone();
        let free = RefCell::new(None);
        let reopen = |hidden: bool| {
            let other = engine.clone();
            *free.borrow_mut() = Some((
                hidden,
                within(Duration::from_secs(5), move || {
                    assert_eq!(other.config().servers.len(), other.live().len())
                }),
            ));
            true
        };
        let shown = |_: &str| panic!("it was opened again, so nobody is told");
        let window = Window {
            engine: Some(engine.clone()),
            ..Window::new(false, true, record, &reopen, &shown)
        };
        let ended = window.run(|| -> () {
            let _settings = held.config();
            let _live = held.live();
            panic!("a page broke")
        });
        assert_eq!(ended, None);
        assert_eq!(
            *free.borrow(),
            Some((true, true)),
            "a copy started hidden comes back hidden, with both locks free by then"
        );
        // Its own state decides once it is known: the desktop stands in for a window brought up since.
        #[link(name = "user32")]
        extern "system" {
            fn GetDesktopWindow() -> *mut std::ffi::c_void;
        }
        // SAFETY: takes nothing and gives a handle that is only compared and asked about.
        WINDOW.store(unsafe { GetDesktopWindow() } as isize, Ordering::Relaxed);
        let broken = || -> () {
            noted(true, "u1 crash window");
            panic!("a page broke")
        };
        assert_eq!(window.run(broken), None);
        assert_eq!(*free.borrow(), Some((false, true)), "started hidden, then brought up");
        WINDOW.store(0, Ordering::Relaxed);
        SEEN.store(UNKNOWN, Ordering::Relaxed);
        assert_eq!(window.run(|| 7), Some(7), "a window that ends by itself is none of this");
    }

    #[cfg(windows)]
    #[test]
    fn a_second_copy_can_tell_that_the_first_is_reopening() {
        let record = own_record("held");
        let engine = engine(State::Stopped);
        let held = RefCell::new(false);
        let reopen = |_: bool| {
            *held.borrow_mut() = crate::process::lock_held(REOPENING);
            true
        };
        Window::new(false, false, record, &reopen, &|_| {}).broke(Some(&engine), Duration::ZERO);
        assert!(held.into_inner());
    }

    #[test]
    fn a_restart_part_way_is_never_cut_short_by_reopening() {
        use crate::engine::{After, Live, Queued};
        type Begin = fn(&mut Live);
        let begun: [(&str, State, Begin); 6] = [
            ("a start being launched", State::Starting, |l| l.launching = true),
            ("the work after a stop", State::Stopped, |l| l.after_stop = true),
            ("a start tried again", State::Stopped, |l| l.start_retry = Some((1, true))),
            ("an update", State::Updating, |_| {}),
            ("a stop it restarts after", State::Stopping, |l| l.stop_after = Some(After::Restart)),
            ("the moment before that", State::Stopped, |l| l.stop_after = Some(After::Scheduled)),
        ];
        for (number, (what, state, begin)) in begun.into_iter().enumerate() {
            let engine = engine(state);
            begin(&mut engine.live()[0]);
            let over = AtomicU8::new(0);
            let at_reopening = RefCell::new(None);
            let reopen = |_: bool| {
                *at_reopening.borrow_mut() = Some(over.load(Ordering::SeqCst));
                true
            };
            let window = Window {
                work_wait: Duration::ZERO,
                chain_wait: Duration::from_secs(20),
                ..Window::new(false, false, own_record(&format!("chain{number}")), &reopen, &|_| {})
            };
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    std::thread::sleep(Duration::from_millis(300));
                    over.store(1, Ordering::SeqCst);
                    engine.live()[0] = Live::default();
                });
                window.broke(Some(&engine), Duration::ZERO);
            });
            assert_eq!(at_reopening.into_inner(), Some(1), "{what}");
        }
        // A server that just stays down, or is being stopped for good, holds nothing up, and neither does a wait too long.
        let waits = |state: State, begin: fn(&Engine)| {
            let engine = engine(state);
            begin(&engine);
            let window = Window {
                work_wait: Duration::ZERO,
                chain_wait: Duration::from_millis(400),
                ..Window::new(false, false, own_record("chain-none"), &|_| true, &|_| {})
            };
            let began = Instant::now();
            window.broke(Some(&engine), Duration::ZERO);
            began.elapsed() >= Duration::from_millis(400)
        };
        assert!(
            waits(State::Stopped, |e| e.queue_busy.store(true, Ordering::SeqCst)),
            "one taken off the queue for its start"
        );
        assert!(!waits(State::Starting, |_| {}), "a game that is loading carries on by itself");
        assert!(!waits(State::Stopped, |_| {}) && !waits(State::Stopping, |e| e.live()[0].stop_after = Some(After::Nothing)));
        assert!(
            waits(State::Stopped, |e| engine::lock(&e.queue).push_back(Queued::Start(0))),
            "one in the queue does, for so long"
        );
    }

    #[test]
    fn nothing_blocking_is_called_from_the_panic_hook() {
        // The hook runs before the unwind, so a message box there holds whatever the window held.
        for (source, name) in [
            (include_str!("desktop.rs"), "fn panic_hook"),
            (include_str!("host_runtime.rs"), "fn panic_hook"),
            (include_str!("crash.rs"), "fn noted"),
        ] {
            let hook = source.split(name).nth(1).and_then(|rest| rest.split("\n}").next()).expect(name);
            assert!(!hook.contains("MessageDialog") && !hook.contains(".show()"), "{hook}");
        }
    }
}
