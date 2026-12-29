//! Starts and closes the host shared by the desktop and the foreground daemon.
use crate::config::{self, Config};
use crate::engine::{self, Engine, LogLevel, State};
use crate::{bot, web};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(any(feature = "headless", test))]
pub mod daemon;
#[cfg(all(target_os = "linux", any(feature = "headless", test)))]
mod systemd;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    #[cfg(feature = "desktop")]
    Preview,
    #[cfg(feature = "desktop")]
    Embedded,
    #[cfg(any(feature = "headless", test))]
    Foreground,
}

pub(crate) struct StartupReport {
    pub(crate) load_problem: Option<String>,
    pub(crate) recovery: Option<String>,
    pub(crate) lost_secrets: bool,
}

pub(crate) struct Host {
    pub(crate) engine: Arc<Engine>,
    pub(crate) report: StartupReport,
    pub(crate) notices_ready: Option<mpsc::Receiver<()>>,
    pub(crate) exit: Arc<ExitCoordinator>,
}

/// How long servers left running with none stopping are waited for before the stop is called failed.
pub(crate) const STOP_GRACE_SECS: f64 = 5.0;

/// How long a close waits on file tasks, in seconds, before giving up and staying open. Big worlds take minutes.
pub(crate) const BACKUP_WAIT_LIMIT_SECS: f64 = 600.0;

/// Whether any of these servers is still running, starting or on its way down.
pub(crate) fn any_up(states: impl IntoIterator<Item = State>) -> bool {
    states
        .into_iter()
        .any(|state| matches!(state, State::Running | State::Starting | State::Stopping))
}

/// Whether the stop has failed: servers are still up, but none of them is on its way down, as when
/// one was left running because its console couldn't be reached. Waiting longer would never end.
pub(crate) fn stop_failed_after(states: &[State], waited: f64, grace: f64) -> bool {
    waited >= grace && any_up(states.iter().copied()) && !states.contains(&State::Stopping)
}

