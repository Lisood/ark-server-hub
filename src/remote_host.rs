//! The desktop's connection to a Hub on another machine: saved hosts, the connection worker, commands and drafts.
//! Spec: LINUX_RELEASE_PLAN.md, "Desktop behavior that the implementation must add" and "Host interface contract".
//! Nothing here draws, so the Linux desktop reuses it as it is.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::host_client::{self, Client, Peer};

const HOSTS_FILE: &str = "remote-hosts.json";
const DRAFTS_FILE: &str = "remote-drafts.json";
const SCHEMA: u32 = 1;
/// How often a live host's server list is read again.
const POLL: Duration = Duration::from_secs(3);
/// How often once the list has come back unchanged `QUIET_POLLS` times in a row and nothing is counting down, waiting
/// or being sent: an idle desktop makes at most one request each 20 seconds (budgets.toml, idle_remote_desktop_requests).
const IDLE_POLL: Duration = Duration::from_secs(20);
const QUIET_POLLS: u32 = 3;
/// Failures in a row that a live host is shown as stale before it counts as lost.
const STALE_TRIES: u32 = 3;
const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// How long one request may wait for its reply.
const WAIT: Duration = Duration::from_secs(10);
/// Names a saved host by name or address, after `--host` and before the last one used.
pub const HOST_ENV: &str = "ARK_HUB_HOST";
/// The name that picks this PC's own Hub with `--host`.
pub const THIS_PC: &str = "this-pc";
/// The settings group that holds passwords. Its fields are write-only and never drafted.
const PASSWORDS: &str = "passwords";
/// The draft group of a server's game INI files: the field is the file's name, the base the text the host
/// served with its revision, and the value the text as edited here. Saved through `iniEdit`, never `profileEdit`.
pub const INI_GROUP: &str = "ini";
/// Where the host's app-wide settings are kept among the profiles' (`View::settings`) and their drafts: read from
/// `/api/host/1/settings` and saved with `/settings/edit`, with the same three-way commit.
pub const APP_SETTINGS: &str = "@app";

// ---------------------------------------------------------------------------------------------------------------
// Saved hosts

/// One saved remote host. Its access key is kept sealed by the OS (DPAPI on Windows), never in plain text.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedHost {
    pub name: String,
    pub address: String,
    key: String,
}

impl SavedHost {
    /// None when the OS could not seal the key, so nothing is saved.
    pub fn new(name: &str, address: &str, key: &str) -> Option<Self> {
        Some(Self {
            name: name.trim().to_owned(),
            address: address.trim().to_owned(),
            key: crate::secure::seal_at(Some(&key_scope(address.trim())), "operator_key", key)?,
        })
    }

    fn key(&self) -> Option<String> {
        crate::secure::unseal_at(Some(&key_scope(&self.address)), "operator_key", &self.key).filter(|key| !key.is_empty())
    }
}

fn key_scope(address: &str) -> String {
    format!("remote-host:{address}")
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostList {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    pub hosts: Vec<SavedHost>,
    /// The host shown last. None is this PC.
    #[serde(default)]
    pub last_used: Option<String>,
    /// Local display preference for desktops that run entirely as a host client.
    #[serde(default)]
    pub hide_public_ip: bool,
}

impl HostList {
    /// A missing file is an empty list. A newer or damaged one is refused before anything writes over it.
    pub fn load(dir: &Path) -> Result<Self, String> {
        let path = dir.join(HOSTS_FILE);
        let text = match std::fs::read(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self {
                    hide_public_ip: true,
                    ..Self::default()
                })
            }
            Err(error) => return Err(format!("The saved hosts in {} couldn't be read: {error}", path.display())),
        };
        let list: Self =
            serde_json::from_slice(&text).map_err(|error| format!("The saved hosts in {} are damaged: {error}", path.display()))?;
        if list.version > SCHEMA {
            return Err(format!(
                "The saved hosts in {} come from a newer version of the app.",
                path.display()
            ));
        }
        Ok(list)
    }

    pub fn save(&mut self, dir: &Path) -> Result<(), String> {
        self.version = SCHEMA;
        write_json(&dir.join(HOSTS_FILE), &*self)
    }

    /// By name first, then by address, so `--host https://box:8443` works too.
    pub fn find(&self, wanted: &str) -> Option<&SavedHost> {
        self.hosts
            .iter()
            .find(|host| host.name == wanted)
            .or_else(|| self.hosts.iter().find(|host| host.address.eq_ignore_ascii_case(wanted)))
    }
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|error| format!("{} couldn't be created: {error}", dir.display()))?;
    }
    crate::config::atomic_write(path, &bytes).map_err(|error| format!("{} couldn't be saved: {error}", path.display()))
}

/// What a session connects to.
#[derive(Clone, Debug, PartialEq)]
pub enum HostRef {
    /// A saved host over pinned TLS.
    Saved(SavedHost),
    /// This machine's Hub service over its private socket. The Linux desktop never runs a host of its own.
    #[cfg(target_os = "linux")]
    LocalSocket,
}

impl From<SavedHost> for HostRef {
    fn from(host: SavedHost) -> Self {
        Self::Saved(host)
    }
}

impl HostRef {
    /// The name every confirmation and the title bar use for this host.
    pub fn name(&self) -> String {
        match self {
            HostRef::Saved(host) => host.name.clone(),
            #[cfg(target_os = "linux")]
            HostRef::LocalSocket => THIS_PC_NAME.into(),
        }
    }

    /// This machine's Hub service rather than a saved host.
    pub fn is_this_pc(&self) -> bool {
        Some(self) == this_pc().as_ref()
    }

    pub fn address(&self) -> String {
        match self {
            HostRef::Saved(host) => host.address.clone(),
            #[cfg(target_os = "linux")]
            HostRef::LocalSocket => crate::local_socket::socket_path().display().to_string(),
        }
    }
}

/// How this machine's own Hub is named on screen.
pub const THIS_PC_NAME: &str = "This PC";

/// The connection to this machine's own Hub, or None where the window runs that Hub itself (Windows). The
/// Linux desktop never runs a host: this PC's Hub is the service, reached over its socket.
#[cfg(target_os = "linux")]
pub fn this_pc() -> Option<HostRef> {
    Some(HostRef::LocalSocket)
}

#[cfg(not(target_os = "linux"))]
pub fn this_pc() -> Option<HostRef> {
    None
}

/// What "This PC" is on this system, for the list of hosts.
pub fn this_pc_about() -> &'static str {
    if this_pc().is_some() {
        "The Hub service on this PC"
    } else {
        "The Hub running in this window"
    }
}

/// Which Hub the shared screens show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    ThisPc,
    /// A saved host's name, or a name given at start that no saved host has: that is shown as an error, never
    /// replaced by this PC.
    Remote(String),
}

/// `--host`, then the environment, then the host used last, else this PC.
pub fn choose_target(flag: Option<&str>, env: Option<&str>, list: &HostList) -> Target {
    match flag.or(env).map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) if name.eq_ignore_ascii_case(THIS_PC) => Target::ThisPc,
        Some(name) => Target::Remote(list.find(name).map_or(name, |host| host.name.as_str()).to_owned()),
        None => list.last_used.clone().map_or(Target::ThisPc, Target::Remote),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Connection states

#[derive(Clone, Debug, PartialEq)]
pub enum Conn {
    Connecting,
    Live,
    /// The last answers failed. Values are from `since`; the next poll is the retry.
    Stale {
        since: Instant,
    },
    Reconnecting {
        next_try: Instant,
        why: String,
    },
    /// Nothing listens at the address.
    NotRunning {
        next_try: Instant,
    },
    /// The host takes no more tries for a while after several wrong keys.
    LockedOut {
        next_try: Instant,
    },
    /// The host doesn't know the access key: mistyped, revoked or expired.
    Denied(String),
    /// This account can't open the saved access key.
    KeyUnreadable,
    /// The access key may only read, which the host's screens need more than.
    WatchOnly,
    /// The host refused this window for another reason.
    Refused(String),
    CertificateChanged(String),
    /// A different Hub answered at the saved address.
    HostChanged(String),
    /// This account may not use the local Hub's socket. The text names the group to join.
    NoPermission(String),
    /// The host is too old to be controlled from here, or doesn't answer as a Hub.
    Incompatible(String),
    /// The host is too new for this app.
    HostNewer,
    /// First contact: the person compares this fingerprint with the host's before anything is sent.
    NeedsTrust {
        fingerprint: String,
    },
}

impl Conn {
    pub fn is_live(&self) -> bool {
        *self == Conn::Live
    }

    /// Nothing is read or sent until the person acts, so what came from this host no longer counts.
    pub fn ended(&self) -> bool {
        !matches!(
            self,
            Conn::Connecting
                | Conn::Live
                | Conn::Stale { .. }
                | Conn::Reconnecting { .. }
                | Conn::NotRunning { .. }
                | Conn::LockedOut { .. }
        )
    }

    /// How old what is shown is, once the host has stopped answering. `words` says it for a stale host.
    pub fn values_age(&self, now: Instant, last_ok: Option<Instant>) -> Option<String> {
        last_ok
            .filter(|_| matches!(self, Conn::Reconnecting { .. } | Conn::NotRunning { .. } | Conn::LockedOut { .. }))
            .map(|at| format!("values from {} ago", ago(now.saturating_duration_since(at))))
    }

    /// The state in a few words, for the title bar. The banner on the host's screens says what to do about it.
    pub fn short(&self) -> &'static str {
        match self {
            Conn::Connecting => "Connecting",
            Conn::Live => "Live",
            Conn::Stale { .. } => "No answer",
            Conn::Reconnecting { .. } => "Not reached",
            Conn::NotRunning { .. } => "Not answering",
            Conn::LockedOut { .. } => "Too many wrong keys",
            Conn::Denied(_) => "Key not accepted",
            Conn::KeyUnreadable => "Key can't be read",
            Conn::WatchOnly => "Key can only watch",
            Conn::Refused(_) => "Refused",
            Conn::CertificateChanged(_) => "Fingerprint changed",
            Conn::HostChanged(_) => "Different Hub",
            Conn::NoPermission(_) => "No permission",
            Conn::Incompatible(_) | Conn::HostNewer => "Can't be controlled",
            Conn::NeedsTrust { .. } => "Compare the fingerprint",
        }
    }

    /// As `short`, with the next try or how old the values are.
    pub fn words(&self, now: Instant) -> String {
        match self {
            Conn::Stale { since } => format!("No answer, values from {} ago", ago(now.saturating_duration_since(*since))),
            Conn::Reconnecting { next_try, .. } | Conn::NotRunning { next_try } | Conn::LockedOut { next_try } => {
                let left = next_try.saturating_duration_since(now);
                if left < Duration::from_secs(1) {
                    return format!("{}, trying again now", self.short());
                }
                format!("{}, next try in {}", self.short(), ago(left))
            }
            _ => self.short().into(),
        }
    }

    /// Why a changing control is off, for its tooltip and accessible description. None while live.
    pub fn reason(&self, now: Instant, last_ok: Option<Instant>) -> Option<String> {
        let age = self.values_age(now, last_ok).map(|age| format!(", {age}")).unwrap_or_default();
        match self {
            Conn::Live => None,
            Conn::WatchOnly => Some(WATCH_ONLY.into()),
            Conn::Stale { since } => {
                let age = ago(now.saturating_duration_since(*since));
                Some(format!("Not available. The host stopped answering {age} ago."))
            }
            _ => Some(format!("Not available. Host state: {}{age}.", self.words(now))),
        }
    }

    /// What the host or the connection said, for the app log. The screens use their own words.
    fn detail(&self) -> &str {
        match self {
            Conn::Denied(why)
            | Conn::Refused(why)
            | Conn::CertificateChanged(why)
            | Conn::HostChanged(why)
            | Conn::NoPermission(why)
            | Conn::Incompatible(why)
            | Conn::Reconnecting { why, .. } => why,
            _ => self.short(),
        }
    }
}

/// Said of every control while the access key is one that can only read.
pub const WATCH_ONLY: &str = "This access key can only watch.";

/// Why a server's tool access keeps something from an access key, in the host's own words.
pub(crate) const HIDDEN_SERVER: &str =
    "This server is hidden from tools, so this is not available here. On the server PC, change that in App settings, CLI and MCP.";
pub(crate) const NEEDS_CONTROL: &str =
    "This needs Control of this server. On the server PC, set it to Control in App settings, CLI and MCP.";
pub(crate) const RISKY_OFF: &str = "Risky actions are turned off. On the server PC, turn them on in App settings, CLI and MCP.";

/// The operations a host takes from an access key only for a server whose tool access is at least Watch only, and
/// those that need Control. It takes every other one whatever the server's access.
pub(crate) const NEED_WATCH: &[&str] = &[
    "applyCheckFix",
    "backupPlayerSearch",
    "backups",
    "checks",
    "iniHistory",
    "iniRead",
    "modCopy",
    "modReview",
    "playerHistory",
    "players",
    "serverStats",
    "standardRead",
    "standardSave",
    "startupReview",
    "statsEvents",
];
pub(crate) const NEED_CONTROL: &[&str] = &[
    "backupCancel",
    "backupCreate",
    "backupKeepWorld",
    "backupPrune",
    "backupRestore",
    "backupTest",
    "backupUndoRestore",
    "emptyStartOnce",
    "holdEmptyMods",
    "iniEdit",
    "wipe",
];

