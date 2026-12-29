//! Authenticated, in-process host contract. The local transport will use it in PR 3b.

pub(crate) mod app_settings;
mod backups;
mod files;
mod host_admin;
mod identity;
mod imports;
mod lifecycle;
mod mods;
#[cfg(target_os = "linux")]
pub(crate) mod operators;
mod parity;
mod player_ops;
mod players;
mod profile_edit;
mod profiles;
mod standards;
mod stops;
mod transfers;

/// A desktop showing another Hub draws the same screens from a copy of each profile. These read that copy from a
/// profile served with its settings, and write it back as the groups and fields a settings commit names, with the
/// same field lists the host serves from, so the two never drift apart.
#[cfg(feature = "desktop")]
pub(crate) mod mirror {
    use serde_json::{Map, Value};

    use crate::config::Server;

    /// Sets each field the host served in `settings` (the `settings` object of a profile read with
    /// `include=settings`). Returns the fields that couldn't be read, which keep their value.
    pub(crate) fn apply_settings(server: &mut Server, settings: &Value) -> Vec<String> {
        let mut unread = Vec::new();
        for group in super::profiles::NON_SECRET_GROUPS {
            let name = super::profiles::group_name(&group);
            for (field, value) in settings[name].as_object().into_iter().flatten() {
                if super::profile_edit::apply_non_secret_field(server, &group, field, value).is_err() {
                    unread.push(field.clone());
                }
            }
        }
        unread
    }

    /// Every non-secret settings group of `server`, by group name, as the host serves them.
    pub(crate) fn settings_of(server: &Server) -> Map<String, Value> {
        super::profiles::NON_SECRET_GROUPS
            .into_iter()
            .map(|group| {
                let fields = super::profiles::group_fields(server, &group);
                (super::profiles::group_name(&group).to_owned(), Value::Object(fields))
            })
            .collect()
    }

