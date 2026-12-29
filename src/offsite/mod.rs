//! Local desktop authority. Nothing here is imported with a profile or exposed to a connected client.
pub(crate) mod browse;
mod crypto;
mod disaster;
mod pacing;
mod recovery_test;
pub(crate) use recovery_test::{ClientArchiveTest, Outcome as ArchiveOutcome};
mod restore;
mod s3;
mod source;
#[cfg(test)]
mod tests;
mod transfer;
mod worker;
use worker::{persist_loop, run, Control};

use crate::{config, secure};
use chrono::{Local, Timelike};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak},
    thread,
    time::{Duration, Instant},
};
use zeroize::{Zeroize, Zeroizing};

const LIMIT: usize = 256;
const STORE_ERROR: &str = "Couldn't save the protected upload queue. Check local storage and account permissions.";
const DESTINATION: &str = "Set up a remote destination first.";
const FULL: &str = "The upload queue is full. Your local backups are unchanged.";

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Settings {
    pub folder_id: Option<crate::paths::FileId>,
    pub remote: String,
    pub prefix: String,
    pub region: String,
    pub endpoint: String,
    pub encrypted: bool,
    pub kib_per_second: u32,
    pub gap_secs: u32,
    pub auto_worlds: bool,
    pub auto_hub: bool,
    pub daily_disaster: bool,
    pub start_hour: u8,
    pub end_hour: u8,
    pub quiet_start: u8,
    pub quiet_end: u8,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            folder_id: None,
            remote: String::new(),
            prefix: "ark".into(),
            region: "us-east-1".into(),
            endpoint: String::new(),
            encrypted: true,
            kib_per_second: 1024,
            gap_secs: 60,
            auto_worlds: false,
            auto_hub: false,
            daily_disaster: false,
            start_hour: 1,
            end_hour: 6,
            quiet_start: 0,
            quiet_end: 0,
        }
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub(crate) struct Secrets {
    #[serde(default)]
    pub access_key: String,
    #[serde(default)]
    pub secret_key: String,
    #[serde(default)]
    pub password: String,
}

impl Drop for Secrets {
    fn drop(&mut self) {
        self.access_key.zeroize();
        self.secret_key.zeroize();
        self.password.zeroize();
    }
}

fn inside(hour: u8, start: u8, end: u8) -> bool {
    if start <= end {
        (start..end).contains(&hour)
    } else {
        hour >= start || hour < end
    }
}