/// How long ago, or how long until, in the words the screens use.
pub fn ago(duration: Duration) -> String {
    let seconds = duration.as_secs();
    match seconds {
        0..=89 => format!("{seconds} s"),
        90..=5399 => format!("{} min", (seconds + 30) / 60),
        _ => format!("{} h", (seconds + 1800) / 3600),
    }
}

/// What went wrong talking to a host, as far as the connection is concerned.
#[derive(Debug, PartialEq)]
enum Failure {
    /// No answer: the request may or may not have reached the host.
    NoAnswer(String),
    /// The connection was refused, so nothing was sent.
    Refused,
    RateLimited(Duration),
    /// The host answered, and the answer stops the connection until the person acts.
    Final(Conn),
    /// The host answered this one request with a refusal (a player who left, a backup removed meanwhile); the
    /// connection is as it was.
    Answered(String),
}

/// As `classify`, for a request on a working connection: a refusal that names what is missing or not allowed
/// is that request's answer, not the end of the connection. Only an unknown key, a different Hub or a broken
/// protocol still end it.
fn classify_request(error: &host_client::Error) -> Failure {
    let message = error.body["message"].as_str().unwrap_or("The host refused it").to_owned();
    match classify(error) {
        Failure::Final(Conn::Refused(_)) if error.body["error"] != "socket_unsafe" => Failure::Answered(message),
        Failure::Final(Conn::Incompatible(_)) if error.body["error"] == "unsupported" => Failure::Answered(message),
        other => other,
    }
}

fn classify(error: &host_client::Error) -> Failure {
    let body = &error.body;
    let message = body["message"].as_str().unwrap_or("no details").to_owned();
    match body["error"].as_str() {
        Some("pin_mismatch") => Failure::Final(Conn::CertificateChanged(message)),
        Some("host_changed" | "host_mismatch") => Failure::Final(Conn::HostChanged(message)),
        Some("trust_required") => Failure::Final(Conn::NeedsTrust {
            fingerprint: body["fingerprint"].as_str().unwrap_or_default().to_owned(),
        }),
        Some("remote_protocol" | "unsupported") => Failure::Final(Conn::Incompatible(message)),
        Some("socket_denied") => Failure::Final(Conn::NoPermission(message)),
        Some("socket_unsafe") => Failure::Final(Conn::Refused(message)),
        Some("remote_connection") if body["refused"] == true => Failure::Refused,
        Some("unauthorized") => Failure::Final(Conn::Denied(message)),
        Some("watch_only") => Failure::Final(Conn::WatchOnly),
        _ if error.exit == 4 => Failure::Final(Conn::Refused(message)),
        _ if error.exit == 7 => {
            let wait = body["retryAfter"]
                .as_str()
                .and_then(|text| text.trim().parse::<u64>().ok())
                .unwrap_or(60);
            // A malformed Retry-After must neither spin the worker nor overflow Instant.
            let wait = Duration::from_secs(wait.clamp(1, 86_400));
            // The host's words for its login lockout. A full connection pool answers 429 too.
            if body["error"].as_str().is_some_and(|error| error.starts_with("too many wrong")) {
                return Failure::Final(Conn::LockedOut {
                    next_try: Instant::now() + wait,
                });
            }
            Failure::RateLimited(wait)
        }
        _ => Failure::NoAnswer(message),
    }
}

fn backoff(failures: u32) -> Duration {
    Duration::from_secs(1u64 << failures.min(6)).min(BACKOFF_MAX)
}

/// The connection state machine, apart from any network so it can be tested on its own.
#[derive(Debug)]
pub struct Machine {
    pub conn: Conn,
    pub last_ok: Option<Instant>,
    failures: u32,
    /// Reads in a row that changed nothing shown, with nothing counting down, waiting or sent meanwhile.
    quiet: u32,
}

impl Default for Machine {
    fn default() -> Self {
        Self {
            conn: Conn::Connecting,
            last_ok: None,
            failures: 0,
            quiet: 0,
        }
    }
}

impl Machine {
    fn answered(&mut self, now: Instant) {
        self.conn = Conn::Live;
        self.last_ok = Some(now);
        self.failures = 0;
    }

    fn failed(&mut self, failure: Failure, now: Instant) {
        // An answer to one request says the connection works.
        if matches!(failure, Failure::Answered(_)) {
            return;
        }
        self.failures += 1;
        self.conn = match failure {
            Failure::Answered(_) => unreachable!("returned above"),
            Failure::Final(conn) => conn,
            Failure::RateLimited(wait) => Conn::Reconnecting {
                next_try: now + wait,
                why: "the host asked to slow down".into(),
            },
            Failure::Refused => Conn::NotRunning {
                next_try: now + backoff(self.failures),
            },
            Failure::NoAnswer(why) => match self.last_ok {
                Some(since) if self.failures < STALE_TRIES => Conn::Stale { since },
                _ => Conn::Reconnecting {
                    next_try: now + backoff(self.failures),
                    why,
                },
            },
        };
    }

    /// When the worker reads the host next. None waits for the person.
    fn next_poll(&self, now: Instant) -> Option<Instant> {
        match &self.conn {
            Conn::Connecting => Some(now),
            Conn::Live if self.quiet >= QUIET_POLLS => Some(now + IDLE_POLL),
            Conn::Live | Conn::Stale { .. } => Some(now + POLL),
            Conn::Reconnecting { next_try, .. } | Conn::NotRunning { next_try } | Conn::LockedOut { next_try } => Some(*next_try),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// What the screens see

#[derive(Clone, Debug, PartialEq)]
pub struct RemoteServer {
    pub id: String,
    pub name: String,
    pub map: String,
    pub state: String,
    pub players: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Sending,
    /// The host took it. A job carries on there whatever this client does.
    Accepted {
        job: Option<String>,
    },
    Failed(String),
    /// No answer came. It is looked up by its request id when the person asks, never sent again by itself.
    Unknown,
}

#[derive(Clone, Debug)]
pub struct CommandRecord {
    pub request_id: String,
    pub label: String,
    pub outcome: Outcome,
    /// How an accepted removal or wipe ended on the host, once it has, or why it did not and what to do.
    pub ended: Option<Result<(), String>>,
    /// What the host says a settings copy did.
    pub said: Option<String>,
    pub profile: String,
    operation: &'static str,
    path: String,
    // The request body is scrubbed on settlement. Keep only the non-secret restore correlation ID.
    pub(crate) restore_plan: Option<String>,
    body: Value,
}

fn restore_plan_id(operation: &str, body: &Value) -> Option<String> {
    if operation != "backupRestore" {
        return None;
    }
    body.get("planId")?.as_str().map(str::to_owned)
}

impl CommandRecord {
    pub(crate) fn plan_id(&self) -> Option<&str> {
        self.restore_plan.as_deref()
    }

    /// The capability the command was sent as, such as `stop`.
    pub fn operation(&self) -> &'static str {
        self.operation
    }

    /// The host's job to read until it ends. A removed server is gone from the list, so nothing else here would
    /// say that its files are still on the host. Nor would anything say that a wipe has failed.
    pub(crate) fn followed_job(&self) -> Option<&str> {
        match &self.outcome {
            Outcome::Accepted { job } if matches!(self.operation, "profileRemove" | "wipe") && self.ended.is_none() => job.as_deref(),
            _ => None,
        }
    }

    /// A command the host took as job `job`, as the screens' tests find one.
    #[cfg(test)]
    pub(crate) fn accepted_for_test(profile: &str, operation: &'static str, job: &str) -> Self {
        Self {
            request_id: request_id(),
            label: format!("{operation} {profile}"),
            outcome: Outcome::Accepted { job: Some(job.to_owned()) },
            ended: None,
            said: None,
            profile: profile.to_owned(),
            operation,
            path: String::new(),
            restore_plan: None,
            body: Value::Null,
        }
    }
}

/// The host's value for a field that changed since editing began.
#[derive(Clone, Debug, PartialEq)]
pub struct Theirs {
    pub value: Value,
    pub by: String,
    pub at_ms: Option<i64>,
    pub revision: String,
}

/// One changed field not yet on the host. Written to the client's own file without secrets.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Draft {
    pub host_id: String,
    pub profile_id: String,
    pub group: String,
    pub field: String,
    /// The group's revision and the field's value when editing began.
    pub base_revision: String,
    pub base: Value,
    pub value: Value,
    #[serde(skip)]
    pub conflict: Option<Theirs>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SaveState {
    Saving,
    Saved,
    NotSaved(String),
}

/// An answer to a read or a preview, with when it came.
#[derive(Clone, Debug)]
pub struct Fetched {
    pub at: Instant,
    pub result: Result<Value, String>,
}

/// Optional metadata from the last successful list, replaced as a unit on every poll.
/// A new response without this extension must not inherit an earlier clock or grants.
#[derive(Default)]
pub(crate) struct ScheduleFeed {
    pub(crate) access_since: Option<Instant>,
    pub(crate) clock: Option<(chrono::NaiveDateTime, String)>,
    pub(crate) version: Option<u64>,
    pub(crate) profiles: BTreeMap<String, (Value, Value)>,
}

impl ScheduleFeed {
    pub(crate) fn from_list(body: &Value) -> Self {
        let clock = (|| {
            let utc = chrono::DateTime::parse_from_rfc3339(body["hostTimeUtc"].as_str()?).ok()?;
            let offset = body["utcOffsetSeconds"].as_i64().filter(|v| (-50_400..=50_400).contains(v))?;
            let local = utc.naive_utc().checked_add_signed(chrono::TimeDelta::seconds(offset))?;
            let zone = body["zoneName"]
                .as_str()
                .filter(|zone| !zone.is_empty())
                .unwrap_or("zone unavailable");
            Some((local, zone.to_string()))
        })();
        let profiles = body["profiles"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| {
                let id = p["id"].as_str()?;
                Some((id.to_owned(), (p["revisions"].clone(), body["schedules"][id].clone())))
            })
            .collect();
        Self {
            access_since: Some(Instant::now()),
            clock,
            version: body.get("scheduleVersion").map(|v| v.as_u64().unwrap_or(0)),
            profiles,
        }
    }
}

#[derive(Default)]
pub struct View {
    pub machine: Machine,
    pub host_id: Option<String>,
    pub os: String,
    pub app_version: String,
    /// The capability document's `features` and `operations`.
    pub features: Value,
    pub operations: Value,
    /// What the host has but refuses this access key: operations, and fields of a server's settings. An older
    /// host doesn't say, so its refusals are only known once it answers.
    pub(crate) refused_operations: std::collections::BTreeSet<String>,
    pub(crate) refused_fields: std::collections::BTreeSet<String>,
    /// This access key obeys the access each server gives tools, rather than permissions of its own.
    pub(crate) tool_controls: bool,
    pub servers: Vec<RemoteServer>,
    pub(crate) schedule: ScheduleFeed,
    /// Each loaded profile with its settings and revisions, by profile id.
    pub settings: BTreeMap<String, Value>,
    /// Reading app settings can fail independently of saving a draft or polling the server list.
    pub(crate) app_load_error: Option<String>,
    pub(crate) app_refresh_pending: bool,
    pub(crate) profile_load_errors: BTreeMap<String, String>,
    pub drafts: Vec<Draft>,
    pub(crate) draft_write_failed: bool,
    pub(crate) draft_read_failed: bool,
    pub(crate) pending_ini_disk: std::collections::BTreeSet<(String, String)>,
    /// Drafts read back from the file at the first connection, until the person reviews or discards them.
    pub(crate) earlier_drafts: Vec<(String, String, String)>,
    pub saves: BTreeMap<String, SaveState>,
    pub commands: Vec<CommandRecord>,
    /// Answers to reads and previews, by the key the screens asked under.
    pub reads: BTreeMap<String, Fetched>,
    /// Permit a short retry of an interrupted listing without treating a refusal as a network failure.
    pub(crate) interrupted_listing: Option<(String, Instant)>,
    /// Seconds left of each server's stop or restart countdown as the host's list last gave them, by profile id.
    /// A host that doesn't send them leaves this empty.
    pub countdowns: BTreeMap<String, u64>,
    /// What each server waits in line to do ("start", "update", "restart" or "update and restart") as the host's
    /// list last said, by profile id.
    pub(crate) waiting: BTreeMap<String, crate::engine::Waiting>,
    /// Host-wide startup pause, absent on older hosts.
    pub start_wait_reason: Option<String>,
    /// The running server whose settings this window has unlocked. Its files are saved past the host's own lock
    /// and wait there for the next start.
    pub(crate) unlocked: Option<String>,
    /// Console commands the host answered, as lines for that server's console: the server's id, when the answer came,
    /// then the command and its answer. The console takes them once it is open.
    pub(crate) answers: Vec<(String, chrono::DateTime<chrono::Local>, [String; 2])>,
    /// Moves on whenever the servers, their settings or the drafts change, so the screens copy them again.
    pub generation: u64,
}

/// A console command and what the server said to it, as the host tells it.
fn console_answer(command: &str, reply: &Value) -> [String; 2] {
    let answer = match reply["response"].as_str() {
        Some(text) if reply["responseComplete"] == false => format!("{text} [incomplete reply]"),
        Some(text) => text.to_owned(),
        None => reply["warning"].as_str().unwrap_or_default().to_owned(),
    };
    [format!("> {command}"), answer]
}

impl View {
    fn restore_drafts(&mut self, drafts: Vec<Draft>) {
        self.earlier_drafts = drafts
            .iter()
            .map(|d| (d.profile_id.clone(), d.group.clone(), d.field.clone()))
            .collect();
        self.drafts = drafts;
    }

    pub(crate) fn ini_storage(&self, profile: &str, file: &str) -> Option<&'static str> {
        let draft = self.ini_draft(profile, file)?;
        Some(if !kept_on_disk(draft) {
            "Not saved on this PC, because it holds passwords or other private values. Closing the Hub loses it."
        } else if self.draft_write_failed || self.draft_read_failed {
            "Couldn't be saved on this PC. Closing the Hub loses it."
        } else if self.pending_ini_disk.contains(&(profile.into(), file.into())) {
            "Saving your unsaved changes on this PC"
        } else {
            "Your unsaved changes are kept on this PC"
        })
    }

    fn touched(&mut self, profile: &str, group: &str, field: &str) {
        if group == INI_GROUP {
            self.pending_ini_disk.insert((profile.into(), field.into()));
        }
        self.earlier_drafts.retain(|(p, g, f)| p != profile || g != group || f != field);
    }

    /// The banner applies only to untouched edits from the prior session. Newly
    /// typed values (including secrets) must survive even if a host read is slow.
    pub(crate) fn discard_earlier_drafts(&mut self) {
        let earlier = std::mem::take(&mut self.earlier_drafts);
        self.drafts
            .retain(|d| !earlier.iter().any(|(p, g, f)| p == &d.profile_id && g == &d.group && f == &d.field));
        self.generation += 1;
    }

    fn finish_profile_load(&mut self, id: &str, result: Result<Value, String>) -> bool {
        let result = result.and_then(|body| {
            let profile = &body["profile"];
            if profile["id"] != id || !profile["settings"].is_object() {
                return Err("The host returned incomplete or mismatched server settings.".into());
            }
            Ok(profile.clone())
        });
        match result {
            Ok(profile) => {
                let recovered = self.profile_load_errors.remove(id).is_some();
                if self.settings.get(id) == Some(&profile) {
                    return recovered;
                }
                self.settings.insert(id.to_owned(), profile);
                self.generation += 1;
                true
            }
            Err(why) => {
                if self.profile_load_errors.get(id) == Some(&why) {
                    return false;
                }
                self.profile_load_errors.insert(id.to_owned(), why);
                true
            }
        }
    }

    /// Whether the window needs a frame, including when a retry clears an error.
    pub(crate) fn finish_app_load(&mut self, result: Result<Value, String>) -> bool {
        self.app_refresh_pending = false;
        let loaded = match result {
            Ok(body) if body["settings"]["app"].is_object() && body["revisions"]["app"].is_string() => body,
            Ok(_) => {
                self.app_load_error = Some("The host returned incomplete app settings.".into());
                return true;
            }
            Err(why) => {
                self.app_load_error = Some(why);
                return true;
            }
        };
        let recovered = self.app_load_error.take().is_some();
        // An unchanged refresh of shared settings needn't rebuild every profile in the UI.
        if self.settings.get(APP_SETTINGS) != Some(&loaded) {
            self.settings.insert(APP_SETTINGS.into(), loaded);
            self.generation += 1;
            return true;
        }
        recovered
    }

    /// The host has the operation and lets this access key use it.
    pub fn has_operation(&self, operation: &str) -> bool {
        self.operations[operation].as_u64() == Some(1) && !self.refused_operations.contains(operation)
    }

    /// The host has the operation and keeps it from this access key.
    pub fn refuses(&self, operation: &str) -> bool {
        self.refused_operations.contains(operation)
    }

    /// The host has the operation, whether or not this access key may use it. An older host doesn't.
    pub fn knows(&self, operation: &str) -> bool {
        self.has_operation(operation) || self.refuses(operation)
    }

    /// Why `operation` isn't offered on the host named `host`, or None when it is.
    pub fn operation_refusal(&self, operation: &str, host: &str) -> Option<String> {
        if self.has_operation(operation) {
            None
        } else if self.refuses("stop") && self.refuses("profileEdit") {
            Some(WATCH_ONLY.into())
        } else if self.refuses(operation) {
            Some(do_it_there(host))
        } else {
            Some(format!("{host} needs a newer Ark Server Hub for this."))
        }
    }

    /// The tool access of a server this access key has to obey, once its settings are read. None when the key has
    /// permissions of its own, or the host doesn't say.
    pub(crate) fn tool_access(&self, profile: &str) -> Option<u64> {
        let settings = self.settings.get(profile).filter(|_| self.tool_controls)?;
        settings["settings"]["identity_and_network"]["tool_access"].as_u64()
    }

    /// Why the server `profile` isn't open to this access key at all, or not for changes that need `control`.
    pub(crate) fn server_refusal(&self, profile: &str, control: bool) -> Option<&'static str> {
        let access = self.tool_access(profile)?;
        if access < u64::from(crate::config::WATCH_ONLY) {
            return Some(HIDDEN_SERVER);
        }
        (control && access < u64::from(crate::config::CONTROL)).then_some(NEEDS_CONTROL)
    }

