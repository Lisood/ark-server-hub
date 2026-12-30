//! The rest of what the shared screens do on a host: the player profile and settings file backups, moving a
//! server's backup folder, cancelling queued work and updates, a live settings refresh, the switch back to the
//! stable branch, setting up SteamCMD, the bot's slash commands and testing an alert link. Each route keeps the
//! rules of the others: request ids on every mutation, a preview and plan for what deletes or replaces files,
//! permission sets, and safety actions that are never refused for a state or audit failure.

use std::sync::Arc;

use serde_json::{json, Value};

use crate::engine::{lock, Engine, State};

use super::{
    super::{
        audit::{AuditEvent, MutationPolicy, SafetyAction},
        canonical_digest,
        error::{ErrorCode, HostError},
    },
    error, invalid_field, profiles, validate_host_path_arg, ApiFailure, Caller, HostApi, Input, Result, ACCEPTED, OK,
};

/// The operations these routes advertise, each with the request that does it.
pub(super) const OPERATIONS: &[super::Operation] = &[
    ("playerBackups", Some(("GET", "profiles/x/backups/players"))),
    ("playerBackupRestore", Some(("POST", "profiles/x/backups/players/restore/execute"))),
    ("playerBackupDelete", Some(("POST", "profiles/x/backups/players/delete/execute"))),
    ("settingsBackups", Some(("GET", "profiles/x/backups/settings"))),
    ("settingsBackupCreate", Some(("POST", "profiles/x/backups/settings/create"))),
    (
        "settingsBackupRestore",
        Some(("POST", "profiles/x/backups/settings/restore/execute")),
    ),
    ("settingsBackupDelete", Some(("POST", "profiles/x/backups/settings/delete/execute"))),
    ("backupFolderMove", Some(("POST", "profiles/x/backups/folder/execute"))),
    ("cancelQueued", Some(("POST", "profiles/x/queue/cancel"))),
    ("cancelQueue", Some(("POST", "queue/cancel"))),
    ("cancelUpdate", Some(("POST", "profiles/x/update/cancel"))),
    ("liveRefresh", Some(("POST", "profiles/x/live/refresh"))),
    ("switchToPublic", Some(("POST", "profiles/x/branch/public"))),
    ("steamcmdSetup", Some(("POST", "steamcmd/setup"))),
    ("botCommands", Some(("POST", "bot/commands"))),
    ("linkTest", Some(("POST", "settings/links/test"))),
    ("bulkKillAll", Some(("POST", "bulk/kill-all/execute"))),
    ("profileCreate", Some(("POST", "profiles/create"))),
    ("profileCreatePlatforms", None),
    ("cache", Some(("GET", "cache"))),
    ("cacheValidate", Some(("POST", "cache/validate"))),
    ("cacheStop", Some(("POST", "cache/stop"))),
    ("cacheDelete", Some(("POST", "cache/delete/execute"))),
    ("publicAddressRefresh", Some(("POST", "public-address/refresh"))),
    ("settingsHistory", Some(("GET", "settings/history"))),
    ("settingsHistoryRestore", Some(("POST", "settings/history/restore/execute"))),
];

/// Which of a server's side backups a route is about.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Side {
    Player,
    Settings,
}

impl Side {
    fn plan(self, restore: bool) -> &'static str {
        match (self, restore) {
            (Side::Player, true) => "player_backup_restore",
            (Side::Player, false) => "player_backup_delete",
            (Side::Settings, true) => "settings_backup_restore",
            (Side::Settings, false) => "settings_backup_delete",
        }
    }
}