impl Settings {
    // An unmounted directory may still exist on the host disk. Never learn a
    // replacement identity during a retry, browse or unattended upload.
    fn check_folder(&self) -> Result<(), &'static str> {
        if let Some(expected) = &self.folder_id {
            let current = crate::paths::FileId::directory(Path::new(&self.remote))
                .map_err(|_| "Cannot identify the saved backup folder. Check the share and its permissions.")?;
            if current != *expected {
                return Err("The backup folder changed. Reconnect the original share or disconnect and configure a new destination.");
            }
        }
        Ok(())
    }

    fn identify_folder(&mut self) -> Result<(), String> {
        if self.region.is_empty() && !self.remote.is_empty() {
            // Allow timing changes and disabling automatic copies during an outage.
            // Transfers and browsing still verify the saved identity at use time.
            if self.folder_id.is_none() {
                self.folder_id = Some(
                    crate::paths::FileId::directory(Path::new(&self.remote))
                        .map_err(|_| "Cannot identify this folder. Choose an existing, accessible folder with stable file IDs.")?,
                );
            }
        } else {
            self.folder_id = None;
        }
        Ok(())
    }

    pub(crate) fn quiet_now(&self) -> bool {
        inside(Local::now().hour() as u8, self.quiet_start, self.quiet_end)
    }
    pub(crate) fn valid_password(password: &str) -> bool {
        password.len() <= 1024 && password.trim().chars().count() >= 14
    }
    pub(crate) fn window_available(&self) -> bool {
        (0..24).any(|h| self.hold(true, h).is_none())
    }
    fn hold(&self, auto: bool, hour: u8) -> Option<&'static str> {
        if inside(hour, self.quiet_start, self.quiet_end) {
            Some("Quiet hours. Transfers resume automatically.")
        } else if auto && self.start_hour != self.end_hour && !inside(hour, self.start_hour, self.end_hour) {
            Some("Waiting for the automatic upload window")
        } else {
            None
        }
    }

    fn same_target(&self, prior: &Self) -> bool {
        self.remote == prior.remote
            && self.region == prior.region
            && self.endpoint == prior.endpoint
            && self.prefix == prior.prefix
            && self.encrypted == prior.encrypted
    }

    fn validate(&self, keys: &Secrets) -> Result<(), String> {
        if self.remote.trim().is_empty() || self.remote.len() > 4096 {
            return Err(DESTINATION.into());
        }
        if self.prefix.len() > 128
            || (!self.prefix.is_empty()
                && self.prefix.split('/').any(|p| {
                    !crate::paths::valid_transfer_component(p) || !p.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
                }))
        {
            return Err("Use up to 128 letters, digits, hyphens or underscores in the prefix. Separate folders with /.".into());
        }
        if self.kib_per_second > 1_048_576 || self.gap_secs > 86400 {
            return Err("Check the upload speed and spacing.".into());
        }
        if [self.start_hour, self.end_hour, self.quiet_start, self.quiet_end]
            .into_iter()
            .any(|h| h > 23)
            || ((self.auto_worlds || self.auto_hub || self.daily_disaster) && !self.window_available())
        {
            return Err("Choose an upload window with at least one hour outside quiet hours.".into());
        }
        if self.daily_disaster && !self.encrypted {
            return Err("Encrypt full Hub backups with a recovery password.".into());
        }
        if self.encrypted && !Self::valid_password(&keys.password) {
            return Err("Use at least 14 characters and at most 1,024 bytes. Keep a separate copy of the recovery password.".into());
        }
        if self.region.is_empty() {
            let dir = Path::new(&self.remote);
            if !self.endpoint.is_empty() || !dir.is_absolute() || dir.components().any(|c| c == std::path::Component::ParentDir) {
                return Err("Choose an absolute network or mounted folder without parent references.".into());
            }
        } else {
            s3::validate(self)?;
            if [&keys.access_key, &keys.secret_key]
                .iter()
                .any(|s| s.is_empty() || s.len() > 4096 || !s.bytes().all(|b| b.is_ascii_graphic()))
                || keys.access_key.len() > 256
                || !keys.access_key.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
            {
                return Err("Enter both the access key ID and secret key without spaces.".into());
            }
        }
        Ok(())
    }

    /// What to call the destination where others may read it: no bucket name or path.
    fn destination_name(&self) -> String {
        if self.region.is_empty() {
            return "the backup folder".into();
        }
        let host = self.endpoint.trim_start_matches("https://").trim_end_matches('/');
        let host = host.rsplit_once(':').map_or(host, |(host, _)| host);
        if host.is_empty() {
            "Amazon S3".into()
        } else {
            host.into()
        }
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
enum Item {
    World {
        dir: PathBuf,
        map: String,
        endpoint: String,
        path: PathBuf,
    },
    Hub(PathBuf),
    Disaster,
    Test,
}

impl Item {
    fn label(&self) -> String {
        match self {
            Self::World { path, .. } | Self::Hub(path) => path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            Self::Disaster => "Full Hub backup".into(),
            Self::Test => "Destination test".into(),
        }
    }
    /// Local retention removed the source while its folder is still readable, so the job can
    /// only fail. An unreachable drive or share is never treated as proof.
    fn gone(&self) -> bool {
        let (Self::World { path, .. } | Self::Hub(path)) = self else {
            return false;
        };
        // Check the folder last. A share that drops between the two calls keeps the job.
        matches!(fs::symlink_metadata(path), Err(e) if e.kind() == io::ErrorKind::NotFound) && path.parent().is_some_and(Path::is_dir)
    }
    /// The server a copy is reported under. Hub settings history shares one record.
    fn owner(&self) -> Option<(&str, &str)> {
        match self {
            Self::World { endpoint, map, .. } => Some((endpoint, map)),
            Self::Hub(_) => Some(("", "Server Hub")),
            Self::Disaster | Self::Test => None,
        }
    }
}

/// What the current destination last confirmed for one server. Display only: it never queues,
/// retries or removes anything.
#[derive(Clone, Default, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct ServerCopies {
    pub endpoint: String,
    pub map: String,
    /// Local time and name of the most recently confirmed upload. Not necessarily the newest backup.
    pub confirmed: Option<String>,
    /// Automatic copies that were never queued since a later copy was last confirmed.
    pub skipped: u32,
    pub last_skipped: String,
    // Sorts after every job ID created in the same second, so only a later job clears the count.
    pub skipped_at: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct Job {
    item: Item,
    auto: bool,
    id: String,
    #[serde(default)]
    attempts: u8,
    #[serde(default)]
    retry_at: i64,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    settings: Settings,
    secrets: Secrets,
    jobs: Vec<Job>,
    paused: bool,
    last_daily: String,
    recent: Vec<String>,
    #[serde(default)]
    latest_upload: Option<String>,
    servers: Vec<ServerCopies>,
    /// Why an automatic copy was given up since one last arrived, empty when none was, and the servers it was of.
    failed: String,
    failed_for: Vec<String>,
    /// When that was last reported, in seconds since 1970.
    alerted_at: i64,
}

/// Automatic copies aren't arriving.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Trouble {
    pub destination: String,
    /// Local time of the last copy that did arrive.
    pub since: Option<chrono::NaiveDateTime>,
    pub reason: String,
    /// The servers whose copies were given up.
    pub servers: Vec<String>,
}