    /// Why the server `profile` isn't open to `operation`, or None.
    pub(crate) fn access_refusal(&self, operation: &str, profile: &str) -> Option<&'static str> {
        let control = NEED_CONTROL.contains(&operation);
        (control || NEED_WATCH.contains(&operation))
            .then(|| self.server_refusal(profile, control))
            .flatten()
    }

    /// As `access_refusal`, for the server a request's `path` is about.
    pub(crate) fn path_refusal(&self, operation: &str, path: &str) -> Option<&'static str> {
        let id = path.strip_prefix("/api/host/1/profiles/")?.split(['/', '?']).next()?;
        self.access_refusal(operation, &crate::web::decoded(id))
    }

    /// Why a check's `fix` on the server `profile` isn't open to this access key, or None. A fix for the whole host
    /// goes with the other host-wide changes, and one that only opens a page needs nothing more.
    pub(crate) fn fix_refusal(&self, fix: &Value, host: &str, profile: &str) -> Option<String> {
        // An operation the host keeps from a key that lacks what the fix needs.
        let same_need = match fix["permission"].as_str() {
            Some("host") if self.tool_controls => return Some(do_it_there(host)),
            Some("host") => "steamcmdSetup",
            Some("operate") => "start",
            Some("configure") => "profileEdit",
            Some("configure+credentials") => "settingsCopy",
            _ => "applyCheckFix",
        };
        if self.refuses(same_need) {
            return self.operation_refusal(same_need, host);
        }
        self.operation_refusal("applyCheckFix", host)
            .or_else(|| self.server_refusal(profile, fix["kind"] != "get_runtime").map(str::to_owned))
    }

    /// Why the host named `host` keeps a field of a server's settings from this access key. The field keeps its
    /// stored value, and a save never sends it.
    pub fn field_refusal(&self, field: &str, host: &str) -> Option<String> {
        self.refused_fields.contains(field).then(|| do_it_there(host))
    }

    /// Drafts of `profile` the host won't take from here, such as ones kept from before it said so.
    pub fn refused_drafts<'a>(&'a self, profile: &'a str) -> impl Iterator<Item = &'a Draft> {
        self.drafts.iter().filter(move |d| d.profile_id == profile && self.draft_refused(d))
    }

    pub(crate) fn draft_refused(&self, draft: &Draft) -> bool {
        draft.profile_id != APP_SETTINGS
            && draft.group != INI_GROUP
            && (self.refused_fields.contains(&draft.field) || field_unsupported(&draft.field, &self.features).is_some())
    }

    /// Records or updates the person's value for a field. A password is write-only: its draft has no base, lives
    /// only in memory and is never written to the drafts file.
    pub fn set_draft(&mut self, profile: &str, group: &str, field: &str, value: Value) -> bool {
        let Some(host) = self.host_id.clone() else { return false };
        let Some(loaded) = self.settings.get(profile) else { return false };
        let base = if group == PASSWORDS {
            Value::Null
        } else {
            loaded["settings"][group][field].clone()
        };
        let base_revision = loaded["revisions"][group].as_str().unwrap_or_default().to_owned();
        self.touched(profile, group, field);
        let at = self
            .drafts
            .iter()
            .position(|d| d.profile_id == profile && d.group == group && d.field == field);
        match at {
            // A write-only field's null base means "unknown". A null edit
            // explicitly clears the host's value and must survive comparison.
            Some(at) if group != PASSWORDS && self.drafts[at].base == value => {
                self.drafts.remove(at);
            }
            Some(at) => self.drafts[at].value = value,
            None if group != PASSWORDS && base == value => {}
            None => self.drafts.push(Draft {
                host_id: host,
                profile_id: profile.into(),
                group: group.into(),
                field: field.into(),
                base_revision,
                base,
                value,
                conflict: None,
            }),
        }
        self.saves.remove(profile);
        true
    }

    pub fn draft(&self, profile: &str, group: &str, field: &str) -> Option<&Draft> {
        self.drafts
            .iter()
            .find(|d| d.profile_id == profile && d.group == group && d.field == field)
    }

    /// Capture the user's selection now. A save can wait behind network requests
    /// while the same editor is still accepting input.
    pub(crate) fn save_command(&self, profile: &str, file: Option<&str>) -> Command {
        let drafts = self
            .drafts
            .iter()
            .filter(|d| d.profile_id == profile && d.conflict.is_none())
            .filter(|d| file.is_none_or(|name| d.group == INI_GROUP && d.field == name))
            .cloned()
            .collect();
        if self.unlocked.as_deref() == Some(profile) {
            Command::SaveUnlocked(drafts)
        } else {
            Command::Save(drafts)
        }
    }

    fn still_pending(&self, draft: &Draft) -> bool {
        self.host_id.as_ref() == Some(&draft.host_id)
            && draft.conflict.is_none()
            && self.draft(&draft.profile_id, &draft.group, &draft.field) == Some(draft)
    }

    /// A dashboard switch can wait behind other requests. Only the field the
    /// user confirmed may be sent, and only if its draft still matches exactly.
    fn drafts_for_save<'a>(&'a self, profile: &str, switch: Option<&DashboardSwitch>, confirmed: &'a [Draft]) -> Option<Vec<&'a Draft>> {
        if let Some(DashboardSwitch { draft: expected, cluster }) = switch {
            let current = self.draft(profile, "schedule", &expected.field)?;
            let loaded = self.settings.get(profile)?;
            if current != expected
                || current.conflict.is_some()
                || self.host_id.as_ref() != Some(&current.host_id)
                // Moving clusters changes launch_and_map, not the schedule revision.
                || cluster.as_deref().is_some_and(|id| loaded["settings"]["launch_and_map"]["cluster_id"].as_str() != Some(id))
                || loaded["settings"]["schedule"]["skip_multi"] != false
                || loaded["revisions"]["schedule"].as_str() != Some(current.base_revision.as_str())
            {
                return None;
            }
            return Some(vec![current]);
        }
        let settings: Vec<_> = confirmed
            .iter()
            .filter(|d| d.profile_id == profile && d.group != INI_GROUP)
            .collect();
        // Don't send half a settings change if the user edited or discarded part of it.
        let unchanged = settings.iter().all(|d| self.still_pending(d));
        // One refused field has the host refuse the whole save, so it stays here and the rest goes.
        unchanged.then(|| settings.into_iter().filter(|d| !self.draft_refused(d)).collect())
    }

    /// Keep mine: the next save sends this value against the host's current one. Nothing is sent now.
    pub fn keep_mine(&mut self, profile: &str, field: &str) {
        let mut moved = Vec::new();
        for draft in self.drafts.iter_mut().filter(|d| d.profile_id == profile && d.field == field) {
            if let Some(theirs) = draft.conflict.take() {
                draft.base = theirs.value;
                moved.push((draft.group.clone(), theirs.revision.clone()));
                draft.base_revision = theirs.revision;
            }
        }
        // One commit names one base revision per group, so the group's other drafts move to it too; each
        // still carries its own base value, which the host compares.
        for (group, revision) in moved {
            for draft in self.drafts.iter_mut().filter(|d| d.profile_id == profile && d.group == group) {
                draft.base_revision.clone_from(&revision);
            }
        }
    }

    /// Records the text of one of a server's game INI files as edited here, against the text and revision the
    /// host served. The same text as the host's drops the draft. A draft marked as changed on the host keeps
    /// its mark until the person chooses.
    pub fn set_ini_draft(&mut self, profile: &str, file: &str, base_revision: &str, base: &str, value: &str) -> bool {
        let Some(host) = self.host_id.clone() else { return false };
        let at = self
            .drafts
            .iter()
            .position(|d| d.profile_id == profile && d.group == INI_GROUP && d.field == file);
        match at {
            Some(at) if self.drafts[at].value == value && self.drafts[at].conflict.is_none() => return true,
            Some(at) if self.drafts[at].base == value && self.drafts[at].conflict.is_none() => {
                self.drafts.remove(at);
            }
            Some(at) => self.drafts[at].value = json!(value),
            None if base == value => return true,
            None => self.drafts.push(Draft {
                host_id: host,
                profile_id: profile.into(),
                group: INI_GROUP.into(),
                field: file.into(),
                base_revision: base_revision.into(),
                base: json!(base),
                value: json!(value),
                conflict: None,
            }),
        }
        self.touched(profile, INI_GROUP, file);
        self.saves.remove(profile);
        true
    }

    /// The text of a server's game INI file as edited here, when it differs from the host's.
    pub fn ini_draft(&self, profile: &str, file: &str) -> Option<&Draft> {
        self.draft(profile, INI_GROUP, file)
    }

    /// Keep mine for an INI file changed on the host meanwhile: the edits made here are put on the host's
    /// current text, which becomes the base, so a save changes only what was edited here. An edit that can't
    /// be told key by key keeps the whole text as typed. Nothing is sent now.
    pub fn keep_mine_ini(&mut self, profile: &str, file: &str) {
        for draft in self
            .drafts
            .iter_mut()
            .filter(|d| d.profile_id == profile && d.group == INI_GROUP && d.field == file)
        {
            let Some(theirs) = draft.conflict.take() else { continue };
            let (base, mine, current) = (
                draft.base.as_str().unwrap_or_default(),
                draft.value.as_str().unwrap_or_default(),
                theirs.value.as_str().unwrap_or_default(),
            );
            let rebased = match ini_key_edits(base, mine) {
                Some(edits) => apply_ini_edits(current, &edits),
                None => mine.to_owned(),
            };
            draft.value = json!(rebased);
            draft.base = theirs.value;
            draft.base_revision = theirs.revision;
        }
    }

    /// Use theirs: the draft goes, and the host's value shows.
    pub fn use_theirs(&mut self, profile: &str, field: &str) {
        self.drafts.retain(|d| !(d.profile_id == profile && d.field == field));
    }

    /// What closing now would lose or leave unanswered, in words naming the servers.
    pub fn close_blockers(&self) -> Vec<String> {
        let name = |id: &str| match id {
            APP_SETTINGS => "the app settings".to_owned(),
            _ => self.servers.iter().find(|s| s.id == id).map_or(id.to_owned(), |s| s.name.clone()),
        };
        let mut lines = Vec::new();
        let mut edited: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for draft in &self.drafts {
            // A file keeps its own name. A setting's is a wire name, such as max_players.
            let field = if draft.group == INI_GROUP {
                draft.field.clone()
            } else {
                draft.field.replace('_', " ")
            };
            edited.entry(name(&draft.profile_id)).or_default().push(field);
        }
        for (server, fields) in edited {
            lines.push(format!("Unsaved edits to {server}: {}", fields.join(", ")));
        }
        for (profile, state) in &self.saves {
            if *state == SaveState::Saving {
                lines.push(format!("A save to {} has no answer yet", name(profile)));
            }
        }
        for command in &self.commands {
            match command.outcome {
                Outcome::Sending => lines.push(format!("{} has no answer yet", command.label)),
                Outcome::Unknown => lines.push(format!("{}: not known whether it was done", command.label)),
                _ => {}
            }
        }
        lines
    }
}

