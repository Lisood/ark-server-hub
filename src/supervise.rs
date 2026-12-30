//! The once-a-second watch over every server: logs, schedules, auto-start and updates.
use crate::arkversion;
use crate::backup;
use crate::certs;
#[cfg(test)]
use crate::checks;
use crate::config::Server;
use crate::config::StopTexts;
use crate::dynamic;
use crate::engine::{lock, After, Engine, PlannedStart, Queued, State};
use crate::eos;
use crate::launch;
use crate::logwatch::{self, Event};
use crate::net;
use crate::process::Process;
use crate::schedule;
use crate::steam;
use crate::webhooks::{self, Alert, Tone};
use chrono::{DateTime, Datelike, Local, NaiveTime, TimeDelta, Utc};
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Weak};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(test)]
pub(crate) type TestDisk = Arc<dyn Fn(&Server) + Send + Sync>;
#[cfg(test)]
pub(crate) type TestGlobalStep = Arc<dyn Fn() + Send + Sync>;

/// Clears a busy flag when dropped, so a worker that panics doesn't leave it set for good.
struct ClearWhenDropped(Arc<Engine>, fn(&Engine) -> &std::sync::atomic::AtomicBool);

impl Drop for ClearWhenDropped {
    fn drop(&mut self) {
        (self.1)(&self.0).store(false, Ordering::Release);
    }
}

const LISTING_FIRST_WAIT: Duration = Duration::from_secs(5);
const LISTING_GAP: Duration = Duration::from_secs(5 * 60);
const PLAYER_POLL: Duration = Duration::from_secs(30);
const INI_FILES: [&str; 2] = ["Game.ini", "GameUserSettings.ini"];
const MESSAGE_GAP: Duration = Duration::from_millis(1000);
/// A big edit shouldn't push everything else out of the console.
const MAX_INI_LINES: usize = 40;
/// How long a server gets to write a new log. Going down before that means it never really started.
const NEW_LOG_WAIT: Duration = Duration::from_secs(120);
/// How a run nobody asked to end went down. `end_text` has the words for it.
const EARLY_EXIT: &str = "early exit";
const CRASHED: &str = "crash";
const CRASHED_COUNTING: &str = "crash in a countdown";
#[cfg(target_os = "linux")]
const LINUX_STOP_NOT_SAVED: &str = "The world was not saved before the game unit stopped";
const STATS_EVERY: Duration = Duration::from_secs(2);
/// Memory samples in a row over the limit (30 seconds) before a restart, so one spike doesn't cause one.
const MEMORY_SAMPLES: u32 = 15;
/// Maximum wait for another server to finish restarting.
pub(crate) const RESTART_WAIT: Duration = Duration::from_secs(14400);
const RESTART_GAVE_UP: &str = "The restart waited 4 hours for another server's restart and was skipped";
/// Give a newly restarted server time to settle before the next one stops.
const RESTART_COOLDOWN: Duration = Duration::from_secs(5);
/// A restarting server left stopped this long, with nothing queued, has given up its turn.
const RESTART_ABANDONED: Duration = Duration::from_secs(30);
/// A restart whose server has been starting this long, with no startup limit of its own, is stuck
/// and gives up its turn. The longest limit that can be chosen, so a slow boot isn't called stuck.
const RESTART_STUCK_START: Duration = Duration::from_secs(30 * 60);
/// A server still stopping, or busy with files, this long after its countdown could have ended is
/// stuck and gives up its turn.
const RESTART_STUCK: Duration = Duration::from_secs(60 * 60);
/// A kept running server that goes down before it is up, or within this of its start, counts as
/// dying straight away. The same as the wait before a timed backup trusts a new run.
const QUICK_DEATH: Duration = Duration::from_secs(15 * 60);
/// How many times in a row a kept running server may do that before it is only tried now and then.
pub(crate) const QUICK_DEATHS_MOST: u32 = 5;
/// How often it is tried from then on, as what is wrong may be put right with nobody there.
const QUICK_DEATH_RETRY: Duration = Duration::from_secs(3 * 60 * 60);

/// How long Keep running holds off after a server's `deaths`th quick death in a row: nothing after the
/// first, as one crash is often a one-off, then `wait` (as after a start that failed), doubling each
/// time for about 2.5 hours with the usual 20 minutes, then the same each time.
fn quick_death_wait(deaths: u32, wait: Duration) -> Duration {
    match deaths {
        0 | 1 => Duration::ZERO,
        n if n < QUICK_DEATHS_MOST => wait.saturating_mul(1 << (n - 2)),
        _ => wait.max(QUICK_DEATH_RETRY),
    }
}

/// "40 seconds", "12 min" or "3 h 12 min".
pub(crate) fn time_ran(seconds: u64) -> String {
    match (seconds / 3600, seconds % 3600 / 60) {
        (0, 0) if seconds == 1 => "1 second".into(),
        (0, 0) => format!("{seconds} seconds"),
        (0, minutes) => format!("{minutes} min"),
        (hours, minutes) => format!("{hours} h {minutes} min"),
    }
}

pub(crate) const NO_API_BUILD: &str = " ArkAPI doesn't support this game build yet.";
pub(crate) const WORLD_DAMAGED: &str = " Its log says the world save is damaged. Restore a backup.";

/// Whether `log` ends with the game saying that its world save is damaged, which it does as the last thing before it
/// closes. Only the end is read, as a log can be gigabytes. A player's chat line, which quotes anything, doesn't count.
fn ends_with_damaged_world(log: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    const TAIL: u64 = 8 * 1024;
    let read = || {
        let mut file = crate::ini::open_regular(log).ok()?;
        let len = file.metadata().ok()?.len();
        file.seek(SeekFrom::Start(len.saturating_sub(TAIL))).ok()?;
        let mut tail = Vec::new();
        file.take(TAIL).read_to_end(&mut tail).ok()?;
        Some(String::from_utf8_lossy(&tail).into_owned())
    };
    read().is_some_and(|tail| {
        tail.lines().any(|line| {
            // After the date and the frame: `[2026.12.23-12.44.42:980][  5]`. A chat line can have a bracket of its own.
            let mut said = line;
            while let Some((_, rest)) = said.strip_prefix('[').and_then(|said| said.split_once(']')) {
                said = rest.trim_start();
            }
            said.starts_with("ERROR!!! FAtlasSaveManager") && said.contains("SQL database is corrupt")
        })
    })
}

/// Why a run that ended at once is down. How long it `ran`, in seconds, is 0 when it isn't known.
pub(crate) fn closed_early(ran: u64) -> String {
    if ran == 0 {
        "The game closed soon after it was started.".into()
    } else {
        format!("The game closed {} after it was started.", time_ran(ran))
    }
}

fn crashed_after(ran: u64) -> String {
    if ran == 0 {
        "Crashed".into()
    } else {
        format!("Crashed after {}", time_ran(ran))
    }
}

/// What Recent and Discord say of a crash while players were counted down to a stop for `after`.
fn countdown_end_text(ran: u64, after: Option<After>) -> String {
    let (what, then) = match after {
        None | Some(After::Nothing) => ("stop", ""),
        Some(After::Update | After::UpdateRestart | After::QueueUpdateRestart | After::ApiUpdateRestart) => {
            ("update", " The update goes ahead.")
        }
        Some(_) => ("restart", " The restart goes ahead."),
    };
    let comma = if ran == 0 { "" } else { "," };
    format!("{}{comma} during its {what} countdown.{then}", crashed_after(ran))
}

/// Which of the repeating ends `text` tells of. One like it soon after is the same news, however long that run lasted.
pub(crate) fn repeated_end(text: &str) -> Option<&'static str> {
    if text.starts_with("Didn't start. The game closed ") {
        return Some(EARLY_EXIT);
    }
    let rest = text.strip_prefix("Crashed")?;
    (!rest.contains(" in a row ") && !rest.contains(" during its ")).then_some(CRASHED)
}

/// What Recent and Discord say of a run that ended by itself after `ran` seconds. `quick` as in `RunEnd`.
fn end_text(early: bool, ran: u64, auto_start: bool, quick: Option<(u32, Duration)>, no_api_build: bool, world_damaged: bool) -> String {
    if world_damaged {
        return end_text(early, ran, auto_start, quick, false, false) + WORLD_DAMAGED;
    }
    let minutes = |wait: Duration| match wait.as_secs().div_ceil(60) {
        1 => "1 minute".to_owned(),
        minutes => format!("{minutes} minutes"),
    };
    let again = match quick {
        _ if !auto_start => None,
        Some((_, wait)) if !wait.is_zero() => Some(format!(" Starting it again in {}.", minutes(wait))),
        _ => Some(" Starting it again.".to_owned()),
    };
    match quick {
        Some((deaths @ QUICK_DEATHS_MOST.., wait)) => format!(
            "Crashed {deaths} times in a row soon after starting. The next tries are {} apart.",
            minutes(wait)
        ),
        _ if early => {
            let cause = if no_api_build { NO_API_BUILD } else { "" };
            format!("Didn't start. {}{cause}{}", closed_early(ran), again.unwrap_or_default())
        }
        _ => match again {
            Some(again) => format!("{}.{again}", crashed_after(ran)),
            None => format!("{} and is stopped.", crashed_after(ran)),
        },
    }
}

/// How long before a server program that couldn't be read is tried again for its version.
const VERSION_RETRY: Duration = Duration::from_secs(10 * 60);

/// Minutes remaining when players receive each timed restart warning.
pub(crate) const TIMED_WARNINGS: [u32; 8] = [30, 15, 10, 5, 4, 3, 2, 1];
/// The first warning is also where a timed restart's countdown begins.
pub(crate) const TIMED_COUNTDOWN_MINUTES: u32 = 30;
/// Upper bound for the hourly restart interval.
pub const TIMED_HOURS_MOST: u32 = 24;

/// Counts a memory sample and says whether the server has now been over its limit (in GB, 0 is off) long enough.
fn memory_over_limit(bytes: u64, limit_gb: u32, over: &mut u32) -> bool {
    if limit_gb == 0 || bytes <= u64::from(limit_gb) << 30 {
        *over = 0;
        return false;
    }
    *over += 1;
    *over >= MEMORY_SAMPLES
}
/// Whether a running server's memory now asks for a restart. Not of one that couldn't be started again, which would
/// be asked over and over.
fn wants_memory_restart(entry: &mut crate::engine::Live, server: &Server) -> bool {
    entry.state == State::Running
        && entry.restart_wanted.is_none()
        && server.start_hold().is_none()
        && memory_over_limit(entry.memory, server.memory_restart_gb, &mut entry.memory_over)
}

const NO_NEW_LOG: &str = "No new server log after 2 minutes. If the server is running, reopen this app so it can read its state.";
/// How often the update badge is refreshed, and how long one look at Steam covers every server's badge.
const BUILD_CHECK: Duration = Duration::from_secs(10 * 60);
/// How old an answer from Steam may be when something is done because of it.
pub(crate) const BUILD_FRESH: Duration = Duration::from_secs(60);
/// Waiting updates are only installed this often, so servers aren't taken down the moment one appears.
const FIRST_UPDATE_PASS: Duration = Duration::from_millis(30000);
const UPDATE_PASS: Duration = Duration::from_millis(300000);
const UNSEAL_RETRY: Duration = Duration::from_secs(60);
pub(crate) const AUTO_START_DELAY: Duration = Duration::from_secs(15);
const QUEUE_GAP: Duration = Duration::from_millis(100);
/// How long a player's sighting may wait to be saved. Only last seen times are at risk, and saving rewrites every setting.
const PLAYER_SAVE_EVERY: Duration = Duration::from_secs(5 * 60);
/// Between two starts of Keep running, so servers down together (after a reboot) don't load their worlds all at once.
const AUTO_START_GAP: Duration = Duration::from_secs(30);
/// How long a profile backup waits for a busy folder before it is tried again, and how often: a
/// world backup can hold the saves for several minutes.
const PLAYER_RETRY: Duration = Duration::from_secs(10);
const PLAYER_TRIES: u32 = 60;
/// How soon a timed settings backup is tried again after another file task held its folder.
const SETTINGS_RETRY: Duration = Duration::from_secs(60);
/// The old five-second slow-pass threshold, with two extra tick intervals of headroom for a
/// cold log scan (bounded log read and Restart Manager) and synchronous settings reads.
const DEGRADED_AFTER: Duration = Duration::from_secs(7);
const DEGRADED: &str = "Server supervision is delayed. Its drive may be slow or not answering";
const IP_CHANGE_COUNTDOWN: u32 = 5;
const IP_CHANGE_REASON: &str = "to refresh the server listing after a public IP change";
const IP_CHECK: Duration = Duration::from_secs(10 * 60);
const API_CHECK: Duration = Duration::from_millis(1800000);

/// A thread that stays and is woken for one pass at a time. With the NVIDIA OpenGL driver loaded
/// every thread made leaves memory behind, so nothing that runs on a timer makes a thread each time.
struct Worker<J> {
    wake: mpsc::Sender<J>,
    busy: Arc<AtomicBool>,
    /// Whether a pass has panicked, which a test waiting for the pass would otherwise never see.
    #[cfg(test)]
    panicked: Arc<AtomicBool>,
}

/// Counts a supervisor thread that has ended, held by what the thread runs.
#[cfg(test)]
struct Ended(Arc<std::sync::atomic::AtomicUsize>);

#[cfg(test)]
impl Drop for Ended {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

impl<J: Send + 'static> Worker<J> {
    /// `None` when no thread could be made. The thread ends once this is dropped, after the pass
    /// it is in, and is never waited for: a drive may never return.
    fn start(name: &str, pass: impl Fn(J) + Send + 'static) -> Option<Self> {
        let (wake, jobs) = mpsc::channel();
        let busy = Arc::new(AtomicBool::new(false));
        let working = busy.clone();
        #[cfg(test)]
        let panicked = Arc::new(AtomicBool::new(false));
        #[cfg(test)]
        let failed = panicked.clone();
        thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                for job in jobs {
                    // A pass that panics neither ends the thread nor leaves it busy for good.
                    let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| pass(job)));
                    #[cfg(test)]
                    failed.fetch_or(ended.is_err(), Ordering::Release);
                    drop(ended);
                    working.store(false, Ordering::Release);
                }
            })
            .ok()?;
        Some(Self {
            wake,
            busy,
            #[cfg(test)]
            panicked,
        })
    }

    /// Whether the pass it was last woken for is still running. Nothing queues up behind one.
    fn busy(&self) -> bool {
        self.busy.load(Ordering::Acquire)
    }

    /// Only for one that isn't busy, and only its owner wakes it.
    fn wake(&self, job: J) {
        self.busy.store(true, Ordering::Release);
        // Its thread only ends once this is dropped, so there is always one to take the job.
        let _ = self.wake.send(job);
    }
}

/// A worker for this engine's passes, which holds on to the engine only while a pass runs, so the
/// engine can still be dropped.
fn engine_worker<J: Send + 'static>(
    engine: &Arc<Engine>,
    name: &str,
    pass: impl Fn(&Arc<Engine>, J) + Send + 'static,
) -> Option<Worker<J>> {
    #[cfg(test)]
    let ended = Ended(engine.supervise_ended.clone());
    #[cfg(test)]
    engine.supervise_threads.fetch_add(1, Ordering::Relaxed);
    let engine = Arc::downgrade(engine);
    Worker::start(name, move |job| {
        #[cfg(test)]
        let _ = &ended;
        if let Some(engine) = engine.upgrade() {
            pass(&engine, job);
        }
    })
}

/// A player poll: the engine, the profile and the run that is asked.
type Poll = (Weak<Engine>, usize, Server, (Option<u32>, Option<Instant>));

thread_local! {
    /// The thread a profile's own thread keeps for its player polls.
    static POLLS: std::cell::RefCell<Option<Worker<Poll>>> = const { std::cell::RefCell::new(None) };
}

struct ProfilePass {
    worker: Worker<(usize, Server, Option<DateTime<Local>>)>,
    began: Instant,
    name: String,
    degraded: bool,
}

#[derive(Default)]
pub(crate) struct Supervisor {
    profiles: HashMap<String, ProfilePass>,
    global: Option<Worker<()>>,
    queue: Option<Worker<()>>,
    history: Option<Worker<()>>,
    reporting: Option<Worker<VecDeque<Report>>>,
    reports: VecDeque<Report>,
}

struct Report {
    endpoint: String,
    name: String,
    degraded: bool,
}

impl Report {
    fn publish(self, engine: &Engine) {
        if self.degraded {
            lock(&engine.notices).push(crate::notices::Tone::Bad, &self.name, &self.endpoint, DEGRADED);
            crate::engine::write_app_log_as(crate::engine::LogLevel::Warning, &self.name, DEGRADED);
        } else {
            let mut notices = lock(&engine.notices);
            let id = notices
                .list()
                .iter()
                .find(|notice| !notice.earlier && notice.endpoint == self.endpoint && notice.text == DEGRADED)
                .map(|notice| notice.id);
            if let Some(id) = id {
                notices.dismiss(id);
            }
            drop(notices);
            crate::engine::write_app_log(&self.name, "Server supervision resumed");
        }
    }
}

impl Supervisor {
    pub(crate) fn run(mut self, engine: Weak<Engine>) {
        loop {
            let Some(engine) = engine.upgrade() else { return };
            // No join on exit: a drive may never return.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                #[cfg(test)]
                {
                    let stall = lock(&engine.pretend_scheduler_stall).clone();
                    if let Some(stall) = stall {
                        stall();
                    }
                }
                self.dispatch(&engine, Instant::now(), None);
                engine.scheduler_beats.fetch_add(1, Ordering::Relaxed);
            }));
            drop(engine);
            thread::sleep(Duration::from_secs(1));
        }
    }

    fn dispatch(&mut self, engine: &Arc<Engine>, now: Instant, wall: Option<DateTime<Local>>) {
        let servers = engine.config().servers.clone();
        self.profiles.retain(|endpoint, pass| {
            if pass.worker.busy() {
                return true;
            }
            if std::mem::take(&mut pass.degraded) {
                self.reports.push_back(Report {
                    endpoint: endpoint.clone(),
                    name: pass.name.clone(),
                    degraded: false,
                });
            }
            // A profile taken out of the list lets its thread go once its last pass is over.
            servers.iter().any(|server| server.endpoint == *endpoint)
        });
        #[cfg(test)]
        if let Some(between) = tests::AFTER_RETAIN.take() {
            between();
        }

        // Each profile has a thread of its own, so a drive that hangs holds up only that profile.
        for (index, server) in servers.into_iter().enumerate() {
            let pass = match self.profiles.entry(server.endpoint.clone()) {
                std::collections::hash_map::Entry::Occupied(pass) => pass.into_mut(),
                std::collections::hash_map::Entry::Vacant(slot) => {
                    let pass = |engine: &Arc<Engine>, (index, server, wall): (usize, Server, Option<DateTime<Local>>)| {
                        engine.watch_profile(index, &server, wall.unwrap_or_else(Local::now));
                    };
                    let Some(worker) = engine_worker(engine, "supervise profile", pass) else {
                        continue;
                    };
                    slot.insert(ProfilePass {
                        worker,
                        began: now,
                        name: String::new(),
                        degraded: false,
                    })
                }
            };
            if !pass.worker.busy() {
                // Seen over here, which is what lets the next pass begin, so a delay told of that
                // pass ends here, under the name it was told with.
                if std::mem::take(&mut pass.degraded) {
                    self.reports.push_back(Report {
                        endpoint: server.endpoint.clone(),
                        name: std::mem::take(&mut pass.name),
                        degraded: false,
                    });
                }
                pass.began = now;
                pass.name.clone_from(&server.name);
                pass.worker.wake((index, server, wall));
            } else if !pass.degraded && now.saturating_duration_since(pass.began) >= DEGRADED_AFTER {
                pass.degraded = true;
                pass.name.clone_from(&server.name);
                self.reports.push_back(Report {
                    endpoint: server.endpoint,
                    name: server.name,
                    degraded: true,
                });
            }
        }

        // Hub logging can fall back to a synchronous write. Maintenance and the queue also touch
        // disk, so give each its own slot to keep notices and session-end handling independent.
        if self.reporting.is_none() {
            self.reporting = engine_worker(engine, "supervise reports", |engine, reports: VecDeque<Report>| {
                for report in reports {
                    report.publish(engine);
                }
                engine.tell_session_stuck();
                engine.tell_ended_with_session();
            });
        }
        if let Some(reporting) = self.reporting.as_ref().filter(|worker| !worker.busy()) {
            reporting.wake(std::mem::take(&mut self.reports));
        }
        if self.global.is_none() {
            self.global = engine_worker(engine, "supervise globals", |engine, ()| engine.watch_globals());
        }
        if self.queue.is_none() {
            self.queue = engine_worker(engine, "supervise queue", |engine, ()| engine.pump_queue());
        }
        // Its own slot, as a slow history file must hold up neither restart turns nor player saves. One still
        // writing when the next minute comes lets that sample go rather than queue it.
        if self.history.is_none() && engine.history.kept() {
            self.history = engine_worker(engine, "supervise history", |engine, ()| engine.record_history());
        }
        for worker in [&self.global, &self.queue, &self.history].into_iter().flatten() {
            if !worker.busy() {
                worker.wake(());
            }
        }
    }
}

const APP_CHECK_RETRY: Duration = Duration::from_secs(5 * 60);

#[derive(Default)]
pub(crate) struct AppCheckClock {
    next: Option<Instant>,
    retry_at: Option<Instant>,
    generation: u64,
    pending_edit: bool,
    /// A manual check can join the hourly check already in flight.
    notify: bool,
    pub(crate) status: AppCheckStatus,
}

#[derive(Clone, Default, Hash)]
pub(crate) enum AppCheckStatus {
    #[default]
    Idle,
    Checking,
    Checked(DateTime<Local>, Option<String>),
    Failed(DateTime<Local>, String),
}

#[derive(Clone)]
struct AppCheck {
    project: String,
    test: bool,
    generation: u64,
    retry: bool,
}

/// Hourly update intervals expressed in minutes.
pub(crate) const UPDATE_CHECK_CHOICES: [u32; 24] = {
    let mut hours = [0; 24];
    let mut i = 0;
    while i < 24 {
        hours[i] = 60 * (i as u32 + 1);
        i += 1;
    }
    hours
};
/// Minutes of warning before an automatic update restart.
pub(crate) const UPDATE_WARN_CHOICES: [u32; 5] = [0, 5, 10, 15, 20];
/// Minutes a start may take before it counts as stuck.
pub(crate) const STARTUP_TIMEOUT_CHOICES: [u32; 6] = [5, 10, 15, 20, 25, 30];
/// A stuck start is only restarted once, and the memory of that lasts this long if it never comes up.
const STARTUP_RETRY_MEMORY: Duration = Duration::from_secs(600);

/// A player profile backup waiting for the game to write the file.
struct PlayerJob {
    due: Instant,
    saves: PathBuf,
    folder: PathBuf,
    server: String,
    owner: Option<(std::sync::Weak<Engine>, String, u64)>,
    keep: usize,
    player: String,
    id: String,
    joined: bool,
    /// How many times the folder was busy.
    tries: u32,
}

static PLAYER_JOBS: std::sync::Mutex<Vec<PlayerJob>> = std::sync::Mutex::new(Vec::new());
static PLAYER_WORKER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Adds a job unless the same player and event is already waiting, since that one reads the file later anyway.
fn queue_player_job(jobs: &mut Vec<PlayerJob>, job: PlayerJob) -> bool {
    if jobs
        .iter()
        .any(|j| j.folder == job.folder && j.id == job.id && j.joined == job.joined)
    {
        return false;
    }
    jobs.push(job);
    true
}

/// Runs the waiting jobs in order of time and ends when none are left. The flag is cleared under the
/// queue's lock, so a job added at that moment either gets seen here or starts a new worker.
fn run_player_jobs() {
    loop {
        let (job, wait) = {
            let mut jobs = lock(&PLAYER_JOBS);
            let Some(first) = (0..jobs.len()).min_by_key(|i| jobs[*i].due) else {
                PLAYER_WORKER.store(false, Ordering::Release);
                return;
            };
            let wait = jobs[first].due.saturating_duration_since(Instant::now());
            if wait.is_zero() {
                (Some(jobs.remove(first)), wait)
            } else {
                (None, wait)
            }
        };
        let Some(job) = job else {
            thread::sleep(wait);
            continue;
        };
        let (server, player) = (job.server.clone(), job.player.clone());
        // One panic mustn't end the only worker with its flag set.
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_player_job(job))) {
            Ok(Some(again)) => {
                queue_player_job(&mut lock(&PLAYER_JOBS), again);
            }
            Ok(None) => {}
            Err(_) => crate::engine::write_app_log(&server, &format!("The profile backup for {player} stopped unexpectedly")),
        }
    }
}

/// Backs up one player's profile. Gives the job back, due a little later, while another file task
/// (a world backup of the same server) holds the folders.
fn run_player_job(mut job: PlayerJob) -> Option<PlayerJob> {
    let status = if job.joined { "connect" } else { "disconnect" };
    let _claim = match crate::engine::FileClaim::backup(&[&job.saves, &job.folder]) {
        Ok(claim) => claim,
        Err(why) => {
            job.tries += 1;
            if job.tries >= PLAYER_TRIES {
                crate::engine::write_app_log(&job.server, &format!("The profile backup for {} was skipped: {why}", job.player));
                return None;
            }
            job.due = Instant::now() + PLAYER_RETRY;
            return Some(job);
        }
    };
    if let Some((engine, endpoint, generation)) = &job.owner {
        let engine = engine.upgrade()?;
        if !engine.player_backup_is_current(endpoint, *generation, &job.saves, &job.folder) {
            return None;
        }
        // Sharing checks can touch other installs. Keep them with the backup, off the profile pass.
        let index = engine.config().find_endpoint(endpoint)?;
        let profile = engine.backup_profile(index, endpoint).ok()?;
        job.keep = engine.player_keep(index, &profile);
    }
    if let Err(error) = backup::create_player(&job.saves, &job.folder, status, &job.player, &job.id, job.keep) {
        crate::engine::write_app_log(&job.server, &format!("The profile backup for {} failed: {error}", job.player));
    }
    None
}

/// How long to wait between looks for a new build. Only a server that installs updates by itself
/// has its own interval, as the others only need the badge kept fresh.
pub(crate) fn update_check_wait(server: &Server) -> Duration {
    match server.update_check_minutes {
        minutes if minutes > 0 && server.auto_update => Duration::from_secs(u64::from(minutes.clamp(60, 1440)) * 60),
        _ => BUILD_CHECK,
    }
}

impl crate::engine::Live {
    fn update_check_at(&self, server: &Server) -> Option<Instant> {
        self.next_update_check
            .or_else(|| self.last_update_check.map(|at| at + update_check_wait(server)))
    }
}

/// How often a running server's mods are compared with CurseForge.
const MOD_CHECK_EVERY: Duration = Duration::from_secs(10 * 60);
/// A server that just started is still writing its mod library, so it isn't read before this.
const MOD_CHECK_SETTLE: Duration = Duration::from_secs(5 * 60);
const MOD_PROBLEM_LOG: Duration = Duration::from_secs(60 * 60);
const MOD_REASON: &str = "to update mods";
/// How soon a mod restart waiting for another server's restart asks for its turn again.
const MOD_TURN_RETRY: Duration = Duration::from_secs(60);

type ModUpdate = crate::mods::ModUpdate;
/// Per mod id: the CurseForge file an update was for, and what was done about it.
type ModsDone = std::collections::HashMap<u64, (u64, ModStep)>;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum StepKind {
    /// Said to wait for the next start: the server isn't set to restart for it, or it isn't its turn yet.
    Waited,
    Restarted,
    /// Restarted and the old file was still loaded, or CurseForge no longer offers the mod; said once.
    Warned,
}

/// What was done about one mod update, in which server run (when it started), and the update itself.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ModStep {
    pub(crate) kind: StepKind,
    pub(crate) run: Option<Instant>,
    pub(crate) update: ModUpdate,
}

#[derive(Debug, PartialEq)]
enum ModAction {
    Restart(Vec<ModUpdate>),
    Wait(Vec<ModUpdate>),
    /// Restarted for these, yet the library still has the old file.
    Stale(Vec<ModUpdate>),
    Nothing,
}

/// The public address last confirmed by a majority of lookup services, and a different one seen once since.
static IP_WATCH: std::sync::Mutex<(Option<String>, Option<String>)> = std::sync::Mutex::new((None, None));

