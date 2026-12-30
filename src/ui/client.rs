//! The shared screens over a Hub this window doesn't run: a saved remote host, or on Linux the Hub service on
//! this machine. The screens draw from a copy of the host's profiles kept in an engine that supervises nothing
//! and saves nothing (`host_runtime::mirror`). Settings changed there become drafts that are sent as three-way
//! commits; every action goes to the host over `/api/host/1/` through its connection worker
//! (`crate::remote_host`), or is refused with the reason when the host doesn't offer it. Nothing here touches
//! this machine's game files, processes or settings.

use std::collections::{BTreeSet, HashMap};

use serde_json::{json, Value};

use super::*;
use crate::host::api::mirror;
use crate::remote_host::{self, lock, segment, Call, Command, Conn, Outcome, SaveState, Session};

pub(super) mod pages;
pub(super) mod player_ops;
pub(super) mod stats;
pub(super) mod survivor;
pub(super) use pages::{Ask, Built, HostIni};

/// How often a page's players and console lines are read again while it is on screen.
const READ_AGAIN: Duration = Duration::from_secs(5);
/// How many console lines are asked for at a time.
const CONSOLE_LINES: u32 = 200;
/// How long a preview waits before its question says the host didn't answer.
const PLAN_WAIT: Duration = Duration::from_secs(15);

/// What the person asked a host to do, from any screen.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Act {
    Start,
    Stop {
        minutes: u32,
    },
    Restart {
        minutes: u32,
    },
    Update {
        validate: bool,
    },
    SaveWorld,
    Rcon(String),
    Backup,
    Kick(String),
    Ban(String),
    Unban(String),
    /// Two requests: a preview that names exactly what it ends, then the execute.
    Kill,
    Wipe,
    /// A request built in full by the pages that need more than these (`pages.rs`).
    Built(Box<Built>),
    /// Every server, or those of one cluster.
    StopAll {
        minutes: u32,
        cluster: Option<String>,
    },
    RestartAll {
        minutes: u32,
        cluster: Option<String>,
    },
    UpdateAll {
        cluster: Option<String>,
        /// Not one installation before the others.
        at_once: bool,
    },
}

impl Act {
    /// The capability the host must advertise.
    pub(super) fn operation(&self) -> &'static str {
        match self {
            Act::Start => "start",
            Act::Stop { .. } => "stop",
            Act::Restart { .. } => "restart",
            Act::Update { .. } => "update",
            Act::SaveWorld | Act::Rcon(_) => "rcon",
            Act::Backup => "backupCreate",
            Act::Kick(_) => "playerKick",
            Act::Ban(_) => "playerBan",
            Act::Unban(_) => "playerUnban",
            Act::Kill => "kill",
            Act::Wipe => "wipe",
            Act::Built(built) => built.operation,
            Act::StopAll { .. } => "bulkStopAll",
            Act::RestartAll { .. } => "bulkRestartAll",
            Act::UpdateAll { .. } => "bulkUpdateAll",
        }
    }

    /// The words for the outcome line, naming the server and the host.
    fn label(&self, server: &str, host: &str) -> String {
        let what = match self {
            Act::Start => format!("Start {server}"),
            Act::Stop { .. } => format!("Stop {server}"),
            Act::Restart { .. } => format!("Restart {server}"),
            Act::Update { validate: false } => format!("Update {server}"),
            Act::Update { validate: true } => format!("Check the files of {server}"),
            Act::SaveWorld => format!("Save the world of {server}"),
            Act::Rcon(command) => format!("Send \"{command}\" to {server}"),
            Act::Backup => format!("Back up {server}"),
            Act::Kick(player) => format!("Kick {player} from {server}"),
            Act::Ban(player) => format!("Ban {player} on {server}"),
            Act::Unban(player) => format!("Unban {player} on {server}"),
            Act::Kill => format!("Force stop {server}"),
            Act::Wipe => format!("Wipe {server}"),
            Act::Built(built) => built.what.clone(),
            Act::StopAll { cluster: None, .. } => "Stop every server".into(),
            Act::RestartAll { cluster: None, .. } => "Restart every server".into(),
            Act::UpdateAll { cluster: None, .. } => "Update every server".into(),
            Act::StopAll { cluster: Some(c), .. } => format!("Stop cluster {c}"),
            Act::RestartAll { cluster: Some(c), .. } => format!("Restart cluster {c}"),
            Act::UpdateAll { cluster: Some(c), .. } => format!("Update cluster {c}"),
        };
        format!("{what} on {host}")
    }

    /// The preview and execute paths of a two-request operation, None for one sent at once.
    fn plan_paths(&self, profile: &str) -> Option<(String, String)> {
        let base = match self {
            Act::Kill => format!("/api/host/1/profiles/{}/kill", segment(profile)),
            Act::Wipe => format!("/api/host/1/profiles/{}/wipe", segment(profile)),
            Act::Built(built) => {
                let (preview, _) = built.preview.as_ref()?;
                return Some((preview.clone(), built.path.clone()));
            }
            Act::StopAll { .. } => "/api/host/1/bulk/stop-all".into(),
            Act::RestartAll { .. } => "/api/host/1/bulk/restart-all".into(),
            Act::UpdateAll { .. } => "/api/host/1/bulk/update-all".into(),
            _ => return None,
        };
        Some((format!("{base}/preview"), format!("{base}/execute")))
    }

    fn preview_body(&self) -> Value {
        match self {
            Act::StopAll { minutes, cluster } | Act::RestartAll { minutes, cluster } => {
                let mut body = json!({"minutes": (*minutes).min(120)});
                if let Some(cluster) = cluster {
                    body["cluster"] = json!(cluster);
                }
                body
            }
            Act::UpdateAll { cluster, at_once } => {
                let mut body = json!({});
                if let Some(cluster) = cluster {
                    body["cluster"] = json!(cluster);
                }
                // Only a host that offered the choice knows the word, and an older one refuses it.
                if *at_once {
                    body["oneFirst"] = json!(false);
                }
                body
            }
            Act::Built(built) => built.preview.as_ref().map_or_else(|| json!({}), |(_, body)| body.clone()),
            _ => json!({}),
        }
    }

    /// The request for an operation sent at once.
    fn call(&self, profile: &str, label: String) -> Call {
        let at = |rest: &str| format!("/api/host/1/profiles/{}/{rest}", segment(profile));
        let (path, body) = match self {
            Act::Start => (at("start"), json!({})),
            // A stop or restart always says its minutes: an omitted value would mean no warning at all.
            Act::Stop { minutes } => (at("stop"), json!({"minutes": (*minutes).min(120)})),
            Act::Restart { minutes } => (at("restart"), json!({"minutes": (*minutes).min(120)})),
            Act::Update { validate } => (at("update"), json!({"validate": validate})),
            Act::SaveWorld => (at("rcon"), json!({"command": "SaveWorld"})),
            Act::Rcon(command) => (at("rcon"), json!({"command": command})),
            Act::Backup => (at("backups/create"), json!({"kind": "manual"})),
            Act::Kick(player) => (at("players/kick"), json!({"playerId": player})),
            Act::Ban(player) => (at("players/ban"), json!({"playerId": player})),
            Act::Unban(player) => (at("players/unban"), json!({"playerId": player})),
            Act::Built(built) => (built.path.clone(), built.body.clone()),
            Act::Kill | Act::Wipe | Act::StopAll { .. } | Act::RestartAll { .. } | Act::UpdateAll { .. } => (String::new(), Value::Null),
        };
        Call {
            profile: (!profile.is_empty()).then(|| profile.to_owned()),
            label,
            operation: self.operation(),
            path,
            body,
        }
    }
}

/// A destructive operation waiting for its preview, then for the person to confirm what it names.
pub(super) struct PendingPlan {
    act: Act,
    key: String,
    profile: String,
    label: String,
    execute: String,
    asked: Instant,
}

/// The pages a host's screens show, and why the others aren't there.
pub(super) fn page_refusal(page: Page) -> Option<&'static str> {
    match page {
        Page::Overview
        | Page::Stats
        | Page::Console
        | Page::Players
        | Page::Launch
        | Page::Mods
        | Page::Live
        | Page::Schedule
        | Page::Updates
        | Page::Messages
        | Page::Backups
        | Page::Alerts
        | Page::GameSettings
        | Page::ServerApi => None,
    }
}

/// One host's connection and the copy of its profiles the screens draw from.
pub(super) struct ClientLink {
    pub(super) session: Session,
    /// The view's generation the copy was last made from.
    seen: u64,
    /// Head counts arrive with the server list even when the host withholds player names.
    online: Vec<usize>,
    /// Each server as the host has it, before this window's drafts, by profile id.
    pub(super) host_copy: HashMap<String, Server>,
    /// When each page read was last asked for, by its key.
    asked: HashMap<String, Instant>,
    /// The `Fetched::at` timestamp last consumed for each read key, so unchanged JSON isn't reparsed every frame.
    pub(super) consumed: HashMap<String, Instant>,
    pub(super) plan: Option<PendingPlan>,
    recovery: Option<survivor::Watch>,
    /// Whether the last toast for each request was a final answer.
    told: HashMap<String, bool>,
    /// Previews asked for so far, so a late answer to an earlier one is never taken for the newest.
    previews: u64,
    /// The server an open question is about, by its id, taken when the question first shows: the host's list
    /// can change order while it is open.
    question_about: Option<String>,
    /// Player IDs shown when a list copy was opened. A background refill can change them.
    copy_list_ids: Option<Vec<String>>,
    /// Revisions from before the user started selecting admin-list destinations.
    copy_admin_revisions: HashMap<String, String>,
    /// The questions and reads of the pages in `pages.rs`.
    pub(super) pages: pages::PagesState,
    /// The folder browser, fixes, previews, imports and app-wide settings of `host_admin`.
    admin: host_admin::AdminState,
    pub(super) player_ops: player_ops::PlayerOpsState,
    stats: stats::StatsState,
    /// Answers to console commands, which the host's own console doesn't hold.
    answers: Vec<ConsoleAnswer>,
    /// Its banner asked for the Hosts window, which the window itself owns.
    pub(super) open_hosts: bool,
}

/// An answer to a console command, kept in place among the lines the host sends.
struct ConsoleAnswer {
    profile: String,
    /// The line it came after. None until there is one.
    after: Option<String>,
    lines: Vec<String>,
}

/// The most answers kept, as each can be 64 KB.
const ANSWERS_KEPT: usize = 50;

/// A line cut as the console cuts it, so a place kept by its line is found again.
fn shown_line(mut line: String) -> String {
    crate::engine::limit_display_line(&mut line);
    line
}