fn do_it_there(host: &str) -> String {
    format!("Do this on {host} itself.")
}

/// Why a host can't take a field at all, from what it reports it has, not from this PC's system.
pub fn field_unsupported(field: &str, features: &Value) -> Option<&'static str> {
    match field {
        "cpu_mask" | "cpu_extra" if features["cpuPinning"] == false => {
            Some("This host doesn't support CPU pinning. The stored value is kept.")
        }
        "firewall_rule" if features["firewallMethod"] != "windows_firewall" => {
            Some("This host doesn't let the Hub open game ports itself. The stored value is kept.")
        }
        _ => None,
    }
}

/// One INI key changed between two texts of a file, as `iniEdit` takes it: the key's value as typed (None takes
/// the line out) and the value it had when editing began (None when it wasn't there).
#[derive(Clone, Debug, PartialEq)]
pub struct IniKeyEdit {
    pub section: String,
    pub key: String,
    pub value: Option<String>,
    pub base: Option<String>,
}

/// The keys changed from `base` to `mine`, each a single plain line. None when the change is more than that (a
/// list key, a repeated line, a comment, the order of lines, a hidden value), so the whole text is sent instead.
pub fn ini_key_edits(base: &str, mine: &str) -> Option<Vec<IniKeyEdit>> {
    let repeatable: Vec<String> = crate::ini::REPEATABLE.iter().map(|key| (*key).to_owned()).collect();
    let before = crate::ini::entries_with(base, &repeatable);
    let after = crate::ini::entries_with(mine, &repeatable);
    let same =
        |a: &crate::ini::Entry, b: &crate::ini::Entry| a.section.eq_ignore_ascii_case(&b.section) && a.key.eq_ignore_ascii_case(&b.key);
    let single = |entry: &crate::ini::Entry| -> Option<String> {
        let [line] = entry.lines.as_slice() else { return None };
        let value = line.split_once('=')?.1.trim().to_owned();
        (!entry.list && !value.contains("[hidden]")).then_some(value)
    };
    let mut edits = Vec::new();
    for entry in &after {
        let old = before.iter().find(|old| same(old, entry));
        if old.is_some_and(|old| old.lines == entry.lines) {
            continue;
        }
        edits.push(IniKeyEdit {
            section: entry.section.clone(),
            key: entry.key.clone(),
            value: Some(single(entry)?),
            base: match old {
                Some(old) => Some(single(old)?),
                None => None,
            },
        });
    }
    for old in before.iter().filter(|old| !after.iter().any(|entry| same(old, entry))) {
        edits.push(IniKeyEdit {
            section: old.section.clone(),
            key: old.key.clone(),
            value: None,
            base: Some(single(old)?),
        });
    }
    let plain = edits.iter().all(|edit| {
        !edit.key.is_empty()
            && edit.key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && !crate::settings_file::is_secret(&edit.key, edit.value.as_deref().unwrap_or_default())
            && !crate::settings_file::is_secret(&edit.key, edit.base.as_deref().unwrap_or_default())
            && !crate::settings_file::is_secret(&edit.key, "")
    });
    (plain && apply_ini_edits(base, &edits) == mine).then_some(edits)
}

/// `text` with each edit made as this window makes it.
pub fn apply_ini_edits(text: &str, edits: &[IniKeyEdit]) -> String {
    edits.iter().fold(text.to_owned(), |text, edit| match &edit.value {
        Some(value) => crate::ini::set(&text, &edit.section, &edit.key, value),
        None => crate::ini::remove_key(&text, &edit.section, &edit.key).0,
    })
}

/// The `iniEdit` body for an INI draft: the changed keys with their values when editing began, so the host takes
/// them over other changes to the file, or else the whole text against the revision it was read at.
pub fn ini_edit_body(draft: &Draft) -> Value {
    let (base, mine) = (draft.base.as_str().unwrap_or_default(), draft.value.as_str().unwrap_or_default());
    let mut body = json!({"file": draft.field, "baseRevision": draft.base_revision});
    match ini_key_edits(base, mine).filter(|edits| !edits.is_empty()) {
        Some(edits) => {
            body["edits"] = edits
                .iter()
                .map(|edit| json!({"section": edit.section, "key": edit.key, "value": edit.value, "base": edit.base}))
                .collect();
        }
        None => body["content"] = json!(mine),
    }
    body
}

// ---------------------------------------------------------------------------------------------------------------
// The worker

/// A request the shared screens make of the host: an operation the host advertises, sent once with its own
/// request id and recorded with its outcome.
#[derive(Clone, Debug)]
pub struct Call {
    pub profile: Option<String>,
    /// What the person did, naming the server, for the outcome line and the close question.
    pub label: String,
    /// The capability name the host must advertise, such as `backupCreate`.
    pub operation: &'static str,
    pub path: String,
    pub body: Value,
}

pub struct DashboardSwitch {
    pub draft: Draft,
    pub cluster: Option<String>,
}

pub enum Command {
    /// Try now instead of at the next planned try.
    Retry,
    /// The person compared and accepted this key fingerprint at first contact.
    Trust(String),
    /// A recorded mutation.
    Call(Call),
    /// A read whose answer the screens show, kept in `View::reads` under `key`.
    Read {
        key: String,
        operation: &'static str,
        path: String,
    },
    /// The first half of a destructive operation: what it would do, with its plan id, kept under `key`. It
    /// changes nothing on the host, so it carries no request id.
    Preview {
        key: String,
        operation: &'static str,
        path: String,
        body: Value,
    },
    /// Deliver sensitive archive bytes directly to the file writer, never to the view cache.
    Download {
        path: String,
        body: Value,
        reply: mpsc::Sender<Result<Value, String>>,
    },
    Load(String),
    /// The settings or INI drafts explicitly selected at the time of the click.
    Save(Vec<Draft>),
    /// The same for a server whose settings were unlocked while it runs.
    SaveUnlocked(Vec<Draft>),
    /// Only the schedule field confirmed by a dashboard bulk action, never INI files.
    SaveSwitch(Box<DashboardSwitch>),
    /// Ask the host what became of a request that had no answer, by sending the same request id.
    CheckOutcome(String),
    PersistDrafts,
    /// Forget the drafts for this host, also on disk.
    DiscardDrafts,
    Stop,
}

impl Command {
    fn is_passive_read(&self) -> bool {
        matches!(self, Self::Read { .. } | Self::Download { .. }) || matches!(self, Self::Load(profile) if profile == APP_SETTINGS)
    }
}

pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// A server as the host's list gives it: what the screens show, its revisions, the seconds left of its countdown
/// and what it waits in line to do.
type Listed = (RemoteServer, Value, Option<u64>, Option<crate::engine::Waiting>);

struct Listing {
    listed: Vec<Listed>,
    reason: Option<String>,
    schedule: ScheduleFeed,
}

/// One host's connection. Its worker runs apart from the window's frames.
pub struct Session {
    pub host: HostRef,
    pub view: Arc<Mutex<View>>,
    send: mpsc::Sender<Command>,
    done: mpsc::Receiver<()>,
}

pub fn lock(view: &Mutex<View>) -> MutexGuard<'_, View> {
    view.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Session {
    pub(crate) fn download_sender(&self) -> mpsc::Sender<Command> {
        self.send.clone()
    }

    /// `dir` holds the drafts file and the host pins.
    pub fn start(host: impl Into<HostRef>, dir: PathBuf, wake: Wake) -> Self {
        #[cfg(target_os = "linux")]
        let socket = crate::local_socket::socket_path();
        #[cfg(not(target_os = "linux"))]
        let socket = PathBuf::new();
        Self::start_with_socket(host, dir, wake, socket)
    }

    /// As `start`, reaching this machine's Hub at `socket` rather than where the service puts it.
    pub(crate) fn start_with_socket(host: impl Into<HostRef>, dir: PathBuf, wake: Wake, socket: PathBuf) -> Self {
        let host = host.into();
        let view = Arc::new(Mutex::new(View::default()));
        let (send, commands) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let worker = Worker {
            host: host.clone(),
            dir,
            view: view.clone(),
            wake,
            link: None,
            recheck: false,
            trust: None,
            socket,
        };
        let spawned = std::thread::Builder::new().name("remote host".into()).spawn(move || {
            worker.run(commands);
            let _ = finished.send(());
        });
        if let Err(error) = spawned {
            lock(&view).machine.conn = Conn::Reconnecting {
                next_try: Instant::now() + BACKOFF_MAX,
                why: format!("the connection worker couldn't start: {error}"),
            };
        }
        Self { host, view, send, done }
    }

    /// A session with no worker: what the screens send waits on the returned receiver, and the view is the
    /// test's to fill.
    #[cfg(test)]
    pub(crate) fn detached(host: impl Into<HostRef>) -> (Self, mpsc::Receiver<Command>) {
        let (send, commands) = mpsc::channel();
        let (_, done) = mpsc::channel();
        let session = Self {
            host: host.into(),
            view: Arc::default(),
            send,
            done,
        };
        (session, commands)
    }

    pub fn send(&self, command: Command) {
        let _ = self.send.send(command);
    }

    /// Ends the worker after the commands already sent, waiting at most `wait`, so closing or switching never
    /// leaves a second worker behind and a discard reaches the drafts file.
    pub fn stop(&self, wait: Duration) -> bool {
        self.send(Command::Stop);
        self.done.recv_timeout(wait).is_ok()
    }
}

/// How the worker reaches its host once connected.
enum Link {
    Tls {
        client: Client,
        peer: Peer,
    },
    /// This machine's Hub over its private socket, where the account's groups decide what it may do.
    #[cfg(target_os = "linux")]
    Socket {
        caps: Value,
        path: PathBuf,
    },
}

/// What the desktop calls itself on the socket.
#[cfg(target_os = "linux")]
const SOCKET_CLIENT: &str = concat!("Ark Server Hub desktop ", env!("CARGO_PKG_VERSION"));

#[cfg(target_os = "linux")]
fn socket_request(socket: &Path, method: &str, path: &str, body: &Value, wait: Duration) -> Result<host_client::Reply, host_client::Error> {
    use crate::local_socket::{self, SocketError};
    use host_client::Error;
    let line = json!({"v": 1, "method": method, "path": path, "body": body, "source": "cli", "client": SOCKET_CLIENT});
    let line = serde_json::to_vec(&line).map_err(|error| Error::new(1, "remote_protocol", error.to_string()))?;
    match local_socket::exchange_at(&line, wait, socket) {
        Ok(reply) => Ok(host_client::Reply::new(reply.status, reply.body)),
        Err(SocketError::NotRunning) => {
            let mut error = Error::new(
                1,
                "remote_connection",
                "The Hub service isn't running on this PC. Start it with systemctl start ark-server-hub.",
            );
            error.body["refused"] = json!(true);
            Err(error)
        }
        Err(SocketError::Denied(why)) => Err(Error::new(
            4,
            "socket_denied",
            format!("{why} Group changes take effect at your next login."),
        )),
        Err(SocketError::Timeout) => Err(Error::new(5, "timeout", "Timed out waiting for the Hub service")),
        Err(SocketError::Busy) => Err(Error::new(1, "busy", "The Hub service is busy")),
        Err(SocketError::Invalid(why)) => Err(Error::new(2, "invalid_request", why)),
        Err(SocketError::Unsafe(why)) => Err(Error::new(1, "socket_unsafe", why)),
        // Cut off or garbled part way: the request may have reached the Hub.
        Err(SocketError::Internal(why)) => Err(Error::new(1, "remote_connection", why)),
    }
}