impl Trouble {
    pub(crate) fn headline(&self) -> String {
        match self.since {
            Some(since) => format!(
                "Backups haven't been copied to {} since {}.",
                self.destination,
                since.format("%a %d %b %H:%M")
            ),
            None => format!("No backup has been copied to {} yet.", self.destination),
        }
    }
}

/// `why` in words that hold no bucket name, path or key.
fn plain_reason(why: &str) -> &'static str {
    let has = |parts: &[&str]| parts.iter().any(|part| why.contains(part));
    if has(&["denied access", "credentials"]) {
        "The sign-in was refused"
    } else if has(&[transfer::FULL_DESTINATION, "HTTP 507"]) {
        "The destination is full"
    } else if has(&["local backup", "backup could not be read"]) {
        "The local backup couldn't be read"
    } else if has(&[
        "request failed",
        "didn't confirm",
        "HTTP 5",
        "destination folder",
        "Can't write",
        "Cannot identify",
        "disconnected share",
        "folder changed",
    ]) {
        "The destination can't be reached"
    } else if why == FULL {
        "The upload queue is full"
    } else {
        "The upload was refused"
    }
}

impl Saved {
    fn gave_up(&mut self, item: &Item, why: &str) {
        self.failed = plain_reason(why).into();
        if let Some((endpoint, _)) = item.owner().filter(|(endpoint, _)| !endpoint.is_empty()) {
            if !self.failed_for.iter().any(|there| there == endpoint) && self.failed_for.len() < LIMIT {
                self.failed_for.push(endpoint.into());
            }
        }
    }

    fn trouble(&self) -> Option<Trouble> {
        const STAMP: &str = "%Y-%m-%d %H:%M";
        let settings = &self.settings;
        // Nothing is missed once no copies are made by themselves.
        let wanted = settings.auto_worlds || settings.auto_hub || settings.daily_disaster;
        if self.failed.is_empty() || settings.remote.is_empty() || !wanted {
            return None;
        }
        let since = self.latest_upload.as_deref().and_then(|text| text.get(..16));
        Some(Trouble {
            destination: self.settings.destination_name(),
            since: since.and_then(|text| chrono::NaiveDateTime::parse_from_str(text, STAMP).ok()),
            reason: self.failed.clone(),
            servers: self.failed_for.clone(),
        })
    }

    /// Whether `trouble` may be reported now: once a day, however often copies fail and work again. A time still to come
    /// was saved while the clock ran ahead.
    fn alert_due(&mut self, now: i64) -> bool {
        let due = self.trouble().is_some() && (self.alerted_at > now || now - self.alerted_at >= 24 * 60 * 60);
        if due {
            self.alerted_at = now;
        }
        due
    }