/// Puts the answers for `profile` where they came in the host's console `lines`, and drops those whose place is gone
/// from it, as after a restart.
fn with_answers(mut lines: Vec<String>, answers: &mut Vec<ConsoleAnswer>, profile: &str) -> Vec<String> {
    answers.retain_mut(|answer| {
        if answer.profile != profile {
            return true;
        }
        let at = match &answer.after {
            None => lines.len(),
            Some(after) => match lines.iter().rposition(|line| line == after) {
                Some(at) => at + 1,
                None => return false,
            },
        };
        if answer.after.is_none() {
            answer.after = lines.last().cloned();
        }
        lines.splice(at..at, answer.lines.iter().cloned());
        true
    });
    lines
}

/// Drops the oldest answers over the limit. One that came right after a dropped one takes over its place, or it and
/// every later one would lose theirs.
fn drop_old_answers(answers: &mut Vec<ConsoleAnswer>) {
    while answers.len() > ANSWERS_KEPT {
        let old = answers.remove(0);
        let next = answers.iter_mut().find(|answer| answer.profile == old.profile);
        if let Some(next) = next.filter(|next| next.after.is_some() && next.after.as_ref() == old.lines.last()) {
            next.after = old.after;
        }
    }
}

/// The one button beside what is wrong with a connection.
enum Remedy {
    Retry(&'static str),
    OpenHosts,
}

/// What a server's tool access keeps from the pages of a connected desktop, and who can change it.
const HIDDEN_HERE: &str = "This server is hidden from tools, so its checks, backups, stats, online players and settings files are not available here. On the server PC, its owner can set it to Control in App settings, CLI and MCP.";
/// In place of each thing a hidden server's page would list, under `HIDDEN_HERE`.
const HIDDEN_READ: &str = "This shows here once the server isn't hidden.";
const WATCHED_HERE: &str = "This server is Watch only, so its backups and settings files can't be changed from here. On the server PC, its owner can set it to Control in App settings, CLI and MCP.";

/// What is wrong with the connection to `host`, in words the person can act on. `had_values` when it was live
/// before, so its screens still show something.
fn conn_notice(conn: &Conn, host: &str, address: &str, this_pc: bool, had_values: bool) -> Option<(Color32, String, Option<Remedy>)> {
    use Remedy::{OpenHosts, Retry};
    Some(match conn {
        Conn::Live | Conn::Connecting | Conn::NeedsTrust { .. } => return None,
        Conn::NotRunning { .. } if this_pc => (
            WARN,
            "The Hub service isn't running on this PC. Start it with sudo systemctl start ark-server-hub, or check it with ark-server-hubctl doctor. Changes wait as drafts meanwhile.".into(),
            Some(Retry("Try now")),
        ),
        Conn::NotRunning { .. } => (
            WARN,
            format!("Nothing is answering at {address}. On {host}, check that Ark Server Hub is open, its web page is on, and the port is right."),
            Some(Retry("Try now")),
        ),
        Conn::Reconnecting { .. } if !had_values => (
            WARN,
            format!("{host} can't be reached. Check that it is on and on this network, that Ark Server Hub is open there with its web page on, that the port is right, and that its firewall allows Ark Server Hub on private networks."),
            Some(Retry("Try now")),
        ),
        Conn::Stale { .. } | Conn::Reconnecting { .. } => (
            WARN,
            format!(
                "Changes wait as drafts until the host answers again.{} Nothing is queued to send later.",
                if this_pc { "" } else { " Check that it is on and Ark Server Hub is open there." }
            ),
            Some(Retry("Try now")),
        ),
        Conn::LockedOut { .. } => (
            WARN,
            format!("{host} is refusing tries for a while after several wrong keys. If the saved key is wrong, make a new one there, then remove this host and add it again."),
            Some(OpenHosts),
        ),
        Conn::Denied(_) => (
            BAD,
            format!("{host} didn't accept the access key. It may be mistyped, revoked or expired. Make a new key there, then remove this host and add it again."),
            Some(OpenHosts),
        ),
        Conn::KeyUnreadable => (
            BAD,
            "This account can't read the saved access key. Remove this host and add it again.".into(),
            Some(OpenHosts),
        ),
        Conn::WatchOnly => (
            BAD,
            format!("{} On {host}, change its access to Control, under Access keys.", remote_host::WATCH_ONLY),
            Some(Retry("Try again")),
        ),
        Conn::Refused(why) => (BAD, format!("{host} refused this window: {why}"), Some(Retry("Try again"))),
        Conn::CertificateChanged(_) => (
            BAD,
            format!("The connection fingerprint of {host} has changed, so nothing was sent. If you reinstalled Ark Server Hub there, remove this host and add it again. If you didn't, check who is using that address."),
            Some(OpenHosts),
        ),
        Conn::HostChanged(_) => (
            BAD,
            "A different Hub answered at this address, so nothing was sent. If you moved the Hub to another PC, remove this host and add it again.".into(),
            Some(OpenHosts),
        ),
        Conn::NoPermission(why) => (BAD, why.clone(), Some(Retry("Try again"))),
        Conn::Incompatible(_) => (
            BAD,
            format!("{host} runs an older Ark Server Hub that can't be controlled from here. Update it, or use its web page."),
            Some(Retry("Try again")),
        ),
        Conn::HostNewer => (
            BAD,
            format!("{host} runs a newer Ark Server Hub. Update this PC to control it."),
            Some(Retry("Try again")),
        ),
    })
}

impl ClientLink {
    pub(super) fn new(session: Session) -> Self {
        Self {
            session,
            seen: u64::MAX,
            online: Vec::new(),
            host_copy: HashMap::new(),
            asked: HashMap::new(),
            consumed: HashMap::new(),
            plan: None,
            recovery: None,
            told: HashMap::new(),
            previews: 0,
            question_about: None,
            copy_list_ids: None,
            copy_admin_revisions: HashMap::new(),
            pages: pages::PagesState::default(),
            admin: host_admin::AdminState::default(),
            player_ops: player_ops::PlayerOpsState::default(),
            stats: stats::StatsState::default(),
            answers: Vec::new(),
            open_hosts: false,
        }
    }

    pub(super) fn host_name(&self) -> String {
        self.session.host.name()
    }

    /// What this host's screens salt their ids with: its host id once known, its saved name until then.
    pub(super) fn salt(&self) -> egui::Id {
        let host_id = lock(&self.session.view).host_id.clone();
        egui::Id::unique(("host-screens", host_id.unwrap_or_else(|| self.session.host.name())))
    }

    /// Use only the live host's authorized list. The local mirror may also contain unsaved map edits.
    pub(super) fn recovery_profile(&self, endpoint: &str) -> Option<(String, remote_host::RemoteServer)> {
        let view = lock(&self.session.view);
        let host = view.host_id.as_ref().filter(|id| !id.is_empty())?;
        if !matches!(view.machine.conn, Conn::Live) || !view.has_operation("backups") || !view.settings.contains_key(endpoint) {
            return None;
        }
        let mut matching = view.servers.iter().filter(|server| server.id == endpoint);
        let profile = matching.next()?;
        if matching.next().is_some() || profile.id.trim().is_empty() || profile.map.trim().is_empty() {
            return None;
        }
        Some((host.clone(), profile.clone()))
    }

    pub(super) fn tracking_survivor(&self) -> bool {
        self.recovery.is_some()
    }

    /// Why a changing control is off: the connection's state, or an operation the host lacks or keeps from this
    /// access key.
    pub(super) fn refusal(&self, operation: &str) -> Option<String> {
        let view = lock(&self.session.view);
        if let Some(reason) = view.machine.conn.reason(Instant::now(), view.machine.last_ok) {
            return Some(reason);
        }
        view.operation_refusal(operation, &self.session.host.name())
    }

    /// As `refusal`, for the server `profile`, whose tool access may also keep it from this access key.
    pub(super) fn refusal_for(&self, operation: &str, profile: &str) -> Option<String> {
        self.refusal(operation)
            .or_else(|| lock(&self.session.view).access_refusal(operation, profile).map(str::to_owned))
    }

    /// As `refusal_for`, for what a page lists. The page says in full above it that the server is hidden.
    fn read_refusal(&self, operation: &str, profile: &str) -> Option<String> {
        self.refusal(operation).or_else(|| {
            let hidden = lock(&self.session.view).access_refusal(operation, profile).is_some();
            hidden.then(|| HIDDEN_READ.to_owned())
        })
    }

    /// Why a check's `fix` on the server `profile` can't be asked of the host now, or None.
    fn fix_refusal(&self, fix: &Value, profile: &str) -> Option<String> {
        let view = lock(&self.session.view);
        view.machine
            .conn
            .reason(Instant::now(), view.machine.last_ok)
            .or_else(|| view.fix_refusal(fix, &self.host_name(), profile))
    }

