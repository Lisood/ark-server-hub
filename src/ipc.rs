//! Same-user CLI and MCP requests. The pipe authenticates the caller, and this module limits what it can do.
#![cfg_attr(not(windows), allow(dead_code))]
use crate::config::{Server, TOOL_ACCESS};
use crate::engine::{lock, write_app_log, BackupFault, Engine, Live, ToolEvent, ToolTone};
use crate::notices::Tone;
use crate::web;
use crate::webhooks::{Alert, Tone as AlertTone};
use chrono::{DateTime, Local, TimeDelta};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(windows)]
mod windows;
#[cfg(all(windows, feature = "desktop"))]
pub(crate) use windows::serve;

#[cfg(all(target_os = "linux", any(feature = "headless", test)))]
mod unix;
#[cfg(all(target_os = "linux", feature = "headless"))]
pub(crate) use unix::Socket;

const MAX_REQUEST: usize = 64 * 1024;
const MAX_REPLY: usize = 1024 * 1024;
const CONTROL: u8 = (TOOL_ACCESS.len() - 1) as u8;
pub(crate) const AFFECTS_HIDDEN_SERVER: &str = "This action affects another server that tools cannot control.";
pub(crate) const NO_LONGER_ALLOWED: &str = "This action is no longer allowed through CLI and MCP.";

pub(crate) fn visible(server: &Server) -> bool {
    matches!(server.tool_access, 1 | CONTROL)
}

pub(crate) fn controls(server: &Server) -> bool {
    server.tool_access == CONTROL
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Source {
    Cli,
    Mcp,
}

impl Source {
    fn label(&self) -> &'static str {
        match self {
            Self::Cli => "CLI",
            Self::Mcp => "MCP",
        }
    }
}

#[derive(Deserialize)]
struct Request {
    v: u32,
    method: String,
    path: String,
    #[serde(default)]
    body: Value,
    source: Source,
    client: String,
}

#[derive(Default)]
struct Peer {
    pid: u32,
    exe: String,
    /// The listening cycle (`ToolsStatus::cycle`) the connection was let in under.
    cycle: u64,
    #[cfg(all(target_os = "linux", any(feature = "headless", test)))]
    unix: Option<unix::Credentials>,
}

#[derive(Default)]
pub(crate) struct RateLimits {
    gets: VecDeque<Instant>,
    posts: VecDeque<Instant>,
    told: Option<Instant>,
    /// Refusals of web and Discord changes noted in the last minute, and how many were left out since.
    refused: VecDeque<(String, Instant)>,
    left_out: usize,
    /// The same for console commands that were sent, which a script can repeat all day.
    sent: VecDeque<(String, Instant)>,
    sent_left_out: usize,
}

impl RateLimits {
    fn take(&mut self, post: bool, now: Instant) -> bool {
        let (queue, window, limit) = if post { (&mut self.posts, 60, 20) } else { (&mut self.gets, 1, 10) };
        while queue
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= Duration::from_secs(window))
        {
            queue.pop_front();
        }
        if queue.len() >= limit {
            return false;
        }
        queue.push_back(now);
        true
    }

    /// Whether a refusal for going over the limit is the first in 10 seconds, so a burst is noted once.
    fn tell_refusal(&mut self, now: Instant) -> bool {
        if self
            .told
            .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(10))
        {
            return false;
        }
        self.told = Some(now);
        true
    }

    /// Whether to note this refused change: not when the same one was noted within a minute, and at most 20 a
    /// minute, or anyone in the Discord server could fill the log.
    fn note_refused(&mut self, line: &str, now: Instant) -> bool {
        self.refused
            .retain(|(_, at)| now.saturating_duration_since(*at) < Duration::from_secs(60));
        if self.refused.len() >= 20 || self.refused.iter().any(|(noted, _)| noted == line) {
            self.left_out += 1;
            return false;
        }
        self.refused.push_back((line.to_owned(), now));
        true
    }

    /// Whether to note this console command that was sent: not when the same caller's last one to that server was
    /// noted within a minute. Counted apart from refusals, so those can't keep it out.
    fn note_sent(&mut self, line: &str, now: Instant) -> bool {
        self.sent
            .retain(|(_, at)| now.saturating_duration_since(*at) < Duration::from_secs(60));
        if self.sent.iter().any(|(noted, _)| noted == line) {
            self.sent_left_out += 1;
            return false;
        }
        self.sent.push_back((line.to_owned(), now));
        true
    }
}

pub(crate) fn strip_marks(text: &str) -> String {
    text.chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(c,
                    '\u{00ad}' | '\u{034f}' | '\u{061c}' | '\u{180e}' | '\u{200b}'..='\u{200f}'
                    | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}'
                )
        })
        .collect()
}

pub(crate) struct Redactor(Vec<String>);