/// Whether servers should restart for a changed public address. Only a confirmed address counts, and a
/// new one must be seen on two checks in a row, so a connection that flaps between two addresses never restarts everything.
fn ip_change(known: &mut Option<String>, candidate: &mut Option<String>, seen: &str, confirmed: bool) -> bool {
    if !confirmed {
        return false;
    }
    match known.as_deref() {
        Some(old) if old != seen => {
            if candidate.as_deref() == Some(seen) {
                *known = Some(seen.to_string());
                *candidate = None;
                return true;
            }
            *candidate = Some(seen.to_string());
        }
        _ => {
            *known = Some(seen.to_string());
            *candidate = None;
        }
    }
    false
}

/// A settings backup's `settings_zip` mark on a server, cleared when dropped.
pub(crate) struct SettingsZip {
    engine: Arc<Engine>,
    index: usize,
    pub(crate) server: Server,
}

impl Engine {
    /// Marks the server at `index`, still with id `endpoint`, for a settings backup asked for by hand: checked
    /// and marked in one hold, so a settings upload can't write the files while they're zipped. Err, with
    /// nothing marked, when an upload, a backup or other file work on it is under way.
    pub(crate) fn reserve_settings_zip(self: &Arc<Self>, index: usize, endpoint: &str) -> Result<SettingsZip, String> {
        self.reserve_settings_zip_when(index, endpoint, None)?
            .ok_or_else(|| "The settings backup is not due".into())
    }

    fn reserve_settings_zip_when(
        self: &Arc<Self>,
        index: usize,
        endpoint: &str,
        now: Option<Instant>,
    ) -> Result<Option<SettingsZip>, String> {
        // Taken in the order removing a server takes them, so the list can't shift in between.
        let config = self.config();
        let mut live = self.live();
        let server = config
            .servers
            .get(index)
            .filter(|s| s.endpoint == endpoint)
            .ok_or(crate::engine::LIST_MOVED)?;
        let entry = live.get_mut(index).ok_or(crate::engine::LIST_MOVED)?;
        if now.is_some() && !server.settings_backup {
            entry.next_settings_backup = None;
            return Ok(None);
        }
        if !settings_backup_ready(entry) {
            return Err("A settings change, a backup or other file work is under way. Back up the settings once it finishes".into());
        }
        let next_due = if let Some(now) = now {
            let interval = Duration::from_secs(
                u64::from(
                    server
                        .settings_backup_minutes
                        .clamp(*backup::SETTINGS_MINUTES.start(), *backup::SETTINGS_MINUTES.end()),
                ) * 60,
            );
            let next = entry.next_settings_backup.get_or_insert(now + interval);
            *next = (*next).min(now + interval);
            if *next > now {
                return Ok(None);
            }
            Some(now + interval)
        } else {
            None
        };
        let server = crate::engine::active_data_profile(server, entry)?.unwrap_or_else(|| server.clone());
        if let Some(next) = next_due {
            entry.next_settings_backup = Some(next);
        }
        entry.settings_zip = true;
        Ok(Some(SettingsZip {
            engine: self.clone(),
            index,
            server,
        }))
    }
}

fn settings_backup_ready(entry: &crate::engine::Live) -> bool {
    matches!(entry.state, State::Stopped | State::Running) && !entry.writing_settings && !entry.backing_up && !entry.settings_zip
}

impl Drop for SettingsZip {
    fn drop(&mut self) {
        if let Some(entry) = self.engine.live().get_mut(self.index) {
            entry.settings_zip = false;
        }
    }
}

/// Why a wild dino wipe asked for from outside was refused, when the server isn't running.
pub(crate) const NOT_RUNNING: &str = "The server isn't running";
const WIPE_WAITS: &str =
    "A backup or a settings change is under way, and the wild dinos are only cleared after a backup. Try again once it finishes";

/// Only a running server that has settled, with nothing else going on, is looked at.
fn mod_check_ready(state: State, backing_up: bool, started: Option<Instant>, now: Instant) -> bool {
    state == State::Running && !backing_up && started.is_some_and(|at| now.duration_since(at) >= MOD_CHECK_SETTLE)
}

/// Whether what was done about a mod is still remembered after a look. Only proof that the file
/// is installed lets it go, and never within the run it was found in: servers sharing an install
/// share its library, so another server's restart can update it while this one runs the old file.
fn still_pending(id: u64, latest: u64, step: &ModStep, scan: &crate::mods::ModScan, run: Option<Instant>) -> bool {
    // A file CurseForge withdrew (going back to an older one) isn't waited for any more.
    if latest > 0 && scan.offered.get(&id).is_none_or(|offered| *offered < latest) {
        return false;
    }
    match scan.updates.iter().find(|update| update.id == id) {
        // A newer file on CurseForge starts afresh.
        Some(update) => update.latest == latest,
        None if step.run == run => true,
        None => scan.installed.get(&id).is_none_or(|have| *have < latest),
    }
}

/// Checked under the lock that starts the stop: still Running the run that was looked at, and no
/// Restart all waiting, which keeps its game update and loads the mod at its start anyway.
fn mod_restart_allowed(entry: &crate::engine::Live, run: Option<Instant>) -> bool {
    entry.state == State::Running && entry.started == run && entry.bulk_restart.is_none()
}

/// What to do about the mod updates found, and which mods CurseForge no longer offers, said once and
/// never restarted for. `updates` is None when CurseForge or the library couldn't be read, `allowed`
/// is whether a restart may happen now, mods in `dev` are only noted, and `run` is when this run began.
fn mod_action(
    updates: Option<&[ModUpdate]>,
    done: &ModsDone,
    ready: bool,
    allowed: bool,
    dev: &[u64],
    run: Option<Instant>,
) -> (Vec<ModUpdate>, ModAction) {
    let Some(found) = updates.filter(|_| ready) else {
        return (Vec::new(), ModAction::Nothing);
    };
    let kind = |update: &ModUpdate| {
        done.get(&update.id)
            .filter(|(latest, _)| *latest == update.latest)
            .map(|(_, step)| step.kind)
    };
    // Found in this run and not loaded yet, even if a shared library says it's there now.
    let pending = done
        .values()
        .filter(|(_, step)| step.kind == StepKind::Waited && step.run == run && !found.iter().any(|update| update.id == step.update.id));
    let updates: Vec<ModUpdate> = found.iter().cloned().chain(pending.map(|(_, step)| step.update.clone())).collect();
    let gone = updates
        .iter()
        .filter(|update| update.gone && kind(update).is_none())
        .cloned()
        .collect();
    let live = || updates.iter().filter(|update| !update.gone);
    let restart: Vec<_> = live()
        .filter(|update| allowed && !dev.contains(&update.id) && matches!(kind(update), None | Some(StepKind::Waited)))
        .cloned()
        .collect();
    if !restart.is_empty() {
        return (gone, ModAction::Restart(restart));
    }
    let wait: Vec<_> = live().filter(|update| kind(update).is_none()).cloned().collect();
    if !wait.is_empty() {
        return (gone, ModAction::Wait(wait));
    }
    // A restart whose countdown was called off leaves the same run going, which isn't a failed restart.
    let restarted_before = |update: &ModUpdate| {
        done.get(&update.id)
            .is_some_and(|(latest, step)| *latest == update.latest && step.kind == StepKind::Restarted && step.run != run)
    };
    let stale: Vec<_> = found
        .iter()
        .filter(|update| !update.gone && restarted_before(update))
        .cloned()
        .collect();
    (
        gone,
        if stale.is_empty() {
            ModAction::Nothing
        } else {
            ModAction::Stale(stale)
        },
    )
}

/// A planned restart whose countdown begins within this one's length and 10 minutes loads the mod anyway.
fn planned_restart_soon(countdown_begins_in: Option<Duration>, warn_minutes: u32) -> bool {
    countdown_begins_in.is_some_and(|left| left <= Duration::from_secs((u64::from(warn_minutes) + 10) * 60))
}

/// True when a start has run past its limit without finishing and hasn't been restarted for it yet.
fn startup_stuck(state: State, running_for: Option<Duration>, limit_minutes: u32, restarted: bool) -> bool {
    limit_minutes > 0
        && !restarted
        && state == State::Starting
        && running_for.is_some_and(|age| age >= Duration::from_secs(u64::from(limit_minutes) * 60))
}

/// Seconds into a run when the timed restart happens: a whole number of intervals, and never so
/// soon that the countdown can't be given in full (only matters when the setting is turned on or
/// changed after the server has been up a while). None when the setting is off.
pub(crate) fn timed_restart_after(elapsed: Duration, hours: u32) -> Option<Duration> {
    if hours == 0 {
        return None;
    }
    let interval = u64::from(hours.min(TIMED_HOURS_MOST)) * 3600;
    let lead = u64::from(TIMED_COUNTDOWN_MINUTES) * 60;
    let intervals = (elapsed.as_secs() + lead).div_ceil(interval).max(1);
    Some(Duration::from_secs(interval * intervals))
}

/// True once a timed restart's countdown should begin, `left` being the time to the restart.
fn timed_countdown_due(left: Duration) -> bool {
    left <= Duration::from_secs(u64::from(TIMED_COUNTDOWN_MINUTES) * 60)
}

/// What the server log says about a start that is still being waited for: whole minutes so far
/// and minutes left, once per new minute. None when nothing is due.
fn startup_progress(state: State, running_for: Option<Duration>, limit_minutes: u32, restarted: bool, noted: u32) -> Option<(u32, u32)> {
    if state != State::Starting || restarted || limit_minutes == 0 {
        return None;
    }
    let minutes = u32::try_from(running_for?.as_secs() / 60).unwrap_or(u32::MAX);
    (minutes > noted && minutes < limit_minutes).then(|| (minutes, limit_minutes - minutes))
}

/// Show hours only when the countdown lasts at least an hour.
pub fn clock_text(left: Duration) -> String {
    let seconds = left.as_secs();
    if seconds >= 3600 {
        format!("{:02}:{:02}:{:02}", seconds / 3600, seconds / 60 % 60, seconds % 60)
    } else {
        format!("{:02}:{:02}", seconds / 60, seconds % 60)
    }
}

/// Most of the server log taken in one look.
const MAX_LOG_READ: u64 = 1 << 20;
const MAX_LOG_RECORDS: usize = 1024;

/// Where the last whole line in a read ends. A full read with no line break in it is taken whole,
/// or the log would never move on.
fn whole_lines_end(bytes: &[u8]) -> Option<usize> {
    bytes
        .iter()
        .rposition(|b| *b == b'\n')
        .or_else(|| (bytes.len() as u64 >= MAX_LOG_READ).then(|| bytes.len() - 1))
}

/// True when a server went down while still starting, and soon enough that it can't have got going.
fn exited_early(state: State, started: Option<Instant>) -> bool {
    state == State::Starting && started.is_some_and(|at| at.elapsed() < NEW_LOG_WAIT)
}

/// Lets a stop request cut adoption short between servers, and shows how far it got, so the daemon can
/// answer SIGTERM during a long adoption and tell systemd it is still moving (LINUX_RELEASE_PLAN.md
/// "Hub restarts keep intent"). The default never stops.
#[derive(Default)]
pub(crate) struct Adoption {
    stop: Option<&'static std::sync::atomic::AtomicBool>,
    looked_at: std::sync::atomic::AtomicUsize,
    total: std::sync::atomic::AtomicUsize,
    cancelled: std::sync::atomic::AtomicBool,
}

impl Adoption {
    #[cfg_attr(not(all(target_os = "linux", feature = "headless")), allow(dead_code))]
    pub(crate) fn until(stop: &'static std::sync::atomic::AtomicBool) -> Self {
        Self {
            stop: Some(stop),
            ..Self::default()
        }
    }

    fn stopping(&self) -> bool {
        let stop = self.stop.is_some_and(|stop| stop.load(Ordering::Relaxed));
        if stop {
            self.cancelled.store(true, Ordering::Relaxed);
        }
        stop
    }

    fn looked(&self) {
        self.looked_at.fetch_add(1, Ordering::Relaxed);
    }

    /// Whether a stop came before every server was looked at. Servers not reached were left as they were.
    pub(crate) fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    /// Steps taken so far and in all: each server is looked at twice, once for its processes and once to adopt it.
    #[cfg_attr(not(all(target_os = "linux", feature = "headless")), allow(dead_code))]
    pub(crate) fn progress(&self) -> (usize, usize) {
        (self.looked_at.load(Ordering::Relaxed), self.total.load(Ordering::Relaxed))
    }
}

impl Engine {
    /// Looks for the certificates the game needs, once, away from the window.
    pub(crate) fn check_certificates(self: &Arc<Self>) {
        if !self.config().check_certificates {
            return;
        }
        let engine = self.clone();
        thread::spawn(move || *lock(&engine.missing_certs) = certs::missing());
    }

    /// Picks up servers left running by a previous session of this app.
    #[cfg(test)]
    pub(crate) fn adopt_running(&self) {
        self.adopt_running_with(&Adoption::default());
    }

    /// Picks up servers left running by a previous session of this app, until `adoption` is told to stop.
    pub(crate) fn adopt_running_with(&self, adoption: &Adoption) {
        self.adopt_running_selected(adoption, None);
    }

    fn adopt_running_selected(&self, adoption: &Adoption, only: Option<usize>) {
        let servers = self.config().servers.clone();
        adoption.total.store(servers.len() * 2, Ordering::Relaxed);
        let mut running = Vec::with_capacity(servers.len());
        for (index, server) in servers.iter().enumerate() {
            if adoption.stopping() {
                return;
            }
            running.push(if server.folder.trim().is_empty() || only.is_some_and(|only| only != index) {
                Vec::new()
            } else {
                #[cfg(target_os = "linux")]
                {
                    crate::linux::game::adopted_game(server)
                        .map(|game| game.pid())
                        .into_iter()
                        .collect()
                }
                #[cfg(not(target_os = "linux"))]
                {
                    crate::process::running_ids(&server.server_exe())
                }
            });
            adoption.looked();
        }
        let mut candidates: std::collections::HashMap<_, _> = running
            .iter()
            .flatten()
            .copied()
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .filter_map(|pid| {
                let process = Process::open_or_watch(pid).filter(Process::alive)?;
                let port = process.command_line().as_deref().and_then(named_port);
                Some((pid, (process.created(), port, process)))
            })
            .collect();
        let records: Vec<_> = servers
            .iter()
            .zip(&running)
            .map(|(s, pids)| (!pids.is_empty()).then(|| launch::launch_record_contents(s)).flatten())
            .collect();
        let sharing: Vec<_> = servers
            .iter()
            .enumerate()
            .map(|(i, server)| {
                let others: Vec<_> = servers
                    .iter()
                    .enumerate()
                    .filter(|(j, s)| *j != i && !s.folder.trim().is_empty())
                    .map(|(j, s)| (j, s.folder.clone()))
                    .collect();
                !install_twins(&others, server).is_empty()
                    || running[i]
                        .iter()
                        .any(|pid| running.iter().enumerate().any(|(j, pids)| j != i && pids.contains(pid)))
            })
            .collect();
        let mut matches = Vec::with_capacity(servers.len());
        for (index, server) in servers.iter().enumerate() {
            #[cfg(target_os = "linux")]
            {
                let _ = server;
                matches.push([running[index].clone(), Vec::new(), Vec::new()]);
            }
            #[cfg(not(target_os = "linux"))]
            {
                let record = records[index].as_ref().map(|(run, _, _)| *run);
                matches.push(reconnect_row(server, &running[index], record, sharing[index], |pid| {
                    candidates.get(&pid).map(|(created, named, _)| (*created, *named))
                }));
            }
        }
        let assignments = reconnect_assignments(&matches);
        let mut adopted_logs: Vec<PathBuf> = Vec::new();
        for (index, server) in servers.iter().enumerate() {
            if only.is_some_and(|only| only != index) {
                continue;
            }
            // Servers not reached are left exactly as they are: running, with their locks and one-shots.
            if adoption.stopping() {
                return;
            }
            adoption.looked();
            #[cfg(not(target_os = "linux"))]
            let copies = running[index].len();
            // Linux adopts from the profile's own unit, but a sibling profile's game on this install
            // still holds its settings files, so every copy of the program counts here.
            #[cfg(target_os = "linux")]
            let copies = crate::process::running_ids(&server.server_exe()).len();
            let Some((created, _, process)) = assignments[index]
                .and_then(|pid| candidates.remove(&pid))
                .filter(|(_, _, p)| p.alive() && p.runs(&server.server_exe()))
            else {
                if only.is_some() {
                    continue;
                }
                // A crash or a closed app can leave the lock behind. While a copy of this program
                // still runs, the lock may be its own: every server of one install shares its settings.
                if server.lock_ini && !server.folder.trim().is_empty() && copies == 0 {
                    crate::ini::set_locked(&server.ini_dir(), false);
                }
                #[cfg(target_os = "linux")]
                if running[index].is_empty() {
                    crate::linux::game::report_stop_failure(&server.endpoint, None, || {
                        self.profile_failure(index, server, LINUX_STOP_NOT_SAVED);
                    });
                }
                self.end_unseen_one_shots(index, server);
                continue;
            };
            #[cfg(target_os = "linux")]
            let pid = process.pid();
            let started_ago = process.age();
            // Without a readable command line, the line this app kept when it started this very
            // process (same id and creation time); failing that, the settings are only a guess. The
            // record leaves passwords out, so one that matches the settings but for those is theirs.
            let recorded = || {
                let ((pid, when), line, _) = records[index].as_ref()?;
                if *pid != process.pid() || Some(*when) != created {
                    return None;
                }
                let ours = launch::arguments(server);
                Some(if *line == launch::without_secrets(&ours) {
                    ours
                } else {
                    line.clone()
                })
            };
            let real_line = process
                .command_line()
                .and_then(|line| launch::observed_arguments(&line).map(|_| launch::adopted_line(&line, server)))
                .or_else(recorded);
            #[cfg(target_os = "linux")]
            let real_line = crate::linux::game::adopted_line(&server.endpoint, &process).or(real_line);
            let guessed = real_line.is_none();
            let applied_line = real_line.unwrap_or_else(|| launch::arguments(server));
            let adopted_mode = records[index]
                .as_ref()
                .filter(|((id, when), _, _)| *id == process.pid() && Some(*when) == created)
                .map(|(_, _, mode)| *mode)
                .unwrap_or_default();
            let reattached = created
                .filter(|_| !guessed && adopted_mode != crate::engine::ApiMode::Unknown)
                .and_then(|when| self.reattach_review(server, (process.pid(), when), &applied_line, adopted_mode));
            #[cfg(feature = "desktop")]
            let plugin_launch = reattached.and_then(|id| self.reattached_loader_start(id));
            #[cfg(target_os = "linux")]
            {
                let use_cpu = self.config().use_cpu_settings;
                if let Err(error) = crate::linux::game::recover_record(server, &process, &applied_line, guessed, use_cpu) {
                    self.profile_note(index, server, format!("Could not recover the game unit's launch record: {error}"));
                }
            }
            let recovery_run = if guessed {
                None
            } else {
                crate::engine::RunFiles::capture(server, &applied_line)
            };
            // The log says how far the server got and who's on, without repeating any alerts. Only its
            // own: with profiles sharing the install, one another was given, or that was opened before
            // this process began, is not.
            let log = if sharing[index] {
                shared_install_log(server, &process, copies, &adopted_logs)
            } else {
                server.current_log()
            };
            adopted_logs.extend(Some(log.clone()).filter(|log| !log.as_os_str().is_empty()));
            let log_real = if log.as_os_str().is_empty() {
                PathBuf::new()
            } else {
                real_log(&log)
            };
            let ((ready, players, length, closing), mark) = crate::ini::open_regular(&log)
                .map(|mut file| {
                    let replay = logwatch::replay_file(&log, BufReader::new(&mut file));
                    let mark = LogMark::read(&mut file, replay.2).ok();
                    (replay, mark)
                })
                .unwrap_or_default();
            let applied_ini = launch::ini_stamps(server);
            let settings = crate::ini::read_existing(&server.ini_dir().join("GameUserSettings.ini"));
            let dynamic_urls = settings.as_ref().map_or(true, |text| launch::has_own_live_urls(text));
            let settings = settings.unwrap_or_default();
            lock(&self.old_ports).extend(launch::local_port(&settings));
            // Its console port is in the settings file it was started with, unless its line names one.
            let ini_rcon = crate::ini::get(&settings, "ServerSettings", "RCONPort")
                .and_then(|port| port.trim().parse::<u16>().ok())
                .filter(|port| *port > 0);
            let named_rcon = launch::effective_line(
                &applied_line,
                &Server {
                    rcon_port: 0,
                    ..server.clone()
                },
            )
            .rcon_port;
            // A shared INI cannot identify which port an older overlapping run actually loaded.
            let verified_console = !guessed && (named_rcon != 0 || (copies == 1 && ini_rcon.is_some()));
            let run_binds = launch::Effective {
                guessed,
                ..launch::effective_line(
                    &applied_line,
                    &Server {
                        rcon_port: ini_rcon.unwrap_or(server.rcon_port),
                        ..server.clone()
                    },
                )
            };
            let run_password = verified_console
                .then(|| crate::ini::get(&settings, "ServerSettings", "ServerAdminPassword"))
                .flatten();
            #[cfg(target_os = "linux")]
            let stop_noted = crate::linux::game::stop_state(&server.endpoint, &process).asked;
            {
                let config = self.config();
                let mut live = self.live();
                let Some(entry) = live.get_mut(index).filter(|entry| {
                    config.servers.get(index).is_some_and(|current| current.endpoint == server.endpoint)
                        && (only.is_none() || (entry.state == State::Stopped && entry.process.is_none() && !entry.launching))
                }) else {
                    continue;
                };
                entry.process = Some(process);
                #[cfg(target_os = "linux")]
                {
                    entry.exit_asked = stop_noted;
                }
                entry.run_generation += 1;
                entry.api_mode = adopted_mode;
                entry.review_attempt = reattached;
                #[cfg(feature = "desktop")]
                {
                    entry.plugin_launch = plugin_launch;
                }
                entry.api_watch = Default::default();
                entry.api_warning = None;
                let up = ready || length == 0 || !run_binds.rcon_enabled;
                // The timed restart counts from when Windows started the game, not from this app's start.
                entry.timed_since = started_ago
                    .filter(|_| up && !closing)
                    .and_then(|age| Instant::now().checked_sub(age));
                entry.state = if closing {
                    State::Stopping
                } else if up {
                    State::Running
                } else {
                    State::Starting
                };
                entry.adopted = !up && !closing;
                entry.game_seen = true;
                entry.players = players;
                entry.started = Some(Instant::now());
                entry.guessed_line_run = entry.started.filter(|_| guessed);
                entry.log_pos = length;
                entry.log_marks.clear();
                if let Some(mark) = mark {
                    entry.log_marks.insert(log.clone(), mark);
                }
                entry.log_path = log;
                entry.log_real = log_real;
                // Worked out above, as reading the disk under `live` would hold up the window.
                entry.applied_line = applied_line;
                entry.recovery_run = recovery_run;
                entry.applied_ini = applied_ini;
                entry.dynamic_urls_at_launch = dynamic_urls;
                entry.run_binds = Some(run_binds);
                entry.run_password = run_password;
                entry.run_world = crate::engine::active_data_profile(server, entry)
                    .ok()
                    .flatten()
                    .filter(Server::safe_map)
                    .map(|active| active.saves_dir().join(format!("{}.ark", active.map)));
                entry.note("Reconnected to a server that was already running");
                if guessed {
                    entry.note("Its command line couldn't be read, so the ports and address it uses are taken from its settings and may be wrong until it restarts");
                }
            }
            #[cfg(target_os = "linux")]
            if let Some(created) = created {
                self.one_shots_passed_by(&server.endpoint, (pid, created));
            }
            self.adopt_one_shots(index, server);
            self.note_world(server, true);
        }
    }

    fn watch_profile(self: &Arc<Self>, index: usize, server: &Server, wall: DateTime<Local>) {
        #[cfg(test)]
        {
            let disk = lock(&self.pretend_supervise_disk).clone();
            if let Some(disk) = disk {
                disk(server);
            }
        }
        if !self.profile_at(index, server) {
            return;
        }
        self.tail_log(index, server);
        self.watch_process(index, server);
        #[cfg(target_os = "linux")]
        if self.state_of(index) == Some(State::Stopped) && crate::linux::game::adopted_game(server).is_some() {
            self.adopt_running_selected(&Adoption::default(), Some(index));
        }
        self.settle_down_mark(index, &server.endpoint, Instant::now());
        self.finish_one_shots(index, server);
        self.run_schedules_at(index, server, wall);
        self.send_messages(index, server, wall);
        self.wipe_dinos(index, server);
        self.back_up_settings(index, server);
        self.push_live_settings(index, server, wall);
        self.check_for_update(index, server);
        self.check_mod_updates(index, server);
        self.watch_api_cache(index, server);
        self.watch_startup(index, server);
        self.run_bulk_restart(index, server);
        self.check_api(index, server);
        #[cfg(feature = "desktop")]
        self.monitor_api_health(index, server);
        self.auto_start(index, server);
        self.check_version(index, server);
        self.watch_ini(index, server);
        self.check_world_folder(index, server);
        self.check_listing(index, server);
    }

    fn watch_globals(self: &Arc<Self>) {
        self.stop_stuck_fetch();
        // Copies can hold the queue worker for minutes. Keep CPU readings
        // recent so every completed copy doesn't reset admission to three.
        if self.queue_busy.load(Ordering::Relaxed) || self.tracking_loads() {
            self.sample_start_memory();
            self.observe_loads();
        }
        #[cfg(test)]
        {
            let step = lock(&self.pretend_supervise_globals).clone();
            if let Some(step) = step {
                step();
            }
        }
        self.release_restart_hold();
        self.save_players_when_due();
        self.back_up_ahead();
        self.check_public_ip();
        // Only the desktop presents app updates. Tests drive check completion directly.
        if cfg!(all(feature = "desktop", not(test))) {
            self.run_app_check(false);
        }
        self.retry_sealed_soon();
    }

    /// Notes every running server's players, CPU and memory once a minute for its history, and lets go of the
    /// history of removed servers. Read under the locks, written after they are let go.
    pub(crate) fn record_history(&self) {
        let sampling = self.history.due(Instant::now());
        if !sampling && !self.history.forgetting() {
            return;
        }
        let samples = if sampling { self.history_samples() } else { Vec::new() };
        self.write_history(&samples);
    }

    pub(crate) fn write_history(&self, samples: &[(String, crate::history::Sample)]) {
        if !self.history.kept() {
            return;
        }
        self.history.record_configured(Utc::now().timestamp(), samples, || {
            let configured: std::collections::HashSet<_> = self.config().servers.iter().map(|s| s.endpoint.clone()).collect();
            move |endpoint| configured.contains(endpoint)
        });
    }

    /// Servers with a game process, by their permanent id. One with no id has only its place in the list, which
    /// another takes when it is removed, so it is left out.
    fn history_samples(&self) -> Vec<(String, crate::history::Sample)> {
        let config = self.config();
        let live = self.live();
        config
            .servers
            .iter()
            .zip(live.iter())
            .filter(|(server, entry)| {
                !server.endpoint.is_empty() && matches!(entry.state, State::Starting | State::Running | State::Stopping)
            })
            .map(|(server, entry)| {
                let sample = crate::history::Sample {
                    players: u32::try_from(entry.players.len()).unwrap_or(u32::MAX),
                    cpu: entry.cpu,
                    memory: entry.memory,
                };
                (server.endpoint.clone(), sample)
            })
            .collect()
    }

    fn profile_at(&self, index: usize, server: &Server) -> bool {
        self.config()
            .servers
            .get(index)
            .is_some_and(|stored| stored.endpoint == server.endpoint)
    }

    pub(crate) fn with_profile_live<R>(
        &self,
        index: usize,
        server: &Server,
        work: impl FnOnce(&mut crate::engine::Live) -> R,
    ) -> Option<R> {
        let config = self.config();
        config.servers.get(index).filter(|stored| stored.endpoint == server.endpoint)?;
        self.live().get_mut(index).map(work)
    }

    fn profile_note(&self, index: usize, server: &Server, line: impl Into<String>) {
        let line = line.into();
        if self.with_profile_live(index, server, |entry| entry.note(&line)).is_some() {
            crate::engine::write_app_log(&server.name, &line);
        }
    }

    fn profile_failure(&self, index: usize, server: &Server, text: &str) -> bool {
        let at = Local::now();
        if self
            .with_profile_live(index, server, |entry| {
                entry.note(text);
                entry.last_failure = Some((at, text.to_owned()));
            })
            .is_none()
        {
            return false;
        }
        let fresh = self.notify(Some(server), crate::notices::Tone::Bad, text);
        self.toast_only_with(crate::notices::Tone::Bad, format!("{}: {text}", server.name));
        if fresh {
            self.alert(server, Alert::Failed, Some(text), Tone::Leave);
        }
        fresh
    }