    /// Asks the host for `path` again once `READ_AGAIN` has passed since the last time.
    fn read_now_and_then(&mut self, key: String, operation: &'static str, path: String) {
        if self.refusal(operation).is_some() {
            return;
        }
        {
            // A page that waits for its first answer would wait for good on a server hidden from this key.
            let mut view = lock(&self.session.view);
            if view.path_refusal(operation, &path).is_some() {
                let kept = Err(HIDDEN_READ.to_owned());
                if view.reads.get(&key).is_none_or(|read| read.result != kept) {
                    let at = Instant::now();
                    view.reads.insert(key, remote_host::Fetched { at, result: kept });
                }
                return;
            }
        }
        // A busy worker may take longer than READ_AGAIN even to start this read.
        // Wait for its answer (including errors) before adding another to the queue.
        if let Some(asked) = self.asked.get(&key) {
            if asked.elapsed() < READ_AGAIN || lock(&self.session.view).reads.get(&key).is_none_or(|f| f.at < *asked) {
                return;
            }
        }
        self.asked.insert(key.clone(), Instant::now());
        self.session.send(Command::Read { key, operation, path });
    }
}

/// The engine's state for a state the host names.
fn state_named(name: &str) -> State {
    match name {
        "starting" => State::Starting,
        "running" => State::Running,
        "stopping" => State::Stopping,
        "updating" => State::Updating,
        "installing" => State::Installing,
        "working" => State::Busy,
        _ => State::Stopped,
    }
}

/// A server as the host serves it: its listed name and map, then every setting it sent. Passwords are
/// write-only, so they stay empty here.
pub(super) fn server_from_host(id: &str, name: &str, map: &str, settings: Option<&Value>) -> Server {
    let mut server = Server {
        endpoint: id.to_owned(),
        name: name.to_owned(),
        map: map.to_owned(),
        ..Server::default()
    };
    if let Some(settings) = settings {
        let unread = mirror::apply_settings(&mut server, settings);
        if !unread.is_empty() {
            crate::engine::write_app_log(
                "app",
                &format!(
                    "Some settings of {name} sent by the host couldn't be read and show their defaults: {}",
                    unread.join(", ")
                ),
            );
        }
    }
    server
}

/// Puts a host's drafts back on its server, so what was typed shows until it is saved or dropped.
pub(super) fn with_drafts(mut server: Server, drafts: &[remote_host::Draft]) -> Server {
    let mut groups = serde_json::Map::new();
    for draft in drafts
        .iter()
        .filter(|d| d.profile_id == server.endpoint && d.group != remote_host::INI_GROUP)
    {
        if draft.group == "passwords" {
            let text = draft.value.as_str().unwrap_or_default().to_owned();
            match draft.field.as_str() {
                "rcon_password" => server.rcon_password = text,
                "server_password" => server.server_password = text,
                "webhook_url" => server.webhook_url = text,
                _ => {}
            }
            continue;
        }
        let group = groups.entry(draft.group.clone()).or_insert_with(|| json!({}));
        group[&draft.field] = draft.value.clone();
    }
    mirror::apply_settings(&mut server, &Value::Object(groups));
    server
}

/// The changed fields of `edited` against `host`, as (group, field, value), passwords last.
pub(super) fn edits_between(host: &Server, edited: &Server) -> Vec<(String, String, Value)> {
    let before = mirror::settings_of(host);
    let after = mirror::settings_of(edited);
    let mut changed = Vec::new();
    for (group, fields) in &after {
        let Some(fields) = fields.as_object() else { continue };
        for (field, value) in fields {
            if before.get(group).and_then(|old| old.get(field)) != Some(value) {
                changed.push((group.clone(), field.clone(), value.clone()));
            }
        }
    }
    for ((field, typed), (_, held)) in mirror::passwords_of(edited).into_iter().zip(mirror::passwords_of(host)) {
        if typed != held {
            changed.push(("passwords".into(), field.into(), json!(typed)));
        }
    }
    changed
}

impl App {
    /// The screens for `session`'s host, with UI state of their own: page, dialogs, drafts and console.
    pub(super) fn for_host(session: Session) -> Self {
        let config = Config {
            no_save: true,
            ..Config::default()
        };
        let mut app = Self::from_host(host_runtime::mirror(config), None, None, false);
        app.client = Some(ClientLink::new(session));
        app.sync_mirror();
        app
    }

    pub(super) fn on_client(&self) -> bool {
        self.client.is_some()
    }

    /// The host returns presence flags only. An empty editor keeps the saved value.
    pub(super) fn host_secret_set(&self, profile: &str, field: &str) -> bool {
        self.client.as_ref().is_some_and(|link| {
            lock(&link.session.view)
                .settings
                .get(profile)
                .is_some_and(|v| v["settings"]["passwords"][field] == "set")
        })
    }

    /// True when a connected host has sent this server's settings without `field`, as an older one does.
    pub(super) fn host_leaves_out(&self, profile: &str, group: &str, field: &str) -> bool {
        self.client.as_ref().is_some_and(|link| {
            lock(&link.session.view)
                .settings
                .get(profile)
                .is_some_and(|v| v["settings"][group].get(field).is_none())
        })
    }

    pub(super) fn host_app_fields_available(&self, fields: &[&str]) -> bool {
        self.client.as_ref().is_none_or(|link| {
            lock(&link.session.view)
                .settings
                .get(remote_host::APP_SETTINGS)
                .is_some_and(|v| fields.iter().all(|field| v["settings"]["app"].get(*field).is_some()))
        })
    }

    pub(super) fn remote_online(&self, index: usize) -> Option<usize> {
        self.client.as_ref()?.online.get(index).copied()
    }

    /// An empty cache alone doesn't establish that the server is empty.
    pub(super) fn remote_roster_problem(&self, index: usize) -> Option<&'static str> {
        let link = self.client.as_ref()?;
        let id = self.engine.config().servers.get(index)?.endpoint.clone();
        let view = lock(&link.session.view);
        if !view.has_operation("players") {
            return Some("This host does not provide a player list.");
        }
        match view.reads.get(&format!("players:{id}")).map(|read| &read.result) {
            None => Some("Waiting for the host’s player list."),
            Some(Err(_)) => Some("The host’s player list could not be refreshed."),
            Some(Ok(body)) if body["partial"] == true => Some("The host’s player list is incomplete."),
            Some(Ok(_)) => None,
        }
    }

    /// Copies the host's servers into the screens' engine once they changed, keeping this window's drafts on
    /// top. A server whose copy is the same is left as it is, so nothing being typed is lost.
    pub(super) fn sync_mirror(&mut self) {
        let Some(link) = self.client.as_mut() else { return };
        let (generation, listed, drafts) = {
            let view = lock(&link.session.view);
            if view.generation == link.seen {
                drop(view);
                self.sync_client_app();
                return;
            }
            link.online = view.servers.iter().map(|s| s.players.min(u32::MAX as u64) as usize).collect();
            let listed: Vec<(String, String, String, String, Option<Value>)> = view
                .servers
                .iter()
                .map(|s| {
                    let settings = view.settings.get(&s.id).map(|p| p["settings"].clone());
                    (s.id.clone(), s.name.clone(), s.map.clone(), s.state.clone(), settings)
                })
                .collect();
            (view.generation, listed, view.drafts.clone())
        };
        let states: Vec<State> = listed.iter().map(|(.., state, _)| state_named(state)).collect();
        {
            link.seen = generation;
            link.host_copy = listed
                .iter()
                .map(|(id, name, map, _, settings)| (id.clone(), server_from_host(id, name, map, settings.as_ref())))
                .collect();
            let mut shown: Vec<Server> = listed
                .iter()
                .map(|(id, ..)| with_drafts(link.host_copy[id].clone(), &drafts))
                .collect();
            let mut config = self.engine.config();
            let same = config.servers.len() == shown.len()
                && config
                    .servers
                    .iter()
                    .zip(&shown)
                    .all(|(old, new)| old.endpoint == new.endpoint && edits_between(old, new).is_empty() && old.name == new.name);
            if !same {
                // Live entries below may reset on reorder, so cached read timestamps are re-consumed once.
                link.consumed.clear();
                // Follow the server even while Home or Help covers its editor.
                let current = match self.view {
                    View::Server(i) => Some(i),
                    _ => self.current_server,
                };
                let open = current.and_then(|i| config.servers.get(i)).map(|s| s.endpoint.clone());
                // Logs and player names belong to a profile, never to the next occupant of its row.
                for (i, entry) in self.engine.live().iter_mut().enumerate() {
                    if config.servers.get(i).map(|s| &s.endpoint) != shown.get(i).map(|s| &s.endpoint) {
                        *entry = Default::default();
                    }
                }
                // Player history has its own read. A settings refresh is not a new history response.
                let histories: HashMap<_, _> = config.servers.iter().map(|s| (s.endpoint.as_str(), &s.history)).collect();
                for server in &mut shown {
                    if let Some(history) = histories.get(server.endpoint.as_str()) {
                        server.history = std::sync::Arc::clone(history);
                    }
                }
                config.servers = shown;
                if let Some(loaded_ep) = self.settings.loaded_endpoint.as_deref() {
                    self.settings.loaded_for = config.servers.iter().position(|s| s.endpoint == loaded_ep);
                }
                self.current_server = open.and_then(|id| config.servers.iter().position(|s| s.endpoint == id));
                if matches!(self.view, View::Server(_)) {
                    self.view = self.current_server.map_or(View::Home, View::Server);
                    self.editing = None;
                }
            }
        }
        // States change without a new generation only through the list, which bumps it; this keeps the
        // engine's list of live entries as long as its list of servers.
        let mut live = self.engine.live();
        live.resize_with(states.len(), Default::default);
        for (entry, state) in live.iter_mut().zip(states) {
            entry.state = state;
        }
        drop(live);
        // The host's app-wide settings, with this window's drafts on top: alert links, shared rate profiles and
        // messages for every server among them.
        self.sync_client_app();
    }

    /// After a page changed the copy: each changed setting becomes a draft for the host, and anything a host
    /// can't take from here goes back to the host's value.
    pub(super) fn note_client_edits(&mut self) {
        self.note_client_profile_edits();
        self.note_client_app_edits();
    }

    pub(super) fn note_client_profile_edits(&mut self) {
        let Some(link) = self.client.as_mut() else { return };
        let servers = self.engine.config().servers.clone();
        let host_name = link.host_name();
        let mut changed = false;
        let mut refused: BTreeSet<String> = BTreeSet::new();
        {
            let mut view = lock(&link.session.view);
            for server in &servers {
                let Some(host) = link.host_copy.get(&server.endpoint) else {
                    continue;
                };
                // Every field of the server, so a field typed back to the host's value drops its draft. A field the
                // host doesn't support, or keeps from this access key, keeps its stored value and is never sent.
                let mut wanted = edits_between(host, server);
                wanted.retain(|(group, field, value)| {
                    let kept = || {
                        let why = view.field_refusal(field, &host_name)?;
                        Some(format!("{} can't be changed from here. {why}", super::hosts::words(field)))
                    };
                    let why = remote_host::field_unsupported(field, &view.features)
                        .map(str::to_owned)
                        .or_else(kept);
                    let wanted = why.is_none();
                    // An edit already kept as a draft was said to be refused when it was made.
                    if view.draft(&server.endpoint, group, field).is_none_or(|draft| draft.value != *value) {
                        refused.extend(why);
                    }
                    wanted
                });
                // One the host won't take stays until the person discards it.
                let drafted: Vec<(String, String)> = view
                    .drafts
                    .iter()
                    .filter(|d| d.profile_id == server.endpoint && d.group != remote_host::INI_GROUP && !view.draft_refused(d))
                    .map(|d| (d.group.clone(), d.field.clone()))
                    .collect();
                for (group, field) in drafted {
                    if !wanted.iter().any(|(g, f, _)| *g == group && *f == field) {
                        view.drafts
                            .retain(|d| !(d.profile_id == server.endpoint && d.group == group && d.field == field));
                        changed = true;
                    }
                }
                for (group, field, value) in wanted {
                    let same = view.draft(&server.endpoint, &group, &field).is_some_and(|d| d.value == value);
                    if !same && !view.set_draft(&server.endpoint, &group, &field, value) {
                        // Nothing to compare it with yet: the copy goes back to what the host sent.
                        refused.insert(format!(
                            "{}'s settings are still being read from the host, so that change wasn't kept.",
                            server.name
                        ));
                    } else if !same {
                        changed = true;
                    }
                }
            }
            if changed || !refused.is_empty() {
                view.generation += 1;
            }
        }
        if changed {
            link.session.send(Command::PersistDrafts);
        }
        for why in refused {
            self.engine.toast_error(why);
        }
    }