    /// Puts a new timed copy of a world where the one of the same server and map waits, as only the newest is worth
    /// sending once the destination is back. It takes over how often that one was tried, or a destination that never
    /// answers would never be reported. Copies asked for by hand, those being sent and, while the world has shrunk,
    /// those from before (`shrank`) are left as they are.
    fn replace_waiting(&mut self, item: &Item, active: Option<&String>, shrank: Option<chrono::DateTime<Local>>) -> bool {
        let Item::World {
            map, endpoint, path: new, ..
        } = item
        else {
            return false;
        };
        let made = crate::backup::stamp_of(new);
        let replaced = |job: &Job| {
            let Item::World {
                map: its,
                endpoint: of,
                path,
                ..
            } = &job.item
            else {
                return false;
            };
            // One dated after the new one was made while the clock ran ahead.
            let before = shrank.is_some_and(|since| crate::backup::stamp_of(path).is_none_or(|at| at < since || Some(at) > made));
            job.auto && Some(&job.id) != active && its == map && of == endpoint && !crate::backup::is_manual(path) && !before
        };
        let Some(first) = self.jobs.iter().position(replaced) else {
            return false;
        };
        let Ok(id) = transfer::id() else { return false };
        let tried = |jobs: &[Job], what: fn(&Job) -> i64| jobs.iter().filter(|job| replaced(job)).map(what).max().unwrap_or(0);
        let (attempts, retry_at) = (
            tried(&self.jobs, |job| job.attempts.into()) as u8,
            tried(&self.jobs, |job| job.retry_at),
        );
        let new = Job {
            item: item.clone(),
            auto: true,
            id: id.clone(),
            attempts,
            retry_at,
        };
        self.jobs[first] = new;
        self.jobs.retain(|job| job.id == id || !replaced(job));
        true
    }

    fn enqueue(&mut self, item: Item, auto: bool) -> Result<(), String> {
        if self.settings.remote.is_empty() {
            return Err(DESTINATION.into());
        }
        if item == Item::Disaster && !self.settings.encrypted {
            return Err("Enable local encryption before uploading a full Hub backup.".into());
        }
        if let Some(job) = self.jobs.iter_mut().find(|job| job.item == item) {
            if !auto && job.auto {
                job.auto = false;
                job.retry_at = 0;
                return Ok(());
            }
            return Err("This backup is already queued.".into());
        }
        if self.jobs.len() >= LIMIT {
            return Err(FULL.into());
        }
        let id = transfer::id()?;
        self.jobs.push(Job {
            item,
            auto,
            id,
            attempts: 0,
            retry_at: 0,
        });
        Ok(())
    }