impl Link {
    /// One request of a host operation, refused here when the host doesn't advertise it, and refused when a
    /// different Hub answers.
    fn exchange(
        &self,
        operation: &str,
        method: &str,
        path: &str,
        body: &Value,
        wait: Duration,
    ) -> Result<host_client::Reply, host_client::Error> {
        let caps = match self {
            Link::Tls { peer, .. } => peer.capabilities(),
            #[cfg(target_os = "linux")]
            Link::Socket { caps, .. } => Some(caps),
        };
        if caps.is_some_and(|caps| names(&caps["refused"]["operations"]).contains(operation)) {
            return Err(host_client::Error::new(4, "permission_required", do_it_there("the host")));
        }
        match self {
            Link::Tls { client, peer } => client.exchange_host(peer, operation, method, path, body, wait),
            #[cfg(target_os = "linux")]
            Link::Socket { caps, path: socket } => {
                let advertised = caps["operations"][operation].as_u64() == Some(1);
                if !advertised || !path.starts_with("/api/host/1/") {
                    return Err(host_client::Error::new(
                        1,
                        "unsupported",
                        format!("The Hub does not advertise host operation {operation}"),
                    ));
                }
                let reply = socket_request(socket, method, path, body, wait)?;
                if let (Some(expected), Some(got)) = (caps["hostId"].as_str(), reply.body["hostId"].as_str()) {
                    if got != expected {
                        return Err(host_client::Error::new(
                            1,
                            "host_mismatch",
                            format!("The host identity changed from {expected} to {got}"),
                        ));
                    }
                }
                match reply.status {
                    401 | 404 | 421 | 429 => Err(reply.into_error()),
                    _ => Ok(reply),
                }
            }
        }
    }
}

/// A list of names in the capability document.
fn names(list: &Value) -> std::collections::BTreeSet<String> {
    let list = list.as_array().map(Vec::as_slice).unwrap_or_default();
    list.iter().filter_map(Value::as_str).map(str::to_owned).collect()
}

/// A partial list must not look like servers were removed, or reassign their cached settings.
fn checked_profiles(body: &Value) -> Result<&[Value], Failure> {
    let invalid = || Failure::NoAnswer("The host returned an incomplete or ambiguous server list.".into());
    let profiles = body["profiles"].as_array().ok_or_else(invalid)?;
    let mut ids = std::collections::BTreeSet::new();
    for profile in profiles {
        let id = profile["id"].as_str().ok_or_else(invalid)?;
        if id.trim().is_empty() || id == APP_SETTINGS || !ids.insert(id) {
            return Err(invalid());
        }
    }
    Ok(profiles)
}

/// Protect the last displayed roster and console when a page refresh returns an
/// incomplete response or one for a different profile. Older hosts omit profileId.
fn checked_page_read(key: &str, operation: &str, body: Value) -> Result<Value, String> {
    let prefix = match operation {
        "players" => "players:",
        "logs" => "log:",
        _ => return Ok(body),
    };
    let mismatched = key
        .strip_prefix(prefix)
        .is_some_and(|id| body.get("profileId").is_some_and(|profile| profile != id));
    let valid = match operation {
        "players" => body["players"]
            .as_array()
            .is_some_and(|items| items.iter().all(|entry| entry["name"].is_string() && entry["id"].is_string())),
        "logs" => {
            let lines_ok = body["lines"].as_array().is_some_and(|items| items.iter().all(Value::is_string));
            let matches_ok = body["matches"]
                .as_array()
                .is_some_and(|items| items.iter().all(|entry| entry["offset"].is_u64() && entry["line"].is_string()));
            lines_ok || matches_ok
        }
        _ => true,
    };
    if mismatched || !valid {
        return Err("The host returned an incomplete response or the wrong server.".into());
    }
    Ok(body)
}

const INI_INLINE_BODY_LIMIT: usize = 56 * 1024;
const INI_TRANSFER_CHUNK_BYTES: usize = 32 * 1024;

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let at = |i: usize| u32::from(chunk.get(i).copied().unwrap_or(0));
        let n = (at(0) << 16) | (at(1) << 8) | at(2);
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            out.push(if i <= chunk.len() {
                char::from(TABLE[(n >> shift & 63) as usize])
            } else {
                '='
            });
        }
    }
    out
}

fn sha256_hex(bytes: &[u8]) -> String {
    crate::secure::to_hex(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref())
}

struct Worker {
    host: HostRef,
    dir: PathBuf,
    view: Arc<Mutex<View>>,
    wake: Wake,
    link: Option<Link>,
    /// The host may offer something else now (it restarted, or refused what it had offered), so its
    /// capabilities are read again before its servers are.
    recheck: bool,
    trust: Option<String>,
    /// Where this machine's Hub listens, for `HostRef::LocalSocket`.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    socket: PathBuf,
}

fn request_id() -> String {
    crate::secure::to_hex(&crate::secure::random_bytes(16))
}