    /// Why `act` can't be done now: None on this PC's own Hub.
    pub(super) fn client_refusal(&self, act: &Act) -> Option<String> {
        self.client.as_ref().and_then(|link| link.refusal(act.operation()))
    }

    /// Sends `act` for the server at `index` to the host. False on this PC's own Hub, where the caller does it
    /// itself; true when it was sent, or refused with a toast saying why.
    pub(super) fn client_act(&mut self, index: Option<usize>, act: Act) -> bool {
        let unlocked = matches!(&act, Act::Built(built) if self.changes_unlocked_mods(index, built));
        let Some(link) = self.client.as_mut() else { return false };
        let host = link.host_name();
        let (profile, server) = match index {
            Some(index) => match self.engine.config().servers.get(index) {
                Some(server) => (server.endpoint.clone(), server.name.clone()),
                None => return true,
            },
            None => (String::new(), String::new()),
        };
        if let Some(why) = link.refusal_for(act.operation(), &profile) {
            self.engine.toast_error(why);
            return true;
        }
        let label = act.label(&server, &host);
        if let Some((preview, execute)) = act.plan_paths(&profile) {
            link.previews += 1;
            let key = format!("plan:{}:{profile}:{}", act.operation(), link.previews);
            lock(&link.session.view).reads.remove(&key);
            link.session.send(Command::Preview {
                key: key.clone(),
                operation: act.operation(),
                path: preview,
                body: act.preview_body(),
            });
            link.plan = Some(PendingPlan {
                act,
                key,
                profile,
                label,
                execute,
                asked: Instant::now(),
            });
        } else {
            let mut call = act.call(&profile, label);
            if unlocked {
                call.body["force"] = json!(true);
            }
            link.session.send(Command::Call(call));
        }
        true
    }

    /// Whether `built` changes the mods of one server, and that one's settings are unlocked here while it runs.
    fn changes_unlocked_mods(&self, index: Option<usize>, built: &Built) -> bool {
        let changed = match built.operation {
            "modAdd" | "modRemove" | "modImport" => index.and_then(|index| self.endpoint_of(index)),
            "modCopy" => built.body["targetProfileId"].as_str().map(str::to_owned),
            "modUpdate" => match built.body["syncTargets"].as_array().map(Vec::as_slice) {
                Some([target]) => target.as_str().map(str::to_owned),
                _ => None,
            },
            _ => None,
        };
        changed.is_some_and(|id| self.open_while_running(&id))
    }

    /// Whether the server with this id runs and its settings aren't locked in this window: unlocked by its button,
    /// or the lock is off on this PC. Only then may a change pass the host's own lock.
    pub(super) fn open_while_running(&self, id: &str) -> bool {
        let index = self.engine.config().servers.iter().position(|s| s.endpoint == id);
        index.is_some_and(|index| self.server_running(index) && !self.settings_locked(index))
    }

    /// A profile can be listed before its settings arrive. Don't let a placeholder or
    /// an unsaved edit override the host's exclusion from group starts.
    pub(super) fn remote_group_starts(view: &remote_host::View) -> BTreeSet<String> {
        view.servers
            .iter()
            .filter(|s| {
                !view.waiting.contains_key(&s.id)
                    && view
                        .settings
                        .get(&s.id)
                        .is_some_and(|doc| doc["settings"]["schedule"]["skip_multi"] == false)
            })
            .map(|s| s.id.clone())
            .collect()
    }

    /// Starts each stopped server (of `cluster`, when given) with a request of its own. False on this PC's
    /// own Hub, which starts them one after another itself.
    pub(super) fn client_start_all(&mut self, cluster: Option<&str>) -> bool {
        let Some(link) = &self.client else { return false };
        let eligible = Self::remote_group_starts(&lock(&link.session.view));
        let stopped: Vec<usize> = {
            let config = self.engine.config();
            let live = self.engine.live();
            config
                .tab_order()
                .into_iter()
                .filter(|&index| {
                    let server = &config.servers[index];
                    live[index].state == State::Stopped
                        && !server.skip_multi
                        && eligible.contains(&server.endpoint)
                        && cluster.is_none_or(|c| server.cluster_id == c)
                })
                .collect()
        };
        for index in stopped {
            self.client_act(Some(index), Act::Start);
        }
        true
    }

    /// A server's right-click menu on a host's screens: only what the host can be asked to do.
    pub(super) fn client_server_menu(&mut self, ui: &mut Ui, index: usize) {
        let Some((name, keep, update, endpoint)) = self
            .engine
            .config()
            .servers
            .get(index)
            .map(|s| (s.name.clone(), s.auto_start, s.auto_update, s.endpoint.clone()))
        else {
            return;
        };
        let Some((state, unresponsive)) = self.engine.live().get(index).map(|l| (l.state, l.not_responding)) else {
            return;
        };
        let waiting = self
            .client
            .as_ref()
            .and_then(|link| crate::engine::lock(&link.session.view).waiting.get(&endpoint).cloned());
        let (label, colour, _) = home::server_status(state, waiting.as_ref(), unresponsive, false);
        menu_header(ui, &name, &label, colour);
        menu_line(ui);
        let item = |ui: &mut Ui, app: &mut Self, label: &str, act: Act| {
            let refusal = app.client_why_for(act.operation(), &endpoint);
            if menu_item_if(ui, refusal.is_none(), label, refusal.as_deref().unwrap_or_default()) {
                app.client_act(Some(index), act);
            }
        };
        // These open a question first, so they are greyed out here for what would refuse them after it.
        let ask = |ui: &mut Ui, app: &mut Self, label: &str, operation: &str, dialog: dialogs::Dialog| {
            let why = app.client_why_for(operation, &endpoint);
            if menu_item_if(ui, why.is_none(), label, why.as_deref().unwrap_or_default()) {
                app.dialog = Some(dialog);
            }
        };
        match state {
            State::Stopped if waiting.is_some() => {
                let why = self.client_why("cancelQueued");
                if menu_item_if(ui, why.is_none(), "Cancel queued work", why.as_deref().unwrap_or_default()) {
                    self.client_cancel_waiting(index);
                }
            }
            State::Stopped => {
                item(ui, self, "Start", Act::Start);
                item(ui, self, "Update", Act::Update { validate: false });
                item(ui, self, "Check files", Act::Update { validate: true });
            }
            State::Running => {
                ask(ui, self, "Restart...", "restart", dialogs::Dialog::stop(Some(index), true));
                ask(ui, self, "Stop...", "stop", dialogs::Dialog::stop(Some(index), false));
                item(ui, self, "Save world", Act::SaveWorld);
            }
            State::Stopping if menu_item(ui, "Cancel countdown") => self.client_cancel_countdown(index),
            State::Updating | State::Installing if menu_item(ui, "Cancel") => self.client_cancel_update(index),
            _ => {}
        }
        if matches!(state, State::Running | State::Starting | State::Stopping) {
            let why = self.client_why_for("kill", &endpoint);
            if menu_danger(ui, why.is_none(), "Force stop", why.as_deref().unwrap_or_default()) {
                self.dialog = Some(dialogs::Dialog::Kill(index));
            }
        }
        item(ui, self, "Back up now", Act::Backup);
        menu_line(ui);
        if menu_item(ui, "Open server") {
            self.open_server(index);
        }
        menu_line(ui);
        let (mut keep, mut update) = (keep, update);
        if menu_toggle(ui, "Keep running", &mut keep) {
            self.edit(index, |s| {
                s.auto_start = keep;
                true
            });
        }
        if menu_toggle(ui, "Auto update", &mut update) {
            self.edit(index, |s| {
                s.auto_update = update;
                true
            });
        }
        menu_line(ui);
        let why = (state != State::Stopped)
            .then(|| "Stop the server first".to_owned())
            .or_else(|| self.client_why_for("wipe", &endpoint));
        if menu_danger(ui, why.is_none(), "Wipe world...", why.as_deref().unwrap_or_default()) {
            self.dialog = Some(dialogs::Dialog::Wipe(index));
        }
    }

    /// A player's right-click menu on a host's screens: the host is asked to kick, ban or unban.
    pub(super) fn client_player_menu(&mut self, ui: &mut Ui, index: usize, id: &str, name: &str) {
        let (state, down, online) = self.engine.live().get(index).map_or((State::Stopped, false, false), |l| {
            (l.state, l.console_down, l.players.iter().any(|p| p.id.eq_ignore_ascii_case(id)))
        });
        menu_header(
            ui,
            name,
            if online { "Online" } else { "Offline" },
            if online { GOOD } else { MUTED },
        );
        menu_line(ui);
        let inv_why = if !crate::banlist::valid_id(id) {
            Some(crate::banlist::ID_HELP.to_owned())
        } else {
            self.client_why("survivorInvestigate")
        };
        if menu_item_if(
            ui,
            inv_why.is_none(),
            "Check and restore...",
            inv_why.as_deref().unwrap_or_default(),
        ) {
            let ep = self.engine.config().servers.get(index).map(|s| s.endpoint.clone());
            self.start_survivor_investigation(id, vec![name.to_string()], ep, None);
        }
        if menu_item(ui, "Copy player ID") {
            ui.ctx().copy_text(id.to_string());
        }
        if menu_item(ui, "Copy name") {
            ui.ctx().copy_text(name.to_string());
        }
        menu_line(ui);
        let kick = Act::Kick(id.to_owned());
        let why = super::players::live_player_refusal(state, down, online, id)
            .map(str::to_owned)
            .or_else(|| self.client_refusal(&kick));
        if menu_item_if(ui, why.is_none(), "Kick", why.as_deref().unwrap_or_default()) {
            self.client_act(Some(index), kick);
        }
        let ban_refusal = |act| {
            if crate::banlist::valid_id(id) {
                self.client_why("bansEdit").and_then(|_| self.client_refusal(&act))
            } else {
                Some(crate::banlist::ID_HELP.to_owned())
            }
        };
        let why = ban_refusal(Act::Ban(id.to_owned()));
        let unban_why = ban_refusal(Act::Unban(id.to_owned()));
        if menu_danger(ui, why.is_none(), "Ban...", why.as_deref().unwrap_or_default()) {
            self.dialog = Some(dialogs::Dialog::ConfirmBan {
                index,
                id: id.to_owned(),
                name: name.to_owned(),
            });
        }
        if menu_item_if(ui, unban_why.is_none(), "Unban...", unban_why.as_deref().unwrap_or_default()) {
            self.dialog = Some(dialogs::Dialog::ConfirmUnban {
                index,
                id: id.to_owned(),
                name: name.to_owned(),
            });
        }
    }

