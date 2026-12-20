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
            Act::UpdateAll { cluster: None } => "Update every server".into(),
            Act::StopAll { cluster: Some(c), .. } => format!("Stop cluster {c}"),
            Act::RestartAll { cluster: Some(c), .. } => format!("Restart cluster {c}"),
            Act::UpdateAll { cluster: Some(c) } => format!("Update cluster {c}"),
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
            Act::UpdateAll { cluster: Some(cluster) } => json!({"cluster": cluster}),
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
        | Page::Recovery
        | Page::Warnings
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

    /// Why a changing control is off: the connection's state, or a capability the host doesn't advertise.
    pub(super) fn refusal(&self, operation: &str) -> Option<String> {
        let view = lock(&self.session.view);
        if let Some(reason) = view.machine.conn.reason(Instant::now(), view.machine.last_ok) {
            return Some(reason);
        }
        (!view.has_operation(operation)).then(|| format!("Not supported by this host ({}).", self.session.host.name()))
    }

    /// Asks the host for `path` again once `READ_AGAIN` has passed since the last time.
    fn read_now_and_then(&mut self, key: String, operation: &'static str, path: String) {
        // A busy worker may take longer than READ_AGAIN even to start this read.
        // Wait for its answer (including errors) before adding another to the queue.
        if let Some(asked) = self.asked.get(&key) {
            if asked.elapsed() < READ_AGAIN || lock(&self.session.view).reads.get(&key).is_none_or(|f| f.at < *asked) {
                return;
            }
        }
        if self.refusal(operation).is_none() {
            self.asked.insert(key.clone(), Instant::now());
            self.session.send(Command::Read { key, operation, path });
        }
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
        let mut changed = false;
        let mut refused: BTreeSet<String> = BTreeSet::new();
        {
            let mut view = lock(&link.session.view);
            for server in &servers {
                let Some(host) = link.host_copy.get(&server.endpoint) else {
                    continue;
                };
                // Every field of the server, so a field typed back to the host's value drops its draft. A field the
                // host says it doesn't support keeps its stored value and is never sent.
                let (wanted, unsupported): (Vec<_>, Vec<_>) = edits_between(host, server)
                    .into_iter()
                    .partition(|(_, field, _)| remote_host::field_unsupported(field, &view.features).is_none());
                for (_, field, _) in unsupported {
                    refused.insert(
                        remote_host::field_unsupported(&field, &view.features)
                            .unwrap_or_default()
                            .to_owned(),
                    );
                }
                let drafted: Vec<(String, String)> = view
                    .drafts
                    .iter()
                    .filter(|d| d.profile_id == server.endpoint && d.group != remote_host::INI_GROUP)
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
        let Some(link) = self.client.as_mut() else { return false };
        let host = link.host_name();
        if let Some(why) = link.refusal(act.operation()) {
            self.engine.toast_error(why);
            return true;
        }
        let (profile, server) = match index {
            Some(index) => match self.engine.config().servers.get(index) {
                Some(server) => (server.endpoint.clone(), server.name.clone()),
                None => return true,
            },
            None => (String::new(), String::new()),
        };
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
            link.session.send(Command::Call(act.call(&profile, label)));
        }
        true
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
            let refusal = app.client_refusal(&act);
            if menu_item_if(ui, refusal.is_none(), label, refusal.as_deref().unwrap_or_default()) {
                app.client_act(Some(index), act);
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
                if menu_item(ui, "Restart...") {
                    self.dialog = Some(dialogs::Dialog::stop(Some(index), true));
                }
                if menu_item(ui, "Stop...") {
                    self.dialog = Some(dialogs::Dialog::stop(Some(index), false));
                }
                item(ui, self, "Save world", Act::SaveWorld);
            }
            State::Stopping if menu_item(ui, "Cancel countdown") => self.client_cancel_countdown(index),
            State::Updating | State::Installing if menu_item(ui, "Cancel") => self.client_cancel_update(index),
            _ => {}
        }
        if matches!(state, State::Running | State::Starting | State::Stopping) && menu_danger(ui, true, "Force stop", "") {
            self.dialog = Some(dialogs::Dialog::Kill(index));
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
        if menu_danger(ui, state == State::Stopped, "Wipe world...", "Stop the server first") {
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
        if menu_item_if(ui, inv_why.is_none(), "Find survivor...", inv_why.as_deref().unwrap_or_default()) {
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
            return Some("Not supported by this host. Open Game settings on the host computer to edit its INI files.");
        }
        let id = self.engine.config().servers.get(index).map(|s| s.endpoint.clone())?;
        (!lock(&link.session.view).settings.contains_key(&id)).then_some("Reading this server's settings from the host.")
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
        let (players, log) = {
            let view = lock(&link.session.view);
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
        if players.is_none() && log.is_none() {
            return;
        }
        let mut live = self.engine.live();
        let Some(entry) = live.get_mut(index) else { return };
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
                .map(str::to_owned)
                .collect();
            entry.show_host_log(lines);
        }
    }

    /// The host's state, its drafts and the last outcomes, above every page of a host's screens. In a scope of its
    /// own: a banner or draft card that comes and goes must not move the ids of the page's widgets below, or the
    /// field being typed in loses focus when its first change puts the "Not saved yet" card up.
    pub(super) fn client_strip(&mut self, ui: &mut Ui, index: Option<usize>) {
        ui.push_id("host-strip", |ui| self.client_strip_inner(ui, index));
    }

    fn client_strip_inner(&mut self, ui: &mut Ui, index: Option<usize>) {
        let Some(link) = self.client.as_ref() else { return };
        let host = link.host_name();
        let address = link.session.host.address();
        let profile = index.and_then(|i| self.engine.config().servers.get(i).map(|s| (s.endpoint.clone(), s.name.clone())));
        let now = Instant::now();
        let mut send = Vec::new();
        let mut edited = false;
        {
            let mut view = lock(&link.session.view);
            let conn = view.machine.conn.clone();
            let last_ok = view.machine.last_ok;
            if !conn.is_live() {
                // The ages and the next try count down.
                ui.ctx().request_repaint_after(no_faster(Duration::from_secs(1)));
            }
            ui.horizontal_wrapped(|ui| {
                let colour = match conn {
                    Conn::Live => GOOD,
                    Conn::Connecting | Conn::Stale { .. } | Conn::Reconnecting { .. } => WARN,
                    _ => BAD,
                };
                pill(ui, &conn.words(now, last_ok), colour);
                let about = if view.app_version.is_empty() {
                    format!("{host} at {address}")
                } else {
                    format!(
                        "{host}, {} host at {address}, version {}",
                        super::hosts::os_name(&view.os),
                        view.app_version
                    )
                };
                ui.label(RichText::new(about).color(MUTED));
            });
            match &conn {
                Conn::NeedsTrust { fingerprint } => {
                    banner(ui, WARN, &format!("First contact with {address}. Its key fingerprint (SPKI SHA-256) is {fingerprint}. Compare it with what ark-server-hubctl identity prints on the host before you trust it. Nothing has been sent yet."), None);
                    if ui.add(styled("Trust this key", Look::Primary)).clicked() {
                        send.push(Command::Trust(fingerprint.clone()));
                    }
                }
                Conn::CertificateChanged(why) | Conn::HostChanged(why) => {
                    banner(ui, BAD, &format!("{why} Nothing was sent. Changed keys are never accepted from here; check the host before you pair it again."), None);
                }
                Conn::Denied(why) => {
                    if banner(ui, BAD, &format!("The host refused this window: {why}"), Some("Try again")) {
                        send.push(Command::Retry);
                    }
                }
                Conn::NoPermission(why) => {
                    if banner(ui, BAD, why, Some("Try again")) {
                        send.push(Command::Retry);
                    }
                }
                Conn::Incompatible(why) => {
                    if banner(ui, BAD, &format!("This app can't control that host: {why}"), Some("Try again")) {
                        send.push(Command::Retry);
                    }
                }
                Conn::NotRunning { .. } if link.session.host.is_this_pc() => {
                    if banner(ui, WARN, "The Hub service isn't running on this PC. Start it with sudo systemctl start ark-server-hub, or check it with ark-server-hubctl doctor. Changes wait as drafts meanwhile.", Some("Try now")) {
                        send.push(Command::Retry);
                    }
                }
                Conn::Live | Conn::Connecting => {}
                _ => {
                    if banner(ui, WARN, "Changes wait as drafts until the host answers again. Nothing is queued to send later.", Some("Try now")) {
                        send.push(Command::Retry);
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
                if matches!(self.page, Page::Overview | Page::Players | Page::Console) {
                    if let Some(read) = view.reads.get(&format!("players:{id}")) {
                        match &read.result {
                            Err(why) => {
                                banner(
                                    ui,
                                    WARN,
                                    &format!("Couldn’t refresh online players. {why} The list may be out of date."),
                                    None,
                                );
                            }
                            Ok(body) if body["partial"] == true => {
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
                            &format!("Couldn’t refresh the console log. {why} Lines shown may be out of date."),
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
                    banner(ui, WARN, &format!("Couldn’t refresh {name}. {why} {hint}"), None);
                }
                edited |= drafts_card(ui, &mut view, id, name, &host, conn.reason(now, last_ok).as_deref(), &mut send);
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
                    if c.outcome == Outcome::Sending || link.told.get(&c.request_id) == Some(&settled) {
                        return None;
                    }
                    let (text, tone) = outcome_words(&c.outcome);
                    Some((c.request_id.clone(), settled, format!("{}: {text}", c.label), tone))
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
                                    ui.label(line);
                                }
                                for warning in plan_doc["warnings"].as_array().map(Vec::as_slice).unwrap_or_default() {
                                    let text = warning.as_str().or_else(|| warning["message"].as_str()).unwrap_or_default();
                                    ui.label(RichText::new(text).color(WARN));
                                }
                            });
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
                        .toast_error("Recovery unavailable. Check the original job and host access before retrying.");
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
        } else if close || shown.should_close() {
            if let Some(plan) = link.plan.take() {
                lock(&link.session.view).reads.remove(&plan.key);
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
                        Value::String(text) => text.clone(),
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

/// Keep Check outcome reachable even after newer commands push it out of the recent list.
fn visible_outcomes<'a>(
    view: &'a remote_host::View,
    profile: &'a str,
    recent: usize,
) -> impl Iterator<Item = &'a remote_host::CommandRecord> {
    view.commands
        .iter()
        .rev()
        .filter(move |c| c.profile == profile)
        .enumerate()
        .filter_map(move |(i, c)| (i < recent || matches!(c.outcome, Outcome::Sending | Outcome::Unknown)).then_some(c))
}

fn outcome_words(outcome: &Outcome) -> (String, crate::notices::Tone) {
    use crate::notices::Tone;
    match outcome {
        Outcome::Sending => ("Sending".into(), Tone::Info),
        Outcome::Accepted { job } => (
            format!(
                "Accepted by the host{}. It carries on there.",
                job.as_ref().map(|j| format!(" as job {j}")).unwrap_or_default()
            ),
            Tone::Good,
        ),
        Outcome::Failed(why) => (format!("Not done: {why}"), Tone::Bad),
        Outcome::Unknown => ("Outcome unknown. It was not sent again.".into(), Tone::Bad),
    }
}

fn outcome_line(ui: &mut Ui, command: &remote_host::CommandRecord, reason: Option<&str>, send: &mut Vec<Command>) {
    ui.horizontal_wrapped(|ui| {
        let (text, tone) = outcome_words(&command.outcome);
        let colour = match tone {
            crate::notices::Tone::Good => GOOD,
            crate::notices::Tone::Bad => BAD,
            crate::notices::Tone::Info => MUTED,
        };
        ui.label(&command.label);
        ui.label(RichText::new(text).color(colour));
        if command.outcome == Outcome::Unknown && !command.request_id.is_empty() {
            let pressed = explained(ui.add_enabled(reason.is_none(), styled("Check outcome", Look::Plain)), reason)
                .on_hover_text("Resends the same request ID. If the host missed the first request, it can carry out the action now.")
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
        ui.horizontal(|ui| {
            let settings_count = drafts - files.len();
            let why = reason.map(str::to_owned).or_else(|| {
                if id == remote_host::APP_SETTINGS {
                    if !view.has_operation("appSettingsEdit") {
                        return Some("Not supported by this host: it doesn't take app settings edits.".into());
                    }
                } else {
                    if settings_count > 0 && !view.has_operation("profileEdit") {
                        return Some("Not supported by this host: it doesn't take settings edits.".into());
                    }
                    if !files.is_empty() && !view.has_operation("iniEdit") {
                        return Some("Not supported by this host: it doesn't take INI file edits.".into());
                    }
                }
                if !conflicts.is_empty() {
                    Some("Choose Keep mine or Use theirs for each marked setting first.".into())
                } else {
                    (drafts == 0).then(|| "Nothing has changed.".into())
                }
            });
            let label = format!("Save to {host}");
            if explained(ui.add_enabled(why.is_none(), styled(&label, Look::Primary)), why.as_deref()).clicked() {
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
                vec![format!(
                    "Open App settings, choose General and find Stopping servers. Change the countdown settings there, then save them to {host}."
                )],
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
                Vec::new(),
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
                    Some(Act::UpdateAll { cluster: cluster.clone() }),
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
                vec![format!(
                    "Not supported by this host from this window. Use {host}'s own window or ark-server-hubctl for this."
                )],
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