/// Whether a file-work wait that began at `since` has reached `limit` at `now`.
pub(crate) fn file_work_wait_expired_after(since: f64, now: f64, limit: f64) -> bool {
    now - since >= limit
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExitStatus {
    Idle,
    StoppingServers,
    WaitingForFileWork,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExitPoll {
    Idle,
    Waiting(ExitStatus),
    ReadyToExit,
    StopFailed,
    FileWorkTimedOut,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct StopAllOptions {
    pub(crate) countdown: Option<u32>,
    pub(crate) reason: Option<String>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ExitBounds {
    pub(crate) stop_grace: Duration,
    pub(crate) file_work_limit: Duration,
}

impl Default for ExitBounds {
    fn default() -> Self {
        Self {
            stop_grace: Duration::from_secs_f64(STOP_GRACE_SECS),
            file_work_limit: Duration::from_secs_f64(BACKUP_WAIT_LIMIT_SECS),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum ExitWait {
    Idle,
    ServersAndFiles {
        started_at: f64,
        file_wait_since: Option<f64>,
    },
    #[cfg_attr(not(feature = "desktop"), allow(dead_code))]
    FilesOnly {
        file_wait_since: f64,
    },
}

struct ExitState {
    wait: ExitWait,
    generation: u64,
}

/// Host-owned coordination for stop-all-and-exit and waiting for in-flight file/backup work.
/// Shared by the embedded desktop host and headless daemon so a client can start it, observe
/// status, cancel it (desktop), or disconnect without losing the sequence.
pub(crate) struct ExitCoordinator {
    engine: Arc<Engine>,
    origin: Instant,
    bounds: ExitBounds,
    state: Mutex<ExitState>,
}

impl ExitCoordinator {
    pub(crate) fn new(engine: Arc<Engine>) -> Arc<Self> {
        Self::with_bounds(engine, ExitBounds::default())
    }

    pub(crate) fn with_bounds(engine: Arc<Engine>, bounds: ExitBounds) -> Arc<Self> {
        Arc::new(Self {
            engine,
            origin: Instant::now(),
            bounds,
            state: Mutex::new(ExitState {
                wait: ExitWait::Idle,
                generation: 0,
            }),
        })
    }

    fn now_secs(&self) -> f64 {
        self.origin.elapsed().as_secs_f64()
    }

    #[cfg_attr(not(feature = "desktop"), allow(dead_code))]
    pub(crate) fn status(&self) -> ExitStatus {
        let state = engine::lock(&self.state);
        match state.wait {
            ExitWait::Idle => ExitStatus::Idle,
            ExitWait::ServersAndFiles { file_wait_since: None, .. } => ExitStatus::StoppingServers,
            ExitWait::ServersAndFiles {
                file_wait_since: Some(_), ..
            }
            | ExitWait::FilesOnly { .. } => ExitStatus::WaitingForFileWork,
        }
    }

    /// Starts stop-all-and-exit using the coordinator's monotonic clock (used by headless callers).
    #[allow(dead_code)]
    pub(crate) fn start_stop_all_and_exit(&self, options: StopAllOptions) -> Vec<(usize, String)> {
        self.start_stop_all_and_exit_at(self.now_secs(), options)
    }

    /// Cancels all pending queues/restarts/starts, stops all active servers, and arms the exit wait at `now`.
    #[cfg_attr(not(feature = "desktop"), allow(dead_code))]
    pub(crate) fn start_stop_all_and_exit_at(&self, now: f64, options: StopAllOptions) -> Vec<(usize, String)> {
        let targets = self.engine.stop_all_for_exit(options.countdown, options.reason.as_deref());
        self.arm_stop_wait_at(now);
        self.engine.toast("Stopping servers, the app closes when they have stopped");
        targets
    }

    /// Arms a wait for servers and file work without re-issuing stop commands.
    #[cfg_attr(not(feature = "desktop"), allow(dead_code))]
    pub(crate) fn arm_stop_wait_at(&self, now: f64) {
        let mut state = engine::lock(&self.state);
        state.generation += 1;
        state.wait = ExitWait::ServersAndFiles {
            started_at: now,
            file_wait_since: None,
        };
    }

    /// Arms a wait for file work only and announces it.
    #[cfg(any(feature = "desktop", test))]
    pub(crate) fn wait_for_file_work_at(&self, now: f64) {
        self.arm_file_work_wait_at(now);
        self.engine.toast("Waiting for current file tasks before closing");
    }

    /// Arms a wait for file work only without emitting a toast.
    #[cfg(any(feature = "desktop", test))]
    pub(crate) fn arm_file_work_wait_at(&self, now: f64) {
        let mut state = engine::lock(&self.state);
        state.generation += 1;
        state.wait = ExitWait::FilesOnly { file_wait_since: now };
    }

    /// Cancels a pending exit wait. Servers already told to stop keep stopping, while the host stays open.
    #[cfg(any(feature = "desktop", test))]
    pub(crate) fn cancel(&self) {
        let mut state = engine::lock(&self.state);
        state.generation += 1;
        state.wait = ExitWait::Idle;
    }

    #[cfg(any(feature = "headless", test))]
    pub(crate) fn poll_now(&self, extra_file_work: bool) -> ExitPoll {
        self.poll_at(self.now_secs(), extra_file_work)
    }

    /// Advances the exit wait at `now` without holding `state`, `config` or `live` across blocking work.
    pub(crate) fn poll_at(&self, now: f64, extra_file_work: bool) -> ExitPoll {
        let (wait, generation) = {
            let state = engine::lock(&self.state);
            if matches!(state.wait, ExitWait::Idle) {
                return ExitPoll::Idle;
            }
            (state.wait, state.generation)
        };

        self.engine.drop_waiting_timed_backups();
        let states: Option<Vec<State>> = match wait {
            ExitWait::ServersAndFiles { file_wait_since: None, .. } => Some(self.engine.live().iter().map(|live| live.state).collect()),
            _ => None,
        };
        let still_up = states.as_ref().is_some_and(|states| any_up(states.iter().copied()));
        let file_work = if still_up {
            false
        } else {
            extra_file_work || self.engine.file_work_running()
        };

        let outcome = {
            let mut state = engine::lock(&self.state);
            if state.generation != generation {
                return ExitPoll::Idle;
            }
            match state.wait {
                ExitWait::Idle => ExitPoll::Idle,
                ExitWait::ServersAndFiles {
                    started_at,
                    file_wait_since: None,
                } => {
                    let states = states.as_deref().unwrap_or(&[]);
                    if still_up {
                        if stop_failed_after(states, now - started_at, self.bounds.stop_grace.as_secs_f64()) {
                            state.wait = ExitWait::Idle;
                            ExitPoll::StopFailed
                        } else {
                            ExitPoll::Waiting(ExitStatus::StoppingServers)
                        }
                    } else if file_work {
                        state.wait = ExitWait::ServersAndFiles {
                            started_at,
                            file_wait_since: Some(now),
                        };
                        ExitPoll::Waiting(ExitStatus::WaitingForFileWork)
                    } else {
                        state.wait = ExitWait::Idle;
                        ExitPoll::ReadyToExit
                    }
                }
                ExitWait::ServersAndFiles {
                    file_wait_since: Some(since),
                    ..
                }
                | ExitWait::FilesOnly { file_wait_since: since } => {
                    if file_work {
                        if file_work_wait_expired_after(since, now, self.bounds.file_work_limit.as_secs_f64()) {
                            state.wait = ExitWait::Idle;
                            ExitPoll::FileWorkTimedOut
                        } else {
                            ExitPoll::Waiting(ExitStatus::WaitingForFileWork)
                        }
                    } else {
                        state.wait = ExitWait::Idle;
                        ExitPoll::ReadyToExit
                    }
                }
            }
        };

        match outcome {
            ExitPoll::StopFailed => self.engine.toast_error("A server didn't stop, so the app stays open"),
            ExitPoll::FileWorkTimedOut => self.engine.toast_error("A file task is still in progress, so the app stays open"),
            ExitPoll::Idle | ExitPoll::Waiting(_) | ExitPoll::ReadyToExit => {}
        }
        outcome
    }
}

/// An engine that only holds a copy of another Hub's profiles for the desktop's screens: it supervises,
/// schedules, listens and saves nothing, and starts no checks, so nothing it holds reaches this machine's
/// game files, processes or settings.
#[cfg(feature = "desktop")]
pub(crate) fn mirror(mut config: Config) -> Host {
    config.no_save = true;
    let engine = Engine::new(config, false);
    engine.hold_only_a_copy();
    let exit = ExitCoordinator::new(engine.clone());
    Host {
        engine,
        report: StartupReport {
            load_problem: None,
            recovery: None,
            lost_secrets: false,
        },
        notices_ready: None,
        exit,
    }
}

#[cfg_attr(not(any(test, feature = "desktop")), allow(dead_code))]
pub(crate) fn build(config: Config, mode: Mode) -> Host {
    build_with(config, mode, &crate::supervise::Adoption::default()).0
}

/// As `build`, with adoption that a stop request can cut short, and a receiver that hears once the web
/// listener has made its first attempt to open. A host whose adoption was cut short opens nothing.
pub(crate) fn build_with(mut config: Config, mode: Mode, adoption: &crate::supervise::Adoption) -> (Host, Option<mpsc::Receiver<()>>) {
    let report = StartupReport {
        load_problem: config.load_problem.take(),
        recovery: config.recovery.take(),
        lost_secrets: config.lost_secrets,
    };
    #[cfg(feature = "desktop")]
    let preview = mode == Mode::Preview;
    #[cfg(not(feature = "desktop"))]
    let (Mode::Foreground, preview) = (mode, false);
    // A preview only has in-memory state. Its settings can contain made-up servers.
    let engine = Engine::new_with(config, !preview, adoption);
    if adoption.cancelled() {
        let exit = ExitCoordinator::new(engine.clone());
        let host = Host {
            engine,
            report,
            notices_ready: None,
            exit,
        };
        return (host, None);
    }
    let (listening, listeners_ready) = mpsc::channel();
    let notices_ready = if preview {
        None
    } else {
        let ready = engine.keep_notices(config::data_dir().join("notices.json"));
        engine.history.keep_at(config::data_dir().join("history.db"));
        engine.start_edit_timer();
        web::serve_reporting(engine.clone(), Some(listening));
        #[cfg(all(windows, feature = "desktop"))]
        if mode == Mode::Embedded {
            crate::ipc::serve(engine.clone());
        }
        web::serve_local(engine.clone());
        bot::run(engine.clone());
        Some(ready)
    };
    if preview {
        // A preview's findings are shown once, as the desktop's own check did, with no worker per preview.
        #[cfg(feature = "desktop")]
        engine.check_once();
    } else {
        engine.start_smart_checks();
    }
    let _ = crate::notices::BACKGROUND_FAILURES.start(&engine);
    let exit = ExitCoordinator::new(engine.clone());
    let host = Host {
        engine,
        report,
        notices_ready,
        exit,
    };
    (host, Some(listeners_ready))
}

/// Runs work on its own thread. A drive which has gone away may never answer.
pub(crate) fn within(limit: Duration, work: impl FnOnce() + Send + 'static) -> bool {
    let (done, wait) = mpsc::channel();
    let worker = std::thread::Builder::new().spawn(move || {
        work();
        let _ = done.send(());
    });
    worker.is_ok() && !matches!(wait.recv_timeout(limit), Err(mpsc::RecvTimeoutError::Timeout))
}

/// How long a close waits for pending install folder checks before saving without them.
pub(crate) const FOLDER_WAIT: Duration = Duration::from_secs(3);

/// How long a close waits for settings a drive won't take, before it goes on without them.
pub(crate) const CLOSE_WRITE: Duration = Duration::from_secs(10);

/// How often a closing host tries again a settings file another program holds open.
const HELD_RETRY: Duration = Duration::from_millis(250);

/// Longest the bot's goodbye may take: its own three-second network wait, plus reading its token,
/// which needs the settings lock that a stuck save can still hold.
const BOT_CLOSE: Duration = Duration::from_secs(4);

/// Longest waiting for the app log writer to flush on exit.
const LOG_FLUSH: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug)]
pub(crate) struct ShutdownBounds {
    pub(crate) limit: Duration,
    pub(crate) folder_wait: Duration,
    pub(crate) held_retry: Duration,
    pub(crate) bot_close: Duration,
    pub(crate) log_flush: Duration,
}

impl ShutdownBounds {
    pub(crate) const fn with_limit(limit: Duration) -> Self {
        Self {
            limit,
            folder_wait: FOLDER_WAIT,
            held_retry: HELD_RETRY,
            bot_close: BOT_CLOSE,
            log_flush: LOG_FLUSH,
        }
    }
}

/// Unified persistence before exit or host shutdown: waits boundedly for pending folder checks,
/// optionally stops the edit timer, saves settings first, flushes pending INI edits with bounded
/// retry on held files, logs unwritten edits when closing, saves settings again for any queued
/// whole-file changes, awaits `notices_ready` within the remaining bound and saves notices.
pub(crate) fn persist_before_exit(
    engine: &Arc<Engine>,
    notices_ready: Option<mpsc::Receiver<()>>,
    stop_timer: bool,
    bounds: ShutdownBounds,
) -> bool {
    persist_before_exit_with(
        engine,
        notices_ready,
        stop_timer,
        bounds,
        |saving| saving.flush_ini_edits(None),
        Engine::ini_edits_held,
    )
}

fn persist_before_exit_with(
    engine: &Arc<Engine>,
    notices_ready: Option<mpsc::Receiver<()>>,
    stop_timer: bool,
    bounds: ShutdownBounds,
    mut flush_ini: impl FnMut(&Engine) + Send + 'static,
    ini_held: impl Fn(&Engine) -> bool + Send + 'static,
) -> bool {
    if stop_timer {
        engine.stop_edit_timer();
    }
    let saving = engine.clone();
    let deadline = Instant::now() + bounds.limit;
    within(bounds.limit, move || {
        let folder_limit = bounds.folder_wait.min(deadline.saturating_duration_since(Instant::now()));
        if !saving.wait_for_folder_changes(folder_limit) {
            engine::write_app_log(
                "app",
                "A changed install folder was still being checked when the app closed, so it wasn't kept.",
            );
        }
        // The settings first, so a settings file on a stalled drive can't keep them off the disk.
        saving.save();
        flush_ini(&saving);
        // Retry any file another program holds open while time remains before the deadline.
        while ini_held(&saving) && Instant::now() + bounds.held_retry < deadline {
            std::thread::sleep(bounds.held_retry);
            flush_ini(&saving);
        }
        if stop_timer {
            saving.log_unwritten_edits();
        }
        // A whole file written for a stopped server changes what waits for its next start.
        saving.save();
        if let Some(ready) = notices_ready {
            let left = deadline.saturating_duration_since(Instant::now());
            let _ = ready.recv_timeout(left);
        }
        let _ = saving.save_notices();
    })
}

#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
pub(crate) fn shutdown(engine: &Arc<Engine>, notices_ready: Option<mpsc::Receiver<()>>, limit: Duration) {
    let _ = shutdown_with_bounds(engine, notices_ready, ShutdownBounds::with_limit(limit));
}

pub(crate) fn shutdown_with_bounds(engine: &Arc<Engine>, notices_ready: Option<mpsc::Receiver<()>>, bounds: ShutdownBounds) -> bool {
    let saved = persist_before_exit(engine, notices_ready, true, bounds);
    if !saved {
        engine::write_app_log(
            "app",
            "The settings couldn't be saved in time, so the app closes without the last changes to them.",
        );
    }
    finish_shutdown_with_bounds(engine, bounds);
    saved
}

/// What is saved when Windows ends the session, most important first, as Windows may end the app before it
/// is over. Whoever calls this bounds the wait. Running servers are left to Windows, as a close leaves them.
/// `session` is 1 once the window has been asked to hand over what is typed, and 2 once it has.
#[cfg(feature = "desktop")]
pub(crate) fn prepare_session_end(engine: &Arc<Engine>, session: &std::sync::atomic::AtomicU8, wake: impl Fn()) {
    prepare_session_end_with_bounds(
        engine,
        session,
        wake,
        Duration::from_secs(2),
        ShutdownBounds::with_limit(CLOSE_WRITE),
    );
}

#[cfg(any(feature = "desktop", test))]
pub(crate) fn prepare_session_end_with_bounds(
    engine: &Arc<Engine>,
    session: &std::sync::atomic::AtomicU8,
    wake: impl Fn(),
    window_wait: Duration,
    bounds: ShutdownBounds,
) {
    use std::sync::atomic::Ordering::SeqCst;
    engine::write_app_log(
        "app",
        "Windows is shutting down, restarting or signing out. Running servers are asked to save their worlds.",
    );
    let saves = engine.save_all_worlds();
    wake();
    let until = Instant::now() + window_wait;
    while session.load(SeqCst) == 1 && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    // Keep the edit timer running in case the session end is cancelled.
    let _ = persist_before_exit(engine, None, false, bounds);
    // Closes with the last save.
    let _ = saves.recv();
    while engine.file_work_running() && session.load(SeqCst) != 0 {
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(feature = "desktop")]
pub(crate) fn finish_shutdown(engine: &Arc<Engine>) {
    finish_shutdown_with_bounds(engine, ShutdownBounds::with_limit(CLOSE_WRITE));
}

pub(crate) fn finish_shutdown_with_bounds(engine: &Arc<Engine>, bounds: ShutdownBounds) {
    let closing = engine.clone();
    within(bounds.bot_close, move || {
        // Both jobs share the same deadline. A slow Discord request must not delay the local flush.
        std::thread::scope(|scope| {
            scope.spawn(|| closing.write_history(&[]));
            bot::on_exit(&closing);
        });
    });
    flush_log_within(bounds.log_flush);
}

#[cfg(feature = "desktop")]
pub(crate) fn flush_log() {
    flush_log_within(LOG_FLUSH);
}

fn flush_log_within(limit: Duration) {
    within(limit, engine::flush_app_log);
}

/// Flushes the log when the desktop main returns.
#[cfg(feature = "desktop")]
pub(crate) struct FlushLogOnExit;

#[cfg(feature = "desktop")]
impl Drop for FlushLogOnExit {
    fn drop(&mut self) {
        flush_log();
    }
}

pub(crate) type PanicHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync>;

fn write_panic_line(text: impl FnOnce() -> String + Send + 'static) {
    // Allow the log crash flush to fall back to its own file handle, then stop
    // waiting if the drive still hasn't answered.
    within(Duration::from_millis(1250), move || {
        engine::write_app_log_as(LogLevel::Error, "app", &text());
        engine::flush_app_log_after_crash();
    });
}

/// The hook runs before any locks held on the panicking thread are released. The callback may
/// record window state for recovery after unwinding.
pub(crate) fn panic_hook(
    main_thread: std::thread::ThreadId,
    anchor: (&'static str, usize),
    note: impl Fn(bool, &str) + Send + Sync + 'static,
    previous: PanicHook,
    background: Arc<crate::notices::BackgroundFailures>,
) -> PanicHook {
    use std::sync::atomic::{AtomicU32, Ordering};
    let traces = AtomicU32::new(0);
    Box::new(move |info| {
        let thread = std::thread::current();
        let on_main = thread.id() == main_thread;
        let name = thread.name().unwrap_or("unnamed");
        let headline = format!("Something went wrong on the {name} thread: {info}");
        // Only queued here: the host's reporter raises the notice, as this thread may hold the engine's locks.
        background.record(on_main, name);
        write_panic_line(move || headline);
        note(on_main, name);
        // The entry point gives the load address so frames can be resolved offline.
        if on_main || traces.fetch_add(1, Ordering::Relaxed) < 5 {
            let stack = std::backtrace::Backtrace::force_capture();
            let (entry, address) = anchor;
            write_panic_line(move || format!("Stack of that panic, with {entry} at {address:#x}: {stack:#}"));
        }
        previous(info);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::paths::TestDir;
    use crate::settings_file::read_files;
    use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};

    /// The limit for a close that should finish by itself: real files can be slow while other tests share the disk.
    const PATIENT: Duration = Duration::from_secs(60);

    #[test]
    fn exit_coordinator_waits_for_stops_and_file_work_handles_failures_and_supports_cancel() {
        let mut config: Config = serde_json::from_str(include_str!("golden/config_legacy.json")).unwrap();
        config.servers[0].skip_multi = true;
        let engine = Engine::new(config, false);
        let bounds = ExitBounds {
            stop_grace: Duration::from_secs(5),
            file_work_limit: Duration::from_secs(10),
        };
        let exit = ExitCoordinator::with_bounds(engine.clone(), bounds);
        assert_eq!(exit.status(), ExitStatus::Idle);
        assert_eq!(exit.poll_at(0.0, false), ExitPoll::Idle);

        // Start stop-all-and-exit while server 0 is stopping, then cancel (user backs out).
        engine.live()[0].state = State::Stopping;
        exit.arm_stop_wait_at(0.0);
        assert_eq!(exit.status(), ExitStatus::StoppingServers);
        assert_eq!(exit.poll_at(2.0, false), ExitPoll::Waiting(ExitStatus::StoppingServers));
        exit.cancel();
        assert_eq!(exit.status(), ExitStatus::Idle);
        assert_eq!(exit.poll_at(3.0, false), ExitPoll::Idle);

        // A server stuck Running past stop_grace triggers StopFailed with the error toast.
        engine.live()[0].state = State::Running;
        exit.arm_stop_wait_at(10.0);
        assert_eq!(exit.poll_at(14.9, false), ExitPoll::Waiting(ExitStatus::StoppingServers));
        assert_eq!(exit.poll_at(15.0, false), ExitPoll::StopFailed);
        assert_eq!(exit.status(), ExitStatus::Idle);
        assert!(engine::lock(&engine.toasts)
            .iter()
            .any(|t| t.text.contains("A server didn't stop, so the app stays open")));

        // Once servers stop, exit waits for in-flight file/backup work and completes when it finishes.
        engine.live()[0].state = State::Stopping;
        engine.live()[0].backing_up = true;
        exit.arm_stop_wait_at(20.0);
        assert_eq!(exit.poll_at(21.0, false), ExitPoll::Waiting(ExitStatus::StoppingServers));
        engine.live()[0].state = State::Stopped;
        assert_eq!(exit.poll_at(22.0, false), ExitPoll::Waiting(ExitStatus::WaitingForFileWork));
        assert_eq!(exit.status(), ExitStatus::WaitingForFileWork);
        engine.live()[0].backing_up = false;
        assert_eq!(exit.poll_at(23.0, false), ExitPoll::ReadyToExit);
        assert_eq!(exit.status(), ExitStatus::Idle);

        // File-work-only wait times out cleanly after file_work_limit and resets to Idle.
        engine.live()[0].backing_up = true;
        exit.wait_for_file_work_at(30.0);
        assert_eq!(exit.poll_at(39.9, false), ExitPoll::Waiting(ExitStatus::WaitingForFileWork));
        assert_eq!(exit.poll_at(40.0, false), ExitPoll::FileWorkTimedOut);
        assert_eq!(exit.status(), ExitStatus::Idle);
        assert!(engine::lock(&engine.toasts)
            .iter()
            .any(|t| t.text.contains("A file task is still in progress, so the app stays open")));
        engine.live()[0].backing_up = false;

        // Host-owned restore jobs count as engine file work so headless and desktop exit waits for them.
        let endpoint = engine.config().servers[0].endpoint.clone();
        let (release_tx, release_rx) = mpsc::channel();
        let restore = engine
            .start_restore_task(&endpoint, move |_, _| {
                let _ = release_rx.recv();
                Ok("Restored 1 file.".into())
            })
            .unwrap();
        assert!(engine.file_work_running());
        exit.wait_for_file_work_at(50.0);
        assert_eq!(exit.poll_at(51.0, false), ExitPoll::Waiting(ExitStatus::WaitingForFileWork));
        release_tx.send(()).unwrap();
        assert_eq!(restore.wait().as_deref(), Ok("Restored 1 file."));
        assert!(!engine.file_work_running());
        assert_eq!(exit.poll_at(52.0, false), ExitPoll::ReadyToExit);
        assert_eq!(exit.status(), ExitStatus::Idle);
    }

    #[test]
    fn save_before_shutdown_waits_for_pending_folder_check_and_flushes_config_ini_and_notices() {
        let root = TestDir::new("host-shutdown-folder-wait");
        let server0_folder = root.join("server-0");
        let old_folder = root.join("old-install");
        let new_folder = root.join("new-install");
        let mut config: Config = serde_json::from_str(include_str!("golden/config_legacy.json")).unwrap();
        config.no_save = false;
        config.servers[0].folder = server0_folder.to_string_lossy().into_owned();
        config.servers[1].folder = old_folder.to_string_lossy().into_owned();
        let server = config.servers[0].clone();
        std::fs::create_dir_all(server.ini_dir()).unwrap();
        std::fs::write(server.ini_dir().join("Game.ini"), "[Fixture]\r\nValue=old\r\n").unwrap();

        let engine = Engine::new(config, false);
        let config_path = root.join("config.json");
        let notices_path = root.join("notices.json");
        engine.use_test_settings_target(&config_path);
        let notices_ready = engine.keep_notices(notices_path.clone());

        engine.config().shutdown_reason = "saved before shutdown".into();
        engine.stage_ini(
            Instant::now(),
            &server.endpoint,
            "Game.ini",
            "[Fixture]\r\nValue=new\r\n".into(),
            read_files(&server).revisions,
            false,
        );
        engine.notify_unlogged(None, crate::notices::Tone::Info, "Shutdown notice saved");

        // Simulate a pending folder check on server 1 that completes shortly after shutdown begins.
        let hold = engine.hold_folder_check_for_test();
        let updater = engine.clone();
        let expected_folder = new_folder.to_string_lossy().into_owned();
        let expected_for_thread = expected_folder.clone();
        let finisher = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            updater.config().servers[1].folder = expected_for_thread;
            drop(hold);
        });

        let bounds = ShutdownBounds {
            limit: PATIENT,
            folder_wait: PATIENT / 2,
            held_retry: Duration::from_millis(10),
            bot_close: Duration::from_millis(200),
            log_flush: Duration::from_millis(200),
        };
        assert!(shutdown_with_bounds(&engine, Some(notices_ready), bounds));
        finisher.join().unwrap();

        let saved: Config = serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        assert_eq!(saved.shutdown_reason, "saved before shutdown");
        assert_eq!(
            saved.servers[1].folder, expected_folder,
            "shutdown must wait for pending folder checks before saving config.json"
        );
        assert_eq!(
            crate::ini::read_existing(&server.ini_dir().join("Game.ini")).unwrap(),
            "[Fixture]\r\nValue=new\r\n",
            "pending INI edits must be flushed before shutdown"
        );
        assert!(
            std::fs::read_to_string(&notices_path).unwrap().contains("Shutdown notice saved"),
            "notices must be persisted on shutdown"
        );
    }

    #[test]
    fn save_before_shutdown_retries_held_ini_edits_and_bounds_stalled_saves() {
        let root = TestDir::new("host-shutdown-held-and-stalled");
        let mut config: Config = serde_json::from_str(include_str!("golden/config_legacy.json")).unwrap();
        config.no_save = false;
        config.servers[0].folder = root.join("server-0").to_string_lossy().into_owned();
        let server = config.servers[0].clone();
        std::fs::create_dir_all(server.ini_dir()).unwrap();
        let ini_path = server.ini_dir().join("Game.ini");
        std::fs::write(&ini_path, "[Fixture]\r\nValue=old\r\n").unwrap();

        let engine = Engine::new(config, false);
        let config_path = root.join("config.json");
        engine.use_test_settings_target(&config_path);
        engine.stage_ini(
            Instant::now(),
            &server.endpoint,
            "Game.ini",
            "[Fixture]\r\nValue=retried\r\n".into(),
            read_files(&server).revisions,
            false,
        );

        // Held-file retry: first two attempts report held, third succeeds and writes the real INI.
        let attempts = Arc::new(AtomicU32::new(0));
        let attempts_flush = attempts.clone();
        let attempts_held = attempts.clone();
        let patient = ShutdownBounds {
            limit: PATIENT,
            folder_wait: Duration::from_millis(50),
            held_retry: Duration::from_millis(10),
            bot_close: Duration::from_millis(100),
            log_flush: Duration::from_millis(100),
        };
        let completed = persist_before_exit_with(
            &engine,
            None,
            true,
            patient,
            move |saving| {
                if attempts_flush.fetch_add(1, Ordering::SeqCst) >= 2 {
                    saving.flush_ini_edits(None);
                }
            },
            move |_| attempts_held.load(Ordering::SeqCst) < 3,
        );
        assert!(completed, "held-file retry should complete within the shutdown bound");
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        assert_eq!(crate::ini::read_existing(&ini_path).unwrap(), "[Fixture]\r\nValue=retried\r\n");

        // Stalled folder check: bounded by folder_wait, still writes config.json within limit. It never answers, so a
        // close that waited for it past folder_wait would use up the limit and report failure.
        let stalled_folder = engine.hold_folder_check_for_test();
        engine.config().shutdown_reason = "saved despite stalled folder".into();
        let began = Instant::now();
        assert!(shutdown_with_bounds(&engine, None, patient));
        assert!(began.elapsed() < PATIENT / 2);
        drop(stalled_folder);
        let saved: Config = serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        assert_eq!(saved.shutdown_reason, "saved despite stalled folder");

        // Stalled save_lock: shutdown hits the bound cleanly without hanging.
        let save_guard = engine::lock(&engine.save_lock);
        let tiny = ShutdownBounds {
            limit: Duration::from_millis(80),
            folder_wait: Duration::from_millis(20),
            held_retry: Duration::from_millis(10),
            bot_close: Duration::from_millis(100),
            log_flush: Duration::from_millis(100),
        };
        let began = Instant::now();
        let saved = shutdown_with_bounds(&engine, None, tiny);
        let elapsed = began.elapsed();
        drop(save_guard);
        assert!(!saved, "stalled save must report timeout");
        assert!(elapsed >= Duration::from_millis(70) && elapsed < CLOSE_WRITE, "elapsed={elapsed:?}");
    }

    #[test]
    fn prepare_session_end_persists_state_without_stopping_the_edit_timer() {
        let root = TestDir::new("host-session-end");
        let mut config: Config = serde_json::from_str(include_str!("golden/config_legacy.json")).unwrap();
        config.no_save = false;
        config.servers[0].folder = root.join("server-0").to_string_lossy().into_owned();
        let server = config.servers[0].clone();
        std::fs::create_dir_all(server.ini_dir()).unwrap();
        std::fs::write(server.ini_dir().join("Game.ini"), "[Fixture]\r\nValue=old\r\n").unwrap();

        let engine = Engine::new(config, false);
        let config_path = root.join("config.json");
        let notices_path = root.join("notices.json");
        engine.use_test_settings_target(&config_path);
        let ready = engine.keep_notices(notices_path.clone());
        ready.recv_timeout(PATIENT).unwrap();
        engine.config().shutdown_reason = "session end saved".into();
        engine.stage_ini(
            Instant::now(),
            &server.endpoint,
            "Game.ini",
            "[Fixture]\r\nValue=session\r\n".into(),
            read_files(&server).revisions,
            false,
        );
        engine.notify_unlogged(None, crate::notices::Tone::Info, "Session end notice");

        let session = AtomicU8::new(1);
        let bounds = ShutdownBounds {
            limit: PATIENT,
            folder_wait: Duration::from_millis(100),
            held_retry: Duration::from_millis(10),
            bot_close: Duration::from_millis(100),
            log_flush: Duration::from_millis(100),
        };
        prepare_session_end_with_bounds(
            &engine,
            &session,
            || session.store(2, Ordering::SeqCst),
            Duration::from_millis(200),
            bounds,
        );

        let saved: Config = serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        assert_eq!(saved.shutdown_reason, "session end saved");
        assert_eq!(
            crate::ini::read_existing(&server.ini_dir().join("Game.ini")).unwrap(),
            "[Fixture]\r\nValue=session\r\n"
        );
        assert!(std::fs::read_to_string(&notices_path).unwrap().contains("Session end notice"));
    }
}
