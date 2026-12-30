//! Runs servers on background threads so the window never blocks.
use crate::backup;
use crate::banlist;
use crate::config::{atomic_write, StopTexts, STOP_START};
use crate::config::{data_dir, Config, Server};
#[cfg(not(target_os = "linux"))]
use crate::conpty;
use crate::dynamic;
use crate::launch;
use crate::logwatch::Player;
use crate::mods;
use crate::net;
pub(crate) use crate::paths::host::{contains_folder, same_folder};
use crate::paths::host::{moved_path, tidy_path};
use crate::process::{self, Process};
use crate::rcon::Rcon;
use crate::roots::waits;
use crate::schedule;
use crate::steam::{self, Stage};
use crate::webhooks::{self, Alert, Tone};
use chrono::{DateTime, Local, NaiveDate};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};

mod api;
// Without a window only the wait for ArkAPI's support of a build is used.
#[cfg_attr(not(feature = "desktop"), allow(dead_code))]
pub(crate) mod api_health;
mod api_recovery;
#[cfg(feature = "desktop")]
pub(crate) mod maintenance;
#[cfg(feature = "desktop")]
pub(crate) use api_recovery::plugin_reports;
mod applog;
pub(crate) mod backup_line;
pub(crate) mod backups;
mod bulk;
pub(crate) use bulk::RestartAuth;
mod down;
pub(crate) use down::DownRun;
mod edits;
#[cfg(feature = "desktop")]
pub(crate) use edits::{IniOutcome, IniStatus};
mod console;
mod folders;
mod holds;
mod imports;
pub use imports::ManagerImport;
pub(crate) use imports::{Inspected, InstallReview};
mod modlists;
pub(crate) use modlists::ModCopyCheckedError;
mod official;
mod players;
mod recovery;
mod removal;
pub(crate) mod restore;
mod settings_copy;
mod side_backups;
pub(crate) mod storage;
#[cfg(all(test, feature = "desktop"))]
pub(crate) use settings_copy::settings_copy_sources;
#[cfg(feature = "desktop")]
pub(crate) use settings_copy::{all_names, CopyTarget};
#[cfg(all(test, feature = "desktop"))]
pub(crate) use side_backups::change_backup_folder;
pub(crate) use side_backups::plain_file_name;
mod smart_checks;
mod start;
mod startup;
mod startup_history;
mod startup_review;
pub(crate) use startup::BatchMember;
pub(crate) use startup_review::ModFinding;
#[cfg(test)]
mod startup_workflow_tests;
mod stop;
#[cfg(all(test, feature = "desktop"))]
pub(crate) use smart_checks::CheckClock;
pub(crate) use smart_checks::{
    Confirmation as CheckConfirmation, FixAccess as CheckFixAccess, FixError as CheckFixError, FixResult as CheckFixResult,
};
mod transfer;
mod update;
pub(crate) use applog::*;
pub(crate) use players::BanFailure;
use players::PlayerListQueue;
#[cfg_attr(not(feature = "desktop"), allow(unused_imports))]
pub(crate) use recovery::{
    active_data_profile, file_work_in_progress, recover_folder_move, removal_preview, require_no_folder_move, RunFiles,
};
use std::thread;
use std::time::{Duration, Instant, SystemTime};
#[cfg_attr(not(feature = "desktop"), allow(unused_imports))]
pub(crate) use stop::countdown_text;
pub(crate) use transfer::Claim as FileClaim;

const LOG_LINES: usize = 2000;
const CHAT_LINES: usize = 500;
// At most 8 MiB of text per console and 2 MiB per chat, even when a mod floods the log.
const DISPLAY_LINE_BYTES: usize = 4096;
const LOG_FILE_LIMIT: u64 = 5 * 1024 * 1024;
const SPEED_SAMPLE: f64 = 2.0;
const GRACEFUL_TIMEOUT: Duration = Duration::from_millis(300_000);
const FAILED_UPDATE_WAIT: Duration = Duration::from_secs(3 * 60 * 60);
/// How often an update that waits for ArkAPI looks whether it has the game build yet.
const API_RECHECK: Duration = Duration::from_secs(15 * 60);
/// The longest automatic updates stay off a build the first installation of Update all didn't come up on.
const FIRST_WAIT: Duration = Duration::from_secs(24 * 60 * 60);
/// How often that installation may start afresh before it counts as not coming up.
const FIRST_RUNS: u64 = 3;
/// Longer than this and a background download has stalled, as nothing else would ever end it.
const FETCH_LIMIT: Duration = Duration::from_secs(6 * 60 * 60);
/// Failed downloads in a row before the update cache is thrown away, in case it is damaged.
const CACHE_FAILURES_BEFORE_RESET: u32 = 2;
const CACHE_RESET_DELAY: Duration = Duration::from_millis(1000);
/// How often the shared download's page looks again whether a server's folders overlap it, with nothing changed.
const CACHE_OVERLAP_EVERY: Duration = Duration::from_secs(60);
/// With less room than this left, a download failed for the room.
const CACHE_ROOM: u64 = 1_000_000_000;
/// What `fail_once` keeps apart: a download ahead of time.
const FETCH: &str = "fetch ahead";
const FETCH_REMEDY: &str = "fetch ahead all day";
/// Failed downloads within a day before the alert says what to do about it.
const DOWNLOADS_FAILED: usize = 3;
/// How many servers waiting in line to update are backed up at once (`Engine::back_up_ahead`).
const UPDATE_BACKUPS: usize = 3;
const DYNAMIC_RETRY: Duration = Duration::from_secs(60);
const WAITING_TOASTS: usize = 5;
const BAN_CHECKS: u32 = 10;
const BAN_CHECK_GAP: Duration = Duration::from_millis(500);
/// A download this recent is copied to the next server without asking Steam again.
const CACHE_REUSE: Duration = Duration::from_secs(30 * 60);
const SHUTDOWN_COMMAND_PAUSE: Duration = Duration::from_millis(2000);
const SAVE_POLL: Duration = Duration::from_millis(500);
/// A server that answered since is busy rather than hung, so it is never ended without a save.
const HUNG_AFTER: Duration = Duration::from_secs(5 * 60);
/// How soon a planned stop that left the server running is reported again, in hours: each night's is.
const LEFT_AGAIN: i64 = 23;
/// How long a server that dropped the link on DoExit gets to exit before DoExit is sent again.
const DOEXIT_GRACE: Duration = Duration::from_secs(30);
/// A server running less than this skips its periodic backup: the restart backup covers it.
pub(crate) const BACKUP_AFTER_START: Duration = Duration::from_secs(15 * 60);
/// The longest Update all waits for one server to be back before the next one's turn.
const UPDATE_TURN_LIMIT: Duration = Duration::from_secs(4 * 60 * 60);
/// How long a server of Update all's turn sits stopped, with nothing in line for it, before it counts as
/// staying down (its start failed or it was stopped by hand) and the next turn goes ahead.
const UPDATE_TURN_IDLE: Duration = Duration::from_secs(30);
/// How often a server meant to come back after a stop is tried. Most refusals pass
/// in moments: a file claim, a port the old process is letting go, settings being written.
const START_TRIES: u32 = 3;
/// What `fail_once` keeps apart: a start, and where a timed backup's files are.
const START: &str = "start";
/// And a server that has to be ended by force at its stops.
const FORCED_END: &str = "forced end";
pub(crate) const BACKUP_PLACE: &str = "backup place";
/// And a world that came back much smaller, and a drive too full for a backup.
pub(crate) const WORLD_SHRANK: &str = "world shrank";
pub(crate) const BACKUP_ROOM: &str = "backup room";
/// The start of a `fail_once` streak's notice key.
const FAILURE_PREFIX: &str = "failure:";
const NO_BACKUP_PLACE: &str = "No backup was made, as the server's map name or install folder can't be used. See its Overview page.";
pub(crate) const UNKNOWN_SAVES: &str =
    "The server's ?AltSaveDirectoryName launch option does not identify a usable save folder. Check its launch options.";
const INSTALL_MOVED: &str = "its install folder changed or couldn't be looked up";
/// How soon a timed backup that couldn't begin is tried again, and how long before that is reported.
const BACKUP_RETRY: Duration = Duration::from_secs(60);
const BACKUP_MISSED: Duration = Duration::from_secs(10 * 60);
/// More incomplete backups than this are told of.
const INCOMPLETE_MANY: usize = 20;
pub(crate) const DEFAULT_REASON: &str = "for a server update";
pub(crate) const BULK_RESTART_REASON: &str = "for a restart";

/// What happens once a server has stopped.
#[derive(Clone, Copy, PartialEq)]
pub enum After {
    Nothing,
    Restart,
    UpdateRestart,
    /// Stop, update, and stay stopped.
    Update,
    /// Stopped with other servers, which then come back one at a time.
    QueueRestart,
    QueueUpdateRestart,
    ApiUpdateRestart,
    CacheRestart,
    Scheduled,
    /// The "restart every N hours" timer: warned and counted down like a scheduled restart, but a plain restart.
    Timed,
    /// Memory stayed over the server's limit: counted down like a scheduled restart, but a plain restart that never wipes.
    Memory,
}

impl After {
    /// Restarts planned ahead keep their countdown, and nobody is warned when the server is empty.
    pub(crate) fn planned(self) -> bool {
        matches!(self, After::Scheduled | After::Timed | After::Memory)
    }
}

/// The loader's process id, every watched one, and the line the run was launched with, read under
/// the lock for `game_of_loader`.
pub(crate) fn loader_ids(live: &[Live], index: usize) -> Option<((u32, u64), Vec<u32>, String)> {
    let entry = live.get(index)?;
    let process = entry.process.as_ref()?;
    let loader = (process.pid(), process.created()?);
    Some((
        loader,
        live.iter().filter_map(|entry| entry.process.as_ref().map(Process::pid)).collect(),
        entry.applied_line.clone(),
    ))
}

/// The game a server's Ark Server API loader started, once it's running. A full process scan,
/// so it runs with no lock held. One the loader didn't start must name the game port this run was
/// launched on, which launch options can set apart from the server's own.
pub(crate) fn game_of_loader(((loader, created), taken, line): ((u32, u64), Vec<u32>, String), server: &Server) -> Option<Process> {
    // A Linux start follows its game unit's helper, whose game is in the unit's own cgroup.
    #[cfg(target_os = "linux")]
    if crate::linux::game::is_unit_helper(&server.endpoint, (loader, created)) {
        return crate::linux::game::game_of_helper(server, (loader, created), &taken);
    }
    let port = launched_port(&line, server);
    let launched = |line: &str| crate::supervise::started_on_port(line, port);
    process::find_started_by(&server.server_exe(), loader, &taken, launched)
        .and_then(Process::open)
        .filter(|game| game.created().is_some_and(|when| when >= created) && game.runs(&server.server_exe()))
}

/// The game port a run was launched on: from its launch line, or what the server launches with now.
fn launched_port(line: &str, server: &Server) -> u16 {
    if line.is_empty() {
        launch::effective(server).port
    } else {
        launch::effective_line(line, server).port
    }
}

/// Whether a stop with these countdown minutes (`Engine::countdown_minutes`) goes through a countdown at all.
fn counts_down(minutes: Option<u32>) -> bool {
    minutes.is_some_and(|minutes| schedule::round_countdown(minutes) > 0)
}

/// Whether the server is up for its players: running, or counting down to a stop.
fn takes_commands(live: &Live) -> bool {
    live.state == State::Running || (live.state == State::Stopping && live.in_countdown)
}

/// Whether a stop's countdown is under way, so cancelling it calls off that stop alone.
fn countdown_cancellable(live: &Live) -> bool {
    live.state == State::Stopping && (live.in_countdown || live.countdown.is_some())
}

/// True when another entry than `index` already follows `pid`, checked under the lock as a game is
/// claimed, so two starts from one install never both take the same one.
pub(crate) fn followed_elsewhere(live: &[Live], index: usize, pid: u32) -> bool {
    live.iter()
        .enumerate()
        .any(|(i, entry)| i != index && entry.process.as_ref().is_some_and(|p| p.pid() == pid))
}

#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub enum State {
    #[default]
    Stopped,
    Starting,
    Running,
    Stopping,
    Updating,
    Installing,
    /// Slow file work such as a restore. Nothing may start the server meanwhile.
    Busy,
}

impl State {
    pub fn label(self) -> &'static str {
        match self {
            State::Stopped => "Stopped",
            State::Starting => "Starting",
            State::Running => "Running",
            State::Stopping => "Stopping",
            State::Updating => "Updating",
            State::Installing => "Installing",
            State::Busy => "Working",
        }
    }

    /// True while SteamCMD is working on this server.
    pub fn is_steam_job(self) -> bool {
        matches!(self, State::Updating | State::Installing)
    }
}

/// A SteamCMD job in progress, as shown to the user.
#[derive(Clone)]
pub struct Job {
    pub phase: String,
    pub percent: Option<f32>,
    pub done: u64,
    pub total: u64,
    pub bytes_per_second: f64,
    last_bytes: u64,
    last_time: Instant,
}

impl Job {
    pub fn new(phase: &str) -> Self {
        Self {
            phase: phase.to_string(),
            percent: None,
            done: 0,
            total: 0,
            bytes_per_second: 0.0,
            last_bytes: 0,
            last_time: Instant::now(),
        }
    }

    fn apply(&mut self, stage: Stage) {
        let elapsed = self.last_time.elapsed().as_secs_f64();
        if stage.phase != self.phase {
            self.bytes_per_second = 0.0;
            self.last_bytes = stage.done;
            self.last_time = Instant::now();
        } else if elapsed >= SPEED_SAMPLE {
            let speed = stage.done.saturating_sub(self.last_bytes) as f64 / elapsed;
            // Blending with the last reading keeps the speed and time left from jumping around.
            self.bytes_per_second = if self.bytes_per_second == 0.0 {
                speed
            } else {
                self.bytes_per_second * 0.7 + speed * 0.3
            };
            self.last_bytes = stage.done;
            self.last_time = Instant::now();
        }
        self.phase = stage.phase.to_string();
        self.percent = stage.percent;
        self.done = stage.done;
        self.total = stage.total;
    }

    /// Seconds left at the current speed, once there's enough to estimate from.
    pub fn seconds_left(&self) -> Option<u64> {
        (self.bytes_per_second > 0.0 && self.total > self.done).then(|| ((self.total - self.done) as f64 / self.bytes_per_second) as u64)
    }
}

pub(crate) type TrackedWrite = (DateTime<Local>, Option<(DateTime<Local>, bool)>);
type CacheOverlap = (Instant, String, Result<bool, String>);

/// The save files of a stopped server, as they were when they were backed up: name, size and when changed.
type SavedFiles = Vec<(std::ffi::OsString, u64, SystemTime)>;