impl Redactor {
    pub(crate) fn with_live_secrets(mut secrets: Vec<String>, live: &[Live]) -> Self {
        secrets.extend(live.iter().filter_map(|entry| entry.run_password.clone()));
        Self::new(secrets)
    }

    pub(crate) fn new(secrets: Vec<String>) -> Self {
        let mut secrets: Vec<_> = secrets
            .iter()
            .map(|secret| strip_marks(secret))
            .filter(|secret| !secret.is_empty())
            .collect();
        secrets.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        secrets.dedup();
        Self(secrets)
    }

    /// As `text`, for a reply of several lines, which `text` would run together.
    pub(crate) fn lines(&self, text: &str) -> String {
        let lines: Vec<_> = text.lines().map(|line| self.text(&line.replace('\t', " "), usize::MAX)).collect();
        lines.join("\n")
    }

    pub(crate) fn text(&self, text: &str, cap: usize) -> String {
        let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
        let cleaned = strip_marks(text);
        let mut out = String::new();
        let mut rest = cleaned.as_str();
        let mut prev = None;
        let mut chars = 0;
        while chars < cap && !rest.is_empty() {
            // A short value such as "ab" would otherwise hide every word that contains it.
            let whole = |secret: &str| secret.chars().count() >= 4 || (!word(prev) && !word(rest[secret.len()..].chars().next()));
            if let Some(secret) = self.0.iter().find(|secret| rest.starts_with(secret.as_str()) && whole(secret)) {
                out.push_str("[hidden]");
                prev = secret.chars().last();
                rest = &rest[secret.len()..];
                chars += "[hidden]".len();
            } else if let Some(c) = rest.chars().next() {
                out.push(c);
                prev = Some(c);
                rest = &rest[c.len_utf8()..];
                chars += 1;
            }
        }
        out.chars().take(cap).collect()
    }

    /// Hides secrets everywhere and `names` in prose fields.
    fn reply(&self, names: &Redactor, value: &mut Value, key: &str) {
        match value {
            Value::String(text) => {
                let cap = if matches!(key, "name" | "profileName" | "characterName" | "sessionName") {
                    64
                } else {
                    512
                };
                // Known secrets first, whole, as tokenising a line would split a password that has spaces.
                let known = self.text(text, usize::MAX);
                // Then names, so a hidden name inside a password can't break it up before it is hidden whole.
                let known = if matches!(key, "message" | "text" | "lines") {
                    names.text(&known, usize::MAX)
                } else {
                    known
                };
                // Launch lines are not parsed here: the app's own launch note leaves out its passwords where it is made.
                *text = known.chars().take(cap).collect();
            }
            Value::Array(items) => items.iter_mut().for_each(|item| self.reply(names, item, key)),
            Value::Object(fields) => {
                for (key, field) in fields {
                    // Wire identifiers, enumerated values and times the app writes don't contain prose from the game.
                    // A backup's file name is the app's own and is sent back to restore it, so it must stay exact.
                    if !matches!(
                        key.as_str(),
                        "action"
                            | "apiVersion"
                            | "appVersion"
                            | "cursor"
                            | "error"
                            | "id"
                            | "hostId"
                            | "spkiSha256"
                            | "kind"
                            | "fileName"
                            | "playerId"
                            | "serverId"
                            | "updateId"
                            | "state"
                            | "status"
                            | "tone"
                            | "at"
                            | "date"
                            | "requestedAt"
                            | "confirmedAt"
                            | "completedAt"
                            | "failedAt"
                            | "finishedAt"
                            | "installedBuildCheckedAt"
                            | "nextRestart"
                            | "nextBackup"
                            | "newestBackup"
                    ) {
                        self.reply(names, field, key);
                    }
                }
            }
            _ => {}
        }
    }
}

struct Event {
    seq: u64,
    at: DateTime<Local>,
    endpoint: String,
    kind: &'static str,
    tone: &'static str,
    text: String,
}

pub(crate) struct EventRing {
    boot: i64,
    seq: u64,
    entries: VecDeque<Event>,
}

impl Default for EventRing {
    fn default() -> Self {
        Self {
            boot: Local::now().timestamp_nanos_opt().unwrap_or_default(),
            seq: 0,
            entries: VecDeque::new(),
        }
    }
}

impl EventRing {
    const KEPT: usize = 1000;