    /// Once the session goes on after all, tells which servers ended with it and that nothing brings back.
    fn tell_ended_with_session(&self) {
        if self.session_ending() {
            return;
        }
        let ended: Vec<(usize, Server)> = {
            let config = self.config();
            let mut live = self.live();
            config
                .servers
                .iter()
                .zip(live.iter_mut())
                .enumerate()
                .filter_map(|(index, (server, entry))| {
                    // Asked again once what is done to it meanwhile is over.
                    if matches!(entry.state, State::Busy | State::Updating | State::Installing) {
                        return None;
                    }
                    let planned = entry.after_stop || entry.start_retry.is_some() || server.auto_start;
                    (std::mem::take(&mut entry.ended_with_session) && entry.state == State::Stopped && !planned)
                        .then(|| (index, server.clone()))
                })
                .collect()
        };
        for (index, server) in ended {
            if self.waiting_for(index).is_none_or(|plan| plan == "update") {
                self.profile_failure(
                    index,
                    &server,
                    "It ended while Windows was shutting down or signing out, which hasn't happened, so it is still down",
                );
            }
        }
    }

    /// Tries what Windows couldn't open again about once a minute, off this tick as Windows may take its time.
    fn retry_sealed_soon(self: &Arc<Self>) {
        let due = {
            let mut next = lock(&self.next_unseal);
            let due = next.is_none_or(|at| Instant::now() >= at)
                && self
                    .config()
                    .servers
                    .iter()
                    .any(|server| !server.kept.is_empty() || !server.missing_secrets.is_empty());
            if due {
                *next = Some(Instant::now() + UNSEAL_RETRY);
            }
            due
        };
        if due && !self.unsealing.swap(true, Ordering::AcqRel) {
            let engine = self.clone();
            thread::spawn(move || {
                let _busy = ClearWhenDropped(engine.clone(), |e| &e.unsealing);
                engine.retry_sealed();
            });
        }
    }

    /// Saves the players seen, away from this thread: a save rewrites the whole settings file.
    fn save_players_when_due(self: &Arc<Self>) {
        let due = lock(&self.players_unsaved)
            .take_if(|since| since.elapsed() >= PLAYER_SAVE_EVERY)
            .is_some();
        if due {
            self.save_soon();
        }
    }

    /// Switches off the options that apply to one start only, once a run whose launch line passed
    /// them is up. Once per run, so one ticked again while it runs is kept for the next start.
    fn finish_one_shots(self: &Arc<Self>, index: usize, server: &Server) {
        let due = self
            .live()
            .get(index)
            .is_some_and(|entry| entry.state == State::Running && entry.one_shot_run != Some(entry.run_generation));
        if due && self.consume_one_shots(index, server) {
            self.save_soon();
        }
    }

    /// Keeps on disk which one-time switches a start is about to pass, so that start switches them off
    /// even if this app closes meanwhile. When that can't be kept, a start without them: one run again
    /// after a crash is worse than one that waits. None passes the server as it is.
    pub(crate) fn pass_one_shots(&self, index: usize, server: &Server) -> Option<Server> {
        // The start before this one ended without being judged, so what it passed isn't passed again.
        if self.end_unseen_one_shots(index, server) {
            let now = self.server(index).filter(|now| now.endpoint == server.endpoint)?;
            let left = Server {
                wipe_tinker_exploit: now.wipe_tinker_exploit,
                wipe_tinker_exploit_no_dinos: now.wipe_tinker_exploit_no_dinos,
                clear_item_traits: now.clear_item_traits,
                ..server.clone()
            };
            return Some(self.pass_one_shots(index, &left).unwrap_or(left));
        }
        let flags = launch::armed_one_shots(server);
        let mut config = self.config();
        let mine = |config: &crate::config::Config, id: &String| config.servers.iter().any(|s| s.endpoint == *id);
        let mut runs = std::mem::take(&mut config.one_shot_runs);
        runs.retain(|id, _| *id != server.endpoint && mine(&config, id));
        config.one_shot_runs = runs;
        if flags.is_empty() {
            return None;
        }
        config.one_shot_runs.insert(
            server.endpoint.clone(),
            crate::config::OneShotRun {
                flags,
                ..Default::default()
            },
        );
        drop(config);
        let error = self.try_save().err()?;
        self.config().one_shot_runs.remove(&server.endpoint);
        self.fail(
            Some(index),
            &format!(
                "Started without its one-time wipe, which stays on for the next start, as that couldn't be kept on disk first: {error}"
            ),
        );
        Some(Server {
            wipe_tinker_exploit: false,
            wipe_tinker_exploit_no_dinos: false,
            clear_item_traits: false,
            ..server.clone()
        })
    }

    /// The process a start that passed one-time switches runs as, once it's known.
    pub(crate) fn one_shots_passed_by(&self, endpoint: &str, (pid, created): (u32, u64)) {
        match self.config().one_shot_runs.get_mut(endpoint).filter(|run| !run.cleared) {
            Some(run) => (run.pid, run.created) = (pid, created),
            None => return,
        }
        self.save();
    }

    /// That start ended before its game was up, so its switches stay on for the next. Without `ended`, only
    /// one that never got as far as a process: one that did is judged by its end, or by the next start.
    pub(crate) fn forget_one_shots(&self, endpoint: &str, ended: bool) {
        let forgotten = {
            let mut config = self.config();
            let unused = config
                .one_shot_runs
                .get(endpoint)
                .is_some_and(|run| !run.cleared && (ended || run.pid == 0));
            unused && config.one_shot_runs.remove(endpoint).is_some()
        };
        if forgotten {
            self.save();
        }
    }

    /// A run taken over as it closes was up, which the watch over it won't see.
    fn adopt_one_shots(&self, index: usize, server: &Server) {
        if self.state_of(index) == Some(State::Stopping) && self.consume_one_shots(index, server) {
            self.save();
        }
    }

    /// A start that was never seen to come up, with no run of it left to look at: it may have run its
    /// switches, and running them again is worse than not at all. Says whether there was one.
    fn end_unseen_one_shots(&self, index: usize, server: &Server) -> bool {
        let ran = {
            let mut config = self.config();
            let Some(run) = config.one_shot_runs.get(&server.endpoint).filter(|run| !run.cleared) else {
                return false;
            };
            // No game was seen. While its unit is still starting, nothing can be judged yet.
            #[cfg(target_os = "linux")]
            if run.pid == 0 && crate::linux::game::unit_running(&server.endpoint) {
                return false;
            }
            // They stay armed unless game-run gave them to the runner while this app was away.
            #[cfg(target_os = "linux")]
            if run.pid == 0 && !crate::linux::game::one_shots_given(&server.endpoint) {
                config.one_shot_runs.remove(&server.endpoint);
                drop(config);
                self.save();
                return false;
            }
            let mut line = run.flags.join(" ");
            config.one_shot_runs.remove(&server.endpoint);
            config
                .servers
                .get_mut(index)
                .filter(|s| s.endpoint == server.endpoint)
                .map(|stored| launch::clear_one_shots(stored, &mut line))
                .unwrap_or_default()
        };
        self.save();
        self.tell_one_shots(index, server, &ran, false);
        true
    }

    /// Switches off the one-time switches the run at `index`, now up, passed. Says whether anything needs
    /// saving. A run that already had them switched off leaves one ticked since for the next start. One
    /// this app kept nothing of, as from an older version, counts as having passed what its line carries,
    /// or could.
    fn consume_one_shots(&self, index: usize, server: &Server) -> bool {
        let (ran, proven) = {
            let mut config = self.config();
            let config = &mut *config;
            let Some(stored) = config.servers.get_mut(index).filter(|s| s.endpoint == server.endpoint) else {
                return false;
            };
            let mut live = self.live();
            let Some(entry) = live.get_mut(index) else { return false };
            entry.one_shot_run = Some(entry.run_generation);
            let process = entry.process.as_ref().and_then(|process| Some((process.pid(), process.created()?)));
            let known = config
                .one_shot_runs
                .get(&server.endpoint)
                .filter(|run| process == Some((run.pid, run.created)));
            let guessed = entry.guessed_line_run.is_some() && entry.guessed_line_run == entry.started;
            let (proven, cleared) = (!guessed || known.is_some(), known.is_some_and(|run| run.cleared));
            let mut passed = known
                .filter(|_| guessed)
                .map_or_else(|| entry.applied_line.clone(), |run| run.flags.join(" "));
            let ran = if cleared {
                Vec::new()
            } else {
                launch::clear_one_shots(stored, &mut passed)
            };
            let line = entry.applied_line.clone();
            launch::clear_one_shots(&mut stored.clone(), &mut entry.applied_line);
            if cleared || line == entry.applied_line && !config.one_shot_runs.contains_key(&server.endpoint) {
                return false;
            }
            let run = config.one_shot_runs.entry(server.endpoint.clone()).or_default();
            (run.pid, run.created) = process.unwrap_or_default();
            run.cleared = true;
            (ran, proven)
        };
        self.tell_one_shots(index, server, &ran, proven);
        true
    }

    fn tell_one_shots(&self, index: usize, server: &Server, ran: &[&str], proven: bool) {
        if !ran.is_empty() {
            let text = format!(
                "{} on this start and was switched off: {}",
                if proven { "Ran" } else { "May have run" },
                ran.join(", ")
            );
            self.profile_note(index, server, text.as_str());
            self.notify(Some(server), crate::notices::Tone::Info, &text);
        }
    }

    /// Runs the next queued action, each one waiting for the one before it to finish.
    pub(crate) fn pump_queue(self: &Arc<Self>) {
        // What waits keeps its turn, and goes on one by one when Windows doesn't end the session after all.
        if self.session_ending() {
            return;
        }
        let mut next = lock(&self.next_queue_run);
        if self.queue_busy.load(Ordering::Relaxed) || next.is_some_and(|at| Instant::now() < at) || lock(&self.queue).is_empty() {
            return;
        }
        let available = self.sample_start_memory();
        // One being backed up for its update lets the next go first, and has its turn once that's done.
        // Take these in removal order. A queued start gets its token before Keep running can see
        // the queue without it, and the token follows the endpoint if an earlier profile is removed.
        let no_steamcmd = self.steamcmd_on_its_way();
        let (job, endpoint, bound, start, update_auth) = {
            let config = self.config();
            let mut live = self.live();
            let updating = live.iter().any(|entry| entry.state.is_steam_job());
            let starts_wait = updating && config.update_on_start_all;
            let mut queue = lock(&self.queue);
            let candidate = Queued::next_start(&queue, &live);
            let pause = self.startup_pause_for(&config, &live, available, candidate);
            // At most the first waiting start may prepare its files early. Once
            // prepared, its StartOnly entry prevents a second lookahead.
            let mut prepare = !updating && pause.as_ref().is_some_and(|why| why.can_prepare());
            let place = queue.iter().position(|queued| {
                if queued.waiting_on_backup(&live)
                    || (matches!(queued, Queued::Update(..))
                        && (no_steamcmd || config.servers.get(queued.index()).is_some_and(|s| self.held_for_first(&s.endpoint))))
                {
                    return false;
                }
                if pause.is_some() && queued.starts_server() {
                    if !std::mem::take(&mut prepare) {
                        return false;
                    }
                    let needs_update = match queued {
                        Queued::UpdateStart(..) => true,
                        Queued::Start(i) | Queued::Restart(i) => {
                            config.update_on_start_all && config.servers.get(*i).is_some_and(|s| s.auto_update)
                        }
                        _ => false,
                    };
                    if !needs_update {
                        return false;
                    }
                }
                true
            });
            let job = match place.and_then(|place| queue.get(place)) {
                Some(Queued::Update(..) | Queued::UpdateStart(..)) if updating => None,
                // A restart can update on the way up too, so it waits like a start.
                Some(Queued::Start(_) | Queued::Restart(_)) if starts_wait => None,
                _ => place.and_then(|place| queue.remove(place)),
            };
            let server = job.as_ref().and_then(|job| config.servers.get(job.index()));
            let start = job.as_ref().filter(|job| job.starts_server()).and_then(|job| {
                let server = server?;
                let index = job.index();
                let mut plan = PlannedStart::new(index, &server.endpoint, None);
                let entry = live.get_mut(index)?;
                let independent = match job {
                    Queued::Start(_) => true,
                    Queued::Restart(_) => false,
                    _ => entry.start_is_independent,
                };
                plan.claim(entry);
                crate::engine::BatchMember::claim(entry, job);
                entry.start_is_independent = independent;
                // Take the guard in the same transaction as the job. A later cancellation or
                // request for this profile must not strip or replace the worker's authority.
                plan.auth = self.take_restart_auth(&server.endpoint);
                self.queue_busy.store(true, Ordering::Relaxed);
                Some((plan, server.clone()))
            });
            let endpoint = server.map(|s| s.endpoint.clone());
            // Whoever waits on a queued update is bound to it in the same hold as it leaves the queue,
            // the hold the sweep for called-off updates takes too: a waiter is either still queued or
            // bound to this job, and only this job reports to it.
            let mut update_auth = None;
            let bound = match (&job, &endpoint) {
                (Some(Queued::Update(..)), Some(id)) => {
                    update_auth = lock(&self.update_auth).remove(id);
                    self.take_waiters(id)
                }
                // Only the waiters holding this entry's own ticket.
                (Some(Queued::UpdateStart(_, ticket)), Some(_)) => self.take_restart_waiters(*ticket),
                _ => Vec::new(),
            };
            (job, endpoint, bound, start, update_auth)
        };
        // Some(true) updates whatever the settings say, Some(false) never does, and None follows the settings.
        let force_update = match job {
            Some(Queued::UpdateStart(..)) => Some(true),
            Some(Queued::StartOnly(_)) => Some(false),
            _ => None,
        };
        match job {
            Some(Queued::Start(_) | Queued::Restart(_) | Queued::UpdateStart(..) | Queued::StartOnly(_)) => {
                *next = Some(Instant::now() + QUEUE_GAP);
                drop(next);
                #[cfg(test)]
                if let Some(after_dequeue) = tests::AFTER_DEQUEUE.take() {
                    after_dequeue(self);
                }
                let Some((mut plan, server)) = start else { return };
                plan.done = bound;
                plan.unasked = matches!(job, Some(Queued::UpdateStart(_, 0)));
                let engine = self.clone();
                let busy = ClearWhenDropped(engine.clone(), |e| &e.queue_busy);
                thread::spawn(move || {
                    let _busy = busy;
                    engine.run_queued_start(plan, &server, force_update);
                });
            }
            Some(Queued::Update(index, validate)) => {
                *next = Some(Instant::now() + QUEUE_GAP);
                drop(next);
                // Checked against the id it was queued with, and anyone waiting on it hears the result.
                let _ = self.update_queued_authorized(index, endpoint.as_deref(), validate, bound, update_auth);
            }
            None => {}
        }
    }

    /// Must be called while editing update settings under the config lock. A check cannot publish
    /// into the gap between changing the source and invalidating its previous result.
    pub(crate) fn invalidate_app_check(&self, delay: Option<Duration>) {
        let mut clock = lock(&self.app_checks);
        clock.generation = clock.generation.wrapping_add(1);
        clock.status = AppCheckStatus::Idle;
        clock.notify = false;
        clock.pending_edit = delay.is_some();
        clock.retry_at = None;
        clock.next = delay.map(|delay| Instant::now() + delay);
        *lock(&self.app_update) = None;
    }

    pub(crate) fn finish_app_source_edit(&self) {
        let mut clock = lock(&self.app_checks);
        if std::mem::take(&mut clock.pending_edit) {
            clock.next = None;
        }
    }

    fn begin_app_check(&self, manual: bool) -> Option<AppCheck> {
        let config = self.config();
        let mut clock = lock(&self.app_checks);
        let now = Instant::now();
        if matches!(clock.status, AppCheckStatus::Checking) {
            if manual && !clock.notify {
                clock.notify = true;
                self.toast_only_with(crate::notices::Tone::Info, "Checking GitHub for app updates…");
            }
            return None;
        }
        // A single retry can run between regular checks. Once the hour has elapsed,
        // a normal check takes precedence, even if the machine slept through the retry.
        let retry = !manual && clock.next.is_some_and(|at| now < at);
        if retry && clock.retry_at.is_none_or(|at| now < at) {
            return None;
        }
        clock.retry_at = None;
        clock.pending_edit = false;
        if !retry {
            clock.next = Some(now + crate::appupdate::CHECK_EVERY);
        }
        // Clearing the project disables automatic checks. A manual request still works once,
        // without silently opting this installation back into recurring network requests.
        let project = if manual && config.update_project.trim().is_empty() {
            crate::config::UPDATE_PROJECT.to_owned()
        } else if let Some(project) = crate::appupdate::project(&config.update_project) {
            project
        } else {
            if manual {
                self.toast_only_with(
                    crate::notices::Tone::Bad,
                    "Check the GitHub project in App settings under General. Use owner/repository or a GitHub link.",
                );
            }
            return None;
        };
        clock.generation = clock.generation.wrapping_add(1);
        clock.status = AppCheckStatus::Checking;
        clock.notify = manual;
        if manual {
            self.toast_only_with(crate::notices::Tone::Info, format!("Checking {project} for app updates…"));
        }
        Some(AppCheck {
            project,
            test: config.update_test_releases,
            generation: clock.generation,
            retry,
        })
    }

    fn publish_app_check(
        &self,
        check: AppCheck,
        found: Result<Option<crate::appupdate::Release>, crate::appupdate::CheckError>,
        manual: bool,
    ) {
        let config = self.config();
        let mut clock = lock(&self.app_checks);
        if check.generation != clock.generation || !matches!(clock.status, AppCheckStatus::Checking) {
            return;
        }
        let project = if manual && config.update_project.trim().is_empty() {
            crate::config::UPDATE_PROJECT
        } else {
            &config.update_project
        };
        if check.test != config.update_test_releases || crate::appupdate::project(project).as_deref() != Some(check.project.as_str()) {
            clock.status = AppCheckStatus::Idle;
            clock.next = None;
            return;
        }
        let notify = std::mem::take(&mut clock.notify);
        let now = Local::now();
        match found {
            Ok(found) => {
                clock.status = AppCheckStatus::Checked(now, found.as_ref().map(|release| release.version.clone()));
                if notify {
                    self.toast_only(found.as_ref().map_or_else(
                        || {
                            if check.test {
                                "No newer app version is available".into()
                            } else {
                                "No newer stable release is available".into()
                            }
                        },
                        |release| format!("Version {} is available. Review it in App updates or the bell.", release.version),
                    ));
                }
                *lock(&self.app_update) = found;
            }
            Err(failure) => {
                if failure.transient && !manual && !check.retry {
                    clock.retry_at = Some(Instant::now() + APP_CHECK_RETRY);
                }
                let error = failure.message;
                clock.status = AppCheckStatus::Failed(now, error.clone());
                if notify {
                    self.toast_only_with(crate::notices::Tone::Bad, format!("Could not check for app updates: {error}"));
                    return;
                }
                drop(clock);
                drop(config);
                // A failed check for the current source keeps the last known offer.
                crate::engine::write_app_log("app", &format!("The check for a newer version of the app failed: {error}"));
            }
        }
    }

    /// Check for Hub updates at startup, hourly from `tick`, or on a manual request.
    fn run_app_check(self: &Arc<Self>, manual: bool) {
        let Some(check) = self.begin_app_check(manual) else {
            return;
        };
        let engine = self.clone();
        let worker = check.clone();
        if let Err(error) = thread::Builder::new().name("app-update-check".into()).spawn(move || {
            let found = std::panic::catch_unwind(|| crate::appupdate::check(&worker.project, worker.test))
                .unwrap_or_else(|_| Err("The check stopped unexpectedly. Try again.".into()));
            engine.publish_app_check(worker, found, manual);
        }) {
            self.publish_app_check(check, Err(format!("Couldn't start the check ({error}). Try again.").into()), manual);
        }
    }

    /// The Check for app updates menu item, which always says what it found.
    pub fn check_app_update_now(self: &Arc<Self>) {
        self.run_app_check(true);
    }

    /// Takes an answer about the public address, and says whether it changed for sure. An unconfirmed one is
    /// shown only while none was ever confirmed.
    fn public_ip_seen(&self, (known, candidate): &mut (Option<String>, Option<String>), ip: &str, confirmed: bool) -> bool {
        if confirmed || known.is_none() {
            lock(&self.public_ip).replace(ip.to_string());
        }
        ip_change(known, candidate, ip, confirmed)
    }

    /// The public address, and whether a majority of lookup services has agreed on it.
    pub(crate) fn public_ip_shown(&self) -> Option<(String, bool)> {
        // A check holds the watch while it stores the address, so the watch is asked first, and not while holding the address.
        let confirmed = lock(&IP_WATCH).0.is_some();
        lock(&self.public_ip).clone().map(|ip| (ip, confirmed))
    }

    /// Keeps the public address fresh, and restarts servers if it changes and that's switched on.
    fn check_public_ip(self: &Arc<Self>) {
        let mut next = lock(&self.next_ip_check);
        if next.is_some_and(|at| Instant::now() < at) {
            return;
        }
        *next = Some(Instant::now() + IP_CHECK);
        drop(next);
        let engine = self.clone();
        thread::spawn(move || {
            let Some((ip, confirmed)) = net::public_ip() else { return };
            let first = lock(&engine.public_ip).is_none();
            let changed = engine.public_ip_seen(&mut lock(&IP_WATCH), &ip, confirmed);
            if first {
                engine.listing_checks_after_address();
            }
            if changed && engine.config().restart_after_ip_change {
                engine.toast("Your public address changed, restarting servers");
                let running: Vec<_> = {
                    let config = engine.config();
                    let live = engine.live();
                    live.iter()
                        .zip(&config.servers)
                        .enumerate()
                        .filter(|(_, (l, _))| l.state == State::Running)
                        .map(|(i, (_, s))| (i, s.endpoint.clone()))
                        .collect()
                };
                for (index, endpoint) in running {
                    engine.stop_as(
                        index,
                        Some(&endpoint),
                        IP_CHANGE_COUNTDOWN,
                        IP_CHANGE_REASON,
                        After::Restart,
                        |_| true,
                    );
                }
            }
        });
    }

    /// Once a run is up, looks whether it saved the world of another map in place of its own. That is known minutes
    /// before the public list tells, and also of a server that isn't listed.
    fn check_world_folder(self: &Arc<Self>, index: usize, server: &Server) {
        let found = self.with_profile_live(index, server, |entry| {
            // The world is written before the game says it is up. A run taken over when it was up never says so here.
            let up = entry.event_counts[Event::Ready.slot()] > 0 || run_age(entry).is_some_and(|age| age >= UP_FOR_SURE);
            // A run taken over without its launch line has only a guess at its map.
            let guessed = entry.run_binds.as_ref().is_none_or(|binds| binds.guessed);
            if entry.state != State::Running || entry.world_looked == Some(entry.run_generation) || !up {
                return None;
            }
            entry.world_looked = Some(entry.run_generation);
            let world = entry.run_world.clone().filter(|_| !guessed)?;
            Some((
                entry.run_generation,
                world,
                std::time::SystemTime::now().checked_sub(run_age(entry)?)?,
            ))
        });
        let Some((run, world, began)) = found.flatten() else { return };
        let others: Vec<(Server, Option<PathBuf>)> = {
            let config = self.config();
            let live = self.live();
            config
                .servers
                .iter()
                .zip(live.iter())
                .filter(|(other, _)| other.endpoint != server.endpoint)
                .map(|(other, entry)| (other.clone(), entry.run_world.clone()))
                .collect()
        };
        let (engine, server) = (self.clone(), server.clone());
        thread::spawn(move || {
            // Another server that keeps its worlds there may have written them.
            if others
                .iter()
                .any(|(other, theirs)| shares_worlds(&server, &world, other, theirs.as_deref()))
            {
                return;
            }
            let Some(map) = other_world_saved(&world, began) else { return };
            let told = engine.with_profile_live(index, &server, |entry| {
                if entry.state != State::Running || entry.run_generation != run {
                    return None;
                }
                let launched = launch::file_options(&entry.applied_line)?.0;
                // Epic may have said it already, and says nothing more once this is sure.
                let news = !matches!(entry.wrong_map, Some((_, true)));
                entry.wrong_map = Some((map.to_owned(), true));
                news.then(|| (loaded_instead(map, &launched), entry.run_event(), run_began(entry)))
            });
            if let Some((text, event, began)) = told.flatten() {
                engine.tell_wrong_map(index, &server, &text, event, began);
            }
        });
    }

    /// Looks a running server up in the public list soon after it comes up, then every few
    /// minutes. Whichever server is due asks for all of them, so a long list costs one request.
    fn check_listing(self: &Arc<Self>, index: usize, server: &Server) {
        let due = self.with_profile_live(index, server, |entry| {
            if entry.state != State::Running {
                if matches!(entry.state, State::Stopped | State::Starting) {
                    entry.wrong_map = None;
                }
                entry.listing = None;
                entry.next_listing = None;
                entry.listing_checked = None;
                entry.listing_unknown = None;
                return false;
            }
            let at = *entry.next_listing.get_or_insert_with(|| Instant::now() + LISTING_FIRST_WAIT);
            Instant::now() >= at
        }) == Some(true);
        // A server with no session name is never asked about, so it mustn't start a round every tick.
        if due && !server.session_name.trim().is_empty() {
            self.ask_epic();
        }
    }

    /// The Check now button on a server's page. It ends that server's first wait; the same one request
    /// answers for every running server.
    pub fn check_listing_now(self: &Arc<Self>, index: usize) {
        if let Some(entry) = self.live().get_mut(index).filter(|entry| entry.state == State::Running) {
            entry.next_listing = Some(Instant::now());
        }
        self.ask_epic();
    }

    /// Once the public address is first known, servers whose lobby check couldn't tell for want of it are asked
    /// again now rather than at the next round.
    fn listing_checks_after_address(&self) {
        let now = Instant::now();
        for entry in self.live().iter_mut() {
            if entry
                .listing
                .as_ref()
                .is_some_and(|found| matches!(found.presence, eos::Presence::Unknown(_)))
            {
                entry.next_listing = Some(now);
            }
        }
    }