    /// Why a page isn't shown for this host, or None. Until a server's settings are in, its pages would show
    /// defaults as if they were the host's, so they wait.
    pub(super) fn client_page_refusal(&self, index: usize) -> Option<&'static str> {
        let link = self.client.as_ref()?;
        if let Some(why) = page_refusal(self.page) {
            return Some(why);
        }
        if self.page == Page::GameSettings && !lock(&link.session.view).has_operation("iniRead") {
            return Some("This host needs a newer Ark Server Hub for this. Open Game settings on that PC to edit its INI files.");
        }
        let id = self.engine.config().servers.get(index).map(|s| s.endpoint.clone())?;
        let view = lock(&link.session.view);
        if self.page == Page::GameSettings && view.access_refusal("iniRead", &id).is_some() {
            return Some("Its settings files show here once it isn't hidden.");
        }
        (!view.settings.contains_key(&id)).then_some("Reading this server's settings from the host.")
    }

    /// Asks for the reads the open page draws from, and puts their answers where this PC's pages look.
    pub(super) fn client_reads(&mut self) {
        if !matches!(self.page, Page::Overview | Page::Players | Page::Console) {
            return;
        }
        let View::Server(index) = self.view else { return };
        let Some(link) = self.client.as_mut() else { return };
        let Some(id) = self.engine.config().servers.get(index).map(|s| s.endpoint.clone()) else {
            return;
        };
        let players_key = format!("players:{id}");
        let log_key = format!("log:{id}");
        let profile = segment(&id);
        link.read_now_and_then(players_key.clone(), "players", format!("/api/host/1/profiles/{profile}/players"));
        if self.page == Page::Console {
            let lines = CONSOLE_LINES;
            link.read_now_and_then(
                log_key.clone(),
                "logs",
                format!("/api/host/1/profiles/{profile}/logs?maxLines={lines}"),
            );
        }
        let mut answers = Vec::new();
        let (players, log) = {
            let mut view = lock(&link.session.view);
            if self.page == Page::Console {
                for (profile, at, lines) in view.answers.drain(..) {
                    let at = at.format("%H:%M:%S");
                    let lines = lines
                        .iter()
                        .filter(|line| !line.is_empty())
                        .map(|line| shown_line(format!("[{at}] {line}")))
                        .collect();
                    answers.push(ConsoleAnswer {
                        profile,
                        after: None,
                        lines,
                    });
                }
            }
            let fresh = |key: &str| {
                let f = view.reads.get(key)?;
                if link.consumed.get(key).is_some_and(|at| *at == f.at) {
                    return None;
                }
                f.result.as_ref().ok().map(|body| (f.at, body.clone()))
            };
            (fresh(&players_key), if self.page == Page::Console { fresh(&log_key) } else { None })
        };
        if let Some((at, _)) = &players {
            link.consumed.insert(players_key, *at);
        }
        if let Some((at, _)) = &log {
            link.consumed.insert(log_key, *at);
        }
        if players.is_none() && log.is_none() && answers.is_empty() {
            return;
        }
        let mut live = self.engine.live();
        let Some(entry) = live.get_mut(index) else { return };
        if log.is_none() && answers.iter().any(|answer| answer.profile == id) {
            // Shown at once below what is there, without waiting for the next read, which may fail.
            let shown = entry.log.iter().cloned().collect();
            entry.show_host_log(with_answers(shown, &mut answers, &id));
        }
        link.answers.append(&mut answers);
        drop_old_answers(&mut link.answers);
        if let Some((_, players)) = players {
            let listed: Vec<crate::logwatch::Player> = players["players"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .map(|p| crate::logwatch::Player {
                    name: p["name"].as_str().unwrap_or_default().to_owned(),
                    id: p["id"].as_str().unwrap_or_default().to_owned(),
                    profile: p["profile"].as_str().unwrap_or_default().to_owned(),
                })
                .collect();
            if entry.players != listed {
                entry.players = listed;
            }
        }
        if let Some((_, log)) = log {
            let lines = log["lines"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .filter_map(Value::as_str)
                .map(|line| shown_line(line.to_owned()))
                .collect();
            entry.show_host_log(with_answers(lines, &mut link.answers, &id));
        }
    }

    /// The host's state, its drafts and the last outcomes, above every page of a host's screens. In a scope of its
    /// own: a banner or draft card that comes and goes must not move the ids of the page's widgets below, or the
    /// field being typed in loses focus when its first change puts the "Not saved yet" card up.
    pub(super) fn client_strip(&mut self, ui: &mut Ui, index: Option<usize>) {
        ui.push_id("host-strip", |ui| self.client_strip_inner(ui, index));
    }

    /// Locks what was unlocked on this host's screens, as they are left or the host is lost: its servers can have been
    /// restarted by the time they are back, and nothing saved meanwhile may pass its lock.
    pub(super) fn end_unlock(&mut self) {
        self.unlocked = None;
        if let Some(link) = &self.client {
            lock(&link.session.view).unlocked = None;
        }
    }

    fn client_strip_inner(&mut self, ui: &mut Ui, index: Option<usize>) {
        let Some(link) = self.client.as_ref() else { return };
        // One late answer isn't a lost host.
        let lost = !matches!(lock(&link.session.view).machine.conn, Conn::Live | Conn::Stale { .. });
        if lost {
            self.end_unlock();
        }
        let Some(link) = self.client.as_ref() else { return };
        let host = link.host_name();
        let address = link.session.host.address();
        let profile = index.and_then(|i| self.engine.config().servers.get(i).map(|s| (s.endpoint.clone(), s.name.clone())));
        let stopped = index.is_some_and(|i| self.engine.state_of(i) == Some(State::Stopped));
        let now = Instant::now();
        let mut send = Vec::new();
        let mut edited = false;
        let mut open_hosts = false;
        let open = profile
            .as_ref()
            .map(|(id, _)| id.clone())
            .filter(|id| !lost && self.open_while_running(id));
        let mut unlock = None;
        {
            let mut view = lock(&link.session.view);
            view.unlocked.clone_from(&open);
            let conn = view.machine.conn.clone();
            let last_ok = view.machine.last_ok;
            if !conn.is_live() {
                // The ages and the next try count down.
                ui.ctx().request_repaint_after(no_faster(Duration::from_secs(1)));
            }
            ui.horizontal_wrapped(|ui| {
                let colour = match conn {
                    Conn::Live => GOOD,
                    Conn::NeedsTrust { .. } => WARN,
                    _ if conn.ended() => BAD,
                    _ => WARN,
                };
                pill(ui, &conn.words(now), colour);
                let mut about = if view.app_version.is_empty() {
                    format!("{host} at {address}")
                } else {
                    format!(
                        "{host}, {} host at {address}, version {}",
                        super::hosts::os_name(&view.os),
                        view.app_version
                    )
                };
                if let Some(age) = conn.values_age(now, last_ok) {
                    about = format!("{about}, {age}");
                }
                ui.label(RichText::new(about).color(MUTED));
            });
            if let Conn::NeedsTrust { fingerprint } = &conn {
                banner(
                    ui,
                    WARN,
                    &format!("Compare this connection fingerprint with the one on {host}."),
                    None,
                );
                ui.label(super::hosts::fingerprint_text(fingerprint));
                ui.label("On Windows it is in App settings, Web page, under Connect another Hub.");
                ui.label("On Linux, run: ark-server-hubctl identity");
                ui.label("If it differs, don't connect. Check the address, then the network.");
                if ui.add(styled("It matches, connect", Look::Primary)).clicked() {
                    send.push(Command::Trust(fingerprint.clone()));
                }
            }
            let notice = conn_notice(&conn, &host, &address, link.session.host.is_this_pc(), last_ok.is_some());
            if let Some((colour, text, remedy)) = notice {
                let label = remedy.as_ref().map(|remedy| match remedy {
                    Remedy::Retry(label) => *label,
                    Remedy::OpenHosts => "Open Hosts",
                });
                if banner(ui, colour, &text, label) {
                    match remedy {
                        Some(Remedy::OpenHosts) => open_hosts = true,
                        _ => send.push(Command::Retry),
                    }
                }
            }
            if view.draft_write_failed
                && banner(
                    ui,
                    WARN,
                    "This PC couldn't save the local draft file. Your edits are still in this window. Check the app log for details.",
                    Some("Retry save on this PC"),
                )
            {
                send.push(Command::PersistDrafts);
            }
            if !view.earlier_drafts.is_empty() {
                let view = &mut *view;
                view.earlier_drafts
                    .retain(|(p, g, f)| view.drafts.iter().any(|d| &d.profile_id == p && &d.group == g && &d.field == f));
            }
            if !view.earlier_drafts.is_empty() {
                let count = view.earlier_drafts.len();
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "This PC kept {} from your last session on {host}.",
                            plural(count, "unsaved edit")
                        ))
                        .color(WARN),
                    );
                    if ui.button("Keep them").clicked() {
                        view.earlier_drafts.clear();
                    }
                    if ui.button("Discard them").clicked() {
                        view.discard_earlier_drafts();
                        edited = true;
                        send.push(Command::PersistDrafts);
                    }
                });
            }
            if let Some((id, name)) = &profile {
                let hidden = view.server_refusal(id, false).is_some();
                if hidden {
                    banner(ui, WARN, HIDDEN_HERE, None);
                } else if view.server_refusal(id, true).is_some() {
                    banner(ui, WARN, WATCHED_HERE, None);
                }
                if !hidden && matches!(self.page, Page::Overview | Page::Players | Page::Console) {
                    if let Some(read) = view.reads.get(&format!("players:{id}")) {
                        match &read.result {
                            Err(why) => {
                                banner(
                                    ui,
                                    WARN,
                                    &format!("Couldn't refresh online players. {} The list may be out of date.", sentence(why)),
                                    None,
                                );
                            }
                            // Nobody is on a stopped server, however old the host's list is.
                            Ok(body) if body["partial"] == true && !stopped => {
                                banner(
                                    ui,
                                    WARN,
                                    "The host reports an incomplete player list. More players may be online.",
                                    None,
                                );
                            }
                            _ => {}
                        }
                    }
                }
                if self.page == Page::Console {
                    if let Some(Err(why)) = view.reads.get(&format!("log:{id}")).map(|read| &read.result) {
                        banner(
                            ui,
                            WARN,
                            &format!(
                                "Couldn't refresh the console log. {} Lines shown may be out of date.",
                                sentence(why)
                            ),
                            None,
                        );
                    }
                }
                if let Some(why) = view.profile_load_errors.get(id) {
                    let hint = if view.settings.contains_key(id) {
                        "Showing the last copy."
                    } else {
                        "Waiting for settings."
                    };
                    banner(ui, WARN, &format!("Couldn't refresh {name}. {} {hint}", sentence(why)), None);
                }
                edited |= drafts_card(ui, &mut view, id, name, &host, conn.reason(now, last_ok).as_deref(), &mut send);
                if view.unlocked != open {
                    unlock.clone_from(&view.unlocked);
                }
                for command in visible_outcomes(&view, id, 3) {
                    outcome_line(ui, command, conn.reason(now, last_ok).as_deref(), &mut send);
                }
            } else {
                for command in visible_outcomes(&view, "", 3) {
                    outcome_line(ui, command, conn.reason(now, last_ok).as_deref(), &mut send);
                }
            }
        }
        for command in send {
            link.session.send(command);
        }
        if unlock.is_some() {
            self.unlocked = unlock;
        }
        if let Some(link) = self.client.as_mut() {
            link.open_hosts |= open_hosts;
        }
        if edited {
            // A draft taken back or replaced by the host's value shows at once.
            if let Some(link) = self.client.as_mut() {
                link.seen = u64::MAX;
            }
            self.sync_mirror();
        }
        ui.add_space(6.0);
    }

    /// Tells new outcomes of this host's commands as toasts, once each, so an action on any page is answered.
    pub(super) fn client_toasts(&mut self) {
        let Some(link) = self.client.as_mut() else { return };
        let fresh: Vec<_> = {
            let view = lock(&link.session.view);
            view.commands
                .iter()
                .filter_map(|c| {
                    let settled = c.outcome != Outcome::Unknown;
                    // How an accepted job ended is told as well as that it was accepted.
                    let told = format!("{}{}", c.request_id, if c.ended.is_some() { " ended" } else { "" });
                    if c.outcome == Outcome::Sending || link.told.get(&told) == Some(&settled) {
                        return None;
                    }
                    let (text, tone) = outcome_words(c);
                    Some((told, settled, format!("{}: {text}", c.label), tone))
                })
                .collect()
        };
        for (id, settled, text, tone) in fresh {
            if !id.is_empty() {
                link.told.insert(id, settled);
            }
            self.engine.toast_only_with(tone, text);
        }
    }

    /// The question of a two-request operation: the host's preview, then a button that names the host.
    pub(super) fn client_plan(&mut self, ctx: &egui::Context) {
        let Some(link) = self.client.as_mut() else { return };
        let Some(plan) = link.plan.as_ref() else { return };
        let host = link.host_name();
        let fetched = lock(&link.session.view).reads.get(&plan.key).cloned();
        let mut close = false;
        let mut execute = None;
        let mut ask_again = None;
        let label = plan.label.clone();
        let shown = modal(ctx, "host-plan", |ui| {
            ui.set_width((ctx.content_rect().width() - 72.0).clamp(280.0, 520.0));
            close |= closable_title(ui, &label);
            match &fetched {
                None if plan.asked.elapsed() < PLAN_WAIT => {
                    busy_line(ui, format!("Asking {host} what this would do"));
                    ui.ctx().request_repaint_after(no_faster(Duration::from_millis(250)));
                }
                None => {
                    ui.label(RichText::new(format!("{host} didn't say what this would do, so nothing was done.")).color(BAD));
                }
                Some(fetched) => match &fetched.result {
                    Err(why) => {
                        ui.label(RichText::new(format!("{host} refused it, so nothing was done: {why}")).color(BAD));
                    }
                    Ok(body) => {
                        let plan_doc = &body["plan"];
                        let lines = match plan.review() {
                            Some(review) => {
                                let view = lock(&link.session.view);
                                review
                                    .lines(&view, &plan.profile, &plan.act.preview_body(), body)
                                    .unwrap_or_default()
                            }
                            None => plan_lines(&plan_doc["targets"]),
                        };
                        if lines.is_empty() {
                            ui.label(RichText::new(format!("{host} didn't say what this would change, so it isn't offered.")).color(BAD));
                            close |= ui.add(styled("Close", Look::Plain)).clicked();
                            return;
                        }
                        egui::ScrollArea::vertical()
                            .max_height((ctx.content_rect().height() - 290.0).max(100.0))
                            .show(ui, |ui| {
                                for line in &lines {
                                    ui.label(both_ways(ui, RichText::new(line)));
                                }
                                let mut folded = plan
                                    .review()
                                    .map_or_else(Vec::new, |review| review.details(&plan.profile, &plan.act.preview_body()));
                                for warning in plan_doc["warnings"].as_array().map(Vec::as_slice).unwrap_or_default() {
                                    let text = warning.as_str().or_else(|| warning["message"].as_str()).unwrap_or_default();
                                    if plan.review().is_some() && survivor::Review::told(text) {
                                        folded.push(text.to_owned());
                                    } else {
                                        ui.label(RichText::new(text).color(WARN));
                                    }
                                }
                                if !folded.is_empty() {
                                    egui::CollapsingHeader::new("Details").id_salt(&plan.key).show(ui, |ui| {
                                        for line in &folded {
                                            ui.label(RichText::new(line).size(scale::SMALL).color(MUTED));
                                        }
                                    });
                                }
                            });
                        if let (Act::UpdateAll { cluster, .. }, Some(mut on)) = (&plan.act, plan_doc["targets"]["oneFirst"].as_bool()) {
                            if super::dialogs::one_first_tick(ui, &mut on) {
                                ask_again = Some(Act::UpdateAll {
                                    cluster: cluster.clone(),
                                    at_once: !on,
                                });
                            }
                        }
                        ui.label(RichText::new(format!("Jobs {host} accepts carry on there whatever this window does.")).color(MUTED));
                        if let Some(id) = plan_doc["id"].as_str() {
                            let verb = format!("{} on {host}", plan.act_verb());
                            let buttons = button_row(ui, &[("Cancel", Look::Plain), (verb.as_str(), Look::Danger)]);
                            close |= buttons[0].clicked();
                            if buttons[1].clicked() {
                                execute = Some(id.to_owned());
                            }
                            return;
                        }
                    }
                },
            }
            close |= ui.add(styled("Close", Look::Plain)).clicked();
        });
        if let Some(plan_id) = execute {
            let plan = link.plan.take().expect("shown above");
            lock(&link.session.view).reads.remove(&plan.key);
            if let Some(review) = plan.review() {
                if link.recovery.is_some()
                    || link.refusal("survivorRecovery").is_some()
                    || link.refusal("backupRestore").is_some()
                    || link.refusal("jobs").is_some()
                {
                    self.engine
                        .toast_error("The player was not restored. The host can't do it now, or an earlier restore is still going on. Check the server before trying again.");
                    return;
                }
                link.recovery = Some(survivor::Watch::new(review.clone(), plan_id.clone(), plan.profile.clone()));
            }
            link.session.send(Command::Call(Call {
                profile: (!plan.profile.is_empty()).then_some(plan.profile),
                label: plan.label,
                operation: plan.act.operation(),
                path: plan.execute,
                body: json!({"planId": plan_id}),
            }));
        } else if ask_again.is_some() || close || shown.should_close() {
            if let Some(plan) = link.plan.take() {
                lock(&link.session.view).reads.remove(&plan.key);
            }
            // The host's plan holds the choice, so another one is a new plan.
            if let Some(act) = ask_again {
                self.client_act(None, act);
            }
        }
    }

    /// What closing would leave behind on this host, in lines naming its servers.
    pub(super) fn client_close_blockers(&self) -> Vec<String> {
        let Some(link) = self.client.as_ref() else { return Vec::new() };
        let mut lines = lock(&link.session.view).close_blockers();
        if self.web_drafts.pending() {
            lines.push("Unsaved Web page input. Finish editing the password or port before closing.".into());
        }
        // Rows typed on the Game data tab are only drafts once saved there, so they are named on their own.
        if self.settings.drafts_unsaved() {
            let config = self.engine.config();
            let server = self
                .settings
                .loaded_endpoint
                .as_deref()
                .and_then(|ep| config.servers.iter().find(|s| s.endpoint == ep))
                .or_else(|| self.settings.loaded_for.and_then(|index| config.servers.get(index)))
                .map(|s| s.name.clone())
                .unwrap_or_default();
            lines.push(format!(
                "Unsaved rows on the Game data or Raw files tab of {server}. Save them there first, or they are lost."
            ));
        }
        lines
    }

    /// Everything a host's screens draw below the title bar, each frame.
    pub(super) fn draw_client(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        // Every id of this host's screens carries its salt, so another host's screens keep their own state.
        let salt = self.client.as_ref().map(ClientLink::salt);
        set_screen_salt(salt);
        ui.push_id(salt, |ui| self.draw_client_screens(ui, ctx));
        set_screen_salt(None);
    }

    fn draw_client_screens(&mut self, ui: &mut Ui, ctx: &egui::Context) {
        set_host_paths(ctx, self.client.as_ref().map(ClientLink::host_name));
        self.sync_mirror();
        self.settle_web_tab();
        self.client_reads();
        self.popup_open = egui::Popup::is_any_open(ctx);
        self.refresh_home_facts(ctx);
        redraw::showing(self.on_screen());
        name_edits::begin_frame(&mut self.name_edits);
        self.draw_this_pc(ui, ctx);
        self.offsite.finish_frame();
        self.finish_name_edits(Some(ctx), false);
        self.client_dialog(ctx);
        self.client_ask(ctx);
        self.client_plan(ctx);
        self.client_admin_frame(ctx);
        self.client_toasts();
        self.poll_survivor_restore(ctx);
        self.typing = ctx.text_edit_focused();
    }
}