    pub(crate) fn push(&mut self, server: &Server, kind: Alert, text: Option<&str>, tone: AlertTone) {
        let kind = match kind {
            Alert::Chat | Alert::AdminCommands => return,
            Alert::Starting => "starting",
            Alert::Running => "running",
            Alert::Stopping => "stopping",
            Alert::Stopped => "stopped",
            Alert::Updating => "updating",
            Alert::Players => "players",
            Alert::Countdown => "countdown",
            Alert::NotResponding => "notResponding",
            Alert::Failed => "failed",
        };
        let tone = match tone {
            AlertTone::Info => "info",
            AlertTone::Join => "good",
            AlertTone::Leave => "bad",
            AlertTone::Busy => "warn",
        };
        if self.entries.len() == Self::KEPT {
            self.entries.pop_front();
        }
        self.seq += 1;
        self.entries.push_back(Event {
            seq: self.seq,
            at: Local::now(),
            endpoint: server.endpoint.clone(),
            kind,
            tone,
            text: text.unwrap_or(kind).to_owned(),
        });
    }

    fn read(&self, since: Option<&str>, limit: usize, visible: &HashMap<&str, String>) -> Value {
        let first = self.entries.front().map_or(self.seq, |event| event.seq - 1);
        let at = since.and_then(|cursor| {
            let (boot, seq) = cursor.split_once('.')?;
            (boot.parse() == Ok(self.boot))
                .then(|| seq.parse::<u64>().ok())
                .flatten()
                .filter(|seq| *seq <= self.seq)
        });
        let missed = since.is_some() && at.is_none_or(|seq| seq < first);
        let mut cursor = at.unwrap_or(first).max(first);
        let mut events = Vec::new();
        for entry in self.entries.iter().skip_while(|event| event.seq <= at.unwrap_or(first).max(first)) {
            if let Some(id) = visible.get(entry.endpoint.as_str()) {
                if events.len() == limit {
                    break;
                }
                events.push(json!({ "seq": entry.seq, "at": entry.at.to_rfc3339(), "serverId": id, "kind": entry.kind, "tone": entry.tone, "text": entry.text }));
            }
            cursor = entry.seq;
        }
        json!({ "cursor": format!("{}.{cursor}", self.boot), "events": events, "missed": missed })
    }
}

pub(crate) fn query_value<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find_map(|(name, value)| (name == key).then_some(value))
}

fn count(query: &str, key: &str, default: usize, cap: usize) -> usize {
    query_value(query, key)
        .and_then(|text| text.parse::<usize>().ok())
        .unwrap_or(default)
        .clamp(1, cap)
}

pub(crate) fn hello(engine: &Engine, administrator: bool) -> Value {
    let config = engine.config();
    json!({
        "appVersion": env!("CARGO_PKG_VERSION"),
        "apiVersion": web::API_VERSION,
        "allowRisky": administrator || config.cli_allow_risky,
        "servers": config.servers.iter().filter(|server| administrator || visible(server)).count(),
        "controlServers": config.servers.iter().filter(|server| administrator || controls(server)).count(),
    })
}

pub(crate) fn feed(engine: &Engine, query: &str, administrator: bool) -> Result<Value, String> {
    let config = engine.config();
    let server = query_value(query, "server");
    let selected = server.map(web::decoded);
    let visible: HashMap<_, _> = config
        .servers
        .iter()
        .enumerate()
        .filter(|(_, server)| administrator || visible(server))
        .filter_map(|(index, server)| {
            let id = web::api_id(&config.servers, index);
            selected
                .as_ref()
                .is_none_or(|only| *only == id)
                .then_some((server.endpoint.as_str(), id))
        })
        .collect();
    if let Some(server) = server.filter(|_| visible.is_empty()) {
        return Err(server.to_owned());
    }
    let since = query_value(query, "since").map(web::decoded);
    Ok(lock(&engine.events).read(since.as_deref(), count(query, "limit", 200, 200), &visible))
}