struct PreparedBackup {
    archive: PathBuf,
    size: u64,
    modified: SystemTime,
    saves: PathBuf,
    files: SavedFiles,
}

/// A backup made while its server's update waits in line, once the run `run` was over.
pub(crate) struct UpdateBackup {
    run: u64,
    began: Instant,
    /// The archive and what it holds. None inside when there is none, and outside while it is being made.
    done: Option<Option<PreparedBackup>>,
}

impl UpdateBackup {
    pub(crate) fn begun(run: u64) -> Self {
        Self {
            run,
            began: Instant::now(),
            done: None,
        }
    }

    /// Being made, and not for so long that whatever waits for it should go ahead.
    pub(crate) fn under_way(&self) -> bool {
        self.done.is_none() && self.began.elapsed() < waits().backup_wait
    }
}

/// None when the folder can't be listed whole.
fn saved_files(saves: &Path) -> Option<SavedFiles> {
    let mut files = Vec::new();
    for entry in fs::read_dir(saves).ok()? {
        let entry = entry.ok()?;
        let meta = entry.metadata().ok()?;
        if meta.is_file() && !backup::is_archive(&entry.path()) {
            files.push((entry.file_name(), meta.len(), meta.modified().ok()?));
        }
    }
    files.sort();
    Some(files)
}

/// How a timed backup failed, whatever the words: which files an incomplete one missed changes every time.
#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) enum BackupFault {
    #[default]
    Unknown,
    Skipped,
    Location,
    Incomplete,
    /// Incomplete, with older ones deleted for it or many of them kept.
    Piling,
    NoRoom,
    Failed(io::ErrorKind),
}

/// A queued all-servers action, run one at a time.
#[derive(Clone, Copy)]
pub(crate) enum Queued {
    Start(usize),
    /// An update, and whether it is a file check.
    Update(usize, bool),
    /// Part of a group restart.
    Restart(usize),
    /// A group restart that updates first whatever the settings say, and the ticket of those waiting on its
    /// update (`Engine::restart_waiters`), or `ASKED`. Taking it out of line leaves them no job to bind to. 0 when
    /// only the settings ask for the update, so it goes ahead only where it may by itself.
    UpdateStart(usize, u64),
    /// Start without another update check (already checked, or the download failed).
    StartOnly(usize),
}

/// The ticket of an update before a start that somebody asked for, with nobody waiting to hear how it went.
pub(crate) const ASKED: u64 = u64::MAX;

impl Queued {
    pub(crate) fn action(&self) -> &'static str {
        match self {
            Self::Start(_) | Self::StartOnly(_) => "start",
            Self::Update(..) => "update",
            Self::Restart(_) => "restart",
            Self::UpdateStart(..) => "update and restart",
        }
    }

    pub(crate) fn starts_server(&self) -> bool {
        !matches!(self, Self::Update(..))
    }

    pub(crate) fn waiting_on_backup(&self, live: &[Live]) -> bool {
        live.get(self.index())
            .is_some_and(|entry| entry.backing_up && entry.update_backup.as_ref().is_some_and(UpdateBackup::under_way))
    }

    /// Use the same candidate for the dashboard and the worker. An update
    /// backup can temporarily let a smaller or larger map go first.
    pub(crate) fn next_start(queue: &VecDeque<Self>, live: &[Live]) -> Option<usize> {
        queue
            .iter()
            .find(|job| job.starts_server() && !job.waiting_on_backup(live))
            .map(Self::index)
    }

    pub(crate) fn index(&self) -> usize {
        match self {
            Queued::Start(index)
            | Queued::Update(index, _)
            | Queued::Restart(index)
            | Queued::UpdateStart(index, _)
            | Queued::StartOnly(index) => *index,
        }
    }
}

/// A profile's first pending action. Only starts still in the ordered queue have a position.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Waiting {
    pub action: String,
    pub start_position: Option<usize>,
}

impl Engine {
    /// One scan for a whole dashboard or host poll. Caller already holds live.
    pub(crate) fn waiting_snapshot(&self, live: &[Live]) -> Vec<Option<Waiting>> {
        let mut result = vec![None; live.len()];
        let mut position = 0;
        for job in lock(&self.queue).iter() {
            let Some(slot) = result.get_mut(job.index()) else { continue };
            if slot.is_none() {
                *slot = Some(Waiting {
                    action: job.action().into(),
                    start_position: job.starts_server().then(|| {
                        position += 1;
                        position
                    }),
                });
            }
        }
        for &index in lock(&self.pending_restarts).iter() {
            if let Some(slot) = result.get_mut(index) {
                slot.get_or_insert_with(|| Waiting {
                    action: "restart".into(),
                    start_position: None,
                });
            }
        }
        for (slot, entry) in result.iter_mut().zip(live) {
            if slot.is_none() && (entry.bulk_restart.is_some() || entry.start_waits()) {
                *slot = Some(Waiting {
                    action: if entry.bulk_restart.is_some() { "restart" } else { "start" }.into(),
                    start_position: None,
                });
            }
        }
        result
    }
}

pub(crate) struct BulkRestart {
    pub(crate) update: bool,
    pub(crate) since: Instant,
    /// Host requests carry the warning confirmed in the preview, including zero.
    pub(crate) warning: Option<(u32, String)>,
}

impl BulkRestart {
    pub(crate) fn new(update: bool) -> Self {
        Self {
            update,
            since: Instant::now(),
            warning: None,
        }
    }
}

#[derive(Default)]
pub struct Live {
    /// One plugin review owns this profile across countdown, exit and commit.
    pub(crate) plugin_maintenance: bool,
    pub state: State,
    /// The last try to reach the console failed. Each try connects afresh, so the next one can clear it.
    pub console_down: bool,
    pub players: Vec<Player>,
    pub log: VecDeque<String>,
    pub chat: VecDeque<String>,
    /// A number no other state of any server's `log` and `chat` has had, so what is worked out from them can be
    /// kept until they change.
    pub(crate) lines_at: [u64; 2],
    /// The day of the newest line added to `log` and to `chat`, as their lines carry only the time.
    pub(crate) noted_on: [Option<NaiveDate>; 2],
    pub countdown: Option<u32>,
    pub job: Option<Job>,
    pub cpu: f32,
    pub memory: u64,
    /// Private commit is tracked separately from the Windows working set.
    pub(crate) private_commit: Option<u64>,
    /// Estimated peak from recent successful launches of this map and mod set.
    pub(crate) load_peak: u64,
    /// Typical time to readiness from recent successful launches.
    pub(crate) last_load: Option<Duration>,
    pub(crate) forecast_key: Option<u64>,
    pub(crate) load_observation: Option<startup_history::Observation>,
    pub(crate) review_attempt: Option<u64>,
    pub(crate) start_batch: Option<BatchMember>,
    pub started: Option<Instant>,
    /// The planned shutdown time, not when its warning countdown begins.
    pub next_restart: Option<DateTime<Local>>,
    /// What `next_restart` was worked out from, so an edit to the days or times drops it.
    pub(crate) restart_basis: Option<u64>,
    pub(crate) restart_warning: Option<u32>,
    pub(crate) scheduled_restart_due: Option<DateTime<Local>>,
    /// The last scheduled restart whose turn came, so an edit to the schedule never brings it back.
    pub(crate) restart_handled: Option<DateTime<Local>>,
    pub(crate) message_basis: Option<(bool, Vec<u64>)>,
    pub backing_up: bool,
    /// A backup asked for that waits for others to finish. It holds nothing, so the server can start, stop or update.
    pub(crate) backup_waiting: Option<WaitingBackup>,
    /// The world's last backup is much smaller than the one before, so older ones are kept until the owner has looked.
    pub(crate) shrank: Option<backup::Shrank>,
    /// Why the last backup nobody asked for by hand wasn't made, until one is.
    pub(crate) no_room: Option<backup::NoRoom>,
    /// When the wild dinos were last cleared, as the save shrinks until they are back.
    pub(crate) dinos_cleared: Option<Instant>,
    /// A whole settings file is being written for a server that's running, so no backup, restore or move may
    /// begin on it meanwhile. A stopped one is held Busy instead.
    pub(crate) writing_settings: bool,
    /// The timed settings backup is reading its settings files, so no upload may write them meanwhile.
    pub(crate) settings_zip: bool,
    pub next_backup: Option<Instant>,
    /// By its `run_generation`, what `run_saves` gives.
    pub(crate) saves: (u64, backups::RunSaves),
    /// How timed backups are failing or being lost, as reported in the last day. Until one works again.
    /// Each kind is in it once, so it stays short.
    pub(crate) backups_failing: Vec<(BackupFault, DateTime<Local>)>,
    /// What `BackupFault::Piling` or `NoRoom` was, for the alert.
    pub(crate) incomplete_note: String,
    /// How the last backup that failed did.
    pub(crate) backup_problem: BackupFault,
    pub(crate) last_full_backup: Option<TrackedWrite>,
    /// Why that one failed, for the tool that asked for it.
    pub(crate) full_backup_why: String,
    /// The updates tools asked for, newest last, each by its own id and how it ended, so a wait hears about its own job only.
    pub(crate) updates: VecDeque<(String, TrackedWrite)>,
    /// The servers one update request stopped together share this, so a cancel of one calls them all off.
    pub(crate) stop_group: Option<u64>,
    pub(crate) last_failure: Option<(DateTime<Local>, String)>,
    /// The settings file whose waiting edit kept the last start from being made. Until a start puts the edits in.
    pub(crate) waiting_conflict: Option<&'static str>,
    /// The most serious check about this server that the web card has words for: its id and those words.
    pub(crate) attention: Option<(String, &'static str)>,
    /// The backup begun while its update waited in line.
    pub(crate) update_backup: Option<UpdateBackup>,
    /// What follows the stop under way, until that is queued or the stop is called off.
    pub(crate) stop_after: Option<After>,
    /// When a planned stop that left it running was last reported. Until one works.
    pub(crate) left_told: Option<DateTime<Local>>,
    /// What was said about other servers' backup folders that couldn't be checked, so it's said once for each change.
    pub(crate) unchecked_sharers: Vec<String>,
    /// A start is waiting for its files.
    pub(crate) start_waiting: bool,
    /// A stop requested during loading still holds the startup turn until the process exits.
    pub(crate) stopping_start: bool,
    /// The planned start being tried that Keep running asked for.
    pub(crate) keep_running_start: Option<u64>,
    /// The work after a stop, up to the next start, is under way, so a restart turn held for it is kept.
    pub(crate) after_stop: bool,
    /// The map and backup folder `next_backup` was worked out for; a change works it out again.
    pub(crate) backup_target: Option<BackupTarget>,
    pub update_available: bool,
    pub api_latest: Option<String>,
    /// Why the last look for a newer server API failed.
    pub api_problem: Option<String>,
    pub applied_line: String,
    pub(crate) recovery_run: Option<RunFiles>,
    pub applied_ini: [Option<SystemTime>; 2],
    /// Where the run being followed listens, its console and cluster, as it was started or found
    /// with. Its console is reached there even after the settings change, until it stops.
    pub(crate) run_binds: Option<launch::Effective>,
    /// The console password and world path for this run, not the settings edited for next start.
    pub(crate) run_password: Option<String>,
    pub(crate) run_world: Option<PathBuf>,
    pub(crate) process: Option<Process>,
    pub(crate) cancel: Arc<AtomicBool>,
    /// A force stop, or the game's own closing line while it was still starting: its end is no crash.
    pub(crate) exit_asked: bool,
    /// The planned start still being tried, and whether it waits for its next try. Cleared to call it off.
    pub(crate) start_retry: Option<(u64, bool)>,
    /// A standalone start can also queue a pending update. Cancelling restarts must leave it alone.
    pub(crate) start_is_independent: bool,
    /// When to start warning about the current streak of missed timed backups.
    pub(crate) backup_warning_at: Option<Instant>,
    /// The newest whole backup of this map, once it has been looked for. `Some(None)` is none at all.
    pub(crate) newest_backup: Option<Option<DateTime<Local>>>,
    /// What was reported as failing and hasn't worked since (`Engine::fail_once`).
    pub(crate) failing: HashSet<&'static str>,
    /// A stop's countdown is under way and can still be called off. Over once the save begins, so
    /// cancelling countdowns never drops the restart that follows, nor touches a start.
    pub(crate) in_countdown: bool,
    /// Reserved to start, but the new process and its log aren't attached yet, so nothing read
    /// from the logs now belongs to this run.
    pub(crate) launching: bool,
    /// Counts this server's runs, started or reconnected, so work planned for one run is never done
    /// for a later one, even one that has already ended.
    pub(crate) run_generation: u64,
    /// Avoid asking for overlapping explicit saves whose confirmations would see the same disk write.
    pub(crate) world_save_pending: Option<(u64, std::sync::Weak<()>)>,
    /// When a world save was last asked for, and when it was seen on disk or given up on, which the bool tells.
    pub(crate) last_world_save: Option<TrackedWrite>,
    pub(crate) cancel_job: Arc<AtomicBool>,
    pub(crate) log_pos: u64,
    pub(crate) log_path: PathBuf,
    /// `log_path` as the disk resolves it, worked out with no lock held, so profiles whose install
    /// folder is written another way can tell under the lock that they follow the same log.
    pub(crate) log_real: PathBuf,
    /// How far each log has been read, so going back to one doesn't repeat its events.
    pub(crate) log_seen: HashMap<PathBuf, u64>,
    pub(crate) log_marks: HashMap<PathBuf, crate::supervise::LogMark>,
    pub(crate) last_poll: Option<Instant>,
    pub(crate) last_sample: Option<Instant>,
    pub(crate) next_messages: Vec<Option<DateTime<Local>>>,
    /// The time each fixed-time message was last sent for, by its place in `message_basis`' keys.
    pub(crate) messages_sent: HashMap<u64, DateTime<Local>>,
    pub(crate) next_dino_wipe: Option<Instant>,
    /// The next start adds -ForceRespawnDinos, because a scheduled restart brought it.
    pub(crate) respawn_next_start: bool,
    /// When a start that never finished was restarted, so that happens once and not in a loop.
    pub(crate) startup_retry: Option<Instant>,
    /// Whole minutes of the current start already noted in the server log.
    pub(crate) startup_noted: u32,
    /// Set by Restart all with one restart at a time: whether to update too, and since when it has waited for its turn.
    pub(crate) bulk_restart: Option<BulkRestart>,
    /// A restart is wanted (by the timer or by high memory) and is waiting for its turn.
    pub(crate) restart_wanted: Option<Instant>,
    pub(crate) restart_blocked: bool,
    /// The wanted restart comes from the restart every N hours timer, not the time of day schedule.
    pub(crate) restart_timed: bool,
    /// The wanted restart comes from the memory limit, so it must never wipe.
    pub(crate) restart_memory: bool,
    /// When the server was first seen running, which the restart every N hours timer counts from.
    pub(crate) timed_since: Option<Instant>,
    /// When the timed restart happens (its countdown starts earlier), and the hours it was worked out for.
    pub(crate) timed_due: Option<(Instant, u32)>,
    /// Memory samples in a row over the server's limit.
    pub(crate) memory_over: u32,
    pub(crate) next_settings_backup: Option<Instant>,
    /// Regular checks use the current interval measured from the last lookup.
    pub(crate) last_update_check: Option<Instant>,
    /// Explicit retry or failure cooldown, independent of the configured interval.
    pub(crate) next_update_check: Option<Instant>,
    /// Until the next badge refresh, a deferred pass only needs a local capacity check.
    pub(crate) update_deferred: bool,
    pub(crate) next_update_pass: Option<Instant>,
    /// The build "A server update is available" was said for, so a queued update isn't announced at every pass.
    pub(crate) update_noted: Option<String>,
    /// The old log's first line, while a start waits for its new log.
    pub(crate) awaited_log: Option<String>,
    /// The last run that ended by itself closed over a damaged world save.
    pub(crate) world_damaged: bool,
    pub(crate) log_wait_warned: bool,
    pub(crate) next_api_check: Option<Instant>,
    pub(crate) prepared_api: Option<(Arc<AtomicBool>, Arc<steam::PreparedApi>)>,
    pub(crate) api_mode: ApiMode,
    pub(crate) api_watch: api_recovery::CacheWatch,
    #[cfg(feature = "desktop")]
    pub(crate) plugin_launch: Option<std::time::SystemTime>,
    pub(crate) api_warning: Option<String>,
    /// The Server API version whose install last failed, so it doesn't stop the server again and again.
    pub(crate) api_failed: Option<String>,
    /// When to try reading the game version again after the server program couldn't be read.
    pub(crate) version_retry: Option<Instant>,
    pub(crate) offline_since: Option<Instant>,
    /// `tell_held` has reported that this server isn't started, and that it was left running.
    pub(crate) hold_told: [bool; 2],
    pub(crate) auto_start_paused_until: Option<Instant>,
    /// Times in a row a kept running server died straight after starting.
    pub(crate) quick_deaths: u32,
    /// How long Keep running holds off after the last of them.
    pub(crate) quick_death_wait: Duration,
    /// The run the settings' `down_marks` tell of.
    pub(crate) down: Option<DownRun>,
    /// It ended by itself while Windows was ending the session, which isn't told unless the session goes on.
    pub(crate) ended_with_session: bool,
    /// The run whose one-time switches (`launch::clear_one_shots`) were already switched off.
    pub(crate) one_shot_run: Option<u64>,
    pub(crate) published_tuning: Option<String>,
    pub(crate) dynamic_urls_at_launch: bool,
    /// How many of each log event were seen since the server started, by `Event::slot`.
    pub event_counts: [u64; 7],
    pub(crate) last_answer: Option<Instant>,
    pub(crate) update_failed: bool,
    /// When the safety backup before an update failed, and why. Until an update works.
    pub(crate) update_backup_failed: Option<(DateTime<Local>, String)>,
    pub(crate) api_wait: Option<ApiWait>,
    /// As `Config::held_builds` has it on disk.
    pub(crate) first_wait: Option<FirstWait>,
    /// The run after which its update belongs to Update all or a restart of all, so one that fails ends that.
    pub(crate) in_line: Option<u64>,
    /// The run after which it starts without the update planned for it, as that failed on another server of its install.
    pub(crate) update_off: Option<u64>,
    /// When Update all stopped at it, as it didn't come up on the new build or its backup failed, and how many others
    /// kept their build. Until it comes up or updates, or Update all begins again.
    pub(crate) line_stopped: Option<(DateTime<Local>, usize)>,
    /// New files went into the install but the update didn't finish, so it may hold two versions.
    /// Every start waits for an update or file check that works. Kept only while the app is open.
    pub(crate) partly_updated: bool,
    /// Found already running and not finished starting, so the console has to say when it's up.
    pub(crate) adopted: bool,
    /// `process` is still the Ark Server API loader, and the game it starts hasn't been found yet.
    pub(crate) on_loader: bool,
    /// The game itself was followed this run. False while only its loader was, however that ended.
    pub(crate) game_seen: bool,
    /// Complete HTTP writes of the current run's current rates, not observed in-game application.
    pub(crate) dynamic_fetches: u64,
    pub(crate) dynamic_delivery: dynamic::Delivery,
    pub(crate) dynamic_refreshing: bool,
    pub(crate) dynamic_retry: Option<Instant>,
    pub(crate) dynamic_baseline_problem: Option<String>,
    /// Result of asking for a refresh over RCON, separate from the HTTP delivery state.
    pub dynamic_status: String,
    /// What the last look at the public list found, while the server runs.
    pub listing: Option<crate::eos::Listing>,
    pub(crate) next_listing: Option<Instant>,
    pub listing_checked: Option<Instant>,
    pub listing_checking: bool,
    /// The map the public list has for this run in place of the one it was launched with, and whether that is sure:
    /// two checks in a row said so, or the save folder did.
    pub(crate) wrong_map: Option<(String, bool)>,
    /// The run whose save folder was looked at for another map's world, which is done once.
    pub(crate) world_looked: Option<u64>,
    /// Why the latest lobby check couldn't tell, while `listing` still holds the last result that could.
    pub listing_unknown: Option<String>,
    /// A ListPlayers answer not confirmed whole, and how many polls in a row gave exactly it.
    pub roster_pending: Option<(String, u8)>,
    /// True when the latest ListPlayers answer was incomplete or unconfirmed whole.
    pub(crate) roster_partial: bool,
    /// When `players` was last replaced from a ListPlayers answer.
    pub roster_at: Option<Instant>,
    pub not_responding: bool,
    pub(crate) ini_seen: [Option<SystemTime>; 2],
    pub(crate) ini_text: Option<[String; 2]>,
    pub(crate) next_mod_check: Option<Instant>,
    /// What was done about each mod update, by mod id: the CurseForge file it was for and the step taken.
    pub(crate) mod_updates: HashMap<u64, (u64, crate::supervise::ModStep)>,
    /// When a failed mod update check was last written to the log, so it's written at most hourly.
    pub(crate) mod_problem_logged: Option<Instant>,
    /// The run (its start) whose command line couldn't be read when it was taken over, so it was guessed from the settings.
    pub(crate) guessed_line_run: Option<Instant>,
    /// The token of the look for the newest backup under way, off the supervision tick.
    pub(crate) backup_scan: Option<u64>,
    /// What that look found, and for which map and backup folder.
    pub(crate) backup_scanned: Option<(BackupTarget, Option<DateTime<Local>>)>,
}

/// An automatic update that isn't installed, as ArkAPI may not support its game build yet.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ApiWait {
    pub(crate) build: Option<String>,
    /// None when ArkAPI has nothing for the build. When nobody can say, it is installed anyway from then on.
    pub(crate) until: Option<Instant>,
    /// When a mirror last said that ArkAPI has nothing for the build.
    pub(crate) missing: Option<Instant>,
    /// When ArkAPI was last asked. An old answer holds nothing back: what wants to update asks again.
    pub(crate) checked: Instant,
    /// Another profile on the install loads plugins too, so this one switching them off doesn't end the wait.
    pub(crate) peers: bool,
    /// The alert for the build went out.
    pub(crate) told: bool,
}