    fn server(&mut self, item: &Item) -> Option<&mut ServerCopies> {
        let (endpoint, map) = item.owner()?;
        let pos = self.servers.iter().position(|c| c.endpoint == endpoint && c.map == map);
        let pos = pos.unwrap_or_else(|| {
            // Bounded like the queue so stale profiles can never outgrow the protected store.
            if self.servers.len() >= LIMIT {
                self.servers.remove(0);
            }
            self.servers.push(ServerCopies {
                endpoint: endpoint.into(),
                map: map.into(),
                ..Default::default()
            });
            self.servers.len() - 1
        });
        self.servers.get_mut(pos)
    }
    /// Only call this after the destination accepted the published copy.
    fn confirm(&mut self, job: &Job, key: &str) {
        if job.item == Item::Test {
            return;
        }
        self.failed.clear();
        self.failed_for.clear();
        let when = Local::now().format("%Y-%m-%d %H:%M");
        self.latest_upload = Some(format!("{when}  {key}"));
        let label = job.item.label();
        if let Some(copies) = self.server(&job.item) {
            copies.confirmed = Some(format!("{when}  {label}"));
            if job.auto && job.id > copies.skipped_at {
                copies.skipped = 0;
                copies.last_skipped.clear();
                copies.skipped_at.clear();
            }
        }
    }
    fn skip(&mut self, item: &Item, why: &str) {
        let label = item.label();
        if let Some(copies) = self.server(item) {
            copies.skipped = copies.skipped.saturating_add(1);
            copies.last_skipped = format!("{}  {label}. {why}", Local::now().format("%Y-%m-%d %H:%M"));
            let stamp = format!("{}~", chrono::Utc::now().format("%Y%m%dT%H%M%SZ"));
            if stamp > copies.skipped_at {
                copies.skipped_at = stamp;
            }
        }
    }
    fn after_save(&mut self, items: Vec<Item>, resume: bool) -> bool {
        if self.settings.remote.is_empty() {
            return false;
        }
        let mut changed = false;
        for item in items {
            let enabled = match &item {
                Item::World { .. } => self.settings.auto_worlds,
                Item::Hub(_) => self.settings.auto_hub,
                _ => false,
            };
            if !enabled {
                continue;
            }
            changed = true;
            if resume {
                self.enqueue_auto(item);
            } else {
                self.skip(&item, "Destination settings were being saved.");
            }
        }
        if changed && !resume {
            self.note("Automatic copies were skipped while saving the destination. Queue them manually.".into());
        }
        changed
    }
    /// Queue an automatic copy or record that it was skipped. A full queue is noted once so
    /// repeats cannot push cleanup warnings out of recent activity.
    fn enqueue_auto(&mut self, item: Item) {
        let Err(why) = self.enqueue(item.clone(), true) else {
            return;
        };
        if why == FULL {
            self.skip(&item, "The upload queue was full.");
            if self.failed.is_empty() {
                self.gave_up(&item, FULL);
            }
            if self.recent.iter().any(|r| r.ends_with(FULL)) {
                return;
            }
        }
        self.note(why);
    }

    fn waiting_auto(&self, active: Option<&String>) -> Vec<Job> {
        self.jobs.iter().filter(|j| j.auto && Some(&j.id) != active).cloned().collect()
    }
    /// Remove waiting automatic jobs whose source is confirmed gone. Recheck both conditions:
    /// a job may have started or been requested manually since the caller looked.
    fn shed(&mut self, gone: &[String], active: Option<&String>) -> usize {
        let before = self.jobs.len();
        self.jobs.retain(|j| !j.auto || Some(&j.id) == active || !gone.contains(&j.id));
        let removed = before - self.jobs.len();
        if removed > 0 {
            self.note(format!(
                "Removed {removed} queued automatic copies whose local backup no longer exists."
            ));
        }
        removed
    }

    fn note(&mut self, message: String) {
        self.recent.insert(0, format!("{}  {message}", Local::now().format("%d %b %H:%M")));
        self.recent.truncate(12);
    }

    fn persist(&self) -> Result<(), String> {
        self.persist_in(&config::data_dir())
    }
    fn persist_in(&self, dir: &Path) -> Result<(), String> {
        let json = Zeroizing::new(serde_json::to_string(self).map_err(|_| STORE_ERROR)?);
        let protected = secure::seal_at(Some("desktop"), "offsite-v1", &json).ok_or(STORE_ERROR)?;
        if protected.len() > 16 * 1024 * 1024 {
            return Err(STORE_ERROR.into());
        }
        fs::create_dir_all(dir).map_err(|_| STORE_ERROR)?;
        config::atomic_write(&dir.join("offsite.v1"), protected.as_bytes()).map_err(|_| STORE_ERROR.into())
    }

    fn load() -> Result<Self, String> {
        Self::load_from(&config::data_dir())
    }
    fn load_from(dir: &Path) -> Result<Self, String> {
        use io::Read;
        let bad = "Couldn't unlock the remote backup settings. Use the original account or forget the destination and set it up again.";
        let file = match fs::File::open(dir.join("offsite.v1")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            result => result.map_err(|_| "Cannot read the protected backup settings. Check local storage and restart the Hub.")?,
        };
        let mut data = String::new();
        file.take(16 * 1024 * 1024 + 1).read_to_string(&mut data).map_err(|_| bad)?;
        let plain = Zeroizing::new(secure::unseal_at(Some("desktop"), "offsite-v1", &data).ok_or(bad)?);
        let saved: Self = serde_json::from_str(&plain).map_err(|_| bad)?;
        if !saved.settings.remote.is_empty() {
            saved.settings.validate(&saved.secrets)?;
        }
        Ok(saved)
    }
}