    /// The write-only password fields' values held on `server`, by field name.
    pub(crate) fn passwords_of(server: &Server) -> [(&'static str, &str); 3] {
        [
            ("rcon_password", server.rcon_password.as_str()),
            ("server_password", server.server_password.as_str()),
            ("webhook_url", server.webhook_url.as_str()),
        ]
    }
}

use std::{
    collections::BTreeMap,
    net::IpAddr,
    num::NonZeroUsize,
    path::{Component, Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
};

use chrono::TimeZone;
use ring::hmac;
use serde_json::{json, Map, Value};

use crate::engine::{lock, After, Engine, Killed};

use super::{
    audit::{
        persist_pending_record, AuditEvent, AuditLimits, AuditLog, AuditOutcome, DeniedCounter, MutationPolicy, Pending, SafetyAction,
        StartAudit,
    },
    capabilities::{CapabilityDocument, CapabilityLimits, FirewallMethod, HostFeatures, HostOs, ServiceManager},
    error::{ErrorCode, HostError},
    events::{Cursor, StreamId, StreamRead, Streams},
    hex,
    jobs::{Job, JobState},
    plans::Plans,
    questions::Questions,
    requests::{BeginRequest, BeginRequestJob, Request, RequestRetention},
    revisions::Revisions,
    state::HostState,
    Clock, Random, SystemClock, SystemRandom,
};

/// Reject host path arguments containing `..` components or NUL bytes at API entry.
pub(super) fn validate_host_path_arg(field: &str, path: &str) -> Result<()> {
    if path.bytes().any(|b| b == 0)
        || Path::new(path).components().any(|c| c == Component::ParentDir)
        || path.split(['/', '\\']).any(|segment| segment == "..")
    {
        return Err(error(ErrorCode::InvalidRequest, "Host path must not contain '..' components or NUL bytes").with_fields([field]));
    }
    Ok(())
}

const HISTORY_LINES: u32 = 256;
const REQUEST_BODY_BYTES: u64 = 64 * 1024;
const CONNECTIONS: u32 = 32;
const MAX_MINUTES: u64 = 120;
const PROBE: &str = "/api/host/capabilities";
const OK: u16 = 200;
const ACCEPTED: u16 = 202;
type Reply = (&'static str, Value);
type Result<T> = std::result::Result<T, HostError>;

enum Authentication<'a> {
    Legacy(&'a str),
    #[cfg(test)]
    Test(&'a str),
    #[cfg(all(target_os = "linux", any(feature = "headless", test)))]
    Socket(u32),
    #[cfg(target_os = "linux")]
    Operator(&'a operators::Key),
}

impl<'a> From<&'a str> for Authentication<'a> {
    fn from(value: &'a str) -> Self {
        Self::Legacy(value)
    }
}

pub(crate) fn host_path(path: &str) -> bool {
    let path = path.split('?').next().unwrap_or("");
    path == "/api/host" || path.starts_with("/api/host/")
}

/// What a POST to this path changes, in the route's own words, and the id of the server it is about. None for one
/// that only reads, previews or carries part of an upload. Ids in the path are left out.
pub(crate) fn change(path: &str) -> Option<(String, Option<String>)> {
    let path = path.split('?').next().unwrap_or("");
    Route::parse("POST", path)?;
    let parts: Vec<_> = path.strip_prefix("/api/host/1/")?.split('/').collect();
    let (id, words) = match parts.as_slice() {
        ["profiles", "import", ..] | ["profiles", "create"] => (None, parts.as_slice()),
        ["profiles", id, rest @ ..] => (Some(crate::web::decoded(id)), rest),
        _ => (None, parts.as_slice()),
    };
    let words = match words {
        [.., "preview" | "refresh" | "investigate" | "player-search" | "download" | "chunk"]
        | ["backups", "test"]
        | ["transfers"]
        | ["transfers", _, "cancel"] => return None,
        ["checks" | "jobs" | "questions" | "transfers" | "operator-keys", _, verb] => vec![words[0], *verb],
        [words @ .., "execute"] => words.to_vec(),
        _ => words.to_vec(),
    };
    Some((words.join(" "), id))
}

pub(crate) fn socket_only(path: &str) -> Option<Reply> {
    let path = path.split('?').next().unwrap_or("");
    let restricted = matches!(path, "/api/host/1/identity" | "/api/host/1/operator-keys")
        || path.strip_prefix("/api/host/1/operator-keys/").is_some_and(|rest| {
            matches!(
                rest.split('/').collect::<Vec<_>>().as_slice(),
                [id, "revoke" | "rotate"] if !id.is_empty()
            )
        });
    restricted.then(not_found)
}

#[cfg(all(target_os = "linux", feature = "headless"))]
pub(crate) fn preflight(dir: &Path) -> std::result::Result<(), (u8, String)> {
    identity::zone().map_err(|error| (66, error.to_string()))?;
    identity::check_version(dir)
        .and_then(|()| super::state::check_versions(dir))
        .and_then(|()| operators::check_version(dir))
        .map_err(|error| (if error.code == ErrorCode::SchemaTooNew { 65 } else { 67 }, error.to_string()))
}

static CLOCK: LazyLock<Arc<SystemClock>> = LazyLock::new(|| Arc::new(SystemClock));
static RANDOM: LazyLock<SystemRandom> = LazyLock::new(SystemRandom::new);
static API: Mutex<Option<Arc<HostApi<'static>>>> = Mutex::new(None);

pub(crate) fn serve(
    engine: &Arc<Engine>,
    method: &str,
    path: &str,
    body: &str,
    auth: Option<&str>,
    plain: bool,
    address: Option<IpAddr>,
) -> Option<Reply> {
    let bare_path = path.split_once('?').map_or(path, |(path, _)| path);
    if !host_path(path) {
        return None;
    }
    if let Some(reply) = socket_only(path) {
        return Some(reply);
    }
    if plain {
        return Some((
            "421 Misdirected Request",
            json!({
                "error": "local_transport_required", "message": "Use the local host endpoint on this machine or connect with HTTPS",
                "fields": [], "socket": local_endpoint(),
            }),
        ));
    }
    if Route::parse(method, bare_path).is_none() {
        return Some(not_found());
    }
    let Some(auth) = auth else {
        return Some((
            "401 Unauthorized",
            json!({"error": "unauthorized", "message": "Authentication is required", "fields": []}),
        ));
    };
    Some(dispatch_at(
        &API,
        &crate::config::Config::folder(),
        &CLOCK,
        &*RANDOM,
        engine,
        (method, path, body, auth, address),
    ))
}

#[cfg(all(target_os = "linux", any(feature = "headless", test)))]
pub(crate) fn serve_socket(engine: &Arc<Engine>, method: &str, path: &str, body: &str, uid: u32, admin: bool) -> Reply {
    if !admin {
        return (
            "403 Forbidden",
            json!({"error": "socket_administrator_required", "message": "This route requires a local administrator", "fields": []}),
        );
    }
    serve_authenticated(engine, method, path, body, Authentication::Socket(uid), None)
}

#[cfg(target_os = "linux")]
pub(crate) fn serve_operator(engine: &Arc<Engine>, method: &str, path: &str, body: &str, key: &operators::Key, address: IpAddr) -> Reply {
    if let Some(reply) = socket_only(path) {
        return reply;
    }
    serve_authenticated(engine, method, path, body, Authentication::Operator(key), Some(address))
}

#[cfg(target_os = "linux")]
fn serve_authenticated(
    engine: &Arc<Engine>,
    method: &str,
    path: &str,
    body: &str,
    auth: Authentication<'_>,
    address: Option<IpAddr>,
) -> Reply {
    dispatch_at(
        &API,
        &crate::config::Config::folder(),
        &CLOCK,
        &*RANDOM,
        engine,
        (method, path, body, auth, address),
    )
}

fn dispatch_at<'a, 'b>(
    api: &Mutex<Option<Arc<HostApi<'a>>>>,
    dir: &Path,
    clock: &'a Arc<impl Clock + 'static>,
    random: &'a dyn Random,
    engine: &Arc<Engine>,
    (method, path, body, auth, address): (&str, &str, &str, impl Into<Authentication<'b>>, Option<IpAddr>),
) -> Reply {
    let result = {
        let mut api = lock(api);
        match api.as_ref() {
            Some(api) => Ok(api.clone()),
            None => identity::Identity::open(dir, random).and_then(|identity| {
                let key = identity.revision_key(dir, random)?;
                let opened = HostApi::new(dir, identity.id, key.as_ref(), clock, random, HISTORY_LINES);
                Ok(api.insert(Arc::new(opened)).clone())
            }),
        }
    };
    match result {
        Ok(api) => api.dispatch_authenticated(engine, method, path, body, auth.into(), address),
        Err(why) => {
            let (code, body) = refused(why);
            (status_line(code), body)
        }
    }
}

#[cfg(windows)]
fn local_endpoint() -> String {
    crate::pipe_name::pipe_name().unwrap_or_else(|_| format!("{}<user SID>", crate::pipe_name::PIPE_PREFIX))
}

#[cfg(not(windows))]
fn local_endpoint() -> String {
    crate::state_dirs::socket_path().display().to_string()
}

enum Route<'a> {
    #[cfg(target_os = "linux")]
    Identity,
    #[cfg(target_os = "linux")]
    ListOperators,
    #[cfg(target_os = "linux")]
    MintOperator,
    #[cfg(target_os = "linux")]
    RevokeOperator(&'a str),
    #[cfg(target_os = "linux")]
    RotateOperator(&'a str),
    Capabilities,
    Profiles,
    Profile(&'a str),
    ProfileEdit(&'a str),
    ProfileRename(&'a str),
    Events,
    Job(&'a str),
    Cancel(&'a str),
    Questions,
    Answer(&'a str),
    Start(&'a str),
    Update(&'a str),
    Stop(&'a str, After),
    PreviewKill(&'a str),
    ExecuteKill(&'a str),
    ApplyCheckFix(&'a str, &'a str),
    PreviewBulk(lifecycle::BulkOp),
    ExecuteBulk(lifecycle::BulkOp),
    Mods(&'a str),
    ModAdd(&'a str),
    ModRemove(&'a str),
    ModUpdate(&'a str),
    ModCopy(&'a str),
    ModImport(&'a str),
    PreviewModClean(&'a str),
    ExecuteModClean(&'a str),
    PreviewModReset(&'a str),
    ExecuteModReset(&'a str),
    PreviewModDeleteCache(&'a str),
    ExecuteModDeleteCache(&'a str),
    Backups(&'a str),
    CreateBackup(&'a str),
    PlayerSearch(&'a str),
    TestBackup(&'a str),
    DownloadBackup(&'a str),
    PreviewRestore(&'a str),
    ExecuteRestore(&'a str),
    PreviewUndoRestore(&'a str),
    ExecuteUndoRestore(&'a str),
    PreviewWipe(&'a str),
    ExecuteWipe(&'a str),
    PreviewPrune(&'a str),
    ExecutePrune(&'a str),
    CancelBackup(&'a str),
    PreviewKeepWorld(&'a str),
    ExecuteKeepWorld(&'a str),
    Players(&'a str),
    PlayerKick(&'a str),
    PlayerBan(&'a str),
    PlayerUnban(&'a str),
    PlayerMessage(&'a str),
    PlayerWhitelistGet(&'a str),
    PlayerWhitelistEdit(&'a str),
    BansGet(&'a str),
    BansEdit(&'a str),
    AdminsGet(&'a str),
    AdminsEdit(&'a str),
    Rcon(&'a str),
    Logs(&'a str),
    StandardRead(&'a str),
    StandardSave(&'a str),
    IniRead(&'a str),
    IniEdit(&'a str),
    ProfileFolder(&'a str),
    ProfileCopy(&'a str),
    ProfileSettingsCopy(&'a str),
    PreviewMove(&'a str),
    ExecuteMove(&'a str),
    PreviewRemove(&'a str),
    ExecuteRemove(&'a str),
    TransferList,
    TransferStart,
    TransferStatus(&'a str),
    TransferChunk(&'a str),
    TransferFinalize(&'a str),
    TransferCancel(&'a str),
    Folders,
    HostFacts,
    AppSettings,
    AppSettingsEdit,
    Checks(&'a str),
    CancelCountdown(&'a str),
    PlayerHistory(&'a str),
    SurvivorInvestigate,
    ServerStats(&'a str, &'a str),
    ServerApi(&'a str),
    ServerApiInstall(&'a str),
    PreviewServerApiRemove(&'a str),
    ExecuteServerApiRemove(&'a str),
    PreviewProfileImport,
    ExecuteProfileImport,
    PreviewImportFiles(&'a str),
    ExecuteImportFiles(&'a str),
    /// The routes of `parity.rs`, which parses them.
    Parity(parity::Op<'a>),
}

/// How far a server's AI and script access must reach before a web password or access key may use a route on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Access {
    /// Watch only or Control.
    Visible,
    Control,
    /// Control, and risky actions allowed in App settings.
    Risky,
}

impl<'a> Route<'a> {
    fn parse(method: &str, path: &'a str) -> Option<Self> {
        if (method, path) == ("GET", PROBE) {
            return Some(Self::Capabilities);
        }
        let parts: Vec<_> = path.strip_prefix("/api/host/1/")?.split('/').collect();
        if parts.contains(&"") {
            return None;
        }
        Some(match (method, parts.as_slice()) {
            #[cfg(target_os = "linux")]
            ("GET", ["identity"]) => Self::Identity,
            #[cfg(target_os = "linux")]
            ("GET", ["operator-keys"]) => Self::ListOperators,
            #[cfg(target_os = "linux")]
            ("POST", ["operator-keys"]) => Self::MintOperator,
            #[cfg(target_os = "linux")]
            ("POST", ["operator-keys", id, "revoke"]) => Self::RevokeOperator(id),
            #[cfg(target_os = "linux")]
            ("POST", ["operator-keys", id, "rotate"]) => Self::RotateOperator(id),
            ("GET", ["folders"]) => Self::Folders,
            ("GET", ["facts"]) => Self::HostFacts,
            ("GET", ["settings"]) => Self::AppSettings,
            ("POST", ["settings", "edit"]) => Self::AppSettingsEdit,
            ("POST", ["profiles", "import", "preview"]) => Self::PreviewProfileImport,
            ("POST", ["profiles", "import", "execute"]) => Self::ExecuteProfileImport,
            ("GET", ["profiles", id, "checks"]) => Self::Checks(id),
            ("POST", ["profiles", id, "countdown", "cancel"]) => Self::CancelCountdown(id),
            ("GET", ["profiles", id, "players", "history"]) => Self::PlayerHistory(id),
            ("POST", ["players", "investigate"]) => Self::SurvivorInvestigate,
            ("GET", ["profiles", id, "stats", kind]) => Self::ServerStats(id, kind),
            ("GET", ["profiles", id, "server-api"]) => Self::ServerApi(id),
            ("POST", ["profiles", id, "server-api", "install"]) => Self::ServerApiInstall(id),
            ("POST", ["profiles", id, "server-api", "remove", "preview"]) => Self::PreviewServerApiRemove(id),
            ("POST", ["profiles", id, "server-api", "remove", "execute"]) => Self::ExecuteServerApiRemove(id),
            ("POST", ["profiles", id, "import-files", "preview"]) => Self::PreviewImportFiles(id),
            ("POST", ["profiles", id, "import-files", "execute"]) => Self::ExecuteImportFiles(id),
            ("GET", ["profiles"]) => Self::Profiles,
            ("GET", ["profiles", id]) => Self::Profile(id),
            ("POST", ["profiles", id, "edit"]) => Self::ProfileEdit(id),
            ("POST", ["profiles", id, "rename"]) => Self::ProfileRename(id),
            ("GET", ["events"]) => Self::Events,
            ("GET", ["jobs", id]) => Self::Job(id),
            ("POST", ["jobs", id, "cancel"]) => Self::Cancel(id),
            ("GET", ["questions"]) => Self::Questions,
            ("POST", ["questions", id, "answer"]) => Self::Answer(id),
            ("POST", ["profiles", id, "start"]) => Self::Start(id),
            ("POST", ["profiles", id, "update"]) => Self::Update(id),
            ("POST", ["profiles", id, "stop"]) => Self::Stop(id, After::Nothing),
            ("POST", ["profiles", id, "restart"]) => Self::Stop(id, After::Restart),
            ("POST", ["profiles", id, "kill", "preview"]) => Self::PreviewKill(id),
            ("POST", ["profiles", id, "kill", "execute"]) => Self::ExecuteKill(id),
            ("POST", ["profiles", id, "checks", check_id, "fix"]) => Self::ApplyCheckFix(id, check_id),
            ("POST", ["bulk", "stop-all", "preview"]) => Self::PreviewBulk(lifecycle::BulkOp::Stop),
            ("POST", ["bulk", "stop-all", "execute"]) => Self::ExecuteBulk(lifecycle::BulkOp::Stop),
            ("POST", ["bulk", "restart-all", "preview"]) => Self::PreviewBulk(lifecycle::BulkOp::Restart),
            ("POST", ["bulk", "restart-all", "execute"]) => Self::ExecuteBulk(lifecycle::BulkOp::Restart),
            ("POST", ["bulk", "update-all", "preview"]) => Self::PreviewBulk(lifecycle::BulkOp::Update),
            ("POST", ["bulk", "update-all", "execute"]) => Self::ExecuteBulk(lifecycle::BulkOp::Update),
            ("GET", ["profiles", id, "mods"]) => Self::Mods(id),
            ("POST", ["profiles", id, "mods", "add"]) => Self::ModAdd(id),
            ("POST", ["profiles", id, "mods", "remove"]) => Self::ModRemove(id),
            ("POST", ["profiles", id, "mods", "update"]) => Self::ModUpdate(id),
            ("POST", ["profiles", id, "mods", "copy"]) => Self::ModCopy(id),
            ("POST", ["profiles", id, "mods", "import"]) => Self::ModImport(id),
            ("POST", ["profiles", id, "mods", "clean", "preview"]) => Self::PreviewModClean(id),
            ("POST", ["profiles", id, "mods", "clean", "execute"]) => Self::ExecuteModClean(id),
            ("POST", ["profiles", id, "mods", "reset", "preview"]) => Self::PreviewModReset(id),
            ("POST", ["profiles", id, "mods", "reset", "execute"]) => Self::ExecuteModReset(id),
            ("POST", ["profiles", id, "mods", "delete-cache", "preview"]) => Self::PreviewModDeleteCache(id),
            ("POST", ["profiles", id, "mods", "delete-cache", "execute"]) => Self::ExecuteModDeleteCache(id),
            ("GET", ["profiles", id, "backups"]) => Self::Backups(id),
            ("POST", ["profiles", id, "backups", "create"]) => Self::CreateBackup(id),
            ("POST", ["profiles", id, "backups", "player-search"]) => Self::PlayerSearch(id),
            ("POST", ["profiles", id, "backups", "test"]) => Self::TestBackup(id),
            ("POST", ["profiles", id, "backups", "download"]) => Self::DownloadBackup(id),
            ("POST", ["profiles", id, "backups", "restore", "preview"]) => Self::PreviewRestore(id),
            ("POST", ["profiles", id, "backups", "restore", "execute"]) => Self::ExecuteRestore(id),
            ("POST", ["profiles", id, "backups", "undo-restore", "preview"]) => Self::PreviewUndoRestore(id),
            ("POST", ["profiles", id, "backups", "undo-restore", "execute"]) => Self::ExecuteUndoRestore(id),
            ("POST", ["profiles", id, "wipe", "preview"]) => Self::PreviewWipe(id),
            ("POST", ["profiles", id, "wipe", "execute"]) => Self::ExecuteWipe(id),
            ("POST", ["profiles", id, "backups", "prune", "preview"]) => Self::PreviewPrune(id),
            ("POST", ["profiles", id, "backups", "prune", "execute"]) => Self::ExecutePrune(id),
            ("POST", ["profiles", id, "backups", "cancel"]) => Self::CancelBackup(id),
            ("POST", ["profiles", id, "backups", "keep-world", "preview"]) => Self::PreviewKeepWorld(id),
            ("POST", ["profiles", id, "backups", "keep-world", "execute"]) => Self::ExecuteKeepWorld(id),
            ("GET", ["profiles", id, "players"]) => Self::Players(id),
            ("POST", ["profiles", id, "players", "kick"]) => Self::PlayerKick(id),
            ("POST", ["profiles", id, "players", "ban"]) => Self::PlayerBan(id),
            ("POST", ["profiles", id, "players", "unban"]) => Self::PlayerUnban(id),
            ("POST", ["profiles", id, "players", "message"]) => Self::PlayerMessage(id),
            ("GET", ["profiles", id, "players", "whitelist"]) => Self::PlayerWhitelistGet(id),
            ("POST", ["profiles", id, "players", "whitelist"]) => Self::PlayerWhitelistEdit(id),
            ("GET", ["profiles", id, "bans"]) => Self::BansGet(id),
            ("POST", ["profiles", id, "bans"]) => Self::BansEdit(id),
            ("GET", ["profiles", id, "admins"]) => Self::AdminsGet(id),
            ("POST", ["profiles", id, "admins"]) => Self::AdminsEdit(id),
            ("POST", ["profiles", id, "rcon"]) => Self::Rcon(id),
            ("GET", ["profiles", id, "logs"]) => Self::Logs(id),
            ("GET", ["profiles", id, "standard"]) => Self::StandardRead(id),
            ("POST", ["profiles", id, "standard"]) => Self::StandardSave(id),
            ("GET", ["profiles", id, "ini"]) => Self::IniRead(id),
            ("POST", ["profiles", id, "ini"]) => Self::IniEdit(id),
            ("POST", ["profiles", id, "folder"]) => Self::ProfileFolder(id),
            ("POST", ["profiles", id, "copy"]) => Self::ProfileCopy(id),
            ("POST", ["profiles", id, "settings-copy"]) => Self::ProfileSettingsCopy(id),
            ("POST", ["profiles", id, "move", "preview"]) => Self::PreviewMove(id),
            ("POST", ["profiles", id, "move", "execute"]) => Self::ExecuteMove(id),
            ("POST", ["profiles", id, "remove", "preview"]) => Self::PreviewRemove(id),
            ("POST", ["profiles", id, "remove", "execute"]) => Self::ExecuteRemove(id),
            ("GET", ["transfers"]) => Self::TransferList,
            ("POST", ["transfers"]) => Self::TransferStart,
            ("GET", ["transfers", id]) => Self::TransferStatus(id),
            ("POST", ["transfers", id, "chunk"]) => Self::TransferChunk(id),
            ("POST", ["transfers", id, "finalize"]) => Self::TransferFinalize(id),
            ("POST", ["transfers", id, "cancel"]) => Self::TransferCancel(id),
            _ => return parity::Op::parse(method, parts.as_slice()).map(Self::Parity),
        })
    }

    /// What a web password or access key needs beyond signing in. Both are full dashboard logins: new servers start
    /// Hidden and a remote caller cannot change that, so asking for more on the everyday routes would lock an owner
    /// out of their own servers. A route that also names servers in its body checks those with `Caller::access`.
    fn tool_access(&self) -> Option<(&'a str, Access)> {
        Some(match *self {
            Self::Checks(id)
            | Self::ApplyCheckFix(id, _)
            | Self::ModCopy(id)
            | Self::Backups(id)
            | Self::PlayerSearch(id)
            | Self::Players(id)
            | Self::PlayerHistory(id)
            | Self::ServerStats(id, _)
            | Self::StandardRead(id)
            | Self::StandardSave(id)
            | Self::IniRead(id) => (id, Access::Visible),
            Self::CreateBackup(id)
            | Self::TestBackup(id)
            | Self::PreviewRestore(id)
            | Self::PreviewUndoRestore(id)
            | Self::PreviewWipe(id)
            | Self::PreviewPrune(id)
            | Self::ExecutePrune(id)
            | Self::CancelBackup(id)
            | Self::IniEdit(id) => (id, Access::Control),
            Self::ExecuteRestore(id)
            | Self::ExecuteUndoRestore(id)
            | Self::ExecuteWipe(id)
            | Self::PreviewKeepWorld(id)
            | Self::ExecuteKeepWorld(id) => (id, Access::Risky),
            // Deleting the files as well needs Risky, which only the body and the plan tell.
            Self::PreviewRemove(_) | Self::ExecuteRemove(_) => return None,
            // Refused to these callers whatever the server's access, by `dispatch_authenticated` or the route.
            #[cfg(target_os = "linux")]
            Self::Identity | Self::ListOperators | Self::MintOperator | Self::RevokeOperator(_) | Self::RotateOperator(_) => return None,
            Self::DownloadBackup(_)
            | Self::ModImport(_)
            | Self::PreviewModDeleteCache(_)
            | Self::ExecuteModDeleteCache(_)
            | Self::ProfileFolder(_)
            | Self::ProfileCopy(_)
            | Self::PreviewMove(_)
            | Self::ExecuteMove(_)
            | Self::Folders
            | Self::AppSettings
            | Self::AppSettingsEdit
            | Self::ServerApiInstall(_)
            | Self::PreviewServerApiRemove(_)
            | Self::ExecuteServerApiRemove(_)
            | Self::PreviewProfileImport
            | Self::ExecuteProfileImport
            | Self::PreviewImportFiles(_)
            | Self::ExecuteImportFiles(_) => return None,
            // The everyday routes: signing in is enough.
            Self::Capabilities
            | Self::Profiles
            | Self::Profile(_)
            | Self::ProfileEdit(_)
            | Self::ProfileRename(_)
            | Self::Events
            | Self::Job(_)
            | Self::Cancel(_)
            | Self::Questions
            | Self::Answer(_)
            | Self::Start(_)
            | Self::Update(_)
            | Self::Stop(_, _)
            | Self::PreviewKill(_)
            | Self::ExecuteKill(_)
            | Self::PreviewBulk(_)
            | Self::ExecuteBulk(_)
            | Self::Mods(_)
            | Self::ModAdd(_)
            | Self::ModRemove(_)
            | Self::ModUpdate(_)
            | Self::PreviewModClean(_)
            | Self::ExecuteModClean(_)
            | Self::PreviewModReset(_)
            | Self::ExecuteModReset(_)
            | Self::PlayerKick(_)
            | Self::PlayerBan(_)
            | Self::PlayerUnban(_)
            | Self::PlayerMessage(_)
            | Self::PlayerWhitelistGet(_)
            | Self::PlayerWhitelistEdit(_)
            | Self::BansGet(_)
            | Self::BansEdit(_)
            | Self::AdminsGet(_)
            | Self::AdminsEdit(_)
            | Self::Rcon(_)
            | Self::Logs(_)
            | Self::ProfileSettingsCopy(_)
            | Self::TransferList
            | Self::TransferStart
            | Self::TransferStatus(_)
            | Self::TransferChunk(_)
            | Self::TransferFinalize(_)
            | Self::TransferCancel(_)
            | Self::HostFacts
            | Self::CancelCountdown(_)
            | Self::SurvivorInvestigate
            | Self::ServerApi(_) => return None,
            Self::Parity(ref op) => return op.tool_access(),
        })
    }

    /// Windows has no operator keys: its web password keeps what it had, but never the host-wide routes (app-wide
    /// settings, host folders, ServerAPI, imports, new servers) the Linux host keeps from it too.
    #[cfg(not(target_os = "linux"))]
    fn host_wide(&self) -> bool {
        match self {
            Self::AppSettings
            | Self::AppSettingsEdit
            | Self::Folders
            | Self::ProfileFolder(_)
            | Self::ProfileCopy(_)
            | Self::PreviewMove(_)
            | Self::ExecuteMove(_)
            | Self::ModImport(_)
            | Self::PreviewModDeleteCache(_)
            | Self::ExecuteModDeleteCache(_)
            | Self::ServerApiInstall(_)
            | Self::PreviewServerApiRemove(_)
            | Self::ExecuteServerApiRemove(_)
            | Self::PreviewProfileImport
            | Self::ExecuteProfileImport
            | Self::PreviewImportFiles(_)
            | Self::ExecuteImportFiles(_) => true,
            Self::Parity(op) => op.host_wide(),
            _ => false,
        }
    }

    /// Sets a route needs beside `permission`, whatever the request says.
    #[cfg(target_os = "linux")]
    fn also_needs(&self) -> &'static [operators::Set] {
        use operators::Set;
        match self {
            Self::PreviewMove(_) | Self::ExecuteMove(_) | Self::PreviewImportFiles(_) | Self::ExecuteImportFiles(_) => &[Set::Files],
            Self::ProfileSettingsCopy(_) => &[Set::Credentials],
            Self::Parity(op) if op.restores_settings() => &[Set::Configure, Set::Credentials],
            _ => &[],
        }
    }

    #[cfg(target_os = "linux")]
    fn narrower_backup_permission(&self) -> Option<operators::Set> {
        use operators::Set;
        Some(match self {
            Self::Backups(_) | Self::PlayerSearch(_) => Set::BackupList,
            Self::TestBackup(_) => Set::BackupVerify,
            Self::PreviewRestore(_) | Self::ExecuteRestore(_) | Self::PreviewUndoRestore(_) | Self::ExecuteUndoRestore(_) => {
                Set::BackupRestore
            }
            Self::PreviewWipe(_) | Self::ExecuteWipe(_) => Set::BackupWipe,
            Self::PreviewPrune(_) | Self::ExecutePrune(_) | Self::PreviewKeepWorld(_) | Self::ExecuteKeepWorld(_) => Set::BackupPrune,
            _ => return None,
        })
    }

    #[cfg(target_os = "linux")]
    fn permission(&self) -> Option<operators::Set> {
        use operators::Set;
        Some(match self {
            Self::Capabilities | Self::ApplyCheckFix(_, _) | Self::TransferList | Self::TransferStatus(_) => return None,
            Self::DownloadBackup(_) => Set::BackupDownload,
            Self::Profiles
            | Self::Profile(_)
            | Self::Events
            | Self::Job(_)
            | Self::Questions
            | Self::Mods(_)
            | Self::Backups(_)
            | Self::PlayerSearch(_)
            | Self::Players(_)
            | Self::PlayerWhitelistGet(_)
            | Self::BansGet(_)
            | Self::AdminsGet(_)
            | Self::Logs(_)
            | Self::StandardRead(_)
            | Self::IniRead(_)
            | Self::HostFacts
            | Self::AppSettings
            | Self::Checks(_)
            | Self::PlayerHistory(_)
            | Self::SurvivorInvestigate
            | Self::ServerStats(_, _)
            | Self::ServerApi(_) => Set::Read,
            Self::ProfileEdit(_)
            | Self::ProfileRename(_)
            | Self::StandardSave(_)
            | Self::IniEdit(_)
            | Self::ProfileSettingsCopy(_)
            | Self::AdminsEdit(_)
            | Self::ModImport(_)
            | Self::PreviewModClean(_)
            | Self::ExecuteModClean(_)
            | Self::PreviewModReset(_)
            | Self::ExecuteModReset(_)
            | Self::AppSettingsEdit => Set::Configure,
            Self::PreviewRemove(_)
            | Self::ExecuteRemove(_)
            | Self::TransferStart
            | Self::TransferChunk(_)
            | Self::TransferFinalize(_)
            | Self::TransferCancel(_) => Set::Files,
            Self::Cancel(_)
            | Self::Answer(_)
            | Self::Start(_)
            | Self::Update(_)
            | Self::Stop(_, _)
            | Self::PreviewKill(_)
            | Self::ExecuteKill(_)
            | Self::PreviewBulk(_)
            | Self::ExecuteBulk(_)
            | Self::ModAdd(_)
            | Self::ModRemove(_)
            | Self::ModUpdate(_)
            | Self::ModCopy(_)
            | Self::CreateBackup(_)
            | Self::TestBackup(_)
            | Self::PreviewRestore(_)
            | Self::ExecuteRestore(_)
            | Self::PreviewUndoRestore(_)
            | Self::ExecuteUndoRestore(_)
            | Self::PreviewWipe(_)
            | Self::ExecuteWipe(_)
            | Self::PreviewPrune(_)
            | Self::ExecutePrune(_)
            | Self::CancelBackup(_)
            | Self::PreviewKeepWorld(_)
            | Self::ExecuteKeepWorld(_)
            | Self::PlayerKick(_)
            | Self::PlayerBan(_)
            | Self::PlayerUnban(_)
            | Self::PlayerMessage(_)
            | Self::PlayerWhitelistEdit(_)
            | Self::BansEdit(_)
            | Self::Rcon(_)
            | Self::CancelCountdown(_) => Set::Operate,
            Self::Identity
            | Self::PreviewModDeleteCache(_)
            | Self::ExecuteModDeleteCache(_)
            | Self::ProfileFolder(_)
            | Self::ProfileCopy(_)
            | Self::PreviewMove(_)
            | Self::ExecuteMove(_)
            | Self::Folders
            | Self::ServerApiInstall(_)
            | Self::PreviewServerApiRemove(_)
            | Self::ExecuteServerApiRemove(_)
            | Self::PreviewProfileImport
            | Self::ExecuteProfileImport
            | Self::PreviewImportFiles(_)
            | Self::ExecuteImportFiles(_) => Set::Host,
            Self::ListOperators | Self::MintOperator | Self::RevokeOperator(_) | Self::RotateOperator(_) => Set::Credentials,
            Self::Parity(op) => op.permission(),
        })
    }
}

/// An operation's name in the capability document, and the request (of profile `x`) that does it. None for a
/// name that only says how another operation behaves.
type Operation = (&'static str, Option<(&'static str, &'static str)>);

const OPERATIONS: &[Operation] = &[
    ("profiles", Some(("GET", "profiles"))),
    ("profileEdit", Some(("POST", "profiles/x/edit"))),
    ("profileRename", Some(("POST", "profiles/x/rename"))),
    ("events", Some(("GET", "events"))),
    ("jobs", Some(("GET", "jobs/x"))),
    ("cancelJob", Some(("POST", "jobs/x/cancel"))),
    ("questions", Some(("GET", "questions"))),
    ("answerQuestion", Some(("POST", "questions/x/answer"))),
    ("start", Some(("POST", "profiles/x/start"))),
    ("stop", Some(("POST", "profiles/x/stop"))),
    ("restart", Some(("POST", "profiles/x/restart"))),
    ("restartCountdownMinutes", None),
    ("update", Some(("POST", "profiles/x/update"))),
    ("kill", Some(("POST", "profiles/x/kill/execute"))),
    ("bulkStopAll", Some(("POST", "bulk/stop-all/execute"))),
    ("bulkRestartAll", Some(("POST", "bulk/restart-all/execute"))),
    ("bulkUpdateAll", Some(("POST", "bulk/update-all/execute"))),
    ("applyCheckFix", Some(("POST", "profiles/x/checks/x/fix"))),
    ("mods", Some(("GET", "profiles/x/mods"))),
    ("modAdd", Some(("POST", "profiles/x/mods/add"))),
    ("modRemove", Some(("POST", "profiles/x/mods/remove"))),
    ("modUpdate", Some(("POST", "profiles/x/mods/update"))),
    ("modCopy", Some(("POST", "profiles/x/mods/copy"))),
    ("modCopyRevision", None),
    ("modImport", Some(("POST", "profiles/x/mods/import"))),
    ("modClean", Some(("POST", "profiles/x/mods/clean/execute"))),
    ("modReset", Some(("POST", "profiles/x/mods/reset/execute"))),
    ("modDeleteCache", Some(("POST", "profiles/x/mods/delete-cache/execute"))),
    ("backups", Some(("GET", "profiles/x/backups"))),
    ("backupCreate", Some(("POST", "profiles/x/backups/create"))),
    ("backupPlayerSearch", Some(("POST", "profiles/x/backups/player-search"))),
    ("backupTest", Some(("POST", "profiles/x/backups/test"))),
    ("backupRestore", Some(("POST", "profiles/x/backups/restore/execute"))),
    ("backupUndoRestore", Some(("POST", "profiles/x/backups/undo-restore/execute"))),
    ("wipe", Some(("POST", "profiles/x/wipe/execute"))),
    ("backupPrune", Some(("POST", "profiles/x/backups/prune/execute"))),
    ("backupCancel", Some(("POST", "profiles/x/backups/cancel"))),
    ("backupKeepWorld", Some(("POST", "profiles/x/backups/keep-world/execute"))),
    ("players", Some(("GET", "profiles/x/players"))),
    ("playerKick", Some(("POST", "profiles/x/players/kick"))),
    ("playerBan", Some(("POST", "profiles/x/players/ban"))),
    ("playerUnban", Some(("POST", "profiles/x/players/unban"))),
    ("playerMessage", Some(("POST", "profiles/x/players/message"))),
    ("playerWhitelist", Some(("GET", "profiles/x/players/whitelist"))),
    ("playerWhitelistEdit", Some(("POST", "profiles/x/players/whitelist"))),
    ("bans", Some(("GET", "profiles/x/bans"))),
    ("bansEdit", Some(("POST", "profiles/x/bans"))),
    ("admins", Some(("GET", "profiles/x/admins"))),
    ("adminsEdit", Some(("POST", "profiles/x/admins"))),
    ("rcon", Some(("POST", "profiles/x/rcon"))),
    ("logs", Some(("GET", "profiles/x/logs"))),
    ("standardRead", Some(("GET", "profiles/x/standard"))),
    ("standardSave", Some(("POST", "profiles/x/standard"))),
    ("iniRead", Some(("GET", "profiles/x/ini"))),
    ("iniEdit", Some(("POST", "profiles/x/ini"))),
    ("iniLossless", None),
    ("iniGuardedQueue", None),
    ("iniHistory", None),
    ("profileFolder", Some(("POST", "profiles/x/folder"))),
    ("profileCopy", Some(("POST", "profiles/x/copy"))),
    ("settingsCopy", Some(("POST", "profiles/x/settings-copy"))),
    ("profileMove", Some(("POST", "profiles/x/move/execute"))),
    ("profileRemove", Some(("POST", "profiles/x/remove/execute"))),
    ("transfers", Some(("POST", "transfers"))),
    ("folders", Some(("GET", "folders"))),
    ("hostFacts", Some(("GET", "facts"))),
    ("appSettings", Some(("GET", "settings"))),
    ("appSettingsEdit", Some(("POST", "settings/edit"))),
    ("checks", Some(("GET", "profiles/x/checks"))),
    ("cancelCountdown", Some(("POST", "profiles/x/countdown/cancel"))),
    ("playerHistory", Some(("GET", "profiles/x/players/history"))),
    ("survivorInvestigate", Some(("POST", "players/investigate"))),
    ("survivorRecovery", None),
    ("serverStats", Some(("GET", "profiles/x/stats/x"))),
    ("statsEvents", None),
    ("holdEmptyMods", None),
    ("emptyStartOnce", None),
    ("startupReview", None),
    ("modReview", None),
    ("serverApi", Some(("GET", "profiles/x/server-api"))),
    ("serverApiInstall", Some(("POST", "profiles/x/server-api/install"))),
    ("serverApiRemove", Some(("POST", "profiles/x/server-api/remove/execute"))),
    ("profileImport", Some(("POST", "profiles/import/execute"))),
    ("profileImportFound", None),
    ("profileImportFiles", Some(("POST", "profiles/x/import-files/execute"))),
];

#[cfg(target_os = "linux")]
const PLATFORM_OPERATIONS: &[Operation] = &[
    ("operatorKeys", Some(("GET", "operator-keys"))),
    ("operatorKeyCreate", Some(("POST", "operator-keys"))),
    ("operatorKeyRevoke", Some(("POST", "operator-keys/x/revoke"))),
    ("operatorKeyRotate", Some(("POST", "operator-keys/x/rotate"))),
    ("backupDownload", Some(("POST", "profiles/x/backups/download"))),
];
#[cfg(not(target_os = "linux"))]
const PLATFORM_OPERATIONS: &[Operation] = &[];

fn operations() -> impl Iterator<Item = Operation> {
    [OPERATIONS, parity::OPERATIONS, PLATFORM_OPERATIONS].into_iter().flatten().copied()
}

enum ApiFailure {
    Error(HostError),
    Conflict(Value),
}

impl From<HostError> for ApiFailure {
    fn from(error: HostError) -> Self {
        Self::Error(error)
    }
}

impl ApiFailure {
    fn into_reply(self) -> (u16, Value) {
        match self {
            Self::Error(err) => refused(err),
            Self::Conflict(body) => (409, body),
        }
    }
}

struct ApiState {
    dir: PathBuf,
    db: Option<HostState>,
    questions_synced: bool,
    audit: Option<AuditLog>,
    denied: DeniedCounter,
    deferred_audit: Vec<Pending>,
    events: Streams<Value>,
    stops: Vec<stops::TrackedStop>,
    lifecycle: Vec<lifecycle::TrackedLifecycle>,
    backup_jobs: Vec<backups::TrackedJob>,
    ini_changes: BTreeMap<(String, String), super::revisions::Change>,
    watching_stops: bool,
}

struct HostApi<'a> {
    host_id: String,
    clock: Arc<dyn Clock>,
    random: &'a dyn Random,
    state: Arc<Mutex<ApiState>>,
    questions: Mutex<Questions<'a>>,
    plans: Mutex<Plans<'a>>,
    revisions: Mutex<Revisions<'a>>,
    transfer_io: Mutex<()>,
    /// Taken by each INI write so concurrent edits wait their turn instead of finding the server held.
    ini_io: Mutex<()>,
    /// Serializes profile creation checks (name uniqueness + free port allocation + add_server).
    profile_create_io: Mutex<()>,
    history_lines: u32,
    revision_key: hmac::Key,
}

struct Caller {
    id: String,
    kind: &'static str,
    address: Option<IpAddr>,
    /// A web password or legacy key: it gets the per-server tool controls (Hidden, Watch only, Control) and the
    /// risky-action switch. Operator keys and socket administrators get their permission sets instead.
    tool_controls: bool,
    /// It is an access key rather than the web password.
    #[cfg(not(target_os = "linux"))]
    access_key: bool,
    #[cfg(target_os = "linux")]
    sets: Option<Vec<operators::Set>>,
    #[cfg(target_os = "linux")]
    operator: Option<operators::KeyBinding>,
}

impl Caller {
    #[cfg(target_os = "linux")]
    fn allows(&self, set: operators::Set) -> bool {
        self.sets.as_ref().is_none_or(|sets| sets.contains(&set))
    }

    /// The one check of a server's AI and script access. Operator keys and the host's own administrators have
    /// permission sets instead. `Risky` also needs the app-wide switch, which `require_access` reads.
    fn access(&self, server: &crate::config::Server, need: Access) -> Result<()> {
        if !self.tool_controls {
            return Ok(());
        }
        if !crate::ipc::visible(server) {
            return Err(profiles::hidden_server());
        }
        if need >= Access::Control && !crate::ipc::controls(server) {
            return Err(error(
                ErrorCode::PermissionRequired,
                "This needs Control of this server. On the server PC, set it to Control in App settings, CLI and MCP.",
            ));
        }
        Ok(())
    }

    /// As `access`, for the server with this id. One that is not there is left to the route, which may be asked
    /// again for the reply to the request that removed it.
    fn require_access(&self, engine: &Engine, id: &str, need: Access) -> Result<()> {
        if !self.tool_controls {
            return Ok(());
        }
        let config = engine.config();
        let Some(server) = config.servers.iter().find(|s| !id.is_empty() && s.endpoint == id) else {
            return Ok(());
        };
        self.access(server, need)?;
        if need == Access::Risky && !config.cli_allow_risky {
            return Err(error(
                ErrorCode::PermissionRequired,
                "Risky actions are turned off. On the server PC, turn them on in App settings, CLI and MCP.",
            ));
        }
        Ok(())
    }

    /// Narrow grants never confer general Read or Operate access.
    fn allows_backup_route(&self, route: Route<'_>) -> bool {
        #[cfg(target_os = "linux")]
        {
            route.permission().is_some_and(|set| self.allows(set)) || route.narrower_backup_permission().is_some_and(|set| self.allows(set))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = route;
            true
        }
    }

    fn allows_host_changes(&self) -> bool {
        #[cfg(target_os = "linux")]
        let authorized = self.allows(operators::Set::Host);
        #[cfg(not(target_os = "linux"))]
        let authorized = true;
        !self.tool_controls && authorized
    }

    /// Why `route` is closed to this caller, whatever the request says. The capability document lists what this
    /// refuses, so a client can tell before it asks.
    fn refusal(&self, route: &Route<'_>) -> Option<&'static str> {
        #[cfg(not(target_os = "linux"))]
        return (self.tool_controls && route.host_wide()).then_some(if self.access_key {
            "This access key can't change host-wide settings"
        } else {
            "This host's web password can't change host-wide settings"
        });
        #[cfg(target_os = "linux")]
        {
            use operators::Set;
            let missing = route.permission().is_some_and(|set| !self.allows(set));
            let incomplete = route.also_needs().iter().any(|set| !self.allows(*set));
            if self.tool_controls {
                // The legacy API gave a password or legacy key neither server logs nor admin lists, so neither do these routes.
                let beyond_legacy = matches!(route, Route::Logs(_) | Route::AdminsGet(_) | Route::AppSettings);
                return (beyond_legacy || missing || incomplete)
                    .then_some("Legacy credentials are limited to read and operate permissions");
            }
            let narrower = route.narrower_backup_permission().is_some_and(|set| self.allows(set))
                || matches!(route, Route::Job(_))
                    && [Set::BackupRestore, Set::BackupWipe, Set::BackupPrune]
                        .iter()
                        .any(|set| self.allows(*set));
            (missing && !narrower || incomplete).then_some("The access key lacks the required permission")
        }
    }

    fn refuses(&self, method: &str, path: &str) -> bool {
        #[cfg(target_os = "linux")]
        if socket_only(path).is_some() && self.kind != "socket" {
            return true;
        }
        Route::parse(method, path).is_some_and(|route| self.refusal(&route).is_some())
    }

    fn allows_check_permission(&self, permission: crate::checks::Permission) -> bool {
        use crate::checks::Permission;
        #[cfg(target_os = "linux")]
        match permission {
            Permission::Operate => self.allows(operators::Set::Operate),
            Permission::Configure => self.allows(operators::Set::Configure),
            Permission::ConfigureCredentials => self.allows(operators::Set::Configure) && self.allows(operators::Set::Credentials),
            Permission::Host => self.allows_host_changes(),
        }
        #[cfg(not(target_os = "linux"))]
        match permission {
            Permission::Operate | Permission::Configure | Permission::ConfigureCredentials => true,
            Permission::Host => self.allows_host_changes(),
        }
    }
}

impl<'a> HostApi<'a> {
    fn new(
        dir: &Path,
        host_id: String,
        revision_key: &[u8],
        clock: &'a Arc<impl Clock + 'static>,
        random: &'a dyn Random,
        history_lines: u32,
    ) -> Self {
        Self {
            host_id,
            clock: clock.clone(),
            random,
            history_lines,
            revision_key: hmac::Key::new(hmac::HMAC_SHA256, revision_key),
            questions: Mutex::new(Questions::new(clock.as_ref(), random)),
            plans: Mutex::new(Plans::new(clock.as_ref(), random)),
            revisions: Mutex::new(Revisions::new(clock.as_ref())),
            transfer_io: Mutex::new(()),
            ini_io: Mutex::new(()),
            profile_create_io: Mutex::new(()),
            state: Arc::new(Mutex::new(ApiState {
                dir: dir.to_path_buf(),
                db: None,
                questions_synced: false,
                audit: None,
                denied: DeniedCounter::new(dir),
                deferred_audit: Vec::new(),
                events: Streams::new(
                    random,
                    NonZeroUsize::new(history_lines as usize).expect("positive history capacity"),
                ),
                stops: Vec::new(),
                lifecycle: Vec::new(),
                backup_jobs: Vec::new(),
                ini_changes: BTreeMap::new(),
                watching_stops: false,
            })),
        }
    }

    #[cfg(test)]
    fn open_with_key(
        dir: &Path,
        host_id: String,
        revision_key: &[u8],
        clock: &'a Arc<impl Clock + 'static>,
        random: &'a dyn Random,
        history_lines: u32,
    ) -> Result<Self> {
        let api = Self::new(dir, host_id, revision_key, clock, random, history_lines);
        api.open_state()?;
        {
            let mut state = lock(&api.state);
            let _ = state.open_audit(clock.as_ref());
        }
        Ok(api)
    }

    fn open_state(&self) -> Result<()> {
        let mut state = lock(&self.state);
        state.open_db(self.clock.as_ref())?;
        if !state.questions_synced {
            lock(&self.questions).sync_from(state.db())?;
            state.questions_synced = true;
        }
        Ok(())
    }

    fn record_denied(&self, address: Option<IpAddr>) {
        let addr = address.map_or_else(|| "local".into(), |ip| ip.to_string());
        let mut state = lock(&self.state);
        if let Err(error) = state.denied.record(&addr, self.clock.as_ref()) {
            log::error!("Could not record denied request for {addr}: {error}");
        }
    }

    #[cfg(test)]
    fn dispatch(&self, engine: &Arc<Engine>, method: &str, path: &str, body: &str, auth: &str, address: Option<IpAddr>) -> Reply {
        self.dispatch_authenticated(engine, method, path, body, Authentication::Test(auth), address)
    }

    fn dispatch_authenticated(
        &self,
        engine: &Arc<Engine>,
        method: &str,
        path: &str,
        body: &str,
        auth: Authentication<'_>,
        address: Option<IpAddr>,
    ) -> Reply {
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let Some(route) = Route::parse(method, path) else {
            return not_found();
        };
        #[cfg(all(target_os = "linux", any(feature = "headless", test)))]
        if socket_only(path).is_some() && !matches!(auth, Authentication::Socket(_)) {
            return not_found();
        }
        #[cfg(target_os = "linux")]
        let sets;
        #[cfg(target_os = "linux")]
        let operator = match &auth {
            Authentication::Operator(key) => Some(key.binding()),
            _ => None,
        };
        let tool_controls = matches!(auth, Authentication::Legacy(_));
        #[cfg(not(target_os = "linux"))]
        let access_key = matches!(&auth, Authentication::Legacy(header) if crate::web::is_access_key(&engine.config(), header));
        let (id, kind) = match auth {
            Authentication::Legacy(auth) => {
                #[cfg(target_os = "linux")]
                {
                    sets = Some(vec![operators::Set::Read, operators::Set::Operate]);
                }
                (self.caller_id(auth), "authorization")
            }
            #[cfg(test)]
            Authentication::Test(auth) => {
                #[cfg(target_os = "linux")]
                {
                    sets = None;
                }
                (self.caller_id(auth), "authorization")
            }
            #[cfg(all(target_os = "linux", any(feature = "headless", test)))]
            Authentication::Socket(uid) => {
                sets = None;
                (format!("uid:{uid}"), "socket")
            }
            #[cfg(target_os = "linux")]
            Authentication::Operator(key) => {
                sets = Some(key.sets().to_vec());
                (key.id.clone(), "operator_key")
            }
        };
        let caller = Caller {
            id,
            kind,
            address,
            tool_controls,
            #[cfg(not(target_os = "linux"))]
            access_key,
            #[cfg(target_os = "linux")]
            sets,
            #[cfg(target_os = "linux")]
            operator,
        };
        if let Some(message) = caller.refusal(&route) {
            self.record_denied(address);
            return (
                "403 Forbidden",
                json!({"error": "permission_required", "message": message, "fields": []}),
            );
        }
        let result = if method == "POST" && !query.is_empty() {
            Err(error(ErrorCode::UnknownField, "Send mutation fields in the JSON body"))
        } else {
            self.call(engine, route, path, query, body, &caller)
        };
        if method == "POST" {
            let mut state = lock(&self.state);
            if state.needs_watch() {
                stops::watch(&mut state, &self.state, engine, &self.clock);
            }
        }
        let (code, mut body) = result.unwrap_or_else(refused);
        if code == 403 {
            self.record_denied(address);
        }
        #[cfg(target_os = "linux")]
        if path == "/api/host/1/operator-keys" && code == ACCEPTED {
            return (status_line(code), body);
        }
        body["hostId"] = json!(self.host_id);
        (status_line(code), body)
    }

    fn call(&self, engine: &Arc<Engine>, route: Route<'_>, path: &str, query: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let unavailable = self.open_state().err();
        // Kill still requires a plan from the initialized host API; stop, bulk stop-all, mod cache delete, and backup prune are safety actions.
        if let Some(why) = unavailable.as_ref().filter(|_| {
            !matches!(
                route,
                Route::Stop(_, After::Nothing)
                    | Route::PreviewBulk(lifecycle::BulkOp::Stop)
                    | Route::ExecuteBulk(lifecycle::BulkOp::Stop)
                    | Route::PreviewModDeleteCache(_)
                    | Route::ExecuteModDeleteCache(_)
                    | Route::PreviewPrune(_)
                    | Route::ExecutePrune(_)
                    | Route::PlayerKick(_)
                    | Route::PlayerBan(_)
                    | Route::BansEdit(_)
                    | Route::Rcon(_)
                    | Route::CancelCountdown(_)
            ) && !matches!(route, Route::Parity(ref op) if op.safety())
        }) {
            return Err(why.clone());
        }
        if let Some((id, need)) = route.tool_access() {
            caller.require_access(engine, &crate::web::decoded(id), need)?;
        }
        match route {
            #[cfg(target_os = "linux")]
            Route::Identity => {
                let identity = crate::tls::identity().map_err(|why| error(ErrorCode::StateUnavailable, why.to_string()))?;
                Ok((OK, json!({"spkiSha256": identity.connection_fingerprint})))
            }
            #[cfg(target_os = "linux")]
            Route::ListOperators => self.list_operators(),
            #[cfg(target_os = "linux")]
            Route::MintOperator => self.mint_operator(engine, path, body, caller),
            #[cfg(target_os = "linux")]
            Route::RevokeOperator(id) => self.revoke_operator(engine, id, path, body, caller),
            #[cfg(target_os = "linux")]
            Route::RotateOperator(id) => self.rotate_operator(engine, id, path, body, caller),
            Route::Capabilities => Ok((OK, self.capabilities(caller)?)),
            Route::Profiles => {
                let profiles = self.profile_views(engine);
                let local = chrono::Local.timestamp_millis_opt(self.clock.now_ms()).single();
                let schedules = self.schedule_views(engine, caller, &profiles, local);
                let mut list = json!({"profiles": profiles, "scheduleVersion": 1, "schedules": schedules});
                // The saved timetable uses the host's calendar. Keep the roster usable
                // even when the operating system cannot identify the time zone.
                if let Some(local) = local {
                    list["hostTimeUtc"] = json!(local
                        .with_timezone(&chrono::Utc)
                        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
                    list["utcOffsetSeconds"] = json!(local.offset().local_minus_utc());
                    list["zoneName"] = json!(identity::zone().ok());
                }
                if let Some(reason) = engine.start_wait_reason() {
                    list["startWaitReason"] = json!(reason);
                }
                Ok((OK, list))
            }
            Route::Profile(id) => {
                let include_settings = match query {
                    "" => false,
                    "include=settings" => true,
                    _ => {
                        return Err(error(
                            ErrorCode::InvalidRequest,
                            "Only include=settings is supported on profile reads",
                        ))
                    }
                };
                let id = crate::web::decoded(id);
                let (server, state, players) = profiles::snapshot(engine, &id)?;
                let mut view = profiles::view(&self.revision_key, &self.host_id, &server, state, players);
                if include_settings {
                    // Keep the embedded list subject to the same restriction as AdminsGet.
                    let include_admins = !cfg!(target_os = "linux") || !caller.tool_controls;
                    view["settings"] = profiles::settings_view(&server, include_admins);
                }
                Ok((OK, json!({"profile": view})))
            }
            Route::ProfileEdit(id) => {
                let input = Input::read(body, &["hostId", "requestId", "revisions"], &[])?;
                let parsed = profile_edit::parse_edit(&input)?;
                if parsed.requires_host_permission() && !caller.allows_host_changes() {
                    return Ok((
                        403,
                        json!({"error": "permission_required", "message": "These profile settings require host permission", "fields": []}),
                    ));
                }
                #[cfg(target_os = "linux")]
                if parsed.requires_operate_permission() && !caller.allows(operators::Set::Operate) {
                    return Ok((
                        403,
                        json!({"error": "permission_required", "message": "Editing RCON commands or automated lifecycle schedules requires the operate permission", "fields": []}),
                    ));
                }
                #[cfg(target_os = "linux")]
                if parsed.requires_credentials_permission() && !caller.allows(operators::Set::Credentials) {
                    return Ok((
                        403,
                        json!({"error": "permission_required", "message": "Editing passwords requires the credentials permission", "fields": []}),
                    ));
                }
                let id = crate::web::decoded(id);
                let policy = MutationPolicy::Privileged;
                self.mutate_with_job(engine, &input, caller, path, policy, |event, job_id, request_recorded| {
                    self.edit_profile(engine, &id, parsed, "profile_edit", caller, event, job_id, request_recorded)
                })
            }
            Route::ProfileRename(id) => {
                let input = Input::read(body, &["hostId", "requestId", "name", "baseRevision"], &["oldName"])?;
                let parsed = profile_edit::parse_rename(&input)?;
                let id = crate::web::decoded(id);
                let policy = MutationPolicy::Privileged;
                self.mutate_with_job(engine, &input, caller, path, policy, |event, job_id, request_recorded| {
                    self.edit_profile(engine, &id, parsed, "profile_rename", caller, event, job_id, request_recorded)
                })
            }
            Route::Events => Ok((OK, self.read_events(engine, query)?)),
            Route::Job(id) => {
                #[cfg(target_os = "linux")]
                if !caller.allows(operators::Set::Read) {
                    self.recheck_backup_operator(caller)?;
                }
                let mut state = lock(&self.state);
                #[cfg(target_os = "linux")]
                if !caller.allows(operators::Set::Read) {
                    let origin = state.db().own_job_operation(id, &caller.id)?;
                    let permitted = origin
                        .as_deref()
                        .and_then(|path| Route::parse("POST", path))
                        .and_then(|action| action.narrower_backup_permission())
                        .is_some_and(|grant| caller.allows(grant));
                    if !permitted {
                        return Err(error(ErrorCode::JobNotFound, "No job has that id on this host").with_fields(["jobId"]));
                    }
                }
                state.refresh_stops(engine, self.clock.as_ref())?;
                Ok((OK, json!({"job": state.job(&self.host_id, id)?})))
            }
            Route::Questions => {
                let mut state = lock(&self.state);
                let pending = lock(&self.questions).pending_persisted(state.db_mut())?;
                Ok((OK, json!({"questions": pending})))
            }
            Route::PreviewKill(id) => {
                let input = Input::read(body, &["hostId"], &[])?;
                self.check_host(&input)?;
                let id = crate::web::decoded(id);
                let (target, revisions) = self.kill_snapshot(engine, &id)?;
                let plan = lock(&self.plans).preview(
                    &caller.id,
                    &self.host_id,
                    "kill",
                    target,
                    revisions,
                    vec!["A force stop can lose unsaved game data".into()],
                );
                Ok((OK, json!({"plan": plan})))
            }
            Route::Start(id) => self.start_profile(engine, id, path, body, caller),
            Route::Update(id) => self.update_profile(engine, id, path, body, caller),
            Route::ApplyCheckFix(id, check_id) => self.apply_check_fix(engine, id, check_id, path, body, caller),
            Route::PreviewBulk(op) => self.preview_bulk(engine, op, body, caller),
            Route::ExecuteBulk(op) => self.execute_bulk(engine, op, path, body, caller, unavailable.as_ref()),
            Route::Stop(id, after) => {
                let input = Input::read(body, &["hostId", "requestId", "minutes"], &["reason"])?;
                let minutes = input.0["minutes"]
                    .as_u64()
                    .filter(|&m| m <= MAX_MINUTES)
                    .ok_or_else(|| invalid_field("minutes", "Minutes must be a whole number from 0 to 120"))?
                    as u32;
                let reason = input.0.get("reason").map(|_| input.text("reason")).transpose()?.unwrap_or_default();
                let id = crate::web::decoded(id);
                let policy = if after == After::Nothing {
                    MutationPolicy::Safety(SafetyAction::Stop)
                } else {
                    MutationPolicy::Privileged
                };
                let work = |event: &mut AuditEvent, precreated_job: Option<String>, request_recorded: bool| {
                    let (index, name) = profiles::find(engine, &id)?;
                    event.operation = if after == After::Nothing { "stop" } else { "restart" }.into();
                    event.profile_id = Some(id.clone());
                    event.profile_name = Some(name);
                    let auth = self.restart_auth_operate(caller, engine);
                    let register_auth = auth.as_ref().map(|(guard, _)| guard.clone());
                    self.start_stop(event, policy, precreated_job, request_recorded, auth, || {
                        stops::Run::reserve(engine, index, &id, minutes, reason, after, register_auth.as_ref())
                            .ok_or_else(|| engine.stop_refusal(index, after))
                    })
                    .map_err(ApiFailure::from)
                };
                if let Some(why) = unavailable {
                    self.check_host(&input)?;
                    let mut event = self.request_event(input.request_id()?, caller);
                    log::error!("Host state unavailable for stop: {why}");
                    return match work(&mut event, None, false) {
                        Ok(value) => Ok((ACCEPTED, value)),
                        Err(failure) => Ok(failure.into_reply()),
                    };
                }
                self.mutate_with_job(engine, &input, caller, path, policy, work)
            }
            Route::ExecuteKill(id) => {
                let input = Input::read(body, &["hostId", "requestId", "planId"], &[])?;
                let plan = input.text("planId")?;
                let id = crate::web::decoded(id);
                let policy = MutationPolicy::Safety(SafetyAction::ForceStop);
                self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, request_recorded| {
                    self.execute_kill(engine, &id, plan, &caller.id, event, precreated_job, request_recorded)
                        .map_err(ApiFailure::from)
                })
            }
            Route::Cancel(id) => {
                let input = Input::read(body, &["hostId", "requestId"], &[])?;
                let policy = MutationPolicy::Safety(SafetyAction::CancelCountdown);
                self.mutate(engine, &input, caller, path, policy, |event, _| self.cancel(engine, id, event))
            }
            Route::Answer(id) => {
                let input = Input::read(body, &["hostId", "requestId", "choice"], &[])?;
                let choice = input.text("choice")?;
                let policy = MutationPolicy::Privileged;
                self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, request_recorded| {
                    event.operation = "answer_question".into();
                    event.target = Some(id.into());
                    self.run_job(event, policy, precreated_job, request_recorded, || {
                        let mut state = lock(&self.state);
                        let answer = lock(&self.questions).answer_persisted(state.db_mut(), id, &caller.id, choice)?;
                        state.events.push(
                            StreamId::Jobs,
                            json!({"hostId": self.host_id, "kind": "question_answered", "questionId": id, "answer": answer}),
                        );
                        Ok(json!({"answer": answer}))
                    })
                    .map_err(ApiFailure::from)
                })
            }
            Route::Mods(id) => self.mod_get(engine, id),
            Route::ModAdd(id) => self.mod_add(engine, id, path, body, caller),
            Route::ModRemove(id) => self.mod_remove(engine, id, path, body, caller),
            Route::ModUpdate(id) => self.mod_update(engine, id, path, body, caller),
            Route::ModCopy(id) => self.mod_copy(engine, id, path, body, caller),
            Route::ModImport(id) => self.mod_import(engine, id, path, body, caller),
            Route::PreviewModClean(id) => self.mod_destructive_preview(engine, id, body, caller, mods::DestructiveModKind::Clean),
            Route::ExecuteModClean(id) => {
                self.mod_destructive_execute(engine, (id, path, body), caller, mods::DestructiveModKind::Clean, None)
            }
            Route::PreviewModReset(id) => self.mod_destructive_preview(engine, id, body, caller, mods::DestructiveModKind::Reset),
            Route::ExecuteModReset(id) => {
                self.mod_destructive_execute(engine, (id, path, body), caller, mods::DestructiveModKind::Reset, None)
            }
            Route::PreviewModDeleteCache(id) => {
                self.mod_destructive_preview(engine, id, body, caller, mods::DestructiveModKind::DeleteCache)
            }
            Route::ExecuteModDeleteCache(id) => {
                self.mod_destructive_execute(engine, (id, path, body), caller, mods::DestructiveModKind::DeleteCache, unavailable)
            }
            Route::Backups(id) => self.list_backups(engine, id, caller),
            Route::CreateBackup(id) => self.create_backup(engine, id, path, body, caller),
            Route::PlayerSearch(id) => self.search_backups(engine, id, body, caller),
            Route::TestBackup(id) => self.test_backup(engine, id, body, caller),
            Route::DownloadBackup(id) => self.download_backup(engine, id, body, caller),
            Route::PreviewRestore(id) => self.preview_restore(engine, id, body, caller),
            Route::ExecuteRestore(id) => self.execute_restore(engine, id, path, body, caller),
            Route::PreviewUndoRestore(id) => self.preview_undo_restore(engine, id, body, caller),
            Route::ExecuteUndoRestore(id) => self.execute_undo_restore(engine, id, path, body, caller),
            Route::PreviewWipe(id) => self.preview_wipe(engine, id, body, caller),
            Route::ExecuteWipe(id) => self.execute_wipe(engine, id, path, body, caller),
            Route::PreviewPrune(id) => self.preview_prune(engine, id, body, caller),
            Route::ExecutePrune(id) => self.execute_prune(engine, id, path, body, caller, unavailable.as_ref()),
            Route::CancelBackup(id) => self.cancel_backup(engine, id, path, body, caller),
            Route::PreviewKeepWorld(id) => self.preview_keep_world(engine, id, body, caller),
            Route::ExecuteKeepWorld(id) => self.execute_keep_world(engine, id, path, body, caller),
            Route::Players(id) => self.list_players(engine, id, query, caller),
            Route::PlayerKick(id) => self.kick_player(engine, id, path, body, caller, unavailable.as_ref()),
            Route::PlayerBan(id) => self.ban_or_unban_player(engine, id, path, body, caller, true, unavailable.as_ref()),
            Route::PlayerUnban(id) => self.ban_or_unban_player(engine, id, path, body, caller, false, None),
            Route::PlayerMessage(id) => self.message_players(engine, id, path, body, caller),
            Route::PlayerWhitelistGet(id) => self.get_whitelist(engine, id),
            Route::PlayerWhitelistEdit(id) => self.edit_whitelist(engine, id, path, body, caller),
            Route::BansGet(id) => self.get_bans(engine, id),
            Route::BansEdit(id) => self.edit_bans(engine, id, path, body, caller, unavailable.as_ref()),
            Route::AdminsGet(id) => self.get_admins(engine, id),
            Route::AdminsEdit(id) => self.edit_admins(engine, id, path, body, caller),
            Route::Rcon(id) => self.run_rcon(engine, id, path, body, caller, unavailable.as_ref()),
            Route::Logs(id) => self.read_logs(engine, id, query),
            Route::StandardRead(id) => self.standard_read(engine, id, caller),
            Route::StandardSave(id) => self.standard_save(engine, id, path, body, caller),
            Route::IniRead(id) => self.ini_read(engine, id, query, caller),
            Route::IniEdit(id) => self.ini_edit(engine, id, path, body, caller),
            Route::ProfileFolder(id) => self.profile_folder(engine, id, path, body, caller),
            Route::ProfileCopy(id) => self.profile_copy(engine, id, path, body, caller),
            Route::ProfileSettingsCopy(id) => self.profile_settings_copy(engine, id, path, body, caller),
            Route::PreviewMove(id) => self.preview_move(engine, id, body, caller),
            Route::ExecuteMove(id) => self.execute_move(engine, id, path, body, caller),
            Route::PreviewRemove(id) => self.preview_remove(engine, id, body, caller),
            Route::ExecuteRemove(id) => self.execute_remove(engine, id, path, body, caller),
            Route::TransferList => self.transfer_list(caller),
            Route::TransferStart => self.transfer_start(engine, path, body, caller),
            Route::TransferStatus(id) => self.transfer_status(id, caller),
            Route::TransferChunk(id) => self.transfer_chunk(id, body, caller),
            Route::TransferFinalize(id) => self.transfer_finalize(engine, id, path, body, caller),
            Route::TransferCancel(id) => self.transfer_cancel(engine, id, path, body, caller),
            Route::Parity(op) => self.parity(engine, op, path, body, caller, unavailable.as_ref()),
            Route::Folders => self.list_folders(engine, query),
            Route::HostFacts => self.host_facts(engine),
            Route::AppSettings => self.app_settings(engine),
            Route::AppSettingsEdit => self.app_settings_edit(engine, path, body, caller),
            Route::Checks(id) => self.list_checks(engine, id, caller),
            Route::CancelCountdown(id) => self.cancel_countdown(engine, id, path, body, caller, unavailable.as_ref()),
            Route::PlayerHistory(id) => self.player_history(engine, id, caller),
            Route::SurvivorInvestigate => self.investigate_survivor(engine, body, caller),
            Route::ServerStats(id, kind) => self.server_stats(engine, id, kind, query, caller),
            Route::ServerApi(id) => self.server_api_status(engine, id),
            Route::ServerApiInstall(id) => self.server_api_install(engine, id, path, body, caller),
            Route::PreviewServerApiRemove(id) => self.server_api_remove_preview(engine, id, body, caller),
            Route::ExecuteServerApiRemove(id) => self.server_api_remove_execute(engine, id, path, body, caller),
            Route::PreviewProfileImport => self.preview_profile_import(engine, body, caller),
            Route::ExecuteProfileImport => self.execute_profile_import(engine, path, body, caller),
            Route::PreviewImportFiles(id) => self.preview_import_files(engine, id, body, caller),
            Route::ExecuteImportFiles(id) => self.execute_import_files(engine, id, path, body, caller),
        }
    }

    #[cfg(target_os = "linux")]
    fn list_operators(&self) -> Result<(u16, Value)> {
        let dir = lock(&self.state).dir.clone();
        let keys = operators::list(&dir)?;
        Ok((OK, json!({"keys": keys})))
    }

    #[cfg(target_os = "linux")]
    fn mint_operator(&self, engine: &Engine, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "sets", "expiresInDays", "label"], &[])?;
        let days = input.0["expiresInDays"]
            .as_u64()
            .filter(|days| (1..=365).contains(days))
            .ok_or_else(|| invalid_field("expiresInDays", "Expiry must be a whole number from 1 to 365"))?;
        let label = input.text("label")?;
        let sets: Vec<operators::Set> = serde_json::from_value(input.0["sets"].clone())
            .map_err(|_| invalid_field("sets", "Expected an array of known permission sets"))?;
        let mut plaintext = Value::Null;
        let policy = MutationPolicy::Privileged;
        let (code, mut result) = self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, recorded| {
            let dir = lock(&self.state).dir.clone();
            let id = hex(&crate::secure::random_bytes(16));
            event.operation = "mint_operator_key".into();
            event.target = Some(id.clone());
            let mut result = self.run_job(event, policy, precreated_job, recorded, || {
                let now = chrono::Utc
                    .timestamp_millis_opt(self.clock.now_ms())
                    .single()
                    .ok_or_else(|| error(ErrorCode::StateUnavailable, "Host time cannot be represented"))?;
                let (reply, token) = operators::mint(&dir, id, sets, days, label.into(), now)?;
                plaintext = json!(token);
                Ok(reply)
            })?;
            result.as_object_mut().expect("operator reply object").remove("jobId");
            Ok(result)
        })?;
        if code == ACCEPTED {
            // The mutation record only contains the public fields and token: null.
            result["token"] = plaintext;
        }
        Ok((code, result))
    }

    #[cfg(target_os = "linux")]
    fn revoke_operator(&self, engine: &Engine, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId"], &[])?;
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, recorded| {
            let dir = lock(&self.state).dir.clone();
            event.operation = "revoke_operator_key".into();
            event.target = Some(id.clone());
            self.run_job(event, policy, precreated_job, recorded, || operators::revoke(&dir, &id))
                .map_err(ApiFailure::from)
        })
    }

    #[cfg(target_os = "linux")]
    fn rotate_operator(&self, engine: &Engine, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId"], &["expiresInDays", "sets", "label"])?;
        let days = input
            .0
            .get("expiresInDays")
            .map(|value| {
                value
                    .as_u64()
                    .filter(|days| (1..=365).contains(days))
                    .ok_or_else(|| invalid_field("expiresInDays", "Expiry must be a whole number from 1 to 365"))
            })
            .transpose()?;
        let sets: Option<Vec<operators::Set>> = input
            .0
            .get("sets")
            .map(|value| {
                serde_json::from_value(value.clone()).map_err(|_| invalid_field("sets", "Expected an array of known permission sets"))
            })
            .transpose()?;
        let label = input.0.get("label").map(|_| input.text("label").map(str::to_owned)).transpose()?;
        let id = crate::web::decoded(id);
        let mut plaintext = Value::Null;
        let policy = MutationPolicy::Privileged;
        let (code, mut result) = self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, recorded| {
            let dir = lock(&self.state).dir.clone();
            event.operation = "rotate_operator_key".into();
            event.target = Some(id.clone());
            self.run_job(event, policy, precreated_job, recorded, || {
                let now = chrono::Utc
                    .timestamp_millis_opt(self.clock.now_ms())
                    .single()
                    .ok_or_else(|| error(ErrorCode::StateUnavailable, "Host time cannot be represented"))?;
                let (reply, token) = operators::rotate(&dir, &id, days, sets, label, now)?;
                plaintext = json!(token);
                Ok(reply)
            })
            .map_err(ApiFailure::from)
        })?;
        if code == ACCEPTED {
            // The mutation record only contains the public fields and token: null.
            result["token"] = plaintext;
        }
        Ok((code, result))
    }

    fn capabilities(&self, caller: &Caller) -> Result<Value> {
        let timestamp = chrono::Local
            .timestamp_millis_opt(self.clock.now_ms())
            .single()
            .ok_or_else(|| error(ErrorCode::StateUnavailable, "Host time cannot be represented"))?;
        let windows = cfg!(windows);
        let document = CapabilityDocument {
            protocol_major: 1,
            protocol_minor: 0,
            host_id: self.host_id.clone(),
            app_version: env!("CARGO_PKG_VERSION").into(),
            commit: env!("HUB_GIT_HASH").into(),
            os: if windows { HostOs::Windows } else { HostOs::Linux },
            zone_name: identity::zone()?,
            utc_offset_seconds: timestamp.offset().local_minus_utc(),
            operations: operations().map(|(op, _)| (op.into(), 1)).collect(),
            limits: CapabilityLimits {
                request_body_bytes: REQUEST_BODY_BYTES,
                connections: CONNECTIONS,
                event_queue_capacity: 0,
                stream_history_lines: self.history_lines,
            },
            features: HostFeatures {
                firewall_method: if windows {
                    FirewallMethod::WindowsFirewall
                } else {
                    FirewallMethod::None
                },
                game_console_window: windows,
                cpu_pinning: cfg!(any(windows, target_os = "linux")),
                elevation: windows,
                certificate_store: windows,
                service_manager: if cfg!(all(target_os = "linux", feature = "headless")) {
                    ServiceManager::Systemd
                } else {
                    ServiceManager::None
                },
                unattended: cfg!(all(target_os = "linux", feature = "headless")),
            },
        };
        let refused: Vec<&str> = operations()
            .filter(|(_, request)| request.is_some_and(|(method, path)| caller.refuses(method, &format!("/api/host/1/{path}"))))
            .map(|(op, _)| op)
            .collect();
        let mut document = json!(document);
        // Beside the operations, which stay what this host can do. An older client ignores it.
        document["refused"] = json!({
            "operations": refused,
            "profileFields": profile_edit::refused_fields(caller),
            "byToolAccess": caller.tool_controls,
        });
        Ok(document)
    }

    /// The list: each server's view, with `countdownSeconds` while a stop or restart counts down, so a client
    /// that isn't showing this host can still mark it, and `waiting` ("start", "update", "restart" or "update and
    /// restart") while it waits in line for that.
    fn profile_views(&self, engine: &Engine) -> Vec<Value> {
        let countdowns = profiles::countdowns(engine);
        let waiting = profiles::waiting(engine);
        profiles::snapshots(engine)
            .iter()
            .map(|(server, state, players)| {
                let mut view = profiles::view(&self.revision_key, &self.host_id, server, *state, *players);
                if let Some(left) = countdowns.get(&server.endpoint) {
                    view["countdownSeconds"] = json!(left);
                }
                if let Some(waiting) = waiting.get(&server.endpoint) {
                    view["waiting"] = json!(waiting.action);
                    if let Some(position) = waiting.start_position {
                        view["startPosition"] = json!(position);
                    }
                }
                view
            })
            .collect()
    }

    /// Only the authenticated profiles read gets this projection. Event-stream snapshots
    /// have no caller context. Never send the published INI, mod names or command text.
    fn schedule_views(
        &self,
        engine: &Engine,
        caller: &Caller,
        profiles: &[Value],
        local: Option<chrono::DateTime<chrono::Local>>,
    ) -> Map<String, Value> {
        let week_clock = local.and_then(crate::web::calendar::WeekClock::host);
        let mut transitions = Vec::new();
        let mut schedules = Map::new();
        let config = engine.config();
        let live = engine.live();
        let clean = crate::ipc::Redactor::with_live_secrets(config.secret_values(), &live);
        let can_edit = caller.allows_check_permission(crate::checks::Permission::Configure);
        for (profile, (server, state)) in profiles
            .iter()
            .zip(config.servers.iter().zip(live.iter()).filter(|(s, _)| !s.endpoint.is_empty()))
        {
            // The list and live snapshot are taken separately. A concurrent move
            // must never attach rates or permissions to a different profile.
            if profile["id"] != server.endpoint || (caller.tool_controls && !crate::config::usable_access(server.tool_access)) {
                continue;
            }
            let (running_map, cluster_id) = active_search_membership(server, Some(state), &clean);
            let mut schedule = json!({
                "clusterId": cluster_id,
                "runningMap": running_map,
                "canEdit": can_edit && (!caller.tool_controls || server.tool_access == crate::config::CONTROL),
                "canEditShared": can_edit && !caller.tool_controls,
                "canEditCommands": can_edit && caller.allows_check_permission(crate::checks::Permission::Operate),
                "nextWipe": crate::schedule::wipe_that_will_run(server.next_wipe.as_deref(), server.restart_enabled, server.restart_days).map(|date| date.to_string()),
                "backupMinutes": server.backup_period(),
                "weekClock": week_clock,
                "publicMap": crate::web::calendar::public_map(server),
                "publicMods": crate::web::calendar::public_mods(server),
            });
            let mut rates = Map::new();
            for (_, key) in crate::web::calendar::RATES {
                if let Some(rate) = crate::web::calendar::delivered(Some(state), key) {
                    rates.insert(key.into(), json!(rate));
                }
            }
            schedule["deliveredRates"] = Value::Object(rates);
            if server.dynamic_enabled && !server.dynamic_profiles.is_empty() && local.is_some() {
                // Copy just the scheduling inputs. Do the calendar calculation outside
                // the supervisor locks and disclose only the transition instant.
                transitions.push((
                    server.endpoint.clone(),
                    crate::config::Server {
                        dynamic_enabled: true,
                        dynamic_paused: server.dynamic_paused,
                        schedule_events: server.schedule_events,
                        events: server.events.clone(),
                        dynamic_profiles: server.dynamic_profiles.clone(),
                        dynamic_override: server.dynamic_override.clone(),
                        dynamic_override_id: server.dynamic_override_id.clone(),
                        dynamic_override_until: server.dynamic_override_until,
                        ..Default::default()
                    },
                ));
            }
            schedules.insert(server.endpoint.clone(), schedule);
        }
        drop(live);
        drop(config);
        if let Some(now) = local {
            for (id, inputs) in transitions {
                if let Some(change) = crate::dynamic::next_change(&inputs, now) {
                    if let Some(schedule) = schedules.get_mut(&id) {
                        schedule["nextLiveChange"] = json!(change.timestamp());
                    }
                }
            }
        }
        schedules
    }

    fn read_events(&self, engine: &Engine, query: &str) -> Result<Value> {
        let mut after = Cursor {
            epoch: String::new(),
            sequence: 0,
        };
        let mut saw_sequence = false;
        if !query.is_empty() {
            for part in query.split('&') {
                match part.split_once('=') {
                    Some(("epoch", value)) if after.epoch.is_empty() && !value.is_empty() => after.epoch = crate::web::decoded(value),
                    Some(("sequence", value)) if !saw_sequence => {
                        after.sequence = value
                            .parse()
                            .map_err(|_| invalid_field("sequence", "Sequence must be a non-negative integer"))?;
                        saw_sequence = true;
                    }
                    _ => return Err(error(ErrorCode::InvalidRequest, "Use epoch and sequence for the cursor")),
                }
            }
            if after.epoch.is_empty() || !saw_sequence {
                return Err(error(ErrorCode::InvalidRequest, "A cursor needs both epoch and sequence").with_fields(["epoch", "sequence"]));
            }
        }
        let (mut reply, snapshot) = {
            let mut state = lock(&self.state);
            state.refresh_stops(engine, self.clock.as_ref())?;
            let read = state.events.read(&StreamId::Jobs, &after, || ());
            let gap = matches!(read, StreamRead::Gap { .. });
            let reply = json!(read);
            let snapshot = if gap {
                let mut pending = lock(&self.questions);
                let questions = pending.pending_persisted(state.db_mut())?;
                let jobs = state.db().recent_jobs(&self.host_id, self.history_lines)?;
                Some(json!({"questions": questions, "jobs": jobs, "questionTimeouts": pending.notices()}))
            } else {
                None
            };
            (reply, snapshot)
        };
        if let Some(mut snapshot) = snapshot {
            snapshot["profiles"] = json!(self.profile_views(engine));
            reply["snapshot"] = snapshot;
        }
        Ok(reply)
    }

    fn kill_snapshot(&self, engine: &Engine, id: &str) -> Result<(Value, BTreeMap<String, String>)> {
        let (server, target, run) = {
            let config = engine.config();
            let live = engine.live();
            let (server, live) = config
                .servers
                .iter()
                .zip(live.iter())
                .find(|(server, _)| server.endpoint == id)
                .ok_or_else(profiles::no_server)?;
            if !profiles::killable(live) {
                return Err(error(ErrorCode::OperationRefused, "The server is not running"));
            }
            let (target, run) = profiles::kill_facts(server, live);
            (server.clone(), target, run)
        };
        let mut revisions = profiles::revisions(&self.revision_key, &server);
        revisions.insert("run".into(), run);
        Ok((target, revisions))
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_kill(
        &self,
        engine: &Engine,
        id: &str,
        plan: &str,
        caller: &str,
        event: &mut AuditEvent,
        precreated_job: Option<String>,
        request_recorded: bool,
    ) -> Result<Value> {
        let (target, revisions) = {
            let mut plans = lock(&self.plans);
            let plan = plans.execute(plan, caller, &self.host_id, "kill", |preview| {
                let (target, revisions) = self.kill_snapshot(engine, id).map_err(|why| why.message)?;
                if preview.targets != target || preview.revisions != revisions {
                    return Err("The profile, its settings, or its running process changed".into());
                }
                Ok(())
            })?;
            (plan.targets.clone(), plan.revisions.clone())
        };
        let (index, name) = profiles::find(engine, id)?;
        event.operation = "kill".into();
        event.profile_id = Some(id.into());
        event.profile_name = Some(name);
        event.target = Some(plan.into());
        event.revisions.clone_from(&revisions);
        self.run_job(
            event,
            MutationPolicy::Safety(SafetyAction::ForceStop),
            precreated_job,
            request_recorded,
            || {
                let still_current = |server: &crate::config::Server, live: &crate::engine::Live| {
                    let (current, run) = profiles::kill_facts(server, live);
                    let mut current_revisions = profiles::revisions(&self.revision_key, server);
                    current_revisions.insert("run".into(), run);
                    current == target && current_revisions == revisions
                };
                match engine
                    .kill_as_if(index, id, still_current)
                    .map_err(|why| error(ErrorCode::PlanStale, why))?
                {
                    Killed::Ended => Ok(json!({"result": "ended"})),
                    Killed::NoProcess => Ok(json!({"result": "no_process"})),
                    Killed::Refused => Err(error(
                        ErrorCode::OperationRefused,
                        "The operating system refused to stop the server",
                    )),
                }
            },
        )
    }

    fn check_host(&self, input: &Input) -> Result<()> {
        if input.text("hostId")? != self.host_id {
            return Err(error(ErrorCode::HostMismatch, "The request names another host").with_fields(["hostId"]));
        }
        Ok(())
    }

    fn caller_id(&self, auth: &str) -> String {
        let (scheme, credential) = auth.split_once(' ').unwrap_or(("", auth));
        let credential = credential.trim();
        let mut signature = hmac::Context::with_key(&self.revision_key);
        signature.update(format!("credential\0{scheme}\0").as_bytes());
        if let Some(decoded) = (scheme == "Basic").then(|| decode_basic(credential)).flatten() {
            signature.update(&decoded);
        } else {
            signature.update(credential.as_bytes());
        }
        format!("credential:{}", hex(signature.sign().as_ref()))
    }

    fn emit_state_full_notice(&self, engine: &Engine, message: &str) {
        {
            let mut state = lock(&self.state);
            state.events.push(
                StreamId::Jobs,
                json!({"hostId": self.host_id, "kind": "notice", "key": "host-state-full", "message": message}),
            );
        }
        engine.raise_notice("host-state-full", None, crate::notices::Tone::Bad, message);
    }

    fn mutate(
        &self,
        engine: &Engine,
        input: &Input,
        caller: &Caller,
        path: &str,
        policy: MutationPolicy,
        work: impl FnOnce(&mut AuditEvent, bool) -> Result<Value>,
    ) -> Result<(u16, Value)> {
        self.check_host(input)?;
        let id = input.request_id()?;
        let body = Value::Object(input.0.clone());
        let clock = self.clock.as_ref();
        let exempt = matches!(policy, MutationPolicy::Safety(_));
        let started = {
            let mut state = lock(&self.state);
            state.db_mut().begin_request_for_policy(
                Request {
                    id,
                    caller: &caller.id,
                    host: &self.host_id,
                    operation: path,
                    body: &body,
                },
                RequestRetention::default(),
                clock,
                exempt,
            )
        };
        let request_recorded = match started {
            Ok(BeginRequest::Finished(stored)) => return stored_result(stored),
            Ok(BeginRequest::Running) => {
                return Err(error(
                    ErrorCode::RequestInProgress,
                    "The request already started and its result is unavailable",
                ))
            }
            Ok(BeginRequest::Recorded) => {
                if policy == MutationPolicy::Privileged {
                    engine.settle_notice("host-state-full");
                }
                true
            }
            Err(why) if safety_state_failure(policy, path, &why) => false,
            Err(why) => {
                if why.code == ErrorCode::StateFull && policy == MutationPolicy::Privileged {
                    self.emit_state_full_notice(engine, &why.message);
                }
                return Err(why);
            }
        };
        let mut event = self.request_event(id, caller);
        let (status, mut body) = work(&mut event, request_recorded).map_or_else(refused, |value| (ACCEPTED, value));
        if request_recorded {
            match lock(&self.state).db_mut().finish_request(id, &json!([status, body]), clock) {
                Ok(result) => return stored_result(result),
                Err(why) if safety_state_failure(policy, path, &why) => {}
                Err(why) => return Err(why),
            }
        }
        if status == ACCEPTED {
            warn_state(&mut body);
        }
        Ok((status, body))
    }

    fn mutate_with_job(
        &self,
        engine: &Engine,
        input: &Input,
        caller: &Caller,
        path: &str,
        policy: MutationPolicy,
        work: impl FnOnce(&mut AuditEvent, Option<String>, bool) -> std::result::Result<Value, ApiFailure>,
    ) -> Result<(u16, Value)> {
        self.check_host(input)?;
        let id = input.request_id()?;
        let body = Value::Object(input.0.clone());
        let clock = self.clock.as_ref();
        let exempt = matches!(policy, MutationPolicy::Safety(_));
        let started = {
            let mut state = lock(&self.state);
            let outcome = state.db_mut().begin_request_with_job_for_policy(
                Request {
                    id,
                    caller: &caller.id,
                    host: &self.host_id,
                    operation: path,
                    body: &body,
                },
                RequestRetention::default(),
                clock,
                self.random,
                exempt,
            );
            if let Ok(BeginRequestJob::Recorded(ref job)) = outcome {
                state.publish(job);
            }
            outcome
        };
        let (precreated_job, request_recorded) = match started {
            Ok(BeginRequestJob::Finished(stored)) => return stored_result(stored),
            Ok(BeginRequestJob::Running) => {
                return Err(error(
                    ErrorCode::RequestInProgress,
                    "The request already started and its result is unavailable",
                ))
            }
            Ok(BeginRequestJob::Recorded(job)) => {
                if policy == MutationPolicy::Privileged {
                    engine.settle_notice("host-state-full");
                }
                (Some(job.id), true)
            }
            Err(why) if safety_state_failure(policy, path, &why) => (None, false),
            Err(why) => {
                if why.code == ErrorCode::StateFull && policy == MutationPolicy::Privileged {
                    self.emit_state_full_notice(engine, &why.message);
                }
                return Err(why);
            }
        };
        let mut event = self.request_event(id, caller);
        let outcome = work(&mut event, precreated_job.clone(), request_recorded);
        if outcome.is_err() {
            // If work failed before start_job/run_job finalized the pre-created job, mark it Failed now.
            if let Some(job_id) = precreated_job.as_deref() {
                let mut state = lock(&self.state);
                if state
                    .db()
                    .job(job_id)
                    .is_ok_and(|job| matches!(job.state, JobState::Accepted | JobState::Running | JobState::WaitingForDecision))
                {
                    let _ = state.finish_job(job_id, JobState::Failed, clock);
                }
            }
        }
        let (status, mut body) = match outcome {
            Ok(value) => (ACCEPTED, value),
            Err(failure) => failure.into_reply(),
        };
        if request_recorded {
            match lock(&self.state).db_mut().finish_request(id, &json!([status, body]), clock) {
                Ok(result) => return stored_result(result),
                Err(why) if safety_state_failure(policy, path, &why) => {}
                Err(why) => return Err(why),
            }
        }
        if status == ACCEPTED {
            warn_state(&mut body);
        }
        Ok((status, body))
    }

    fn request_event(&self, id: &str, caller: &Caller) -> AuditEvent {
        AuditEvent {
            request_id: Some(id.into()),
            caller_kind: caller.kind.into(),
            caller_id: caller.id.clone(),
            client_address: caller.address.map(|address| address.to_string()),
            host_id: self.host_id.clone(),
            ..AuditEvent::default()
        }
    }

    fn start_stop(
        &self,
        event: &mut AuditEvent,
        policy: MutationPolicy,
        precreated_job: Option<String>,
        request_recorded: bool,
        auth: Option<(crate::engine::RestartAuth, Arc<Mutex<Option<String>>>)>,
        reserve: impl FnOnce() -> std::result::Result<stops::Run, String>,
    ) -> Result<Value> {
        let mut state = lock(&self.state);
        let (id, unrecorded) = self.start_job(&mut state, event, policy, precreated_job, request_recorded, true)?;
        let clock = self.clock.as_ref();
        let stop = match reserve() {
            Ok(stop) => stop,
            Err(why) => {
                if let Some(id) = &event.job_id {
                    let failed = state.transition(id, JobState::Failed, clock);
                    if let Err(why) = failed {
                        if !safety_state_failure(policy, &event.operation, &why) {
                            return Err(why);
                        }
                    }
                }
                state.audit_result(clock, event, AuditOutcome::Failed);
                return Err(error(ErrorCode::OperationRefused, why));
            }
        };
        let tracked = match auth {
            Some((auth, denied)) => stops::TrackedStop::new(stop, event.clone()).with_auth(auth, denied),
            None => stops::TrackedStop::new(stop, event.clone()),
        };
        state.stops.push(tracked);
        Ok(job_reply(json!({}), id.as_deref(), unrecorded))
    }

    fn run_job(
        &self,
        event: &mut AuditEvent,
        policy: MutationPolicy,
        precreated_job: Option<String>,
        request_recorded: bool,
        work: impl FnOnce() -> Result<Value>,
    ) -> Result<Value> {
        match self.run_job_with_failure(event, policy, precreated_job, request_recorded, |_| {
            work().map_err(ApiFailure::from)
        }) {
            Ok(value) => Ok(value),
            Err(ApiFailure::Error(err)) => Err(err),
            Err(ApiFailure::Conflict(_)) => Err(error(ErrorCode::RevisionConflict, "Settings changed since editing began")),
        }
    }

    fn run_job_with_failure(
        &self,
        event: &mut AuditEvent,
        policy: MutationPolicy,
        precreated_job: Option<String>,
        request_recorded: bool,
        work: impl FnOnce(&mut AuditEvent) -> std::result::Result<Value, ApiFailure>,
    ) -> std::result::Result<Value, ApiFailure> {
        let (id, unrecorded) = {
            let mut state = lock(&self.state);
            self.start_job(&mut state, event, policy, precreated_job, request_recorded, false)?
        };
        let result = work(event);
        let mut state = lock(&self.state);
        let clock = self.clock.as_ref();
        // Work that sent a game command it could not verify says so with `jobState: unknown`.
        let (next, audit) = match &result {
            Ok(value) if value["jobState"] == "unknown" => (JobState::Unknown, AuditOutcome::Unknown),
            Ok(_) => (JobState::Succeeded, AuditOutcome::Succeeded),
            Err(_) => (JobState::Failed, AuditOutcome::Failed),
        };
        let finished = event.job_id.as_deref().map_or(Ok(()), |id| state.finish_job(id, next, clock));
        let safety_write_failed = finished
            .as_ref()
            .err()
            .is_some_and(|why| safety_state_failure(policy, &event.operation, why));
        if safety_write_failed {
            state.defer_safety_write(clock, event, policy, unrecorded);
        }
        state.audit_result(clock, event, audit);
        let id = if safety_write_failed {
            None
        } else {
            finished?;
            id
        };
        Ok(job_reply(result?, id.as_deref(), unrecorded))
    }

    fn start_job(
        &self,
        state: &mut ApiState,
        event: &mut AuditEvent,
        policy: MutationPolicy,
        precreated_job: Option<String>,
        request_recorded: bool,
        cancellable: bool,
    ) -> Result<(Option<String>, bool)> {
        let clock = self.clock.as_ref();
        if let Some(job_id) = precreated_job {
            event.job_id = Some(job_id);
        } else if request_recorded {
            match state.db_mut().create_job(&self.host_id, clock, self.random) {
                Ok(job) => {
                    event.job_id = Some(job.id.clone());
                    state.publish(&job);
                }
                Err(why) if safety_state_failure(policy, &event.operation, &why) => {}
                Err(why) => return Err(why),
            }
        }
        let unrecorded = match state.audit_start(clock, event, policy) {
            Ok(unrecorded) => unrecorded,
            Err(why) => {
                if let Some(id) = &event.job_id {
                    state.transition(id, JobState::Failed, clock)?;
                }
                return Err(why);
            }
        };
        let Some(id) = &event.job_id else {
            state.defer_safety_write(clock, event, policy, unrecorded);
            return Ok((None, unrecorded));
        };
        let running = (|| {
            if !cancellable {
                state.db_mut().mark_job_not_cancellable(id, clock)?;
            }
            state.transition(id, JobState::Running, clock)
        })();
        match running {
            Ok(()) => Ok((Some(id.clone()), unrecorded)),
            Err(why) if safety_state_failure(policy, &event.operation, &why) => {
                state.defer_safety_write(clock, event, policy, unrecorded);
                Ok((None, unrecorded))
            }
            Err(why) => Err(why),
        }
    }

    fn cancel(&self, engine: &Engine, id: &str, event: &mut AuditEvent) -> Result<Value> {
        let mut state = lock(&self.state);
        let policy = MutationPolicy::Safety(SafetyAction::CancelCountdown);
        let clock = self.clock.as_ref();
        let stop = state.stops.iter().position(|stop| stop.job_id() == Some(id));
        let bulk = stop
            .is_none()
            .then(|| state.lifecycle.iter().position(|item| item.job_id() == Some(id)))
            .flatten();
        let tracked = stop.is_some() || bulk.is_some();
        let job_recorded = match state.job(&self.host_id, id) {
            Ok(job) if job.state == JobState::Cancelled => return Ok(json!({"jobId": id, "job": job})),
            Ok(job) if job.cancellable_now => true,
            Ok(_) => return Err(error(ErrorCode::NotCancellable, "This job cannot be cancelled now")),
            Err(why) if tracked && safety_state_failure(policy, "cancel_countdown", &why) => false,
            Err(why) => return Err(why),
        };
        let not_cancellable = || error(ErrorCode::NotCancellable, "This job cannot be cancelled now");
        if let Some(stop) = stop {
            if !state.stops[stop].run.cancellable(engine) {
                return Err(not_cancellable());
            }
            event.operation = "cancel_job".into();
            event.job_id = Some(id.into());
            let unrecorded = state.audit_start(clock, event, policy)?;
            if !state.stops[stop].run.cancel(engine) {
                state.audit_result(clock, event, AuditOutcome::Failed);
                return Err(not_cancellable());
            }
            return match state.db_mut().cancel_job(id, clock) {
                Ok(job) => {
                    state.publish(&job);
                    state.audit_result(clock, event, AuditOutcome::Cancelled);
                    let original = state.stops.swap_remove(stop);
                    state.audit_result(clock, &original.event, AuditOutcome::Cancelled);
                    Ok(job_reply(json!({"job": job}), job_recorded.then_some(id), unrecorded))
                }
                Err(why) if safety_state_failure(policy, "cancel_countdown", &why) => {
                    state.defer_safety_write(clock, event, policy, unrecorded);
                    state.stops[stop].outcome = Some(JobState::Cancelled);
                    state.audit_result(clock, event, AuditOutcome::Cancelled);
                    Ok(job_reply(json!({}), None, unrecorded))
                }
                Err(why) => {
                    state.audit_result(clock, event, AuditOutcome::Failed);
                    Err(why)
                }
            };
        }
        let bulk = bulk.ok_or_else(not_cancellable)?;
        if !state.lifecycle[bulk].cancellable(engine) {
            return Err(not_cancellable());
        }
        event.operation = "cancel_job".into();
        event.job_id = Some(id.into());
        let unrecorded = state.audit_start(clock, event, policy)?;
        if !state.lifecycle[bulk].cancel(engine) {
            state.audit_result(clock, event, AuditOutcome::Failed);
            return Err(not_cancellable());
        }
        match state.db_mut().cancel_job(id, clock) {
            Ok(job) => {
                state.publish(&job);
                state.audit_result(clock, event, AuditOutcome::Cancelled);
                let original = state.lifecycle.swap_remove(bulk);
                state.audit_result(clock, original.event(), AuditOutcome::Cancelled);
                Ok(job_reply(json!({"job": job}), job_recorded.then_some(id), unrecorded))
            }
            Err(why) if safety_state_failure(policy, "cancel_countdown", &why) => {
                state.defer_safety_write(clock, event, policy, unrecorded);
                state.lifecycle[bulk].set_outcome(JobState::Cancelled);
                state.audit_result(clock, event, AuditOutcome::Cancelled);
                Ok(job_reply(json!({}), None, unrecorded))
            }
            Err(why) => {
                state.audit_result(clock, event, AuditOutcome::Failed);
                Err(why)
            }
        }
    }
}

impl ApiState {
    fn open_db(&mut self, clock: &dyn Clock) -> Result<()> {
        if self.db.is_none() {
            let (mut db, startup) = HostState::open(&self.dir, clock)?;
            // Run observations are local to this process. Jobs left running are unknown on startup.
            db.mark_unfinished_unknown(clock)?;
            if startup.automation_held {
                log::error!("Host state recovery requires administrator confirmation");
            }
            self.db = Some(db);
        }
        Ok(())
    }

    fn db(&self) -> &HostState {
        self.db.as_ref().expect("host state has been opened")
    }

    fn db_mut(&mut self) -> &mut HostState {
        self.db.as_mut().expect("host state has been opened")
    }

    fn job(&self, host: &str, id: &str) -> Result<Job> {
        let job = self.db().job(id)?;
        if job.host_id != host {
            return Err(error(ErrorCode::JobNotFound, "No job has that id on this host").with_fields(["jobId"]));
        }
        Ok(job)
    }

    fn finish_job(&mut self, id: &str, next: JobState, clock: &dyn Clock) -> Result<()> {
        if next == JobState::Succeeded && self.db().job(id)?.state == JobState::Accepted {
            self.transition(id, JobState::Running, clock)?;
        }
        self.transition(id, next, clock)
    }

    fn publish(&mut self, job: &Job) {
        self.events
            .push(StreamId::Jobs, json!({"hostId": job.host_id, "kind": "job", "job": job}));
    }

    fn transition(&mut self, id: &str, next: JobState, clock: &dyn Clock) -> Result<()> {
        let job = self.db_mut().transition_job(id, next, clock)?;
        self.publish(&job);
        Ok(())
    }

    fn audit_start(&mut self, clock: &dyn Clock, event: &AuditEvent, policy: MutationPolicy) -> Result<bool> {
        match self.open_audit(clock) {
            Ok((audit, db)) => audit
                .begin_mutation(db, clock, event.clone(), policy)
                .map(|result| result == StartAudit::Unrecorded),
            Err(why) => {
                if matches!(policy, MutationPolicy::Safety(_)) {
                    log::error!("Host audit unavailable for {}: {why}", event.operation);
                    self.defer_safety_write(clock, event, policy, false);
                    Ok(true)
                } else {
                    Err(why)
                }
            }
        }
    }

    fn open_audit(&mut self, clock: &dyn Clock) -> Result<(&mut AuditLog, &HostState)> {
        let db = self
            .db
            .as_ref()
            .ok_or_else(|| error(ErrorCode::StateUnavailable, "Host state is unavailable"))?;
        if self.audit.is_none() {
            let mut audit = AuditLog::open(&self.dir, db, clock, AuditLimits::default())?;
            for record in self.deferred_audit.drain(..) {
                if record.ordinal.is_none() {
                    audit.enqueue_persisted(db, record);
                }
            }
            self.audit = Some(audit);
        }
        Ok((self.audit.as_mut().expect("audit has been opened"), db))
    }

    fn defer_safety_write(&mut self, clock: &dyn Clock, event: &AuditEvent, policy: MutationPolicy, already_unrecorded: bool) {
        if let (false, MutationPolicy::Safety(action)) = (already_unrecorded, policy) {
            let mut record = Pending::unrecorded(clock.now_ms(), event.clone(), action);
            if let Some(db) = self.db.as_ref() {
                persist_pending_record(db, &mut record);
            }
            match &mut self.audit {
                Some(audit) => audit.enqueue(record),
                None => self.deferred_audit.push(record),
            }
        }
    }

    fn needs_watch(&self) -> bool {
        !self.stops.is_empty()
            || !self.lifecycle.is_empty()
            || !self.backup_jobs.is_empty()
            || !self.deferred_audit.is_empty()
            || self.audit.as_ref().is_some_and(AuditLog::has_pending)
    }

    fn audit_result(&mut self, clock: &dyn Clock, event: &AuditEvent, outcome: AuditOutcome) {
        let result = match (&mut self.audit, &self.db) {
            (Some(audit), Some(db)) => audit.record_result(db, clock, event.clone(), outcome),
            _ => {
                self.deferred_audit.push(Pending {
                    ordinal: None,
                    at_ms: clock.now_ms(),
                    event: event.clone(),
                    outcome,
                });
                Err(error(ErrorCode::AuditUnavailable, "The audit log is not open"))
            }
        };
        if let Err(why) = result {
            log::error!("Could not write host audit result for {}: {why}", event.operation);
        }
    }
}

fn safety_state_failure(policy: MutationPolicy, operation: &str, why: &HostError) -> bool {
    let can_continue = matches!(policy, MutationPolicy::Safety(_))
        && matches!(
            why.code,
            ErrorCode::StateUnavailable | ErrorCode::StateFull | ErrorCode::StateDamaged
        );
    if can_continue {
        log::error!("Host state write unavailable for {operation}: {why}");
    }
    can_continue
}

// Match the web authentication decoder, including omitted padding and unused trailing bits.
fn decode_basic(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut bits, mut count) = (0u16, 0);
    for byte in text.trim_end_matches('=').bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = bits << 6 | u16::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    Some(out)
}

struct Input(Map<String, Value>);

impl Input {
    fn read(body: &str, required: &[&str], optional: &[&str]) -> Result<Self> {
        // Deserialize keys as pairs so duplicated fields are rejected before canonicalizing the body.
        struct Fields(Map<String, Value>);
        impl<'de> serde::de::Visitor<'de> for Fields {
            type Value = Map<String, Value>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object with unique fields")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(mut self, mut entries: A) -> std::result::Result<Self::Value, A::Error> {
                while let Some((key, value)) = entries.next_entry::<String, Value>()? {
                    if self.0.insert(key, value).is_some() {
                        return Err(serde::de::Error::custom("duplicate field"));
                    }
                }
                Ok(self.0)
            }
        }
        use serde::Deserializer;
        let mut parser = serde_json::Deserializer::from_str(body);
        let parsed = parser
            .deserialize_map(Fields(Map::new()))
            .and_then(|value| parser.end().map(|()| value))
            .map_err(|_| error(ErrorCode::InvalidRequest, "Body must be a single JSON object with unique fields"))?;
        let unknown = parsed
            .keys()
            .filter(|key| !required.contains(&key.as_str()) && !optional.contains(&key.as_str()))
            .collect::<Vec<_>>();
        if !unknown.is_empty() {
            return Err(error(ErrorCode::UnknownField, "Request contains unknown fields").with_fields(unknown));
        }
        let missing = required
            .iter()
            .copied()
            .filter(|key| !parsed.contains_key(*key))
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            return Err(error(ErrorCode::InvalidRequest, "Request is missing required fields").with_fields(missing));
        }
        Ok(Self(parsed))
    }

    fn text(&self, field: &str) -> Result<&str> {
        self.0
            .get(field)
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_field(field, "Expected a string"))
    }

    fn request_id(&self) -> Result<&str> {
        let id = self.text("requestId")?;
        if id.is_empty() || id.len() > 128 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')) {
            return Err(invalid_field(
                "requestId",
                "Request id must be 1 to 128 letters, digits, dots, underscores or hyphens",
            ));
        }
        Ok(id)
    }
}

fn error(code: ErrorCode, message: impl Into<String>) -> HostError {
    HostError::new(code, message)
}

fn invalid_field(field: &str, message: &str) -> HostError {
    error(ErrorCode::InvalidRequest, message).with_fields([field])
}

fn job_reply(mut body: Value, id: Option<&str>, unrecorded: bool) -> Value {
    body["jobId"] = json!(id);
    if unrecorded {
        body["warning"] = json!("The action ran while the audit log was unavailable");
    }
    if id.is_none() {
        warn_state(&mut body);
    }
    body
}

fn warn_state(body: &mut Value) {
    const WARNING: &str = "The action ran while host state could not be recorded";
    body["jobId"] = Value::Null;
    body.as_object_mut().expect("job reply object").remove("job");
    match body["warning"].as_str() {
        Some(warning) if !warning.contains(WARNING) => body["warning"] = json!(format!("{WARNING}. {warning}")),
        None => body["warning"] = json!(WARNING),
        _ => {}
    }
}

fn not_found() -> Reply {
    ("404 Not Found", json!({"error": "not found"}))
}

fn stored_result(value: Value) -> Result<(u16, Value)> {
    let status = value[0].as_u64().and_then(|code| u16::try_from(code).ok());
    match status {
        Some(status) if value[1].is_object() => Ok((status, value[1].clone())),
        _ => Err(error(ErrorCode::StateDamaged, "Stored host reply is invalid")),
    }
}

fn refused(error: HostError) -> (u16, Value) {
    use ErrorCode::*;
    // HTTP  | Stable codes
    // 400   | Unknown fields, invalid input or choice
    // 401   | Authentication required (handled before dispatch)
    // 403   | A plan owned by a different caller, host or operation
    // 404   | Unsupported route or missing profile, player, backup, job, plan, question or request
    // 409   | Identity, request binding, revision, plan, job or question conflict
    // 410   | Expired plan
    // 421   | Host API requested over plain loopback (handled before dispatch)
    // 503   | State, schema or audit unavailable
    let status = match error.code {
        UnknownField | InvalidRequest | BadChoice => 400,
        PlanNotYours | PermissionRequired => 403,
        Unsupported | ServerNotFound | BackupNotFound | PlayerNotFound | JobNotFound | PlanNotFound | QuestionNotFound
        | RequestNotFound => 404,
        HostMismatch | RequestIdReused | RequestInProgress | NotCancellable | RevisionConflict | PlanUsed | PlanStale
        | QuestionAnswered | InvalidJobTransition | OperationRefused => 409,
        PlanExpired => 410,
        SchemaTooNew | StateDamaged | AuditUnavailable | StateUnavailable | StateFull => 503,
    };
    let fields: Vec<&str> = error
        .fields
        .iter()
        .map(|field| match field.as_str() {
            "request_id" => "requestId",
            "job_id" => "jobId",
            "question_id" => "questionId",
            "plan_id" => "planId",
            other => other,
        })
        .collect();
    (status, json!({"error": error.code, "message": error.message, "fields": fields}))
}

fn status_line(status: u16) -> &'static str {
    match status {
        200 => "200 OK",
        202 => "202 Accepted",
        400 => "400 Bad Request",
        403 => "403 Forbidden",
        404 => "404 Not Found",
        409 => "409 Conflict",
        410 => "410 Gone",
        503 => "503 Service Unavailable",
        _ => "500 Internal Server Error",
    }
}

/// Resolves the active running map (when running with verified launch options) and effective
/// cluster ID for a server profile. Returns `cluster_id: None` when an active run's launch
/// arguments were guessed and cannot be confirmed, and never exposes raw secrets or paths.
fn active_search_membership(
    server: &crate::config::Server,
    live: Option<&crate::engine::Live>,
    clean: &crate::ipc::Redactor,
) -> (Option<String>, Option<String>) {
    let clean_cluster = |raw: String| -> String {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            String::new()
        } else {
            clean.text(trimmed, 64)
        }
    };
    if let Some(entry) = live.filter(|e| {
        matches!(
            e.state,
            crate::engine::State::Starting | crate::engine::State::Running | crate::engine::State::Stopping
        )
    }) {
        if let Some(active) = crate::engine::active_data_profile(server, entry).ok().flatten() {
            let running_map = (!active.map.trim().is_empty()).then(|| clean.text(active.map.trim(), 256));
            return (running_map, Some(clean_cluster(active.cluster_id)));
        }
        if let Some(binds) = entry.active_binds() {
            if binds.guessed {
                return (None, None);
            }
            let running_map = crate::launch::file_options(&entry.applied_line)
                .map(|(map, _)| map)
                .filter(|map| !map.trim().is_empty())
                .map(|map| clean.text(map.trim(), 256));
            let cluster = crate::launch::cluster_place_of(binds.clone(), server).0;
            return (running_map, Some(clean_cluster(cluster)));
        }
        return (None, None);
    }
    let cluster = crate::launch::cluster_place(server).0;
    (None, Some(clean_cluster(cluster)))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod search_membership_tests {
    use super::*;
    use crate::{
        config::{Config, Server},
        engine::{RunFiles, State},
        host::{TestClock, TestRandom},
        launch::Effective,
        paths::own_dir,
    };

    const AUTH: &str = "Bearer synthetic-search-membership";

    fn with_api(servers: Vec<Server>, test: impl FnOnce(&HostApi<'_>, &Arc<Engine>)) {
        let dir = own_dir("host-api-search-membership");
        let clock = Arc::new(TestClock::new(10_000));
        let random = TestRandom::new(71);
        let api = HostApi::open_with_key(&dir, "membership-host".into(), b"membership-key", &clock, &random, 4).unwrap();
        let engine = Engine::new(
            Config {
                servers,
                no_save: true,
                ..Config::default()
            },
            false,
        );
        test(&api, &engine);
    }

    #[test]
    fn schedules_report_active_map_and_cluster_for_running_servers_and_unknown_for_guessed_runs() {
        let running = Server {
            name: "Island".into(),
            endpoint: "one".into(),
            map: "TheIsland_WP".into(),
            cluster_id: "next-beta".into(),
            rcon_password: "TopSecretRconPassword".into(),
            extra_args: "?ServerAdminPassword=TopSecretRconPassword".into(),
            tool_access: crate::config::WATCH_ONLY,
            ..Server::default()
        };
        let extra_only = Server {
            name: "Scorched".into(),
            endpoint: "two".into(),
            map: "ScorchedEarth_WP".into(),
            cluster_id: String::new(),
            extra_args: "-ClusterID=extra-gamma".into(),
            tool_access: crate::config::WATCH_ONLY,
            ..Server::default()
        };
        let hidden = Server {
            name: "Hidden".into(),
            endpoint: "hidden".into(),
            map: "Aberration_WP".into(),
            cluster_id: "secret-cluster".into(),
            tool_access: 0,
            ..Server::default()
        };
        with_api(vec![running.clone(), extra_only, hidden], |api, engine| {
            // Server "one" is running on Ragnarok_WP in live-alpha, differing from its next-start config.
            {
                let mut live = engine.live();
                live[0].state = State::Running;
                live[0].recovery_run = RunFiles::capture(&running, "Ragnarok_WP?listen -clusterID=live-alpha");
            }

            let (status, body) = api.dispatch_authenticated(engine, "GET", "/api/host/1/profiles", "", Authentication::Legacy(AUTH), None);
            assert_eq!(status, "200 OK");
            assert_eq!(body["schedules"]["one"]["runningMap"], "Ragnarok_WP");
            assert_eq!(body["schedules"]["one"]["clusterId"], "live-alpha");
            assert_eq!(body["schedules"]["two"]["runningMap"], Value::Null);
            assert_eq!(body["schedules"]["two"]["clusterId"], "extra-gamma");
            assert!(
                body["schedules"].get("hidden").is_none(),
                "hidden profile must never appear in schedules"
            );
            assert!(
                !body.to_string().contains("TopSecretRconPassword"),
                "secrets must never leak in profile schedule responses"
            );

            // Guessed/unverified running process reports unknown cluster and no active runningMap override.
            {
                let mut live = engine.live();
                live[0].recovery_run = None;
                live[0].run_binds = Some(Effective {
                    guessed: true,
                    cluster_id: "guessed-cluster".into(),
                    ..Effective::default()
                });
            }
            let (_, guessed_body) =
                api.dispatch_authenticated(engine, "GET", "/api/host/1/profiles", "", Authentication::Legacy(AUTH), None);
            assert_eq!(guessed_body["schedules"]["one"]["runningMap"], Value::Null);
            assert_eq!(guessed_body["schedules"]["one"]["clusterId"], Value::Null);

            // Stopping server "one" switches back to effective next-start config, and clearing extra_args unclusters "two".
            {
                let mut live = engine.live();
                live[0].state = State::Stopped;
                live[0].run_binds = None;
            }
            engine.config().servers[1].extra_args.clear();
            let (_, stopped_body) =
                api.dispatch_authenticated(engine, "GET", "/api/host/1/profiles", "", Authentication::Legacy(AUTH), None);
            assert_eq!(stopped_body["schedules"]["one"]["runningMap"], Value::Null);
            assert_eq!(stopped_body["schedules"]["one"]["clusterId"], "next-beta");
            assert_eq!(stopped_body["schedules"]["two"]["clusterId"], "");
        });
    }
}