pub(crate) fn server_read(
    engine: &Engine,
    index: usize,
    expected: &Server,
    id: &str,
    action: &str,
    query: &str,
    administrator: bool,
) -> Option<Value> {
    let config = engine.config();
    let server = config
        .servers
        .get(index)
        .filter(|server| server.endpoint == expected.endpoint && (administrator || visible(server)))?;
    let live = engine.live();
    let entry = live.get(index)?;
    if action == "log" {
        let lines = count(query, "lines", 100, 500);
        return Some(json!({ "id": id, "lines": entry.log.iter().skip(entry.log.len().saturating_sub(lines)).collect::<Vec<_>>() }));
    }
    let now = Instant::now();
    let next_backup = entry
        .next_backup
        .and_then(|at| TimeDelta::from_std(at.saturating_duration_since(now)).ok())
        .and_then(|wait| Local::now().checked_add_signed(wait));
    let mut health = json!({
        "id": id, "state": entry.state.label(), "playerCount": entry.players.len(), "maxPlayers": server.max_players,
        "cpuPercent": entry.cpu, "memoryBytes": entry.memory, "uptimeSeconds": entry.started.map(|at| at.elapsed().as_secs()),
        "gameVersion": server.ark_version, "updateAvailable": entry.update_available, "consoleDown": entry.console_down,
        "countdownSeconds": entry.countdown, "job": web::job(entry),
        "nextRestart": entry.next_restart.map(|at| at.to_rfc3339()), "nextBackup": next_backup.map(|at| at.to_rfc3339()),
        "newestBackup": entry.newest_backup.flatten().map(|at| at.to_rfc3339()), "backupInProgress": entry.backing_up,
        "backupWaiting": entry.backup_waiting.is_some(),
        "lastFullBackup": web::full_backup_status(entry),
        "failingBackups": entry.backups_failing.iter().map(|(fault, at)| {
            let kind = match fault {
                BackupFault::Unknown => "unknown",
                BackupFault::Skipped => "skipped",
                BackupFault::Location => "location",
                BackupFault::Incomplete | BackupFault::Piling => "incomplete",
                BackupFault::NoRoom => "no_room",
                BackupFault::Failed(_) => "failed",
            };
            json!({ "kind": kind, "at": at.to_rfc3339() })
        }).collect::<Vec<_>>(),
        "lastFailure": entry.last_failure.as_ref().map(|(at, text)| json!({ "at": at.to_rfc3339(), "text": text })),
    });
    let facts: Vec<_> = live.iter().map(|live| crate::checks::CheckLive::new(live, now)).collect();
    let snapshot = config.clone();
    let target = entry.backup_target.clone();
    drop(live);
    drop(config);
    // The next timed backup may have been planned from an archive of a server tools can't see that shares the folder,
    // even one gone since, so it is left out while one does.
    let folder = target
        .as_ref()
        .map_or_else(|| snapshot.servers[index].backups_dir(), |(_, dir)| dir.clone());
    let hidden: Vec<_> = snapshot
        .servers
        .iter()
        .enumerate()
        .filter(|(i, s)| !administrator && *i != index && !visible(s) && (!s.folder.trim().is_empty() || !s.backup_dir.trim().is_empty()))
        .map(|(_, s)| (s.name.clone(), s.backups_dir()))
        .collect();
    if !hidden.is_empty() && crate::config::backup_sharer(&folder, &hidden).0.is_some() {
        health["nextBackup"] = Value::Null;
    }
    // The newest the scan found may be another server's that shares the folder, one tools can't see.
    if let Some((map, dir)) = target {
        let mut newest_unseen = None;
        // Newest first, so the owners of older archives are never looked up.
        let shown = crate::backup::list(&dir)
            .into_iter()
            .filter(|(path, _)| {
                path.file_name()
                    .and_then(|name| crate::backup::own_file(&name.to_string_lossy(), &map))
                    .is_some_and(|(_, zip)| zip)
            })
            .find(|(path, _)| {
                let sees = administrator || web::tool_sees_archive(engine, &expected.endpoint, path);
                newest_unseen.get_or_insert(!sees);
                sees
            })
            .map(|(_, at)| at);
        health["newestBackup"] = json!(shown.map(|at| at.to_rfc3339()));
        // The next timed backup may be planned from the newest archive, so it would tell when an unseen one was made.
        if newest_unseen == Some(true) {
            health["nextBackup"] = Value::Null;
        }
    }
    let mut issues = Vec::new();
    crate::checks::server_issues(&snapshot, index, &snapshot.servers[index], &facts, &mut issues);
    engine.drop_put_away(&mut issues);
    // An issue shared with a server tools can't see would tell them it exists.
    issues.retain(|issue| administrator || issue.peers.iter().all(|&peer| snapshot.servers.get(peer).is_some_and(visible)));
    health["problems"] = json!(issues
        .into_iter()
        .map(|issue| {
            let level = if issue.level == crate::checks::Level::Problem {
                "problem"
            } else {
                "advice"
            };
            json!({ "level": level, "text": issue.text })
        })
        .collect::<Vec<_>>());
    Some(health)
}

fn refusal(status: u16, code: &str, message: &str) -> (u16, Value) {
    (status, json!({ "error": code, "message": message }))
}

fn post_action<'a>(tail: &[&'a str]) -> Option<&'a str> {
    match tail {
        [action]
            if web::SERVER_ACTIONS.contains(action)
                || matches!(
                    *action,
                    "chat" | "broadcast" | "whitelist" | "mods" | "settings" | "schedule" | "wipe"
                ) =>
        {
            Some(action)
        }
        ["players", _, action @ ("kick" | "ban" | "unban")] => Some(action),
        ["backups", _, "restore"] => Some("restore_backup"),
        _ => None,
    }
}

pub(crate) fn same_tool_path(first: &Path, second: &Path) -> bool {
    use crate::paths::Real;
    match (Real::of(first), Real::of(second)) {
        (Ok(first), Ok(second)) => first == second,
        // A path refused on this host may be the other one, so the check fails closed.
        _ => crate::paths::host::maybe_same_folder(first, second),
    }
}