#[derive(Clone, Default)]
pub(crate) struct Status {
    pub active: Option<String>,
    pub queued: Vec<String>,
    pub pending: usize,
    pub sent: u64,
    pub total: u64,
    pub recent: Vec<String>,
    pub checking: bool,
    pub testing_archive: bool,
    pub latest_upload: Option<String>,
    pub servers: Vec<ServerCopies>,
    pub full: bool,
    pub last_test: Option<String>,
    pub test_details: Option<String>,
    pub check_error: Option<String>,
    pub load_failed: bool,
    pub paused: bool,
    pub waiting: Option<String>,
}

#[derive(Default)]
struct State {
    saved: Saved,
    status: Status,
    active: Option<String>,
    release_transfer: bool,
    generation: u64,
    written: u64,
    last_finish: Option<Instant>,
    recovering: bool,
    skipped_during_save: Vec<Item>,
    browsing: bool,
    cancel_test: Option<Arc<std::sync::atomic::AtomicBool>>,
    closing: bool,
    started: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn changed(&self, s: &mut State) {
        if s.status.load_failed {
            return;
        }
        s.generation += 1;
        self.wake.notify_all();
        crate::ui::redraw::wake();
    }
    fn wait(&self, s: MutexGuard<'_, State>, timeout: Duration) {
        drop(self.wake.wait_timeout(s, timeout));
    }
}

#[derive(Default)]
pub(crate) struct Service(Arc<Shared>);
static DESKTOP: OnceLock<Weak<Shared>> = OnceLock::new();
// Config::load can publish a history copy before the desktop engine exists.
static STARTING: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

pub(super) fn after_history(path: &Path) {
    let mut pending = STARTING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(shared) = DESKTOP.get().and_then(Weak::upgrade) {
        drop(pending);
        Service(shared).automatic(|| Item::Hub(path.to_owned()), |s| s.auto_hub, None);
    } else if pending.len() < LIMIT && path.parent() == Some(config::path().with_file_name(config::COPIES_FOLDER).as_path()) {
        pending.push(path.to_owned());
    }
}

impl Service {
    pub(crate) fn start(&self) {
        let mut s = self.0.lock();
        if s.started {
            return;
        }
        s.started = true;
        s.status.checking = true;
        let worker = self.0.clone();
        thread::spawn(move || {
            let loaded = Saved::load();
            let last_test = recovery_test::last_test();
            {
                let mut pending = STARTING.lock().unwrap_or_else(|e| e.into_inner());
                let _ = DESKTOP.set(Arc::downgrade(&worker));
                let mut s = worker.lock();
                s.status.last_test = last_test;
                match loaded {
                    Ok(saved) => s.saved = saved,
                    Err(reason) => {
                        s.status.load_failed = true;
                        s.status.check_error = Some(reason);
                    }
                }
                s.status.checking = false;
                if s.saved.settings.auto_hub && !pending.is_empty() {
                    for path in pending.drain(..) {
                        s.saved.enqueue_auto(Item::Hub(path));
                    }
                    worker.changed(&mut s);
                }
                pending.clear();
            }
            let writer = worker.clone();
            thread::spawn(move || persist_loop(writer));
            run(worker);
        });
    }

    pub(crate) fn settings(&self) -> Settings {
        self.0.lock().saved.settings.clone()
    }
    pub(crate) fn status(&self) -> Status {
        let s = self.0.lock();
        let queued: Vec<_> = s
            .saved
            .jobs
            .iter()
            .filter(|j| Some(&j.id) != s.active.as_ref())
            .map(|j| j.item.label())
            .collect();
        Status {
            pending: queued.len(),
            queued,
            paused: s.saved.paused,
            recent: s.saved.recent.clone(),
            latest_upload: s.saved.latest_upload.clone(),
            servers: s.saved.servers.clone(),
            full: s.saved.jobs.len() >= LIMIT,
            ..s.status.clone()
        }
    }
    pub(crate) fn busy(&self) -> bool {
        let s = self.0.lock();
        s.recovering || s.status.checking || s.generation != s.written
    }