/// One path segment, percent-encoded.
pub fn segment(text: &str) -> String {
    text.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                (byte as char).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

fn reply_message(reply: &host_client::Reply) -> String {
    reply.body["message"]
        .as_str()
        .or_else(|| reply.body["error"].as_str())
        .map_or_else(|| format!("The host answered HTTP {}", reply.status), plain_refusal)
}

/// What a person is told when the host keeps a running server's settings locked. The host's own words are for tools.
pub(crate) const LOCKED_THERE: &str =
    "This server, or another on its install, is running and its settings are locked. Unlock them, or stop the server first.";

fn plain_refusal(why: &str) -> String {
    if why == crate::settings_file::RUNNING_LOCK || why.contains("pass force: true") {
        LOCKED_THERE.into()
    } else {
        why.to_owned()
    }
}

impl Worker {
    fn run(mut self, commands: mpsc::Receiver<Command>) {
        let mut due = Some(Instant::now());
        let mut draft_due: Option<Instant> = None;
        loop {
            if draft_due.is_some_and(|at| Instant::now() >= at) {
                draft_due = None;
                self.persist_typed();
            }
            let received = match due.into_iter().chain(draft_due).min() {
                Some(at) => commands.recv_timeout(at.saturating_duration_since(Instant::now())),
                None => commands.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
            };
            let timed_out = matches!(received, Err(mpsc::RecvTimeoutError::Timeout));
            // Background reads must neither wake a quiet profile list nor postpone its next poll.
            let passive_read = received.as_ref().is_ok_and(Command::is_passive_read);
            let mut changed = true;
            // Anything else can wait seconds for the host, and the app may close before it answers.
            let typing = matches!(received, Ok(Command::PersistDrafts | Command::DiscardDrafts));
            if !typing && draft_due.take().is_some() {
                self.persist_typed();
            }
            match received {
                Ok(Command::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
                Ok(Command::Retry) => {
                    self.poll();
                }
                Ok(Command::Trust(fingerprint)) => {
                    self.trust = Some(fingerprint);
                    self.link = None;
                    self.poll();
                }
                Ok(Command::Call(call)) => self.call(call),
                Ok(Command::Read { key, operation, path }) => changed = self.read(key, operation, &path),
                Ok(Command::Preview {
                    key,
                    operation,
                    path,
                    body,
                }) => self.preview(key, operation, &path, body),
                Ok(Command::Download { path, body, reply }) => {
                    let response = self.preview_result("backupDownload", &path, body);
                    changed = response.is_err();
                    let _ = reply.send(response);
                }
                Ok(Command::Load(profile)) => changed = self.load(&profile),
                Ok(command @ (Command::Save(_) | Command::SaveUnlocked(_))) => {
                    let unlocked = matches!(command, Command::SaveUnlocked(_));
                    let (Command::Save(confirmed) | Command::SaveUnlocked(confirmed)) = command else {
                        unreachable!("matched above")
                    };
                    if let Some(first) = confirmed.first() {
                        self.save(&first.profile_id, None, &confirmed);
                        for draft in confirmed.iter().filter(|d| d.group == INI_GROUP) {
                            // A settings save or a different file may have taken seconds.
                            if lock(&self.view).still_pending(draft) {
                                self.save_ini(&draft.profile_id, draft, unlocked);
                            }
                        }
                    }
                }
                Ok(Command::SaveSwitch(switch)) => self.save(&switch.draft.profile_id, Some(&switch), &[]),
                Ok(Command::CheckOutcome(request)) => self.check_outcome(&request),
                Ok(Command::PersistDrafts) => {
                    // Coalesce keystrokes without resetting the host polling deadline.
                    draft_due.get_or_insert_with(|| Instant::now() + Duration::from_millis(500));
                    continue;
                }
                Ok(Command::DiscardDrafts) => {
                    draft_due = None;
                    {
                        let mut view = lock(&self.view);
                        view.drafts.clear();
                        view.earlier_drafts.clear();
                        view.generation += 1;
                    }
                    self.persist_drafts();
                }
                Err(mpsc::RecvTimeoutError::Timeout) if due.is_none_or(|at| Instant::now() < at) => continue,
                Err(mpsc::RecvTimeoutError::Timeout) => changed = self.poll(),
            }
            if !timed_out && !passive_read {
                // The person did something, so the host is read often again for a while.
                lock(&self.view).machine.quiet = 0;
            }
            // A read that finds what is already shown asks for no frame, which costs most with software drawing.
            if changed {
                (self.wake)();
            }
            // A continuously populated read queue never makes recv_timeout
            // time out, even at zero. Keep profile state and grants current.
            if passive_read && self.link.is_some() && due.is_some_and(|at| Instant::now() >= at) {
                if self.poll() {
                    (self.wake)();
                }
                due = lock(&self.view).machine.next_poll(Instant::now());
            } else if !passive_read || self.link.is_none() {
                due = lock(&self.view).machine.next_poll(Instant::now());
            }
        }
    }

    /// Opens the link and reads the host's capabilities, which every later request is checked against.
    fn open_link(&self) -> Result<(Link, Value), Failure> {
        match &self.host {
            HostRef::Saved(host) => {
                let key = host.key().ok_or(Failure::Final(Conn::KeyUnreadable))?;
                let fail = |error: host_client::Error| classify(&error);
                let client = Client::new(&host.address, self.trust.as_deref())
                    .and_then(|client| client.with_token(&key))
                    .map(|client| client.with_pin_dir(&self.dir))
                    .map_err(fail)?;
                let peer = client.probe_host().map_err(fail)?;
                let caps = peer.capabilities().cloned().ok_or_else(|| {
                    Failure::Final(Conn::Incompatible(
                        "this Hub predates control from another desktop. Update it, or use its web page.".into(),
                    ))
                })?;
                Ok((Link::Tls { client, peer }, caps))
            }
            #[cfg(target_os = "linux")]
            HostRef::LocalSocket => {
                let reply =
                    socket_request(&self.socket, "GET", "/api/host/capabilities", &Value::Null, WAIT).map_err(|error| classify(&error))?;
                if reply.status != 200 {
                    return Err(classify(&reply.into_error()));
                }
                let caps = reply.body;
                let link = Link::Socket {
                    caps: caps.clone(),
                    path: self.socket.clone(),
                };
                Ok((link, caps))
            }
        }
    }

    fn connect(&mut self) -> Result<(), Failure> {
        let (link, caps) = self.open_link()?;
        match caps["protocolMajor"].as_u64() {
            Some(1) => {}
            Some(2..) => return Err(Failure::Final(Conn::HostNewer)),
            _ => {
                return Err(Failure::Final(Conn::Incompatible(format!(
                    "the host speaks host protocol {} and this app speaks 1.",
                    caps["protocolMajor"]
                ))))
            }
        }
        if caps["operations"]["profiles"].as_u64() != Some(1) {
            return Err(Failure::Final(Conn::Incompatible(
                "the host doesn't list its servers to clients.".into(),
            )));
        }
        let host_id = caps["hostId"]
            .as_str()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| Failure::Final(Conn::Incompatible("The Hub didn't provide its identity.".into())))?
            .to_owned();
        let earlier = read_drafts(&self.dir, &host_id);
        {
            let mut view = lock(&self.view);
            if view.host_id.as_deref().is_some_and(|known| known != host_id) {
                // Queued commands, open confirmations and drafts still belong to the original Hub.
                return Err(Failure::Final(Conn::HostChanged(
                    "The Hub identity changed during this session. Verify the host before reconnecting.".into(),
                )));
            }
            view.draft_read_failed = earlier.is_err();
            if let Ok(earlier) = earlier {
                if view.host_id.is_none() && view.drafts.is_empty() && !earlier.is_empty() {
                    view.restore_drafts(earlier);
                }
            }
            view.host_id = Some(host_id);
            view.os = caps["os"].as_str().unwrap_or("unknown").to_owned();
            view.app_version = caps["appVersion"].as_str().unwrap_or_default().to_owned();
            view.features = caps["features"].clone();
            view.operations = caps["operations"].clone();
            view.refused_operations = names(&caps["refused"]["operations"]);
            view.refused_fields = names(&caps["refused"]["profileFields"]);
            // Every key of a Windows host does, including one from before it said so.
            view.tool_controls = caps["refused"]["byToolAccess"].as_bool().unwrap_or(view.os == "windows");
            view.generation += 1;
        }
        self.link = Some(link);
        self.recheck = false;
        Ok(())
    }

    /// Reads the server list, connecting first when needed, and moves the state machine. Then reads again the
    /// settings of each profile whose revisions moved, so the screens' copy follows the host.
    /// Reads the server list. Says whether anything shown changed, and counts the reads that changed nothing.
    fn poll(&mut self) -> bool {
        let shown = |view: &View| {
            (
                view.generation,
                view.machine.conn.clone(),
                view.countdowns.clone(),
                view.waiting.clone(),
                view.start_wait_reason.clone(),
            )
        };
        let before = shown(&lock(&self.view));
        let result = self.read_servers();
        let now = Instant::now();
        let mut calendar_changed = false;
        let stale: Vec<String> = {
            let mut view = lock(&self.view);
            match result {
                Ok(Listing {
                    listed,
                    reason,
                    mut schedule,
                }) => {
                    let previous = &view.schedule;
                    let same_access = view.machine.conn.is_live()
                        && previous.version == schedule.version
                        && previous.profiles.len() == schedule.profiles.len()
                        && schedule.profiles.iter().all(|(id, (_, grant))| {
                            previous.profiles.get(id).is_some_and(|(_, old)| {
                                old["canEdit"] == grant["canEdit"]
                                    && old["canEditShared"] == grant["canEditShared"]
                                    && old["canEditCommands"] == grant["canEditCommands"]
                            })
                        });
                    if same_access {
                        schedule.access_since = previous.access_since;
                    }
                    calendar_changed = !same_access
                        || previous.profiles != schedule.profiles
                        || previous.clock.as_ref().map(|(at, zone)| (at.date(), zone))
                            != schedule.clock.as_ref().map(|(at, zone)| (at.date(), zone));
                    view.schedule = schedule;
                    view.start_wait_reason = reason;
                    let servers: Vec<RemoteServer> = listed.iter().map(|(server, ..)| server.clone()).collect();
                    if view.servers != servers {
                        view.servers = servers;
                        view.generation += 1;
                    }
                    view.countdowns = listed
                        .iter()
                        .filter_map(|(server, _, left, _)| left.map(|left| (server.id.clone(), left)))
                        .collect();
                    view.waiting = listed
                        .iter()
                        .filter_map(|(server, .., waiting)| waiting.clone().map(|waiting| (server.id.clone(), waiting)))
                        .collect();
                    view.machine.answered(now);
                    let ids: std::collections::BTreeSet<&str> = listed.iter().map(|(server, ..)| server.id.as_str()).collect();
                    let before = view.settings.len();
                    view.settings.retain(|id, _| ids.contains(id.as_str()) || id == APP_SETTINGS);
                    view.profile_load_errors.retain(|id, _| ids.contains(id.as_str()));
                    if view.settings.len() != before {
                        view.generation += 1;
                    }
                    listed
                        .into_iter()
                        .filter(|(server, revisions, ..)| {
                            view.profile_load_errors.contains_key(&server.id)
                                || view
                                    .settings
                                    .get(&server.id)
                                    .is_none_or(|loaded| revisions.is_null() || loaded["revisions"] != *revisions)
                        })
                        .map(|(server, ..)| server.id)
                        .collect()
                }
                Err(failure) => {
                    if matches!(failure, Failure::Final(_) | Failure::RateLimited(_)) {
                        self.link = None;
                    }
                    self.recheck = true;
                    let before = view.machine.conn.short();
                    view.machine.failed(failure, now);
                    let conn = &view.machine.conn;
                    if conn.short() != before {
                        crate::engine::write_app_log("app", &format!("Connection to {}: {}", self.host.name(), conn.detail()));
                    }
                    Vec::new()
                }
            }
        };
        let mut loaded_changed = false;
        for profile in stale {
            loaded_changed |= self.load(&profile);
        }
        let ended = self.follow_jobs();
        let mut view = lock(&self.view);
        let changed = shown(&view) != before || loaded_changed || calendar_changed || ended;
        let following = view.commands.iter().any(|command| command.followed_job().is_some());
        let busy = !view.countdowns.is_empty() || !view.waiting.is_empty() || following;
        view.machine.quiet = if changed || busy { 0 } else { view.machine.quiet.saturating_add(1) };
        changed
    }

    /// Reads whether the removals and wipes this host accepted have ended, and says whether any did. A read that
    /// fails is tried again with the next poll.
    fn follow_jobs(&self) -> bool {
        let Some(link) = self.link.as_ref() else { return false };
        let followed: Vec<(usize, String, bool)> = {
            let view = lock(&self.view);
            let jobs = view.commands.iter().enumerate();
            jobs.filter_map(|(at, command)| Some((at, command.followed_job()?.to_owned(), command.operation == "wipe")))
                .collect()
        };
        let mut any = false;
        for (at, id, wipe) in followed {
            let unsure = || {
                Err(if wipe {
                    "The host can't tell whether the wipe finished. On the server PC, check the server's save folder and backups before trying again."
                } else {
                    "The host can't tell whether the files were deleted. On the server PC, check the server's folder and any folder beside it with .deleting- in its name."
                }
                .to_owned())
            };
            let path = format!("/api/host/1/jobs/{}", segment(&id));
            let ended = match link.exchange("jobs", "GET", &path, &Value::Null, WAIT) {
                Ok(reply) if reply.status == 200 && reply.body["job"]["id"] == id.as_str() => {
                    let job = &reply.body["job"];
                    match job["state"].as_str() {
                        Some("succeeded") => Ok(()),
                        Some("failed") => Err(job["message"]
                            .as_str()
                            .unwrap_or(if wipe {
                                "The wipe failed. The server's console on the server PC says why."
                            } else {
                                "Some files may not be deleted. On the server PC, close the programs using the server's folder and delete it by hand."
                            })
                            .to_owned()),
                        Some("cancelled" | "unknown") => unsure(),
                        _ => continue,
                    }
                }
                Err(error) if error.body["error"] == "job_not_found" => unsure(),
                _ => continue,
            };
            lock(&self.view).commands[at].ended = Some(ended);
            any = true;
        }
        any
    }

    /// Each listed server with the revisions the list gave, which say when its settings changed.
    fn read_servers(&mut self) -> Result<Listing, Failure> {
        if self.link.is_none() || self.recheck {
            self.connect()?;
        }
        let link = self.link.as_ref().expect("connected above");
        let reply = link
            .exchange("profiles", "GET", "/api/host/1/profiles", &Value::Null, WAIT)
            .map_err(|error| classify(&error))?;
        if reply.status != 200 {
            return Err(classify(&reply.into_error()));
        }
        let profiles = checked_profiles(&reply.body)?;
        let listed = profiles
            .iter()
            .map(|profile| {
                let server = RemoteServer {
                    id: profile["id"].as_str().unwrap_or_default().to_owned(),
                    name: profile["name"].as_str().unwrap_or_default().to_owned(),
                    map: profile["map"].as_str().unwrap_or_default().to_owned(),
                    state: profile["state"].as_str().unwrap_or("unknown").to_owned(),
                    players: profile["playersOnline"].as_u64().unwrap_or(0),
                };
                (
                    server,
                    profile["revisions"].clone(),
                    profile["countdownSeconds"].as_u64(),
                    profile["waiting"].as_str().map(|action| crate::engine::Waiting {
                        action: action.to_owned(),
                        start_position: profile["startPosition"]
                            .as_u64()
                            .and_then(|n| usize::try_from(n).ok())
                            .filter(|&n| n > 0 && n <= profiles.len()),
                    }),
                )
            })
            .collect();
        Ok(Listing {
            listed,
            reason: reply.body["startWaitReason"].as_str().map(str::to_owned),
            schedule: ScheduleFeed::from_list(&reply.body),
        })
    }

    /// Return the original body and any conflict so checking an unanswered save offers
    /// the same conflict choices as a reply that came back on the first attempt.
    fn send_recorded(&mut self, at: usize, checking: bool) -> (Value, Option<Value>) {
        let Some(link) = self.link.as_ref() else {
            let mut view = lock(&self.view);
            view.commands[at].outcome = Outcome::Failed("Not sent: the host isn't connected.".into());
            view.commands[at].body = Value::Null;
            return (Value::Null, None);
        };
        let (operation, path, body) = {
            let view = lock(&self.view);
            let command = &view.commands[at];
            (command.operation, command.path.clone(), command.body.clone())
        };
        let result = link.exchange(operation, "POST", &path, &body, WAIT);
        let now = Instant::now();
        let mut view = lock(&self.view);
        let mut conflict = None;
        let outcome = match result {
            Ok(reply) if matches!(reply.status, 200 | 202) => {
                if let Some(command) = body["command"].as_str().filter(|_| operation == "rcon") {
                    let profile = view.commands[at].profile.clone();
                    view.answers
                        .push((profile, chrono::Local::now(), console_answer(command, &reply.body)));
                }
                // An older host answers a wipe once it is over.
                if operation == "wipe" && reply.body["result"] == "wiped" {
                    view.commands[at].ended = Some(Ok(()));
                }
                if operation == "settingsCopy" {
                    view.commands[at].said = reply.body["summary"].as_str().map(str::to_owned);
                }
                Outcome::Accepted {
                    job: reply.body["jobId"].as_str().map(str::to_owned),
                }
            }
            Ok(reply) if reply.status == 409 && reply.body["error"] == "revision_conflict" => {
                conflict = Some(reply.body);
                let message = if let Some(file) = body["file"].as_str() {
                    format!("{file} changed on the host since editing began")
                } else {
                    "Changed on the host since editing began".into()
                };
                Outcome::Failed(message)
            }
            // The host checks access before it looks the request up, so this says nothing about the first try.
            Ok(reply) if checking && reply.status == 403 && reply.body["error"] == "permission_required" => {
                self.recheck = true;
                Outcome::Unknown
            }
            // The first try is still at work there, or its result was lost: not a refusal of it.
            Ok(reply) if checking && reply.body["error"] == "request_in_progress" => Outcome::Unknown,
            Ok(reply) => {
                self.recheck |= reply.status == 403;
                Outcome::Failed(reply_message(&reply))
            }
            Err(error) => {
                let failure = classify_request(&error);
                let outcome = match &failure {
                    // A refused lookup says nothing about the original request.
                    _ if checking => Outcome::Unknown,
                    Failure::Refused => Outcome::Failed("Not sent: nothing answers at the host's address.".into()),
                    Failure::NoAnswer(_) => Outcome::Unknown,
                    _ => Outcome::Failed(plain_refusal(error.body["message"].as_str().unwrap_or("The host refused it"))),
                };
                if matches!(failure, Failure::Final(_) | Failure::RateLimited(_)) {
                    self.link = None;
                }
                view.machine.failed(failure, now);
                outcome
            }
        };
        if !matches!(outcome, Outcome::Sending | Outcome::Unknown) {
            view.commands[at].body = Value::Null;
        }
        view.commands[at].outcome = outcome;
        (body, conflict)
    }

    fn record(&self, profile: &str, label: String, operation: &'static str, path: String, mut body: Value) -> Option<usize> {
        let mut view = lock(&self.view);
        if !view.machine.conn.is_live() || !view.has_operation(operation) || view.access_refusal(operation, profile).is_some() {
            return None;
        }
        let id = request_id();
        if !body.is_object() {
            body = json!({});
        }
        body["hostId"] = json!(view.host_id);
        body["requestId"] = json!(id);
        view.commands.push(CommandRecord {
            request_id: id,
            label,
            outcome: Outcome::Sending,
            ended: None,
            said: None,
            restore_plan: restore_plan_id(operation, &body),
            profile: profile.to_owned(),
            operation,
            path,
            body,
        });
        Some(view.commands.len() - 1)
    }

    fn call(&mut self, call: Call) {
        let Call {
            profile,
            label,
            operation,
            path,
            body,
        } = call;
        let restore_plan = restore_plan_id(operation, &body);
        match self.record(profile.as_deref().unwrap_or_default(), label.clone(), operation, path, body) {
            Some(at) => {
                (self.wake)();
                self.send_recorded(at, false);
                // Don't immediately reconnect over a denial or a Retry-After.
                let refresh = matches!(lock(&self.view).machine.conn, Conn::Live | Conn::Stale { .. });
                if refresh {
                    self.poll();
                }
            }
            None => {
                // Shown like any other outcome, so a click never silently does nothing.
                let mut view = lock(&self.view);
                let why = self.not_sent(&view, operation, profile.as_deref().unwrap_or_default());
                view.commands.push(CommandRecord {
                    // Never sent, so never looked up; the id only tells this record apart.
                    request_id: format!("local-{}", request_id()),
                    label,
                    outcome: Outcome::Failed(why),
                    ended: None,
                    said: None,
                    restore_plan,
                    profile: profile.unwrap_or_default(),
                    operation,
                    path: String::new(),
                    body: Value::Null,
                });
            }
        }
    }

    /// Why `record` took nothing.
    fn not_sent(&self, view: &View, operation: &str, profile: &str) -> String {
        view.operation_refusal(operation, &self.host.name())
            .or_else(|| view.access_refusal(operation, profile).map(str::to_owned))
            .unwrap_or_else(|| "Not sent: the host isn't live.".into())
    }

    fn read(&mut self, key: String, operation: &'static str, path: &str) -> bool {
        let mut conn_changed = false;
        let mut interrupted = false;
        let kept = lock(&self.view).path_refusal(operation, path);
        let result = match self.link.as_ref() {
            None => Err("The host isn't connected.".to_owned()),
            Some(_) if kept.is_some() => Err(kept.unwrap_or_default().to_owned()),
            Some(link) => match link.exchange(operation, "GET", path, &Value::Null, WAIT) {
                Ok(reply) if reply.status == 200 => checked_page_read(&key, operation, reply.body),
                Ok(reply) => {
                    interrupted = matches!(reply.status, 502..=504);
                    Err(reply_message(&reply))
                }
                Err(error) => {
                    let failure = classify_request(&error);
                    interrupted = matches!(failure, Failure::NoAnswer(_));
                    let why = error.body["message"].as_str().unwrap_or("No answer").to_owned();
                    if matches!(failure, Failure::Final(_) | Failure::RateLimited(_)) {
                        self.link = None;
                        lock(&self.view).machine.failed(failure, Instant::now());
                        conn_changed = true;
                    }
                    Err(why)
                }
            },
        };
        let mut view = lock(&self.view);
        let value_changed = view.reads.get(&key).map(|prev| &prev.result) != Some(&result);
        let at = Instant::now();
        if operation == "backups" {
            view.interrupted_listing = interrupted.then(|| (key.clone(), at));
        }
        view.reads.insert(key, Fetched { at, result });
        conn_changed || value_changed
    }

    fn preview_result(&mut self, operation: &'static str, path: &str, mut body: Value) -> Result<Value, String> {
        let pinned = matches!(operation, "backupTest" | "standardSave" | "backupDownload");
        let kept = lock(&self.view).path_refusal(operation, path);
        match self.link.as_ref() {
            None => Err("The host isn't connected.".to_owned()),
            Some(_) if kept.is_some() => Err(kept.unwrap_or_default().to_owned()),
            // These can act on the first request. Never retarget them to a new host.
            Some(_) if (pinned || operation == "applyCheckFix") && !lock(&self.view).machine.conn.is_live() => {
                Err("Not sent: the host isn't live.".to_owned())
            }
            Some(_)
                if pinned
                    && body["hostId"]
                        .as_str()
                        .is_none_or(|id| Some(id) != lock(&self.view).host_id.as_deref()) =>
            {
                Err("Not sent: this review belongs to a different host.".to_owned())
            }
            Some(link) => {
                if !body.is_object() {
                    body = json!({});
                }
                if !pinned {
                    body["hostId"] = json!(lock(&self.view).host_id);
                }
                let timeout = if operation == "backupDownload" {
                    Duration::from_secs(60)
                } else {
                    WAIT
                };
                match link.exchange(operation, "POST", path, &body, timeout) {
                    Ok(reply) if matches!(reply.status, 200 | 202) => Ok(reply.body),
                    Ok(reply) => Err(reply_message(&reply)),
                    Err(error) => {
                        let failure = classify_request(&error);
                        if matches!(failure, Failure::Final(_) | Failure::RateLimited(_)) {
                            self.link = None;
                            lock(&self.view).machine.failed(failure, Instant::now());
                        }
                        Err(error.body["message"].as_str().unwrap_or("No answer").to_owned())
                    }
                }
            }
        }
    }

    fn preview(&mut self, key: String, operation: &'static str, path: &str, body: Value) {
        let result = self.preview_result(operation, path, body);
        lock(&self.view).reads.insert(
            key,
            Fetched {
                at: Instant::now(),
                result,
            },
        );
    }

    fn check_outcome(&mut self, request: &str) {
        let at = {
            let mut view = lock(&self.view);
            // The click may have waited behind a failed request. The lookup reuses
            // the original POST and may execute it for the first time.
            if self.link.is_none() || !view.machine.conn.is_live() {
                return;
            }
            let at = view
                .commands
                .iter()
                .position(|c| c.request_id == request && c.outcome == Outcome::Unknown);
            if let Some(at) = at {
                view.commands[at].outcome = Outcome::Sending;
            }
            at
        };
        if let Some(at) = at {
            (self.wake)();
            let (body, conflict) = self.send_recorded(at, true);
            let (save, operation, profile, outcome) = {
                let view = lock(&self.view);
                let command = &view.commands[at];
                (
                    matches!(command.operation, "profileEdit" | "appSettingsEdit"),
                    command.operation,
                    command.profile.clone(),
                    command.outcome.clone(),
                )
            };
            if save {
                self.finish_save(&profile, outcome, conflict, &body);
            } else if operation == "iniEdit" {
                self.finish_ini_save(&profile, &body, outcome, conflict);
            }
        }
    }

    /// Reads one profile with its settings. A failed read leaves the copy it had and says so on the server,
    /// without counting against the connection, which the list read already judges.
    fn load(&mut self, profile: &str) -> bool {
        let app = profile == APP_SETTINGS;
        let Some(link) = self.link.as_ref() else {
            if app {
                lock(&self.view).app_refresh_pending = false;
            }
            return false;
        };
        let (operation, path) = if app {
            ("appSettings", "/api/host/1/settings".to_owned())
        } else {
            ("profiles", format!("/api/host/1/profiles/{}?include=settings", segment(profile)))
        };
        let result = link.exchange(operation, "GET", &path, &Value::Null, WAIT);
        let mut view = lock(&self.view);
        match result {
            Ok(reply) => {
                let result = if reply.status == 200 {
                    Ok(reply.body)
                } else {
                    Err(reply_message(&reply))
                };
                if app {
                    view.finish_app_load(result)
                } else {
                    view.finish_profile_load(profile, result)
                }
            }
            Err(error) => {
                let why = error.body["message"].as_str().unwrap_or("No answer from the host.").to_owned();
                let changed = if app {
                    view.finish_app_load(Err(why))
                } else {
                    view.finish_profile_load(profile, Err(why))
                };
                // A revoked key ends this connection immediately, just as for other reads.
                // A removed profile or a slow answer is for the list read to judge.
                let failure = classify_request(&error);
                if matches!(failure, Failure::Final(_) | Failure::RateLimited(_)) {
                    self.link = None;
                    view.machine.failed(failure, Instant::now());
                    return true;
                }
                changed
            }
        }
    }

    fn save(&mut self, profile: &str, switch: Option<&DashboardSwitch>, confirmed: &[Draft]) {
        let label;
        let body = {
            let mut view = lock(&self.view);
            let Some(drafts) = view.drafts_for_save(profile, switch, confirmed) else {
                // Discarding a queued switch is intentional. Only flag a draft
                // that still exists and needs review.
                if switch.is_some_and(|s| view.draft(profile, "schedule", &s.draft.field).is_some()) {
                    view.saves.insert(
                        profile.to_owned(),
                        SaveState::NotSaved(
                            "The settings changed while the dashboard update was queued. Review your edits before saving.".into(),
                        ),
                    );
                }
                return;
            };
            if drafts.is_empty() {
                return;
            }
            label = if profile == APP_SETTINGS {
                "Save the app settings".to_owned()
            } else {
                let name = view.servers.iter().find(|s| s.id == profile).map_or(profile, |s| s.name.as_str());
                format!("Save settings for {name}")
            };
            let mut revisions = serde_json::Map::new();
            for draft in drafts {
                let group = revisions
                    .entry(draft.group.clone())
                    .or_insert_with(|| json!({"baseRevision": draft.base_revision, "fields": {}}));
                // Passwords are write-only: no base value is ever sent or compared.
                group["fields"][&draft.field] = if draft.group == PASSWORDS {
                    json!({"value": draft.value})
                } else {
                    json!({"base": draft.base, "value": draft.value})
                };
            }
            json!({"revisions": revisions})
        };
        let (operation, path) = if profile == APP_SETTINGS {
            ("appSettingsEdit", "/api/host/1/settings/edit".to_owned())
        } else {
            ("profileEdit", format!("/api/host/1/profiles/{}/edit", segment(profile)))
        };
        let recorded = self.record(profile, label, operation, path, body);
        let Some(at) = recorded else {
            let mut view = lock(&self.view);
            view.saves
                .insert(profile.to_owned(), SaveState::NotSaved("Not sent: the host isn't live.".into()));
            return;
        };
        lock(&self.view).saves.insert(profile.to_owned(), SaveState::Saving);
        (self.wake)();
        let (body, conflict) = self.send_recorded(at, false);
        let outcome = lock(&self.view).commands[at].outcome.clone();
        self.finish_save(profile, outcome, conflict, &body);
    }

    /// `sent` is the edit's body: only drafts still holding what it sent are done once it is accepted, so a
    /// value typed while it was on its way stays a draft.
    fn finish_save(&mut self, profile: &str, outcome: Outcome, conflict: Option<Value>, sent: &Value) {
        let saved = matches!(outcome, Outcome::Accepted { .. });
        {
            let mut view = lock(&self.view);
            let state = match (&outcome, &conflict) {
                (Outcome::Accepted { .. }, _) => SaveState::Saved,
                (_, Some(body)) => {
                    mark_conflicts(&mut view, profile, body);
                    SaveState::NotSaved("Changed on the host since you began. Choose Keep mine or Use theirs for each marked field.".into())
                }
                (Outcome::Unknown, _) => {
                    SaveState::NotSaved("No answer came, so whether it saved is unknown. Check the outcome before editing again.".into())
                }
                (Outcome::Failed(why), _) => SaveState::NotSaved(why.clone()),
                (Outcome::Sending, _) => SaveState::Saving,
            };
            if saved {
                drop_sent_drafts(&mut view, profile, sent);
            }
            view.saves.insert(profile.to_owned(), state);
            view.generation += 1;
        }
        self.persist_drafts();
        if saved {
            self.load(profile);
        }
    }

    fn save_ini(&mut self, profile: &str, draft: &Draft, unlocked: bool) {
        let label = {
            let view = lock(&self.view);
            let name = view.servers.iter().find(|s| s.id == profile).map_or(profile, |s| s.name.as_str());
            format!("Save {} for {name}", draft.field)
        };
        let mut edit_body = ini_edit_body(draft);
        if unlocked {
            edit_body["force"] = json!(true);
        }
        // One the server isn't open to goes the short way, which says so.
        let kept = lock(&self.view).access_refusal("iniEdit", profile).is_some();
        let use_transfer = !kept
            && edit_body.to_string().len() > INI_INLINE_BODY_LIMIT
            && draft.value.is_string()
            && matches!(draft.field.as_str(), "Game.ini" | "GameUserSettings.ini")
            && lock(&self.view).has_operation("transfers");
        if use_transfer {
            self.save_ini_via_transfer(profile, draft, label, edit_body);
            return;
        }
        let path = format!("/api/host/1/profiles/{}/ini", segment(profile));
        let recorded = self.record(profile, label, "iniEdit", path, edit_body);
        let Some(at) = recorded else {
            let mut view = lock(&self.view);
            let why = self.not_sent(&view, "iniEdit", profile);
            view.saves.insert(profile.to_owned(), SaveState::NotSaved(why));
            return;
        };
        self.mark_ini_saving(profile, &draft.field);
        (self.wake)();
        let (body, conflict) = self.send_recorded(at, false);
        let outcome = lock(&self.view).commands[at].outcome.clone();
        self.finish_ini_save(profile, &body, outcome, conflict);
    }

    fn mark_ini_saving(&self, profile: &str, field: &str) {
        // The command record tracks this request in flight. Preserve a failure
        // from a sibling draft while this file is being sent.
        let mut view = lock(&self.view);
        let other_pending = view
            .drafts
            .iter()
            .any(|d| d.profile_id == profile && (d.group != INI_GROUP || d.field != field));
        if !other_pending || !matches!(view.saves.get(profile), Some(SaveState::NotSaved(_))) {
            view.saves.insert(profile.to_owned(), SaveState::Saving);
        }
    }

    fn save_ini_via_transfer(&mut self, profile: &str, draft: &Draft, label: String, sent_body: Value) {
        let recorded = self.record(profile, label, "transfers", "/api/host/1/transfers".into(), json!({}));
        let Some(at) = recorded else {
            let mut view = lock(&self.view);
            view.saves
                .insert(profile.to_owned(), SaveState::NotSaved("Not sent: the host isn't live.".into()));
            return;
        };
        let host_id = lock(&self.view).host_id.clone();
        let Some(host_id) = host_id else {
            let outcome = Outcome::Failed("Not sent: the host isn't live.".into());
            {
                let mut view = lock(&self.view);
                view.commands[at].outcome = outcome.clone();
                view.commands[at].body = Value::Null;
            }
            self.finish_ini_save(profile, &sent_body, outcome, None);
            return;
        };
        self.mark_ini_saving(profile, &draft.field);
        (self.wake)();

        let purpose = if draft.field == "Game.ini" { "ini_game" } else { "ini_gus" };
        let content = draft.value.as_str().unwrap_or_default().as_bytes();
        let start_body = json!({
            "hostId": host_id,
            "requestId": request_id(),
            "purpose": purpose,
            "profileId": profile,
            "length": content.len(),
            "sha256": sha256_hex(content),
            "baseRevision": draft.base_revision,
        });
        let transfer_id = match self.transfer_post("/api/host/1/transfers", &start_body) {
            Ok(reply) if matches!(reply.status, 200 | 202) => match reply.body["transfer"]["id"].as_str() {
                Some(id) => id.to_owned(),
                None => {
                    let outcome = Outcome::Failed("The host returned an incomplete transfer response.".into());
                    {
                        let mut view = lock(&self.view);
                        view.commands[at].outcome = outcome.clone();
                        view.commands[at].body = Value::Null;
                    }
                    self.finish_ini_save(profile, &sent_body, outcome, None);
                    return;
                }
            },
            Ok(reply) => {
                let outcome = Outcome::Failed(reply_message(&reply));
                {
                    let mut view = lock(&self.view);
                    view.commands[at].outcome = outcome.clone();
                    view.commands[at].body = Value::Null;
                }
                self.finish_ini_save(profile, &sent_body, outcome, None);
                return;
            }
            Err(outcome) => {
                {
                    let mut view = lock(&self.view);
                    view.commands[at].outcome = outcome.clone();
                    view.commands[at].body = Value::Null;
                }
                self.finish_ini_save(profile, &sent_body, outcome, None);
                return;
            }
        };

        let chunk_path = format!("/api/host/1/transfers/{}/chunk", segment(&transfer_id));
        let mut offset = 0usize;
        while offset < content.len() {
            let end = offset.saturating_add(INI_TRANSFER_CHUNK_BYTES).min(content.len());
            let chunk_body = json!({
                "hostId": host_id,
                "offset": offset,
                "data": base64_encode(&content[offset..end]),
            });
            match self.transfer_post(&chunk_path, &chunk_body) {
                Ok(reply) if reply.status == 200 => {
                    let next = reply.body["transfer"]["nextOffset"]
                        .as_u64()
                        .and_then(|n| usize::try_from(n).ok())
                        .unwrap_or(end);
                    if next <= offset || next > content.len() {
                        let outcome = Outcome::Failed("The host returned an invalid transfer offset.".into());
                        {
                            let mut view = lock(&self.view);
                            view.commands[at].outcome = outcome.clone();
                            view.commands[at].body = Value::Null;
                        }
                        self.finish_ini_save(profile, &sent_body, outcome, None);
                        return;
                    }
                    offset = next;
                }
                Ok(reply) => {
                    let outcome = Outcome::Failed(reply_message(&reply));
                    {
                        let mut view = lock(&self.view);
                        view.commands[at].outcome = outcome.clone();
                        view.commands[at].body = Value::Null;
                    }
                    self.finish_ini_save(profile, &sent_body, outcome, None);
                    return;
                }
                Err(outcome) => {
                    {
                        let mut view = lock(&self.view);
                        view.commands[at].outcome = outcome.clone();
                        view.commands[at].body = Value::Null;
                    }
                    self.finish_ini_save(profile, &sent_body, outcome, None);
                    return;
                }
            }
        }

        let finalize_path = format!("/api/host/1/transfers/{}/finalize", segment(&transfer_id));
        let finalize_req = request_id();
        let mut finalize_body = json!({"hostId": host_id, "requestId": finalize_req});
        let unlocked = sent_body["force"] == true;
        if unlocked {
            finalize_body["force"] = json!(true);
        }
        {
            let mut view = lock(&self.view);
            view.commands[at].request_id = finalize_req;
            view.commands[at].path = finalize_path;
            view.commands[at].body = finalize_body;
        }
        let (_, conflict) = self.send_recorded(at, false);
        let outcome = {
            let mut view = lock(&self.view);
            let outcome = &mut view.commands[at].outcome;
            // Beta 5 takes the override with an edit, but not with an upload.
            if matches!(outcome, Outcome::Failed(why) if unlocked && why.contains("unknown fields")) {
                *outcome = Outcome::Failed(
                    "The Hub there can't take a change this large while the server runs. Stop the server first, or update that Hub.".into(),
                );
            }
            outcome.clone()
        };
        self.finish_ini_save(profile, &sent_body, outcome, conflict);
    }

    fn transfer_post(&mut self, path: &str, body: &Value) -> Result<host_client::Reply, Outcome> {
        let Some(link) = self.link.as_ref() else {
            return Err(Outcome::Failed("Not sent: the host isn't connected.".into()));
        };
        link.exchange("transfers", "POST", path, body, WAIT).map_err(|error| {
            let failure = classify_request(&error);
            let outcome = match &failure {
                Failure::Refused => Outcome::Failed("Not sent: nothing answers at the host's address.".into()),
                Failure::NoAnswer(_) => Outcome::Failed("No answer from the host during file upload.".into()),
                _ => Outcome::Failed(plain_refusal(error.body["message"].as_str().unwrap_or("The host refused it"))),
            };
            if matches!(failure, Failure::Final(_) | Failure::RateLimited(_)) {
                self.link = None;
            }
            lock(&self.view).machine.failed(failure, Instant::now());
            outcome
        })
    }

    /// After an INI save: an accepted one drops the draft it carried, unless it was typed on since; a conflict
    /// marks the draft with the host's text and who changed it. The file is read again either way.
    fn finish_ini_save(&mut self, profile: &str, sent: &Value, outcome: Outcome, conflict: Option<Value>) {
        let file = sent["file"].as_str().unwrap_or_default().to_owned();
        {
            let mut view = lock(&self.view);
            let earlier = view.saves.get(profile).cloned();
            let state = match (&outcome, &conflict) {
                (Outcome::Accepted { .. }, _) => SaveState::Saved,
                (_, Some(body)) => {
                    mark_ini_conflicts(&mut view, profile, body);
                    SaveState::NotSaved(format!(
                        "{file} changed on the host since you began. Choose Keep mine or Use theirs for it."
                    ))
                }
                (Outcome::Unknown, _) => {
                    SaveState::NotSaved("No answer came, so whether it saved is unknown. Check the outcome before editing again.".into())
                }
                (Outcome::Failed(why), _) => SaveState::NotSaved(why.clone()),
                (Outcome::Sending, _) => SaveState::Saving,
            };
            if matches!(outcome, Outcome::Accepted { .. }) {
                let strip = |body: &Value| {
                    let mut body = body.clone();
                    if let Some(fields) = body.as_object_mut() {
                        fields.remove("hostId");
                        fields.remove("requestId");
                        fields.remove("force");
                    }
                    body
                };
                let carried = strip(sent);
                view.drafts.retain(|d| {
                    !(d.profile_id == profile
                        && d.group == INI_GROUP
                        && d.field == file
                        && d.conflict.is_none()
                        && ini_edit_body(d) == carried)
                });
            }
            // A settings save that failed alongside is not hidden by this one going through.
            let keep_earlier = state == SaveState::Saved
                && matches!(earlier, Some(SaveState::NotSaved(_)))
                && view.drafts.iter().any(|d| d.profile_id == profile);
            if !keep_earlier {
                view.saves.insert(profile.to_owned(), state);
            }
            view.generation += 1;
        }
        self.persist_drafts();
        let path = format!("/api/host/1/profiles/{}/ini", segment(profile));
        if lock(&self.view).has_operation("iniRead") {
            let _ = self.read(ini_key(profile), "iniRead", &path);
        }
    }

    /// Writes what was typed, waking the window when that starts or stops failing.
    fn persist_typed(&self) {
        let failed = lock(&self.view).draft_write_failed;
        self.persist_drafts();
        if lock(&self.view).draft_write_failed != failed {
            (self.wake)();
        }
    }

    fn persist_drafts(&self) {
        let (host_id, drafts) = {
            let view = lock(&self.view);
            (view.host_id.clone(), view.drafts.clone())
        };
        if let Some(host_id) = host_id {
            let result = store_drafts(&self.dir, &host_id, &drafts);
            let mut view = lock(&self.view);
            view.draft_write_failed = result.is_err();
            if result.is_ok() {
                view.draft_read_failed = false;
                let current = &mut *view;
                current.pending_ini_disk.retain(|(profile, file)| {
                    let matches = |d: &&Draft| d.profile_id == *profile && d.group == INI_GROUP && d.field == *file;
                    current.drafts.iter().find(matches) != drafts.iter().find(matches)
                });
            }
            drop(view);
            if let Err(why) = result {
                crate::engine::write_app_log("app", &format!("Remote edits couldn't be kept on disk: {why}"));
            }
        }
    }
}

/// Drops the drafts an accepted edit carried. One whose value changed after the edit was sent stays.
fn drop_sent_drafts(view: &mut View, profile: &str, sent: &Value) {
    view.drafts.retain(|d| {
        let carried = sent
            .get("revisions")
            .and_then(|v| v.get(&d.group))
            .and_then(|v| v.get("fields"))
            .and_then(|v| v.get(&d.field))
            .and_then(|v| v.get("value"));
        !(d.profile_id == profile && d.conflict.is_none() && carried == Some(&d.value))
    });
}

/// Where the screens keep a server's INI files as the host last served them, in `View::reads`.
pub fn ini_key(profile: &str) -> String {
    format!("ini:{profile}")
}

/// Marks the INI draft the host reports as changed meanwhile with the host's current text and who changed it.
fn mark_ini_conflicts(view: &mut View, profile: &str, body: &Value) {
    for file in body["iniFiles"].as_array().map(Vec::as_slice).unwrap_or_default() {
        let name = file["file"]["name"].as_str().unwrap_or_default();
        for draft in view
            .drafts
            .iter_mut()
            .filter(|d| d.profile_id == profile && d.group == INI_GROUP && d.field == name)
        {
            draft.conflict = Some(Theirs {
                value: json!(file["content"].as_str().unwrap_or_default()),
                by: file["lastChange"]["operator"].as_str().unwrap_or("someone else").to_owned(),
                at_ms: file["lastChange"]["atMs"].as_i64(),
                revision: file["currentRevision"].as_str().unwrap_or_default().to_owned(),
            });
        }
    }
}

/// Marks each draft the host reports as changed meanwhile, with the host's value and who changed it.
fn mark_conflicts(view: &mut View, profile: &str, body: &Value) {
    for group in body["groups"].as_array().map(Vec::as_slice).unwrap_or_default() {
        let revision = group["currentRevision"].as_str().unwrap_or_default();
        for field in group["fields"].as_array().map(Vec::as_slice).unwrap_or_default() {
            let name = field["field"].as_str().unwrap_or_default();
            for draft in view.drafts.iter_mut().filter(|d| d.profile_id == profile && d.field == name) {
                draft.conflict = Some(Theirs {
                    value: field["current"].clone(),
                    by: field["lastChange"]["operator"].as_str().unwrap_or("someone else").to_owned(),
                    at_ms: field["lastChange"]["atMs"].as_i64(),
                    revision: revision.to_owned(),
                });
            }
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct DraftFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    drafts: Vec<Draft>,
}

/// Secrets, and alert links (whose URLs carry their own tokens), are drafted in memory only.
pub(crate) fn kept_on_disk(draft: &Draft) -> bool {
    if draft.group == INI_GROUP {
        // An edit can remove a credential while the comparison copy still contains it.
        return [&draft.base, &draft.value].into_iter().all(|part| {
            part.as_str().is_some_and(|text| {
                !text.split(['\n', '\r']).any(|line| {
                    line.split_once('=').is_some_and(|(key, value)| {
                        !value.trim().is_empty() && (crate::settings_file::is_secret(key, value) || crate::backup::credential_line(line))
                    })
                })
            })
        });
    }
    draft.group != PASSWORDS && !(draft.profile_id == APP_SETTINGS && draft.field == "hooks")
}

fn read_drafts(dir: &Path, host_id: &str) -> Result<Vec<Draft>, ()> {
    let bytes = match std::fs::read(dir.join(DRAFTS_FILE)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(()),
    };
    let file = serde_json::from_slice::<DraftFile>(&bytes).map_err(|_| ())?;
    if file.version > SCHEMA {
        return Err(());
    }
    Ok(file
        .drafts
        .into_iter()
        .filter(|d| d.host_id == host_id && kept_on_disk(d))
        .collect())
}

#[cfg(test)]
fn load_drafts(dir: &Path, host_id: &str) -> Vec<Draft> {
    read_drafts(dir, host_id).unwrap()
}

/// Replaces this host's drafts in the file and keeps every other host's.
fn store_drafts(dir: &Path, host_id: &str, drafts: &[Draft]) -> Result<(), String> {
    // Each connected host's worker rewrites the shared file: one at a time, so none drops another's drafts.
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _turn = TURN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let path = dir.join(DRAFTS_FILE);
    let mut file = match std::fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice::<DraftFile>(&bytes).map_err(|error| format!("{} couldn't be parsed: {error}", path.display()))?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => DraftFile::default(),
        Err(error) => return Err(format!("{} couldn't be read: {error}", path.display())),
    };
    if file.version > SCHEMA {
        return Err(format!("{} comes from a newer version of the app", path.display()));
    }
    file.version = SCHEMA;
    file.drafts.retain(|d| d.host_id != host_id && kept_on_disk(d));
    file.drafts.extend(drafts.iter().filter(|d| kept_on_disk(d)).cloned());
    write_json(&path, &file)
}

#[cfg(test)]
mod tests;