pub(crate) fn write_access(engine: &Engine, server: &Server, action: &str) -> Result<(), String> {
    checked_write_access(engine, server, action, true)
}

pub(crate) fn legacy_wipe_access(engine: &Engine, server: &Server) -> Result<(), String> {
    checked_write_access(engine, server, "wipe", false)
}

fn checked_write_access(engine: &Engine, server: &Server, action: &str, pipe: bool) -> Result<(), String> {
    let config = engine.config();
    let Some(current) = config
        .servers
        .iter()
        .find(|other| other.endpoint == server.endpoint && other.folder == server.folder)
    else {
        return Err(crate::engine::LIST_MOVED.into());
    };
    if (pipe && !config.cli_enabled) || !controls(current) || (action == "wipe" && !config.cli_allow_risky) {
        return Err(if pipe {
            NO_LONGER_ALLOWED.into()
        } else {
            "Control access and permission for risky actions are required to wipe a world.".into()
        });
    }
    drop(config);
    if shares_with_uncontrolled(engine, server, action) {
        return Err(AFFECTS_HIDDEN_SERVER.into());
    }
    Ok(())
}

fn shares_with_uncontrolled(engine: &Engine, server: &Server, action: &str) -> bool {
    if server.folder.trim().is_empty() {
        return false;
    }
    let shared_install = matches!(action, "start" | "restart" | "update" | "mods" | "settings");
    let shared_ini = matches!(action, "start" | "restart" | "settings");
    let shared_whitelist = action == "whitelist";
    let shared_ban = matches!(action, "ban" | "unban");
    if action == "wipe" {
        return engine.tool_saves_shared_with(server, |other| !controls(other));
    }
    if !(shared_install || shared_ini || shared_ban || shared_whitelist) {
        return false;
    }
    let others: Vec<_> = engine
        .config()
        .servers
        .iter()
        .filter(|other| other.endpoint != server.endpoint && !controls(other) && !other.folder.trim().is_empty())
        .cloned()
        .collect();
    let same = same_tool_path;
    others.iter().any(|other| {
        ((shared_install || shared_ban) && same(Path::new(&server.folder), Path::new(&other.folder)))
            || (shared_ini && same(&server.ini_dir(), &other.ini_dir()))
            || (shared_whitelist && (same(&server.win64(), &other.win64()) || same(&server.join_list(), &other.join_list())))
            || (shared_ban && same(&server.win64(), &other.win64()))
            || (shared_ban && same(&server.ban_list(), &other.ban_list()))
    })
}

/// How long a client counts as connected after its last request, as each request has its own connection.
const CLIENT_SEEN: Duration = Duration::from_secs(60);
const CLIENT_NAMES: usize = 32;
/// Client names are caller-supplied, so after this many "connected" notices in a run new names come in quietly.
const CLIENT_NOTICES: usize = 256;

/// Sets the connected names from the recently seen ones. Says whether they changed.
fn recount(status: &mut crate::engine::ToolsStatus, now: Instant) -> bool {
    let clients: Vec<_> = status
        .seen
        .iter()
        .filter(|(_, at)| now.saturating_duration_since(*at) < CLIENT_SEEN)
        .map(|(name, _)| name.clone())
        .collect();
    let changed = clients != status.clients;
    status.clients = clients;
    changed
}

/// Notes a request that was let in during listening `cycle`, and says so the first time a name is seen this run.
fn note_client(engine: &Engine, name: &str, now: Instant, cycle: u64) {
    let fresh = {
        let mut status = lock(&engine.tools);
        // Listening has ended since, and with it the list it would join.
        if status.cycle != cycle {
            return;
        }
        status.last_request = Some((Local::now(), name.to_owned()));
        let known = status
            .seen
            .iter()
            .position(|(seen, _)| seen == name)
            .and_then(|at| status.seen.remove(at))
            .is_some();
        if status.seen.len() == CLIENT_NAMES {
            status.seen.pop_front();
        }
        status.seen.push_back((name.to_owned(), now));
        recount(&mut status, now);
        engine.tools_seen.fetch_add(1, Ordering::Relaxed);
        let fresh = !known && status.notices < CLIENT_NOTICES;
        status.notices += usize::from(fresh);
        fresh
    };
    if fresh {
        engine.notify_unlogged(None, Tone::Info, &format!("{name} connected to this app"));
    }
}

/// Drops clients quiet for a minute from the connected count. Called each second while listening.
pub(crate) fn forget_idle_clients(engine: &Engine, now: Instant) {
    if recount(&mut lock(&engine.tools), now) {
        engine.tools_seen.fetch_add(1, Ordering::Relaxed);
    }
}

struct Caller<'a> {
    client: &'a str,
    source: &'a str,
    peer: &'a Peer,
}