    /// Asks Epic about every running server with a session name in one request.
    fn ask_epic(self: &Arc<Self>) {
        let Some(keys) = self.config().eos_keys() else { return };
        if self.listing_busy.swap(true, Ordering::AcqRel) {
            return;
        }
        let busy = ClearWhenDropped(self.clone(), |e| &e.listing_busy);
        let public = lock(&self.public_ip).clone();
        let picked: Vec<_> = {
            // Config before `live`, as the schedule takes them.
            let config = self.config();
            let mut live = self.live();
            let now = Instant::now();
            let named = |server: &Server| !server.session_name.trim().is_empty();
            // A caller that saw a round due may only get here after that round ran: only a server still due starts one.
            if !config
                .servers
                .iter()
                .zip(live.iter())
                .any(|(server, entry)| named(server) && entry.state == State::Running && entry.next_listing.is_some_and(|at| at <= now))
            {
                return;
            }
            config
                .servers
                .iter()
                .zip(live.iter_mut())
                .enumerate()
                .filter(|(_, (server, entry))| named(server) && listing_wanted(entry, now))
                .map(|(index, (server, entry))| {
                    entry.next_listing = Some(now + LISTING_GAP);
                    entry.listing_checking = true;
                    (
                        index,
                        server.clone(),
                        entry.started,
                        entry.run_binds.clone(),
                        entry.process.is_some(),
                    )
                })
                .collect()
        };
        if picked.is_empty() {
            return;
        }
        let engine = self.clone();
        thread::spawn(move || {
            // Off the locks: without a followed run, the binds come from reading the server's settings files.
            let asks: Vec<_> = picked
                .into_iter()
                .map(|(index, server, run, binds, running)| {
                    let target = listing_target(public.clone(), binds.as_ref(), running, &server);
                    let target = target.map(|(addresses, port)| eos::Target {
                        name: server.session_name.clone(),
                        addresses,
                        port,
                    });
                    (index, server, run, target)
                })
                .collect();
            let targets: Vec<eos::Target> = asks.iter().filter_map(|(.., target)| target.as_ref().ok().cloned()).collect();
            let mut answers = eos::listings(&keys, &targets).into_iter();
            let found: Vec<(usize, Server, Option<Instant>, eos::Listing)> = asks
                .into_iter()
                .map(|(index, server, run, target)| {
                    let why = match target {
                        Ok(_) => answers.next().ok_or_else(|| "Epic's reply had no list of servers".to_string()),
                        Err(why) => Err(why),
                    };
                    (
                        index,
                        server,
                        run,
                        why.unwrap_or_else(|why| eos::Listing {
                            presence: eos::Presence::Unknown(why),
                            others: Vec::new(),
                            map: None,
                        }),
                    )
                })
                .collect();
            // Held until every answer is in place, so a new round can't begin while this one is still being shown.
            let _busy = busy;
            for (index, server, run, found) in found {
                // A server removed meanwhile shifts the rest, and a restart is another run: an answer is only
                // kept by the run it was asked for.
                let mut wrong_map = None;
                let changed = {
                    let config = engine.config();
                    let Some((current_index, current)) = config.servers.iter().enumerate().find(|(_, s)| s.endpoint == server.endpoint)
                    else {
                        continue;
                    };
                    let mut live = engine.live();
                    let Some(entry) = live.get_mut(current_index) else {
                        continue;
                    };
                    entry.listing_checking = false;
                    if current_index == index && current.folder == server.folder && entry.started == run && entry.state == State::Running {
                        // A run taken over without its launch line has only a guess at its map.
                        let guessed = entry.run_binds.as_ref().is_none_or(|binds| binds.guessed);
                        let launched = launch::file_options(&entry.applied_line).filter(|_| !guessed).map(|(map, _)| map);
                        let wrong = found.map.as_deref().zip(launched.as_deref());
                        wrong_map = wrong
                            .and_then(|(map, launched)| note_map(entry, map, launched))
                            .map(|text| (text, entry.run_event(), run_began(entry)));
                        record_listing(entry, found)
                    } else {
                        None
                    }
                };
                if let Some((text, event, began)) = wrong_map {
                    engine.tell_wrong_map(index, &server, &text, event, began);
                }
                match changed {
                    Some(eos::Presence::Listed) => engine.profile_note(index, &server, "Epic lobby: this server is listed"),
                    Some(eos::Presence::Missing) => engine.profile_note(index, &server, "Epic lobby: this server isn't listed"),
                    Some(eos::Presence::Unknown(why)) => {
                        engine.profile_note(index, &server, format!("Epic lobby couldn't be checked: {why}"))
                    }
                    None => {}
                }
            }
        });
    }

    /// Tells that the run which `began` then, `event`, loaded another map, unless it was told before this app was
    /// reopened.
    fn tell_wrong_map(&self, index: usize, server: &Server, text: &str, event: u64, began: Option<i64>) {
        let check = crate::checks::wrong_map_notice(event, server);
        let told = {
            let notices = lock(&self.notices);
            notices.is_put_away(&check) || began.is_some_and(|began| notices.told_since(&server.endpoint, text, began))
        };
        if !told {
            self.profile_failure(index, server, text);
            self.link_notice(&server.endpoint, text, None, true);
        }
    }

    /// Asks Epic what these players are called, one at a time. A failure isn't an answer, so
    /// the rest are left to be asked again later.
    pub fn look_up_names(self: &Arc<Self>, ids: Vec<String>) {
        let Some(keys) = self.config().eos_keys() else { return };
        if ids.is_empty() || self.names_busy.swap(true, Ordering::AcqRel) {
            return;
        }
        let engine = self.clone();
        thread::spawn(move || {
            let _busy = ClearWhenDropped(engine.clone(), |e| &e.names_busy);
            for id in ids {
                match eos::player_name(&keys, &id) {
                    Ok(name) => {
                        lock(&engine.eos_names).insert(id.to_lowercase(), name);
                    }
                    Err(_) => break,
                }
            }
        });
    }

    /// Says whether these sign-in details can read ARK's list.
    pub fn test_eos(self: &Arc<Self>, keys: eos::Keys) {
        *lock(&self.eos_test) = Some(None);
        let engine = self.clone();
        thread::spawn(move || {
            *lock(&engine.eos_test) = Some(Some(eos::test_keys(&keys)));
        });
    }

    /// Sends DestroyWildDinos on the server's timer: a backup, a heads-up in chat, then the command,
    /// with the next wipe scheduled an interval after it finishes.
    fn wipe_dinos(self: &Arc<Self>, index: usize, server: &Server) {
        let now = Instant::now();
        let interval = Duration::from_secs(u64::from(server.dino_wipe_minutes.clamp(1, schedule::DINO_WIPE_MOST)) * 60);
        let due = self.with_profile_live(index, server, |entry| {
            if !server.dino_wipe || entry.state != State::Running {
                entry.next_dino_wipe = None;
                return false;
            }
            // Taking the earlier time makes a shorter interval count at once.
            let next = entry.next_dino_wipe.get_or_insert(now + interval);
            *next = (*next).min(now + interval);
            if *next > now {
                return false;
            }
            entry.next_dino_wipe = Some(now + interval);
            true
        });
        if due != Some(true) {
            return;
        }
        match self.reserve_dino_wipe(index, &server.endpoint) {
            Ok((server, run)) => self.wipe_wild_dinos(index, server, run, Some(interval)),
            // Tried again on the next pass, once the backup or settings write is done.
            Err(why) if why == WIPE_WAITS => {
                self.with_profile_live(index, server, |entry| {
                    entry.next_dino_wipe = Some(now);
                });
            }
            // Stopped, removed or moved since: the next pass sees it as it is now.
            Err(why) if why == NOT_RUNNING || why == crate::engine::LIST_MOVED => {}
            // The rest last as long as this run, so it is said, and left until the next turn.
            Err(why) => _ = self.profile_failure(index, server, &format!("The timed wild dino wipe was skipped: {why}")),
        }
    }

    /// Reserves a backup for the named running server, then sends a chat notice and DestroyWildDinos
    /// on a worker thread. A backup or settings write in progress returns `WIPE_WAITS`. The
    /// endpoint, state and reservation are checked under the same locks used for removal.
    pub(crate) fn clear_wild_dinos_as(self: &Arc<Self>, index: usize, expected: &str) -> Result<(), String> {
        let (server, run) = self.reserve_dino_wipe(index, expected)?;
        self.wipe_wild_dinos(index, server, run, None);
        Ok(())
    }

    fn reserve_dino_wipe(&self, index: usize, expected: &str) -> Result<(Server, crate::engine::ActiveRun), String> {
        let config = self.config();
        let server = config
            .servers
            .get(index)
            .filter(|s| s.endpoint == expected)
            .ok_or(crate::engine::LIST_MOVED)?;
        let mut live = self.live();
        let entry = live.get_mut(index).ok_or(crate::engine::LIST_MOVED)?;
        if entry.state != State::Running {
            return Err(NOT_RUNNING.into());
        }
        if entry.writing_settings || entry.backing_up || entry.settings_zip {
            return Err(WIPE_WAITS.into());
        }
        let world = entry
            .run_world
            .as_ref()
            .ok_or("The active world's path is unknown; the wild dinos were not cleared")?;
        let applied = crate::engine::active_data_profile(server, entry)?.ok_or(NOT_RUNNING)?;
        if !applied.safe_map() || &applied.saves_dir().join(format!("{}.ark", applied.map)) != world {
            return Err("The active world's location couldn't be verified; the wild dinos were not cleared".into());
        }
        entry.backing_up = true;
        Ok((applied, crate::engine::ActiveRun::capture(index, server, entry)))
    }