    pub(crate) fn queue_save_failed(&self) -> bool {
        let s = self.0.lock();
        s.generation != s.written && s.status.check_error.as_deref() == Some(STORE_ERROR)
    }

    pub(crate) fn apply(&self, mut settings: Settings, mut secrets: Secrets) -> Result<(), String> {
        let s = self.0.lock();
        settings.folder_id = if settings.region.is_empty() && s.saved.settings.remote == settings.remote {
            s.saved.settings.folder_id.clone()
        } else {
            None
        };
        let same = settings.same_target(&s.saved.settings);
        if !same && !s.saved.jobs.is_empty() {
            return Err("Finish or cancel queued uploads before changing the destination or encryption.".into());
        }
        if same {
            let old = &s.saved.secrets;
            if secrets.access_key.is_empty() && secrets.secret_key.is_empty() {
                secrets.access_key.clone_from(&old.access_key);
                secrets.secret_key.clone_from(&old.secret_key);
            }
            if secrets.password.is_empty() {
                secrets.password.clone_from(&old.password);
            }
        }
        if settings.region.is_empty() {
            secrets.access_key.zeroize();
            secrets.secret_key.zeroize();
        }
        if !settings.encrypted {
            secrets.password.zeroize();
        }
        settings.validate(&secrets)?;
        let mut next = s.saved.clone();
        // Withdrawing consent for an automatic category also withdraws its pending work.
        next.jobs.retain(|job| {
            !job.auto
                || match &job.item {
                    Item::World { .. } => settings.auto_worlds,
                    Item::Hub(_) => settings.auto_hub,
                    Item::Disaster => settings.daily_disaster,
                    Item::Test => false,
                }
        });
        let removed = s.saved.jobs.len() - next.jobs.len();
        if removed > 0 {
            next.note(format!("Automatic uploads turned off. Removed {removed} queued copies."));
        }
        next.settings = settings;
        next.secrets = secrets;
        if !same {
            next.last_daily.clear();
            next.recent.clear();
            next.latest_upload = None;
            next.servers.clear();
            next.failed.clear();
            next.failed_for.clear();
            next.paused = false;
        }
        self.replace(s, next)
    }

    pub(crate) fn forget(&self) -> Result<(), String> {
        let s = self.0.lock();
        if !s.saved.jobs.is_empty() {
            return Err("Finish or cancel all uploads first.".into());
        }
        self.replace(s, Saved::default())
    }

    fn replace(&self, mut s: MutexGuard<'_, State>, mut next: Saved) -> Result<(), String> {
        if s.status.checking || s.active.is_some() || s.recovering || s.written != s.generation {
            return Err("Wait for the current operation to finish or pause uploads before saving.".into());
        }
        s.status.checking = true;
        s.status.check_error = None;
        let same = next.settings.same_target(&s.saved.settings);
        let shared = self.0.clone();
        thread::spawn(move || {
            let result = next.settings.identify_folder().and_then(|()| next.persist());
            let resume = same && result.is_ok();
            let mut s = shared.lock();
            match result {
                Ok(()) => {
                    s.saved = next;
                    s.status.load_failed = false;
                    s.status.waiting = None;
                }
                Err(e) => s.status.check_error = Some(e),
            }
            let skipped = std::mem::take(&mut s.skipped_during_save);
            if s.saved.after_save(skipped, resume) {
                shared.changed(&mut s);
            }
            s.status.checking = false;
            shared.wake.notify_all();
        });
        Ok(())
    }