impl PendingPlan {
    fn review(&self) -> Option<&survivor::Review> {
        match &self.act {
            Act::Built(built) => built.survivor.as_deref(),
            _ => None,
        }
    }

    fn act_verb(&self) -> &'static str {
        match &self.act {
            Act::Kill => "Force stop",
            Act::Wipe => "Wipe",
            Act::Built(built) => built.verb,
            Act::StopAll { .. } => "Stop all",
            Act::RestartAll { .. } => "Restart all",
            Act::UpdateAll { .. } => "Update all",
            _ => "Go ahead",
        }
    }
}

/// What a host said, ended so that another sentence can follow it. Most of its answers have no full stop.
fn sentence(why: &str) -> String {
    let why = why.trim_end();
    if why.ends_with(['.', '!', '?']) {
        why.to_owned()
    } else {
        format!("{why}.")
    }
}

/// `deleteFiles` as "Delete files".
fn camel_words(key: &str) -> String {
    let mut text = String::new();
    for c in key.chars() {
        if c.is_ascii_uppercase() && !text.is_empty() {
            text.push(' ');
        }
        text.push(c.to_ascii_lowercase());
    }
    super::hosts::words(&text)
}

/// A time the host sent, as this PC writes its own.
pub(super) fn local_time(value: &Value) -> Option<String> {
    player_ops::parse_utc_to_local(value).map(|at| when_text(Some(at)))
}