impl ApiWait {
    pub(crate) fn holds(&self, server: &Server, now: Instant) -> bool {
        (server.use_server_api || self.peers) && now < self.checked + 2 * API_RECHECK && self.until.is_none_or(|until| now < until)
    }
}

/// An automatic update that isn't installed, as the first installation of Update all didn't come up on its build.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FirstWait {
    pub(crate) endpoint: String,
    pub(crate) build: Option<String>,
    /// Off this app's own clock, as the PC's can be corrected meanwhile.
    pub(crate) until: Instant,
}

impl FirstWait {
    /// What is left at `now`, in seconds since 1970, of the wait `held` in the settings.
    fn of(held: &crate::config::HeldBuild, at: Instant, now: i64) -> Self {
        let past = Duration::from_secs(now.saturating_sub(held.at).try_into().unwrap_or_default());
        Self {
            endpoint: held.first.clone(),
            build: Some(held.build.clone()).filter(|build| !build.is_empty()),
            until: at + FIRST_WAIT.saturating_sub(past),
        }
    }
}

impl Live {
    /// What is remembered of this run's saves, and nothing of an earlier run's.
    pub(crate) fn run_saves(&mut self) -> &mut backups::RunSaves {
        if self.saves.0 != self.run_generation {
            self.saves = (self.run_generation, backups::RunSaves::default());
        }
        &mut self.saves.1
    }

    /// The waiting update waits for something. Until that is over the server starts on the build it has, and only
    /// an update somebody asks for goes in.
    pub(crate) fn update_waits(&self, server: &Server) -> bool {
        let now = Instant::now();
        (self.update_failed && self.next_update_check.is_some_and(|at| now < at))
            || self.api_wait.as_ref().is_some_and(|wait| wait.holds(server, now))
            || self.first_wait.as_ref().is_some_and(|wait| now < wait.until)
    }

    /// An update is known and goes in by itself before the next start.
    pub(crate) fn update_due(&self, server: &Server) -> bool {
        self.update_available && server.auto_update && !self.update_waits(server)
    }

    /// No backup, settings write or settings zip is using the server's files.
    fn free_of_file_work(&self) -> bool {
        !self.plugin_maintenance && !self.backing_up && !self.writing_settings && !self.settings_zip
    }

    /// True when the latest roster observation was partial or unconfirmed whole.
    /// Partial RCON must never drop known players or authorize empty-server maintenance.
    pub(crate) fn is_roster_partial(&self) -> bool {
        self.roster_partial || self.roster_pending.is_some()
    }

    /// Allow two regular player polls plus scheduling jitter. A roster from
    /// another run must never be used to skip this run's update warning.
    pub(crate) fn has_fresh_roster(&self) -> bool {
        !self.is_roster_partial()
            && !self.console_down
            && !self.not_responding
            && self
                .roster_at
                .is_some_and(|at| self.started.is_none_or(|start| at >= start) && at.elapsed() <= Duration::from_secs(75))
    }

    /// Withdrawing the HTTP payload cannot undo values a still-running game already read.
    pub(crate) fn live_settings_restart_required(&self) -> bool {
        (matches!(self.state, State::Starting | State::Running | State::Stopping) || self.process.is_some())
            && (self.launching
                || self.dynamic_urls_at_launch
                || self.guessed_line_run.is_some()
                || !launch::started_without_live_settings(&self.applied_line))
    }

    pub(crate) fn can_publish_live_settings(&self) -> bool {
        matches!(self.state, State::Starting | State::Running | State::Stopping)
            && !self.launching
            && (self.guessed_line_run.is_some() || !launch::started_without_live_settings(&self.applied_line))
    }

    pub(crate) fn unpublish_live_settings(&mut self) {
        self.dynamic_delivery.clear();
        self.published_tuning = None;
    }

    pub(crate) fn active_binds(&self) -> Option<&launch::Effective> {
        self.run_binds
            .as_ref()
            .filter(|_| matches!(self.state, State::Starting | State::Running | State::Stopping))
    }

    /// Only the current refresh owner may release the in-flight flag.
    fn finish_dynamic_refresh(&mut self, session: &Arc<AtomicBool>) -> bool {
        if !Arc::ptr_eq(session, &self.cancel) {
            return false;
        }
        self.dynamic_refreshing = false;
        self.state == State::Running
    }

    /// Time left before the restart every N hours timer restarts this server, while it runs.
    pub fn timed_restart_in(&self) -> Option<Duration> {
        let (due, _) = self.timed_due?;
        (self.state == State::Running).then(|| due.saturating_duration_since(Instant::now()))
    }

    pub(crate) fn note(&mut self, line: impl Into<String>) {
        let now = Local::now();
        mark_day(&mut self.log, LOG_LINES, &mut self.noted_on[0], now);
        push_line(&mut self.log, LOG_LINES, format!("[{}] {}", now.format("%H:%M:%S"), line.into()));
        self.lines_at[0] = next_lines_at();
    }

    pub(crate) fn clear_log(&mut self) {
        self.log.clear();
        self.lines_at[0] = next_lines_at();
    }

    /// Shows the lines another Hub served for this server in place of the console's own, when they differ.
    #[cfg(feature = "desktop")]
    pub(crate) fn show_host_log(&mut self, mut lines: Vec<String>) {
        lines.drain(..lines.len().saturating_sub(LOG_LINES));
        for line in &mut lines {
            limit_display_line(line);
        }
        if self.log.iter().ne(lines.iter()) {
            self.log = lines.into();
            self.lines_at[0] = next_lines_at();
        }
    }

    pub(crate) fn clear_chat(&mut self) {
        self.chat.clear();
        self.lines_at[1] = next_lines_at();
    }

    /// As `note`, also in the app's log under the server's name, for what explains why a server stopped
    /// or was left up. It only queues the line, so it may be called with the live state held.
    pub(crate) fn note_logged(&mut self, server: &str, line: impl Into<String>) {
        let line = line.into();
        write_app_log(server, &line);
        self.note(line);
    }

    /// Tells this run from every other, also once this app was reopened.
    pub(crate) fn run_event(&self) -> u64 {
        self.process.as_ref().and_then(Process::created).unwrap_or(self.run_generation)
    }

    /// Every how many minutes Keep running tries it, once it has gone down too often in a row.
    pub(crate) fn keeps_crashing(&self) -> Option<u64> {
        (self.quick_deaths >= crate::supervise::QUICK_DEATHS_MOST).then(|| self.quick_death_wait.as_secs().div_ceil(60))
    }

    /// A planned start is still to come: between its tries, or in one that waits for a task to end.
    fn start_waits(&self) -> bool {
        self.start_retry.is_some() && matches!(self.state, State::Stopped | State::Busy)
    }

    fn cancel_start_retry(&mut self) {
        if !self.state.is_steam_job() || self.start_retry.is_some_and(|(_, waiting)| waiting) {
            self.start_retry = None;
        }
    }

    pub(crate) fn chat(&mut self, line: String) {
        let now = Local::now();
        mark_day(&mut self.chat, CHAT_LINES, &mut self.noted_on[1], now);
        push_line(&mut self.chat, CHAT_LINES, format!("[{}] {line}", now.format("%H:%M")));
        self.lines_at[1] = next_lines_at();
    }
}

fn next_lines_at() -> u64 {
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    LAST.fetch_add(1, Ordering::Relaxed) + 1
}