/// Keeps one line about a change someone asked for from outside the app: in hub.log, in the console of the server it
/// was about, given by name and id, and in the activity list of App settings.
fn record(engine: &Engine, server: Option<(&str, &str)>, line: &str, status: u16) {
    write_app_log(server.map_or("app", |(name, _)| name), line);
    if let Some((_, endpoint)) = server {
        let config = engine.config();
        if let Some(index) = config.servers.iter().position(|current| current.endpoint == endpoint) {
            if let Some(live) = engine.live().get_mut(index) {
                // Resolve the permanent id while holding the list so this can't land in a shifted server's console.
                live.note(line);
            }
        }
    }
    let tone = if status >= 500 {
        ToolTone::Bad
    } else if status >= 400 {
        ToolTone::Warn
    } else {
        ToolTone::Good
    };
    let text = server.map_or_else(|| line.to_owned(), |(name, _)| format!("{} / {line}", strip_marks(name)));
    let mut tools = lock(&engine.tools);
    if tools.recent.len() == 30 {
        tools.recent.pop_back();
    }
    tools.recent.push_front(ToolEvent {
        at: Local::now(),
        text,
        tone,
    });
    engine.tools_seen.fetch_add(1, Ordering::Relaxed);
}

/// A change asked for over the web or in Discord. Only fixed words, the owner's name for the key and a Discord user
/// id go in: never a command, a file's text, a player or a secret.
pub(crate) struct RemoteChange {
    pub(crate) who: String,
    pub(crate) via: &'static str,
    pub(crate) action: String,
    /// The name and id of the server it is about, read before the change, which may rename or remove it.
    pub(crate) server: Option<(String, String)>,
}

impl RemoteChange {
    /// Notes how it was answered. `code` says why it was refused, with a status of 400 or more.
    pub(crate) fn answered(&self, engine: &Engine, status: u16, code: &str) {
        let Self { who, via, action, server } = self;
        let who: String = strip_marks(who).chars().take(80).collect();
        let server = server.as_ref().map(|(name, endpoint)| (name.as_str(), endpoint.as_str()));
        let mut line = if status < 400 {
            format!("Accepted {action} from {who} through {via}")
        } else if !code.is_empty() && code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
            format!("Refused {action} ({code}) from {who} through {via}")
        } else {
            format!("Refused {action} ({status}) from {who} through {via}")
        };
        {
            let mut limits = lock(&engine.tool_limits);
            let about = format!("{line} {}", server.map_or("", |(_, endpoint)| endpoint));
            let noted = match status {
                400.. => limits.note_refused(&about, Instant::now()),
                _ if action == "rcon" => limits.note_sent(&about, Instant::now()),
                _ => true,
            };
            if !noted {
                return;
            }
            match std::mem::take(&mut limits.left_out) {
                0 => {}
                1 => line.push_str(". 1 more refusal before this was left out"),
                n => line.push_str(&format!(". {n} more refusals before this were left out")),
            }
            match std::mem::take(&mut limits.sent_left_out) {
                0 => {}
                1 => line.push_str(". 1 more accepted rcon before this was left out"),
                n => line.push_str(&format!(". {n} more accepted rcon before this were left out")),
            }
        }
        record(engine, server, &line, status);
    }
}

fn audit(engine: &Engine, server: Option<&Server>, caller: Caller<'_>, action: &str, status: u16, risky: bool, code: &str) {
    let Caller { client, source, peer } = caller;
    let did = if status >= 400 {
        format!("Refused {action} ({code}) from")
    } else {
        format!("Accepted {action} from")
    };
    let line = format!("{did} {client} through {source} (pid {} {})", peer.pid, peer.exe);
    #[cfg(all(target_os = "linux", any(feature = "headless", test)))]
    let line = match &peer.unix {
        Some(cred) => format!(
            "{did} {client} through Unix socket (pid {}, uid {}, gid {}, groups {:?})",
            peer.pid, cred.uid, cred.gid, cred.groups
        ),
        None => line,
    };
    record(
        engine,
        server.map(|server| (server.name.as_str(), server.endpoint.as_str())),
        &line,
        status,
    );

    let about = server.map_or("a server", |server| server.name.as_str());
    let why = match code {
        "watch_only" => Some("it is set to Watch only. You can change this on the server's Overview page."),
        "risky_disabled" => Some("risky actions are off under App settings, CLI and MCP."),
        "affects_hidden_server" => Some("the action affects another server that tools cannot control."),
        "confirmation_required" => Some("the request needs the server id as confirmation."),
        "not_allowed_over_pipe" => Some("that action is unavailable to tools."),
        "server_not_found" => Some("that server is unavailable to tools."),
        "tools_disabled" => Some("AI and script access has been turned off."),
        "socket_administrator_required" => Some("that route requires a local hub administrator."),
        _ => None,
    };
    if let Some(why) = why {
        engine.notify(
            server,
            Tone::Info,
            &format!("{client} asked for {action} on {about}. It was refused because {why}"),
        );
    } else if risky {
        // The socket ignores the request's own source, so a notice doesn't repeat it either.
        #[cfg(all(target_os = "linux", any(feature = "headless", test)))]
        let via = if peer.unix.is_some() { "Unix socket" } else { source };
        #[cfg(not(all(target_os = "linux", any(feature = "headless", test))))]
        let via = source;
        engine.notify(server, Tone::Info, &format!("{client} requested {action} on {about} through {via}"));
    }
}