/// What a host's preview says it would act on, one line each: the servers it names with their players, and
/// for a wipe or restore the files and backups it lists.
pub(super) fn plan_lines(targets: &Value) -> Vec<String> {
    let server = |target: &Value| {
        let name = target["name"].as_str().or_else(|| target["profileName"].as_str())?;
        let players = target["playersOnline"]
            .as_u64()
            .map(|n| format!(", {} online", plural(n as usize, "player")))
            .unwrap_or_default();
        let state = target["state"].as_str().map(|s| format!(", {s}")).unwrap_or_default();
        Some(format!("{name}{state}{players}"))
    };
    match targets {
        Value::Array(list) => list.iter().filter_map(server).collect(),
        Value::Object(fields) if fields.get("targets").is_some_and(Value::is_array) => {
            let mut lines = plan_lines(&fields["targets"]);
            if let Some(skipped) = fields.get("skipped").and_then(Value::as_array).filter(|s| !s.is_empty()) {
                lines.push(format!("Left as they are: {}", plural(skipped.len(), "server")));
            }
            lines
        }
        Value::Object(fields) => match server(targets) {
            Some(line) => vec![line],
            None => fields
                .iter()
                .filter_map(|(key, value)| {
                    let shown = match value {
                        Value::Array(items) => plural(items.len(), "item"),
                        Value::String(text) => local_time(value).unwrap_or_else(|| text.clone()),
                        Value::Number(n) => n.to_string(),
                        Value::Bool(b) => {
                            if *b {
                                "yes".into()
                            } else {
                                "no".into()
                            }
                        }
                        _ => return None,
                    };
                    Some(format!("{}: {shown}", camel_words(key)))
                })
                .collect(),
        },
        _ => Vec::new(),
    }
}

/// Keep Check outcome reachable even after newer commands push it out of the recent list. The host's own page, with
/// no `profile`, also has the removals, whose servers have no page any more.
fn visible_outcomes<'a>(
    view: &'a remote_host::View,
    profile: &'a str,
    recent: usize,
) -> impl Iterator<Item = &'a remote_host::CommandRecord> {
    let mut worked = Vec::new();
    view.commands
        .iter()
        .rev()
        .filter(move |c| c.profile == profile || (profile.is_empty() && c.operation() == "profileRemove"))
        .enumerate()
        .filter_map(move |(i, c)| {
            let open = c.followed_job().is_some() || matches!(c.outcome, Outcome::Sending | Outcome::Unknown);
            // One that went well was told as it did, and the page shows its effect. What failed stays to be read, until the
            // same thing worked.
            let failed = matches!(c.ended, Some(Err(_))) || matches!(c.outcome, Outcome::Failed(_));
            let same = (c.operation(), c.profile.as_str());
            if c.ended == Some(Ok(())) {
                worked.push(same);
            }
            (open || (i < recent && failed && !worked.contains(&same))).then_some(c)
        })
}

fn outcome_words(command: &remote_host::CommandRecord) -> (String, crate::notices::Tone) {
    use crate::notices::Tone;
    match &command.ended {
        Some(Ok(())) => return ("Done.".into(), Tone::Good),
        Some(Err(why)) => return (why.clone(), Tone::Bad),
        None => {}
    }
    match &command.outcome {
        Outcome::Sending => ("Sending".into(), Tone::Info),
        Outcome::Accepted { .. } if command.followed_job().is_some() => ("Working on it. How it ended will show here.".into(), Tone::Good),
        Outcome::Accepted { .. } => (command.said.clone().unwrap_or_else(|| "Accepted by the host.".into()), Tone::Good),
        Outcome::Failed(why) => (format!("Not done: {why}"), Tone::Bad),
        // An older host answers only when the wipe is over, which can be long after this PC stopped waiting.
        Outcome::Unknown if command.operation() == "wipe" => (
            "The host didn't answer. The wipe may still be going on, so look at the server before trying again.".into(),
            Tone::Bad,
        ),
        Outcome::Unknown => (
            "The host didn't answer, so it isn't known whether this was done. It was not sent again.".into(),
            Tone::Bad,
        ),
    }
}

fn outcome_line(ui: &mut Ui, command: &remote_host::CommandRecord, reason: Option<&str>, send: &mut Vec<Command>) {
    ui.horizontal_wrapped(|ui| {
        let (text, tone) = outcome_words(command);
        let colour = match tone {
            crate::notices::Tone::Good => GOOD,
            crate::notices::Tone::Bad => BAD,
            crate::notices::Tone::Info => MUTED,
        };
        ui.label(&command.label);
        ui.label(RichText::new(text).color(colour));
        if command.outcome == Outcome::Unknown && !command.request_id.is_empty() {
            let pressed = explained(ui.add_enabled(reason.is_none(), styled("Check outcome", Look::Plain)), reason)
                .on_hover_text("Asks the host whether this was done. If the host never got it, it does it now.")
                .clicked();
            if pressed {
                send.push(Command::CheckOutcome(command.request_id.clone()));
            }
        }
    });
}

/// Saving, saved or not saved for one server's drafts, with both values of each conflict. True when a draft
/// was dropped or replaced, so the screens show the host's value again.
fn drafts_card(
    ui: &mut Ui,
    view: &mut remote_host::View,
    id: &str,
    server: &str,
    host: &str,
    reason: Option<&str>,
    send: &mut Vec<Command>,
) -> bool {
    let drafts = view.drafts.iter().filter(|d| d.profile_id == id).count();
    let files: Vec<String> = view
        .drafts
        .iter()
        .filter(|d| d.profile_id == id && d.group == remote_host::INI_GROUP)
        .map(|d| d.field.clone())
        .collect();
    let conflicts: Vec<remote_host::Draft> = view
        .drafts
        .iter()
        .filter(|d| d.profile_id == id && d.conflict.is_some())
        .cloned()
        .collect();
    let refused: Vec<String> = view.refused_drafts(id).map(|d| super::hosts::words(&d.field)).collect();
    let save = view.saves.get(id).cloned();
    if drafts == 0 && !matches!(save, Some(SaveState::Saving | SaveState::NotSaved(_))) {
        if save == Some(SaveState::Saved) {
            ui.label(RichText::new(format!("Saved on {host}.")).color(GOOD));
        }
        return false;
    }
    let mut changed = false;
    card(ui, |ui| {
        let (state, colour) = match &save {
            Some(SaveState::Saving) => (format!("Saving to {host}"), MUTED),
            Some(SaveState::NotSaved(why)) => (format!("Not saved: {why}"), BAD),
            _ => {
                let settings = drafts - files.len();
                let what = match (settings, files.is_empty()) {
                    (0, _) => files.join(" and "),
                    (_, true) => plural(settings, "changed setting"),
                    (_, false) => format!("{} and {}", plural(settings, "changed setting"), files.join(" and ")),
                };
                (format!("Not saved yet: {what} to {server} on {host}"), WARN)
            }
        };
        ui.label(RichText::new(state).color(colour));
        for draft in &conflicts {
            let theirs = draft.conflict.as_ref().expect("filtered above");
            if draft.group == remote_host::INI_GROUP {
                changed |= pages::ini_conflict(ui, view, id, draft, theirs, host, send);
                continue;
            }
            let secret = draft.group == "passwords" || (id == remote_host::APP_SETTINGS && draft.field == "hooks");
            let conflict_text = if secret {
                format!(
                    "{} was changed on {host} by {} since you began. Keep mine replaces the host's value; Use theirs keeps it.",
                    super::hosts::words(&draft.field),
                    theirs.by
                )
            } else {
                format!(
                    "{} was changed on {host} by {} since you began. Theirs: {}. Yours: {}.",
                    super::hosts::words(&draft.field),
                    theirs.by,
                    super::hosts::shown_value(&theirs.value),
                    super::hosts::shown_value(&draft.value)
                )
            };
            ui.label(RichText::new(conflict_text).color(BAD));
            ui.horizontal(|ui| {
                if ui.add(styled("Keep mine", Look::Plain)).clicked() {
                    view.keep_mine(id, &draft.field);
                    send.push(Command::PersistDrafts);
                }
                if ui.add(styled("Use theirs", Look::Plain)).clicked() {
                    view.use_theirs(id, &draft.field);
                    view.saves.remove(id);
                    send.push(Command::PersistDrafts);
                    send.push(Command::Load(id.to_owned()));
                    changed = true;
                }
            });
        }
        if !refused.is_empty() {
            let left_out = format!("{} can't be saved from here. Do this on {host} itself.", refused.join(", "));
            ui.label(RichText::new(left_out).color(WARN));
        }
        ui.horizontal(|ui| {
            let settings_count = drafts - files.len();
            let why = reason.map(str::to_owned).or_else(|| {
                let operation = if id == remote_host::APP_SETTINGS {
                    Some("appSettingsEdit")
                } else {
                    (settings_count > 0).then_some("profileEdit")
                };
                let operations = operation.into_iter().chain((!files.is_empty()).then_some("iniEdit"));
                if let Some(why) = operations.into_iter().find_map(|operation| view.operation_refusal(operation, host)) {
                    return Some(why);
                }
                // The other settings still save on a server that only keeps its files to itself.
                if let Some(why) = view.access_refusal("iniEdit", id).filter(|_| settings_count == 0 && drafts > 0) {
                    return Some(why.into());
                }
                if drafts > 0 && refused.len() == drafts {
                    return Some(format!("Do this on {host} itself."));
                }
                if save == Some(SaveState::Saving) {
                    Some(format!("Already saving to {host}."))
                } else if !conflicts.is_empty() {
                    Some("Choose Keep mine or Use theirs for each marked setting first.".into())
                } else {
                    (drafts == 0).then(|| "Nothing has changed.".into())
                }
            });
            let locked = matches!(&save, Some(SaveState::NotSaved(why)) if why == remote_host::LOCKED_THERE);
            let label = if locked {
                "Unlock and save".to_owned()
            } else {
                format!("Save to {host}")
            };
            if explained(ui.add_enabled(why.is_none(), styled(&label, Look::Primary)), why.as_deref()).clicked() {
                if locked {
                    view.unlocked = Some(id.to_owned());
                }
                send.push(view.save_command(id, None));
            }
            if ui.add_enabled(drafts > 0, styled("Discard changes", Look::Plain)).clicked() {
                view.drafts.retain(|d| d.profile_id != id);
                view.saves.remove(id);
                view.generation += 1;
                send.push(Command::PersistDrafts);
                changed = true;
            }
        });
    });
    changed
}

/// Greys a control out with the reason as its tooltip and as what a screen reader says about it.
pub(super) fn explained(response: egui::Response, reason: Option<&str>) -> egui::Response {
    let Some(reason) = reason else { return response };
    response
        .ctx
        .accesskit_node_builder(response.id, |node| node.set_description(reason.to_owned()));
    response.on_disabled_hover_text(reason)
}