pub(crate) fn limit_display_line(line: &mut String) {
    const OMITTED: &str = "… [truncated]";
    if line.len() > DISPLAY_LINE_BYTES {
        line.truncate(line.floor_char_boundary(DISPLAY_LINE_BYTES - OMITTED.len()));
        line.push_str(OMITTED);
    }
    if line.capacity() > DISPLAY_LINE_BYTES {
        line.shrink_to_fit();
    }
}

fn push_line(lines: &mut VecDeque<String>, most: usize, mut line: String) {
    limit_display_line(&mut line);
    while lines.len() >= most {
        lines.pop_front();
    }
    lines.push_back(line);
}

/// A line with the date, ahead of the first line of a new day.
fn mark_day(lines: &mut VecDeque<String>, most: usize, last: &mut Option<NaiveDate>, now: DateTime<Local>) {
    if last.replace(now.date_naive()).is_some_and(|last| last != now.date_naive()) {
        push_line(lines, most, format!("\u{2014} {} \u{2014}", now.format("%a %d %b")));
    }
}

/// Why a start was called off when the server it was for moved in the list.
const LIST_CHANGED: &str = "The server list changed during the start, so nothing was started. Try again.";
/// Said when a restart planned after a stop finds the server was started again since, even if that run has ended.
const STARTED_SINCE: &str = "The server was started again after the stop this restart was planned for, so it wasn't started again.";
/// Said when a server was started again before the work planned after its stop.
const LEFT_OUT: &str = "The server was started again before what was planned after its stop, so that was left out";
/// Said when a wipe's date, its restarts or its restart itself were called off while its backup was made.
const WIPE_CALLED_OFF: &str = "The wipe was changed or called off meanwhile, so nothing was wiped";
/// Said to a second start asked for while the first waits for its files.
const START_WAITING: &str = "It is already waiting for another task to finish with its files, and starts then.";
/// Why a planned start waits, which is no failure and no try.
const SESSION_ENDING: &str = "Windows is shutting down or signing out.";
/// How long Windows is believed to be ending the session before the servers are looked after again all the same.
const SESSION_END_LIMIT: Duration = Duration::from_secs(10 * 60);
/// Why a remote request did nothing when the server it named is no longer at the place it was found.
pub(crate) const LIST_MOVED: &str = "The server list changed, so nothing was done. Look again and try once more.";
/// Why a move or copy that was cancelled while it was still being checked did nothing.
pub(crate) const TRANSFER_OFF: &str = "Cancelled. Nothing was moved or copied.";

/// What a remote request led to, so a reply never claims more than happened. A refusal is the `Err`
/// beside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The work began now and goes on after the reply.
    Started,
    /// The work waits its turn behind another job and begins when that one ends.
    Queued,
    /// The work is over, and the text says how it went.
    Completed(String),
}

/// What a force stop says when there was no process to end.
pub(crate) const NO_PROCESS: &str = "No server process was running yet, so nothing was ended. Its start was called off.";

/// What a force stop found and did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Killed {
    /// The server's process was ended.
    Ended,
    /// Windows refused to end it.
    Refused,
    /// No process was known yet, as when a start hasn't launched one: only the start was called off.
    NoProcess,
}

const CALLED_OFF: &str = "The planned start was called off";

/// Whether the planned start `token`, if it is one, no longer holds `entry`.
fn called_off(entry: &Live, token: Option<u64>) -> bool {
    token.is_some_and(|token| entry.start_retry.is_none_or(|(held, _)| held != token))
}

/// Calls off the countdowns of the servers one update request is stopping together (`Live::stop_group`).
pub(crate) fn call_off_group(live: &[Live], group: Option<u64>) {
    if group.is_some() {
        live.iter()
            .filter(|other| other.stop_group == group && countdown_cancellable(other))
            .for_each(|other| other.cancel.store(true, Ordering::Relaxed));
    }
}

/// Those waiting on update restarts' updates, by the ticket their `Queued::UpdateStart` carries. Only the
/// entry with that ticket binds them as it leaves the queue, so the waiter of one taken out of line never
/// hears another's result, however soon a new one for the same server is queued.
#[derive(Default)]
pub(crate) struct RestartWaiters {
    pub(crate) next: u64,
    pub(crate) waiting: Vec<(u64, mpsc::Sender<bool>)>,
}

/// A start being tried on its own (`Engine::plan_start`).
pub(crate) struct PlannedStart {
    index: usize,
    id: String,
    /// The run it was planned after, if any: a later one isn't its to start.
    run: Option<u64>,
    token: u64,
    tried: u32,
    /// Admission waits are cancellable and do not spend retries or repeat a finished update.
    waiting_for_turn: bool,
    pub(crate) auth: Option<RestartAuth>,
    /// Updates it before the start, until that is done.
    update: bool,
    /// Only the settings ask for that update.
    pub(crate) unasked: bool,
    /// Queues a waiting update instead of starting, as `start_outcome_of` does.
    pub(crate) update_first: bool,
    /// Reported once until a start works, as it is tried over and over.
    pub(crate) once: bool,
    /// Those who asked for the update this start makes first. Each hears once whether it finished.
    pub(crate) done: Vec<mpsc::Sender<bool>>,
}

impl PlannedStart {
    pub(crate) fn new(index: usize, id: &str, run: Option<u64>) -> Self {
        Self {
            index,
            id: id.to_string(),
            run,
            token: next_scan_token(),
            tried: 0,
            waiting_for_turn: false,
            auth: None,
            update: false,
            unasked: false,
            update_first: false,
            once: false,
            done: Vec::new(),
        }
    }

    pub(crate) fn claim(&self, entry: &mut Live) {
        entry.start_retry = Some((self.token, false));
        entry.start_is_independent = true;
    }
}

/// Who asked for a backup, which decides what goes in, whether the world is saved first and
/// whether automatic retention may later delete it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BackupKind {
    /// The backup timer: what the server's backup settings pick, pruned with the other timed ones.
    Timed,
    /// The Backup button: what the settings pick, kept until deleted by hand.
    Manual,
    /// A full backup an operator asked for remotely: every save file, kept until deleted by hand.
    Full,
}

/// A backup in line behind others.
#[derive(Clone)]
pub(crate) struct WaitingBackup {
    pub(crate) kind: BackupKind,
    /// Set to take it out of the line.
    pub(crate) off: Arc<AtomicBool>,
}

/// The executable chosen for this run survives handoff to the game and later profile edits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) enum ApiMode {
    #[default]
    Unknown,
    Loader,
    Direct,
    Bypassed,
}

impl ApiMode {
    pub(crate) fn configured(server: &Server) -> Self {
        if server.use_server_api {
            Self::Loader
        } else {
            Self::Direct
        }
    }
}

/// Permanent profile and in-app run generation, plus the Windows creation identity of its handle.
#[derive(Clone)]
pub(crate) struct RunKey {
    pub(crate) index: usize,
    endpoint: String,
    name: String,
    generation: u64,
    process: Option<(u32, Option<u64>)>,
    loader: bool,
}

impl RunKey {
    pub(crate) fn capture(index: usize, server: &Server, entry: &Live) -> Self {
        Self {
            index,
            endpoint: server.endpoint.clone(),
            name: server.name.clone(),
            generation: entry.run_generation,
            process: Self::process(entry),
            loader: entry.on_loader,
        }
    }

    fn process(entry: &Live) -> Option<(u32, Option<u64>)> {
        entry.process.as_ref().map(|process| (process.pid(), process.created()))
    }

    pub(crate) fn matches(&self, entry: &Live) -> bool {
        self.generation == entry.run_generation && self.same_process(entry)
    }

    fn same_process(&self, entry: &Live) -> bool {
        self.process == Self::process(entry)
    }
}

/// Immutable console and world targets, captured together with the active process.
pub(crate) struct ActiveRun {
    key: RunKey,
    binds: launch::Effective,
    password: Option<String>,
    world: Option<PathBuf>,
}

impl ActiveRun {
    pub(crate) fn capture(index: usize, server: &Server, entry: &Live) -> Self {
        Self {
            key: RunKey::capture(index, server, entry),
            binds: launched_binds(entry.active_binds(), true, server),
            password: entry.run_password.clone(),
            world: entry.run_world.clone(),
        }
    }
}

fn bound_ports(binds: &launch::Effective) -> impl Iterator<Item = (bool, u16)> {
    [(false, binds.port), (true, binds.rcon_port)]
        .into_iter()
        .chain(binds.udp_port.map(|port| (false, port)))
}

fn shares_start_settings(a: &Server, b: &Server) -> bool {
    // An inaccessible settings path cannot safely be assumed private.
    same_start_settings(a, b).unwrap_or(true)
}

/// None when it can't be told.
fn same_start_settings(a: &Server, b: &Server) -> Option<bool> {
    if a.folder.trim().is_empty() || b.folder.trim().is_empty() {
        return Some(false);
    }
    if same_folder(Path::new(&a.folder), Path::new(&b.folder)) {
        return Some(true);
    }
    Some(crate::paths::Real::of(&a.ini_dir()).ok()? == crate::paths::Real::of(&b.ini_dir()).ok()?)
}

fn install_process(server: &Server) -> Option<u32> {
    process::possibly_running(&server.server_exe()).or_else(|| process::possibly_running(&server.win64().join("AsaApiLoader.exe")))
}

/// True when an install at `folder` would share files with the server folder `held`: the same folder,
/// or one inside the other.
fn overlaps(held: &str, folder: &Path) -> bool {
    !held.trim().is_empty()
        && (same_folder(Path::new(held), folder) || contains_folder(Path::new(held), folder) || contains_folder(folder, Path::new(held)))
}

/// Every folder a server keeps files in: its install, where its backups really go, and its cluster
/// data, as its launch line places it.
pub(crate) fn data_folders(s: &Server) -> Vec<PathBuf> {
    let (mut folders, others) = start_folders(s);
    folders.extend(others);
    folders
}

/// As `data_folders`, in two: those a start of the server writes (its install, saves and settings),
/// then its backups and cluster data.
fn start_folders(s: &Server) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let set = |path: &str| !path.trim().is_empty();
    let mut folders = Vec::new();
    if set(&s.folder) {
        folders.push(PathBuf::from(&s.folder));
        folders.push(s.saves_dir());
        if s.safe_map() {
            folders.push(s.saves_dir().join(format!("{}.ark", s.map)));
        }
        folders.push(s.save_games_dir());
        folders.push(s.ini_dir());
    }
    let writes = std::mem::take(&mut folders);
    // Even backups next to the saves count on their own, as the saves folder can be a junction elsewhere.
    if set(&s.folder) || set(&s.backup_dir) {
        folders.push(s.backups_dir());
    }
    let (id, cluster) = crate::launch::cluster_place(s);
    if set(&cluster.to_string_lossy()) {
        let clusters = cluster.join("clusters");
        // Its own cluster's folder too, where backups take it from, as that can be a junction elsewhere.
        if set(&id) && crate::config::single_folder(&id) {
            folders.push(clusters.join(&id));
        }
        folders.push(clusters);
    }
    (writes, folders)
}

/// Whether deleting `folder` would take files another server uses: its install sits in or around it,
/// or its backups or cluster data are inside it, as `data_folders` has them. Each is checked as written
/// and on disk, so a junction can't hide one. If a check fails the target stays intact.
fn shares_files(others: &[Server], folder: &str) -> (bool, Vec<String>) {
    let target = Path::new(folder);
    let mut unchecked = Vec::new();
    let Ok(real) = crate::paths::Real::of(target) else {
        return (true, vec![format!("{folder} couldn't be checked on disk")]);
    };
    let mut on_disk = |s: &Server, path: &Path, relation: fn(&crate::paths::Real, &crate::paths::Real) -> bool| {
        crate::paths::Real::of(path)
            .map(|path| relation(&path, &real))
            .unwrap_or_else(|error| {
                unchecked.push(format!(
                    "{}'s folder {} couldn't be checked ({error}), so the files were kept",
                    s.name,
                    path.display()
                ));
                true
            })
    };
    let shared = others.iter().any(|s| {
        let install =
            !s.folder.trim().is_empty() && (overlaps(&s.folder, target) || on_disk(s, Path::new(&s.folder), |a, b| a.overlaps(b)));
        install
            || data_folders(s)
                .iter()
                .filter(|path| path.as_os_str() != s.folder.as_str())
                .any(|path| contains_folder(target, path) || contains_folder(path, target) || on_disk(s, path, |a, b| a.overlaps(b)))
    });
    (shared, unchecked)
}

/// What the console should say after an automatic mod reset, if anything: why nothing was deleted, or
/// how many folders couldn't be, as files in use keep a folder, so old files would still be loaded.
fn reset_note(reset: Result<(usize, usize), String>, refused: &str) -> Option<String> {
    match reset {
        Err(why) => Some(format!("{refused} {why}")),
        Ok((_, 0)) => None,
        Ok((removed, left)) => Some(format!(
            "Removed {removed} mod folders for fresh downloads, but {left} couldn't be deleted, perhaps as their files are in use"
        )),
    }
}

/// A file check always goes to Steam, because that's the point of it. Otherwise a download holding
/// the latest build is good however old, and only when Steam gives no answer does its age decide.
fn can_reuse_download(downloaded: Option<Instant>, held: Option<&str>, latest: Option<&str>, validate: bool) -> bool {
    if validate {
        return false;
    }
    match latest {
        Some(_) => held == latest,
        None => downloaded.is_some_and(|at| at.elapsed() < CACHE_REUSE),
    }
}

/// The longest an update waits for the other servers on its install to stop: one still counting down
/// gets what is left of its countdown, then as long as a save and exit may take.
fn install_wait(countdown_left: Option<u32>) -> Duration {
    Duration::from_secs(u64::from(countdown_left.unwrap_or(0))) + GRACEFUL_TIMEOUT + waits().save_journal_wait
}

/// What one update asks for: whether SteamCMD checks every file, whether the shared download has to go
/// to Steam again rather than be reused, and whether Smart Copy may leave files that look the same.
/// "Check all files on every update" counts as a file check for all three, except that a shared download
/// already fetched or checked with Steam's file check this session needn't be checked again.
fn update_checks(asked: bool, always: bool, smart_copy: bool, cache_validated: bool) -> (bool, bool, bool) {
    let validate = asked || always;
    (validate, asked || (always && !cache_validated), smart_copy && !validate)
}

fn repair_copy_mode(smart: bool, rolled_back: bool, repair_mark: bool) -> bool {
    smart && !rolled_back && !repair_mark
}

/// Whole seconds from `now` to `end`, rounded up, so a countdown never reads 0 before the time is up.
fn seconds_until(end: Instant, now: Instant) -> u32 {
    let left = end.saturating_duration_since(now);
    u32::try_from(left.as_secs() + u64::from(left.subsec_nanos() > 0)).unwrap_or(u32::MAX)
}