    /// Backs up (`backing_up` is already set for it), then clears the wild dinos.
    fn wipe_wild_dinos(self: &Arc<Self>, index: usize, server: Server, run: crate::engine::ActiveRun, again: Option<Duration>) {
        let engine = self.clone();
        thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| engine.wipe_wild_dinos_now(index, &server, &run)));
            if result.is_err() {
                engine.fail(Some(index), "The backup or wild dino wipe stopped unexpectedly.");
            }
            if let Some(entry) = engine.live().get_mut(index) {
                entry.backing_up = false;
                if let Some((gap, next)) = again.zip(entry.next_dino_wipe.as_mut()) {
                    *next = Instant::now() + gap;
                }
            }
        });
    }

    fn wipe_wild_dinos_now(&self, index: usize, server: &Server, run: &crate::engine::ActiveRun) {
        if !self.run_current(run, &|entry| entry.state == State::Running) {
            return;
        }
        if !self.backup_reserved_profile(index, server, false, true) {
            self.profile_failure(index, server, "The backup failed; the wild dinos were not cleared.");
            return;
        }
        let _ = self.rcon_on(run, &launch::chat(server, schedule::DINO_WIPE_NOTICE));
        match self.rcon_on(run, "DestroyWildDinos") {
            Ok(_) => self.profile_note(index, server, "Cleared the wild dinos."),
            Err(error) => self.profile_note(index, server, format!("Couldn't confirm the wild dino wipe: {error}")),
        }
    }

    /// Zips the two settings files on a timer even when the server is offline.
    /// The first backup is one interval after enabling it. A missing file skips the backup silently.
    fn back_up_settings(self: &Arc<Self>, index: usize, server: &Server) {
        // A due backup stays due if an upload or other file task wins the reservation.
        let Ok(Some(mark)) = self.reserve_settings_zip_when(index, &server.endpoint, Some(Instant::now())) else {
            return;
        };
        let owner = mark.server.clone();
        let dir = owner.ini_dir();
        let files = [
            ("GameUserSettings.ini", dir.join("GameUserSettings.ini")),
            ("Game.ini", dir.join("Game.ini")),
        ];
        let folder = owner.backups_dir().join(backup::SETTINGS_FOLDER);
        let (engine, name) = (self.clone(), server.name.clone());
        // Counted from before the worker starts, so closing sees it.
        let running = self.settings_zip_started();
        thread::spawn(move || {
            let _running = running;
            // The mark keeps the server in place until the zip ends, including on panic.
            let _mark = mark;
            let Ok(_files) = crate::engine::FileClaim::backup(&[&dir, &folder]) else {
                engine.note(index, "Settings backup waits because another file task is using the folder");
                if let Some(next) = engine.live().get_mut(index).and_then(|entry| entry.next_settings_backup.as_mut()) {
                    *next = Instant::now() + SETTINGS_RETRY;
                }
                return;
            };
            // Asked right before the backup prunes, as sharing is read on disk and can change meanwhile.
            let keep = engine.settings_keep(index, &owner);
            if let Err(error) = backup::create_settings(&files, &folder, keep) {
                engine.note(index, format!("The settings file backup for {name} failed: {error}"));
            }
        });
    }

    fn send_messages(self: &Arc<Self>, index: usize, server: &Server, now: DateTime<Local>) {
        // Held rather than copied every second for every server; config then live is the allowed order.
        let config = self.config();
        let Some(server) = config.servers.get(index).filter(|current| current.endpoint == server.endpoint) else {
            return;
        };
        let messages = if config.global_messages_enabled {
            &config.global_messages
        } else {
            &server.messages
        };
        let due: Vec<String> = {
            let mut live = self.live();
            let Some(entry) = live.get_mut(index) else { return };
            if entry.state != State::Running || server.pause_messages {
                return;
            }
            let may_send_at_once = sync_message_timers(entry, config.global_messages_enabled, messages);
            let keys = entry.message_basis.as_ref().map_or(&[][..], |(_, keys)| keys);
            entry.messages_sent.retain(|key, _| keys.contains(key));
            let sent = &mut entry.messages_sent;
            messages
                .iter()
                .zip(entry.next_messages.iter_mut())
                .zip(keys)
                .filter_map(|((message, next), key)| {
                    let fixed = message.fixed_time.then_some(message.time.as_str());
                    let scheduled = || schedule::next_message(now, message.minutes, fixed, message.days);
                    // One further ahead than its own schedule puts it was set by a clock since put back, unless
                    // the nearer time is the one it was just sent for.
                    let nearer = |at: &mut DateTime<Local>| {
                        let next = scheduled();
                        *at > next && (fixed.is_none() || sent.get(key) != Some(&next))
                    };
                    next.take_if(nearer);
                    let at = *next.get_or_insert_with(|| {
                        if !message.fixed_time && message.send_immediately && may_send_at_once {
                            now
                        } else {
                            scheduled()
                        }
                    });
                    if at > now || message.text.trim().is_empty() {
                        return None;
                    }
                    *next = Some(scheduled());
                    if fixed.is_some() {
                        sent.insert(*key, at);
                    }
                    (!message.paused && schedule::allowed(now.weekday(), message.days)).then(|| {
                        if message.rcon {
                            message.text.clone()
                        } else if message.broadcast {
                            launch::broadcast(server, &message.text)
                        } else {
                            launch::chat(server, &message.text)
                        }
                    })
                })
                .collect()
        };
        let endpoint = server.endpoint.clone();
        drop(config);
        if due.is_empty() {
            return;
        }
        let engine = self.clone();
        thread::spawn(move || {
            for (number, command) in due.into_iter().enumerate() {
                if number > 0 {
                    thread::sleep(MESSAGE_GAP);
                }
                engine.send_command_as(index, Some(&endpoint), command);
            }
        });
    }

    /// Retry startup once if the log never confirms that the server is ready.
    /// The server can stop immediately because players cannot join during startup.
    fn watch_startup(self: &Arc<Self>, index: usize, server: &Server) {
        let minutes = server.startup_timeout_minutes;
        if minutes == 0 {
            return;
        }
        let stuck = self.with_profile_live(index, server, |entry| {
            match entry.state {
                State::Running => entry.startup_retry = None,
                State::Stopped if entry.startup_retry.is_some_and(|at| at.elapsed() >= STARTUP_RETRY_MEMORY) => entry.startup_retry = None,
                _ => {}
            }
            if entry.state != State::Starting || entry.api_mode == crate::engine::ApiMode::Bypassed {
                entry.startup_noted = 0;
                return false;
            }
            let age = entry.started.map(|at| at.elapsed());
            if let Some((so_far, left)) = startup_progress(entry.state, age, minutes, entry.startup_retry.is_some(), entry.startup_noted) {
                entry.startup_noted = so_far;
                entry.note(format!(
                    "Starting: {so_far} minute(s) so far, {left} left before it counts as stuck"
                ));
            }
            let stuck = startup_stuck(entry.state, age, minutes, entry.startup_retry.is_some());
            if stuck {
                entry.startup_retry = Some(Instant::now());
            }
            stuck
        });
        if stuck == Some(true) {
            self.profile_note(
                index,
                server,
                format!("The server did not finish starting in {minutes} minutes, so it is being restarted once"),
            );
            self.toast(format!(
                "{} did not finish starting in {minutes} minutes, restarting it",
                server.name
            ));
            self.stop_as(index, Some(&server.endpoint), 0, "", After::Restart, |_| true);
        }
    }

    /// A server picked by Restart all with one restart at a time waits for its turn, then counts down and restarts.
    fn run_bulk_restart(self: &Arc<Self>, index: usize, server: &Server) {
        let Some(gave_up) = self
            .with_profile_live(index, server, |entry| {
                let since = entry.bulk_restart.as_ref()?.since;
                // Stopped by hand, or waited so long that the choice is stale.
                let up = matches!(entry.state, State::Running | State::Starting);
                if !up || since.elapsed() >= RESTART_WAIT {
                    entry.bulk_restart = None;
                    entry.restart_blocked = false;
                    self.clear_restart_auth(&server.endpoint);
                    return up.then_some(true);
                }
                Some(false)
            })
            .flatten()
        else {
            return;
        };
        if gave_up {
            self.profile_failure(index, server, RESTART_GAVE_UP);
            return;
        }
        if !self.take_restart_turn(server) {
            self.with_profile_live(index, server, |entry| {
                if !std::mem::replace(&mut entry.restart_blocked, true) {
                    entry.note("Waiting for another server's restart");
                }
            });
            return;
        }
        let Some((plan, auth)) = self
            .with_profile_live(index, server, |entry| {
                entry.restart_blocked = false;
                let plan = entry.bulk_restart.take()?;
                if plan.update {
                    entry.in_line = Some(entry.run_generation);
                }
                Some((plan, self.peek_restart_auth(&server.endpoint)))
            })
            .flatten()
        else {
            self.give_back_restart_turn(server);
            return;
        };
        // Keep the grant through the countdown, including a possible memory wait afterwards.
        if let Some(auth) = &auth {
            if let Err(reason) = auth.check() {
                self.clear_matching_restart_auth(&server.endpoint, auth);
                self.fail(Some(index), &auth.refusal_message(&reason));
                auth.notify_denied(&reason);
                self.give_back_restart_turn(server);
                return;
            }
        }
        let after = if plan.update { After::UpdateRestart } else { After::Restart };
        let stopped = match plan.warning {
            Some((minutes, reason)) => self.stop_checked_at_with_token(
                index,
                Some(&server.endpoint),
                ((minutes > 0).then_some(minutes), None),
                &reason,
                after,
                |_, _, _| true,
            ),
            None => self.stop_as(
                index,
                Some(&server.endpoint),
                self.restart_countdown(),
                crate::engine::BULK_RESTART_REASON,
                after,
                |_| true,
            ),
        };
        if !stopped {
            if let Some(auth) = &auth {
                self.clear_matching_restart_auth(&server.endpoint, auth);
            }
            self.give_back_restart_turn(server);
        }
    }

    /// Tells a running server to refetch its live settings when a timetable changes them.
    fn push_live_settings(self: &Arc<Self>, index: usize, server: &Server, now: DateTime<Local>) {
        let (publish, run) = {
            let config = self.config();
            let Some(stored) = config.servers.get(index).filter(|stored| stored.endpoint == server.endpoint) else {
                return;
            };
            let mut live = self.live();
            let Some(entry) = live.get_mut(index) else { return };
            let publish = stored.dynamic_enabled && server.dynamic_enabled && entry.can_publish_live_settings();
            if !publish {
                entry.dynamic_retry = None;
                entry.unpublish_live_settings();
                entry.dynamic_status.clear();
                entry.dynamic_baseline_problem = None;
            }
            (publish, entry.run_generation)
        };
        if !publish {
            self.remove_finished_profiles(index, server, now, run, None);
            return;
        }
        let baseline = dynamic::baseline(server);
        let rates = baseline.render(server, now);
        let profiles = dynamic::active_names(server, now);
        let tuning = dynamic::tuning(server, now);
        let (refresh, received_generation) = {
            let config = self.config();
            let Some(stored) = config.servers.get(index).filter(|stored| stored.same_dynamic_inputs(server)) else {
                return;
            };
            let mut live = self.live();
            let Some(entry) = live
                .get_mut(index)
                .filter(|entry| entry.run_generation == run && entry.can_publish_live_settings())
            else {
                return;
            };
            let previous = entry.dynamic_delivery.generation();
            let generation = if let Some(rates) = rates {
                entry.dynamic_delivery.target(rates, profiles)
            } else {
                entry.dynamic_delivery.clear();
                entry.dynamic_delivery.generation()
            };
            entry.dynamic_baseline_problem = baseline.problem;
            let tuning_changed = entry.published_tuning.as_deref() != Some(tuning);
            if tuning_changed {
                entry.published_tuning = Some(tuning.to_string());
            }
            let running = entry.state == State::Running;
            let console = crate::engine::launched_binds(entry.run_binds.as_ref(), running, stored).rcon_enabled;
            let awaiting = entry.dynamic_delivery.published().is_some() && !entry.dynamic_delivery.confirmed();
            let due = entry.dynamic_retry.is_none_or(|at| Instant::now() >= at);
            let changed = tuning_changed || (awaiting && generation != previous);
            (
                running && console && (changed || (awaiting && due)),
                entry.dynamic_delivery.confirmed().then_some(generation),
            )
        };
        if received_generation.is_some() {
            self.remove_finished_profiles(index, server, now, run, received_generation);
        }
        if refresh {
            self.refresh_dynamic_as(index, &server.endpoint);
        }
    }

    /// Keep expired profiles and their links until the game fetched their replacement rates.
    fn remove_finished_profiles(&self, index: usize, server: &Server, now: DateTime<Local>, run: u64, received: Option<u64>) {
        let changed = {
            let mut config = self.config();
            let Some(stored) = config.servers.get_mut(index).filter(|stored| stored.same_dynamic_inputs(server)) else {
                return;
            };
            let live = self.live();
            let Some(entry) = live.get(index).filter(|entry| entry.run_generation == run) else {
                return;
            };
            let stopped = entry.state == State::Stopped && entry.process.is_none();
            let matching = received.is_some_and(|generation| {
                entry.can_publish_live_settings() && stored.dynamic_enabled && entry.dynamic_delivery.generation() == generation
            });
            if !(stopped || matching && entry.dynamic_delivery.may_cleanup(false)) {
                return;
            }
            let done: Vec<String> = stored
                .dynamic_profiles
                .iter()
                .filter(|profile| dynamic::finished_for_cleanup(profile, now))
                .map(|profile| profile.id.clone())
                .collect();
            stored.dynamic_profiles.retain(|profile| !done.contains(&profile.id));
            done.iter().for_each(|id| stored.forget_profile(id));
            !done.is_empty()
        };
        if changed {
            self.save();
        }
    }

    /// Starts a server that should be up, once it has been down for 15 seconds.
    pub(crate) fn auto_start(self: &Arc<Self>, index: usize, server: &Server) {
        // Something else has plans for this server, which a start now would cut across.
        if lock(&self.queue).iter().any(|queued| queued.index() == index) || lock(&self.pending_restarts).contains(&index) {
            return;
        }
        if self
            .live()
            .get(index)
            .is_some_and(|entry| entry.start_retry.is_some() || entry.after_stop)
        {
            return;
        }
        let pause = self.failed_start_wait();
        // Read before taking `live`: the disk can be slow, and the window waits on that lock.
        let installed = server.auto_start && self.state_of(index) == Some(State::Stopped) && server.program().is_file();
        if installed && self.recovery_held(server) {
            self.with_profile_live(index, server, |entry| {
                if entry.state == State::Stopped && !entry.after_stop && entry.stop_after.is_none() {
                    const PAUSED: &str = "Keep running paused after ArkAPI recovery. Check the console and start manually.";
                    if entry.api_warning.as_deref() != Some(PAUSED) {
                        entry.api_warning = Some(PAUSED.into());
                    }
                }
            });
            return;
        }
        if let Some(hold) = self.launch_hold(server).filter(|_| installed) {
            if self.with_profile_live(index, server, |entry| !std::mem::replace(&mut entry.hold_told[0], true)) == Some(true) {
                self.profile_failure(index, server, &hold);
            }
            return;
        }
        let session_ending = self.session_ending();
        let available = if installed { self.sample_start_memory() } else { u64::MAX };
        let mut plan = {
            let config = self.config();
            if config.servers.get(index).is_none_or(|stored| stored.endpoint != server.endpoint) {
                return;
            }
            let mut live = self.live();
            let Some(entry) = live.get_mut(index) else { return };
            let queue = lock(&self.queue);
            let pending = lock(&self.pending_restarts);
            if queue.iter().any(|queued| queued.index() == index)
                || pending.contains(&index)
                || entry.start_retry.is_some()
                || entry.after_stop
            {
                return;
            }
            // Not while Windows ends the session, which ends the servers too. It counts from the beginning once that
            // is called off.
            if !installed || entry.state != State::Stopped || session_ending {
                entry.offline_since = None;
                return;
            }
            if entry.auto_start_paused_until.is_some_and(|until| Instant::now() < until) {
                return;
            }
            if entry.offline_since.get_or_insert_with(Instant::now).elapsed() <= AUTO_START_DELAY {
                return;
            }
            // Keep running yields to explicit starts and checks again on the next pass. With
            // sequencing enabled only the short dispatch gap remains, even for a fast map.
            if config.one_start_at_a_time && queue.iter().any(Queued::starts_server) {
                return;
            }
            let gap = if config.one_start_at_a_time { QUEUE_GAP } else { AUTO_START_GAP };
            let mut last = lock(&self.last_auto_start);
            if last.is_some_and(|at| at.elapsed() < gap) {
                return;
            }
            // Do the host-wide scan only for a due launch, never for every running profile.
            if self.startup_pause_for(&config, &live, available, Some(index)).is_some() {
                return;
            }
            let entry = &mut live[index];
            *last = Some(Instant::now());
            entry.offline_since = None;
            // If the start fails, this holds off instead of retrying every 15 seconds.
            entry.auto_start_paused_until = Some(Instant::now() + pause);
            let plan = PlannedStart::new(index, &server.endpoint, None);
            plan.claim(entry);
            plan
        };
        (plan.update_first, plan.once) = (true, true);
        let engine = self.clone();
        thread::spawn(move || {
            if !engine.try_start(&mut plan) {
                engine.keep_trying(plan);
            }
        });
    }

    fn check_for_update(self: &Arc<Self>, index: usize, server: &Server) {
        // Most ticks are between scheduled checks. Avoid probing the installation,
        // sampling the host and scanning the whole cluster for each idle profile.
        let deferred = {
            let live = self.live();
            let Some(entry) = live.get(index) else { return };
            let now = Instant::now();
            if entry.update_check_at(server).is_some_and(|next| now < next) {
                return;
            }
            entry.state == State::Running
                && server.auto_update
                && entry.update_deferred
                && entry.last_update_check.is_some_and(|at| now < at + update_check_wait(server))
        };
        if deferred {
            let available = self.sample_start_memory();
            let config = self.config();
            if config
                .servers
                .get(index)
                .is_none_or(|current| current.endpoint != server.endpoint || current.folder != server.folder)
            {
                return;
            }
            let mut live = self.live();
            if !self.automatic_update_window_open(&config, &live, available) {
                if let Some(entry) = live.get_mut(index) {
                    entry.next_update_check = entry.next_update_check.max(Some(Instant::now() + Duration::from_secs(15)));
                }
                return;
            }
        }
        if !server.installed() {
            return;
        }
        if self.update_busy() {
            return;
        }
        let steamcmd;
        {
            let config = self.config();
            let Some(current) = config.servers.get(index) else { return };
            if current.endpoint != server.endpoint || current.folder != server.folder {
                return;
            }
            steamcmd = PathBuf::from(&config.steamcmd_path);
            let mut live = self.live();
            let Some(entry) = live.get_mut(index) else { return };
            let now = Instant::now();
            // One check at a time. The others wait their turn on later ticks.
            if entry.update_check_at(current).is_some_and(|next| now < next) || self.update_checking.swap(true, Ordering::Relaxed) {
                return;
            }
            // Stamp under the same lock as the reservation, even when SteamCMD is missing.
            entry.last_update_check = Some(now);
            entry.next_update_check = None;
            entry.update_deferred = false;
            entry.next_update_pass.get_or_insert(now + FIRST_UPDATE_PASS);
        }
        let engine = self.clone();
        let server = server.clone();
        thread::spawn(move || {
            let busy = ClearWhenDropped(engine.clone(), |e| &e.update_checking);
            if !engine.profile_at(index, &server) {
                return;
            }
            if !steamcmd.is_file() {
                if server.auto_update
                    && engine.profile_at(index, &server)
                    && engine.automatic_steam_allowed(&server, &steam::installed_branch(server.folder.as_ref()), None)
                {
                    engine.fetch_steamcmd_once();
                }
                return;
            }
            let (installed, branch) = steam::installed_build_and_branch(server.folder.as_ref()).map_or_else(
                || (None, steam::installed_branch(server.folder.as_ref())),
                |(build, branch)| (Some(build), branch),
            );
            // An answer that says nothing is new is shared by every badge. One that would announce or install an
            // update is asked again, and so is one for a server with a longer interval of its own.
            let shared = if !steam::branch_is_public(&branch) || update_check_wait(&server) > BUILD_CHECK {
                None
            } else {
                nothing_new(
                    lock(&engine.latest_build).as_ref(),
                    installed.as_deref(),
                    &server.rollback_manifest,
                    Instant::now(),
                )
            };
            let latest = shared.or_else(|| engine.latest_build_for(&steamcmd, &branch));
            drop(busy);
            if !engine.same_server(index, &server) {
                return;
            }
            let available = update_available(installed.as_deref(), latest.as_deref(), &server.rollback_manifest);
            // Asked for every server, as one that only updates on its scheduled restart waits for it too.
            let waits_for_first = engine.waits_for_first(index, latest.as_deref());
            let automatic = engine.server(index).is_some_and(|current| {
                current.endpoint == server.endpoint
                    && current.auto_update
                    && engine.automatic_steam_allowed(&current, &branch, latest.as_deref())
                    && !waits_for_first
            });
            // An update may have begun while Steam was asked, and its turn in the queue covers this server.
            let busy = engine.update_busy();
            let memory = (available && automatic).then(|| engine.sample_start_memory());
            let (state, pass, first) = {
                let config = engine.config();
                if config
                    .servers
                    .get(index)
                    .is_none_or(|current| current.endpoint != server.endpoint || current.folder != server.folder)
                {
                    return;
                }
                let mut live = engine.live();
                let defer = memory.is_some_and(|bytes| !engine.automatic_update_window_open(&config, &live, bytes));
                let Some(entry) = live.get_mut(index) else { return };
                let now = Instant::now();
                entry.last_update_check = Some(now);
                let regular_check = now + update_check_wait(&config.servers[index]);
                // A check that got no answer says nothing, so what was known stays.
                if latest.is_some() {
                    entry.update_available = available;
                }
                if entry.next_update_check.is_some_and(|next| next > now) {
                    // A failure during the Steam query takes priority over a quick local retry.
                    return;
                }
                if busy {
                    // Looked at again as soon as the update is done, without a word meanwhile.
                    entry.next_update_check = Some(now);
                    return;
                }
                let pass = entry.next_update_pass.is_some_and(|at| now >= at);
                if pass && defer && entry.state == State::Running {
                    // Poll capacity locally. Only ask Steam again when the
                    // window opens or the regular badge refresh falls due.
                    entry.update_deferred = true;
                    entry.next_update_check = Some(now + Duration::from_secs(15));
                    return;
                }
                if pass {
                    entry.next_update_pass = Some(now + UPDATE_PASS);
                } else if available && automatic {
                    // The first look comes before the first pass; a long wait must not hold the update back for hours.
                    entry.next_update_check = entry.next_update_pass.filter(|at| *at < regular_check);
                }
                // Only send a notice when a server is running or stopped.
                // Remember the build so later passes cannot repeat the notice.
                let first = pass
                    && available
                    && automatic
                    && matches!(entry.state, State::Running | State::Stopped)
                    && entry.update_noted != latest;
                if first {
                    entry.update_noted.clone_from(&latest);
                }
                (entry.state, pass, first)
            };
            if !pass || !available {
                return;
            }
            if !automatic {
                // Stage a public build in the shared download for the next manual update.
                let cache = engine.config().shared_download();
                if let Some(cache) = cache.filter(|_| !server.auto_update && steam::branch_is_public(&branch)) {
                    engine.fetch_ahead(index, &cache, latest.as_deref());
                }
                return;
            }
            if first {
                engine.profile_note(index, &server, "A server update is available");
            }
            match state {
                State::Running => engine.update_running_server(index, &server, latest.as_deref()),
                State::Stopped => engine.update_stopped_server(index, &server, latest.as_deref()),
                _ => {}
            }
        });
    }

    /// An update is running, downloading in the background, or waiting in the queue. Each server
    /// that needs it already has its turn, so a check now would only announce it again.
    pub(crate) fn update_busy(&self) -> bool {
        // Not nested: the queue is let go before `live` is taken.
        let queued = lock(&self.queue)
            .iter()
            .any(|queued| matches!(queued, Queued::Update(..) | Queued::UpdateStart(..)));
        queued || self.cache_busy.load(Ordering::Acquire) || self.live().iter().any(|l| l.state.is_steam_job())
    }

    /// Restarts a running server whose mods have a newer file on CurseForge, as players' games
    /// fetch it and then can't join. The game only fetches mods as it starts (-automanagedmods).
    fn check_mod_updates(self: &Arc<Self>, index: usize, server: &Server) {
        // A server waiting in the queue or in a group restart is about to restart anyway.
        let waiting = lock(&self.queue).iter().any(|queued| queued.index() == index) || lock(&self.pending_restarts).contains(&index);
        let (ids, dev, every, key) = {
            let config = self.config();
            if !crate::mods::has_connection(&config.curseforge_key)
                || config.servers.get(index).is_none_or(|stored| stored.endpoint != server.endpoint)
            {
                return;
            }
            let mut live = self.live();
            let Some(entry) = live.get_mut(index) else { return };
            let now = Instant::now();
            if waiting
                || !mod_check_ready(entry.state, entry.backing_up, entry.started, now)
                || entry.next_mod_check.is_some_and(|at| now < at)
            {
                return;
            }
            // The run's own command line, as custom arguments can replace the -mods= this app makes.
            // Without -automanagedmods the game never fetches a mod, so a restart wouldn't load it.
            let Some(mods) = launch::managed_mods(&entry.applied_line).filter(|(ids, _)| !ids.is_empty()) else {
                return;
            };
            if self.mod_checking.swap(true, Ordering::AcqRel) {
                return;
            }
            entry.next_mod_check = Some(now + MOD_CHECK_EVERY);
            // The other running servers' mods are asked about with these, so their own checks find the answer
            // waiting, including those still settling or backing up that check a little later.
            let every: Vec<u64> = live
                .iter()
                .filter(|other| other.state == State::Running)
                .filter_map(|other| launch::managed_mods(&other.applied_line))
                .flat_map(|(ids, _)| ids)
                .collect();
            (mods.0, mods.1, every, config.curseforge_key.clone())
        };
        let engine = self.clone();
        let server = server.clone();
        thread::spawn(move || {
            let busy = ClearWhenDropped(engine.clone(), |e| &e.mod_checking);
            let found = crate::mods::waiting_updates(&key, &server, &ids, &every);
            if engine.config().curseforge_key != key {
                return;
            }
            drop(busy);
            if let Ok(scan) = &found {
                engine.mod_checks_due_now(index, &scan.asked);
            }
            engine.act_on_mod_updates(index, &server, found, &dev, Instant::now());
        });
    }

    /// After CurseForge was asked about every server's mods, the other servers check theirs on the next
    /// ticks while that answer is fresh, so a round costs one request. Only a server loading one of the
    /// `fetched` mods has a new answer to read.
    fn mod_checks_due_now(&self, asked_by: usize, fetched: &[u64]) {
        let now = Instant::now();
        for (index, entry) in self.live().iter_mut().enumerate() {
            let has_new = || launch::managed_mods(&entry.applied_line).is_some_and(|(ids, _)| ids.iter().any(|id| fetched.contains(id)));
            if index != asked_by && entry.next_mod_check.is_some_and(|at| at > now) && has_new() {
                entry.next_mod_check = Some(now);
            }
        }
    }

    /// Begins a restart for mods whose turn was taken, giving the turn back when it doesn't go ahead.
    fn restart_for_mods(self: &Arc<Self>, index: usize, server: &Server, warn: u32, run: Option<Instant>) -> bool {
        let began = self.stop_as(index, Some(&server.endpoint), warn, MOD_REASON, After::Restart, |entry| {
            mod_restart_allowed(entry, run)
        });
        if !began {
            self.give_back_restart_turn(server);
        }
        began
    }

    fn act_on_mod_updates(
        self: &Arc<Self>,
        index: usize,
        server: &Server,
        found: Result<crate::mods::ModScan, String>,
        dev: &[u64],
        checked_at: Instant,
    ) {
        if !self.same_server(index, server) {
            return;
        }
        let wanted = self.server(index).is_some_and(|s| s.restart_on_mod_update);
        // Read before `live`, as the schedule does.
        let warn = self.update_warning(index);
        let restart_warning = self.restart_countdown();
        // The updates in a restart that weren't said before.
        let mut first = Vec::new();
        let now = Local::now();
        let mut log_problem = false;
        let (gone, action, run) = {
            let config = self.config();
            if config
                .servers
                .get(index)
                .is_none_or(|stored| stored.endpoint != server.endpoint || stored.folder != server.folder)
            {
                return;
            }
            let mut live = self.live();
            let Some(entry) = live.get_mut(index) else { return };
            let run = entry.started;
            // A taken-over run whose command line couldn't be read may not load what the settings say.
            let guessed = entry.guessed_line_run.is_some() && entry.guessed_line_run == run;
            match &found {
                // Nothing is forgotten on a failed read, so a failed restart can't come round again.
                Ok(scan) => entry
                    .mod_updates
                    .retain(|id, (latest, step)| still_pending(*id, *latest, step, scan, run)),
                Err(_) => {
                    if entry.mod_problem_logged.is_none_or(|at| at.elapsed() >= MOD_PROBLEM_LOG) {
                        entry.mod_problem_logged = Some(Instant::now());
                        log_problem = true;
                    }
                }
            }
            let ready = mod_check_ready(entry.state, entry.backing_up, entry.started, checked_at);
            // Compare the points at which either countdown would begin.
            let scheduled = entry
                .next_restart
                .map(|at| (schedule::countdown_start(at, restart_warning) - now).to_std().unwrap_or_default());
            let timed = entry.timed_due.map(|(due, _)| {
                due.saturating_duration_since(Instant::now())
                    .saturating_sub(Duration::from_secs(u64::from(TIMED_COUNTDOWN_MINUTES) * 60))
            });
            // A restart already on its way loads the mod too, and a waiting Restart all keeps its update.
            let soon = entry.restart_wanted.is_some()
                || entry.bulk_restart.is_some()
                || planned_restart_soon(scheduled.into_iter().chain(timed).min(), warn);
            let (gone, action) = mod_action(
                found.as_ref().ok().map(|scan| scan.updates.as_slice()),
                &entry.mod_updates,
                ready,
                wanted && !soon && !guessed,
                dev,
                run,
            );
            if let ModAction::Restart(list) = &action {
                first = list
                    .iter()
                    .filter(|update| !entry.mod_updates.contains_key(&update.id))
                    .map(|update| update.id)
                    .collect();
            }
            let (list, kind) = match &action {
                // Restarted is recorded once the restart has its turn.
                ModAction::Restart(list) | ModAction::Wait(list) => (list.as_slice(), StepKind::Waited),
                ModAction::Stale(list) => (list.as_slice(), StepKind::Warned),
                ModAction::Nothing => (&[][..], StepKind::Waited),
            };
            for update in list {
                entry.mod_updates.insert(
                    update.id,
                    (
                        update.latest,
                        ModStep {
                            kind,
                            run,
                            update: update.clone(),
                        },
                    ),
                );
            }
            for update in &gone {
                entry.mod_updates.insert(
                    update.id,
                    (
                        update.latest,
                        ModStep {
                            kind: StepKind::Warned,
                            run,
                            update: update.clone(),
                        },
                    ),
                );
            }
            (gone, action, run)
        };
        if let Some(error) = found.as_ref().err().filter(|_| log_problem) {
            crate::engine::write_app_log(&server.name, &format!("Couldn't look for mod updates: {error}"));
        }
        for update in gone {
            self.profile_note(
                index,
                server,
                format!(
                    "{} ({}) is no longer available on CurseForge, so the game may remove it at its next start",
                    update.name, update.id
                ),
            );
        }
        let detail = |u: &ModUpdate| format!("{} {}→{} (file of {})", u.name, u.have, u.latest, u.date);
        match action {
            // It couldn't be started again, so it's left running and the update keeps waiting, without taking a turn.
            ModAction::Restart(_) if self.launch_hold(server).is_some() => {
                let hold = self.launch_hold(server).unwrap_or_default();
                if self.with_profile_live(index, server, |entry| std::mem::replace(&mut entry.hold_told[1], true)) == Some(false) {
                    self.profile_failure(
                        index,
                        server,
                        &format!("It was left running, as it couldn't be started again: {hold}"),
                    );
                }
            }
            // With one restart at a time, servers sharing a mod take turns like scheduled restarts.
            ModAction::Restart(list) if !self.take_restart_turn(server) => {
                self.with_profile_live(index, server, |entry| {
                    entry.next_mod_check = Some(Instant::now() + MOD_TURN_RETRY);
                });
                for update in list.iter().filter(|update| first.contains(&update.id)) {
                    self.profile_note(
                        index,
                        server,
                        format!("Mod update: {}; waiting for another server's restart", detail(update)),
                    );
                }
            }
            ModAction::Restart(list) => {
                // The same countdown as a game update, and a plain restart: the game fetches the mod as it starts.
                // Reserved under the lock that starts the stop; if that fails, the update stays waiting.
                if !self.restart_for_mods(index, server, warn, run) {
                    return;
                }
                self.with_profile_live(index, server, |entry| {
                    for update in &list {
                        entry.mod_updates.insert(
                            update.id,
                            (
                                update.latest,
                                ModStep {
                                    kind: StepKind::Restarted,
                                    run,
                                    update: update.clone(),
                                },
                            ),
                        );
                    }
                });
                let names: Vec<String> = list.iter().map(detail).collect();
                self.profile_note(index, server, format!("Mod update: {}; restarting to load it", names.join(", ")));
                self.share_mod_updates(index, server, &list);
            }
            // The server log only, so servers left to load updates at their next start stay quiet.
            ModAction::Wait(list) => {
                for update in &list {
                    self.profile_note(
                        index,
                        server,
                        format!("Mod update waiting: {}; the game loads it at the next start", detail(update)),
                    );
                }
            }
            ModAction::Stale(list) => {
                for update in list {
                    self.profile_note(index, server, format!("{} still loads the old file after restarting", update.name));
                }
            }
            ModAction::Nothing => {}
        }
    }

    /// Where each server other than this one keeps its install, as written.
    /// Servers running from the same install share its library, which this restart updates before
    /// their own look may come. Each is told of the update in its current run, so it still acts on it.
    fn share_mod_updates(&self, index: usize, server: &Server, list: &[ModUpdate]) {
        let folders: Vec<_> = self
            .config()
            .servers
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != index)
            .map(|(i, s)| (i, s.endpoint.clone(), s.folder.clone()))
            .collect();
        // Comparing folders can read the disk, so no lock is held for it.
        let twins = folders
            .into_iter()
            .filter(|(_, _, folder)| crate::engine::same_folder(Path::new(folder), Path::new(&server.folder)))
            .collect::<Vec<_>>();
        let config = self.config();
        if config
            .servers
            .get(index)
            .is_none_or(|current| current.endpoint != server.endpoint || current.folder != server.folder)
        {
            return;
        }
        let mut live = self.live();
        for (twin, endpoint, folder) in twins {
            if config
                .servers
                .get(twin)
                .is_none_or(|current| current.endpoint != endpoint || current.folder != folder)
            {
                continue;
            }
            let Some(entry) = live.get_mut(twin).filter(|entry| entry.state == State::Running) else {
                continue;
            };
            let run = entry.started;
            for update in list {
                if entry.mod_updates.get(&update.id).is_none_or(|(latest, _)| *latest != update.latest) {
                    entry.mod_updates.insert(
                        update.id,
                        (
                            update.latest,
                            ModStep {
                                kind: StepKind::Waited,
                                run,
                                update: update.clone(),
                            },
                        ),
                    );
                }
            }
        }
    }

    /// Whether this server has the current build, when Steam has a known release for its branch.
    pub(crate) fn up_to_date(&self, index: usize) -> Option<bool> {
        let server = self.server(index)?;
        self.up_to_date_server(&server)
    }

    pub(crate) fn up_to_date_server(&self, server: &Server) -> Option<bool> {
        let folder = Path::new(&server.folder);
        let (branch, _) = steam::update_branch(folder, steam::BranchUpdate::Keep).ok()?;
        let latest = {
            let cache = lock(&self.steam_app_info);
            let (_, text) = cache.as_ref().filter(|(at, _)| at.elapsed() < BUILD_FRESH)?;
            steam::parse_release(text, &branch)?.ok()?
        };
        Some(!update_available(
            steam::installed_build(folder).as_deref(),
            Some(&latest.build),
            &server.rollback_manifest,
        ))
    }

    /// One SteamCMD run answers for every server that asks within the minute.
    pub(crate) fn latest_build_for(&self, steamcmd: &Path, branch: &str) -> Option<String> {
        if steam::branch_is_public(branch) {
            if let Some(known) = known_build(lock(&self.latest_build).as_ref(), Instant::now()) {
                return known;
            }
        } else if let Some((_, text)) = lock(&self.steam_app_info).as_ref().filter(|(at, _)| at.elapsed() < BUILD_FRESH) {
            return steam::app_info_build(text, branch);
        }
        self.ask_steam_builds(steamcmd)
            .and_then(|text| steam::app_info_build(&text, branch))
    }

    pub(crate) fn cached_build_for(&self, branch: &str) -> Option<String> {
        if steam::branch_is_public(branch) {
            return known_build(lock(&self.latest_build).as_ref(), Instant::now()).flatten();
        }
        let info = lock(&self.steam_app_info);
        steam::app_info_build(&info.as_ref().filter(|(at, _)| at.elapsed() < BUILD_FRESH)?.1, branch)
    }

    pub(crate) fn ask_steam_builds(&self, steamcmd: &Path) -> Option<String> {
        let text = steam::latest_app_info(steamcmd)?;
        let now = Instant::now();
        *lock(&self.steam_app_info) = Some((now, text.clone()));
        *lock(&self.latest_build) = Some((now, steam::app_info_build(&text, "public")));
        Some(text)
    }

    /// Looks for a newer server API every half hour, and installs it if the user asked for that.
    fn check_api(self: &Arc<Self>, index: usize, server: &Server) {
        if !server.use_server_api {
            return;
        }
        let due = self.with_profile_live(index, server, |entry| {
            if entry.next_api_check.is_some_and(|at| Instant::now() < at) {
                return None;
            }
            entry.next_api_check = Some(Instant::now() + API_CHECK);
            Some(entry.run_generation)
        });
        let Some(Some(generation)) = due else { return };
        let engine = self.clone();
        let server = server.clone();
        thread::spawn(move || {
            let answer = steam::api_release();
            let config = engine.config();
            if config
                .servers
                .get(index)
                .is_none_or(|stored| stored.endpoint != server.endpoint || stored.folder != server.folder)
            {
                return;
            }
            let mut live = engine.live();
            let Some(entry) = live.get_mut(index) else { return };
            if entry.run_generation != generation {
                entry.next_api_check = None;
                return;
            }
            let (latest, problem) = match &answer {
                Ok(release) => (Some(release.version.clone()), release.problem.clone()),
                Err(problem) => (None, Some(problem.clone())),
            };
            if let Some(problem) = &problem {
                // Noted once, as an offline PC would otherwise fill the console every 2 minutes.
                if entry.api_problem.is_none() {
                    entry.note(problem);
                }
                entry.next_api_check = Some(Instant::now() + steam::api_retry_in());
            }
            entry.api_problem = problem;
            let Some(latest) = latest else { return };
            entry.api_latest = Some(latest.clone());
            if entry.api_mode != crate::engine::ApiMode::Loader || entry.api_problem.is_some() {
                return;
            }
            let state = entry.state;
            let failed = entry.api_failed.clone();
            drop(live);
            drop(config);
            if api_wants_install(&latest, &server.api_version, failed.as_deref())
                && server.auto_update_api
                && server.auto_update
                && state == State::Running
                && engine.api_update_ready(index, &server)
            {
                if let Ok(release) = answer {
                    engine.prepare_api_restart(index, &server, generation, &release);
                }
            }
        });
    }

    /// Zips each player's profile after they join or leave. Wait 20 seconds
    /// for the game to write the file, then keep the newest few.
    /// One worker thread serves every server, so a busy server can't pile up threads.
    fn back_up_players(self: &Arc<Self>, index: usize, server: &Server, sightings: &[(String, String, bool)]) {
        let Ok((server, generation)) = self.player_backup_profile(index, &server.endpoint) else {
            return;
        };
        if !server.safe_map() {
            let why = if launch::alt_save_unusable(&server.extra_args) {
                crate::engine::UNKNOWN_SAVES
            } else {
                "The server's map name is invalid."
            };
            self.profile_note(index, &server, format!("Player backup skipped. {why}"));
            return;
        }
        let engine = Arc::downgrade(self);
        let keep = server.player_keep_setting();
        let (saves, folder) = (server.saves_dir(), server.backups_dir().join(backup::PLAYER_FOLDER));
        let due = Instant::now() + Duration::from_secs(backup::PLAYER_SETTLE_SECONDS);
        {
            let mut jobs = lock(&PLAYER_JOBS);
            for (player, id, joined) in sightings {
                let job = PlayerJob {
                    due,
                    saves: saves.clone(),
                    folder: folder.clone(),
                    server: server.name.clone(),
                    owner: Some((engine.clone(), server.endpoint.clone(), generation)),
                    keep,
                    player: player.clone(),
                    id: id.clone(),
                    joined: *joined,
                    tries: 0,
                };
                queue_player_job(&mut jobs, job);
            }
        }
        if !PLAYER_WORKER.swap(true, Ordering::AcqRel) {
            thread::spawn(run_player_jobs);
        }
    }

    pub(crate) fn tail_log(self: &Arc<Self>, index: usize, server: &Server) {
        let mut news = LogNews::default();
        // What the read needs, copied under a short lock: the disk can be slow (a backup or update
        // copy on the same drive), and the window waits on `live` to draw.
        // A start not yet attached to its process and log would take the last run's records for its own.
        if self.with_profile_live(index, server, |entry| {
            !entry.launching && matches!(entry.state, State::Starting | State::Running | State::Stopping)
        }) != Some(true)
        {
            return;
        }
        let Some(log) = self.log_to_follow(index, server) else {
            return;
        };
        let Some((counting, awaited, was_path, was_pos, seen_pos, mark, started, generation)) =
            self.with_profile_live(index, server, |entry| {
                (
                    entry.state == State::Stopping,
                    entry.awaited_log.clone(),
                    entry.log_path.clone(),
                    entry.log_pos,
                    entry.log_seen.get(&log).copied(),
                    entry.log_marks.get(&log).cloned(),
                    entry.started,
                    entry.run_generation,
                )
            })
        else {
            return;
        };
        let fresh = awaited.as_ref().is_none_or(|old| is_new_log(launch::first_line(&log), old));
        let read = fresh.then(|| read_new_lines(&log, if was_path == log { was_pos } else { seen_pos.unwrap_or(0) }, mark.as_ref()));
        let lines = log_lines(server, read.iter().flatten().flat_map(|(_, text, _)| text.lines()));
        // The server rewrites its own settings file while booting, and that isn't a change the user needs to restart for.
        let ready_stamps = lines
            .iter()
            .any(|(_, event, _)| matches!(event, Some(Event::Ready)))
            .then(|| launch::ini_stamps(server));
        // Resolved now, as the check below runs under the lock and the disk can be slow.
        let real = real_log(&log);
        let mut learning = None;
        let review_attempt;
        {
            let config = self.config();
            if config
                .servers
                .get(index)
                .is_none_or(|stored| stored.endpoint != server.endpoint || stored.folder != server.folder)
            {
                return;
            }
            let mut live = self.live();
            // Another run sharing the install took this log meanwhile, however its folder is written:
            // the next tick looks again.
            if claimed_by_twin(&live, (0..live.len()).filter(|&other| other != index), &log, &real) {
                return;
            }
            let Some(entry) = live.get_mut(index) else { return };
            // A start, or another read, moved on meanwhile: the next tick reads again from there.
            if entry.launching
                || entry.awaited_log != awaited
                || entry.log_path != was_path
                || entry.log_pos != was_pos
                || entry.log_marks.get(&log) != mark.as_ref()
                || entry.started != started
                || entry.run_generation != generation
            {
                return;
            }
            if !fresh {
                if !entry.log_wait_warned && entry.started.is_some_and(|at| at.elapsed() >= NEW_LOG_WAIT) {
                    entry.log_wait_warned = true;
                    entry.note(NO_NEW_LOG);
                }
                return;
            }
            entry.awaited_log = None;
            entry.log_real = real;
            if entry.log_path != log {
                let (old, position) = (std::mem::replace(&mut entry.log_path, log.clone()), entry.log_pos);
                entry.log_seen.insert(old, position);
            }
            match read.flatten() {
                Some((position, _, mark)) => {
                    entry.log_pos = position;
                    entry.log_marks.insert(log.clone(), mark);
                }
                None => {
                    if was_path != log {
                        entry.log_pos = entry.log_seen.get(&log).copied().unwrap_or(0);
                    }
                    return;
                }
            }
            for (line, event, tagged) in lines {
                news.take(entry, line, event, tagged, ready_stamps);
            }
            review_attempt = entry.review_attempt.filter(|_| news.fresh_ready);
            if let Some(elapsed) = news.startup_elapsed {
                let last = !live.iter().any(|e| e.state == State::Starting);
                learning = self.finish_learning(&mut live[index], elapsed, &config.servers[index], config.one_start_at_a_time, last);
            }
        }
        let LogNews {
            sightings,
            profiles,
            alerts,
            startup_elapsed,
            fresh_ready,
            batch_progress,
        } = news;
        if let Some(progress) = batch_progress {
            self.profile_note(index, server, progress);
        }
        if let Some(id) = review_attempt {
            self.record_ready_inputs(server, id);
        }
        if fresh_ready {
            self.history
                .mark_launch(&server.endpoint, crate::history::Kind::Ready, review_attempt);
            self.first_is_ready(&server.endpoint);
        }
        if let Some(elapsed) = startup_elapsed {
            let seconds = elapsed.as_secs();
            let duration = match seconds {
                0 => "less than a second".to_owned(),
                1..60 => format!("{seconds}s"),
                _ => format!("{}m {:02}s", seconds / 60, seconds % 60),
            };
            self.profile_note(index, server, format!("Ready for players {duration} after launch"));
            if let Some(note) = learning {
                self.profile_note(index, server, note);
                self.save_startup_history();
            }
        }
        self.tell_log_alerts(server, counting, alerts);
        if server.player_backup && !sightings.is_empty() {
            self.back_up_players(index, server, &sightings);
        }
        self.remember_sightings(index, server, &sightings, &profiles);
    }

    /// The log of the server's run. None while a profile sharing the install has none known to be its own.
    fn log_to_follow(&self, index: usize, server: &Server) -> Option<PathBuf> {
        // Resolve only this profile's path. An unresolved active sibling may share the install,
        // so require the usual log ownership evidence until its own worker resolves its folder.
        let mine = (!server.folder.trim().is_empty()).then(|| folder_key(Path::new(&server.folder)));
        let logs = mine.as_ref().map(|_| folder_key(&server.logs_dir()));
        let shared = {
            let config = self.config();
            config
                .servers
                .get(index)
                .filter(|stored| stored.endpoint == server.endpoint && stored.folder == server.folder)?;
            let live = self.live();
            let entry = live.get(index)?;
            let resolved = lock(&RESOLVED);
            let mut claimed = Vec::new();
            let mut rivals = Vec::new();
            if let Some((mine, logs)) = mine.as_ref().zip(logs.as_ref()) {
                for (other_index, (other, run)) in config.servers.iter().zip(live.iter()).enumerate() {
                    if other_index == index
                        || other.folder.trim().is_empty()
                        || !matches!(run.state, State::Starting | State::Running | State::Stopping)
                    {
                        continue;
                    }
                    let other_folder = resolved.get(&other.folder).filter(|(_, tried)| tried.is_none()).map(|(key, _)| key);
                    if other_folder.is_some_and(|key| key != mine) {
                        continue;
                    }
                    if !run.log_real.as_os_str().is_empty() {
                        claimed.push(run.log_real.to_string_lossy().into_owned());
                    } else if !run.log_path.as_os_str().is_empty() && (other.folder == server.folder || other_folder == Some(mine)) {
                        claimed.push(log_key_in(logs, &run.log_path));
                    } else {
                        rivals.push(run_began(run).unwrap_or(i64::MIN));
                    }
                }
            }
            // While the loader hasn't handed over, the game holding the log isn't this run's process yet.
            (!claimed.is_empty() || !rivals.is_empty()).then(|| {
                (
                    claimed,
                    rivals,
                    run_began(entry),
                    entry.process.as_ref().filter(|_| !entry.on_loader).map(Process::pid),
                    entry.log_path.clone(),
                )
            })
        };
        // A profile sharing the install follows its own run's log, never one a sibling's run reads.
        match shared {
            None => Some(server.current_log()),
            Some((claimed, rivals, Some(began), pid, current)) => {
                let own = own_log_held_by(server, began, pid, &current, &claimed, &rivals, recent_holders);
                // The log it followed is no longer its own, and none is: let it go, so the sibling
                // it belongs to can take it. Where it got to is kept, should it turn out to be its after all.
                if own.is_none() && !current.as_os_str().is_empty() {
                    self.with_profile_live(index, server, |entry| {
                        if entry.log_path == current {
                            let (old, position) = (std::mem::take(&mut entry.log_path), entry.log_pos);
                            entry.log_seen.insert(old, position);
                            entry.log_real = PathBuf::new();
                        }
                    });
                }
                own
            }
            Some((.., None, _, _)) => None,
        }
    }

    /// Posts what a log read told, leaving out the countdown lines the server repeated into chat.
    fn tell_log_alerts(&self, server: &Server, counting: bool, alerts: Vec<(Alert, Option<String>, Tone)>) {
        let wording = alerts.iter().any(|alert| alert.0 == Alert::Chat).then(|| {
            let config = self.config();
            (config.stop_texts.clone(), config.shutdown_reason.clone())
        });
        let countdown_alert = webhooks::is_on(server, Alert::Countdown);
        for (kind, text, tone) in alerts {
            let echo = |(texts, reason): &(StopTexts, String)| {
                text.as_deref()
                    .is_some_and(|line| webhooks::countdown_echo(line, countdown_alert, server.alert_ten_seconds, counting, texts, reason))
            };
            if kind == Alert::Chat && wording.as_ref().is_some_and(echo) {
                continue;
            }
            self.alert(server, kind, text.as_deref(), tone);
        }
    }

    /// Keeps who a log read saw in the server's player history, saved some time later.
    fn remember_sightings(&self, index: usize, server: &Server, sightings: &[(String, String, bool)], profiles: &[(String, String)]) {
        let mut changed = !sightings.is_empty();
        if !changed && profiles.is_empty() {
            return;
        }
        if let Some(stored) = self
            .config()
            .servers
            .get_mut(index)
            .filter(|stored| stored.endpoint == server.endpoint)
        {
            for (name, id, joined) in sightings {
                stored.remember_player(name, id, *joined);
            }
            for (id, profile) in profiles {
                changed |= stored.remember_profile(id, profile);
            }
        }
        // Every join and leave would otherwise rewrite the whole settings file.
        if changed {
            lock(&self.players_unsaved).get_or_insert_with(Instant::now);
        }
    }

    /// Whether the run that just ended closed over a damaged world save, by the end of its own log.
    fn world_damaged(&self, index: usize, server: &Server) -> bool {
        let Some(log) = self.log_to_follow(index, server) else {
            return false;
        };
        // Until its new log is there, the one found is an earlier run's.
        let awaited = self.live().get(index).and_then(|entry| entry.awaited_log.clone());
        awaited.is_none_or(|old| is_new_log(launch::first_line(&log), &old)) && ends_with_damaged_world(&log)
    }

    pub(crate) fn watch_process(self: &Arc<Self>, index: usize, server: &Server) {
        let use_cpu = self.config().use_cpu_settings;
        let failed_wait = self.failed_start_wait();
        // Checked before looking for the game, so one started just as the loader ended is still found.
        let (run, process, ids) = {
            let config = self.config();
            let Some(current) = config.servers.get(index).filter(|s| s.endpoint == server.endpoint) else {
                return;
            };
            let live = self.live();
            let Some(entry) = live.get(index) else { return };
            (
                crate::engine::RunKey::capture(index, current, entry),
                entry.process.clone(),
                entry.on_loader.then(|| crate::engine::loader_ids(&live, index)).flatten(),
            )
        };
        // Check whether the process exited and look for the game without holding shared state.
        let ended = process.as_ref().is_some_and(|process| !process.alive());
        #[cfg(target_os = "linux")]
        let stop = process
            .as_ref()
            .filter(|_| ended)
            .map(|process| crate::linux::game::stop_state(&server.endpoint, process))
            .unwrap_or_default();
        #[cfg(target_os = "linux")]
        let ended = ended && !stop.waiting;
        #[cfg(test)]
        let ended = ended || lock(&self.pretend_supervise_ended).contains(&server.endpoint);
        let game = ids.and_then(|ids| crate::engine::game_of_loader(ids, server));
        // Asked before the end is looked at, below. Windows ends the servers itself then, which is no crash.
        let session_ending = self.session_ending();
        #[cfg(feature = "desktop")]
        let no_api_build = ended && self.api_build_missing(server);
        #[cfg(not(feature = "desktop"))]
        let no_api_build = false;
        let world_damaged = ended && self.world_damaged(index, server);
        #[cfg(target_os = "linux")]
        let auto_start_pause = stop.asked.then(|| self.auto_start_pause());
        // The game, not its loader, is what a later look finds running, so its launch record names the game.
        let game_run = game.as_ref().and_then(|game| game.created().map(|created| (game.pid(), created)));
        if let Some(game) = &game {
            // Track the game process for resource measurements and shutdown.
            if use_cpu && server.cpus_limited() {
                game.set_cpus(&server.name, server.cpu_mask, &server.cpu_extra);
                crate::process::warn_missing_cpus(&server.name, server.cpu_mask, &server.cpu_extra, false);
            }
            if use_cpu && server.priority != 0 {
                game.set_priority(&server.name, server.priority);
            }
        }
        // A poll that finds the last one still waiting for its answer is left out and stays due.
        let poll_idle = POLLS.with_borrow(|polls| polls.as_ref().is_none_or(|polls| !polls.busy()));
        let (poll, end, record, sample) = {
            let mut config = self.config();
            if config.servers.get(index).is_none_or(|s| s.endpoint != server.endpoint) {
                return;
            }
            let mut live = self.live();
            // Claimed under this hold, so a game another server took meanwhile is never followed twice.
            let game = game.filter(|game| !crate::engine::followed_elsewhere(&live, index, game.pid()));
            let Some(entry) = live.get_mut(index).filter(|entry| run.matches(entry)) else {
                return;
            };
            // Only if the loader found is still the one being followed.
            let game = game.filter(|_| entry.on_loader);
            let followed = game.is_some();
            let record = game_run
                .filter(|_| followed)
                .map(|run| (run, entry.applied_line.clone(), entry.api_mode, entry.review_attempt));
            if let Some(game) = game {
                entry.process = Some(game);
                entry.on_loader = false;
                entry.game_seen = true;
                entry.last_sample = None;
            }
            let exited = ended && !followed;
            #[cfg(target_os = "linux")]
            if exited && stop.asked {
                entry.exit_asked = true;
            }
            let mut end = exited.then(|| {
                end_run(
                    entry,
                    server,
                    session_ending,
                    failed_wait,
                    #[cfg(target_os = "linux")]
                    stop.not_saved,
                    #[cfg(target_os = "linux")]
                    auto_start_pause,
                )
            });
            if let Some((end, log)) = end.as_mut().and_then(|end| end.log.take().map(|log| (end, log))) {
                // Another server of this install may have written the newest log, so none is better than a guess.
                let shared = || config.servers.iter().filter(|s| s.folder == server.folder).count() > 1;
                let from = if log.file.is_empty() && shared() { log.to } else { log.from };
                let log = crate::checks::RunLog { from, ..log };
                end.log = Some(log.clone());
                end.no_api_build = no_api_build;
                end.world_damaged = world_damaged;
                entry.world_damaged = world_damaged;
                // One that was being stopped was going to be down, or is started again by what it was stopped for.
                if !server.auto_start && end.failure != Some(CRASHED_COUNTING) {
                    entry.down = Some(crate::engine::DownRun::here(entry.run_generation));
                    let mark = crate::config::DownMark {
                        at: log.to,
                        early: end.failure == Some(EARLY_EXIT),
                        ran: end.ran,
                        no_api_build,
                        world_damaged,
                        log: Some(log),
                        ..Default::default()
                    };
                    config.mark_down(&server.endpoint, mark);
                }
            }
            let settled = entry.state == State::Running && entry.started.is_some_and(|at| at.elapsed() >= QUICK_DEATH);
            if settled {
                entry.quick_deaths = 0;
            }
            let sample = take_run_sample(entry);
            // Stamped under this hold, so it is this run's poll that is taken.
            let poll = (poll_idle && take_due_poll(entry)).then(|| launch_of(entry));
            (poll, end, record, sample)
        };
        if let Some(memory) = sample.and_then(|sample| self.sample_run(index, server, sample)) {
            crate::engine::write_app_log(&server.name, &memory);
        }
        // Disk work, so after letting go of `live`.
        if let Some((run, line, mode, attempt)) = record.filter(|(_, line, _, _)| !line.is_empty()) {
            if let Some(id) = attempt {
                self.review_followed_game(server, id, run);
            }
            self.one_shots_passed_by(&server.endpoint, run);
            if let Err(error) = launch::record_launch_mode(server, run, &line, mode) {
                self.profile_note(
                    index,
                    server,
                    format!(
                        "Could not keep a note of the launch line, so its ports are guessed if this app restarts while it runs: {error}"
                    ),
                );
            }
        }
        if let Some(end) = end {
            self.tell_run_end(index, server, session_ending, end);
            #[cfg(target_os = "linux")]
            if let Some(process) = process.as_ref().filter(|_| stop.not_saved) {
                crate::linux::game::report_stop_failure(&server.endpoint, Some(process), || {});
            }
        }
        if let Some(launched) = poll {
            // The console can be slow to answer, so it is asked away from this pass, on a thread
            // this profile's own thread keeps and that ends with it. If no thread can be made, the
            // poll is already stamped, so it is tried again when the next one is due, not every pass.
            POLLS.with_borrow_mut(|polls| {
                if polls.is_none() {
                    #[cfg(test)]
                    let ended = Ended(self.supervise_ended.clone());
                    #[cfg(test)]
                    self.supervise_threads.fetch_add(1, Ordering::Relaxed);
                    *polls = Worker::start("player poll", move |(engine, index, server, launched): Poll| {
                        #[cfg(test)]
                        let _ = &ended;
                        if let Some(engine) = engine.upgrade() {
                            engine.ask_who_is_on(index, &server, launched);
                        }
                    });
                }
                // Only this thread wakes it and it was idle above, so it still is.
                if let Some(polls) = polls.as_ref() {
                    polls.wake((Arc::downgrade(self), index, server.clone(), launched));
                }
            });
        }
    }

    fn sample_run(&self, index: usize, server: &Server, (generation, at, mut process): RunSample) -> Option<String> {
        #[cfg(test)]
        if let Some(sample) = tests::DURING_SAMPLE.take() {
            sample(self);
        }
        #[cfg(windows)]
        let usage = process.as_mut().map(Process::sample_with_commit);
        #[cfg(not(windows))]
        let usage = process.as_mut().map(|process| {
            let (cpu, resident) = process.sample();
            (cpu, resident, resident)
        });
        self.with_profile_live(index, server, |entry| {
            let same_process = match (&entry.process, &process) {
                (Some(current), Some(sampled)) => current.same_handle(sampled),
                (None, None) => true,
                _ => false,
            };
            if entry.run_generation != generation || entry.last_sample != Some(at) || !same_process {
                return None;
            }
            if let Some(usage) = usage {
                entry.process = process;
                (entry.cpu, entry.memory, entry.private_commit) = (usage.0, usage.1, Some(usage.2));
                if entry.state == State::Starting {
                    entry.measure_load_peak(usage.1.max(usage.2));
                }
            }
            if !wants_memory_restart(entry, server) {
                return None;
            }
            entry.memory_over = 0;
            entry.restart_wanted = Some(Instant::now());
            entry.restart_memory = true;
            let text = format!(
                "Using more than {} GB of memory, so the server will restart",
                server.memory_restart_gb
            );
            entry.note(&text);
            Some(text)
        })
        .flatten()
    }

    /// Tells that a run ended, and lets go of what was kept for it.
    fn tell_run_end(self: &Arc<Self>, index: usize, server: &Server, session_ending: bool, end: RunEnd) {
        let RunEnd {
            failure,
            outside,
            unused,
            quick,
            ran,
            counted_for,
            log,
            no_api_build,
            world_damaged,
            #[cfg(target_os = "linux")]
            not_saved,
        } = end;
        #[cfg(not(target_os = "linux"))]
        let not_saved = false;
        // One post for one end: the failure's own, or "stopped" when that one isn't sent.
        let kind = if matches!(failure, Some(CRASHED | EARLY_EXIT | CRASHED_COUNTING)) {
            crate::history::Kind::UnexpectedExit
        } else {
            crate::history::Kind::Stopped
        };
        self.history.mark(&server.endpoint, kind);
        if log.is_some() && !server.auto_start {
            self.save_soon();
        }
        let told = failure.is_some_and(|failure| {
            let failure = &if matches!(failure, CRASHED | EARLY_EXIT) {
                end_text(failure == EARLY_EXIT, ran, server.auto_start, quick, no_api_build, world_damaged)
            } else if failure == CRASHED_COUNTING {
                countdown_end_text(ran, counted_for)
            } else {
                failure.to_owned()
            };
            // One that keeps dying was told of when Keep running slowed down.
            if quick.is_some_and(|(deaths, _)| deaths > QUICK_DEATHS_MOST) {
                self.with_profile_live(index, server, |entry| entry.note(failure));
                crate::engine::write_app_log_as(crate::engine::LogLevel::Error, &server.name, failure);
                return false;
            }
            let fresh = self.profile_failure(index, server, failure);
            if !fresh {
                crate::engine::write_app_log_as(crate::engine::LogLevel::Error, &server.name, failure);
            }
            let row = if server.auto_start {
                quick.is_some_and(|(deaths, _)| deaths == QUICK_DEATHS_MOST)
            } else {
                counted_for.is_none()
            };
            if log.is_some() {
                self.link_notice(&server.endpoint, failure, log.clone(), row);
            }
            fresh && crate::webhooks::reaches(server, &self.config().hooks, Alert::Failed)
        });
        if failure.is_none() {
            crate::engine::write_app_log(&server.name, "Server stopped");
        }
        // Both leave a run whose switches were switched off as it came up alone.
        if unused {
            self.forget_one_shots(&server.endpoint, true);
        } else {
            self.end_unseen_one_shots(index, server);
        }
        match quick {
            Some((deaths, wait)) if deaths < QUICK_DEATHS_MOST && !wait.is_zero() => self.profile_note(
                index,
                server,
                format!(
                    "It went down soon after starting {deaths} times in a row, so Keep running waits {} minutes before the next try",
                    wait.as_secs() / 60
                ),
            ),
            _ => {}
        }
        self.forget_rcon(server);
        if server.lock_ini && !server.folder.trim().is_empty() {
            let servers: Vec<(usize, String)> = self
                .config()
                .servers
                .iter()
                .enumerate()
                .map(|(i, s)| (i, s.folder.clone()))
                .collect();
            let others = install_twins(&servers, server);
            let shared_active = {
                let config = self.config();
                let live = self.live();
                others.into_iter().any(|i| {
                    config.servers.get(i).is_some_and(|s| s.endpoint != server.endpoint && s.lock_ini)
                        && live
                            .get(i)
                            .is_some_and(|entry| matches!(entry.state, State::Starting | State::Running | State::Stopping))
                })
            };
            if !shared_active {
                crate::ini::set_locked(&server.ini_dir(), false);
            }
        }
        if session_ending {
            // Every server stops with the session, so none is news.
        } else if failure.is_none() {
            self.alert(server, Alert::Stopped, None, Tone::Info);
            // A stop asked for here adds no notice.
            if outside {
                self.notify(Some(server), crate::notices::Tone::Info, "Stopped");
            }
        } else if !told && !not_saved {
            self.alert(server, Alert::Stopped, None, Tone::Info);
        }
    }

    /// Asks the run `launched` who is on, on a thread of its own, and takes the answer, or that there was none.
    fn ask_who_is_on(&self, index: usize, server: &Server, launched: (Option<u32>, Option<Instant>)) {
        let reply = self.rcon_checked(server, "ListPlayers");
        // The list may have been reordered or the server swapped while rcon waited.
        if !self.same_server(index, server) {
            return;
        }
        let timeout = self.config().server_timeout_minutes;
        let starting = self.with_profile_live(index, server, |entry| {
            entry.state == State::Starting && launch_of(entry) == launched
        });
        let applied = (reply.is_ok() && starting == Some(true)).then(|| launch::ini_stamps(server));
        let mut went_silent = false;
        let mut answered_attempt = None;
        // A reply from a process that has since stopped or been replaced says nothing about the new one.
        self.with_profile_live(index, server, |live| {
            if launch_of(live) != launched {
                return;
            }
            let console = crate::engine::launched_binds(live.run_binds.as_ref(), live.process.is_some(), server).rcon_enabled;
            live.console_down = console && reply.is_err();
            match reply {
                Ok(reply) => {
                    if console && live.run_binds.as_ref().is_some_and(|b| !b.guessed) {
                        answered_attempt = live.review_attempt;
                    }
                    // An answer not known to be whole would drop players from the roster, so the last full one stays.
                    live.roster_partial = !reply.complete;
                    let fresh = logwatch::players(&reply.text);
                    let (shrinks, stale) = (
                        fresh.len() < live.players.len(),
                        live.roster_at.is_none_or(|at| at.elapsed() >= ROSTER_STALE),
                    );
                    if accept_roster(&mut live.roster_pending, &reply.text, reply.complete, shrinks, stale) {
                        live.players = logwatch::keep_profiles(fresh, &live.players);
                        live.roster_at = Some(Instant::now());
                    }
                    live.last_answer = Some(Instant::now());
                    if let Some(stamps) = applied.filter(|_| live.state == State::Starting) {
                        live.state = State::Running;
                        live.adopted = false;
                        live.applied_ini = stamps;
                        live.note("The console answered, so the server is up");
                    }
                    if live.not_responding {
                        live.not_responding = false;
                        live.note("The server is answering again");
                    }
                }
                Err(_) => {
                    // Only polls with nothing failing between them count as repeats.
                    live.roster_pending = None;
                    let silent = live.last_answer.get_or_insert_with(Instant::now).elapsed();
                    // With no login for this run, as `console_login`, nothing was asked, so the silence says nothing.
                    let login = live.run_password.is_some() && live.run_binds.as_ref().is_some_and(|binds| !binds.guessed);
                    // With console access off there's never an answer to wait for.
                    went_silent =
                        console && login && live.state == State::Running && !live.not_responding && silent_too_long(silent, timeout);
                    if went_silent {
                        live.not_responding = true;
                        // An incomplete list from before it stopped answering no longer holds a hung server up.
                        live.roster_partial = false;
                        live.note(format!("The server hasn't answered for {timeout} minutes"));
                    }
                }
            }
        });
        if let Some(id) = answered_attempt {
            self.record_console_answer(server, id);
        }
        if went_silent {
            self.alert(server, Alert::NotResponding, None, Tone::Info);
        }
    }

    /// Reads the game version once per copy of the server program, away from the window's thread.
    fn check_version(self: &Arc<Self>, index: usize, server: &Server) {
        if !server.installed() || self.state_of(index).is_none_or(|state| state.is_steam_job()) {
            return;
        }
        let exe = server.server_exe();
        let Some(stamp) = file_stamp(&exe) else { return };
        let waiting = self
            .live()
            .get(index)
            .and_then(|l| l.version_retry)
            .is_some_and(|at| Instant::now() < at);
        if stamp == server.ark_version_stamp || waiting || self.version_busy.swap(true, Ordering::AcqRel) {
            return;
        }
        let engine = self.clone();
        let folder = server.folder.clone();
        thread::spawn(move || {
            let _busy = ClearWhenDropped(engine.clone(), |e| &e.version_busy);
            let version = arkversion::of_file(&exe);
            let Ok(version) = version else {
                // Not stamped, so it is read again, but not every second while the file stays unreadable.
                let config = engine.config();
                let mut live = engine.live();
                for (_, entry) in config.servers.iter().zip(live.iter_mut()).filter(|(s, _)| s.folder == folder) {
                    entry.version_retry = Some(Instant::now() + VERSION_RETRY);
                }
                return;
            };
            // Every server using this folder, or the others would ask for it to be read again.
            for stored in engine.config().servers.iter_mut().filter(|s| s.folder == folder) {
                // A version the program doesn't show keeps the last one known.
                if let Some(version) = &version {
                    stored.ark_version.clone_from(version);
                }
                stored.ark_version_stamp = stamp;
            }
            engine.save();
        });
    }

    /// Shows what changed in the settings files, once either option for it is on.
    fn watch_ini(&self, index: usize, server: &Server) {
        let (show, warn, repeatable) = {
            let config = self.config();
            (
                config.display_ini_changes,
                config.ini_change_warning,
                config.repeatable_settings.clone(),
            )
        };
        if !show && !warn {
            return;
        }
        let stamps = launch::ini_stamps(server);
        if self.with_profile_live(index, server, |entry| entry.ini_seen == stamps) != Some(false) {
            return;
        }
        let folder = server.ini_dir();
        // A file that's busy is looked at again on a later tick, not reported as emptied.
        let [Ok(game), Ok(settings)] = INI_FILES.map(|name| crate::ini::read_text(&folder.join(name))) else {
            return;
        };
        let texts = [game, settings];
        let mut changed = None;
        let mut log_only = Vec::new();
        let running = {
            let config = self.config();
            if config
                .servers
                .get(index)
                .is_none_or(|stored| stored.endpoint != server.endpoint || stored.folder != server.folder)
            {
                return;
            }
            let mut live = self.live();
            let Some(entry) = live.get_mut(index) else { return };
            entry.ini_seen = stamps;
            // The game rewrites these files as it exits, which is no news to whoever is watching.
            let stopping = entry.state == State::Stopping;
            // The first look only remembers the files, as there's nothing to compare yet.
            if let Some(before) = entry.ini_text.replace(texts.clone()) {
                for ((name, old), new) in INI_FILES.iter().zip(&before).zip(&texts) {
                    let lines = crate::ini::changed_lines(old, new, &repeatable);
                    if lines.is_empty() {
                        continue;
                    }
                    changed = Some(*name);
                    if show {
                        let mut report = vec![format!("{name} changed")];
                        report.extend(lines.iter().take(MAX_INI_LINES).cloned());
                        if lines.len() > MAX_INI_LINES {
                            report.push(format!("and {} more lines", lines.len() - MAX_INI_LINES));
                        }
                        if stopping {
                            log_only.append(&mut report);
                        } else {
                            report.into_iter().for_each(|line| entry.note(line));
                        }
                    }
                }
            }
            // While starting, this app writes these files itself.
            entry.state == State::Running
        };
        for line in log_only {
            crate::engine::write_app_log(&server.name, &line);
        }
        if let Some(name) = changed.filter(|_| warn && running) {
            self.toast(format!("{name} changed while {} is running", server.name));
        }
    }

    /// With one restart at a time on, takes the shared turn. False means another server has it.
    fn take_restart_turn(&self, server: &Server) -> bool {
        if !self.config().one_restart_at_a_time {
            return true;
        }
        let owner = restart_owner(server);
        let mut hold = lock(&self.restart_hold);
        if hold.as_ref().is_some_and(|(holder, ..)| *holder != owner) {
            return false;
        }
        *hold = Some((owner, Instant::now(), None));
        true
    }

    /// Hands back a turn taken for a restart that didn't go ahead, so the next server needn't wait for it.
    fn give_back_restart_turn(&self, server: &Server) {
        let owner = restart_owner(server);
        let mut hold = lock(&self.restart_hold);
        if hold.as_ref().is_some_and(|(holder, ..)| *holder == owner) {
            *hold = None;
        }
    }

    /// Lets the next server restart once the holder is back up and the cool-down has passed.
    pub(crate) fn release_restart_hold(&self) {
        // Turning the option off mid-wait frees everyone at once.
        if !self.config().one_restart_at_a_time {
            *lock(&self.restart_hold) = None;
            return;
        }
        let Some((owner, since, _)) = lock(&self.restart_hold).clone() else {
            return;
        };
        // Found by its id, as removing a server shifts the indexes of the ones after it, and servers can share a folder.
        let (index, limit) = {
            let config = self.config();
            let found = config.servers.iter().enumerate().find(|(_, s)| restart_owner(s) == owner);
            (found.map(|(i, _)| i), found.map_or(0, |(_, s)| s.startup_timeout_minutes))
        };
        let state = index.and_then(|i| self.state_of(i));
        let queued = self.queue_busy.load(Ordering::Relaxed) || index.is_some_and(|i| self.waiting_for(i).is_some());
        let stuck = index.is_some_and(|i| self.restart_stuck(i, since, limit, queued));
        // The work after its stop keeps the turn too, unless it is what hung.
        let queued = queued || index.is_some_and(|i| self.live().get(i).is_some_and(|entry| entry.after_stop));
        #[cfg(test)]
        if let Some(before_release) = tests::BEFORE_RESTART_RELEASE.take() {
            before_release();
        }
        let mut hold = lock(&self.restart_hold);
        let Some((holder, acquired, up)) = hold.as_mut() else { return };
        if *holder != owner || *acquired != since {
            return;
        }
        // Back up is the normal end. A server that sits stopped with nothing queued for it never
        // came back: it failed to start, crashed, or was stopped by hand.
        let settled_wait = match state {
            Some(State::Running) => Some(RESTART_COOLDOWN),
            Some(State::Stopped) if !queued => Some(RESTART_ABANDONED),
            _ => None,
        };
        *up = settled_wait.and_then(|_| up.or_else(|| Some(Instant::now())));
        let done = settled_wait.zip(*up).is_some_and(|(wait, at)| at.elapsed() >= wait);
        if state.is_none() || since.elapsed() >= RESTART_WAIT || done || stuck {
            *hold = None;
        }
        drop(hold);
        if let Some(index) = index.filter(|_| stuck && !done) {
            self.fail(
                Some(index),
                "Its restart still hasn't finished, so the next server's restart goes ahead",
            );
        }
    }

    /// Whether a restart has held its turn too long: starting past its limit, or stopping or busy past
    /// its countdown with nothing queued for it. An update can take as long as RESTART_WAIT.
    fn restart_stuck(&self, index: usize, since: Instant, limit: u32, queued: bool) -> bool {
        let limit = Duration::from_secs(u64::from(limit) * 60);
        let countdown = Duration::from_secs(u64::from(self.restart_countdown().max(TIMED_COUNTDOWN_MINUTES)) * 60);
        let live = self.live();
        let Some(entry) = live.get(index) else { return false };
        match entry.state {
            State::Starting => entry.started.is_some_and(|at| {
                // Only the start made after its one retry has its own limit: the first is about to be retried.
                let retried = entry.startup_retry.is_some_and(|retry| at >= retry) && !limit.is_zero();
                at.elapsed() >= if retried { limit } else { limit.max(RESTART_STUCK_START) }
            }),
            State::Stopping | State::Busy => !queued && !entry.in_countdown && since.elapsed() >= countdown + RESTART_STUCK,
            // A slow update, or one still waiting for its turn, isn't hung: taking more servers down
            // would only have them wait behind the same SteamCMD.
            State::Running | State::Stopped | State::Updating | State::Installing => false,
        }
    }

    #[cfg(test)]
    fn run_schedules(self: &Arc<Self>, index: usize, server: &Server) {
        self.run_schedules_at(index, server, Local::now());
    }

    fn run_schedules_at(self: &Arc<Self>, index: usize, server: &Server, now: DateTime<Local>) {
        let countdown = schedule::round_countdown(self.restart_countdown());
        // The first backup time follows the newest of this map's own backup zips on disk. A new map
        // or backup folder works it out again.
        let profile = self.backup_profile(index, &server.endpoint);
        match &profile {
            Ok(_) => self.worked(&server.endpoint, crate::engine::BACKUP_PLACE),
            Err(why) => self.backup_place_unknown(index, &server.endpoint, why),
        }
        let target = profile.ok().map(|profile| (profile.map.clone(), profile.backups_dir()));
        // Restarts that won't happen, for the console and the app's log once nothing is held.
        let mut said: Vec<String> = Vec::new();
        let (running, gave_up, scan, backup_due, wanted) = {
            let mut config = self.config();
            if config.servers.get(index).is_none_or(|current| current.endpoint != server.endpoint) {
                return;
            }
            let mut live = self.live();
            let Some(entry) = live.get_mut(index) else { return };
            let running = entry.state == State::Running;
            let mut short_notice = entry.restart_warning.replace(countdown).is_some_and(|old| old != countdown);
            let saved = config.restarts_handled.get(&server.endpoint).copied();
            short_notice |= plan_restart(entry, server, running, now, countdown, saved, &mut said);
            // Back up, or still up, ahead of that restart's time with nothing waiting: it was made or called
            // off, which must hold if the app reopens before then. One cut short by the app closing isn't saved.
            let over = entry
                .restart_handled
                .filter(|due| running && *due > now && entry.restart_wanted.is_none())
                .map(|due| due.timestamp());
            if over.is_some() && config.restarts_handled.get(&server.endpoint).copied() != over {
                config.restarts_handled.retain(|_, at| *at > now.timestamp());
                config.restarts_handled.extend(over.map(|at| (server.endpoint.clone(), at)));
                self.save_soon();
            }
            if let Some(line) = take_due_restart(entry, server, running, now, countdown, short_notice) {
                said.push(line);
            }
            take_timed_restart(entry, server, running);
            if drop_unwanted_restart(entry, server) {
                said.push("The waiting restart was dropped, as its schedule was switched off".into());
            }
            let gave_up = give_up_restart(entry, running);
            let period = Duration::from_secs(u64::from(server.backup_period()) * 60);
            let apart = Duration::from_secs(60 * index as u64);
            if !running {
                entry.backup_warning_at = None;
            }
            let scan = plan_backup(entry, &target, now, period, apart);
            let backup_due = take_due_backup(entry, running, period, apart);
            (running, gave_up, scan, backup_due, WantedRestart::of(entry))
        };
        for line in said {
            self.profile_note(index, server, line);
        }
        if gave_up {
            self.profile_failure(index, server, RESTART_GAVE_UP);
        }
        if let (Some(token), Some(target)) = (scan, target) {
            let engine = self.clone();
            thread::spawn(move || {
                let last = backup::newest_of_map(&target.1, &target.0);
                // Found by its token, as servers may have been removed or reordered meanwhile.
                crate::engine::deliver_backup_scan(&mut engine.live(), token, (target, last));
            });
        }
        if let Some(wanted) = wanted.filter(|_| running) {
            self.begin_wanted_restart(index, server, now, countdown, wanted);
        }
        if running && backup_due {
            // The timer has moved on a whole period, so one that can't begin now is tried again sooner.
            if let Err(why) = self.backup_as(index, Some(&server.endpoint), crate::engine::BackupKind::Timed) {
                self.timed_backup_missed(index, &server.endpoint, &why);
            }
        }
    }

    /// Stops the server for a restart that is wanted, if its turn has come.
    fn begin_wanted_restart(self: &Arc<Self>, index: usize, server: &Server, now: DateTime<Local>, countdown: u32, wanted: WantedRestart) {
        let WantedRestart {
            timed,
            memory,
            deadline,
            waited,
            ..
        } = wanted;
        if !self.take_restart_turn(server) {
            if !waited {
                let config = self.config();
                let matches = config.servers.get(index).is_some_and(|s| s.endpoint == server.endpoint);
                let mut live = self.live();
                if let Some(entry) = live.get_mut(index).filter(|entry| matches && wanted.still_waiting(entry)) {
                    entry.restart_blocked = true;
                    entry.note("Waiting for another server's restart");
                }
            }
        } else {
            // Consume the request as the stop is reserved, not ahead of it. A replacement
            // run can't be stopped or inherit a respawn for a stop that never went ahead.
            let scheduled_basis = (!timed && !memory).then(|| restart_basis(server));
            let prepare = |entry: &mut crate::engine::Live, current: &Server| {
                if !wanted.still_waiting(entry)
                    || !restart_still_wanted(current, timed, memory)
                    || scheduled_basis.is_some_and(|basis| basis != restart_basis(current))
                {
                    return false;
                }
                entry.restart_wanted = None;
                entry.scheduled_restart_due = None;
                entry.restart_blocked = false;
                entry.restart_memory = false;
                // A cancelled countdown must not begin again at once.
                if std::mem::take(&mut entry.restart_timed) {
                    entry.timed_since = None;
                    entry.timed_due = None;
                }
                true
            };
            let (minutes, after) = if timed {
                (TIMED_COUNTDOWN_MINUTES, After::Timed)
            } else if memory {
                (countdown, After::Memory)
            } else {
                (countdown, After::Scheduled)
            };
            // A turn granted after the scheduled time still gives the players their full warning.
            // Nor is it waited for past that warning, which a clock put back meanwhile would do.
            let within = now + TimeDelta::minutes(i64::from(countdown) + 1);
            let due = deadline.filter(|at| after == After::Scheduled && (!waited || *at > now) && *at <= within);
            let began = self.stop_planned_checked(index, &server.endpoint, minutes, after, due, prepare);
            if began {
                if timed {
                    self.profile_note(
                        index,
                        server,
                        format!("Restarting after running {} hour(s)", server.restart_every_hours),
                    );
                }
            } else {
                self.give_back_restart_turn(server);
            }
        }
    }
}

