//! The daemon's side of systemd's notify protocol (LINUX_RELEASE_PLAN.md "Hub restarts keep intent"):
//! `EXTEND_TIMEOUT_USEC` while adoption moves, `READY=1` only after adoption and the listeners, a
//! `WATCHDOG=1` that only live loops earn, and `STOPPING=1`. Without `$NOTIFY_SOCKET` it sends nothing.
use crate::engine::{write_app_log_as, Engine, LogLevel};
use crate::linux::notify::{Beat, Notifier, Service, Watchdog};
use crate::supervise::Adoption;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

/// How often start-up progress is looked at.
const STARTUP_TICK: Duration = Duration::from_secs(5);
/// How far each sign of adoption progress pushes systemd's start limit.
const EXTEND: Duration = Duration::from_secs(30);

const STARTING: u8 = 0;
const RUNNING: u8 = 1;
const STOPPING: u8 = 2;
const DONE: u8 = 3;

pub(crate) struct Systemd {
    notifier: Option<Notifier>,
    watchdog: Option<Duration>,
    phase: AtomicU8,
    /// Turns of the daemon's own loop.
    host_beats: AtomicU64,
    /// When the last keep-alive went out, in ms since `origin`.
    last_ping: AtomicU64,
    origin: Instant,
    late_said: AtomicBool,
    engine: Mutex<Weak<Engine>>,
    thread: Mutex<Option<thread::Thread>>,
}

impl Systemd {
    /// Reads and clears the notify variables. Call before any thread starts.
    #[cfg_attr(not(feature = "headless"), allow(dead_code))]
    pub(crate) fn from_env() -> std::io::Result<Arc<Self>> {
        let Service { notifier, watchdog } = Service::from_env()?;
        Ok(Self::with(notifier, watchdog))
    }

    pub(crate) fn with(notifier: Option<Notifier>, watchdog: Option<Duration>) -> Arc<Self> {
        Arc::new(Self {
            notifier,
            watchdog,
            phase: AtomicU8::new(STARTING),
            host_beats: AtomicU64::new(0),
            last_ping: AtomicU64::new(0),
            origin: Instant::now(),
            late_said: AtomicBool::new(false),
            engine: Mutex::new(Weak::new()),
            thread: Mutex::new(None),
        })
    }

    fn send(&self, state: &str) {
        if let Some(notifier) = &self.notifier {
            if let Err(error) = notifier.send(state) {
                write_app_log_as(LogLevel::Warning, "app", &format!("Couldn't tell systemd {state:?}: {error}"));
            }
        }
    }

    fn now_ms(&self) -> u64 {
        self.origin.elapsed().as_millis() as u64
    }

    /// Starts the thread that extends the start limit while adoption moves and then feeds the watchdog.
    pub(crate) fn start(self: &Arc<Self>, adoption: Arc<Adoption>) {
        if self.notifier.is_none() {
            return;
        }
        let this = self.clone();
        let spawned = thread::Builder::new()
            .name("systemd-notify".into())
            .spawn(move || this.notify_loop(&adoption));
        match spawned {
            Ok(handle) => *crate::engine::lock(&self.thread) = Some(handle.thread().clone()),
            Err(error) => write_app_log_as(
                LogLevel::Error,
                "app",
                &format!("Couldn't start the systemd notification thread: {error}"),
            ),
        }
    }

    fn wake(&self) {
        if let Some(thread) = crate::engine::lock(&self.thread).as_ref() {
            thread.unpark();
        }
    }