/// Lines up an update once, so pressing a button twice doesn't update twice. Asking again with a file
/// check keeps the one place in line but makes it a check. True when the server was already waiting.
fn queue_update(queue: &mut VecDeque<Queued>, index: usize, validate: bool) -> bool {
    if let Some(Queued::Update(_, check)) = queue
        .iter_mut()
        .find(|queued| matches!(queued, Queued::Update(i, _) if *i == index))
    {
        *check |= validate;
        return true;
    }
    queue.push_back(Queued::Update(index, validate));
    false
}

/// What the shared download holds, in words.
fn cache_text(busy: bool, exists: bool, complete: bool, held: Option<&str>, latest: Option<&str>) -> String {
    match held.filter(|_| complete) {
        _ if busy => "Being downloaded or checked now.".to_string(),
        Some(build) if latest.is_some_and(|latest| latest != build) => {
            format!("Holds build {build}. A newer build comes down with the next update.")
        }
        Some(build) => format!("Build {build} is ready to copy to your servers."),
        None if exists => "Not finished. The next update picks up where it left off.".to_string(),
        None => "Nothing downloaded yet.".to_string(),
    }
}

/// What Update all is about to do, in words.
fn update_all_text(updating: usize, current: usize, left_out: usize, shared: bool) -> String {
    let mut text = match updating {
        0 if current > 0 => "Nothing to update.".to_string(),
        0 => "No servers can be updated right now.".to_string(),
        1 => "Updating 1 server.".to_string(),
        _ if shared => format!("Updating {updating} servers from one shared download."),
        _ => format!("Updating {updating} servers."),
    };
    if current > 0 {
        text.push_str(&format!(" {current} already up to date."));
    }
    if left_out > 0 {
        text.push_str(&format!(" {left_out} left out."));
    }
    text
}

/// A timed settings zip in progress; see `Engine::settings_zip_started`.
pub(crate) struct ZipRunning(Arc<Engine>);

impl Drop for ZipRunning {
    fn drop(&mut self) {
        self.0.zip_jobs.fetch_sub(1, Ordering::AcqRel);
    }
}

/// File admission may wait on Windows or a remote drive. A prepared deletion owns this claim but
/// does not modify the server list until the UI commits it.
pub(crate) struct PreparedDeletion {
    server: Server,
    claim: FileClaim,
    identity: crate::paths::FileId,
}

impl PreparedDeletion {
    /// Whether this would delete the folder a preview named: the same path, and the same directory at it.
    pub(crate) fn is_for(&self, folder: &str, identity: &str) -> bool {
        self.server.folder == folder && format!("{:?}", self.identity) == identity
    }
}

/// Counts one download result. True when the cache should be thrown away.
fn cache_needs_reset(failures: &AtomicU32, downloaded: bool) -> bool {
    if downloaded {
        failures.store(0, Ordering::Relaxed);
        return false;
    }
    // The count starts again, so a slow link gets to keep what it manages to download.
    let reset = failures.fetch_add(1, Ordering::Relaxed) + 1 >= CACHE_FAILURES_BEFORE_RESET;
    if reset {
        failures.store(0, Ordering::Relaxed);
    }
    reset
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum ToolsState {
    #[default]
    Off,
    Listening,
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolTone {
    Good,
    Bad,
    Warn,
}

#[derive(Clone, Debug)]
pub struct ToolEvent {
    pub at: DateTime<Local>,
    pub text: String,
    pub tone: ToolTone,
}

#[derive(Clone, Default)]
#[cfg_attr(not(windows), allow(dead_code))]
pub struct ToolsStatus {
    pub state: ToolsState,
    pub clients: Vec<String>,
    pub last_request: Option<(DateTime<Local>, String)>,
    // shortcut: in-memory activity, use the hub log for records across restarts.
    pub recent: VecDeque<ToolEvent>,
    /// Client names that were let in this run, least recently seen first, and when each last was. At most 32.
    pub(crate) seen: VecDeque<(String, Instant)>,
    /// Moved on each time listening ends, so a request let in before can't note its client after.
    pub(crate) cycle: u64,
    /// "Connected" notices given this run.
    pub(crate) notices: usize,
}

type RconLinks = HashMap<(SocketAddr, String), Arc<Mutex<Rcon>>>;

pub struct Engine {
    #[cfg(feature = "desktop")]
    pub(crate) offsite: crate::offsite::Service,
    pub(crate) backup_line: Arc<backup_line::BackupLine>,
    pub config: Mutex<Config>,
    pub live: Mutex<Vec<Live>>,
    #[cfg_attr(not(feature = "desktop"), allow(dead_code))]
    api_health: Mutex<api_health::Monitor>,
    api_ahead: Mutex<api_health::Ahead>,
    pub toasts: Mutex<VecDeque<crate::notices::Toast>>,
    /// What the bell in the title bar lists, kept even while the window is minimised.
    pub notices: Mutex<crate::notices::Notices>,
    check_issues: Mutex<Arc<[crate::checks::Issue]>>,
    import_progress: Mutex<Option<&'static str>>,
    #[cfg(test)]
    before_import: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    pub tools: Mutex<ToolsStatus>,
    pub tools_seen: AtomicU64,
    pub(crate) events: Mutex<crate::ipc::EventRing>,
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) tool_limits: Mutex<crate::ipc::RateLimits>,
    /// Where the notices are kept, once an earlier run's are back.
    notices_file: Mutex<Option<PathBuf>>,
    mod_imports: Mutex<HashMap<String, &'static str>>,
    /// Active restore or undo-restore jobs on the host, by server endpoint.
    restores: Mutex<HashMap<String, Arc<AtomicBool>>>,
    /// Active backup player searches on the host, by server endpoint and token.
    backup_searches: Mutex<HashMap<String, HashMap<u64, Arc<AtomicBool>>>>,
    pub public_ip: Mutex<Option<String>>,
    pub bot_status: Mutex<String>,
    pub bot_app_id: Mutex<String>,
    /// A server the user tried to stop whose console didn't answer, waiting for their decision.
    pub(crate) no_rcon: Mutex<Option<RunKey>>,
    /// The clusters Update all was pressed for (None is every server), once Steam has said which build is the newest,
    /// and when it did.
    pub(crate) update_all_ask: Mutex<Vec<(Option<String>, Instant)>>,
    pub(crate) next_unseal: Mutex<Option<Instant>>,
    pub(crate) unsealing: AtomicBool,
    /// The server ids and passwords `retry_sealed` has said differ.
    unseal_told: Mutex<HashSet<(String, &'static str)>>,
    pub(crate) update_checking: AtomicBool,
    /// When Steam was last asked for the latest build, and its answer.
    pub(crate) latest_build: Mutex<Option<(Instant, Option<String>)>>,
    pub(crate) steam_app_info: Mutex<Option<(Instant, String)>>,
    stale_steam_updates: Mutex<HashMap<(String, String), String>>,
    pub(crate) web_builds: Mutex<crate::web::BuildCache>,
    /// What the official network status page says, and when it was read.
    pub(crate) official_status: Mutex<Option<(String, Instant)>>,
    pub(crate) steamcmd_setup: AtomicBool,
    /// Auto update fetches a missing SteamCMD once per run, so a failing download can't repeat all day.
    steamcmd_tried: AtomicBool,
    /// Keeps settings saves in order, so an older copy can't land after a newer one.
    pub(crate) save_lock: Mutex<()>,
    save_wanted: AtomicBool,
    /// The newest folder change asked for, by server id. Changes are checked on workers, and an older
    /// one finishing last must not win.
    folder_tickets: Mutex<HashMap<String, u64>>,
    /// Folder changes still being checked on workers, so closing can wait for them before the last save.
    folder_jobs: AtomicU32,
    /// Timed settings zips being written on workers, so closing doesn't cut one short.
    zip_jobs: AtomicU32,
    /// Copies of game settings to several servers, so closing waits for all of one.
    copy_jobs: AtomicU32,
    /// Why the newest folder change of a server was refused, by server id, until it is taken or a change lands.
    folder_failures: Mutex<HashMap<String, String>>,
    saver_busy: AtomicBool,
    /// The turn on the settings files that a game settings page save, a bot upload and a tool edit take for
    /// their write and queue change. Kept per engine, so tests running side by side don't share it.
    pub(crate) ini_turn: Mutex<()>,
    edits: Arc<edits::Edits>,
    /// Called right before the window waits for `ini_turn`.
    #[cfg(test)]
    pub(crate) before_turn: Mutex<Option<Box<dyn FnMut() + Send>>>,
    /// Makes every settings save fail, so tests can see what a full or locked disk does.
    #[cfg(test)]
    pub(crate) fail_saves: AtomicBool,
    /// As if Windows were ending the session.
    #[cfg(test)]
    pub(crate) pretend_session_ending: AtomicBool,
    #[cfg(test)]
    pub(crate) pretend_supervise_disk: Mutex<Option<crate::supervise::TestDisk>>,
    #[cfg(test)]
    pub(crate) pretend_supervise_globals: Mutex<Option<crate::supervise::TestGlobalStep>>,
    /// Runs before each scheduler pass, so a test can stall the scheduler with every lock free.
    #[cfg(test)]
    pub(crate) pretend_scheduler_stall: Mutex<Option<crate::supervise::TestGlobalStep>>,
    #[cfg(test)]
    pub(crate) pretend_supervise_ended: Mutex<HashSet<String>>,
    /// How many threads the supervisor has made, to see that it reuses them.
    #[cfg(test)]
    pub(crate) supervise_threads: std::sync::atomic::AtomicUsize,
    /// How many of them have ended, to see that one let go is really gone.
    #[cfg(test)]
    pub(crate) supervise_ended: Arc<std::sync::atomic::AtomicUsize>,
    /// When Windows was first seen ending the session, and whether its never ending has been told.
    session_end_seen: Mutex<Option<(Instant, bool)>>,
    /// How often `session_ending` was asked, to see that something waits on it.
    #[cfg(test)]
    session_asked: AtomicU32,
    #[cfg(test)]
    pretend_today: Mutex<Option<NaiveDate>>,
    #[cfg(test)]
    test_settings_target: Mutex<Option<PathBuf>>,
    /// One logged-in console connection per server address and password, kept while it works.
    rcon_links: Mutex<RconLinks>,
    /// Servers in a group restart that are still stopping.
    pub(crate) pending_restarts: Mutex<Vec<usize>>,
    /// Update all's running servers waiting for their turn. One worker takes them, however often it's pressed.
    update_line: Mutex<UpdateLine>,
    /// The servers, by id, whose stop an Update all turn began. Taken out of the line after that, by
    /// itself, one still starts again, as nothing else would bring it back.
    turn_stops: Mutex<HashSet<String>>,
    /// The verified release left by this session's most recent update to each install.
    updated_installs: Mutex<HashMap<String, (Instant, steam::BranchRelease)>>,
    /// Whose scheduled restart has the turn: the server's id (its folder when it has none), when it began, and when it came back up.
    pub(crate) restart_hold: Mutex<Option<(String, Instant, Option<Instant>)>>,
    pub missing_certs: Mutex<Vec<String>>,
    /// A newer version of this app, found by the hourly check.
    pub app_update: Mutex<Option<crate::appupdate::Release>>,
    pub(crate) app_checks: Mutex<crate::supervise::AppCheckClock>,
    /// When players seen in the logs were first left unsaved; written together at most every 30 s.
    pub(crate) players_unsaved: Mutex<Option<Instant>>,
    /// When Keep running last started a server, so it starts them one after another.
    pub(crate) last_auto_start: Mutex<Option<Instant>>,
    /// Latest available bytes for the queue display. MAX means the host did not report it.
    pub(crate) start_available: AtomicU64,
    /// Waiting starts share a short-lived memory sample. Admission always takes a fresh one.
    start_sampled: Mutex<Option<(Instant, startup::Headroom)>>,
    #[cfg(not(test))]
    start_cpu: Mutex<startup::CpuWindow>,
    start_cpu_limit: AtomicU32,
    startup_history: startup_history::History,
    startup_review: startup_review::History,
    pub(crate) queue: Mutex<VecDeque<Queued>>,
    /// Who waits for a queued update of the server with this id to end, to say how it went.
    pub(crate) update_waiters: Mutex<Vec<(String, mpsc::Sender<bool>)>>,
    // Bound to Queued::Update under the queue lock, independently of starts of the same server.
    pub(crate) update_auth: Mutex<HashMap<String, RestartAuth>>,
    /// Those waiting on the update an update restart lines up (`Queued::UpdateStart`), kept apart from
    /// plain updates, each bound to the one hand-off it came with.
    pub(crate) restart_waiters: Mutex<RestartWaiters>,
    pub(crate) next_queue_run: Mutex<Option<Instant>>,
    pub(crate) queue_busy: AtomicBool,
    pub(crate) next_ip_check: Mutex<Option<Instant>>,
    /// What Epic calls players with no history here. `None` means Epic has no name for them.
    pub eos_names: Mutex<std::collections::HashMap<String, Option<String>>>,
    pub(crate) names_busy: AtomicBool,
    pub(crate) listing_busy: AtomicBool,
    /// The answer to Test connection: the inner `None` means Epic is still being asked.
    pub eos_test: Mutex<Option<Option<Result<String, String>>>>,
    /// Ports that servers left running by the last session still ask for live settings on.
    pub(crate) old_ports: Mutex<Vec<u16>>,
    cache_failures: AtomicU32,
    /// When it was last worked out whether the shared download can be used, from what, and the answer.
    cache_overlap: Mutex<Option<CacheOverlap>>,
    /// When downloads of the shared download failed in the last day, since one worked.
    downloads_failed: Mutex<Vec<Instant>>,
    /// SteamCMD got as far as the files of the shared download, in the run now or just over.
    cache_reached: AtomicBool,
    cache_downloaded: Mutex<Option<(PathBuf, String, Instant)>>,
    /// The shared download was last fetched or checked with Steam's file check, which "Check all
    /// files on every update" can then rely on. Kept only while the app is open.
    /// Which download (its folder, and the build it then held) that was, as changing the servers folder
    /// picks another download and a new build replaces what was checked.
    cache_validated: Mutex<Option<(PathBuf, Option<String>)>>,
    /// Read from disk, so kept for a moment rather than read on every frame.
    cache_status: Mutex<Option<(Instant, String)>>,
    cache_status_busy: AtomicBool,
    player_lists: Arc<PlayerListQueue>,
    /// Set after a list edit or copy, so the Players page rereads the files.
    pub(crate) bans_changed: AtomicBool,
    /// Set while the cache is being deleted or checked, which updates have to wait for.
    pub(crate) cache_busy: AtomicBool,
    /// Calls off a download running in the background, which has no job on screen to cancel.
    fetch_cancel: AtomicBool,
    fetch_began: Mutex<Option<Instant>>,
    /// Only one server program is read at a time, because each one is large.
    pub(crate) version_busy: AtomicBool,
    /// One mod update check at a time, so servers with the same mods share one CurseForge answer.
    pub(crate) mod_checking: AtomicBool,
    /// Counts each finished pass of the scheduler, so a watchdog can tell it is still turning.
    pub(crate) scheduler_beats: AtomicU64,
    /// Each running server's players, CPU and memory over time, for the history charts.
    pub(crate) history: crate::history::History,
    /// Set on an engine that only holds a desktop's copy of another Hub's profiles (`host_runtime::mirror`). It
    /// then starts, updates, backs up and works on no files at all, whatever asks it to, as its servers' folders
    /// are another machine's.
    client_copy: AtomicBool,
}

/// Servers held for file work and released on drop.
pub(crate) struct Sharing<'a> {
    engine: &'a Engine,
    held: Vec<usize>,
}

impl std::ops::Deref for Sharing<'_> {
    type Target = [usize];
    fn deref(&self) -> &[usize] {
        &self.held
    }
}