    fn enqueue(&self, item: Item) -> Result<(), String> {
        let mut s = self.0.lock();
        if s.status.checking {
            return Err("Wait for the destination to finish saving.".into());
        }
        if s.saved
            .jobs
            .iter()
            .any(|job| job.item == item && s.active.as_ref() == Some(&job.id))
        {
            return Err("This backup is already uploading.".into());
        }
        s.saved.enqueue(item, false)?;
        self.0.changed(&mut s);
        Ok(())
    }
    fn automatic(&self, item: impl FnOnce() -> Item, enabled: impl FnOnce(&Settings) -> bool, shrank: Option<chrono::DateTime<Local>>) {
        let mut s = self.0.lock();
        if !enabled(&s.saved.settings) {
            return;
        }
        if s.status.checking && !s.recovering {
            if s.skipped_during_save.len() < LIMIT {
                let item = item();
                s.skipped_during_save.push(item);
            }
            return;
        }
        let (item, active) = (item(), s.active.clone());
        if !s.saved.replace_waiting(&item, active.as_ref(), shrank) {
            s.saved.enqueue_auto(item);
        }
        self.0.changed(&mut s);
    }
    /// `shrank` is when the first backup of a much smaller world was made, while that hasn't been looked at.
    pub(crate) fn after_world(&self, server: &config::Server, path: &Path, shrank: Option<chrono::DateTime<Local>>) {
        self.automatic(|| world_item(server, path), |s| s.auto_worlds, shrank);
    }
    pub(crate) fn trouble(&self) -> Option<Trouble> {
        self.0.lock().saved.trouble()
    }
    /// Copies worlds to `remote` by itself, which has failed for good for the server `failed`.
    #[cfg(test)]
    pub(crate) fn set_automatic_for_test(&self, remote: &str, failed: Option<&str>) {
        let mut s = self.0.lock();
        s.saved.settings.remote = remote.into();
        s.saved.settings.auto_worlds = true;
        if let Some(endpoint) = failed {
            s.saved.failed = "The destination can't be reached".into();
            s.saved.failed_for = vec![endpoint.into()];
        }
    }
    /// True once a day while copies aren't arriving, for the one who then reports it.
    pub(crate) fn alert_due(&self) -> bool {
        let mut s = self.0.lock();
        let due = s.saved.alert_due(chrono::Utc::now().timestamp());
        if due {
            self.0.changed(&mut s);
        }
        due
    }
    pub(crate) fn world(&self, server: &config::Server, path: &Path) -> Result<(), String> {
        if !server.safe_map() || server.endpoint.is_empty() {
            return Err("This profile cannot be verified.".into());
        }
        self.enqueue(world_item(server, path))
    }
    pub(crate) fn hub(&self, path: &Path) -> Result<(), String> {
        self.enqueue(Item::Hub(path.to_owned()))
    }
    pub(crate) fn disaster(&self) -> Result<(), String> {
        self.enqueue(Item::Disaster)
    }
    pub(crate) fn test_destination(&self) -> Result<(), String> {
        self.enqueue(Item::Test)
    }
    pub(crate) fn set_paused(&self, paused: bool) {
        let mut s = self.0.lock();
        if !s.status.checking {
            s.saved.paused = paused;
            self.0.changed(&mut s);
        }
    }
    /// Editing or recovering while paused needs the transport to release the old credentials
    /// and open handles. The job stays in the durable queue for a fresh start.
    pub(crate) fn release_if_paused(&self) {
        let mut s = self.0.lock();
        if s.saved.paused && s.active.is_some() {
            s.release_transfer = true;
            self.0.wake.notify_all();
        }
    }
    pub(crate) fn cancel_pending(&self) {
        self.cancel(false);
    }
    pub(crate) fn cancel_all(&self) {
        self.cancel(true);
    }
    fn cancel(&self, all: bool) {
        let mut s = self.0.lock();
        if s.status.checking {
            return;
        }
        let active = s.active.clone();
        s.saved.jobs.retain(|j| !all && Some(&j.id) == active.as_ref());
        self.0.changed(&mut s);
    }
    pub(crate) fn shutdown(&self) {
        self.cancel_recovery_test();
        let mut s = self.0.lock();
        s.closing = true;
        self.0.wake.notify_all();
        let start = Instant::now();
        while (s.generation != s.written || s.active.is_some() || s.status.checking) && start.elapsed() < Duration::from_secs(3) {
            s = self
                .0
                .wake
                .wait_timeout(s, Duration::from_millis(100))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

fn world_item(server: &config::Server, path: &Path) -> Item {
    Item::World {
        dir: server.backups_dir(),
        map: server.map.clone(),
        endpoint: server.endpoint.clone(),
        path: path.to_owned(),
    }
}