/// The dialogs a host's screens can answer. Any other is replaced by a notice saying it isn't supported, so a
/// question this PC's screens would answer by touching this PC's files never opens for a host.
impl App {
    fn client_dialog(&mut self, ctx: &egui::Context) {
        use dialogs::Dialog;
        let Some(dialog) = self.dialog.take() else { return };
        let host = self.client.as_ref().map(ClientLink::host_name).unwrap_or_default();
        // The server the question was first asked about, by id, so a reordered list never renames it.
        let about = self.client.as_ref().and_then(|link| link.question_about.clone());
        let name = |app: &Self, index: usize| {
            let config = app.engine.config();
            about
                .as_ref()
                .and_then(|id| config.servers.iter().find(|s| &s.endpoint == id))
                .or_else(|| config.servers.get(index))
                .map(|s| s.name.clone())
                .unwrap_or_default()
        };
        let (title, lines, act, index): (String, Vec<String>, Option<Act>, Option<usize>) = match &dialog {
            Dialog::Notice(text) => (host.clone(), vec![text.clone()], None, None),
            Dialog::UnsavedRaw { endpoint, destination } => {
                let answer = modal(ctx, "host-question", |ui| {
                    ui.set_width((ctx.content_rect().width() - 72.0).clamp(280.0, 460.0));
                    let close = closable_title(ui, "Discard your unsaved edits?");
                    ui.label("The Raw files or Game data tab has changes that haven't been saved.");
                    let buttons = button_row(ui, &[("Keep editing", Look::Plain), ("Discard them", Look::Danger)]);
                    if buttons[1].clicked() {
                        Some(true)
                    } else {
                        (close || buttons[0].clicked()).then_some(false)
                    }
                });
                match answer.inner {
                    Some(true) => {
                        self.forget_question();
                        self.discard_and_switch(endpoint, *destination);
                    }
                    Some(false) => self.forget_question(),
                    None if answer.should_close() => self.forget_question(),
                    None => self.dialog = Some(dialog),
                }
                return;
            }
            Dialog::Stop(plan) if plan.edit_only => (
                format!("Stop options on {host}"),
                vec![if self.client_app_settings_refused().is_some() {
                    format!("On {host}, open App settings, choose General and find Stopping servers under Advanced. The countdown settings are changed there.")
                } else {
                    format!("Open App settings, choose General and find Stopping servers under Advanced. Change the countdown settings there, then save them to {host}.")
                }],
                None,
                None,
            ),
            Dialog::Stop(plan) => {
                let minutes = self.client_minutes;
                let cluster = plan.cluster.clone();
                let act = match (plan.target, plan.restart) {
                    (Some(_), true) => Act::Restart { minutes },
                    (Some(_), false) => Act::Stop { minutes },
                    (None, true) => Act::RestartAll { minutes, cluster },
                    (None, false) => Act::StopAll { minutes, cluster },
                };
                let what = match (plan.target, &plan.cluster) {
                    (Some(i), _) => name(self, i),
                    (None, Some(cluster)) => format!("cluster {cluster}"),
                    (None, None) => "every server".to_string(),
                };
                let verb = if plan.restart { "Restart" } else { "Stop" };
                (format!("{verb} {what} on {host}?"), Vec::new(), Some(act), plan.target)
            }
            Dialog::Kill(index) => (
                format!("Force stop {} on {host}?", name(self, *index)),
                vec!["Players lose what wasn't saved.".into()],
                Some(Act::Kill),
                Some(*index),
            ),
            Dialog::Wipe(index) => (
                format!("Wipe {} on {host}?", name(self, *index)),
                vec!["A full backup is made first, then the world and all player data are deleted. You can bring it back from the Backups page. If the backup fails, nothing is deleted.".into()],
                Some(Act::Wipe),
                Some(*index),
            ),
            Dialog::ConfirmDinoWipe { index, endpoint } => {
                let target = self
                    .engine
                    .config()
                    .servers
                    .iter()
                    .position(|s| s.endpoint == *endpoint)
                    .unwrap_or(*index);
                (
                    format!("Destroy all wild dinos on {} on {host}?", name(self, target)),
                    vec!["Every wild dino on the map is removed and new ones spawn. Tamed creatures are not affected.".into()],
                    Some(Act::Rcon("DestroyWildDinos".into())),
                    Some(target),
                )
            }
            Dialog::Bulk {
                kind: home::Bulk::Restart,
                cluster,
            } => {
                let what = cluster.as_ref().map_or_else(
                    || "every running server".to_string(),
                    |c| format!("the running servers of cluster {c}"),
                );
                let act = Act::RestartAll {
                    minutes: self.client_minutes,
                    cluster: cluster.clone(),
                };
                (format!("Restart {what} on {host}?"), Vec::new(), Some(act), None)
            }
            Dialog::Bulk {
                kind: home::Bulk::UpdateRestart,
                cluster,
            }
            | Dialog::UpdateAll { cluster, .. } => {
                let what = cluster
                    .as_ref()
                    .map_or_else(|| "every server".to_string(), |c| format!("cluster {c}"));
                (
                    format!("Update {what} on {host}?"),
                    Vec::new(),
                    Some(Act::UpdateAll {
                        cluster: cluster.clone(),
                        at_once: false,
                    }),
                    None,
                )
            }
            Dialog::SwitchAll { .. }
            | Dialog::KillAll
            | Dialog::KillCluster(_)
            | Dialog::Bulk {
                kind: home::Bulk::UpdateStopped,
                ..
            } => {
                if !self.client_home_dialog(ctx, &dialog) {
                    self.dialog = Some(dialog);
                }
                return;
            }
            _ if pages::answers(&dialog) => {
                self.dialog = Some(dialog);
                self.client_page_dialog(ctx);
                return;
            }
            _ => (
                "Unavailable on this host".into(),
                vec![format!("Do this on {host} itself.")],
                None,
                None,
            ),
        };
        // Taken when the question first shows, so a confirm acts on the server it named.
        if let (Some(i), Some(link)) = (index, self.client.as_ref()) {
            if link.question_about.is_none() {
                let id = self.engine.config().servers.get(i).map(|s| s.endpoint.clone());
                if let Some(link) = self.client.as_mut() {
                    link.question_about = id;
                }
            }
        }
        // Said in the question, and not only once it has been answered.
        let refusal = act.as_ref().zip(self.client.as_ref()).and_then(|(act, link)| {
            let id = link.question_about.as_deref().unwrap_or_default();
            link.refusal_for(act.operation(), id)
        });
        let mut minutes = self.client_minutes;
        let shows_minutes = matches!(
            act,
            Some(Act::Stop { .. } | Act::Restart { .. } | Act::StopAll { .. } | Act::RestartAll { .. })
        );
        let answer = modal(ctx, "host-question", |ui| {
            ui.set_width((ctx.content_rect().width() - 72.0).clamp(280.0, 480.0));
            let close = closable_title(ui, &title);
            if !lines.is_empty() {
                egui::ScrollArea::vertical()
                    .max_height((ctx.content_rect().height() - 300.0).max(100.0))
                    .show(ui, |ui| {
                        for line in &lines {
                            ui.label(line);
                        }
                    });
            }
            if shows_minutes {
                ui.horizontal(|ui| {
                    ui.label("Minutes of warning for the players");
                    number(ui, amount(&mut minutes).range(0..=120));
                });
            }
            if let Some(why) = &refusal {
                ui.label(RichText::new(why).color(WARN));
                return (ui.add(styled("Close", Look::Plain)).clicked() || close).then_some(false);
            }
            match &act {
                Some(act) => {
                    // On a host the button names it, so a second click is a choice about that host.
                    let verb = format!("{} on {host}", act_verb(act));
                    let look = if matches!(act, Act::Kill | Act::Wipe | Act::Ban(_))
                        || matches!(act, Act::Rcon(cmd) if cmd == "DestroyWildDinos")
                    {
                        Look::Danger
                    } else {
                        Look::Primary
                    };
                    let buttons = button_row(ui, &[("Cancel", Look::Plain), (verb.as_str(), look)]);
                    if buttons[1].clicked() {
                        Some(true)
                    } else {
                        (close || buttons[0].clicked()).then_some(false)
                    }
                }
                None => (ui.add(styled("OK", Look::Primary)).clicked() || close).then_some(false),
            }
        });
        self.client_minutes = minutes;
        match answer.inner {
            Some(true) => {
                let act = match act.expect("only a question with an act answers yes") {
                    Act::Stop { .. } => Act::Stop { minutes },
                    Act::Restart { .. } => Act::Restart { minutes },
                    Act::StopAll { cluster, .. } => Act::StopAll { minutes, cluster },
                    Act::RestartAll { cluster, .. } => Act::RestartAll { minutes, cluster },
                    other => other,
                };
                // The server the question was asked about, wherever the host's list has put it since.
                let about = self.client.as_mut().and_then(|link| link.question_about.take());
                let index = match (index, about) {
                    (Some(_), Some(id)) => match self.engine.config().servers.iter().position(|s| s.endpoint == id) {
                        Some(now) => Some(now),
                        None => {
                            self.engine.toast_error("This server changed on the host, so nothing was done.");
                            return;
                        }
                    },
                    (index, _) => index,
                };
                self.client_act(index, act);
            }
            Some(false) => self.forget_question(),
            None if answer.should_close() => self.forget_question(),
            None => self.dialog = Some(dialog),
        }
    }
}

impl App {
    fn forget_question(&mut self) {
        if let Some(link) = self.client.as_mut() {
            link.question_about = None;
            link.copy_list_ids = None;
            link.copy_admin_revisions.clear();
        }
        self.copy_targets = None;
        self.copy_source = None;
    }
}

fn act_verb(act: &Act) -> &'static str {
    match act {
        Act::Stop { .. } => "Stop",
        Act::Restart { .. } => "Restart",
        Act::StopAll { .. } => "Stop all",
        Act::RestartAll { .. } => "Restart all",
        Act::Kill => "Force stop",
        Act::Wipe => "Wipe",
        Act::Ban(_) => "Ban",
        Act::Unban(_) => "Unban",
        Act::UpdateAll { .. } => "Update all",
        Act::Rcon(cmd) if cmd == "DestroyWildDinos" => "Destroy wild dinos",
        Act::Built(built) => built.verb,
        _ => "Go ahead",
    }
}

/// The servers' profile ids in the order the host lists them, for tests.
#[cfg(test)]
pub(super) fn mirror_ids(app: &App) -> Vec<String> {
    app.engine.config().servers.iter().map(|s| s.endpoint.clone()).collect()
}

mod host_admin;

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(super) use tests::live_host;