impl Drop for Sharing<'_> {
    fn drop(&mut self) {
        self.engine.release_all(&self.held);
    }
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Resolves a permanent server endpoint ID to its current list index.
/// Unlike `Config::find_endpoint`, empty strings and legacy numeric aliases never match.
pub(super) fn endpoint_index(config: &Config, endpoint: &str) -> Option<usize> {
    if endpoint.is_empty() {
        return None;
    }
    config.servers.iter().position(|s| s.endpoint == endpoint)
}

/// Update all skips current installations. A requested restart must still
/// happen on a current build and retain the operator's warning and reason.
#[derive(Clone, Debug, PartialEq, Eq)]
enum TurnPlan {
    Update(u32),
    Restart {
        update: bool,
        countdown: Option<u32>,
        reason: String,
    },
}

impl TurnPlan {
    fn merge(&mut self, request: &Self) -> bool {
        let next = match (request, &*self) {
            (Self::Restart { countdown, reason, .. }, _) | (_, Self::Restart { countdown, reason, .. }) => Self::Restart {
                update: self.updates() || request.updates(),
                countdown: *countdown,
                reason: reason.clone(),
            },
            _ => return false,
        };
        if *self == next {
            return false;
        }
        *self = next;
        true
    }

    fn updates(&self) -> bool {
        !matches!(self, Self::Restart { update: false, .. })
    }
}

type TurnMember = (usize, String, TurnPlan);

#[derive(Debug, PartialEq, Eq)]
enum DownloadStage {
    Ready,
    Busy,
    Cancelled,
    Retry,
    Failed,
}

/// One worker owns rolling updates and restarts across all clusters.
#[derive(Default)]
struct UpdateLine {
    waiting: VecDeque<TurnMember>,
    working: bool,
    /// Set while one installation is updated before the others.
    first: Option<FirstInstall>,
}

/// One installation of Update all goes first, and the others follow once it is ready for players.
#[derive(Default)]
struct FirstInstall {
    /// Stopped servers whose queued updates wait for it too, by endpoint.
    stopped: Vec<String>,
    /// The server the others wait for, once its update went in.
    trying: Option<String>,
}

/// Why the updates still waiting in Update all's line are called off.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LineEnd {
    Cancelled,
    Download,
    Backup,
    /// The first installation didn't come up on the new build.
    First,
}

/// Lets the next Update all start a worker again if this one panics. A worker that ends normally has
/// already given up the line, in the same hold that found it empty; doing that again here could take
/// the line from a worker started since, and let a third start beside it.
struct LineWorker<'a>(&'a Engine);

impl Drop for LineWorker<'_> {
    fn drop(&mut self) {
        if thread::panicking() {
            // Release the markers and permissions owned by queued turns
            // atomically. Already-started stops still need their return jobs.
            let mut pending = lock(&self.0.pending_restarts);
            let mut line = lock(&self.0.update_line);
            for (index, id, _) in line.waiting.drain(..) {
                pending.retain(|i| *i != index);
                self.0.clear_restart_auth(&id);
            }
            line.working = false;
            line.first = None;
        }
    }
}

/// Which install a folder is, worked out once: the same answer `same_folder` gives for two folders.
fn folder_key(folder: &str) -> String {
    let path = Path::new(folder);
    std::fs::canonicalize(path).map_or_else(
        |_| tidy_path(&std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())),
        |real| tidy_path(&real),
    )
}

/// Whether these folders are more than one install.
pub(crate) fn several_installs(folders: &[String]) -> bool {
    let first = folders.first().map(|folder| folder_key(folder));
    folders.iter().skip(1).any(|folder| Some(folder_key(folder)) != first)
}

/// Clears a server's flag when dropped, even by a panic, wherever the server now is in the list.
pub(crate) struct ClearFlag<'a>(&'a Engine, usize, String, fn(&mut Live));

impl Drop for ClearFlag<'_> {
    fn drop(&mut self) {
        let config = self.0.config();
        let index = if self.2.is_empty() {
            Some(self.1)
        } else {
            config.servers.iter().position(|s| s.endpoint == self.2)
        };
        if let Some(entry) = self.0.live().get_mut(index.unwrap_or(usize::MAX)) {
            self.3(entry);
        }
    }
}

fn turn_idle() -> Duration {
    #[cfg(test)]
    if let Some(idle) = tests::TURN_IDLE.get() {
        return idle;
    }
    UPDATE_TURN_IDLE
}

fn can_change_mod_list(config: &Config, live: &[Live], index: usize, unlocked: Option<&str>) -> bool {
    live.get(index).is_some_and(|entry| match entry.state {
        State::Stopped => true,
        State::Running | State::Starting | State::Stopping => {
            !config.lock_while_running || unlocked == Some(config.servers[index].endpoint.as_str())
        }
        _ => false,
    })
}

/// How long until the next timed backup: a period after the newest backup (none due yet, or at
/// once when that has passed), so the clock carries over this app restarting. With no backup
/// yet, or one dated ahead of the clock, a whole period from now.
pub(crate) fn backup_wait(last: Option<DateTime<Local>>, now: DateTime<Local>, period: Duration) -> Duration {
    last.and_then(|last| (now - last).to_std().ok())
        .map_or(period, |since| period.saturating_sub(since))
}

/// A server's map and backup folder, which the timed backup schedule follows.
pub(crate) type BackupTarget = (String, PathBuf);

/// A new token for one look for the newest backup.
pub(crate) fn next_scan_token() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Hands a finished look for the newest backup to the server still waiting on `token`, wherever it
/// now is in the list. A look no server waits on any more (removed, or its map or folder changed)
/// is dropped. Returns whether it was taken.
pub(crate) fn deliver_backup_scan(live: &mut [Live], token: u64, found: (BackupTarget, Option<DateTime<Local>>)) -> bool {
    let Some(entry) = live.iter_mut().find(|entry| entry.backup_scan == Some(token)) else {
        return false;
    };
    entry.backup_scan = None;
    entry.backup_scanned = Some(found);
    true
}

/// How long a due timed backup waits for a server younger than BACKUP_AFTER_START: until it has
/// run that long. None takes it now.
pub(crate) fn backup_grace_wait(age: Option<Duration>) -> Option<Duration> {
    age.filter(|age| *age < BACKUP_AFTER_START).map(|age| BACKUP_AFTER_START - age)
}

/// The console address in `binds`, as its server was launched with it.
fn rcon_addr(binds: &launch::Effective) -> Option<SocketAddr> {
    (binds.rcon_host(), binds.rcon_port).to_socket_addrs().ok()?.next()
}

fn world_stamp(world: &Path) -> Option<SystemTime> {
    fs::metadata(world).and_then(|m| m.modified()).ok()
}

/// Whether the game keeps its journal beside `world`, as it does while it saves. One that can't be read counts.
fn save_under_way(world: &Path) -> bool {
    fs::metadata(world.with_extension("ark-journal")).map_or_else(|e| e.kind() != io::ErrorKind::NotFound, |_| true)
}

/// Which binds a server's console is reached by: those of the run being followed, while its process
/// is, as a change to the settings or launch options only takes effect at the next start; otherwise
/// what its launch line would give now.
pub(crate) fn launched_binds(run: Option<&launch::Effective>, running: bool, server: &Server) -> launch::Effective {
    run.filter(|_| running).cloned().unwrap_or_else(|| launch::effective(server))
}

/// A console error, saying too when the address tried was only guessed from the settings.
fn guessed_note(binds: &launch::Effective, error: String) -> String {
    if binds.guessed {
        format!("{error} (tried {}:{}, guessed from the settings, as the running server's command line couldn't be read; restarting it from this app fixes that)", binds.rcon_host(), binds.rcon_port)
    } else {
        error
    }
}

/// Stands in for "no end": a server with this pause waits until something starts it.
pub(crate) const UNTIL_NEXT_START: Duration = Duration::from_secs(10 * 365 * 24 * 60 * 60);
const FAILED_START_WAIT: Duration = Duration::from_secs(20 * 60);