/// How a run ended, for once nothing is held.
#[derive(Default)]
struct RunEnd {
    /// What is told of it, when nobody asked for it.
    failure: Option<&'static str>,
    /// Asked to close, but not here.
    outside: bool,
    /// It can't have used its one-time switches.
    unused: bool,
    /// How many times in a row it died quickly, and how long Keep running now waits.
    quick: Option<(u32, Duration)>,
    /// How many seconds it ran, 0 when that can't be told.
    ran: u64,
    /// What players were counted down to as it crashed.
    counted_for: Option<After>,
    /// Its log, when it went down by itself.
    log: Option<crate::checks::RunLog>,
    no_api_build: bool,
    world_damaged: bool,
    #[cfg(target_os = "linux")]
    not_saved: bool,
}

/// Takes the end of a run whose process has gone into the server's entry.
fn end_run(
    entry: &mut crate::engine::Live,
    server: &Server,
    session_ending: bool,
    failed_wait: Duration,
    #[cfg(target_os = "linux")] not_saved: bool,
    #[cfg(target_os = "linux")] auto_start_pause: Option<Duration>,
) -> RunEnd {
    // Up or coming up with no stop asked for, in or outside this app: it crashed or was ended from outside.
    let unasked = !entry.exit_asked && !session_ending;
    // The game is told to exit only once its countdown is over, and a crash while it closes is no news.
    let counting = unasked && entry.state == State::Stopping && entry.in_countdown;
    // Called off as it crashed, as a plugin change is by the crash itself: nothing follows, and nobody wanted it down.
    let left_down = counting && (entry.plugin_maintenance || entry.cancel.load(Ordering::Relaxed));
    if left_down {
        entry.auto_start_paused_until = None;
    }
    let crash = if unasked && exited_early(entry.state, entry.started) {
        Some(EARLY_EXIT)
    } else if unasked && matches!(entry.state, State::Running | State::Starting) || left_down {
        Some(CRASHED)
    } else {
        None
    };
    let counted_for = (counting && !left_down).then(|| entry.stop_after.unwrap_or(After::Nothing));
    let told = crash.or(counted_for.map(|_| CRASHED_COUNTING));
    #[cfg(target_os = "linux")]
    let failure = if not_saved { Some(LINUX_STOP_NOT_SAVED) } else { told };
    #[cfg(not(target_os = "linux"))]
    let failure = told;
    // Asked to close, but not by a stop or force stop here.
    let asked_outside = entry.exit_asked && !entry.cancel.load(Ordering::Relaxed);
    let outside = failure.is_none() && !session_ending && asked_outside;
    #[cfg(target_os = "linux")]
    if let Some(pause) = auto_start_pause.filter(|_| asked_outside && !session_ending) {
        entry.auto_start_paused_until = Some(Instant::now() + pause);
    }
    // No crash while the session ends, but told should it go on after all.
    // One asked to close is stopping already, by its log.
    entry.ended_with_session =
        session_ending && (asked_outside || !entry.exit_asked && matches!(entry.state, State::Running | State::Starting));
    // Never said to be up, and ended before it can have loaded its world: the longer of what
    // Windows and this app saw of it, as a run taken over began before this app saw it.
    let ready = entry.state == State::Running || entry.event_counts[Event::Ready.slot()] > 0;
    let age = entry.process.as_ref().map(Process::age);
    let lived = age.flatten().max(entry.started.map(|at| at.elapsed()));
    // None by a clock put right since: a run taken over may then be much older than this app saw it.
    let known = age != Some(None);
    // A loader's own end says nothing of the game it may have started, which can run on unseen.
    let unused = !ready && entry.game_seen && known && lived.is_some_and(|lived| lived < NEW_LOG_WAIT);
    let mut quick = None;
    let settled = entry.state != State::Starting && entry.started.is_some_and(|at| at.elapsed() >= QUICK_DEATH);
    if settled || !server.auto_start {
        entry.quick_deaths = 0;
    } else if crash.is_some() {
        entry.quick_deaths += 1;
        let deaths = entry.quick_deaths;
        let wait = quick_death_wait(deaths, failed_wait);
        entry.quick_death_wait = wait;
        if !wait.is_zero() {
            entry.auto_start_paused_until = Some(Instant::now() + wait);
        }
        quick = Some((deaths, wait));
    }
    let ran = lived.unwrap_or_default().as_secs();
    let log = failure.filter(|_| failure == told).map(|_| {
        let to = Local::now().timestamp_millis();
        // Until its new log is found, the one on record is an earlier run's.
        let file = entry.log_path.file_stem().filter(|_| entry.awaited_log.is_none());
        crate::checks::RunLog {
            from: to - i64::try_from(ran).unwrap_or_default().saturating_mul(1000),
            to,
            file: file.unwrap_or_default().to_string_lossy().into_owned(),
        }
    });
    entry.process = None;
    entry.on_loader = false;
    entry.state = State::Stopped;
    entry.players.clear();
    entry.roster_partial = false;
    entry.roster_pending = None;
    entry.countdown = None;
    entry.started = None;
    entry.cpu = 0.0;
    entry.memory = 0;
    entry.private_commit = None;
    entry.load_observation = None;
    entry.not_responding = false;
    if failure.is_none() {
        entry.note("Server stopped");
    }
    RunEnd {
        failure,
        outside,
        unused,
        quick,
        ran: if known { ran.max(1) } else { 0 },
        counted_for,
        log,
        no_api_build: false,
        world_damaged: false,
        #[cfg(target_os = "linux")]
        not_saved,
    }
}