/// Hides server names in prose fields; the names of the servers a reply lists are left as they are.
fn hide_names(names: &Redactor, value: &mut Value, key: &str) {
    match value {
        Value::String(text) if matches!(key, "message" | "text" | "lines") => *text = names.text(text, usize::MAX),
        Value::Array(items) => items.iter_mut().for_each(|item| hide_names(names, item, key)),
        Value::Object(fields) => fields.iter_mut().for_each(|(key, field)| hide_names(names, field, key)),
        _ => {}
    }
}

fn should_redact_reply(administrator: bool, path: &str) -> bool {
    !(administrator && crate::host::api::host_path(path))
}

fn encode(status: u16, body: &Value) -> String {
    json!({ "v": 1, "status": status, "body": body }).to_string() + "\n"
}

fn answer(engine: &Arc<Engine>, line: &[u8], peer: &Peer) -> String {
    #[cfg(all(target_os = "linux", any(feature = "headless", test)))]
    let administrator = peer.unix.as_ref().is_some_and(|cred| cred.administrator);
    #[cfg(not(all(target_os = "linux", any(feature = "headless", test))))]
    let administrator = false;
    let config = engine.config();
    let secrets = config.secret_values();
    let hidden_names: Vec<_> = config
        .servers
        .iter()
        .filter(|server| !administrator && !visible(server))
        .map(|server| server.name.clone())
        .collect();
    let enabled = config.cli_enabled;
    drop(config);
    let clean = Redactor::with_live_secrets(secrets, &engine.live());
    let peer = Peer {
        pid: peer.pid,
        exe: clean.text(&peer.exe, 100),
        cycle: peer.cycle,
        #[cfg(all(target_os = "linux", any(feature = "headless", test)))]
        unix: peer.unix.clone(),
    };
    let invalid = |status, code, message| {
        let (status, body) = refusal(status, code, message);
        let caller = Caller {
            client: "Unknown client",
            source: "tools",
            peer: &peer,
        };
        audit(engine, None, caller, "request", status, false, code);
        encode(status, &body)
    };
    if line.len() > MAX_REQUEST || (line.len() == MAX_REQUEST && !line.ends_with(b"\n")) {
        return invalid(413, "request_too_large", "The request exceeds 64 KiB.");
    }
    let Ok(mut request) = serde_json::from_slice::<Request>(line) else {
        return invalid(400, "invalid_request", "Send a version 1 JSON request.");
    };
    if !line.ends_with(b"\n")
        || request.v != 1
        || !matches!(request.method.as_str(), "GET" | "POST")
        || !(request.body.is_null() || request.body.is_object())
        || !request.path.starts_with('/')
        || request.client.trim().is_empty()
        || request.client.chars().count() > 100
    {
        return invalid(
            400,
            "invalid_request",
            "Send a version 1 GET or POST request with an object or null body and a client name of at most 100 characters.",
        );
    }
    let client = clean.text(&request.client, 100);
    if client.trim().is_empty() {
        return invalid(
            400,
            "invalid_request",
            "Send a version 1 GET or POST request with an object or null body and a client name of at most 100 characters.",
        );
    }
    let source = request.source.label();
    let post = request.method == "POST";
    let (parts, _) = web::path_parts(&request.path);
    let mut target = None;
    let mut action = if post { "change" } else { "read" };
    let mut risky = false;
    let (mut status, mut body) = (|| {
        #[cfg(all(target_os = "linux", any(feature = "headless", test)))]
        if let Some(cred) = peer.unix.as_ref().filter(|_| crate::host::api::host_path(&request.path)) {
            let Ok(body) = unix::host_body(line) else {
                return refusal(400, "invalid_request", "Send a version 1 JSON request.");
            };
            let (status, body) = crate::host::api::serve_socket(engine, &request.method, &request.path, &body, cred.uid, administrator);
            // The host records protected access before releasing the first chunk.
            // Successful continuation reads must not crowd out other audit entries.
            action = if post && request.path.ends_with("/backups/download") {
                "backup download"
            } else if post {
                "host mutation"
            } else {
                "host read"
            };
            return (status[..3].parse().unwrap_or(500), body);
        }
        if !enabled && !administrator {
            return refusal(403, "tools_disabled", "AI and script access is off.");
        }
        let hello = !post && parts == ["ipc", "hello"];
        if !administrator && !hello && !lock(&engine.tool_limits).take(post, Instant::now()) {
            return refusal(429, "rate_limited", "Too many requests. Wait and try again.");
        }
        note_client(engine, &client, Instant::now(), peer.cycle);
        if let ["api", "v1", "servers", id, tail @ ..] = parts.as_slice() {
            let Some((index, server, canonical)) = web::server_index(engine, id).filter(|(_, server, _)| administrator || visible(server))
            else {
                return (404, web::missing_server(id));
            };
            let server = &*target.insert(server);
            if post {
                let Some(found) = post_action(tail) else {
                    return refusal(404, "not_found", "No such tool route.");
                };
                action = found;
                let denied = |status, code, message| {
                    let (status, mut body) = refusal(status, code, message);
                    body["action"] = json!(action);
                    body["id"] = json!(canonical);
                    (status, body)
                };
                if !administrator && action == "restore_backup" && request.body["allowOtherServer"] == true {
                    return denied(403, "not_allowed_over_pipe", "Tools cannot restore another server's backup.");
                }
                if !administrator && !controls(server) {
                    return denied(403, "watch_only", "This server is set to Watch only.");
                }
                if matches!(action, "stop" | "restart") && request.body.get("minutes").is_none() {
                    if request.body.is_null() {
                        request.body = json!({});
                    }
                    request.body["minutes"] = json!(engine.restart_countdown());
                }
                risky = matches!(action, "kill" | "rcon" | "destroy" | "restore_backup" | "wipe")
                    || (matches!(action, "stop" | "restart") && web::minutes_from(&request.body["minutes"]) == Some(0))
                    // An update of a running server restarts it, so no warning is as risky as a restart's: one asked
                    // for, or the server's own update warning when none is.
                    || (action == "update"
                        && engine.state_of(index) == Some(crate::engine::State::Running)
                        && request.body.get("minutes").map_or(Some(engine.update_warning(index)), web::minutes_from) == Some(0))
                    // Its scheduled restart deletes the world, so moving or enabling it is a wipe.
                    || (action == "schedule" && server.next_wipe.is_some());
                if risky && !administrator && !engine.config().cli_allow_risky {
                    return denied(403, "risky_disabled", "Risky actions are disabled in App settings.");
                }
                if risky && request.body["confirm"].as_str() != Some(canonical.as_str()) {
                    return denied(428, "confirmation_required", "Set confirm to the server id to request this action.");
                }
                if matches!(tail, ["players", player, _]
                    if player.len() != 32 || !player.bytes().all(|c| c.is_ascii_alphanumeric()))
                {
                    return denied(400, "invalid_player_id", "A player ID has 32 letters and digits.");
                }
                if !administrator && shares_with_uncontrolled(engine, server, action) {
                    return denied(403, "affects_hidden_server", AFFECTS_HIDDEN_SERVER);
                }
            }
        } else if post {
            return refusal(404, "not_found", "No such tool route.");
        }
        let encoded = if request.body.is_null() {
            String::new()
        } else {
            request.body.to_string()
        };
        web::dispatch(engine, &request.method, &request.path, &encoded, administrator)
    })();
    // Settings lines are already redacted, and a long one is the owner's own value, not player text.
    let settings =
        (!post && status == 200 && matches!(parts.as_slice(), ["api", "v1", "servers", _, "settings"])).then(|| body["lines"].take());
    // A refusal, log line, failure or event may name a profile tools can't see.
    let names = Redactor::new(hidden_names);
    // Host routes authorize and redact their own structured results (2xx, 409 conflicts, and
    // errors). Prose filtering would flatten/truncate INI and multiline conflict values and
    // corrupt rotated tokens and hashes.
    if should_redact_reply(administrator, &request.path) {
        clean.reply(&names, &mut body, "");
    }
    if let Some(mut lines) = settings {
        hide_names(&names, &mut lines, "lines");
        body["lines"] = lines;
    }
    let mut reply = encode(status, &body);
    if reply.len() > MAX_REPLY {
        (status, body) = refusal(413, "reply_too_large", "The reply exceeds 1 MiB. Request fewer entries.");
        reply = encode(status, &body);
    }
    // A flood of refused requests would otherwise fill the log and push everything else out of the activity list.
    let quiet = status == 429 && !lock(&engine.tool_limits).tell_refusal(Instant::now());
    if ((post && action != "backup download") || status >= 400) && !quiet {
        let code = body["error"].as_str().unwrap_or("");
        let caller = Caller {
            client: &client,
            source,
            peer: &peer,
        };
        audit(engine, target.as_ref(), caller, action, status, risky, code);
    }
    reply
}

#[cfg(test)]
mod tests;