    fn notify_loop(&self, adoption: &Adoption) {
        let mut seen = adoption.progress().0;
        let mut watchdog: Option<Watchdog> = None;
        loop {
            let tick = match (&watchdog, self.watchdog) {
                (Some(watchdog), _) => watchdog.tick(),
                (None, Some(interval)) => (interval / 4).clamp(Duration::from_millis(10), STARTUP_TICK),
                (None, None) => STARTUP_TICK,
            };
            thread::park_timeout(tick);
            match self.phase.load(Ordering::Acquire) {
                STARTING => {
                    let (looked, total) = adoption.progress();
                    if looked != seen {
                        seen = looked;
                        self.send(&format!(
                            "EXTEND_TIMEOUT_USEC={}\nWATCHDOG=1\nSTATUS=Reconnecting to running servers ({looked} of {total} steps)",
                            EXTEND.as_micros()
                        ));
                    }
                }
                RUNNING => {
                    let Some(interval) = self.watchdog else { return };
                    let Some(engine) = crate::engine::lock(&self.engine).upgrade() else {
                        return;
                    };
                    // Taking and letting go of both shared locks, in their order, proves neither is stuck.
                    drop(engine.config());
                    drop(engine.live());
                    let beats = [
                        self.host_beats.load(Ordering::Relaxed),
                        engine.scheduler_beats.load(Ordering::Relaxed),
                    ];
                    drop(engine);
                    let now = Instant::now();
                    let watchdog = watchdog.get_or_insert_with(|| Watchdog::new(interval, &beats, now));
                    match watchdog.check(&beats, now) {
                        Beat::Ping => {
                            self.send("WATCHDOG=1");
                            self.last_ping.store(self.now_ms(), Ordering::Relaxed);
                            self.late_said.store(false, Ordering::Relaxed);
                        }
                        Beat::Stalled(stalled) => {
                            let names: Vec<_> = stalled.iter().map(|index| ["the daemon loop", "the scheduler"][*index]).collect();
                            write_app_log_as(
                                LogLevel::Warning,
                                "app",
                                &format!(
                                    "The systemd watchdog is not being fed: {} has not moved for half its {} s limit.",
                                    names.join(" and "),
                                    interval.as_secs_f32()
                                ),
                            );
                        }
                        Beat::Wait => {}
                    }
                }
                // systemd's stop limit, not the watchdog, bounds the close, which is itself bounded.
                STOPPING => {
                    if self.watchdog.is_some() {
                        self.send("WATCHDOG=1");
                    }
                }
                _ => return,
            }
        }
    }

    /// Adoption is done and every listener has made its first attempt: tell systemd the Hub is ready.
    pub(crate) fn ready(&self, engine: &Arc<Engine>) {
        *crate::engine::lock(&self.engine) = Arc::downgrade(engine);
        self.last_ping.store(self.now_ms(), Ordering::Relaxed);
        self.phase.store(RUNNING, Ordering::Release);
        self.send(&format!("READY=1\nSTATUS=Ark Server Hub {} is serving", env!("CARGO_PKG_VERSION")));
        self.wake();
    }

    /// One turn of the daemon's loop. When the watchdog thread itself is held up, as by a stuck lock,
    /// this writes down who holds the shared locks before systemd's SIGKILL leaves no record.
    pub(crate) fn host_beat(&self) {
        self.host_beats.fetch_add(1, Ordering::Relaxed);
        let Some(interval) = self.watchdog else { return };
        if self.phase.load(Ordering::Acquire) != RUNNING {
            return;
        }
        let quiet = Duration::from_millis(self.now_ms().saturating_sub(self.last_ping.load(Ordering::Relaxed)));
        if quiet >= interval * 3 / 4 && !self.late_said.swap(true, Ordering::Relaxed) {
            write_app_log_as(
                LogLevel::Warning,
                "app",
                &format!(
                    "No systemd watchdog keep-alive for {} ms of its {} ms limit; {}.",
                    quiet.as_millis(),
                    interval.as_millis(),
                    crate::hang::holders()
                ),
            );
        }
    }

    pub(crate) fn stopping(&self) {
        self.phase.store(STOPPING, Ordering::Release);
        self.send("STOPPING=1\nSTATUS=Stopping");
        self.wake();
    }

    pub(crate) fn done(&self) {
        self.phase.store(DONE, Ordering::Release);
        self.wake();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixDatagram;

    #[test]
    fn startup_progress_extends_the_start_limit_only_while_adoption_moves() {
        let dir = std::env::temp_dir().join(format!("ash-systemd-{}", crate::config::new_id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("notify");
        let manager = UnixDatagram::bind(&path).unwrap();
        manager.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        let systemd = Systemd::with(Some(Notifier::to(path.as_os_str()).unwrap()), Some(Duration::from_millis(40)));
        let adoption = Arc::new(Adoption::default());
        systemd.start(adoption.clone());
        let mut buffer = [0; 256];
        // Nothing moves: a blind timer would extend here.
        assert!(manager.recv(&mut buffer).is_err());
        let servers = ["one", "two"].map(|id| crate::config::Server {
            name: id.into(),
            endpoint: id.into(),
            ..Default::default()
        });
        let engine = Engine::new(
            crate::config::Config {
                servers: servers.into(),
                ..Default::default()
            },
            false,
        );
        engine.adopt_running_with(&adoption);
        assert_eq!(adoption.progress(), (4, 4));
        let read = manager.recv(&mut buffer).unwrap();
        let text = std::str::from_utf8(&buffer[..read]).unwrap();
        assert!(text.starts_with("EXTEND_TIMEOUT_USEC=30000000\nWATCHDOG=1\n"), "{text}");
        systemd.done();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