impl Engine {
    /// `supervise` runs the schedules and auto-start; a screenshot run leaves it off.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn new(config: Config, supervise: bool) -> Arc<Self> {
        Self::new_with(config, supervise, &crate::supervise::Adoption::default())
    }

    /// As `new`, with adoption of running servers cut short when `adoption` is told to stop. A host
    /// whose adoption was cut short starts no scheduler or other background work, as it is about to close.
    pub(crate) fn new_with(mut config: Config, supervise: bool, adoption: &crate::supervise::Adoption) -> Arc<Self> {
        config.inherit_storage();
        for server in &mut config.servers {
            server.fix_live_settings();
        }
        let skipped_wipes = std::mem::take(&mut config.skipped_wipes);
        let countdowns_were_silent = std::mem::take(&mut config.countdowns_were_silent);
        let startup_history =
            startup_history::History::open((supervise && !config.no_save && !cfg!(test)).then(|| data_dir().join("startup-history.json")));
        let (now, opened) = (Local::now().timestamp(), Instant::now());
        let held_builds_changed = config.settle_held_builds(now, FIRST_WAIT.as_secs() as i64);
        let live = config
            .servers
            .iter()
            .map(|server| {
                let held = config.held_builds.get(&server.endpoint);
                let mut entry = Live {
                    first_wait: held.map(|held| FirstWait::of(held, opened, now)),
                    ..Live::default()
                };
                startup_history.restore(server, &mut entry);
                entry
            })
            .collect();
        let engine = Arc::new(Self {
            #[cfg(feature = "desktop")]
            offsite: Default::default(),
            backup_line: Default::default(),
            startup_history,
            startup_review: startup_review::History::open_for_servers(
                (supervise && !config.no_save && !cfg!(test)).then(|| data_dir().join("startup-review.json")),
                &config.servers,
            ),
            config: Mutex::new(config),
            live: Mutex::new(live),
            api_health: Mutex::default(),
            api_ahead: Mutex::default(),
            toasts: Mutex::new(VecDeque::new()),
            notices: Mutex::new(crate::notices::Notices::default()),
            check_issues: Mutex::default(),
            import_progress: Mutex::default(),
            #[cfg(test)]
            before_import: Mutex::default(),
            tools: Mutex::default(),
            tools_seen: AtomicU64::new(0),
            events: Mutex::default(),
            tool_limits: Mutex::default(),
            notices_file: Mutex::new(None),
            mod_imports: Mutex::default(),
            restores: Mutex::default(),
            backup_searches: Mutex::default(),
            public_ip: Mutex::new(None),
            bot_status: Mutex::new("Not connected".into()),
            bot_app_id: Mutex::new(String::new()),
            no_rcon: Mutex::new(None),
            update_all_ask: Mutex::default(),
            next_unseal: Mutex::new(None),
            unsealing: AtomicBool::new(false),
            unseal_told: Mutex::new(HashSet::new()),
            update_checking: AtomicBool::new(false),
            latest_build: Mutex::new(None),
            steam_app_info: Mutex::new(None),
            stale_steam_updates: Mutex::default(),
            web_builds: Mutex::new(crate::web::BuildCache::default()),
            official_status: Mutex::new(None),
            steamcmd_setup: AtomicBool::new(false),
            steamcmd_tried: AtomicBool::new(false),
            save_lock: Mutex::new(()),
            save_wanted: AtomicBool::new(false),
            folder_tickets: Mutex::new(HashMap::new()),
            folder_jobs: AtomicU32::new(0),
            zip_jobs: AtomicU32::new(0),
            copy_jobs: AtomicU32::new(0),
            folder_failures: Mutex::new(HashMap::new()),
            saver_busy: AtomicBool::new(false),
            ini_turn: Mutex::new(()),
            edits: Arc::default(),
            #[cfg(test)]
            before_turn: Mutex::new(None),
            #[cfg(test)]
            fail_saves: AtomicBool::new(false),
            #[cfg(test)]
            pretend_session_ending: AtomicBool::new(false),
            #[cfg(test)]
            pretend_supervise_disk: Mutex::new(None),
            #[cfg(test)]
            pretend_supervise_globals: Mutex::new(None),
            #[cfg(test)]
            pretend_scheduler_stall: Mutex::new(None),
            #[cfg(test)]
            pretend_supervise_ended: Mutex::default(),
            #[cfg(test)]
            supervise_threads: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            supervise_ended: Arc::default(),
            session_end_seen: Mutex::new(None),
            #[cfg(test)]
            session_asked: AtomicU32::new(0),
            #[cfg(test)]
            pretend_today: Mutex::new(None),
            #[cfg(test)]
            test_settings_target: Mutex::new(None),
            rcon_links: Mutex::new(HashMap::new()),
            pending_restarts: Mutex::new(Vec::new()),
            update_line: Mutex::new(UpdateLine::default()),
            turn_stops: Mutex::new(HashSet::new()),
            updated_installs: Mutex::new(HashMap::new()),
            restart_hold: Mutex::new(None),
            missing_certs: Mutex::new(Vec::new()),
            app_update: Mutex::new(None),
            app_checks: Mutex::default(),
            players_unsaved: Mutex::new(None),
            last_auto_start: Mutex::new(None),
            start_available: AtomicU64::new(u64::MAX),
            start_sampled: Mutex::new(None),
            #[cfg(not(test))]
            start_cpu: Mutex::default(),
            start_cpu_limit: AtomicU32::new(crate::config::MAX_ROLLING_STOPS),
            queue: Mutex::new(VecDeque::new()),
            update_waiters: Mutex::new(Vec::new()),
            update_auth: Mutex::new(HashMap::new()),
            restart_waiters: Mutex::default(),
            next_queue_run: Mutex::new(None),
            queue_busy: AtomicBool::new(false),
            next_ip_check: Mutex::new(None),
            eos_names: Mutex::new(std::collections::HashMap::new()),
            names_busy: AtomicBool::new(false),
            listing_busy: AtomicBool::new(false),
            eos_test: Mutex::new(None),
            old_ports: Mutex::new(Vec::new()),
            cache_failures: AtomicU32::new(0),
            cache_overlap: Mutex::new(None),
            downloads_failed: Mutex::new(Vec::new()),
            cache_reached: AtomicBool::new(false),
            cache_downloaded: Mutex::new(None),
            cache_validated: Mutex::new(None),
            cache_status: Mutex::new(None),
            cache_status_busy: AtomicBool::new(false),
            player_lists: Arc::default(),
            bans_changed: AtomicBool::new(false),
            cache_busy: AtomicBool::new(false),
            fetch_cancel: AtomicBool::new(false),
            fetch_began: Mutex::new(None),
            version_busy: AtomicBool::new(false),
            mod_checking: AtomicBool::new(false),
            scheduler_beats: AtomicU64::new(0),
            history: Default::default(),
            client_copy: AtomicBool::new(false),
        });
        if countdowns_were_silent {
            let text = "Countdowns had neither server chat nor broadcast on, so players saw nothing before a restart. Server chat is on now. Change it under Stop options.";
            engine.notify(None, crate::notices::Tone::Info, text);
        }
        // Nobody may be there when the app opens on the day of a wipe.
        for index in skipped_wipes {
            let next = engine.server(index).and_then(|s| s.next_wipe).unwrap_or_default();
            engine.fail(
                Some(index),
                &format!("Earlier settings were brought back with a scheduled wipe due in them. It was left out and is now set for {next}"),
            );
        }
        if supervise {
            engine.adopt_running_with(adoption);
            engine.know_down_marks();
            if adoption.cancelled() {
                return engine;
            }
            if held_builds_changed {
                engine.save_soon();
            }
            engine.check_certificates();
            let (clearing, opened) = (engine.clone(), SystemTime::now());
            thread::spawn(move || clearing.clear_stale_copies(opened));
            let status = engine.clone();
            thread::spawn(move || {
                status.warn_shared_settings();
                let mut misses = 0;
                loop {
                    status.refresh_official_status(&mut misses);
                    thread::sleep(official::OFFICIAL_STATUS_EVERY);
                }
            });
            let worker = Arc::downgrade(&engine);
            thread::spawn(move || crate::supervise::Supervisor::default().run(worker));
        }
        engine
    }

    /// Names the profiles that use one set of server settings files, as only one of them can run at a
    /// time. Such a pair can only come from an older version's settings or an import.
    fn warn_shared_settings(&self) {
        let servers = self.config().servers.clone();
        for (i, a) in servers.iter().enumerate() {
            for b in servers[i + 1..].iter().filter(|b| same_start_settings(a, b) == Some(true)) {
                self.notify(None, crate::notices::Tone::Bad, &format!("{} and {} use the same server settings files, so only one of them can run at a time, and a restart of one is refused while the other is up. Give each its own install folder.", a.name, b.name));
            }
        }
    }

    /// The window waits on this and `live` to draw, so neither may be held across disk, process or
    /// network work: copy out, let go, then do it. A slow hold is written to the app log.
    #[track_caller]
    pub fn config(&self) -> crate::hang::Held<'_, Config> {
        crate::hang::take(&self.config, 0, std::panic::Location::caller())
    }

    #[track_caller]
    pub fn live(&self) -> crate::hang::Held<'_, Vec<Live>> {
        crate::hang::take(&self.live, 1, std::panic::Location::caller())
    }

    /// Nothing collects these while the window is minimised, and only the newest are ever shown.
    pub fn toast(&self, text: impl Into<String>) {
        let text = text.into();
        if crate::notices::sounds_failed(&text) {
            self.toast_error(text);
        } else {
            self.toast_only_with(crate::notices::Tone::Good, text);
        }
    }

    /// Failures stay in the notifications, regardless of how the message is worded.
    pub fn toast_error(&self, text: impl Into<String>) {
        self.fail(None, &text.into());
    }

    /// A toast that isn't kept in the notifications, for when the caller adds a fuller one itself.
    pub fn toast_only(&self, text: impl Into<String>) {
        let text = text.into();
        let tone = if crate::notices::sounds_failed(&text) {
            crate::notices::Tone::Bad
        } else {
            crate::notices::Tone::Good
        };
        self.toast_only_with(tone, text);
    }

    pub fn toast_only_with(&self, tone: crate::notices::Tone, text: impl Into<String>) {
        let mut toasts = lock(&self.toasts);
        toasts.push_back(crate::notices::Toast { tone, text: text.into() });
        if toasts.len() > WAITING_TOASTS {
            toasts.pop_front();
        }
    }

    /// Marks this engine as a desktop's copy of another Hub's profiles. It can't be undone.
    #[cfg(feature = "desktop")]
    pub(crate) fn hold_only_a_copy(&self) {
        self.client_copy.store(true, Ordering::SeqCst);
    }

    /// Refused on a desktop's copy of another Hub, whose servers' folders and processes are that machine's.
    pub(crate) fn refuse_on_client_copy(&self) -> Result<(), String> {
        if self.client_copy.load(Ordering::SeqCst) {
            return Err("This window only shows another Hub's servers, so nothing is done to them on this PC.".into());
        }
        Ok(())
    }

    pub fn server(&self, index: usize) -> Option<Server> {
        self.config().servers.get(index).cloned()
    }

    /// The name of another server whose backups land in the same folder as `server`'s, as
    /// `config::backup_sharer` tells, read on disk once the settings are let go, and so asked right
    /// before pruning. `server` is told apart from the others by its id, not `index`, as a server
    /// removed meanwhile would move another into its place. What couldn't be checked goes to its console.
    pub fn shares_backups(&self, index: usize, server: &Server) -> Option<String> {
        let mut others = Vec::new();
        for (i, planned, active) in self.file_profiles() {
            if (server.endpoint.is_empty() && i == index) || (!server.endpoint.is_empty() && server.endpoint == planned.endpoint) {
                continue;
            }
            // A run whose files can't be located is never backed up, so only its planned folder counts.
            for profile in [Some(planned), active.ok().flatten()]
                .into_iter()
                .flatten()
                .filter(|s| !s.folder.trim().is_empty() || !s.backup_dir.trim().is_empty())
            {
                let folder = profile.backups_dir();
                others.push((profile.name, folder));
            }
        }
        let (shared, unchecked) = crate::config::backup_sharer(&server.backups_dir(), &others);
        let at = self.config().servers.iter().position(|s| s.endpoint == server.endpoint);
        // Asked before every prune, so each is said once, until what can't be checked changes.
        let told = at.and_then(|at| {
            self.live()
                .get_mut(at)
                .map(|entry| std::mem::replace(&mut entry.unchecked_sharers, unchecked.clone()) == unchecked)
        });
        if told != Some(true) {
            for line in unchecked {
                match at {
                    Some(at) => self.note(at, line),
                    None => write_app_log("app", &line),
                }
            }
        }
        shared
    }

    /// Where a restore or undo of `server` puts files, with every other server's folders, which a
    /// junction in its own may never lead into.
    /// A cluster folder it shares with them is its own too, so theirs in it are left out, but nothing
    /// else of theirs is, even an install it shares.
    pub fn restore_targets(&self, server: &Server) -> backup::Targets {
        recovery::targets_with_profiles(&self.file_profiles(), server)
    }

    /// How many settings backups `server`, the one at `index`, keeps. All of them while another
    /// server shares its backup folder, as pruning would take that server's too.
    pub fn settings_keep(&self, index: usize, server: &Server) -> usize {
        if self.shares_backups(index, server).is_some() {
            usize::MAX
        } else {
            server.settings_keep_setting()
        }
    }

    /// How many profile backups `server`, the one at `index`, keeps of each player, as `settings_keep`.
    pub fn player_keep(&self, index: usize, server: &Server) -> usize {
        if self.shares_backups(index, server).is_some() {
            usize::MAX
        } else {
            server.player_keep_setting()
        }
    }

    pub(crate) fn note(&self, index: usize, line: impl Into<String>) {
        let line = line.into();
        self.note_as(level_of(&line), index, line);
    }

    pub(crate) fn note_as(&self, level: LogLevel, index: usize, line: String) {
        let name = self.config().servers.get(index).map(|s| s.name.clone()).unwrap_or_default();
        write_app_log_as(level, &name, &line);
        if let Some(live) = self.live().get_mut(index) {
            live.note(line);
        }
    }

    fn set_state(&self, index: usize, state: State) {
        if let Some(live) = self.live().get_mut(index) {
            live.state = state;
        }
    }

    /// Adds to the notifications. `server` is the one it's about, if any. False when the same notice
    /// was added in the last 10 minutes, which then isn't written to the app's log again.
    pub(crate) fn notify(&self, server: Option<&Server>, tone: crate::notices::Tone, text: &str) -> bool {
        let (name, endpoint) = server.map_or(("", ""), |s| (s.name.as_str(), s.endpoint.as_str()));
        let fresh = lock(&self.notices).push(tone, name, endpoint, text);
        if fresh {
            let level = if tone == crate::notices::Tone::Bad {
                LogLevel::Error
            } else {
                LogLevel::Info
            };
            write_app_log_as(level, if name.is_empty() { "app" } else { name }, text);
        }
        fresh
    }

    /// The one route for a failure nobody may be watching for. `text` goes to the bell as a Bad notice,
    /// to hub.log as an Error line, and to a red toast. With a server (`index`), the toast is prefixed
    /// with its name, the line is added to its console and its "Crashes and failures" webhook alert is
    /// sent. The same text again within 10 minutes only toasts and moves the bell entry up, so a failure
    /// that repeats isn't logged or posted every time. Never call it with `config()` or `live()` held.
    /// Returns whether it was posted or logged afresh, so false for such a repeat.
    pub(crate) fn fail(&self, index: Option<usize>, text: &str) -> bool {
        self.report_failure(index, text, true)
    }

    fn report_failure(&self, index: Option<usize>, text: &str, toast: bool) -> bool {
        let server = index.and_then(|index| self.server(index));
        let fresh = self.notify(server.as_ref(), crate::notices::Tone::Bad, text);
        if toast {
            let message = server
                .as_ref()
                .map_or_else(|| text.to_owned(), |server| format!("{}: {text}", server.name));
            self.toast_only_with(crate::notices::Tone::Bad, message);
        }
        let Some((index, server)) = index.zip(server) else {
            return fresh;
        };
        if let Some(entry) = self.live().get_mut(index) {
            entry.note(text);
            entry.last_failure = Some((Local::now(), text.to_owned()));
        }
        self.cover_conflict(&server.endpoint, text);
        if fresh {
            self.alert(&server, Alert::Failed, Some(text), Tone::Leave);
        }
        fresh
    }

    /// As `fail`, once per streak of `what` failing: again only after `worked` says it went right.
    pub(crate) fn fail_once(&self, endpoint: &str, what: &'static str, text: &str) {
        use crate::notices::Tone as NoticeTone;
        let server = {
            let config = self.config();
            let Some(index) = config.servers.iter().position(|server| server.endpoint == endpoint) else {
                return;
            };
            let mut live = self.live();
            let Some(entry) = live.get_mut(index) else { return };
            if !entry.failing.insert(what) {
                return;
            }
            let server = &config.servers[index];
            // The live marker and bell entry change together, including when a recovery races this.
            lock(&self.notices).raise(
                &Self::failure_notice_key(endpoint, what),
                NoticeTone::Bad,
                &server.name,
                endpoint,
                text,
            );
            entry.note(text);
            entry.last_failure = Some((Local::now(), text.to_owned()));
            server.clone()
        };
        write_app_log_as(LogLevel::Error, if server.name.is_empty() { "app" } else { &server.name }, text);
        self.toast_only_with(NoticeTone::Bad, format!("{}: {text}", server.name));
        self.cover_conflict(endpoint, text);
        self.alert(&server, Alert::Failed, Some(text), Tone::Leave);
    }

    /// A start kept back by a waiting edit has a row of its own with a button, so this telling isn't counted again.
    fn cover_conflict(&self, endpoint: &str, text: &str) {
        if text.ends_with(crate::ini_guard::CONFLICT) {
            self.link_notice(endpoint, text, None, true);
        }
    }

    /// Adds to the notice just posted with `text`: the run whose log a click opens, and that a smart check shows the
    /// same cause (`covered`), so the bell counts it once.
    pub(crate) fn link_notice(&self, endpoint: &str, text: &str, log: Option<crate::checks::RunLog>, covered: bool) {
        lock(&self.notices).link(endpoint, text, log, covered);
    }

    pub(crate) fn worked(&self, endpoint: &str, what: &'static str) {
        let config = self.config();
        if let Some(index) = config.servers.iter().position(|server| server.endpoint == endpoint) {
            if let Some(entry) = self.live().get_mut(index) {
                entry.failing.remove(what);
            }
        }
        self.settle_notice(&Self::failure_notice_key(endpoint, what));
    }

    /// `what` holds no colon, so the endpoint is everything after the second one.
    fn failure_notice_key(endpoint: &str, what: &str) -> String {
        format!("{FAILURE_PREFIX}{what}:{endpoint}")
    }

    /// As `notify`, for when the same thing is already written to the app's log another way.
    pub(crate) fn notify_unlogged(&self, server: Option<&Server>, tone: crate::notices::Tone, text: &str) {
        let (name, endpoint) = server.map_or(("", ""), |s| (s.name.as_str(), s.endpoint.as_str()));
        lock(&self.notices).push(tone, name, endpoint, text);
    }

    /// One notice for the condition `key` while it lasts (`Notices::raise`). Logged when it is new or reads differently.
    pub(crate) fn raise_notice(&self, key: &str, server: Option<&Server>, tone: crate::notices::Tone, text: &str) -> bool {
        let (name, endpoint) = server.map_or(("", ""), |s| (s.name.as_str(), s.endpoint.as_str()));
        let fresh = lock(&self.notices).raise(key, tone, name, endpoint, text);
        if fresh {
            let level = if tone == crate::notices::Tone::Bad {
                LogLevel::Error
            } else {
                LogLevel::Info
            };
            // A check quotes typed settings, which can hold a webhook link whose path is its password.
            write_app_log_as(level, if name.is_empty() { "app" } else { name }, &crate::notices::kept_text(text));
        }
        fresh
    }

    /// Removes the notice for `key`, as its condition has passed.
    pub(crate) fn settle_notice(&self, key: &str) -> bool {
        lock(&self.notices).settle(key)
    }

    pub(crate) fn alert(&self, server: &Server, kind: Alert, text: Option<&str>, tone: Tone) {
        use crate::history::Kind;
        let marker = match kind {
            Alert::Stopping => Some(Kind::Stopping),
            Alert::Updating => Some(Kind::Update),
            Alert::NotResponding => Some(Kind::Unresponsive),
            _ => None,
        };
        if let Some(marker) = marker {
            self.history.mark(&server.endpoint, marker);
        }
        lock(&self.events).push(server, kind, text, tone);
        // Every planned restart stops and starts a server, so those only go to the log. A server that
        // goes down or stays down unasked is reported by `fail`.
        match kind {
            Alert::Running => write_app_log(&server.name, "Is up and players can join"),
            Alert::NotResponding => {
                self.notify(Some(server), crate::notices::Tone::Bad, "Isn't responding");
            }
            _ => {}
        }
        let hooks = self.config().hooks.clone();
        webhooks::alert(server, &hooks, kind, text, tone);
    }

    /// Brings back an earlier run's notices from `file` and keeps the list there from then on, all from a
    /// thread of its own, so a slow drive holds nothing up and a list not read yet is never written over.
    pub fn keep_notices(self: &Arc<Self>, file: PathBuf) -> mpsc::Receiver<()> {
        const READ_TRIES: u32 = 5;
        let (changes, changed) = std::sync::mpsc::channel();
        let (ready, initialized) = mpsc::channel();
        lock(&self.notices).tell_of_changes(changes);
        let engine = Arc::downgrade(self);
        let spawned = thread::Builder::new().name("notices".into()).spawn(move || {
            use crate::notices;
            let mut read = notices::read_file(&file);
            for _ in 1..READ_TRIES {
                if !read.as_ref().is_err_and(|error| error.kind() != io::ErrorKind::InvalidData) {
                    break;
                }
                // Another program may have it open for a moment.
                thread::sleep(Duration::from_secs(1));
                read = notices::read_file(&file);
            }
            {
                let Some(engine) = engine.upgrade() else { return };
                let read = {
                    let mut notices = lock(&engine.notices);
                    let result = read.and_then(|json| json.map_or(Ok(()), |json| notices.bring_back(&json)));
                    notices.finished_loading();
                    result
                };
                if let Err(error) = read {
                    match notices::keep_unread_file(&file) {
                        Ok(kept) => engine.fail(None, &format!("The earlier notifications couldn't be read ({error}). The original was kept at {}.", kept.display())),
                        Err(move_error) => {
                            engine.fail(None, &format!("The earlier notifications at {} couldn't be read ({error}) or moved aside ({move_error}). Notifications won't be saved this run.", file.display()));
                            let _ = ready.send(());
                            return;
                        }
                    };
                }
                *lock(&engine.notices_file) = Some(file);
            }
            let _ = ready.send(());
            let mut failed = false;
            while changed.recv().is_ok() {
                // Several at once, as when many servers go down together, are one write.
                changed.try_iter().for_each(drop);
                let Some(engine) = engine.upgrade() else { return };
                let saved = engine.save_notices();
                if let (false, Err(error)) = (failed, &saved) {
                    write_app_log("app", &format!("The notifications couldn't be kept: {error}"));
                }
                failed = saved.is_err();
                drop(engine);
                thread::sleep(Duration::from_secs(1));
            }
        });
        if let Err(error) = spawned {
            lock(&self.notices).finished_loading();
            write_app_log("app", &format!("The notifications aren't kept: {error}"));
        }
        initialized
    }

    /// Writes the notices now, unless they aren't kept or an earlier run's aren't back yet.
    pub fn save_notices(&self) -> io::Result<()> {
        // Held meanwhile, so two writes never land out of order.
        let file = lock(&self.notices_file);
        let Some(path) = file.as_ref() else { return Ok(()) };
        let json = lock(&self.notices).to_json();
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        crate::config::atomic_write(path, &json)
    }

    /// Edits by permanent id, with the current state and the whole settings in the same hold. `edit` gets the
    /// server's place in them, and changes only that server.
    pub(crate) fn edit_server(
        self: &Arc<Self>,
        endpoint: &str,
        edit: impl FnOnce(&mut Config, usize, &Live) -> Result<bool, String>,
    ) -> Result<(), String> {
        self.edit_server_as(endpoint, false, edit)
    }

    /// As `edit_server`. For a `tool`, an edit that switches auto update off while an update counts down
    /// servers stopped together, which calls them all off, needs control of every one of them; otherwise it is
    /// undone and refused, and nothing is called off.
    pub(crate) fn edit_server_as(
        self: &Arc<Self>,
        endpoint: &str,
        tool: bool,
        edit: impl FnOnce(&mut Config, usize, &Live) -> Result<bool, String>,
    ) -> Result<(), String> {
        let (changed, unlock) = {
            let mut config = self.config();
            let index = config
                .servers
                .iter()
                .position(|server| server.endpoint == endpoint)
                .ok_or(LIST_MOVED)?;
            let mut live = self.live();
            let entry = live.get_mut(index).ok_or(LIST_MOVED)?;
            let server = &config.servers[index];
            let (lock_ini, auto_update, auto_start) = (server.lock_ini, server.auto_update, server.auto_start);
            let before = tool.then(|| server.clone());
            let changed = edit(&mut config, index, entry)?;
            let server = &config.servers[index];
            let off = auto_update && !server.auto_update && countdown_cancellable(entry);
            let group = entry.stop_group.filter(|_| off);
            if let Some(before) = before.filter(|_| group.is_some()) {
                let reached = live.iter().enumerate().filter(|(_, other)| other.stop_group == group);
                if reached
                    .into_iter()
                    .any(|(i, _)| config.servers.get(i).is_none_or(|s| !crate::ipc::controls(s)))
                {
                    config.servers[index] = before;
                    return Err(crate::ipc::AFFECTS_HIDDEN_SERVER.into());
                }
            }
            let entry = &mut live[index];
            if off {
                entry.cancel.store(true, Ordering::Relaxed);
            }
            if !auto_start && server.auto_start {
                entry.auto_start_paused_until = None;
            }
            // The others an update is stopping with it would go down for nothing.
            call_off_group(&live, group);
            (changed, (lock_ini && !server.lock_ini).then(|| server.ini_dir()))
        };
        if let Some(dir) = unlock {
            crate::ini::set_locked(&dir, false);
        }
        if changed {
            self.save_soon();
        }
        Ok(())
    }

    /// Saves on a thread of its own, so the window never waits on the disk. Asking again while it
    /// writes makes one more save after it, of the newest settings.
    pub fn save_soon(self: &Arc<Self>) {
        self.save_wanted.store(true, Ordering::SeqCst);
        if self.saver_busy.swap(true, Ordering::SeqCst) {
            return;
        }
        let engine = self.clone();
        thread::spawn(move || loop {
            while engine.save_wanted.swap(false, Ordering::SeqCst) {
                // A bug in one save mustn't leave the saver marked busy for good.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| engine.save()));
            }
            engine.saver_busy.store(false, Ordering::SeqCst);
            // Asked just as this finished, while it still looked busy.
            if !engine.save_wanted.load(Ordering::SeqCst) || engine.saver_busy.swap(true, Ordering::SeqCst) {
                break;
            }
        });
    }

    pub fn save(&self) {
        let turn = lock(&self.save_lock);
        if let Err(error) = self.save_in_turn(&turn) {
            // Through `toast`, which keeps a failure on the bell and in hub.log.
            self.toast(format!("Could not save settings: {error}"));
        }
    }

    /// As `save`, for a caller that must know the settings reached the disk before it goes on.
    pub fn try_save(&self) -> io::Result<()> {
        let turn = lock(&self.save_lock);
        self.save_in_turn(&turn)?.require_persisted()
    }

    fn check_saving_enabled(&self) -> io::Result<()> {
        if self.config().no_save {
            crate::config::SaveOutcome::Disabled.require_persisted()
        } else {
            Ok(())
        }
    }

    #[cfg(test)]
    pub(crate) fn use_test_settings_target(&self, path: &Path) {
        let _turn = lock(&self.save_lock);
        *lock(&self.test_settings_target) = Some(path.to_path_buf());
    }

    /// As `try_save`, for a caller already holding the save turn.
    fn save_in_turn(&self, turn: &MutexGuard<'_, ()>) -> io::Result<crate::config::SaveOutcome> {
        let config = {
            let mut config = self.config();
            config.forget_replaced();
            config.clone()
        };
        self.write_config_in_turn(turn, &config)
    }

    fn write_config_in_turn(&self, _turn: &MutexGuard<'_, ()>, config: &crate::config::Config) -> io::Result<crate::config::SaveOutcome> {
        #[cfg(test)]
        if self.fail_saves.load(Ordering::SeqCst) {
            return Err(io::Error::other("saving is switched off in this test"));
        }
        #[cfg(test)]
        if let Some(target) = lock(&self.test_settings_target).clone() {
            return config.save_for_test(&target);
        }
        config.save()
    }

    /// Counts a timed settings zip until the returned guard is dropped, even by a panic.
    pub(crate) fn settings_zip_started(self: &Arc<Self>) -> ZipRunning {
        self.zip_jobs.fetch_add(1, Ordering::AcqRel);
        ZipRunning(self.clone())
    }

    /// Whether a timed settings zip is being written.
    pub(crate) fn settings_zip_running(&self) -> bool {
        self.zip_jobs.load(Ordering::Acquire) > 0
    }

    /// Runs slow file work with the server held, so nothing can start it halfway through.
    pub fn run_busy(self: &Arc<Self>, index: usize, label: &str, work: impl FnOnce(&Arc<Self>) -> Result<String, String> + Send + 'static) {
        self.run_busy_as(index, None, label, work);
    }

    /// As `run_busy`, only on the server `expected` names, checked in the same hold as the server is
    /// held. Returns whether the work began.
    pub(crate) fn run_busy_as(
        self: &Arc<Self>,
        index: usize,
        expected: Option<&str>,
        label: &str,
        work: impl FnOnce(&Arc<Self>) -> Result<String, String> + Send + 'static,
    ) -> bool {
        if let Err(why) = self.refuse_on_client_copy() {
            self.toast_error(why);
            return false;
        }
        {
            // Removing a server takes these in this order, so the list can't shift in between.
            let config = expected.map(|_| self.config());
            if let (Some(id), Some(config)) = (expected, &config) {
                if config.servers.get(index).is_none_or(|s| s.endpoint != id) {
                    return false;
                }
            }
            let mut live = self.live();
            let Some(entry) = live.get_mut(index) else { return false };
            if entry.state != State::Stopped || !entry.free_of_file_work() {
                drop(live);
                drop(config);
                self.toast("Stop the server and wait for its backup to finish first");
                return false;
            }
            entry.state = State::Busy;
            entry.job = Some(Job::new(label));
        }
        let engine = self.clone();
        thread::spawn(move || {
            // A panic counts as a failure, so the server is never left held for good.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&engine)))
                .unwrap_or_else(|_| Err("The task stopped unexpectedly".to_string()));
            engine.set_stopped(index);
            match result {
                Ok(done) => engine.toast(done),
                // Reported by the work itself.
                Err(error) if error.is_empty() => {}
                Err(error) => {
                    engine.notify(engine.server(index).as_ref(), crate::notices::Tone::Bad, &error);
                    engine.toast_only(error);
                }
            }
        });
        true
    }

    /// The ports the servers running now were started on. An edit to their settings since doesn't
    /// free these until they restart, so a new server must not be given one. Takes the live state.
    /// Each as (is TCP, port): the game and data ports are UDP, the console port TCP.
    pub(crate) fn running_ports(&self) -> Vec<(bool, u16)> {
        let live = self.live();
        live.iter().filter_map(Live::active_binds).flat_map(bound_ports).collect()
    }
}