pub(super) enum Op<'a> {
    List(&'a str, Side),
    PreviewRestore(&'a str, Side),
    ExecuteRestore(&'a str, Side),
    PreviewDelete(&'a str, Side),
    ExecuteDelete(&'a str, Side),
    SettingsCreate(&'a str),
    PreviewFolder(&'a str),
    ExecuteFolder(&'a str),
    CancelQueued(&'a str),
    CancelUpdate(&'a str),
    LiveRefresh(&'a str),
    SwitchToPublic(&'a str),
    CancelQueue,
    SteamcmdSetup,
    BotCommands,
    LinkTest,
    PreviewKillAll,
    ExecuteKillAll,
    Create,
    Cache,
    CacheValidate,
    CacheStop,
    PreviewCacheDelete,
    ExecuteCacheDelete,
    PublicAddressRefresh,
    SettingsHistory,
    PreviewHistoryRestore,
    ExecuteHistoryRestore,
}

impl<'a> Op<'a> {
    pub(super) fn parse(method: &str, parts: &[&'a str]) -> Option<Self> {
        let side = |name: &str| match name {
            "players" => Some(Side::Player),
            "settings" => Some(Side::Settings),
            _ => None,
        };
        Some(match (method, parts) {
            ("GET", ["profiles", id, "backups", kind]) => Self::List(id, side(kind)?),
            ("POST", ["profiles", id, "backups", kind, "restore", "preview"]) => Self::PreviewRestore(id, side(kind)?),
            ("POST", ["profiles", id, "backups", kind, "restore", "execute"]) => Self::ExecuteRestore(id, side(kind)?),
            ("POST", ["profiles", id, "backups", kind, "delete", "preview"]) => Self::PreviewDelete(id, side(kind)?),
            ("POST", ["profiles", id, "backups", kind, "delete", "execute"]) => Self::ExecuteDelete(id, side(kind)?),
            ("POST", ["profiles", id, "backups", "settings", "create"]) => Self::SettingsCreate(id),
            ("POST", ["profiles", id, "backups", "folder", "preview"]) => Self::PreviewFolder(id),
            ("POST", ["profiles", id, "backups", "folder", "execute"]) => Self::ExecuteFolder(id),
            ("POST", ["profiles", id, "queue", "cancel"]) => Self::CancelQueued(id),
            ("POST", ["profiles", id, "update", "cancel"]) => Self::CancelUpdate(id),
            ("POST", ["profiles", id, "live", "refresh"]) => Self::LiveRefresh(id),
            ("POST", ["profiles", id, "branch", "public"]) => Self::SwitchToPublic(id),
            ("POST", ["queue", "cancel"]) => Self::CancelQueue,
            ("POST", ["steamcmd", "setup"]) => Self::SteamcmdSetup,
            ("POST", ["bot", "commands"]) => Self::BotCommands,
            ("POST", ["settings", "links", "test"]) => Self::LinkTest,
            ("POST", ["profiles", "create"]) => Self::Create,
            ("GET", ["cache"]) => Self::Cache,
            ("POST", ["cache", "validate"]) => Self::CacheValidate,
            ("POST", ["cache", "stop"]) => Self::CacheStop,
            ("POST", ["cache", "delete", "preview"]) => Self::PreviewCacheDelete,
            ("POST", ["cache", "delete", "execute"]) => Self::ExecuteCacheDelete,
            ("POST", ["public-address", "refresh"]) => Self::PublicAddressRefresh,
            ("GET", ["settings", "history"]) => Self::SettingsHistory,
            ("POST", ["settings", "history", "restore", "preview"]) => Self::PreviewHistoryRestore,
            ("POST", ["settings", "history", "restore", "execute"]) => Self::ExecuteHistoryRestore,
            ("POST", ["bulk", "kill-all", "preview"]) => Self::PreviewKillAll,
            ("POST", ["bulk", "kill-all", "execute"]) => Self::ExecuteKillAll,
            _ => return None,
        })
    }

    /// The operations `permission` puts in the host set: Windows has no operator keys, so its web password never
    /// reaches these (keep the two lists in step).
    #[cfg(not(target_os = "linux"))]
    pub(super) fn host_wide(&self) -> bool {
        matches!(
            self,
            Self::PreviewCacheDelete
                | Self::ExecuteCacheDelete
                | Self::SettingsHistory
                | Self::PreviewHistoryRestore
                | Self::ExecuteHistoryRestore
                | Self::PreviewFolder(_)
                | Self::ExecuteFolder(_)
                | Self::SteamcmdSetup
                | Self::BotCommands
                | Self::Create
        )
    }

    /// Hub history and server settings backups, which may include protected credentials.
    #[cfg(target_os = "linux")]
    pub(super) fn restores_settings(&self) -> bool {
        matches!(
            self,
            Self::PreviewHistoryRestore
                | Self::ExecuteHistoryRestore
                | Self::PreviewRestore(_, Side::Settings)
                | Self::ExecuteRestore(_, Side::Settings)
        )
    }

    /// The permission set an operator key needs.
    #[cfg(target_os = "linux")]
    pub(super) fn permission(&self) -> super::operators::Set {
        use super::operators::Set;
        match self {
            Self::List(..) | Self::Cache => Set::Read,
            Self::PreviewCacheDelete
            | Self::ExecuteCacheDelete
            | Self::SettingsHistory
            | Self::PreviewHistoryRestore
            | Self::ExecuteHistoryRestore => Set::Host,
            Self::PreviewRestore(_, Side::Settings) | Self::ExecuteRestore(_, Side::Settings) | Self::LinkTest => Set::Configure,
            Self::PreviewFolder(_) | Self::ExecuteFolder(_) | Self::SteamcmdSetup | Self::BotCommands | Self::Create => Set::Host,
            Self::PreviewRestore(..)
            | Self::ExecuteRestore(..)
            | Self::PreviewDelete(..)
            | Self::ExecuteDelete(..)
            | Self::SettingsCreate(_)
            | Self::CancelQueued(_)
            | Self::CancelUpdate(_)
            | Self::LiveRefresh(_)
            | Self::SwitchToPublic(_)
            | Self::CancelQueue
            | Self::PreviewKillAll
            | Self::ExecuteKillAll
            | Self::CacheValidate
            | Self::CacheStop
            | Self::PublicAddressRefresh => Set::Operate,
        }
    }

    /// As `Route::tool_access`: signing in is enough for these, and `host_wide` ones are refused before.
    pub(super) fn tool_access(&self) -> Option<(&'a str, super::Access)> {
        match self {
            Self::List(..)
            | Self::PreviewRestore(..)
            | Self::ExecuteRestore(..)
            | Self::PreviewDelete(..)
            | Self::ExecuteDelete(..)
            | Self::SettingsCreate(_)
            | Self::PreviewFolder(_)
            | Self::ExecuteFolder(_)
            | Self::CancelQueued(_)
            | Self::CancelUpdate(_)
            | Self::LiveRefresh(_)
            | Self::SwitchToPublic(_)
            | Self::CancelQueue
            | Self::SteamcmdSetup
            | Self::BotCommands
            | Self::LinkTest
            | Self::PreviewKillAll
            | Self::ExecuteKillAll
            | Self::Create
            | Self::Cache
            | Self::CacheValidate
            | Self::CacheStop
            | Self::PreviewCacheDelete
            | Self::ExecuteCacheDelete
            | Self::PublicAddressRefresh
            | Self::SettingsHistory
            | Self::PreviewHistoryRestore
            | Self::ExecuteHistoryRestore => None,
        }
    }

    /// Calling off queued work, an update or a countdown, and deleting old backups, run even when the host state
    /// can't be opened.
    pub(super) fn safety(&self) -> bool {
        matches!(
            self,
            Self::CancelQueued(_)
                | Self::CancelUpdate(_)
                | Self::CancelQueue
                | Self::PreviewDelete(..)
                | Self::ExecuteDelete(..)
                | Self::PreviewKillAll
                | Self::ExecuteKillAll
                | Self::CacheStop
                | Self::PreviewCacheDelete
                | Self::ExecuteCacheDelete
        )
    }
}

/// The shared download: `{path, status, working}`.
fn cache_view(engine: &Arc<Engine>) -> Value {
    let path = engine.config().update_cache();
    json!({"path": path.to_string_lossy(), "status": engine.cache_status(), "working": engine.cache_working()})
}

fn cache_snapshot(engine: &Arc<Engine>) -> Result<(Value, std::collections::BTreeMap<String, String>)> {
    if engine.cache_working() {
        return Err(error(
            ErrorCode::OperationRefused,
            "The shared download is being checked or updated; stop that first",
        ));
    }
    let path = engine.config().update_cache();
    let mut revisions = std::collections::BTreeMap::new();
    revisions.insert(
        "cache".to_owned(),
        canonical_digest(&json!([path.to_string_lossy(), path.exists()])),
    );
    Ok((json!({"path": path.to_string_lossy(), "exists": path.exists()}), revisions))
}

/// One earlier copy of the Hub's settings, by file name, while every server is stopped.
fn history_snapshot(engine: &Engine, name: &str) -> Result<(Value, std::collections::BTreeMap<String, String>, std::path::PathBuf)> {
    let name = crate::engine::plain_file_name(name).ok_or_else(|| invalid_field("fileName", "Give the copy's file name only"))?;
    if engine.live().iter().any(|live| live.state != State::Stopped) {
        return Err(error(ErrorCode::OperationRefused, "Stop every server first"));
    }
    let copy = crate::config::Config::settings_history()
        .into_iter()
        .find(|copy| copy.path.file_name().is_some_and(|n| n == name))
        .ok_or_else(|| error(ErrorCode::BackupNotFound, "No earlier settings have that name").with_fields(["fileName"]))?;
    let mut revisions = std::collections::BTreeMap::new();
    revisions.insert("copy".to_owned(), identity(&copy.path));
    let targets = json!({"fileName": name, "servers": copy.servers, "sizeBytes": copy.size});
    Ok((targets, revisions, copy.path))
}

/// A side backup's plan: its targets, revisions and warnings, and the backup's path.
type SideSnapshot = (Value, std::collections::BTreeMap<String, String>, Vec<String>, std::path::PathBuf);

/// A local time as UTC on the wire.
fn utc(at: chrono::DateTime<chrono::Local>) -> String {
    at.with_timezone(&chrono::Utc).format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn file_name(path: &std::path::Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// The size and change time of a file, which a plan compares so a backup replaced since the preview is refused.
fn identity(path: &std::path::Path) -> String {
    let meta = std::fs::metadata(path).ok();
    let size = meta.as_ref().map_or(0, std::fs::Metadata::len);
    let modified = meta
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    canonical_digest(&json!([file_name(path), size, modified.to_string()]))
}

impl HostApi<'_> {
    pub(super) fn parity(
        &self,
        engine: &Arc<Engine>,
        op: Op<'_>,
        path: &str,
        body: &str,
        caller: &Caller,
        unavailable: Option<&HostError>,
    ) -> Result<(u16, Value)> {
        // Check both phases so a permission change also invalidates an outstanding preview.
        #[cfg(target_os = "linux")]
        if op.restores_settings() && !(caller.allows(super::operators::Set::Configure) && caller.allows(super::operators::Set::Credentials))
        {
            return Ok((
                403,
                json!({"error": "permission_required", "message": "Restoring settings requires configure and credentials permissions", "fields": []}),
            ));
        }
        match op {
            Op::List(id, side) => self.side_list(engine, id, side),
            Op::PreviewRestore(id, side) => self.side_preview(engine, id, side, true, body, caller),
            Op::ExecuteRestore(id, side) => self.side_execute(engine, id, side, true, path, body, caller, None),
            Op::PreviewDelete(id, side) => self.side_preview(engine, id, side, false, body, caller),
            Op::ExecuteDelete(id, side) => self.side_execute(engine, id, side, false, path, body, caller, unavailable),
            Op::SettingsCreate(id) => self.settings_create(engine, id, path, body, caller),
            Op::PreviewFolder(id) => self.folder_preview(engine, id, body, caller),
            Op::ExecuteFolder(id) => self.folder_execute(engine, id, path, body, caller),
            Op::CancelQueued(id) => self.cancel_queued(engine, id, path, body, caller, unavailable),
            Op::CancelUpdate(id) => self.cancel_update(engine, id, path, body, caller, unavailable),
            Op::CancelQueue => self.cancel_queue(engine, path, body, caller, unavailable),
            Op::LiveRefresh(id) => self.live_refresh(engine, id, path, body, caller),
            Op::SwitchToPublic(id) => self.switch_to_public(engine, id, path, body, caller),
            Op::SteamcmdSetup => self.steamcmd_setup(engine, path, body, caller),
            Op::BotCommands => self.bot_commands(engine, path, body, caller),
            Op::LinkTest => self.link_test(engine, path, body, caller),
            Op::Create => self.create_profile(engine, path, body, caller),
            Op::Cache => Ok((OK, cache_view(engine))),
            Op::CacheValidate => self.cache_now(engine, path, body, caller, None, "cache_validate"),
            Op::CacheStop => self.cache_now(engine, path, body, caller, unavailable, "cache_stop"),
            Op::PublicAddressRefresh => self.cache_now(engine, path, body, caller, None, "public_address_refresh"),
            Op::PreviewCacheDelete => {
                let input = Input::read(body, &["hostId"], &[])?;
                self.check_host(&input)?;
                let (targets, revisions) = cache_snapshot(engine)?;
                let warnings = vec!["The shared download is deleted to free space; the next update downloads it again".to_owned()];
                let plan = lock(&self.plans).preview(&caller.id, &self.host_id, "cache_delete", targets, revisions, warnings);
                Ok((OK, json!({"plan": plan})))
            }
            Op::ExecuteCacheDelete => self.cache_delete(engine, path, body, caller, unavailable),
            Op::SettingsHistory => {
                let copies: Vec<Value> = crate::config::Config::settings_history()
                    .into_iter()
                    .map(|copy| {
                        let at = chrono::TimeZone::from_local_datetime(&chrono::Local, &copy.when).single().map(utc);
                        json!({"fileName": file_name(&copy.path), "utc": at, "servers": copy.servers, "sizeBytes": copy.size})
                    })
                    .collect();
                Ok((OK, json!({"copies": copies})))
            }
            Op::PreviewHistoryRestore => {
                let input = Input::read(body, &["hostId", "fileName"], &[])?;
                self.check_host(&input)?;
                let name = input.text("fileName")?;
                let (targets, revisions, _) = history_snapshot(engine, name)?;
                let warnings = vec![
                    "This restores Hub and server settings. Game files, worlds and backups stay unchanged.".to_owned(),
                    "The Hub keeps current permissions for web access, the Discord bot, tools and managed server administrators. If it can't read the current settings, it resets these permissions.".to_owned(),
                    "What the Hub has now is added to its earlier settings first".to_owned(),
                    "The copy is put in place when the Hub service next starts: restart it (sudo systemctl restart ark-server-hub, or the host's own window) to use it".to_owned(),
                ];
                let plan = lock(&self.plans).preview(&caller.id, &self.host_id, "settings_history_restore", targets, revisions, warnings);
                Ok((OK, json!({"plan": plan})))
            }
            Op::ExecuteHistoryRestore => self.history_restore(engine, path, body, caller),
            Op::PreviewKillAll => self.kill_all_preview(engine, body, caller),
            Op::ExecuteKillAll => self.kill_all_execute(engine, path, body, caller, unavailable),
        }
    }

    /// Contract: `GET /api/host/1/profiles/{id}/backups/players`, operation `playerBackups`, read set:
    /// `{profileId, backups: [{fileName, name, playerId, status, utc, sizeBytes}]}`, newest first.
    /// `GET .../backups/settings`, operation `settingsBackups`: `{profileId, backups: [{fileName, utc, sizeBytes}]}`.
    fn side_list(&self, engine: &Engine, id: &str, side: Side) -> Result<(u16, Value)> {
        let id = crate::web::decoded(id);
        let (server, ..) = profiles::snapshot(engine, &id)?;
        let backups: Vec<Value> = match side {
            Side::Player => Engine::player_backups_of(&server)
                .into_iter()
                .map(|(backup, size)| {
                    json!({"fileName": file_name(&backup.path), "name": backup.name, "playerId": backup.id,
                        "status": backup.status, "utc": backup.at.map(utc), "sizeBytes": size})
                })
                .collect(),
            Side::Settings => Engine::settings_backups_of(&server)
                .into_iter()
                .map(|(path, when, size)| json!({"fileName": file_name(&path), "utc": utc(when), "sizeBytes": size}))
                .collect(),
        };
        Ok((OK, json!({"profileId": id, "backups": backups})))
    }

    fn side_snapshot(&self, engine: &Engine, id: &str, side: Side, restore: bool, name: &str) -> Result<SideSnapshot> {
        let (server, state, players) = profiles::snapshot(engine, id)?;
        let found = match side {
            Side::Player => Engine::player_backup_named(&server, name),
            Side::Settings => Engine::settings_backup_named(&server, name),
        };
        let path = found.ok_or_else(|| error(ErrorCode::BackupNotFound, "No such backup of this server").with_fields(["fileName"]))?;
        if restore && state != State::Stopped {
            return Err(error(ErrorCode::OperationRefused, "Stop the server first"));
        }
        let size = std::fs::metadata(&path).map_or(0, |m| m.len());
        let targets = json!({
            "profileId": server.endpoint,
            "name": server.name,
            "state": state.label().to_ascii_lowercase(),
            "playersOnline": players,
            "fileName": name,
            "sizeBytes": size,
        });
        let mut revisions = std::collections::BTreeMap::new();
        revisions.insert("backup".to_owned(), identity(&path));
        let warnings = match (side, restore) {
            (Side::Player, true) => vec!["That player's current profile is saved first, so it can be put back".to_owned()],
            (Side::Settings, true) => vec![
                "Game.ini and GameUserSettings.ini are replaced; the current files and the edits waiting for the next start are kept first"
                    .to_owned(),
            ],
            (_, false) => vec!["The backup is deleted for good".to_owned()],
        };
        Ok((targets, revisions, warnings, path))
    }

    /// Contract: `POST /api/host/1/profiles/{id}/backups/{players|settings}/{restore|delete}/preview`
    /// `{hostId, fileName}` → `200 {plan}`, then `.../execute` `{hostId, requestId, planId}` → `202 {jobId}`.
    /// Operations `playerBackupRestore` (operate), `playerBackupDelete` (operate), `settingsBackupRestore`
    /// (configure) and `settingsBackupDelete` (operate). A restore needs the server stopped; the plan is refused
    /// when the backup changed since the preview.
    fn side_preview(&self, engine: &Engine, id: &str, side: Side, restore: bool, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "fileName"], &[])?;
        self.check_host(&input)?;
        let name = input.text("fileName")?;
        crate::engine::plain_file_name(name).ok_or_else(|| invalid_field("fileName", "Give the backup's file name only"))?;
        let id = crate::web::decoded(id);
        let (targets, revisions, warnings, _) = self.side_snapshot(engine, &id, side, restore, name)?;
        let plan = lock(&self.plans).preview(&caller.id, &self.host_id, side.plan(restore), targets, revisions, warnings);
        Ok((OK, json!({"plan": plan})))
    }

    #[allow(clippy::too_many_arguments)]
    fn side_execute(
        &self,
        engine: &Arc<Engine>,
        id: &str,
        side: Side,
        restore: bool,
        path: &str,
        body: &str,
        caller: &Caller,
        unavailable: Option<&HostError>,
    ) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "planId"], &[])?;
        let plan_id = input.text("planId")?.to_owned();
        let id = crate::web::decoded(id);
        let policy = if restore {
            MutationPolicy::Privileged
        } else {
            MutationPolicy::Safety(SafetyAction::DeleteOldBackups)
        };
        let work = |event: &mut AuditEvent, precreated: Option<String>, recorded: bool| {
            let preview = lock(&self.plans).claim(&plan_id, &caller.id, &self.host_id, side.plan(restore))?;
            if preview.targets["profileId"].as_str() != Some(id.as_str()) {
                return Err(error(ErrorCode::PlanStale, "Plan targets a different profile").into());
            }
            let name = preview.targets["fileName"].as_str().unwrap_or_default().to_owned();
            let (targets, revisions, _, backup) = self
                .side_snapshot(engine, &id, side, restore, &name)
                .map_err(|why| error(ErrorCode::PlanStale, why.message))?;
            if targets != preview.targets || revisions != preview.revisions {
                return Err(error(ErrorCode::PlanStale, "The server or the backup changed since preview").into());
            }
            let (index, server_name) = profiles::find(engine, &id)?;
            event.operation = side.plan(restore).into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(server_name);
            event.target = Some(name.clone());
            event.revisions = preview.revisions;
            self.run_reported_job(event, policy, precreated, recorded, |done| {
                let began = match (side, restore) {
                    (Side::Player, true) => engine.restore_player_backup(index, Some(&id), backup, (), Some(done)),
                    (Side::Settings, true) => engine.restore_settings_backup(index, Some(&id), backup, (), Some(done)),
                    (_, false) => {
                        let server = engine.server(index).ok_or_else(profiles::no_server)?;
                        engine.delete_side_backup(&server, backup, side == Side::Player, (), Some(done));
                        true
                    }
                };
                if !began {
                    return Err(error(
                        ErrorCode::OperationRefused,
                        "Stop the server and wait for its current work to finish first",
                    ));
                }
                Ok(json!({"profileId": id, "fileName": name, "result": if restore { "restoring" } else { "deleting" }}))
            })
            .map_err(ApiFailure::from)
        };
        match unavailable {
            Some(why) => {
                self.check_host(&input)?;
                log::error!("Host state unavailable for a backup delete: {why}");
                let mut event = self.request_event(input.request_id()?, caller);
                Ok(match work(&mut event, None, false) {
                    Ok(value) => (ACCEPTED, value),
                    Err(failure) => failure.into_reply(),
                })
            }
            None => self.mutate_with_job(engine, &input, caller, path, policy, work),
        }
    }

    /// Contract: `POST /api/host/1/cache/validate`, `/cache/stop` and `/public-address/refresh`, each `{hostId,
    /// requestId}`, operations `cacheValidate`, `cacheStop` (a safety action) and `publicAddressRefresh`, operate
    /// set: check the shared download's files, stop the check or download under way, or look the public address up
    /// again. `GET /api/host/1/cache` (operation `cache`, read set) says `{path, status, working}`. `200 {result}`.
    fn cache_now(
        &self,
        engine: &Arc<Engine>,
        path: &str,
        body: &str,
        caller: &Caller,
        unavailable: Option<&HostError>,
        operation: &'static str,
    ) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId"], &[])?;
        let work = |event: &mut AuditEvent, precreated: Option<String>, recorded: bool| {
            event.operation = operation.into();
            let policy = if operation == "cache_stop" {
                MutationPolicy::Safety(SafetyAction::CancelCountdown)
            } else {
                MutationPolicy::Privileged
            };
            self.run_job(event, policy, precreated, recorded, || {
                match operation {
                    "cache_validate" => engine.validate_cache(),
                    "cache_stop" => engine.stop_cache_work(),
                    _ => *lock(&engine.next_ip_check) = None,
                }
                Ok(json!({"result": "started"}))
            })
            .map_err(ApiFailure::from)
        };
        if operation == "cache_stop" {
            return self.safety_now(engine, &input, path, caller, unavailable, work);
        }
        self.mutate_with_job(engine, &input, caller, path, MutationPolicy::Privileged, work)
    }

    /// Contract: `POST /api/host/1/cache/delete/preview` `{hostId}` → `200 {plan}` naming the shared download's
    /// folder, then `.../execute` `{hostId, requestId, planId}` → `202 {jobId}`. Operation `cacheDelete`, host set,
    /// a safety action (deleting the cache frees space).
    fn cache_delete(
        &self,
        engine: &Arc<Engine>,
        path: &str,
        body: &str,
        caller: &Caller,
        unavailable: Option<&HostError>,
    ) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "planId"], &[])?;
        let plan_id = input.text("planId")?.to_owned();
        let policy = MutationPolicy::Safety(SafetyAction::DeleteCache);
        let work = |event: &mut AuditEvent, precreated: Option<String>, recorded: bool| {
            let preview = lock(&self.plans).claim(&plan_id, &caller.id, &self.host_id, "cache_delete")?;
            let (targets, revisions) = cache_snapshot(engine).map_err(|why| error(ErrorCode::PlanStale, why.message))?;
            if targets != preview.targets || revisions != preview.revisions {
                return Err(error(ErrorCode::PlanStale, "The shared download changed since preview").into());
            }
            event.operation = "cache_delete".into();
            event.target = Some(plan_id.clone());
            event.revisions = preview.revisions;
            self.run_job(event, policy, precreated, recorded, || {
                let cache = targets["path"]
                    .as_str()
                    .ok_or_else(|| error(ErrorCode::PlanStale, "No cache path was previewed"))?;
                engine.delete_cache_at(std::path::PathBuf::from(cache));
                Ok(json!({"result": "deleting"}))
            })
            .map_err(ApiFailure::from)
        };
        match unavailable {
            Some(why) => {
                self.check_host(&input)?;
                log::error!("Host state unavailable for deleting the shared download: {why}");
                let mut event = self.request_event(input.request_id()?, caller);
                Ok(match work(&mut event, None, false) {
                    Ok(value) => (ACCEPTED, value),
                    Err(failure) => failure.into_reply(),
                })
            }
            None => self.mutate_with_job(engine, &input, caller, path, policy, work),
        }
    }

    /// Contract: `GET /api/host/1/settings/history`, operation `settingsHistory`, host set: `{copies: [{fileName,
    /// utc, servers, sizeBytes}]}`, the Hub's earlier settings, newest first. `POST
    /// .../settings/history/restore/preview` `{hostId, fileName}` → `200 {plan}`, then `.../execute` `{hostId,
    /// requestId, planId}` → `202 {result: "staged"}`, operation `settingsHistoryRestore`, host, configure and credentials sets. Every server
    /// must be stopped. The copy is put in place when the Hub service next starts; this route never restarts it.
    fn history_restore(&self, engine: &Arc<Engine>, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "planId"], &[])?;
        let plan_id = input.text("planId")?;
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated, recorded| {
            let preview = lock(&self.plans).claim(plan_id, &caller.id, &self.host_id, "settings_history_restore")?;
            let name = preview.targets["fileName"].as_str().unwrap_or_default().to_owned();
            let (targets, revisions, copy) = history_snapshot(engine, &name).map_err(|why| error(ErrorCode::PlanStale, why.message))?;
            if targets != preview.targets || revisions != preview.revisions {
                return Err(error(ErrorCode::PlanStale, "The copy or a server changed since preview").into());
            }
            event.operation = "settings_history_restore".into();
            event.target = Some(name.clone());
            event.revisions = preview.revisions;
            self.run_job(event, policy, precreated, recorded, || {
                crate::config::Config::restore_settings(&copy)
                    .map_err(|why| error(ErrorCode::OperationRefused, format!("Couldn't bring those settings back: {why}")))?;
                Ok(json!({"result": "staged", "fileName": name, "message": "The copy is used when the Hub service next starts."}))
            })
            .map_err(ApiFailure::from)
        })
    }

    /// Contract: `POST /api/host/1/profiles/create` `{hostId, requestId, name, folder, map?, platforms?}`, operation
    /// `profileCreate`, host set: a new server with that name, install folder (absolute, on the host) and map
    /// (`TheIsland_WP` when left out), on free ports, for the players of `platforms` (PC when left out; `profileCreatePlatforms`
    /// says the host knows the field). Nothing is downloaded: its Install button does that. `202
    /// {jobId, profileId, name, port, rconPort}`. The name must be new; `..` and NUL are refused in the folder.
    fn create_profile(&self, engine: &Arc<Engine>, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "name", "folder"], &["map", "platforms"])?;
        let name = input.text("name")?.trim().to_owned();
        if name.is_empty() || name.chars().count() > 100 || name.contains(char::is_control) {
            return Err(invalid_field("name", "Give the server a name of up to 100 characters"));
        }
        let folder = Self::folder_of(&input)?;
        let map = input
            .0
            .get("map")
            .map(|_| input.text("map"))
            .transpose()?
            .unwrap_or("TheIsland_WP")
            .trim()
            .to_owned();
        let mut wanted = crate::config::Server {
            name: name.clone(),
            session_name: name.clone(),
            folder,
            map,
            ..crate::config::Server::default()
        };
        if let Some(platforms) = input.0.get("platforms") {
            wanted.platforms = serde_json::from_value(platforms.clone())
                .ok()
                .filter(|all: &Vec<String>| !all.is_empty() && all.iter().all(|p| crate::launch::valid_platform(p)))
                .ok_or_else(|| invalid_field("platforms", "Platforms must be PC, PS5, XSX, WINGDK, or ALL"))?;
        }
        if !wanted.safe_map_name() {
            return Err(invalid_field("map", "That map name can't be used"));
        }
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated, recorded| {
            event.operation = "profile_create".into();
            event.profile_name = Some(name.clone());
            event.target = Some(wanted.folder.clone());
            self.run_job(event, policy, precreated, recorded, || {
                let _guard = lock(&self.profile_create_io);
                let config = engine.config();
                if config.servers.iter().any(|s| s.name.trim().eq_ignore_ascii_case(&name)) {
                    return Err(invalid_field("name", "Another server already has that name"));
                }
                let (port, rcon_port) = config.free_ports();
                drop(config);
                let (_, id) = engine
                    .add_saved_server(crate::config::Server {
                        port,
                        rcon_port,
                        ..wanted.clone()
                    })
                    .map_err(|why| error(ErrorCode::StateUnavailable, why))?;
                Ok(json!({"profileId": id, "name": name, "port": port, "rconPort": rcon_port}))
            })
            .map_err(ApiFailure::from)
        })
    }

    /// Every server that isn't stopped, as a force stop of all would end them.
    fn kill_all_snapshot(
        &self,
        engine: &Engine,
        cluster: Option<&str>,
    ) -> Result<(Value, std::collections::BTreeMap<String, String>, Vec<String>)> {
        let up: Vec<(String, String, State, usize)> = {
            let config = engine.config();
            let live = engine.live();
            config
                .servers
                .iter()
                .zip(live.iter())
                .filter(|(server, entry)| {
                    !server.endpoint.is_empty() && entry.state != State::Stopped && cluster.is_none_or(|c| server.cluster_id == c)
                })
                .map(|(server, entry)| (server.endpoint.clone(), server.name.clone(), entry.state, entry.players.len()))
                .collect()
        };
        if up.is_empty() {
            return Err(error(ErrorCode::OperationRefused, "No server is running"));
        }
        let targets: Vec<Value> = up
            .iter()
            .map(|(id, name, state, players)| {
                json!({"profileId": id, "name": name, "state": state.label().to_ascii_lowercase(), "playersOnline": players})
            })
            .collect();
        let revisions = up
            .iter()
            .map(|(id, _, state, _)| (id.clone(), state.label().to_ascii_lowercase()))
            .collect();
        // kill_each calls off every member's waiting starts and restarts, a stopped server's too.
        let warnings = vec![format!(
            "Players lose what wasn't saved, and every waiting start and restart {} is called off, a stopped server's too",
            if cluster.is_some() { "in this cluster" } else { "on this host" }
        )];
        Ok((json!({"targets": targets, "cluster": cluster}), revisions, warnings))
    }

    /// Contract: `POST /api/host/1/bulk/kill-all/preview` `{hostId, cluster?}` → `200 {plan}` naming each server
    /// (of that cluster) that isn't stopped with its players, then `.../execute` `{hostId, requestId, planId}` → `202 {jobId}`. Operation
    /// `bulkKillAll`, operate set, a safety action. Refused as stale when a server started or stopped meanwhile.
    fn kill_all_preview(&self, engine: &Engine, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId"], &["cluster"])?;
        self.check_host(&input)?;
        let cluster = input.0.get("cluster").map(|_| input.text("cluster")).transpose()?;
        let (targets, revisions, warnings) = self.kill_all_snapshot(engine, cluster)?;
        let plan = lock(&self.plans).preview(&caller.id, &self.host_id, "bulk_kill_all", targets, revisions, warnings);
        Ok((OK, json!({"plan": plan})))
    }

    fn kill_all_execute(
        &self,
        engine: &Arc<Engine>,
        path: &str,
        body: &str,
        caller: &Caller,
        unavailable: Option<&HostError>,
    ) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "planId"], &[])?;
        let plan_id = input.text("planId")?.to_owned();
        let policy = MutationPolicy::Safety(SafetyAction::ForceStop);
        let work = |event: &mut AuditEvent, precreated: Option<String>, recorded: bool| {
            let preview = lock(&self.plans).claim(&plan_id, &caller.id, &self.host_id, "bulk_kill_all")?;
            let cluster = preview.targets["cluster"].as_str().map(str::to_owned);
            let (targets, revisions, _) = self
                .kill_all_snapshot(engine, cluster.as_deref())
                .map_err(|why| error(ErrorCode::PlanStale, why.message))?;
            if targets != preview.targets || revisions != preview.revisions {
                return Err(error(ErrorCode::PlanStale, "A server started or stopped since preview").into());
            }
            event.operation = "kill_all".into();
            event.target = Some(plan_id.clone());
            event.revisions = preview.revisions;
            self.run_job(event, policy, precreated, recorded, || {
                match &cluster {
                    Some(cluster) => engine.kill_cluster(cluster),
                    None => engine.kill_all(),
                }
                Ok(json!({"result": "ended", "targets": targets["targets"]}))
            })
            .map_err(ApiFailure::from)
        };
        match unavailable {
            Some(why) => {
                self.check_host(&input)?;
                log::error!("Host state unavailable for a force stop of all: {why}");
                let mut event = self.request_event(input.request_id()?, caller);
                Ok(match work(&mut event, None, false) {
                    Ok(value) => (ACCEPTED, value),
                    Err(failure) => failure.into_reply(),
                })
            }
            None => self.mutate_with_job(engine, &input, caller, path, policy, work),
        }
    }

    /// Contract: `POST /api/host/1/profiles/{id}/backups/settings/create` `{hostId, requestId}`, operation
    /// `settingsBackupCreate`, operate set: zips Game.ini and GameUserSettings.ini into the server's settings
    /// backups. `202 {jobId}`; the job fails when there was nothing to back up.
    fn settings_create(&self, engine: &Arc<Engine>, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId"], &[])?;
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated, recorded| {
            let (index, name) = profiles::find(engine, &id)?;
            event.operation = "settings_backup_create".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(name);
            self.run_reported_job(event, policy, precreated, recorded, |done| {
                engine
                    .create_settings_backup(index, &id, (), Some(done))
                    .map_err(|why| error(ErrorCode::OperationRefused, why))?;
                Ok(json!({"profileId": id, "result": "backing_up"}))
            })
            .map_err(ApiFailure::from)
        })
    }

    fn folder_snapshot(
        &self,
        engine: &Engine,
        id: &str,
        folder: &str,
    ) -> Result<(Value, std::collections::BTreeMap<String, String>, Vec<String>)> {
        let (server, state, players) = profiles::snapshot(engine, id)?;
        if state != State::Stopped {
            return Err(error(ErrorCode::OperationRefused, "Stop the server first"));
        }
        let from = server.backups_dir();
        let to = server.backups_dir_in(folder);
        let count = crate::backup::list_sized(&from).len();
        let targets = json!({
            "profileId": server.endpoint,
            "name": server.name,
            "state": state.label().to_ascii_lowercase(),
            "playersOnline": players,
            "from": from.to_string_lossy(),
            "to": to.to_string_lossy(),
            "backups": count,
        });
        let mut revisions = profiles::revisions(&self.revision_key, &server);
        revisions.insert("backupFolder".into(), canonical_digest(&json!([server.backup_dir, count])));
        let warnings = vec![format!(
            "The backups in {} are moved to {}; this can't be undone from here",
            from.display(),
            to.display()
        )];
        Ok((targets, revisions, warnings))
    }

    fn folder_of(input: &Input) -> Result<String> {
        let folder = input.text("folder")?.trim().to_owned();
        validate_host_path_arg("folder", &folder)?;
        if !std::path::Path::new(&folder).is_absolute() {
            return Err(invalid_field("folder", "Give an absolute folder on the host"));
        }
        Ok(folder)
    }

    /// Contract: `POST /api/host/1/profiles/{id}/backups/folder/preview` `{hostId, folder}` → `200 {plan}` naming
    /// the old and new folders and how many backups move; `.../execute` `{hostId, requestId, planId}` → `202
    /// {jobId}`. Operation `backupFolderMove`, host set. The server must be stopped. Refused when another server
    /// keeps its backups there or the folder lies inside what backups copy.
    fn folder_preview(&self, engine: &Engine, id: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "folder"], &[])?;
        self.check_host(&input)?;
        // An explicitly cleared backup base restores the map's default location.
        let folder = if input.text("folder")?.is_empty() {
            String::new()
        } else {
            Self::folder_of(&input)?
        };
        let id = crate::web::decoded(id);
        let (mut targets, revisions, warnings) = self.folder_snapshot(engine, &id, &folder)?;
        targets["folder"] = json!(folder);
        let plan = lock(&self.plans).preview(&caller.id, &self.host_id, "backup_folder_move", targets, revisions, warnings);
        Ok((OK, json!({"plan": plan})))
    }

    fn folder_execute(&self, engine: &Arc<Engine>, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "planId"], &[])?;
        let plan_id = input.text("planId")?;
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated, recorded| {
            let preview = lock(&self.plans).claim(plan_id, &caller.id, &self.host_id, "backup_folder_move")?;
            if preview.targets["profileId"].as_str() != Some(id.as_str()) {
                return Err(error(ErrorCode::PlanStale, "Plan targets a different profile").into());
            }
            let folder = preview.targets["folder"].as_str().unwrap_or_default().to_owned();
            let (mut targets, revisions, _) = self
                .folder_snapshot(engine, &id, &folder)
                .map_err(|why| error(ErrorCode::PlanStale, why.message))?;
            targets["folder"] = json!(folder);
            if targets != preview.targets || revisions != preview.revisions {
                return Err(error(ErrorCode::PlanStale, "The server or its backups changed since preview").into());
            }
            let (index, name) = profiles::find(engine, &id)?;
            event.operation = "backup_folder_move".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(name);
            event.target = Some(folder.clone());
            event.revisions = preview.revisions;
            self.run_reported_job(event, policy, precreated, recorded, |done| {
                if !engine.change_backup_folder_as(index, Some(&id), folder, (), Some(done)) {
                    return Err(error(
                        ErrorCode::OperationRefused,
                        "Stop the server and wait for its current work to finish first",
                    ));
                }
                Ok(json!({"profileId": id, "result": "moving"}))
            })
            .map_err(ApiFailure::from)
        })
    }

    /// A safety action: answered at once with a job, never refused because the state or audit can't be written.
    fn safety_now(
        &self,
        engine: &Arc<Engine>,
        input: &Input,
        path: &str,
        caller: &Caller,
        unavailable: Option<&HostError>,
        work: impl FnOnce(&mut AuditEvent, Option<String>, bool) -> std::result::Result<Value, ApiFailure>,
    ) -> Result<(u16, Value)> {
        let policy = MutationPolicy::Safety(SafetyAction::CancelCountdown);
        let (status, reply) = match unavailable {
            Some(why) => {
                self.check_host(input)?;
                log::error!("Host state unavailable for a cancel: {why}");
                let mut event = self.request_event(input.request_id()?, caller);
                match work(&mut event, None, false) {
                    Ok(value) => (ACCEPTED, value),
                    Err(failure) => failure.into_reply(),
                }
            }
            None => self.mutate_with_job(engine, input, caller, path, policy, work)?,
        };
        Ok((if status == ACCEPTED { OK } else { status }, reply))
    }

    /// Contract: `POST /api/host/1/profiles/{id}/queue/cancel` `{hostId, requestId}`, operation `cancelQueued`,
    /// operate set, a safety action. Takes the server out of the line of waiting starts, updates and restarts
    /// (and calls off its countdown, which would otherwise leave it stopped): `200 {result: "cancelled" |
    /// "none", waiting}`.
    fn cancel_queued(
        &self,
        engine: &Arc<Engine>,
        id: &str,
        path: &str,
        body: &str,
        caller: &Caller,
        unavailable: Option<&HostError>,
    ) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId"], &[])?;
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Safety(SafetyAction::CancelCountdown);
        self.safety_now(engine, &input, path, caller, unavailable, |event, precreated, recorded| {
            let (index, name) = profiles::find(engine, &id)?;
            event.operation = "cancel_queued".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(name);
            self.run_job(event, policy, precreated, recorded, || {
                let waiting = engine.waiting_for(index);
                engine.cancel_waiting(index);
                Ok(json!({"profileId": id, "result": if waiting.is_some() { "cancelled" } else { "none" }, "waiting": waiting}))
            })
            .map_err(ApiFailure::from)
        })
    }

    /// Contract: `POST /api/host/1/profiles/{id}/update/cancel` `{hostId, requestId}`, operation `cancelUpdate`,
    /// operate set, a safety action. Stops the server's running install or update whoever started it; Steam picks
    /// up where it left off next time. `200 {result: "cancelling" | "none"}`.
    fn cancel_update(
        &self,
        engine: &Arc<Engine>,
        id: &str,
        path: &str,
        body: &str,
        caller: &Caller,
        unavailable: Option<&HostError>,
    ) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId"], &[])?;
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Safety(SafetyAction::CancelCountdown);
        self.safety_now(engine, &input, path, caller, unavailable, |event, precreated, recorded| {
            let (index, name) = profiles::find(engine, &id)?;
            event.operation = "cancel_update".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(name);
            self.run_job(event, policy, precreated, recorded, || {
                let updating = matches!(engine.state_of(index), Some(State::Updating | State::Installing));
                if updating {
                    engine.cancel_job(index);
                }
                Ok(json!({"profileId": id, "result": if updating { "cancelling" } else { "none" }}))
            })
            .map_err(ApiFailure::from)
        })
    }

    /// Contract: `POST /api/host/1/queue/cancel` `{hostId, requestId, kind}`, operation `cancelQueue`, operate
    /// set, a safety action. `kind` is `all` (every waiting job, restart and start retry), `starts`, `updates`,
    /// `restarts` (group restarts; those servers stay stopped) or `countdowns` (every running countdown).
    /// `200 {result: "cancelled", kind}`.
    fn cancel_queue(
        &self,
        engine: &Arc<Engine>,
        path: &str,
        body: &str,
        caller: &Caller,
        unavailable: Option<&HostError>,
    ) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "kind"], &[])?;
        let kind = input.text("kind")?.to_owned();
        if !matches!(kind.as_str(), "all" | "starts" | "updates" | "restarts" | "countdowns") {
            return Err(invalid_field("kind", "Use all, starts, updates, restarts or countdowns"));
        }
        let policy = MutationPolicy::Safety(SafetyAction::CancelCountdown);
        self.safety_now(engine, &input, path, caller, unavailable, |event, precreated, recorded| {
            event.operation = "cancel_queue".into();
            event.target = Some(kind.clone());
            self.run_job(event, policy, precreated, recorded, || {
                match kind.as_str() {
                    "all" => engine.cancel_queue(),
                    "starts" => engine.cancel_queued(false),
                    "updates" => engine.cancel_queued(true),
                    "restarts" => engine.cancel_restarts(),
                    _ => engine.cancel_countdowns(),
                }
                Ok(json!({"result": "cancelled", "kind": kind}))
            })
            .map_err(ApiFailure::from)
        })
    }

    /// Contract: `POST /api/host/1/profiles/{id}/live/refresh` `{hostId, requestId}`, operation `liveRefresh`,
    /// operate set: asks the running server over RCON to read its live settings again. `202 {result:
    /// "requested"}`, or refused when RCON is off or a request is already on its way.
    fn live_refresh(&self, engine: &Arc<Engine>, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId"], &[])?;
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated, recorded| {
            let (index, name) = profiles::find(engine, &id)?;
            event.operation = "live_refresh".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(name);
            self.run_job(event, policy, precreated, recorded, || {
                if !engine.refresh_dynamic_as(index, &id) {
                    return Err(error(
                        ErrorCode::OperationRefused,
                        "No refresh requested. Check that the server is still running with live settings and RCON on, and that no refresh is in progress.",
                    ));
                }
                Ok(json!({"profileId": id, "result": "requested"}))
            })
            .map_err(ApiFailure::from)
        })
    }

    /// Contract: `POST /api/host/1/profiles/{id}/branch/public` `{hostId, requestId}`, operation `switchToPublic`,
    /// operate set: moves a stopped server from a test branch back to the stable game build, as an update. `202
    /// {jobId}`; the job ends with the update.
    fn switch_to_public(&self, engine: &Arc<Engine>, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId"], &[])?;
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated, recorded| {
            let (index, name) = profiles::find(engine, &id)?;
            if engine.state_of(index) != Some(State::Stopped) {
                return Err(error(ErrorCode::OperationRefused, "Stop the server before switching branches").into());
            }
            event.operation = "switch_to_public".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(name);
            let auth = self.restart_auth_operate(caller, engine).map(|(auth, _)| auth);
            self.run_reported_job(event, policy, precreated, recorded, |done| {
                engine
                    .switch_to_public_as(index, &id, done, auth)
                    .map_err(|why| error(ErrorCode::OperationRefused, why))?;
                Ok(json!({"profileId": id, "result": "switching"}))
            })
            .map_err(ApiFailure::from)
        })
    }

    /// Contract: `POST /api/host/1/steamcmd/setup` `{hostId, requestId}`, operation `steamcmdSetup`, host set:
    /// downloads SteamCMD into the Hub's folder on the host and points the settings at it. `202 {jobId}`.
    fn steamcmd_setup(&self, engine: &Arc<Engine>, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId"], &[])?;
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated, recorded| {
            event.operation = "steamcmd_setup".into();
            self.run_reported_job(event, policy, precreated, recorded, |done| {
                engine.setup_steamcmd(move |ok| {
                    let _ = done.send(ok);
                });
                Ok(json!({"result": "downloading"}))
            })
            .map_err(ApiFailure::from)
        })
    }

    /// Contract: `POST /api/host/1/bot/commands` `{hostId, requestId, action: "update" | "remove"}`, operation
    /// `botCommands`, host set: registers the Discord bot's slash commands again, or removes them. `202
    /// {jobId}`; the bot says how it went in its notices.
    fn bot_commands(&self, engine: &Arc<Engine>, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "action"], &[])?;
        let action = input.text("action")?.to_owned();
        if !matches!(action.as_str(), "update" | "remove") {
            return Err(invalid_field("action", "Use update or remove"));
        }
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated, recorded| {
            event.operation = "bot_commands".into();
            event.target = Some(action.clone());
            self.run_job(event, policy, precreated, recorded, || {
                if engine.config().discord_token.is_empty() {
                    return Err(error(ErrorCode::OperationRefused, "The bot has no token on this host"));
                }
                if action == "update" {
                    crate::bot::update_commands(engine);
                } else {
                    crate::bot::remove_commands(engine);
                }
                Ok(json!({"result": action}))
            })
            .map_err(ApiFailure::from)
        })
    }

    /// Contract: `POST /api/host/1/settings/links/test` `{hostId, requestId, name}`, operation `linkTest`,
    /// configure set: sends a test alert through the saved link with that name, whose address the host never
    /// serves. `202 {jobId}`; the job fails when the link couldn't be reached.
    fn link_test(&self, engine: &Arc<Engine>, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "name"], &[])?;
        let name = input.text("name")?.to_owned();
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated, recorded| {
            let url = engine
                .config()
                .hooks
                .iter()
                .find(|hook| hook.name == name)
                .map(|hook| hook.url.clone())
                .filter(|url| !url.trim().is_empty())
                .ok_or_else(|| invalid_field("name", "No saved link has that name"))?;
            event.operation = "link_test".into();
            event.target = Some(name.clone());
            self.run_reported_job(event, policy, precreated, recorded, |done| {
                let (engine, name) = (engine.clone(), name.clone());
                std::thread::spawn(move || {
                    let sent = crate::webhooks::test(&url, &name);
                    let _ = done.send(sent.is_ok());
                    engine.toast(sent.map_or_else(
                        |e| format!("The test failed: {e}"),
                        |()| "Test sent. Check your channel.".to_string(),
                    ));
                });
                Ok(json!({"result": "sending"}))
            })
            .map_err(ApiFailure::from)
        })
    }
}

#[cfg(test)]
mod tests;