/// A run's generation, sample reservation time and handle, captured before measuring outside the locks.
type RunSample = (u64, Instant, Option<Process>);

fn take_run_sample(entry: &mut crate::engine::Live) -> Option<RunSample> {
    if entry.last_sample.is_none_or(|t| t.elapsed() >= STATS_EVERY) {
        let at = Instant::now();
        entry.last_sample = Some(at);
        return Some((entry.run_generation, at, entry.process.clone()));
    }
    None
}

fn take_due_poll(entry: &mut crate::engine::Live) -> bool {
    // A countdown too, so it ends on a roster and an answer that are current.
    let polled = entry.state == State::Running
        || (entry.state == State::Starting && entry.adopted)
        || (entry.state == State::Stopping && entry.in_countdown);
    let due = polled && entry.last_poll.is_none_or(|t| t.elapsed() >= PLAYER_POLL);
    if due {
        entry.last_poll = Some(Instant::now());
    }
    due
}

/// What one read of a server's log told, for once nothing is held.
#[derive(Default)]
struct LogNews {
    /// Who joined or left: the name, the id and whether they joined.
    sightings: Vec<(String, String, bool)>,
    /// In-game names learnt, by player id.
    profiles: Vec<(String, String)>,
    alerts: Vec<(Alert, Option<String>, Tone)>,
    startup_elapsed: Option<Duration>,
    fresh_ready: bool,
    batch_progress: Option<String>,
}

impl LogNews {
    /// Takes one log line into the server's entry.
    fn take(
        &mut self,
        entry: &mut crate::engine::Live,
        line: String,
        event: Option<Event>,
        tagged: bool,
        ready_stamps: Option<[Option<std::time::SystemTime>; 2]>,
    ) {
        if tagged {
            self.alerts.push((Alert::AdminCommands, Some(line.clone()), Tone::Info));
        }
        if let Some(event) = &event {
            entry.event_counts[event.slot()] += 1;
        }
        match event {
            Some(Event::Ready) => {
                // After a failed backup it comes up on the old build, which says nothing about the new one.
                if entry.update_backup_failed.is_none() {
                    entry.line_stopped = None;
                }
                // An RCON reply can have advanced the displayed state before the game log.
                self.fresh_ready = matches!(entry.state, State::Starting | State::Running) && entry.event_counts[Event::Ready.slot()] == 1;
                if let Some(stamps) = ready_stamps {
                    entry.applied_ini = stamps;
                }
                if entry.state == State::Starting {
                    // An adopted process's clock starts when Hub finds it, not when the game launched.
                    if let Some(started) = entry.started.filter(|_| !entry.adopted) {
                        let elapsed = started.elapsed();
                        self.startup_elapsed = Some(elapsed);
                        self.batch_progress = crate::engine::BatchMember::ready(entry);
                        entry.last_load = Some(elapsed);
                    }
                    entry.state = State::Running;
                    self.alerts.push((Alert::Running, None, Tone::Info));
                }
            }
            // A stop asked for here has it stopping already.
            Some(Event::ShuttingDown) if entry.state == State::Running => {
                entry.state = State::Stopping;
                entry.exit_asked = true;
            }
            Some(Event::ShuttingDown) if entry.state == State::Starting => entry.exit_asked = true,
            Some(Event::Joined(player)) => {
                self.alerts.push((Alert::Players, Some(player.name.clone()), Tone::Join));
                self.sightings.push((player.name.clone(), player.id.clone(), true));
                if !entry.players.iter().any(|p| p.id == player.id) {
                    entry.players.push(player);
                }
            }
            Some(Event::Left(player)) => {
                self.alerts.push((Alert::Players, Some(player.name.clone()), Tone::Leave));
                self.sightings.push((player.name.clone(), player.id.clone(), false));
                entry.players.retain(|p| p.id != player.id);
            }
            Some(Event::Chat(text)) => {
                let (sender, text) = logwatch::chat_among(&line, text, &entry.players);
                if let Some((account, profile)) = sender {
                    if let Some(player) = entry.players.iter_mut().find(|p| p.name == account) {
                        profile.clone_into(&mut player.profile);
                        self.profiles.push((player.id.clone(), profile.to_string()));
                    }
                }
                self.alerts.push((Alert::Chat, Some(text.clone()), Tone::Info));
                entry.chat(text);
            }
            Some(Event::AdminCommand(text)) => self.alerts.push((Alert::AdminCommands, Some(text), Tone::Info)),
            Some(Event::Starting | Event::ShuttingDown) | None => {}
        }
        entry.note(line);
    }
}

/// Log lines with what each says, and whether it carries one of the server's admin tags.
fn log_lines<'a>(server: &Server, lines: impl Iterator<Item = &'a str>) -> Vec<(String, Option<Event>, bool)> {
    let tags: Vec<String> = server
        .admin_tags
        .split(',')
        .map(|t| t.trim().to_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    lines
        .map(|line| {
            // Most servers set no tags, and every line would otherwise be copied just to be thrown away.
            let lower = if tags.is_empty() { String::new() } else { line.to_lowercase() };
            let tagged = !tags.is_empty() && !lower.contains("admincmd:") && tags.iter().any(|tag| lower.contains(tag.as_str()));
            (line.to_string(), logwatch::parse(line), tagged)
        })
        .collect()
}

/// A restart that was wanted of a running server, as it was seen with the locks held.
struct WantedRestart {
    run: u64,
    since: Instant,
    timed: bool,
    memory: bool,
    deadline: Option<DateTime<Local>>,
    /// It already waits for its turn.
    waited: bool,
}

impl WantedRestart {
    fn of(entry: &crate::engine::Live) -> Option<Self> {
        entry.restart_wanted.map(|since| Self {
            run: entry.run_generation,
            since,
            timed: entry.restart_timed,
            memory: entry.restart_memory,
            deadline: entry.scheduled_restart_due,
            waited: entry.restart_blocked,
        })
    }

    fn still_waiting(&self, entry: &crate::engine::Live) -> bool {
        entry.state == State::Running
            && entry.run_generation == self.run
            && entry.restart_wanted == Some(self.since)
            && entry.restart_timed == self.timed
            && entry.restart_memory == self.memory
            && entry.scheduled_restart_due == self.deadline
            && entry.restart_blocked == self.waited
    }
}

/// How late a scheduled restart's countdown may begin before it counts as missed and is skipped.
const MISSED_RESTART: TimeDelta = TimeDelta::minutes(10);

/// Works out the next restart at a time of day, when it isn't known yet or the schedule was changed, adding those
/// that won't happen to `said`. `saved` is the latest one that came up, as the settings keep it. Returns whether
/// it was worked out now.
fn plan_restart(
    entry: &mut crate::engine::Live,
    server: &Server,
    running: bool,
    now: DateTime<Local>,
    countdown: u32,
    saved: Option<i64>,
    said: &mut Vec<String>,
) -> bool {
    if !server.restart_enabled {
        entry.next_restart = None;
        entry.restart_basis = None;
        return false;
    }
    // A changed day or time drops the cached moment, from whichever page or copy made the change.
    let basis = restart_basis(server);
    if entry.restart_basis.replace(basis).is_some_and(|old| old != basis) {
        entry.next_restart = None;
        // One waiting for its turn goes on waiting while the schedule still has it.
        let gone = |due: &DateTime<Local>| next_restart(server, *due - TimeDelta::seconds(1), 0) != Some(*due);
        // Those that came up while it waited were left to it, so the next of them takes over.
        let latest = entry.restart_handled;
        let after = |due: DateTime<Local>| next_restart(server, due, 0).filter(|next| latest.is_some_and(|latest| *next <= latest));
        if let Some(next) = entry.scheduled_restart_due.filter(gone).and_then(after) {
            entry.scheduled_restart_due = Some(next);
        } else if let Some(due) = entry.scheduled_restart_due.take_if(|due| gone(due)) {
            said.push(format!(
                "The restart set for {} was waiting for its turn and was dropped, as its schedule was changed",
                due.format("%H:%M")
            ));
            entry.restart_wanted = None;
            entry.restart_blocked = false;
            entry.respawn_next_start = false;
        }
    }
    // One further ahead than the schedule itself puts it was worked out by a clock since put back.
    let known = entry.next_restart;
    if known.is_some_and(|known| next_restart(server, now, countdown).is_none_or(|next| known <= next)) {
        return false;
    }
    let mut skipped = Vec::new();
    // Worked out for the first time, as the app opens or the schedule is switched on or
    // changed: a restart still ahead counts even inside its countdown, which is then shorter.
    // Not one already made or called off, nor one whose run began after its countdown should
    // have: that run is this restart, or a start too fresh to need it.
    let age = run_age(entry);
    let began = age.and_then(|age| TimeDelta::from_std(age).ok()).map(|age| now - age);
    // Every one up to the latest whose turn came, as one countdown can stand for several. One more
    // than a day ahead is from a clock since put back, and must not hold off the rest.
    let soon = |at: &i64| at - now.timestamp() < 24 * 60 * 60;
    let latest = entry.restart_handled.map(|at| at.timestamp()).filter(soon).max(saved.filter(soon));
    let handled = |due: DateTime<Local>| latest.is_some_and(|latest| due.timestamp() <= latest);
    let fresh = |due: DateTime<Local>| running && began.is_some_and(|began| began > schedule::countdown_start(due, countdown));
    // One whose countdown should have begun before the clock was put right would leave players less warning than set.
    let late = |due: DateTime<Local>| running && known.is_some() && schedule::countdown_start(due, countdown) < now;
    let mut next = next_restart(server, now, 0);
    while let Some(due) = next.filter(|due| handled(*due) || fresh(*due) || late(*due)) {
        if !handled(due) && !fresh(due) {
            skipped.push(format!(
                "The restart set for {} was skipped, as this PC's clock was put right too late for its whole countdown",
                due.format("%H:%M")
            ));
        } else if !handled(due) {
            skipped.push(format!(
                "The restart set for {} was skipped, as the server was started inside its countdown",
                due.format("%H:%M")
            ));
        } else if latest != Some(due.timestamp()) && entry.scheduled_restart_due != Some(due) {
            skipped.push(format!(
                "The restart set for {} was skipped, as a later one was already made, called off or is waiting",
                due.format("%H:%M")
            ));
        }
        next = next_restart(server, due, 0);
    }
    // Only those it already skipped lie before it, which were said then.
    if known.is_some_and(|known| next.is_none_or(|next| known <= next)) {
        return false;
    }
    said.append(&mut skipped);
    entry.next_restart = next;
    // Less warning than set is only for one whose schedule was just made or changed.
    known.is_none()
}

/// Asks for the restart at a time of day once its countdown should begin, or skips one slept through.
fn take_due_restart(
    entry: &mut crate::engine::Live,
    server: &Server,
    running: bool,
    now: DateTime<Local>,
    countdown: u32,
    short_notice: bool,
) -> Option<String> {
    if let Some(due) = entry.next_restart.filter(|at| schedule::countdown_start(*at, countdown) <= now) {
        entry.next_restart = next_restart(server, now, countdown);
        // A time long past means this PC slept through it or the clock jumped; restarting
        // hours late, with players on, is not what was scheduled. An edited warning, or a restart
        // first seen inside its countdown, can begin now with less notice, as long as the intended
        // restart is still in the future.
        let missed = running && now - schedule::countdown_start(due, countdown) > MISSED_RESTART && !(short_notice && due > now);
        // One that is over and wasn't made is still to come when it was a wrong clock that passed it.
        if due > now || running && !missed {
            entry.restart_handled = Some(due);
        }
        if missed {
            return Some(format!(
                "The restart set for {} was missed while this PC was asleep or its clock changed, so it was skipped",
                due.format("%H:%M")
            ));
        } else if running {
            entry.restart_wanted.get_or_insert_with(Instant::now);
            // The time of day schedule takes over a timed restart that was still waiting for its turn.
            entry.restart_timed = false;
            entry.restart_memory = false;
            // A later slot can open while an earlier one is still waiting for the shared
            // turn. Coalesce it into the waiting restart without moving its deadline.
            entry.scheduled_restart_due.get_or_insert(due);
            entry.respawn_next_start |= server.respawn_after_restart;
        }
    }
    None
}

/// Restart every N hours: counted from when the server was first seen running, and
/// whichever restart is due first wins, because the server then stops being Running.
fn take_timed_restart(entry: &mut crate::engine::Live, server: &Server, running: bool) {
    if running && server.restart_every_hours > 0 {
        let since = *entry.timed_since.get_or_insert_with(Instant::now);
        let hours = server.restart_every_hours.min(TIMED_HOURS_MOST);
        if entry.timed_due.map(|(_, set_for)| set_for) != Some(hours) {
            entry.timed_due = timed_restart_after(since.elapsed(), hours).map(|after| (since + after, hours));
        }
        let left = entry.timed_due.map(|(due, _)| due.saturating_duration_since(Instant::now()));
        if left.is_some_and(timed_countdown_due) && entry.restart_wanted.is_none() {
            entry.restart_wanted = Some(Instant::now());
            entry.restart_timed = true;
        }
    } else {
        entry.timed_since = None;
        entry.timed_due = None;
    }
}

/// A restart still waiting for its turn goes when its own schedule is switched off.
fn drop_unwanted_restart(entry: &mut crate::engine::Live, server: &Server) -> bool {
    if entry.restart_wanted.is_some() && !restart_still_wanted(server, entry.restart_timed, entry.restart_memory) {
        entry.restart_wanted = None;
        entry.restart_timed = false;
        entry.scheduled_restart_due = None;
        entry.respawn_next_start = false;
        entry.restart_blocked = false;
        return true;
    }
    false
}

/// Drops a restart that waited too long, or whose server went down. Returns whether it waited too long.
fn give_up_restart(entry: &mut crate::engine::Live, running: bool) -> bool {
    let mut gave_up = false;
    if !running || entry.restart_wanted.is_some_and(|since| since.elapsed() >= RESTART_WAIT) {
        // A restart that never went ahead must not leave the respawn option for some later start.
        if entry.restart_wanted.take().is_some() {
            gave_up = running;
            entry.scheduled_restart_due = None;
            entry.respawn_next_start = false;
            entry.restart_memory = false;
            if std::mem::take(&mut entry.restart_timed) {
                // Gave up waiting for a turn, so the interval starts over.
                entry.timed_since = None;
                entry.timed_due = None;
            }
        }
        entry.restart_blocked = false;
    }
    gave_up
}

/// Works out when the next timed backup is, from the newest one found. Returns the token of a look for that one to begin.
fn plan_backup(
    entry: &mut crate::engine::Live,
    target: &Option<crate::engine::BackupTarget>,
    now: DateTime<Local>,
    period: Duration,
    apart: Duration,
) -> Option<u64> {
    let mut scan = None;
    if entry.backup_target != *target {
        entry.backup_target.clone_from(target);
        entry.newest_backup = None;
        entry.next_backup = None;
        // A look still out for the old map or folder no longer counts, so a new one starts now.
        entry.backup_scan = None;
        entry.backup_scanned = None;
    }
    if let Some(target) = target.as_ref().filter(|_| entry.next_backup.is_none()) {
        // The newest backup is looked for off this tick, as a slow share would hold up every server.
        match entry.backup_scanned.take() {
            Some((found_for, last)) if &found_for == target => {
                entry.newest_backup = Some(last);
                // Backups overdue at this app's start are a minute apart per server, not all on one tick.
                let wait = crate::engine::backup_wait(last, now, period);
                // Nor are those with no backup yet, which all have the same wait.
                entry.next_backup = Some(Instant::now() + if wait.is_zero() || last.is_none() { wait + apart } else { wait });
            }
            _ if entry.backup_scan.is_none() => {
                let token = crate::engine::next_scan_token();
                entry.backup_scan = Some(token);
                scan = Some(token);
            }
            _ => {}
        }
    }
    scan
}

/// Whether a timed backup is taken now, with the next one planned. Only taken while running, so one overdue while
/// the server was down waits for it, and none until the newest backup has been found.
fn take_due_backup(entry: &mut crate::engine::Live, running: bool, period: Duration, apart: Duration) -> bool {
    let mut backup_due = running && entry.next_backup.is_some_and(|next| Instant::now() >= next);
    if backup_due {
        // The game's own age, so a server this app took over after restarting counts from its real start.
        let age = run_age(entry);
        if let Some(wait) = crate::engine::backup_grace_wait(age) {
            backup_due = false;
            // Servers started together would otherwise all fall due together.
            entry.next_backup = Some(Instant::now() + wait + apart);
            entry.note("This timed backup waits until the server has run 15 minutes");
        } else {
            entry.next_backup = Some(Instant::now() + period);
        }
    }
    backup_due
}

fn silent_too_long(silent: Duration, minutes: u32) -> bool {
    minutes > 0 && silent >= Duration::from_secs(u64::from(minutes) * 60)
}

/// Whether a server API release found is worth stopping the server for: not the one installed,
/// nor one whose install already failed, which would stop the server again at every retry.
fn api_wants_install(latest: &str, installed: &str, failed: Option<&str>) -> bool {
    !latest.eq_ignore_ascii_case(installed) && failed.is_none_or(|f| !f.eq_ignore_ascii_case(latest))
}

/// A file's date in seconds, for telling when it has been replaced.
fn file_stamp(path: &Path) -> Option<u64> {
    let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
    Some(modified.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs())
}

/// Everything the next restart moment is worked out from, as one number to compare.
fn restart_basis(server: &Server) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    (server.restart_days, server.auto_times).hash(&mut hash);
    if server.auto_times {
        (&server.restart_time, server.restarts_per_day).hash(&mut hash);
    } else {
        server.manual_times.hash(&mut hash);
    }
    hash.finish()
}

/// When the next scheduled restart's countdown must begin.
pub fn next_restart(server: &Server, now: DateTime<Local>, countdown: u32) -> Option<DateTime<Local>> {
    if server.restart_days & schedule::ALL_DAYS == 0 {
        return None;
    }
    let times: Vec<TimeDelta> = if server.auto_times {
        let first = NaiveTime::parse_from_str(&server.restart_time, "%H:%M").ok()?;
        schedule::spread(first, server.restarts_per_day)
    } else {
        schedule::manual_times(&server.manual_times)
    };
    schedule::next_restart_at(now, &times, server.restart_days, countdown)
}

/// Keeps each unchanged command's deadline. Editing a list must not re-fire "send immediately",
/// and switching between local and global messages must not give one list the other's deadlines.
fn sync_message_timers(entry: &mut crate::engine::Live, global: bool, messages: &[crate::config::Message]) -> bool {
    use std::hash::{Hash, Hasher};
    let current: Vec<u64> = messages
        .iter()
        .map(|m| {
            let mut hash = std::collections::hash_map::DefaultHasher::new();
            (m.text.as_str(), m.broadcast, m.rcon, m.send_immediately, m.days, m.fixed_time).hash(&mut hash);
            if m.fixed_time {
                m.time.trim().hash(&mut hash);
            } else {
                schedule::message_gap(m.minutes).hash(&mut hash);
            }
            hash.finish()
        })
        .collect();
    let previous = entry.message_basis.replace((global, current));
    if let Some((old_global, old)) = previous {
        let current = &entry.message_basis.as_ref().unwrap().1;
        if old_global != global {
            entry.next_messages.resize(messages.len(), None);
            entry.next_messages.fill(None);
        } else if old != *current {
            // Match by contents (not row position), including when unchanged rows move.
            let mut by_message: std::collections::HashMap<u64, VecDeque<_>> = std::collections::HashMap::new();
            for (key, due) in old.into_iter().zip(entry.next_messages.iter().copied()) {
                by_message.entry(key).or_default().push_back(due);
            }
            entry.next_messages.resize(messages.len(), None);
            for (due, key) in entry.next_messages.iter_mut().zip(current) {
                *due = by_message.get_mut(key).and_then(VecDeque::pop_front).flatten();
            }
        }
        false
    } else {
        entry.next_messages.resize(messages.len(), None);
        true
    }
}