/// Each server's install, backup and cluster folders, to see what a move changed.
fn folders_of(servers: &[Server]) -> Vec<[String; 3]> {
    servers
        .iter()
        .map(|s| [s.folder.clone(), s.backup_dir.clone(), s.cluster_dir.clone()])
        .collect()
}

/// Puts back each path that went from `before` to `after`, unless something has changed it since.
fn put_back_folders(servers: &mut [Server], before: &[[String; 3]], after: &[[String; 3]]) {
    for ((server, before), after) in servers.iter_mut().zip(before).zip(after) {
        for ((path, before), after) in [&mut server.folder, &mut server.backup_dir, &mut server.cluster_dir]
            .into_iter()
            .zip(before)
            .zip(after)
        {
            if before != after && *path == *after {
                path.clone_from(before);
            }
        }
    }
}

/// Every file in `folder`, at any depth. Links and junctions aren't followed.
fn files_under(folder: &Path, found: &mut Vec<PathBuf>) -> io::Result<()> {
    if crate::paths::is_reparse(&fs::symlink_metadata(folder)?) {
        return Err(io::Error::other("Cannot back up a linked plugin folder"));
    }
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            files_under(&entry.path(), found)?;
        } else if kind.is_file() {
            found.push(entry.path());
        } else {
            return Err(io::Error::other("Cannot back up a linked or special plugin file"));
        }
    }
    Ok(())
}

/// Whether a wipe would delete anything at `path`: a file other than an archive, or a link, at any
/// depth. What can't be read counts, so it still needs a backup first.
fn holds_wipeable(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::read_dir(path).map_or(true, |mut entries| {
            entries.any(|entry| entry.map_or(true, |e| holds_wipeable(&e.path())))
        }),
        Ok(_) => !backup::is_archive(path),
        Err(_) => true,
    }
}

/// Deletes what a wipe's backup holds at `path`: the files in `archived`, each only while it is still
/// the size and checksum the backup holds, then the folders left empty. Archives stay, as does
/// anything the backup didn't take, such as a link, or a file changed since. A file that can't be
/// deleted stays too, and the rest still go, rather than stop a wipe part way. Returns how many of
/// those that aren't archives stayed.
fn remove_archived(path: &Path, archived: &HashMap<PathBuf, (u64, u32)>) -> io::Result<usize> {
    let meta = match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        other => other?,
    };
    let removed = if meta.is_dir() {
        let mut kept = 0;
        for entry in fs::read_dir(path)? {
            kept += remove_archived(&entry?.path(), archived)?;
        }
        // A folder still holding anything stays.
        if fs::read_dir(path)?.next().is_some() {
            return Ok(kept);
        }
        fs::remove_dir(path)
    } else if let Some((size, crc)) = archived.get(path) {
        let gone = crate::paths::while_held(|| backup::remove_if_unchanged(path, *size, *crc)).unwrap_or(false);
        return Ok(usize::from(!gone));
    } else {
        return Ok(usize::from(!backup::is_archive(path)));
    };
    match removed {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(0),
    }
}

fn steam_state(server: &Server) -> State {
    if server.installed() {
        State::Updating
    } else {
        State::Installing
    }
}

#[cfg(test)]
pub(crate) mod tests;