/// Both desktop views describe the same plan, even just before the supervisor sees an edited schedule.
pub(crate) fn restart_forecast(
    server: &Server,
    live: Option<&crate::engine::Live>,
    now: DateTime<Local>,
    countdown: u32,
) -> Option<(DateTime<Local>, DateTime<Local>)> {
    if !server.restart_enabled {
        return None;
    }
    let restart = live
        .filter(|entry| entry.restart_basis == Some(restart_basis(server)))
        .and_then(|entry| entry.next_restart)
        .or_else(|| next_restart(server, now, countdown))?;
    Some((restart, schedule::countdown_start(restart, countdown)))
}

/// A remembered answer from Steam, while it's still recent enough to use.
fn known_build(cached: Option<&(Instant, Option<String>)>, now: Instant) -> Option<Option<String>> {
    cached
        .filter(|(at, _)| now.duration_since(*at) < BUILD_FRESH)
        .map(|(_, latest)| latest.clone())
}

/// Steam's last answer for a badge, when this install is on that build.
fn nothing_new(
    cached: Option<&(Instant, Option<String>)>,
    installed: Option<&str>,
    rollback_manifest: &str,
    now: Instant,
) -> Option<String> {
    let latest = cached.filter(|(at, _)| now.duration_since(*at) < BUILD_CHECK)?.1.as_deref()?;
    (!update_available(installed, Some(latest), rollback_manifest)).then(|| latest.to_string())
}

/// Whether Steam's latest build is newer than what the install runs. No record means the build is
/// unknown, which an update puts right. A rollback leaves the build id of the build it replaced, so
/// a rolled-back install counts as behind until an update clears its manifest. No answer says nothing.
fn update_available(installed: Option<&str>, latest: Option<&str>, rollback_manifest: &str) -> bool {
    latest.is_some() && (installed != latest || !rollback_manifest.is_empty())
}

fn is_new_log(first: Option<String>, old: &str) -> bool {
    first.is_some_and(|line| !line.is_empty() && line != old)
}

/// The processes running a server's program that may be its own, by how sure that is (`reconnect_assignments`). `found`
/// gives when one began and the port its command line names.
#[cfg(not(target_os = "linux"))]
fn reconnect_row(
    server: &Server,
    running: &[u32],
    record: Option<(u32, u64)>,
    sharing: bool,
    found: impl Fn(u32) -> Option<(Option<u64>, Option<u16>)>,
) -> [Vec<u32>; 3] {
    let mut row = [Vec::new(), Vec::new(), Vec::new()];
    let port = launch::effective(server).port;
    for pid in running {
        let Some((created, named)) = found(*pid) else { continue };
        if record.is_some_and(|(id, time)| id == *pid && Some(time) == created) {
            row[0].push(*pid);
        } else if named == Some(port) {
            row[1].push(*pid);
        } else if named.is_none() && !sharing && running.len() == 1 {
            row[2].push(*pid);
        }
    }
    row
}

/// The log of a process taken back on an install other profiles share, or an empty path when none is known to be its.
fn shared_install_log(server: &Server, process: &Process, copies: usize, adopted_logs: &[PathBuf]) -> PathBuf {
    let began = process
        .age()
        .and_then(|age| std::time::SystemTime::now().checked_sub(age))
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok());
    // A twin not reconnected yet has no known start, so while another copy runs every log is
    // contested, and only the one this process holds open is its own.
    let rivals: &[i64] = if copies > 1 { &[i64::MIN] } else { &[] };
    let claimed: Vec<String> = adopted_logs.iter().map(|log| log_key(log)).collect();
    began
        .and_then(|since| own_log(server, since.as_secs() as i64, Some(process.pid()), Path::new(""), &claimed, rivals))
        .unwrap_or_default()
}

/// Assign all exact process records first, then uniquely matching explicit ports, then sole
/// unshared candidates. An ambiguous claim at one level can't be resolved by a weaker fallback.
fn reconnect_assignments(rows: &[[Vec<u32>; 3]]) -> Vec<Option<u32>> {
    use std::collections::{HashMap, HashSet};
    let mut result = vec![None; rows.len()];
    let mut resolved = vec![false; rows.len()];
    let mut blocked = HashSet::new();
    for level in 0..3 {
        let mut claimants = HashMap::<u32, usize>::new();
        let mut eligible = Vec::new();
        for (index, row) in rows.iter().enumerate().filter(|(index, _)| !resolved[*index]) {
            let pids: Vec<_> = row[level].iter().copied().filter(|pid| !blocked.contains(pid)).collect();
            if !pids.is_empty() {
                for &pid in &pids {
                    *claimants.entry(pid).or_default() += 1;
                }
                eligible.push((index, pids));
            }
        }
        for (index, pids) in eligible {
            resolved[index] = true;
            if let [pid] = pids.as_slice() {
                if claimants[pid] == 1 {
                    result[index] = Some(*pid);
                }
            }
        }
        blocked.extend(claimants.into_keys());
    }
    result
}

/// The game port a command line names, in any form the launch reads (?Port= or -port=), or None.
fn named_port(line: &str) -> Option<u16> {
    let port = launch::effective_line(
        line,
        &Server {
            port: 0,
            ..Server::default()
        },
    )
    .port;
    (port != 0).then_some(port)
}

/// The addresses and game port a server's Epic listing must show: this PC's public address and the
/// address and port the running server was started on (`run`, while `running`), which launch options
/// can set; with no run, what its launch line gives now. Err when the run's port and address were
/// only guessed from its settings: a check against them could call a listed server missing.
fn listing_target(
    public: Option<String>,
    run: Option<&launch::Effective>,
    running: bool,
    server: &Server,
) -> Result<(Vec<String>, u16), String> {
    let binds = crate::engine::launched_binds(run, running, server);
    if binds.guessed {
        return Err("couldn't verify the port it runs on, as its command line couldn't be read. Restart it from this app to check".into());
    }
    let addresses = public
        .into_iter()
        .chain(Some(binds.multihome).filter(|ip| !ip.trim().is_empty()))
        .collect();
    Ok((addresses, binds.port))
}

/// Whether a lobby round takes this server along: a running one past its first wait after coming up, as
/// Epic may not list a server the moment it is up. A server still in that wait has its own first check.
fn listing_wanted(entry: &crate::engine::Live, now: Instant) -> bool {
    entry.state == State::Running && (entry.listing.is_some() || entry.next_listing.is_some_and(|at| at <= now))
}

/// Which run of a server an entry is: the process being followed and when it started.
fn launch_of(entry: &crate::engine::Live) -> (Option<u32>, Option<Instant>) {
    (entry.process.as_ref().map(Process::pid), entry.started)
}

/// Whether the schedule that asked for a waiting restart is still on: every N hours for a timed
/// one, the memory limit for a memory one, and the time of day schedule otherwise.
fn restart_still_wanted(server: &Server, timed: bool, memory: bool) -> bool {
    if timed {
        server.restart_every_hours > 0
    } else if memory {
        server.memory_restart_gb > 0
    } else {
        server.restart_enabled
    }
}

/// Who holds the restart turn: the server's id, or its folder for one that has no id yet.
fn restart_owner(server: &Server) -> String {
    if server.endpoint.is_empty() {
        server.folder.clone()
    } else {
        server.endpoint.clone()
    }
}

/// A log's creation time, the longest it has been seen, when it was opened (None: its first line can't be dated), and when that was read.
type OpenedEntry = (std::time::SystemTime, u64, Option<i64>, Instant);

/// Logs' open times already read, with the file's creation time and the longest it has been seen,
/// so a log followed every second isn't opened again just to date it. Windows can give a file made
/// under an old name moments after that one was moved the old creation time, so a log seen shorter
/// than before is a new one and read again.
static OPENED: std::sync::Mutex<std::collections::BTreeMap<PathBuf, OpenedEntry>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// How long a log whose first line can't be dated, or a folder the disk can't resolve, is taken as
/// it was before it is looked at again, so the once-a-second watch doesn't keep asking.
const RETRY_UNREADABLE: Duration = Duration::from_secs(30);

/// When the game opened a log, in whole seconds since 1970, from its first line:
/// `[2025.12.26-16.09.33:866][  0]Log file open, 12/26/25 10:09:33`, local time. ASA writes no
/// command line near the top, so this is what tells one run's log from another's.
fn log_opened(log: &Path) -> Option<i64> {
    use chrono::TimeZone;
    let meta = std::fs::metadata(log).ok()?;
    let (created, length) = (meta.created().ok(), meta.len());
    if let Some(created) = created {
        let fresh = |(at, longest, opened, read): &OpenedEntry| {
            *at == created && length >= *longest && (opened.is_some() || read.elapsed() < RETRY_UNREADABLE)
        };
        if let Some(seen) = lock(&OPENED).get_mut(log).filter(|seen| fresh(seen)) {
            seen.1 = length;
            return seen.2;
        }
    }
    let line = launch::first_line(log)?;
    let opened = line
        .split_once("Log file open, ")
        .and_then(|(_, stamp)| chrono::NaiveDateTime::parse_from_str(stamp.trim(), "%m/%d/%y %H:%M:%S").ok());
    // The later reading of an hour the clocks go back over, so a run's own log is never taken as older.
    let opened = opened
        .and_then(|at| Local.from_local_datetime(&at).latest())
        .map(|at| at.timestamp());
    // A first line still being written is looked at again next time; a whole one that can't be dated waits.
    let whole = length > line.len() as u64;
    if let Some(created) = created.filter(|_| opened.is_some() || whole) {
        lock(&OPENED).insert(log.to_path_buf(), (created, length, opened, Instant::now()));
    }
    opened
}

fn run_age(entry: &crate::engine::Live) -> Option<Duration> {
    entry
        .process
        .as_ref()
        .and_then(Process::age)
        .or_else(|| entry.started.map(|at| at.elapsed()))
}

/// When a run began, in whole seconds since 1970: its process's start as Windows has it, or when
/// this app started it. A log it opens is never older.
fn run_began(entry: &crate::engine::Live) -> Option<i64> {
    let age = run_age(entry);
    let began = std::time::SystemTime::now().checked_sub(age?)?;
    began
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_secs()).ok())
}

/// The processes holding `log` open, as `process::holders`, asked at most every few seconds for each
/// log and process looking: each question writes to the registry, and the watch asks every second.
fn recent_holders(log: &Path, pid: u32) -> Option<Vec<u32>> {
    const FRESH: Duration = Duration::from_secs(5);
    type Asked = std::collections::BTreeMap<(PathBuf, u32), (Option<Vec<u32>>, Instant)>;
    static HELD: std::sync::Mutex<Asked> = std::sync::Mutex::new(std::collections::BTreeMap::new());
    let key = (log.to_path_buf(), pid);
    if let Some((found, _)) = lock(&HELD).get(&key).filter(|(_, at)| at.elapsed() < FRESH) {
        return found.clone();
    }
    // Asked with nothing held, as a slow answer must not hold up another server's question.
    #[cfg(not(target_os = "linux"))]
    let found = crate::process::holders(log);
    // Under Wine the game's files are held by Wine's server process, not the game, so the game
    // unit's cgroup says whose log it is, and only the game units' cgroups are read.
    #[cfg(target_os = "linux")]
    let found = crate::linux::cgroup::run_holders(log, pid);
    let mut held = lock(&HELD);
    held.retain(|_, (_, at)| at.elapsed() < FRESH);
    held.insert(key, (found.clone(), Instant::now()));
    found
}

/// The log this run of a server writes, of the two the game can use, when profiles sharing the
/// install write to one folder. A log another run already follows (`claimed`, by `log_key`) is its,
/// and one opened before this run `began` is an older run's. A sibling run that follows no log yet
/// (`rivals`, by when each began) could have opened any log opened since it began, so then only the
/// one this run's process (`pid`) holds open is this run's, as Windows' Restart Manager says. Without
/// such a sibling the only log left is taken, and two are told apart the same way. The one this run
/// follows (`current`) stays while it fits, unless such a sibling exists and another process holds
/// it open while this run's doesn't. None when nothing can say: reading nothing is better than
/// reading a sibling's players and shutdowns, or keeping its log from it.
fn own_log(server: &Server, began: i64, pid: Option<u32>, current: &Path, claimed: &[String], rivals: &[i64]) -> Option<PathBuf> {
    #[cfg(not(target_os = "linux"))]
    let holders = |log: &Path, _: u32| crate::process::holders(log);
    // As in `recent_holders`: the game unit's cgroup answers on Linux.
    #[cfg(target_os = "linux")]
    let holders = crate::linux::cgroup::run_holders;
    own_log_held_by(server, began, pid, current, claimed, rivals, holders)
}

/// As `own_log`, with `holders` saying which processes hold a log open, for one asking about it.
fn own_log_held_by(
    server: &Server,
    began: i64,
    pid: Option<u32>,
    current: &Path,
    claimed: &[String],
    rivals: &[i64],
    holders: impl Fn(&Path, u32) -> Option<Vec<u32>>,
) -> Option<PathBuf> {
    let first = server.log_file();
    let logs = [first.clone(), first.with_file_name("ShooterGame_2.log")];
    let taken = |log: &Path| claimed.contains(&log_key(log));
    let contested = |at: i64| rivals.iter().any(|rival| *rival <= at);
    let held = |log: &Path| pid.and_then(|pid| holders(log, pid).map(|holders| holders.contains(&pid)));
    if logs.iter().any(|log| log.as_path() == current) && !taken(current) {
        if let Some(at) = log_opened(current).filter(|at| *at >= began) {
            // Looked at again only while a sibling could still be waiting for it, and dropped only
            // when Windows says another process holds it and this run's doesn't.
            let lost = contested(at)
                && pid.is_some_and(|pid| holders(current, pid).is_some_and(|holders| !holders.is_empty() && !holders.contains(&pid)));
            if !lost {
                return Some(current.to_path_buf());
            }
        }
    }
    let fresh: Vec<(PathBuf, i64)> = logs
        .into_iter()
        .filter(|log| !taken(log))
        .filter_map(|log| log_opened(&log).filter(|at| *at >= began).map(|at| (log, at)))
        .collect();
    match fresh.as_slice() {
        [(only, at)] if !contested(*at) => Some(only.clone()),
        some => some.iter().map(|(log, _)| log).find(|log| held(log) == Some(true)).cloned(),
    }
}

/// Folders as the disk resolves them, by how they are written, and when one that couldn't be was
/// last tried, so one made or linked later is looked at again after a while. A folder written
/// another way is a new key.
static RESOLVED: std::sync::Mutex<std::collections::BTreeMap<String, (String, Option<Instant>)>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

fn tidy_folder_key(path: &Path) -> String {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy().replace('/', "\\");
        let text = text
            .strip_prefix(r"\\?\UNC\")
            .map(|rest| format!(r"\\{rest}"))
            .unwrap_or_else(|| text.trim_start_matches(r"\\?\").to_string());
        text.trim_end_matches('\\').to_lowercase()
    }
    #[cfg(not(windows))]
    {
        crate::paths::host::tidy_path(path)
    }
}

/// A folder as the disk resolves it, through links and junctions, in one case and form, so two
/// ways of writing one folder give one key. Cached, so the once-a-second watch doesn't ask the
/// disk about every other server each time.
fn folder_key(folder: &Path) -> String {
    let written = folder.to_string_lossy().into_owned();
    if let Some((key, _)) = lock(&RESOLVED)
        .get(&written)
        .filter(|(_, tried)| tried.is_none_or(|at| at.elapsed() < RETRY_UNREADABLE))
    {
        return key.clone();
    }
    match std::fs::canonicalize(folder) {
        Ok(real) => {
            let key = tidy_folder_key(&real);
            lock(&RESOLVED).insert(written, (key.clone(), None));
            key
        }
        Err(_) => {
            let key = tidy_folder_key(&std::path::absolute(folder).unwrap_or_else(|_| folder.to_path_buf()));
            lock(&RESOLVED).insert(written, (key.clone(), Some(Instant::now())));
            key
        }
    }
}

/// A log as the disk resolves it: its folder's key and its name. What `Live::log_real` holds.
fn log_key(log: &Path) -> String {
    log_key_in(&log.parent().map(folder_key).unwrap_or_default(), log)
}

fn log_key_in(folder: &str, log: &Path) -> String {
    #[cfg(windows)]
    {
        let name = log
            .file_name()
            .map(|name| name.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        format!("{folder}\\{name}")
    }
    #[cfg(not(windows))]
    {
        let name = log.file_name().map(|name| name.to_string_lossy()).unwrap_or_default();
        if folder == "/" {
            format!("/{name}")
        } else {
            format!("{folder}/{name}")
        }
    }
}

/// `log_key` as a path, for `Live::log_real`. It can read the disk, so it is worked out with no lock held.
fn real_log(log: &Path) -> PathBuf {
    PathBuf::from(log_key(log))
}

/// Whether an active twin's run already follows `log`, resolved by the disk as `real`: asked under
/// the lock as a log is claimed, so compares only what was resolved before it was taken.
fn claimed_by_twin(live: &[crate::engine::Live], twins: impl IntoIterator<Item = usize>, log: &Path, real: &Path) -> bool {
    let tidy = tidy_folder_key(log);
    twins
        .into_iter()
        .filter_map(|i| live.get(i))
        .filter(|entry| matches!(entry.state, State::Starting | State::Running | State::Stopping) && !entry.log_path.as_os_str().is_empty())
        .any(|entry| (!entry.log_real.as_os_str().is_empty() && entry.log_real == real) || tidy_folder_key(&entry.log_path) == tidy)
}

/// The other servers whose install folder is this one's, so they write to the same logs. Resolving
/// folders can read the disk, so the settings are let go first.
fn install_twins(servers: &[(usize, String)], server: &Server) -> Vec<usize> {
    if server.folder.trim().is_empty() {
        return Vec::new();
    }
    let mine = folder_key(Path::new(&server.folder));
    servers
        .iter()
        .filter(|(_, folder)| !folder.trim().is_empty() && folder_key(Path::new(folder)) == mine)
        .map(|(i, _)| *i)
        .collect()
}

/// True when a server's command line starts the game on `port`, read as the launch reads it: the
/// last ?Port= or -port= wins.
pub(crate) fn started_on_port(line: &str, port: u16) -> bool {
    named_port(line) == Some(port)
}

/// A boundary sample detects truncation and regrowth even on the same file ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LogMark {
    id: Option<crate::paths::FileId>,
    tail: Vec<u8>,
}
impl LogMark {
    fn read(file: &mut File, at: u64) -> std::io::Result<Self> {
        let start = at.saturating_sub(128);
        let mut tail = vec![0; (at - start) as usize];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut tail)?;
        Ok(Self {
            id: crate::paths::FileId::of(file).ok(),
            tail,
        })
    }
}

fn read_new_lines(log: &Path, from: u64, previous: Option<&LogMark>) -> Option<(u64, String, LogMark)> {
    #[cfg(test)]
    std::thread::sleep(tests::SLOW_READ.get());
    let mut file = crate::ini::open_regular(log).ok()?;
    let length = file.metadata().ok()?.len();
    let current = LogMark::read(&mut file, from.min(length)).ok()?;
    let reset = length < from || previous.is_some_and(|old| old != &current);
    let from = if reset {
        file.rewind().ok()?;
        0
    } else {
        from
    };
    if length == from && !reset && previous.is_some() {
        return None;
    }
    let mut bytes = Vec::new();
    // Limit work before parsing events or taking the shared state locks. Stop reading as soon
    // as the record budget fills, even if these are all one-byte lines in a very large file.
    let mut reader = BufReader::new(file.take(MAX_LOG_READ));
    for _ in 0..MAX_LOG_RECORDS {
        if reader.read_until(b'\n', &mut bytes).ok()? == 0 {
            break;
        }
    }
    let mut tail = if reset { Vec::new() } else { current.tail };
    let Some(end) = whole_lines_end(&bytes) else {
        return (reset || previous.is_none()).then_some((from, String::new(), LogMark { id: current.id, tail }));
    };
    let position = from + end as u64 + 1;
    // Never interpret the remainder of an oversized record as a new game event.
    let continuing = from > 0 && tail.last() != Some(&b'\n');
    let text = if bytes[end] != b'\n' {
        if continuing {
            String::new()
        } else {
            "[Oversized log line omitted]".into()
        }
    } else {
        let start = if continuing {
            bytes[..=end].iter().position(|b| *b == b'\n')? + 1
        } else {
            0
        };
        String::from_utf8_lossy(&bytes[start.min(end)..end]).into_owned()
    };
    tail.extend_from_slice(&bytes[end.saturating_sub(127)..=end]);
    tail.drain(..tail.len().saturating_sub(128));
    Some((position, text, LogMark { id: current.id, tail }))
}

/// Polls in a row that must give the same unconfirmed answer before it is taken as the roster.
const UNCONFIRMED_POLLS: u8 = 3;
/// How long a roster counts as fresh enough to protect from a smaller unconfirmed one.
const ROSTER_STALE: Duration = Duration::from_secs(5 * 60);

/// Whether a ListPlayers answer may replace the roster. A confirmed one always may. One that couldn't be
/// confirmed whole (it filled its packets and then went quiet, which a roster whose last packet is exactly
/// that big also does) is taken only once the same text has come `UNCONFIRMED_POLLS` times in a row, so a
/// cut-off one, which varies, never replaces it but a real one can't leave the roster stale for ever.
/// Valve's end-of-answer trick (an empty packet that the server mirrors) isn't known to work on ASA, and
/// BattleMetrics reports many Source servers ignore it, so it isn't relied on.
/// A cut-off answer is a prefix, so it can only lose players: one with fewer than the roster now held
/// (`shrinks`) is never taken while that roster is fresh; once it is older than `ROSTER_STALE`, or empty,
/// the repeats rule decides, as nothing worth protecting is left.
fn accept_roster(pending: &mut Option<(String, u8)>, text: &str, complete: bool, shrinks: bool, stale: bool) -> bool {
    if complete {
        *pending = None;
        return true;
    }
    if shrinks && !stale {
        *pending = None;
        return false;
    }
    match pending {
        Some((seen, count)) if seen == text => {
            *count += 1;
            if *count >= UNCONFIRMED_POLLS {
                *pending = None;
                return true;
            }
        }
        _ => *pending = Some((text.to_string(), 1)),
    }
    false
}

/// Takes the map the public list has for a run launched with `launched`. Returns what to tell when a second check in
/// a row finds another one.
fn note_map(entry: &mut crate::engine::Live, map: &str, launched: &str) -> Option<String> {
    let (heard, wanted) = (plain_map(map), plain_map(launched));
    // A game that can't load its map loads one of its own. A mod map may be listed by another name than it is launched
    // with, so a name this app doesn't know proves nothing.
    let known = crate::import::MAPS.iter().any(|own| plain_map(own) == heard);
    if !known || wanted.is_empty() || heard == wanted {
        entry.wrong_map = None;
        return None;
    }
    let before = entry
        .wrong_map
        .take()
        .filter(|(seen, _)| plain_map(seen) == heard)
        .map(|(_, sure)| sure);
    entry.wrong_map = Some((map.to_owned(), before.is_some()));
    (before == Some(false)).then(|| loaded_instead(map, launched))
}

fn loaded_instead(map: &str, launched: &str) -> String {
    let name = crate::import::shown_map;
    format!("Loaded {} instead of {}.", name(map), name(launched))
}

/// How long a game that never said it was up has run when it surely saved its world.
const UP_FOR_SURE: Duration = Duration::from_secs(600);

/// No game has loaded and saved a world this soon after its start, so a file as new as that is from before a clock that
/// was put back a little.
const SOONEST_SAVE: Duration = Duration::from_secs(10);

/// Whether `other` may write into the folder that holds the world folders of `server`, whose world is `world`. `running`
/// is the world of the run `other` has, as its settings may have changed since it started. Reads the disk.
fn shares_worlds(server: &Server, world: &Path, other: &Server, running: Option<&Path>) -> bool {
    let same = crate::paths::host::same_folder;
    let root = |world: &Path| world.parent().and_then(Path::parent).map(Path::to_path_buf);
    let beside = |theirs: &Path| root(world).zip(root(theirs)).is_none_or(|(ours, theirs)| same(&ours, &theirs));
    let shared = beside(&other.saves_dir().join("world")) || running.is_some_and(beside);
    // The folder of a save option that can't be followed isn't known.
    shared || !other.safe_map() && same(Path::new(server.folder.trim()), Path::new(other.folder.trim()))
}

/// The map this app knows whose world was saved since `began` beside the folder of `world`, which the run should save
/// and which isn't there at all. None whenever anything else could explain it. Reads the disk.
fn other_world_saved(world: &Path, began: std::time::SystemTime) -> Option<&'static str> {
    let launched = plain_map(world.file_stem()?.to_str()?);
    let mut found = None;
    for folder in std::fs::read_dir(world.parent()?.parent()?).ok()? {
        let folder = folder.ok()?.path();
        if !folder.is_dir() {
            continue;
        }
        let known = crate::import::MAPS.into_iter().find(|map| {
            let usual = Server {
                map: (*map).into(),
                custom_map: false,
                ..Server::default()
            };
            folder.file_name() == usual.saves_dir().file_name()
        });
        for file in std::fs::read_dir(&folder).ok()? {
            let path = file.ok()?.path();
            if path.extension().is_none_or(|ext| !ext.eq_ignore_ascii_case("ark")) {
                continue;
            }
            // A name that can't be read could be its own.
            let stem = path.file_stem()?.to_str()?;
            if plain_map(stem) == launched {
                return None;
            }
            // The game's own dated copies lie beside a world and say nothing new.
            if known.is_some_and(|map| !stem.eq_ignore_ascii_case(map)) {
                continue;
            }
            let saved = std::fs::metadata(&path).and_then(|info| info.modified()).ok()?;
            // From a clock that was ahead, so no time here can be trusted.
            if saved > std::time::SystemTime::now() + Duration::from_secs(5) {
                return None;
            }
            if saved < began + SOONEST_SAVE {
                continue;
            }
            // A mod map may save under another name than it is launched with, and two worlds say nothing.
            if known.is_none() || found.is_some() {
                return None;
            }
            found = known;
        }
    }
    // A remake that carries the name of the map it is made from may save as that one.
    found.filter(|map| !launched.is_empty() && !launched.contains(&plain_map(map)) && !plain_map(map).contains(&launched))
}

/// A map's name to compare, as one map can be written in more than one way: `/Game/Maps/My_Map_WP` and `MyMap`.
fn plain_map(map: &str) -> String {
    let name = map.trim().rsplit(['/', '\\']).next().unwrap_or_default().to_lowercase();
    let name = name.split(['.', '?']).next().unwrap_or_default();
    let name = name.strip_suffix("_wp").unwrap_or(name);
    name.chars().filter(|c| c.is_alphanumeric()).collect()
}

/// Stores one lobby check's result. A check that couldn't tell (Unknown) doesn't clear what an earlier one
/// established: it is recorded beside it and the last known result stays. Returns what is worth a log note:
/// a changed result, or a new reason for not knowing.
fn record_listing(entry: &mut crate::engine::Live, found: eos::Listing) -> Option<eos::Presence> {
    let known_before = entry
        .listing
        .as_ref()
        .is_some_and(|old| !matches!(old.presence, eos::Presence::Unknown(_)));
    match &found.presence {
        eos::Presence::Unknown(why) if known_before => {
            let new_reason = entry.listing_unknown.as_deref() != Some(why.as_str());
            entry.listing_unknown = Some(why.clone());
            new_reason.then(|| found.presence.clone())
        }
        presence => {
            let changed = (entry.listing.as_ref().map(|old| &old.presence) != Some(presence)).then(|| presence.clone());
            let unknown = matches!(presence, eos::Presence::Unknown(_));
            entry.listing_unknown = if let eos::Presence::Unknown(why) = presence {
                Some(why.clone())
            } else {
                None
            };
            // "Checked a moment ago" describes a result that was read, not a failed attempt.
            if !unknown {
                entry.listing_checked = Some(Instant::now());
            }
            entry.listing = Some(found);
            changed
        }
    }
}

#[cfg(test)]
mod tests;
