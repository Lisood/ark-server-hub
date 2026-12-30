#[path = "../catalogue.rs"]
mod catalogue;
#[path = "../mcp.rs"]
mod mcp;
#[path = "../mcp_settings.rs"]
mod mcp_settings;
#[path = "../pipe_client.rs"]
mod pipe_client;
#[cfg(windows)]
#[path = "../pipe_name.rs"]
mod pipe_name;
#[cfg(target_os = "linux")]
#[path = "../hubctl_secrets.rs"]
mod secrets;

use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::process::ExitCode;
#[cfg(windows)]
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
#[cfg(any(windows, test))]
use std::time::Instant;

use ark_server_hub::host_client;
use serde_json::{json, Value};

use catalogue::{Tool, TOOLS};
use mcp::{ClientError, Incoming, PipeReply, Progress, Sink, Transport};
use mcp_settings::{mcp_settings, mcp_settings_with};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const CLIENT: &str = concat!("arkhub ", env!("CARGO_PKG_VERSION"));
const BUILD_ID: &str = concat!("ark-server-hub-build-id=", env!("HUB_GIT_HASH"), ";");
/// Between the calls `--all` makes, keeping one client under the hub's 10 reads a second.
const ALL_SPACING: Duration = Duration::from_millis(125);
/// Between the changes `--all` makes over more than 20 servers, keeping under the hub's 20 a minute.
const POST_SPACING: Duration = Duration::from_millis(3100);
const CONFIG_CLIENTS: [&str; 5] = ["claude-desktop", "claude-code", "cursor", "vscode", "codex"];
const ALL_RISKY: &str = "Risky commands and zero-minute stops can't use --all. Name one server.";
const START_ON_LINUX: &str = "--start is unavailable on Linux. Use systemctl start ark-server-hub.";
const CAPABILITIES: &str = "/api/host/capabilities";
const IDENTITY: &str = "/api/host/1/identity";
const HOST_STATUS: &str = "/api/v1/status";
const OPERATOR_KEYS: &str = "/api/host/1/operator-keys";
const PROFILES: &str = "/api/host/1/profiles";
const FACTS: &str = "/api/host/1/facts";
const FOLDERS: &str = "/api/host/1/folders";
use host_client::KEY_SETS;
const LOCAL_IDENTITY: &str = "Get identity from the local Linux socket or run hubctl identity over SSH.";

#[derive(Default)]
struct Options {
    json: bool,
    yes: bool,
    all: bool,
    start: bool,
    follow: bool,
    remote: bool,
}

#[derive(Clone)]
struct RemoteOptions {
    address: String,
    trust: Option<String>,
}

struct Run {
    tool: &'static Tool,
    args: Value,
    options: Options,
}

enum Cli {
    Help(Option<&'static Tool>),
    Version,
    Mcp(Option<RemoteOptions>),
    Config(String, Option<RemoteOptions>),
    Run(Run),
    Remote(Run, RemoteOptions),
    HostRead(HostRead, bool, Option<RemoteOptions>),
    HostAction(HostAction, bool, Option<RemoteOptions>),
    KeyCreate(KeyOptions),
    Key(KeyAction, bool),
    ProfileRename(ProfileRenameOptions, bool),
    ProfileEdit(ProfileEditOptions, bool),
    HostMods(HostMods),
    HostBackup(HostBackupCommand),
    HostPlayers(HostPlayers),
    HostFiles(HostFilesCommand),
    HostTransfer(HostTransferCommand),
    #[cfg(target_os = "linux")]
    Secrets(secrets::Command),
    #[cfg(target_os = "linux")]
    Doctor(bool),
    #[cfg(target_os = "linux")]
    Game {
        id: String,
        stop: bool,
    },
    Verify(VerifyOptions),
}

/// `verify <archive> [--sums FILE] [--signature FILE]`: checks a downloaded release on this machine, with no Hub.
#[derive(Debug, PartialEq)]
struct VerifyOptions {
    archive: std::path::PathBuf,
    sums: Option<std::path::PathBuf>,
    signature: Option<std::path::PathBuf>,
}

struct HostFilesCommand {
    action: HostFilesAction,
    profile_id: String,
    json: bool,
    yes: bool,
    confirm: Option<String>,
    request_id: Option<String>,
    remote: Option<RemoteOptions>,
}

enum HostFilesAction {
    IniRead {
        file: Option<String>,
    },
    IniEdit {
        file: String,
        content: Option<String>,
        content_file: Option<String>,
        edits: Vec<Value>,
        base_revision: Option<String>,
        force: bool,
    },
    Folder {
        folder: String,
        base_revision: Option<String>,
    },
    Copy {
        name: String,
        folder: String,
        with_files: bool,
    },
    SettingsCopy {
        target_profile_id: String,
    },
    Move {
        folder: String,
    },
    Remove {
        delete_files: bool,
    },
    /// The host's folders: its roots and the Hub's own folders, or the subfolders of `path`.
    Folders {
        path: Option<String>,
    },
    /// Adds servers already on the host: an install folder, or ArkASM's or ASADedicatedManager's.
    Import {
        kind: String,
        folder: String,
        name: Option<String>,
        servers: bool,
    },
    ImportFiles {
        folder: String,
        without_saves: bool,
    },
}

impl HostFilesAction {
    fn operation(&self) -> &'static str {
        match self {
            Self::IniRead { .. } => "iniRead",
            Self::IniEdit { .. } => "iniEdit",
            Self::Folder { .. } => "profileFolder",
            Self::Copy { .. } => "profileCopy",
            Self::SettingsCopy { .. } => "settingsCopy",
            Self::Move { .. } => "profileMove",
            Self::Remove { .. } => "profileRemove",
            Self::Folders { .. } => "folders",
            Self::Import { .. } => "profileImport",
            Self::ImportFiles { .. } => "profileImportFiles",
        }
    }
}

struct HostTransferCommand {
    action: HostTransferAction,
    json: bool,
    request_id: Option<String>,
    remote: Option<RemoteOptions>,
}

enum HostTransferAction {
    List,
    Status {
        transfer_id: String,
    },
    Start {
        profile_id: String,
        purpose: String,
        file: Option<String>,
        length: Option<u64>,
        sha256: Option<String>,
        base_revision: Option<String>,
    },
    Upload {
        profile_id: String,
        purpose: String,
        file: String,
        chunk_size: usize,
        base_revision: Option<String>,
        transfer_id: Option<String>,
    },
    Finalize {
        transfer_id: String,
    },
    Cancel {
        transfer_id: String,
    },
}

struct HostBackupCommand {
    action: HostBackupAction,
    profile_id: String,
    json: bool,
    yes: bool,
    confirm: Option<String>,
    remote: Option<RemoteOptions>,
}

impl HostBackupAction {
    fn operation(&self) -> &'static str {
        match self {
            Self::List => "backups",
            Self::Download { .. } => "backupDownload",
            Self::Create { .. } => "backupCreate",
            Self::Search { .. } => "backupPlayerSearch",
            Self::Restore { .. } => "backupRestore",
            Self::UndoRestore => "backupUndoRestore",
            Self::Wipe => "wipe",
            Self::Prune => "backupPrune",
            Self::Cancel => "backupCancel",
            Self::KeepWorld => "backupKeepWorld",
            Self::SideList { player: true } => "playerBackups",
            Self::SideList { player: false } => "settingsBackups",
            Self::SettingsNow => "settingsBackupCreate",
            Self::SideChange {
                player: true,
                restore: true,
                ..
            } => "playerBackupRestore",
            Self::SideChange {
                player: true,
                restore: false,
                ..
            } => "playerBackupDelete",
            Self::SideChange {
                player: false,
                restore: true,
                ..
            } => "settingsBackupRestore",
            Self::SideChange {
                player: false,
                restore: false,
                ..
            } => "settingsBackupDelete",
            Self::Folder { .. } => "backupFolderMove",
        }
    }
}

enum HostBackupAction {
    List,
    Download {
        file: String,
        output: String,
    },
    Create {
        kind: String,
    },
    Search {
        query: String,
        limit: Option<u64>,
    },
    Restore {
        file: String,
        scope: String,
        target: Option<String>,
        allow_other_owner: bool,
    },
    UndoRestore,
    Wipe,
    Prune,
    /// Takes the server's waiting backup out of the line.
    Cancel,
    /// Answers that the world was started over, after the host's preview.
    KeepWorld,
    /// The player profile backups (`player`) or settings file backups.
    SideList {
        player: bool,
    },
    /// A settings file backup now.
    SettingsNow,
    /// Restores or deletes one player profile or settings file backup, after the host's preview.
    SideChange {
        player: bool,
        restore: bool,
        file: String,
    },
    /// Moves the server's backups to another folder, after the host's preview.
    Folder {
        folder: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BulkKind {
    Stop,
    Restart,
    Update,
    /// Force stops every server, or those of a cluster.
    KillAll,
}

impl BulkKind {
    fn segment(self) -> &'static str {
        match self {
            Self::Stop => "stop-all",
            Self::Restart => "restart-all",
            Self::Update => "update-all",
            Self::KillAll => "kill-all",
        }
    }

    fn operation(self) -> &'static str {
        match self {
            Self::Stop => "bulkStopAll",
            Self::Restart => "bulkRestartAll",
            Self::Update => "bulkUpdateAll",
            Self::KillAll => "bulkKillAll",
        }
    }

    fn needs_minutes(self) -> bool {
        matches!(self, Self::Stop | Self::Restart)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum HostAction {
    Start {
        id: String,
    },
    Update {
        id: String,
        validate: bool,
        /// Confirms an update that restarts the running server with no warning.
        yes: bool,
    },
    Stop {
        id: String,
        minutes: Option<u64>,
        reason: Option<String>,
        yes: bool,
    },
    Restart {
        id: String,
        minutes: Option<u64>,
        reason: Option<String>,
        yes: bool,
    },
    Bulk {
        op: BulkKind,
        cluster: Option<String>,
        minutes: Option<u64>,
        reason: Option<String>,
        update: bool,
        /// Update all updates one installation before the others.
        one_first: bool,
        yes: bool,
        confirm: Option<String>,
    },
    CheckFix {
        id: String,
        check_id: String,
        minutes: Option<u64>,
        reason: Option<String>,
        yes: bool,
        confirm: Option<String>,
        confirm_group: bool,
    },
    Kill {
        id: String,
        yes: bool,
        confirm: Option<String>,
    },
    /// A full backup of one server, the old `backup <id>` command.
    Backup {
        id: String,
    },
    /// The host's smart checks about one server, with each fix.
    Checks {
        id: String,
    },
    /// Calls off a server's countdown or queued restart, whoever started it.
    CancelCountdown {
        id: String,
    },
    /// Stops a server's running install or update, whoever started it.
    CancelUpdate {
        id: String,
    },
    /// Takes a server out of the line of waiting starts, updates and restarts.
    CancelQueued {
        id: String,
    },
    /// Drops every waiting `all`, `starts`, `updates`, `restarts` or `countdowns`.
    CancelQueue {
        kind: String,
    },
}

struct HostMods {
    profile_id: String,
    action: ModsAction,
    json: bool,
    yes: bool,
    confirm: Option<String>,
    remote: Option<RemoteOptions>,
}

impl ModsAction {
    fn operation(&self) -> &'static str {
        match self {
            Self::List => "mods",
            Self::Add { .. } => "modAdd",
            Self::Remove { .. } => "modRemove",
            Self::Update { .. } => "modUpdate",
            Self::Copy { .. } => "modCopy",
            Self::Import { .. } => "modImport",
            Self::Destructive(DestructiveModOp::Clean) => "modClean",
            Self::Destructive(DestructiveModOp::Reset) => "modReset",
            Self::Destructive(DestructiveModOp::DeleteCache) => "modDeleteCache",
        }
    }
}

enum ModsAction {
    List,
    Add {
        mods: Vec<u64>,
        base_revision: Option<String>,
        force: bool,
    },
    Remove {
        mods: Option<Vec<u64>>,
        all: bool,
        base_revision: Option<String>,
        force: bool,
    },
    Update {
        set: Option<Value>,
        order: Option<Vec<u64>>,
        sync_targets: Option<Vec<String>>,
        replace: Option<bool>,
        auto_managed_mods: Option<bool>,
        clean_mods_on_start: Option<bool>,
        reset_mods_on_restart: Option<bool>,
        base_revision: Option<String>,
        force: bool,
    },
    Copy {
        target_profile_id: String,
        replace: bool,
        include_passive: bool,
        include_disabled: bool,
        include_dev: bool,
        preview: bool,
        base_revision: Option<String>,
        copy_revision: Option<String>,
        force: bool,
    },
    Import {
        list_file: Option<String>,
        folder: Option<String>,
        replace: bool,
        copy_files: bool,
        preview: bool,
        base_revision: Option<String>,
        force: bool,
    },
    Destructive(DestructiveModOp),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DestructiveModOp {
    Clean,
    Reset,
    DeleteCache,
}

impl DestructiveModOp {
    fn slug(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Reset => "reset",
            Self::DeleteCache => "delete-cache",
        }
    }
}

fn is_host_mods(rest: &[String], linux: bool, remote: bool) -> bool {
    if rest.iter().any(|word| matches!(word.as_str(), "--help" | "-h")) {
        return false;
    }
    match rest.first().map(String::as_str) {
        Some("add" | "remove" | "update" | "copy" | "import" | "clean" | "reset" | "delete-cache") => true,
        Some("edit") => false,
        _ if remote => false,
        _ if !linux => false,
        _ => !rest.iter().any(|word| word == "--all"),
    }
}

fn parse_mod_id_list(text: &str) -> Result<Vec<u64>, String> {
    let trimmed = text.trim();
    if trimmed.starts_with('[') {
        let ids: Vec<u64> = serde_json::from_str(trimmed).map_err(|_| "Expected positive integer mod IDs".to_owned())?;
        if ids.is_empty() || ids.contains(&0) {
            return Err("Expected positive integer mod IDs".into());
        }
        return Ok(ids);
    }
    let mut ids = Vec::new();
    for part in trimmed.split(',') {
        let part = part.trim();
        let id = part
            .parse::<u64>()
            .ok()
            .filter(|id| *id > 0)
            .ok_or_else(|| format!("Invalid mod ID: {part}"))?;
        ids.push(id);
    }
    if ids.is_empty() {
        return Err("Expected at least one positive mod ID".into());
    }
    Ok(ids)
}

fn parse_single_mod_id(text: &str) -> Result<u64, String> {
    text.trim()
        .parse::<u64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| format!("Invalid mod ID: {text}"))
}

fn parse_bool_flag(text: &str, name: &str) -> Result<bool, String> {
    match text {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(format!("{name} must be true or false")),
    }
}

fn next_flag_value<'a>(iter: &mut std::slice::Iter<'a, String>, name: &str) -> Result<&'a str, String> {
    let value = iter.next().ok_or_else(|| format!("Missing value for {name}"))?;
    if value.starts_with("--") {
        return Err(format!("Missing value for {name}"));
    }
    Ok(value.as_str())
}

fn parse_host_mods(words: &[String], remote: Option<RemoteOptions>) -> Result<HostMods, String> {
    let [first, tail @ ..] = words else {
        return Err("Use mods <id> or mods <add|remove|update|copy|import|clean|reset|delete-cache> <id> [options]".into());
    };
    let mut json_out = false;
    let mut yes = false;
    let mut confirm = None;
    match first.as_str() {
        "add" => {
            let mut iter = tail.iter();
            let profile_id = iter
                .next()
                .filter(|id| !id.starts_with('-'))
                .ok_or("Use mods add <id> <mod-id>... [--base-revision REV] [--force] [--json]")?
                .clone();
            let mut mods = Vec::new();
            let mut base_revision = None;
            let mut force = false;
            while let Some(word) = iter.next() {
                match word.as_str() {
                    "--json" => json_out = true,
                    "--force" => force = true,
                    "--base-revision" => base_revision = Some(next_flag_value(&mut iter, "--base-revision")?.to_owned()),
                    "--mods" => mods.extend(parse_mod_id_list(next_flag_value(&mut iter, "--mods")?)?),
                    other if other.starts_with('-') => return Err(format!("Unknown option {other}")),
                    other => mods.extend(parse_mod_id_list(other)?),
                }
            }
            if mods.is_empty() {
                return Err("Supply at least one mod ID to add".into());
            }
            Ok(HostMods {
                profile_id,
                action: ModsAction::Add {
                    mods,
                    base_revision,
                    force,
                },
                json: json_out,
                yes,
                confirm,
                remote,
            })
        }
        "remove" => {
            let mut iter = tail.iter();
            let profile_id = iter
                .next()
                .filter(|id| !id.starts_with('-'))
                .ok_or("Use mods remove <id> (<mod-id>... | --all) [--base-revision REV] [--force] [--json]")?
                .clone();
            let mut mods = Vec::new();
            let mut all = false;
            let mut base_revision = None;
            let mut force = false;
            while let Some(word) = iter.next() {
                match word.as_str() {
                    "--json" => json_out = true,
                    "--force" => force = true,
                    "--all" => all = true,
                    "--base-revision" => base_revision = Some(next_flag_value(&mut iter, "--base-revision")?.to_owned()),
                    "--mods" => mods.extend(parse_mod_id_list(next_flag_value(&mut iter, "--mods")?)?),
                    other if other.starts_with('-') => return Err(format!("Unknown option {other}")),
                    other => mods.extend(parse_mod_id_list(other)?),
                }
            }
            if all != mods.is_empty() {
                return Err("Supply either mod IDs or --all".into());
            }
            Ok(HostMods {
                profile_id,
                action: ModsAction::Remove {
                    mods: (!mods.is_empty()).then_some(mods),
                    all,
                    base_revision,
                    force,
                },
                json: json_out,
                yes,
                confirm,
                remote,
            })
        }
        "update" => {
            let mut iter = tail.iter();
            let profile_id = iter
                .next()
                .filter(|id| !id.starts_with('-'))
                .ok_or("Use mods update <id> [options]")?
                .clone();
            let mut set: Option<Value> = None;
            let mut order = None;
            let mut sync_targets = None;
            let mut replace = None;
            let mut auto_managed_mods = None;
            let mut clean_mods_on_start = None;
            let mut reset_mods_on_restart = None;
            let mut base_revision = None;
            let mut force = false;
            let mut apply_flag = |id: u64, key: &str, value: bool| -> Result<(), String> {
                match &mut set {
                    Some(obj) if obj["id"].as_u64() != Some(id) => {
                        return Err("Flag toggles in one update must name the same mod ID".into());
                    }
                    Some(obj) => obj[key] = json!(value),
                    None => set = Some(json!({"id": id, key: value})),
                }
                Ok(())
            };
            while let Some(word) = iter.next() {
                match word.as_str() {
                    "--json" => json_out = true,
                    "--force" => force = true,
                    "--replace" => replace = Some(true),
                    "--base-revision" => base_revision = Some(next_flag_value(&mut iter, "--base-revision")?.to_owned()),
                    "--disable" => apply_flag(parse_single_mod_id(next_flag_value(&mut iter, "--disable")?)?, "disabled", true)?,
                    "--enable" => apply_flag(parse_single_mod_id(next_flag_value(&mut iter, "--enable")?)?, "disabled", false)?,
                    "--passive" => apply_flag(parse_single_mod_id(next_flag_value(&mut iter, "--passive")?)?, "passive", true)?,
                    "--normal" => apply_flag(parse_single_mod_id(next_flag_value(&mut iter, "--normal")?)?, "passive", false)?,
                    "--dev" => apply_flag(parse_single_mod_id(next_flag_value(&mut iter, "--dev")?)?, "dev", true)?,
                    "--no-dev" => apply_flag(parse_single_mod_id(next_flag_value(&mut iter, "--no-dev")?)?, "dev", false)?,
                    "--order" => order = Some(parse_mod_id_list(next_flag_value(&mut iter, "--order")?)?),
                    "--sync" => {
                        let raw = next_flag_value(&mut iter, "--sync")?;
                        let targets: Vec<String> = raw.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect();
                        if targets.is_empty() {
                            return Err("--sync requires at least one target profile ID".into());
                        }
                        sync_targets = Some(targets);
                    }
                    "--auto-managed" => {
                        auto_managed_mods = Some(parse_bool_flag(next_flag_value(&mut iter, "--auto-managed")?, "--auto-managed")?);
                    }
                    "--clean-on-start" => {
                        clean_mods_on_start = Some(parse_bool_flag(
                            next_flag_value(&mut iter, "--clean-on-start")?,
                            "--clean-on-start",
                        )?);
                    }
                    "--reset-on-restart" => {
                        reset_mods_on_restart = Some(parse_bool_flag(
                            next_flag_value(&mut iter, "--reset-on-restart")?,
                            "--reset-on-restart",
                        )?);
                    }
                    other => return Err(format!("Unknown argument {other}")),
                }
            }
            if replace.is_some() && sync_targets.is_none() {
                return Err("--replace requires --sync".into());
            }
            Ok(HostMods {
                profile_id,
                action: ModsAction::Update {
                    set,
                    order,
                    sync_targets,
                    replace,
                    auto_managed_mods,
                    clean_mods_on_start,
                    reset_mods_on_restart,
                    base_revision,
                    force,
                },
                json: json_out,
                yes,
                confirm,
                remote,
            })
        }
        "copy" => {
            let mut iter = tail.iter();
            let profile_id = iter
                .next()
                .filter(|id| !id.starts_with('-'))
                .ok_or("Use mods copy <from-id> --target <to-id> [--replace] [--no-passive] [--no-disabled] [--no-dev] [--preview] [--copy-revision REV] [--base-revision REV] [--force] [--json]")?
                .clone();
            let mut target_profile_id = None;
            let mut replace = false;
            let mut include_passive = true;
            let mut include_disabled = true;
            let mut include_dev = true;
            let mut preview = false;
            let mut copy_revision = None;
            let mut base_revision = None;
            let mut force = false;
            while let Some(word) = iter.next() {
                match word.as_str() {
                    "--json" => json_out = true,
                    "--target" => {
                        if target_profile_id.is_some() {
                            return Err("Repeated option --target".into());
                        }
                        target_profile_id = Some(next_flag_value(&mut iter, "--target")?.to_owned());
                    }
                    "--replace" => replace = true,
                    "--no-passive" => include_passive = false,
                    "--no-disabled" => include_disabled = false,
                    "--no-dev" => include_dev = false,
                    "--preview" => preview = true,
                    "--force" => force = true,
                    "--copy-revision" => {
                        if copy_revision.is_some() {
                            return Err("Repeated option --copy-revision".into());
                        }
                        copy_revision = Some(next_flag_value(&mut iter, "--copy-revision")?.to_owned());
                    }
                    "--base-revision" => {
                        if base_revision.is_some() {
                            return Err("Repeated option --base-revision".into());
                        }
                        base_revision = Some(next_flag_value(&mut iter, "--base-revision")?.to_owned());
                    }
                    other => return Err(format!("Unknown argument {other}")),
                }
            }
            let target_profile_id = target_profile_id.ok_or("Missing required option --target")?;
            if target_profile_id == profile_id {
                return Err("Cannot copy mods from a profile onto itself".into());
            }
            if replace && !preview && copy_revision.is_none() {
                return Err(
                    "Run with --replace --preview first, then repeat with --replace --copy-revision REV using the returned copyRevision."
                        .into(),
                );
            }
            Ok(HostMods {
                profile_id,
                action: ModsAction::Copy {
                    target_profile_id,
                    replace,
                    include_passive,
                    include_disabled,
                    include_dev,
                    preview,
                    base_revision,
                    copy_revision,
                    force,
                },
                json: json_out,
                yes,
                confirm,
                remote,
            })
        }
        "import" => {
            let mut iter = tail.iter();
            let profile_id = iter
                .next()
                .filter(|id| !id.starts_with('-'))
                .ok_or("Use mods import <id> (--file PATH | --folder PATH) [--replace] [--copy-files] [--preview] [--json]")?
                .clone();
            let mut list_file = None;
            let mut folder = None;
            let mut replace = false;
            let mut copy_files = false;
            let mut preview = false;
            let mut base_revision = None;
            let mut force = false;
            while let Some(word) = iter.next() {
                match word.as_str() {
                    "--json" => json_out = true,
                    "--replace" => replace = true,
                    "--copy-files" => copy_files = true,
                    "--preview" => preview = true,
                    "--force" => force = true,
                    "--base-revision" => base_revision = Some(next_flag_value(&mut iter, "--base-revision")?.to_owned()),
                    "--file" => list_file = Some(next_flag_value(&mut iter, "--file")?.to_owned()),
                    "--folder" => folder = Some(next_flag_value(&mut iter, "--folder")?.to_owned()),
                    other => return Err(format!("Unknown argument {other}")),
                }
            }
            if list_file.is_some() == folder.is_some() {
                return Err("Supply exactly one of --file or --folder".into());
            }
            if copy_files && list_file.is_some() {
                return Err("--copy-files is only valid with --folder".into());
            }
            Ok(HostMods {
                profile_id,
                action: ModsAction::Import {
                    list_file,
                    folder,
                    replace,
                    copy_files,
                    preview,
                    base_revision,
                    force,
                },
                json: json_out,
                yes,
                confirm,
                remote,
            })
        }
        "clean" | "reset" | "delete-cache" => {
            let op = match first.as_str() {
                "clean" => DestructiveModOp::Clean,
                "reset" => DestructiveModOp::Reset,
                _ => DestructiveModOp::DeleteCache,
            };
            let mut iter = tail.iter();
            let profile_id = iter
                .next()
                .filter(|id| !id.starts_with('-'))
                .ok_or_else(|| format!("Use mods {} <id> [--yes --confirm <id-or-name>] [--json]", op.slug()))?
                .clone();
            while let Some(word) = iter.next() {
                match word.as_str() {
                    "--json" => json_out = true,
                    "--yes" => yes = true,
                    "--confirm" => confirm = Some(next_flag_value(&mut iter, "--confirm")?.to_owned()),
                    other => return Err(format!("Unknown argument {other}")),
                }
            }
            Ok(HostMods {
                profile_id,
                action: ModsAction::Destructive(op),
                json: json_out,
                yes,
                confirm,
                remote,
            })
        }
        other if other.starts_with('-') => Err("Missing server id for mods".into()),
        profile_id => {
            for word in tail {
                match word.as_str() {
                    "--json" => json_out = true,
                    other => return Err(format!("Unknown argument {other}")),
                }
            }
            Ok(HostMods {
                profile_id: profile_id.to_owned(),
                action: ModsAction::List,
                json: json_out,
                yes,
                confirm,
                remote,
            })
        }
    }
}

#[derive(Clone, Copy)]
enum HostRead {
    Version,
    Capabilities,
    Identity,
    Status,
    /// The host's name, addresses and cores, as its Launch page shows them.
    Facts,
}

/// A player, RCON or log command sent over `/api/host/1/`. `legacy` is the same command for a Hub
/// that predates these routes, which then serves it over `/api/v1`.
struct HostPlayers {
    profile_id: String,
    action: PlayersAction,
    json: bool,
    yes: bool,
    remote: Option<RemoteOptions>,
    legacy: Option<Run>,
}

#[derive(Debug, PartialEq)]
enum PlayersAction {
    List,
    Kick {
        player: String,
    },
    Ban {
        player: String,
    },
    Unban {
        player: String,
    },
    Message {
        kind: &'static str,
        text: String,
        player: Option<String>,
    },
    Whitelist,
    WhitelistEdit {
        add: Vec<String>,
        remove: Vec<String>,
    },
    Bans,
    BansEdit {
        add: Vec<String>,
        remove: Vec<String>,
    },
    Admins,
    AdminsEdit(Value),
    Rcon {
        command: String,
    },
    Logs {
        query: String,
    },
    /// Everyone the server has seen, newest first.
    History,
}

impl PlayersAction {
    fn operation(&self) -> &'static str {
        match self {
            Self::List => "players",
            Self::Kick { .. } => "playerKick",
            Self::Ban { .. } => "playerBan",
            Self::Unban { .. } => "playerUnban",
            Self::Message { .. } => "playerMessage",
            Self::Whitelist => "playerWhitelist",
            Self::WhitelistEdit { .. } => "playerWhitelistEdit",
            Self::Bans => "bans",
            Self::BansEdit { .. } => "bansEdit",
            Self::Admins => "admins",
            Self::AdminsEdit(_) => "adminsEdit",
            Self::Rcon { .. } => "rcon",
            Self::Logs { .. } => "logs",
            Self::History => "playerHistory",
        }
    }

    /// A console command other than SaveWorld can do anything, so it is confirmed like `/api/v1` rcon.
    fn risky(&self) -> bool {
        matches!(self, Self::Rcon { command } if !command.trim().eq_ignore_ascii_case("saveworld"))
    }

    /// The path under the profile, and a POST body without hostId and requestId (None for a read).
    fn request(&self) -> (String, Option<Value>) {
        let post = |segment: &str, body: Value| (segment.to_owned(), Some(body));
        let lists = |add: &[String], remove: &[String]| {
            let mut body = json!({});
            if !add.is_empty() {
                body["add"] = json!(add);
            }
            if !remove.is_empty() {
                body["remove"] = json!(remove);
            }
            body
        };
        match self {
            Self::List => ("players".into(), None),
            Self::Kick { player } => post("players/kick", json!({"playerId": player})),
            Self::Ban { player } => post("players/ban", json!({"playerId": player})),
            Self::Unban { player } => post("players/unban", json!({"playerId": player})),
            Self::Message { kind, text, player } => {
                let mut body = json!({"kind": kind, "text": text});
                if let Some(player) = player {
                    body["playerId"] = json!(player);
                }
                post("players/message", body)
            }
            Self::Whitelist => ("players/whitelist".into(), None),
            Self::WhitelistEdit { add, remove } => post("players/whitelist", lists(add, remove)),
            Self::Bans => ("bans".into(), None),
            Self::BansEdit { add, remove } => post("bans", lists(add, remove)),
            Self::Admins => ("admins".into(), None),
            Self::AdminsEdit(body) => post("admins", body.clone()),
            Self::Rcon { command } => post("rcon", json!({"command": command})),
            Self::Logs { query } if query.is_empty() => ("logs".into(), None),
            Self::Logs { query } => (format!("logs?{query}"), None),
            Self::History => ("players/history".into(), None),
        }
    }
}

struct KeyOptions {
    sets: Vec<String>,
    days: u64,
    label: Option<String>,
}

/// Operator key commands after creation. They use the local Linux socket only.
enum KeyAction {
    List,
    Revoke { id: String },
    Rotate { id: String, days: Option<u64> },
}

struct ProfileRenameOptions {
    id: String,
    name: String,
    base_revision: Option<String>,
    old_name: Option<String>,
    request_id: Option<String>,
    remote: Option<RemoteOptions>,
}

struct ProfileEditOptions {
    id: String,
    group: Option<String>,
    base_revision: Option<String>,
    sets: Vec<(String, String, bool)>,
    set_files: Vec<(String, String)>,
    unsets: Vec<String>,
    bases: Vec<(String, String, bool)>,
    revisions_json: Option<Value>,
    revisions_stdin: bool,
    request_id: Option<String>,
    remote: Option<RemoteOptions>,
}

fn parse_key_value(raw: &str, flag: &str) -> Result<(String, String), String> {
    let Some((key, value)) = raw.split_once('=') else {
        return Err(format!("{flag} expects FIELD=VALUE"));
    };
    if key.is_empty() {
        return Err(format!("{flag} expects a non-empty field name"));
    }
    Ok((key.to_owned(), value.to_owned()))
}

fn parse_profile(words: &[String], remote: Option<RemoteOptions>) -> Result<Cli, String> {
    match words {
        [verb, id, rest @ ..] if verb == "rename" => parse_profile_rename(id, rest, remote),
        [verb, id, rest @ ..] if verb == "edit" => parse_profile_edit(id, rest, remote),
        _ => Err(
            "Use profile rename <id> --name <new> [--base-revision REV] [--old-name OLD] [--json] or profile edit <id> --group <group> --set FIELD=VAL [--json]".into(),
        ),
    }
}

fn parse_profile_rename(id: &str, flags: &[String], remote: Option<RemoteOptions>) -> Result<Cli, String> {
    let usage = "Use profile rename <id> --name <new> [--base-revision REV] [--old-name OLD] [--request-id ID] [--json]";
    if id.is_empty() || id.starts_with('-') {
        return Err(usage.into());
    }
    let mut name = None;
    let mut base_revision = None;
    let mut old_name = None;
    let mut request_id = None;
    let mut json_out = false;
    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--json" => {
                json_out = true;
                i += 1;
            }
            flag @ ("--name" | "--base-revision" | "--old-name" | "--request-id") => {
                let value = flags.get(i + 1).ok_or_else(|| format!("Missing value for {flag}"))?;
                if value.starts_with("--") {
                    return Err(format!("Missing value for {flag}"));
                }
                match flag {
                    "--name" if name.is_none() => name = Some(value.clone()),
                    "--base-revision" if base_revision.is_none() => base_revision = Some(value.clone()),
                    "--old-name" if old_name.is_none() => old_name = Some(value.clone()),
                    "--request-id" if request_id.is_none() => request_id = Some(value.clone()),
                    _ => return Err(format!("Repeated option {flag}")),
                }
                i += 2;
            }
            other => return Err(format!("Unknown option {other}. {usage}")),
        }
    }
    let name = name.filter(|n| !n.trim().is_empty()).ok_or_else(|| usage.to_owned())?;
    Ok(Cli::ProfileRename(
        ProfileRenameOptions {
            id: id.to_owned(),
            name,
            base_revision,
            old_name,
            request_id,
            remote,
        },
        json_out,
    ))
}

fn parse_profile_edit(id: &str, flags: &[String], remote: Option<RemoteOptions>) -> Result<Cli, String> {
    let usage = "Use profile edit <id> --group <group> (--set FIELD=VAL | --set-file FIELD=PATH | --set-json FIELD=JSON | --unset FIELD)... [--base FIELD=VAL]... [--base-revision REV] [--revisions JSON|-] [--request-id ID] [--json]";
    if id.is_empty() || id.starts_with('-') {
        return Err(usage.into());
    }
    let mut group = None;
    let mut base_revision = None;
    let mut sets = Vec::new();
    let mut set_files = Vec::new();
    let mut unsets = Vec::new();
    let mut bases = Vec::new();
    let mut revisions_json = None;
    let mut revisions_stdin = false;
    let mut request_id = None;
    let mut json_out = false;
    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--json" => {
                json_out = true;
                i += 1;
            }
            flag @ ("--group" | "--base-revision" | "--set" | "--set-file" | "--set-json" | "--unset" | "--base" | "--base-json"
            | "--revisions" | "--request-id") => {
                let value = flags.get(i + 1).ok_or_else(|| format!("Missing value for {flag}"))?;
                if value.starts_with("--") {
                    return Err(format!("Missing value for {flag}"));
                }
                match flag {
                    "--group" if group.is_none() => group = Some(value.clone()),
                    "--base-revision" if base_revision.is_none() => base_revision = Some(value.clone()),
                    "--request-id" if request_id.is_none() => request_id = Some(value.clone()),
                    "--revisions" if revisions_json.is_none() && !revisions_stdin => {
                        if value == "-" {
                            revisions_stdin = true;
                        } else {
                            let parsed: Value = serde_json::from_str(value).map_err(|e| format!("--revisions: {e}"))?;
                            if !parsed.is_object() {
                                return Err("--revisions must be a JSON object".into());
                            }
                            revisions_json = Some(parsed);
                        }
                    }
                    "--set" => {
                        let (k, v) = parse_key_value(value, "--set")?;
                        sets.push((k, v, false));
                    }
                    "--set-file" => {
                        let (k, v) = parse_key_value(value, "--set-file")?;
                        if v.is_empty() {
                            return Err("--set-file expects FIELD=PATH".into());
                        }
                        set_files.push((k, v));
                    }
                    "--set-json" => {
                        let (k, v) = parse_key_value(value, "--set-json")?;
                        sets.push((k, v, true));
                    }
                    "--unset" => unsets.push(value.clone()),
                    "--base" => {
                        let (k, v) = parse_key_value(value, "--base")?;
                        bases.push((k, v, false));
                    }
                    "--base-json" => {
                        let (k, v) = parse_key_value(value, "--base-json")?;
                        bases.push((k, v, true));
                    }
                    _ => return Err(format!("Repeated option {flag}")),
                }
                i += 2;
            }
            other => return Err(format!("Unknown option {other}. {usage}")),
        }
    }
    if revisions_json.is_some() || revisions_stdin {
        if group.is_some()
            || base_revision.is_some()
            || !sets.is_empty()
            || !set_files.is_empty()
            || !unsets.is_empty()
            || !bases.is_empty()
        {
            return Err("Use either --revisions or --group/--set/--set-file/--unset, not both".into());
        }
    } else if group.is_none() || (sets.is_empty() && set_files.is_empty() && unsets.is_empty()) {
        return Err(usage.into());
    }
    Ok(Cli::ProfileEdit(
        ProfileEditOptions {
            id: id.to_owned(),
            group,
            base_revision,
            sets,
            set_files,
            unsets,
            bases,
            revisions_json,
            revisions_stdin,
            request_id,
            remote,
        },
        json_out,
    ))
}

fn parse_key(words: &[String]) -> Result<Cli, String> {
    let usage = "Use key list [--json], key revoke <id> [--json] or key rotate <id> [--days N]";
    let (action, flags) = match words {
        [verb, ..] if verb == "create" => return parse_key_create(words).map(Cli::KeyCreate),
        [verb, flags @ ..] if verb == "list" => (KeyAction::List, flags),
        [verb, id, flags @ ..] if verb == "revoke" && !id.starts_with('-') => (KeyAction::Revoke { id: id.clone() }, flags),
        [verb, id, flags @ ..] if verb == "rotate" && !id.starts_with('-') => (
            KeyAction::Rotate {
                id: id.clone(),
                days: None,
            },
            flags,
        ),
        [verb, ..] if matches!(verb.as_str(), "list" | "revoke" | "rotate") => return Err(usage.into()),
        _ => return parse_key_create(words).map(Cli::KeyCreate),
    };
    let (action, json) = match (action, flags) {
        (action, []) => (action, false),
        (KeyAction::Rotate { id, .. }, [flag, days]) if flag == "--days" => {
            let days = days
                .parse()
                .ok()
                .filter(|days| (1..=365).contains(days))
                .ok_or("--days must be an integer from 1 to 365")?;
            (KeyAction::Rotate { id, days: Some(days) }, false)
        }
        // The new token is printed alone, so rotate has no JSON form.
        (action @ (KeyAction::List | KeyAction::Revoke { .. }), [flag]) if flag == "--json" => (action, true),
        _ => return Err(usage.into()),
    };
    Ok(Cli::Key(action, json))
}

fn parse_key_create(words: &[String]) -> Result<KeyOptions, String> {
    let usage = "Use key create --sets read[,operate,...] --days N [--label TEXT]";
    let [verb, flags @ ..] = words else { return Err(usage.into()) };
    if verb != "create" || !flags.len().is_multiple_of(2) {
        return Err(usage.into());
    }
    let mut sets = None;
    let mut days = None;
    let mut label = None;
    for pair in flags.chunks_exact(2) {
        let value = &pair[1];
        if value.starts_with("--") {
            return Err(usage.into());
        }
        match pair[0].as_str() {
            "--sets" if sets.is_none() => {
                let mut selected = Vec::new();
                for set in value.split(',') {
                    if !KEY_SETS.contains(&set) || selected.iter().any(|entry| entry == set) {
                        return Err(format!("--sets must list distinct values from {}", KEY_SETS.join(", ")));
                    }
                    selected.push(set.to_owned());
                }
                sets = Some(selected);
            }
            "--days" if days.is_none() => {
                days = Some(
                    value
                        .parse()
                        .ok()
                        .filter(|days| (1..=365).contains(days))
                        .ok_or("--days must be an integer from 1 to 365")?,
                );
            }
            "--label" if label.is_none() => label = Some(value.clone()),
            _ => return Err(usage.into()),
        }
    }
    match (sets, days) {
        (Some(sets), Some(days)) => Ok(KeyOptions { sets, days, label }),
        _ => Err(usage.into()),
    }
}

fn parse_minutes_value(text: &str) -> Result<u64, String> {
    text.parse::<u64>()
        .ok()
        .filter(|minutes| *minutes <= 120)
        .ok_or_else(|| "--minutes must be an integer from 0 to 120".into())
}

fn parse_bulk(words: &[String]) -> Result<(HostAction, bool), String> {
    let usage = "Use bulk <stop-all|restart-all|update-all|kill-all> [--cluster ID] [--minutes 0..120] [--reason TEXT] [--update] [--no-one-first] [--yes] [--confirm TEXT] [--json]";
    let [sub, rest @ ..] = words else { return Err(usage.into()) };
    let op = match sub.as_str() {
        "stop-all" => BulkKind::Stop,
        "restart-all" => BulkKind::Restart,
        "update-all" => BulkKind::Update,
        "kill-all" => BulkKind::KillAll,
        _ => return Err(usage.into()),
    };
    let mut cluster = None;
    let mut minutes = None;
    let mut reason = None;
    let mut update = false;
    let mut one_first = true;
    let mut yes = false;
    let mut confirm = None;
    let mut json = false;
    let mut iter = rest.iter().map(String::as_str);
    while let Some(word) = iter.next() {
        match word {
            "--json" => json = true,
            "--yes" => yes = true,
            "--update" if op == BulkKind::Restart => update = true,
            "--no-one-first" if op == BulkKind::Update => one_first = false,
            "--cluster" | "--minutes" | "--reason" | "--confirm" => {
                let value = iter.next().ok_or_else(|| format!("Missing value for {word}"))?;
                if value.starts_with("--") {
                    return Err(format!("Missing value for {word}"));
                }
                match word {
                    "--minutes" | "--reason" if op == BulkKind::KillAll => {
                        return Err(format!("{word} is not for kill-all, which ends the servers at once"));
                    }
                    "--cluster" if cluster.is_none() => {
                        if value.is_empty() {
                            return Err("--cluster cannot be empty".into());
                        }
                        cluster = Some(value.to_owned());
                    }
                    "--minutes" if minutes.is_none() => minutes = Some(parse_minutes_value(value)?),
                    "--reason" if reason.is_none() => reason = Some(value.to_owned()),
                    "--confirm" if confirm.is_none() => confirm = Some(value.to_owned()),
                    _ => return Err(format!("Repeated option {word}")),
                }
            }
            _ => return Err(format!("Unknown option or argument {word}. {usage}")),
        }
    }
    Ok((
        HostAction::Bulk {
            op,
            cluster,
            minutes,
            reason,
            update,
            one_first,
            yes,
            confirm,
        },
        json,
    ))
}

fn parse_one_server(words: &[String], usage: &str, action: impl FnOnce(String) -> HostAction) -> Result<(HostAction, bool), String> {
    let mut id = None;
    let mut json = false;
    for word in words {
        match word.as_str() {
            "--json" => json = true,
            word if word.starts_with('-') => return Err(format!("Unknown option {word}. {usage}")),
            word if id.is_none() => id = Some(word.to_owned()),
            _ => return Err(usage.into()),
        }
    }
    Ok((action(id.ok_or_else(|| usage.to_owned())?), json))
}

fn parse_check_fix(words: &[String]) -> Result<(HostAction, bool), String> {
    if words.first().is_some_and(|word| word == "list") {
        return parse_one_server(&words[1..], "Use check list <profile-id> [--json]", |id| HostAction::Checks { id });
    }
    let usage =
        "Use check fix <profile-id> <check-id> [--minutes 0..120] [--reason TEXT] [--yes] [--confirm TEXT] [--confirm-group] [--json]";
    let [sub, id, check_id, rest @ ..] = words else {
        return Err(usage.into());
    };
    if sub != "fix" || id.starts_with('-') || check_id.starts_with('-') || id.is_empty() || check_id.is_empty() {
        return Err(usage.into());
    }
    let mut minutes = None;
    let mut reason = None;
    let mut yes = false;
    let mut confirm = None;
    let mut confirm_group = false;
    let mut json = false;
    let mut iter = rest.iter().map(String::as_str);
    while let Some(word) = iter.next() {
        match word {
            "--json" => json = true,
            "--yes" => yes = true,
            "--confirm-group" => confirm_group = true,
            "--minutes" | "--reason" | "--confirm" => {
                let value = iter.next().ok_or_else(|| format!("Missing value for {word}"))?;
                if value.starts_with("--") {
                    return Err(format!("Missing value for {word}"));
                }
                match word {
                    "--minutes" if minutes.is_none() => minutes = Some(parse_minutes_value(value)?),
                    "--reason" if reason.is_none() => reason = Some(value.to_owned()),
                    "--confirm" if confirm.is_none() => confirm = Some(value.to_owned()),
                    _ => return Err(format!("Repeated option {word}")),
                }
            }
            _ => return Err(format!("Unknown option or argument {word}. {usage}")),
        }
    }
    Ok((
        HostAction::CheckFix {
            id: id.clone(),
            check_id: check_id.clone(),
            minutes,
            reason,
            yes,
            confirm,
            confirm_group,
        },
        json,
    ))
}

fn parse_host_profile_lifecycle(words: &[String]) -> Option<Result<(HostAction, bool), String>> {
    let [verb, rest @ ..] = words else { return None };
    if !matches!(verb.as_str(), "start" | "update" | "stop" | "restart" | "kill" | "backup") {
        return None;
    }
    // backup create, search, prune, cancel, keep-world and the side backup and folder commands are the backup family's own.
    if verb == "backup"
        && rest.first().is_some_and(|word| {
            matches!(
                word.as_str(),
                "create"
                    | "download"
                    | "search"
                    | "prune"
                    | "cancel"
                    | "keep-world"
                    | "players"
                    | "settings"
                    | "settings-now"
                    | "player-restore"
                    | "player-delete"
                    | "settings-restore"
                    | "settings-delete"
                    | "folder"
            )
        })
    {
        return None;
    }
    if rest
        .iter()
        .any(|word| matches!(word.as_str(), "--all" | "--wait" | "--start" | "--help" | "--update"))
    {
        return None;
    }
    let mut id = None;
    let mut validate = false;
    let mut minutes = None;
    let mut reason = None;
    let mut yes = false;
    let mut confirm = None;
    let mut json = false;
    let mut iter = rest.iter().map(String::as_str);
    while let Some(word) = iter.next() {
        match word {
            "--json" => json = true,
            "--yes" if matches!(verb.as_str(), "stop" | "restart" | "kill" | "update") => yes = true,
            "--confirm" if verb == "kill" => match iter.next().filter(|value| !value.starts_with("--")) {
                Some(_) if confirm.is_some() => return Some(Err("Repeated option --confirm".into())),
                Some(value) => confirm = Some(value.to_owned()),
                None => return Some(Err("Missing value for --confirm".into())),
            },
            "--validate" if verb == "update" => validate = true,
            "--minutes" | "--reason" if matches!(verb.as_str(), "stop" | "restart") => {
                let Some(value) = iter.next().filter(|v| !v.starts_with("--")) else {
                    return Some(Err(format!("Missing value for {word}")));
                };
                match word {
                    "--minutes" if minutes.is_none() => match parse_minutes_value(value) {
                        Ok(value) => minutes = Some(value),
                        Err(err) => return Some(Err(err)),
                    },
                    "--reason" if reason.is_none() => reason = Some(value.to_owned()),
                    _ => return Some(Err(format!("Repeated option {word}"))),
                }
            }
            word if word.starts_with('-') => return Some(Err(format!("Unknown option {word}"))),
            value if id.is_none() => id = Some(value.to_owned()),
            _ => return Some(Err("Unexpected positional argument".into())),
        }
    }
    let Some(id) = id else {
        return Some(Err("Missing argument id".into()));
    };
    let action = match verb.as_str() {
        "start" => HostAction::Start { id },
        "update" => HostAction::Update { id, validate, yes },
        "stop" => HostAction::Stop { id, minutes, reason, yes },
        "restart" => HostAction::Restart { id, minutes, reason, yes },
        "kill" => HostAction::Kill { id, yes, confirm },
        "backup" => HostAction::Backup { id },
        _ => unreachable!(),
    };
    Some(Ok((action, json)))
}

fn parse_host_backup(words: &[String], remote: Option<RemoteOptions>) -> Option<Result<HostBackupCommand, String>> {
    if words.iter().any(|w| matches!(w.as_str(), "--help" | "-h")) {
        return None;
    }
    let first = words.first()?.as_str();
    let (verb, rest) = match (first, words.get(1).map(String::as_str)) {
        ("backups", _) if words.iter().any(|w| w == "--all") => return None,
        ("backups", _) => ("backups", &words[1..]),
        ("backup", Some("create")) => ("backup create", &words[2..]),
        ("backup", Some("download")) => ("backup download", &words[2..]),
        ("backup", Some("search")) => ("backup search", &words[2..]),
        ("backup", Some("prune")) => ("backup prune", &words[2..]),
        ("backup", Some("cancel")) => ("backup cancel", &words[2..]),
        ("backup", Some("keep-world")) => ("backup keep-world", &words[2..]),
        (
            "backup",
            Some(
                verb @ ("players" | "settings" | "settings-now" | "player-restore" | "player-delete" | "settings-restore"
                | "settings-delete" | "folder"),
            ),
        ) => (side_verb(verb), &words[2..]),
        ("restore", _) => ("restore", &words[1..]),
        ("undo-restore", _) => ("undo-restore", &words[1..]),
        ("wipe", _) => ("wipe", &words[1..]),
        _ => return None,
    };
    Some(parse_host_backup_args(verb, rest, remote))
}

/// The words of the side backup and folder commands as `parse_host_backup_args` matches them.
fn side_verb(verb: &str) -> &'static str {
    match verb {
        "players" => "backup players",
        "settings" => "backup settings",
        "settings-now" => "backup settings-now",
        "player-restore" => "backup player-restore",
        "player-delete" => "backup player-delete",
        "settings-restore" => "backup settings-restore",
        "settings-delete" => "backup settings-delete",
        _ => "backup folder",
    }
}

/// The side backup and folder commands that change files: asked about with the host's preview first.
const SIDE_CHANGES: &[&str] = &[
    "backup player-restore",
    "backup player-delete",
    "backup settings-restore",
    "backup settings-delete",
    "backup folder",
];

fn parse_host_backup_args(verb: &str, rest: &[String], remote: Option<RemoteOptions>) -> Result<HostBackupCommand, String> {
    let asks_first =
        matches!(verb, "restore" | "undo-restore" | "wipe" | "backup prune" | "backup keep-world") || SIDE_CHANGES.contains(&verb);
    let mut profile_id: Option<String> = None;
    let mut json = false;
    let mut yes = false;
    let mut confirm: Option<String> = None;
    let mut kind: Option<String> = None;
    let mut query: Option<String> = None;
    let mut limit: Option<u64> = None;
    let mut file: Option<String> = None;
    let mut scope: Option<String> = None;
    let mut target: Option<String> = None;
    let mut allow_other_owner = false;

    let mut iter = rest.iter().map(String::as_str);
    while let Some(word) = iter.next() {
        match word {
            "--json" => json = true,
            "--yes" if asks_first => yes = true,
            "--all" => return Err(ALL_RISKY.into()),
            "--confirm" if asks_first => {
                if confirm.is_some() {
                    return Err("Repeated option --confirm".into());
                }
                let val = iter.next().ok_or("Missing value for --confirm")?;
                if val.starts_with("--") {
                    return Err("Missing value for --confirm".into());
                }
                confirm = Some(val.to_owned());
            }
            "--kind" if verb == "backup create" => {
                if kind.is_some() {
                    return Err("Repeated option --kind".into());
                }
                let val = iter.next().ok_or("Missing value for --kind")?;
                if !matches!(val, "manual" | "full") {
                    return Err("--kind must be manual or full".into());
                }
                kind = Some(val.to_owned());
            }
            "--query" if verb == "backup search" => {
                if query.is_some() {
                    return Err("Repeated option --query".into());
                }
                let val = iter.next().ok_or("Missing value for --query")?;
                if val.starts_with("--") || val.trim().is_empty() {
                    return Err("Missing value for --query".into());
                }
                query = Some(val.to_owned());
            }
            "--limit" if verb == "backup search" => {
                if limit.is_some() {
                    return Err("Repeated option --limit".into());
                }
                let val = iter.next().ok_or("Missing value for --limit")?;
                limit = Some(
                    val.parse::<u64>()
                        .ok()
                        .filter(|n| (1..=500).contains(n))
                        .ok_or("--limit must be an integer from 1 to 500")?,
                );
            }
            "--folder" if verb == "backup folder" => {
                if file.is_some() {
                    return Err("Repeated option --folder".into());
                }
                let val = iter.next().ok_or("Missing value for --folder")?;
                if val.starts_with("--") || val.is_empty() {
                    return Err("Missing value for --folder".into());
                }
                file = Some(val.to_owned());
            }
            "--output" if verb == "backup download" => {
                if target.is_some() {
                    return Err("Repeated option --output".into());
                }
                target = Some(
                    iter.next()
                        .filter(|s| !s.is_empty() && !s.starts_with("--"))
                        .ok_or("Missing value for --output")?
                        .to_owned(),
                );
            }
            "--file" if matches!(verb, "restore" | "backup download") || (SIDE_CHANGES.contains(&verb) && verb != "backup folder") => {
                if file.is_some() {
                    return Err("Repeated option --file".into());
                }
                let val = iter.next().ok_or("Missing value for --file")?;
                if val.starts_with("--") || val.is_empty() {
                    return Err("Missing value for --file".into());
                }
                file = Some(val.to_owned());
            }
            "--scope" if verb == "restore" => {
                if scope.is_some() {
                    return Err("Repeated option --scope".into());
                }
                let val = iter.next().ok_or("Missing value for --scope")?;
                if val.starts_with("--") || val.is_empty() {
                    return Err("Missing value for --scope".into());
                }
                scope = Some(val.to_owned());
            }
            "--target" if verb == "restore" => {
                if target.is_some() {
                    return Err("Repeated option --target".into());
                }
                let val = iter.next().ok_or("Missing value for --target")?;
                if val.starts_with("--") || val.is_empty() {
                    return Err("Missing value for --target".into());
                }
                target = Some(val.to_owned());
            }
            "--allow-other-owner" if verb == "restore" => allow_other_owner = true,
            w if w.starts_with('-') => return Err(format!("Unknown option {w}")),
            id if profile_id.is_none() => profile_id = Some(id.to_owned()),
            _ => return Err("Unexpected positional argument".into()),
        }
    }
    let profile_id = profile_id.ok_or_else(|| format!("Missing server id for {verb}"))?;
    let action = match verb {
        "backups" => HostBackupAction::List,
        "backup download" => HostBackupAction::Download {
            file: file.ok_or("Missing required option --file")?,
            output: target.ok_or("Missing required option --output")?,
        },
        "backup create" => HostBackupAction::Create {
            kind: kind.unwrap_or_else(|| "full".into()),
        },
        "backup search" => HostBackupAction::Search {
            query: query.ok_or("Missing required option --query")?,
            limit,
        },
        "restore" => {
            let scope = scope.unwrap_or_else(|| "world".into());
            if scope == "one" && target.is_none() {
                return Err("Scope \"one\" requires --target <file>".into());
            }
            if scope != "one" && target.is_some() {
                return Err("--target is only valid with --scope one".into());
            }
            HostBackupAction::Restore {
                file: file.ok_or("Missing required option --file")?,
                scope,
                target,
                allow_other_owner,
            }
        }
        "undo-restore" => HostBackupAction::UndoRestore,
        "wipe" => HostBackupAction::Wipe,
        "backup prune" => HostBackupAction::Prune,
        "backup cancel" => HostBackupAction::Cancel,
        "backup keep-world" => HostBackupAction::KeepWorld,
        "backup players" => HostBackupAction::SideList { player: true },
        "backup settings" => HostBackupAction::SideList { player: false },
        "backup settings-now" => HostBackupAction::SettingsNow,
        "backup folder" => HostBackupAction::Folder {
            folder: file.ok_or("Missing required option --folder")?,
        },
        side => HostBackupAction::SideChange {
            player: side.starts_with("backup player"),
            restore: side.ends_with("restore"),
            file: file.ok_or("Missing required option --file")?,
        },
    };
    Ok(HostBackupCommand {
        action,
        profile_id,
        json,
        yes,
        confirm,
        remote,
    })
}

/// The `/api/v1` player, console and log commands that a Linux socket or remote Hub serves over `/api/host/1/`.
fn host_players_from_run(run: &Run) -> Option<PlayersAction> {
    let args = &run.args;
    let text = |name: &str| args[name].as_str().map(str::to_owned);
    let ids = |name: &str| -> Vec<String> {
        args[name]
            .as_array()
            .map(|items| items.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default()
    };
    let message = |kind| {
        Some(PlayersAction::Message {
            kind,
            text: text("text")?,
            player: None,
        })
    };
    Some(match run.tool.name {
        "list_players" => PlayersAction::List,
        "kick_player" => PlayersAction::Kick { player: text("player")? },
        "ban_player" => PlayersAction::Ban { player: text("player")? },
        "unban_player" => PlayersAction::Unban { player: text("player")? },
        "send_chat" => message("chat")?,
        "broadcast" => message("broadcast")?,
        "get_whitelist" => PlayersAction::Whitelist,
        "edit_whitelist" => PlayersAction::WhitelistEdit {
            add: ids("add"),
            remove: ids("remove"),
        },
        "list_bans" => PlayersAction::Bans,
        "send_rcon" => PlayersAction::Rcon { command: text("command")? },
        "save_world" => PlayersAction::Rcon {
            command: "SaveWorld".into(),
        },
        "read_server_log" => PlayersAction::Logs {
            query: args["lines"].as_u64().map(|lines| format!("maxLines={lines}")).unwrap_or_default(),
        },
        _ => return None,
    })
}

/// Player, console and log commands that only the host API offers.
fn parse_host_players(words: &[String], remote: Option<RemoteOptions>) -> Option<Result<HostPlayers, String>> {
    if words.iter().any(|word| matches!(word.as_str(), "--help" | "-h")) {
        return None;
    }
    let (verb, rest) = match (words.first()?.as_str(), words.get(1).map(String::as_str)) {
        ("admins" | "bans", Some("edit")) => (if words[0] == "admins" { "admins edit" } else { "bans edit" }, &words[2..]),
        (verb @ ("message" | "saveworld" | "logs" | "admins" | "history"), _) => (verb, &words[1..]),
        _ => return None,
    };
    Some(parse_host_players_args(verb, rest, remote))
}

fn parse_player_ids(text: &str, flag: &str) -> Result<Vec<String>, String> {
    let ids: Vec<String> = if text.trim_start().starts_with('[') {
        serde_json::from_str(text).map_err(|_| format!("{flag}: expected a JSON array of player ids"))?
    } else {
        text.split(',').map(|id| id.trim().to_owned()).collect()
    };
    if ids.iter().any(String::is_empty) || (ids.is_empty() && flag != "--set") {
        return Err(format!("{flag}: expected player ids separated by commas"));
    }
    Ok(ids)
}

fn parse_host_players_args(verb: &str, rest: &[String], remote: Option<RemoteOptions>) -> Result<HostPlayers, String> {
    let allowed: &[&str] = match verb {
        "message" => &["--text", "--kind", "--player"],
        "logs" => &["--log", "--cursor", "--file-id", "--max-bytes", "--max-lines", "--search"],
        "admins edit" => &["--add", "--remove", "--set", "--manage", "--base-revision"],
        "bans edit" => &["--add", "--remove"],
        _ => &[],
    };
    let mut profile_id = None;
    let mut json = false;
    let mut flags: Vec<(&str, String)> = Vec::new();
    let mut words = rest.iter().map(String::as_str);
    while let Some(word) = words.next() {
        match word {
            "--json" => json = true,
            "--all" => return Err("Name one server; --all is not available for this command".into()),
            flag if allowed.contains(&flag) => {
                if flags.iter().any(|(name, _)| *name == flag) {
                    return Err(format!("Repeated option {flag}"));
                }
                let value = words
                    .next()
                    .filter(|value| !value.starts_with("--"))
                    .ok_or_else(|| format!("Missing value for {flag}"))?;
                flags.push((flag, value.to_owned()));
            }
            flag if flag.starts_with('-') => return Err(format!("Unknown option {flag}")),
            id if profile_id.is_none() => profile_id = Some(id.to_owned()),
            _ => return Err("Unexpected positional argument".into()),
        }
    }
    let profile_id = profile_id.ok_or("Missing server id")?;
    let get = |name: &str| flags.iter().find(|(flag, _)| *flag == name).map(|(_, value)| value.clone());
    let action = match verb {
        "message" => {
            let text = get("--text").ok_or("Missing value for --text")?;
            let player = get("--player");
            let kind = match get("--kind").as_deref() {
                None if player.is_some() => "whisper",
                None | Some("chat") => "chat",
                Some("broadcast") => "broadcast",
                Some("whisper") => "whisper",
                Some("server") => "server",
                Some(_) => return Err("--kind must be chat, broadcast, whisper or server".into()),
            };
            if (kind == "whisper") != player.is_some() {
                return Err("A whisper needs --player, and only a whisper takes it".into());
            }
            PlayersAction::Message { kind, text, player }
        }
        "saveworld" => PlayersAction::Rcon {
            command: "SaveWorld".into(),
        },
        "logs" => {
            let mut query = Vec::new();
            for (flag, key) in [
                ("--log", "log"),
                ("--cursor", "cursor"),
                ("--file-id", "fileId"),
                ("--max-bytes", "maxBytes"),
                ("--max-lines", "maxLines"),
                ("--search", "search"),
            ] {
                if let Some(value) = get(flag) {
                    if matches!(flag, "--cursor" | "--max-bytes" | "--max-lines") && value.parse::<u64>().is_err() {
                        return Err(format!("{flag} must be a whole number"));
                    }
                    query.push(format!("{key}={}", encode_segment(&value)));
                }
            }
            PlayersAction::Logs { query: query.join("&") }
        }
        "admins" => PlayersAction::Admins,
        "history" => PlayersAction::History,
        "admins edit" => {
            let mut body = json!({});
            for (flag, key) in [("--add", "add"), ("--remove", "remove"), ("--set", "set")] {
                if let Some(value) = get(flag) {
                    body[key] = json!(parse_player_ids(&value, flag)?);
                }
            }
            if let Some(value) = get("--manage") {
                body["manageAdmins"] = json!(parse_bool_flag(&value, "--manage")?);
            }
            if body.as_object().is_some_and(serde_json::Map::is_empty) {
                return Err("Supply --add, --remove, --set or --manage".into());
            }
            if let Some(value) = get("--base-revision") {
                body["baseRevision"] = json!(value);
            }
            PlayersAction::AdminsEdit(body)
        }
        _ => {
            let ids = |flag| get(flag).map(|value| parse_player_ids(&value, flag)).transpose();
            let (add, remove) = (ids("--add")?.unwrap_or_default(), ids("--remove")?.unwrap_or_default());
            if add.is_empty() && remove.is_empty() {
                return Err("Supply --add or --remove".into());
            }
            PlayersAction::BansEdit { add, remove }
        }
    };
    Ok(HostPlayers {
        profile_id,
        action,
        json,
        yes: false,
        remote,
        legacy: None,
    })
}

fn parse_ini_set_spec(raw: &str) -> Result<Value, String> {
    let Some((section, rest)) = raw.split_once(':') else {
        return Err("--set expects SECTION:KEY=VALUE".into());
    };
    let Some((key, value)) = rest.split_once('=') else {
        return Err("--set expects SECTION:KEY=VALUE".into());
    };
    if section.is_empty() || key.is_empty() {
        return Err("--set expects non-empty SECTION and KEY".into());
    }
    Ok(json!({"section": section, "key": key, "value": value}))
}

fn parse_ini_remove_spec(raw: &str) -> Result<Value, String> {
    let Some((section, key)) = raw.split_once(':') else {
        return Err("--remove expects SECTION:KEY".into());
    };
    if section.is_empty() || key.is_empty() {
        return Err("--remove expects non-empty SECTION and KEY".into());
    }
    Ok(json!({"section": section, "key": key, "value": Value::Null}))
}

fn parse_host_files(words: &[String], remote: Option<RemoteOptions>) -> Option<Result<HostFilesCommand, String>> {
    if words.iter().any(|w| matches!(w.as_str(), "--help" | "-h")) {
        return None;
    }
    let first = words.first()?.as_str();
    let (verb, rest) = match (first, words.get(1).map(String::as_str)) {
        ("ini", Some("read")) => ("ini read", &words[2..]),
        ("ini", Some("edit")) => ("ini edit", &words[2..]),
        ("ini", _) => {
            return Some(Err(
                "Use ini read <id> [--file game|gus] [--json] or ini edit <id> --file <game|gus> ...".into(),
            ))
        }
        ("folder", _) => ("folder", &words[1..]),
        ("copy", _) => ("copy", &words[1..]),
        ("settings-copy", _) => ("settings-copy", &words[1..]),
        ("move", _) => ("move", &words[1..]),
        ("remove", _) => ("remove", &words[1..]),
        ("folders", _) => ("folders", &words[1..]),
        ("import", _) => ("import", &words[1..]),
        ("import-files", _) => ("import-files", &words[1..]),
        _ => return None,
    };
    Some(parse_host_files_args(verb, rest, remote))
}

fn parse_host_files_args(verb: &str, rest: &[String], remote: Option<RemoteOptions>) -> Result<HostFilesCommand, String> {
    let mut profile_id: Option<String> = None;
    let mut json = false;
    let mut yes = false;
    let mut confirm: Option<String> = None;
    let mut request_id: Option<String> = None;
    let mut file: Option<String> = None;
    let mut content: Option<String> = None;
    let mut content_file: Option<String> = None;
    let mut edits: Vec<Value> = Vec::new();
    let mut base_revision: Option<String> = None;
    let mut force = false;
    let mut folder: Option<String> = None;
    let mut name: Option<String> = None;
    let mut with_files = false;
    let mut target_profile_id: Option<String> = None;
    let mut delete_files = false;
    let mut kind: Option<String> = None;
    let mut servers = false;
    let mut without_saves = false;

    let mut iter = rest.iter();
    while let Some(word) = iter.next() {
        match word.as_str() {
            "--json" => json = true,
            "--yes" if matches!(verb, "move" | "remove" | "import" | "import-files") => yes = true,
            "--confirm" if matches!(verb, "move" | "remove" | "import-files") => {
                if confirm.is_some() {
                    return Err("Repeated option --confirm".into());
                }
                confirm = Some(next_flag_value(&mut iter, "--confirm")?.to_owned());
            }
            "--request-id" if !matches!(verb, "ini read" | "move" | "remove" | "folders" | "import" | "import-files") => {
                if request_id.is_some() {
                    return Err("Repeated option --request-id".into());
                }
                request_id = Some(next_flag_value(&mut iter, "--request-id")?.to_owned());
            }
            "--file" if matches!(verb, "ini read" | "ini edit") => {
                if file.is_some() {
                    return Err("Repeated option --file".into());
                }
                file = Some(next_flag_value(&mut iter, "--file")?.to_owned());
            }
            "--content" if verb == "ini edit" => {
                if content.is_some() {
                    return Err("Repeated option --content".into());
                }
                content = Some(next_flag_value(&mut iter, "--content")?.to_owned());
            }
            "--content-file" if verb == "ini edit" => {
                if content_file.is_some() {
                    return Err("Repeated option --content-file".into());
                }
                content_file = Some(next_flag_value(&mut iter, "--content-file")?.to_owned());
            }
            "--set" if verb == "ini edit" => {
                edits.push(parse_ini_set_spec(next_flag_value(&mut iter, "--set")?)?);
            }
            "--remove" if verb == "ini edit" => {
                edits.push(parse_ini_remove_spec(next_flag_value(&mut iter, "--remove")?)?);
            }
            "--base-revision" if matches!(verb, "ini edit" | "folder") => {
                if base_revision.is_some() {
                    return Err("Repeated option --base-revision".into());
                }
                base_revision = Some(next_flag_value(&mut iter, "--base-revision")?.to_owned());
            }
            "--force" if verb == "ini edit" => force = true,
            "--folder" | "--path" if matches!(verb, "folder" | "copy" | "move" | "folders" | "import" | "import-files") => {
                if folder.is_some() {
                    return Err(format!("Repeated option {word}"));
                }
                folder = Some(next_flag_value(&mut iter, word)?.to_owned());
            }
            "--name" if matches!(verb, "copy" | "import") => {
                if name.is_some() {
                    return Err("Repeated option --name".into());
                }
                name = Some(next_flag_value(&mut iter, "--name")?.to_owned());
            }
            "--with-files" if verb == "copy" => with_files = true,
            "--target" if verb == "settings-copy" => {
                if target_profile_id.is_some() {
                    return Err("Repeated option --target".into());
                }
                target_profile_id = Some(next_flag_value(&mut iter, "--target")?.to_owned());
            }
            "--delete-files" if verb == "remove" => delete_files = true,
            "--kind" if verb == "import" => {
                if kind.is_some() {
                    return Err("Repeated option --kind".into());
                }
                kind = Some(next_flag_value(&mut iter, "--kind")?.to_owned());
            }
            "--servers" if verb == "import" => servers = true,
            "--without-saves" if verb == "import-files" => without_saves = true,
            w if w.starts_with('-') => return Err(format!("Unknown option {w}")),
            _ if matches!(verb, "folders" | "import") => return Err(format!("{verb} takes no server id")),
            id if profile_id.is_none() => profile_id = Some(id.to_owned()),
            _ => return Err("Unexpected positional argument".into()),
        }
    }

    let profile_id = match verb {
        "folders" | "import" => String::new(),
        _ => profile_id.ok_or_else(|| format!("Missing server id for {verb}"))?,
    };
    let action = match verb {
        "ini read" => HostFilesAction::IniRead { file },
        "ini edit" => {
            let file = file.ok_or("Missing required option --file")?;
            let modes = usize::from(content.is_some()) + usize::from(content_file.is_some()) + usize::from(!edits.is_empty());
            if modes != 1 {
                return Err("Supply exactly one of --content, --content-file, or --set/--remove".into());
            }
            HostFilesAction::IniEdit {
                file,
                content,
                content_file,
                edits,
                base_revision,
                force,
            }
        }
        "folder" => HostFilesAction::Folder {
            folder: folder.ok_or("Missing required option --folder")?,
            base_revision,
        },
        "copy" => HostFilesAction::Copy {
            name: name.ok_or("Missing required option --name")?,
            folder: folder.ok_or("Missing required option --folder")?,
            with_files,
        },
        "settings-copy" => HostFilesAction::SettingsCopy {
            target_profile_id: target_profile_id.ok_or("Missing required option --target")?,
        },
        "move" => HostFilesAction::Move {
            folder: folder.ok_or("Missing required option --folder")?,
        },
        "remove" => HostFilesAction::Remove { delete_files },
        "folders" => HostFilesAction::Folders { path: folder },
        "import" => {
            let kind = kind.ok_or("Missing required option --kind install|arkasm|asadm")?;
            if !matches!(kind.as_str(), "install" | "arkasm" | "asadm") {
                return Err("--kind must be install, arkasm or asadm".into());
            }
            if servers && kind != "arkasm" {
                return Err("--servers is for --kind arkasm".into());
            }
            if name.is_some() && kind != "install" {
                return Err("--name is for --kind install".into());
            }
            HostFilesAction::Import {
                kind,
                folder: folder.ok_or("Missing required option --folder")?,
                name,
                servers,
            }
        }
        "import-files" => HostFilesAction::ImportFiles {
            folder: folder.ok_or("Missing required option --folder")?,
            without_saves,
        },
        _ => unreachable!(),
    };
    Ok(HostFilesCommand {
        action,
        profile_id,
        json,
        yes,
        confirm,
        request_id,
        remote,
    })
}

fn parse_host_transfer(words: &[String], remote: Option<RemoteOptions>) -> Option<Result<HostTransferCommand, String>> {
    if words.first().map(String::as_str) != Some("transfer") || words.iter().any(|w| matches!(w.as_str(), "--help" | "-h")) {
        return None;
    }
    Some(parse_host_transfer_args(&words[1..], remote))
}

fn parse_host_transfer_args(words: &[String], remote: Option<RemoteOptions>) -> Result<HostTransferCommand, String> {
    let usage = "Use transfer <list|status <id>|start <profile-id> ...|upload <profile-id> ...|finalize <id>|cancel <id>> [options]";
    let [sub, rest @ ..] = words else { return Err(usage.into()) };
    let mut json = false;
    let mut request_id: Option<String> = None;
    let mut positional: Option<String> = None;
    let mut purpose: Option<String> = None;
    let mut file: Option<String> = None;
    let mut length: Option<u64> = None;
    let mut sha256: Option<String> = None;
    let mut base_revision: Option<String> = None;
    let mut chunk_size: usize = 32 * 1024;
    let mut transfer_id: Option<String> = None;

    let mut iter = rest.iter();
    while let Some(word) = iter.next() {
        match word.as_str() {
            "--json" => json = true,
            "--request-id" if matches!(sub.as_str(), "start" | "upload" | "finalize" | "cancel") => {
                if request_id.is_some() {
                    return Err("Repeated option --request-id".into());
                }
                request_id = Some(next_flag_value(&mut iter, "--request-id")?.to_owned());
            }
            "--purpose" if matches!(sub.as_str(), "start" | "upload") => {
                if purpose.is_some() {
                    return Err("Repeated option --purpose".into());
                }
                purpose = Some(next_flag_value(&mut iter, "--purpose")?.to_owned());
            }
            "--file" if matches!(sub.as_str(), "start" | "upload") => {
                if file.is_some() {
                    return Err("Repeated option --file".into());
                }
                file = Some(next_flag_value(&mut iter, "--file")?.to_owned());
            }
            "--length" if sub == "start" => {
                if length.is_some() {
                    return Err("Repeated option --length".into());
                }
                let raw = next_flag_value(&mut iter, "--length")?;
                length = Some(
                    raw.parse::<u64>()
                        .ok()
                        .filter(|&n| n >= 1)
                        .ok_or("--length must be a positive integer")?,
                );
            }
            "--sha256" if sub == "start" => {
                if sha256.is_some() {
                    return Err("Repeated option --sha256".into());
                }
                sha256 = Some(next_flag_value(&mut iter, "--sha256")?.to_owned());
            }
            "--base-revision" if matches!(sub.as_str(), "start" | "upload") => {
                if base_revision.is_some() {
                    return Err("Repeated option --base-revision".into());
                }
                base_revision = Some(next_flag_value(&mut iter, "--base-revision")?.to_owned());
            }
            "--chunk-size" if sub == "upload" => {
                let raw = next_flag_value(&mut iter, "--chunk-size")?;
                chunk_size = raw
                    .parse::<usize>()
                    .ok()
                    .filter(|&n| (1..=40 * 1024).contains(&n))
                    .ok_or("--chunk-size must be between 1 and 40960 bytes")?;
            }
            "--transfer-id" if sub == "upload" => {
                if transfer_id.is_some() {
                    return Err("Repeated option --transfer-id".into());
                }
                transfer_id = Some(next_flag_value(&mut iter, "--transfer-id")?.to_owned());
            }
            w if w.starts_with('-') => return Err(format!("Unknown option {w}")),
            val if positional.is_none() && sub != "list" => positional = Some(val.to_owned()),
            _ => return Err("Unexpected positional argument".into()),
        }
    }

    let action = match sub.as_str() {
        "list" => HostTransferAction::List,
        "status" => HostTransferAction::Status {
            transfer_id: positional.ok_or("Missing transfer id for transfer status")?,
        },
        "start" => {
            let profile_id = positional.ok_or("Missing profile id for transfer start")?;
            let purpose = purpose.ok_or("Missing required option --purpose")?;
            if file.is_none() && (length.is_none() || sha256.is_none()) {
                return Err("Supply either --file PATH or both --length and --sha256".into());
            }
            HostTransferAction::Start {
                profile_id,
                purpose,
                file,
                length,
                sha256,
                base_revision,
            }
        }
        "upload" => HostTransferAction::Upload {
            profile_id: positional.ok_or("Missing profile id for transfer upload")?,
            purpose: purpose.ok_or("Missing required option --purpose")?,
            file: file.ok_or("Missing required option --file")?,
            chunk_size,
            base_revision,
            transfer_id,
        },
        "finalize" => HostTransferAction::Finalize {
            transfer_id: positional.ok_or("Missing transfer id for transfer finalize")?,
        },
        "cancel" => HostTransferAction::Cancel {
            transfer_id: positional.ok_or("Missing transfer id for transfer cancel")?,
        },
        _ => return Err(usage.into()),
    };
    Ok(HostTransferCommand {
        action,
        json,
        request_id,
        remote,
    })
}

fn command(words: &[String]) -> Option<(&'static Tool, usize)> {
    TOOLS
        .iter()
        .filter_map(|tool| {
            let names = tool.cli.split_whitespace();
            let length = names.clone().count();
            (words.len() >= length && names.zip(words).all(|(name, word)| name == word)).then_some((tool, length))
        })
        .max_by_key(|(_, length)| *length)
}

fn flag(name: &str) -> String {
    let mut text = "--".to_owned();
    for character in name.chars() {
        if character.is_ascii_uppercase() {
            text.push('-');
            text.push(character.to_ascii_lowercase());
        } else {
            text.push(character);
        }
    }
    text
}

fn cli_name(invoked_as: &str) -> &'static str {
    if std::path::Path::new(invoked_as)
        .file_stem()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|stem| stem.eq_ignore_ascii_case("arkhub"))
    {
        "arkhub"
    } else {
        env!("CARGO_BIN_NAME")
    }
}

fn parse_mcp(words: &[String], initial_remote: Option<RemoteOptions>, name: &str, linux: bool) -> Result<Cli, String> {
    let usage = format!("Use {name} mcp or {name} mcp config with one of {}", CONFIG_CLIENTS.join(", "));
    let mut address = initial_remote.as_ref().map(|r| r.address.clone());
    let mut trust = initial_remote.and_then(|r| r.trust);
    let mut positional: Vec<&str> = Vec::new();
    let mut iter = words[1..].iter();
    while let Some(word) = iter.next() {
        match word.as_str() {
            "--start" => return Err(if linux { START_ON_LINUX } else { "--start is unavailable for mcp" }.into()),
            "--host" => {
                if address.is_some() {
                    return Err("Repeated option --host".into());
                }
                let value = iter.next().ok_or("Missing address for --host")?;
                if value.starts_with("--") {
                    return Err("Missing address for --host".into());
                }
                address = Some(value.clone());
            }
            "--trust" => {
                if trust.is_some() {
                    return Err("Repeated option --trust".into());
                }
                let value = iter.next().ok_or("Missing fingerprint for --trust")?;
                if value.starts_with("--") {
                    return Err("Missing fingerprint for --trust".into());
                }
                trust = Some(value.clone());
            }
            other if other.starts_with('-') => return Err(format!("Unknown option {other}. {usage}")),
            other => positional.push(other),
        }
    }
    if trust.is_some() && address.is_none() {
        return Err("--trust requires --host".into());
    }
    let remote = address.map(|address| RemoteOptions { address, trust });
    match positional.as_slice() {
        [] => Ok(Cli::Mcp(remote)),
        ["config", client] if CONFIG_CLIENTS.contains(client) => {
            if remote.as_ref().is_some_and(|r| r.trust.is_some()) {
                return Err("Pair the host first with --trust instead of saving --trust in MCP client config".into());
            }
            Ok(Cli::Config((*client).to_owned(), remote))
        }
        _ => Err(usage),
    }
}

fn parse(words: &[String], name: &str, linux: bool) -> Result<Cli, String> {
    if words.len() == 1 && words[0] == "--version" {
        return Ok(Cli::Version);
    }
    let mut options = Options::default();
    let mut words = words;
    let mut remote = None;
    if words.first().is_some_and(|word| word == "--trust") {
        return Err("--trust requires --host".into());
    }
    if words.first().is_some_and(|word| word == "--host") {
        let [_, address, rest @ ..] = words else {
            return Err("Missing address for --host".into());
        };
        if address.starts_with("--") {
            return Err("Missing address for --host".into());
        }
        let (trust, rest) = match rest {
            [flag, pin, rest @ ..] if flag == "--trust" => {
                if pin.starts_with("--") {
                    return Err("Missing fingerprint for --trust".into());
                }
                (Some(pin.clone()), rest)
            }
            [flag] if flag == "--trust" => return Err("Missing fingerprint for --trust".into()),
            rest => (None, rest),
        };
        remote = Some(RemoteOptions {
            address: address.clone(),
            trust,
        });
        options.remote = true;
        words = rest;
    }
    if words.first().is_some_and(|word| word == "--start") {
        if options.remote {
            return Err("--start is only available for local commands".into());
        }
        if linux {
            return Err(START_ON_LINUX.into());
        }
        options.start = true;
        words = &words[1..];
    }
    match words.first().map(String::as_str) {
        None | Some("help" | "--help" | "-h") if !options.start => {
            let rest = words.get(1..).unwrap_or_default();
            if rest.is_empty() {
                return Ok(Cli::Help(None));
            }
            return command(rest)
                .filter(|(_, length)| *length == rest.len())
                .map(|(tool, _)| Cli::Help(Some(tool)))
                .ok_or_else(|| "Unknown command in help".into());
        }
        Some("mcp") if !options.start => return parse_mcp(words, remote, name, linux),
        Some("verify") if !options.start => {
            if remote.is_some() {
                return Err("verify checks a file on this machine and takes no --host.".into());
            }
            return parse_verify(&words[1..]).map(Cli::Verify);
        }
        #[cfg(target_os = "linux")]
        Some(command @ ("game-run" | "game-stop")) if linux && !options.start => {
            return match &words[1..] {
                [id] if remote.is_none() && ark_server_hub::linux::cgroup::unit_name(id).is_some() => Ok(Cli::Game {
                    id: id.clone(),
                    stop: command == "game-stop",
                }),
                _ => Err(format!(
                    "{command} takes one local game unit instance id (1–64 ASCII letters, digits, hyphens or underscores)."
                )),
            };
        }
        #[cfg(target_os = "linux")]
        Some("doctor") if linux && !options.start => {
            if remote.is_some() {
                return Err("doctor checks this machine. Run it on the host, for example over SSH.".into());
            }
            return match &words[1..] {
                [] => Ok(Cli::Doctor(false)),
                [flag] if flag == "--json" => Ok(Cli::Doctor(true)),
                _ => Err("doctor takes only --json.".into()),
            };
        }
        Some("identity") if remote.is_some() || !linux => return Err(LOCAL_IDENTITY.into()),
        Some("key") if !linux => return Err("key create is unavailable on Windows.".into()),
        Some("key") if remote.is_some() => return Err("key create requires the local Linux socket.".into()),
        Some("key") if !options.start => return parse_key(&words[1..]),
        Some("profile") if !options.start => return parse_profile(&words[1..], remote),
        #[cfg(target_os = "linux")]
        Some("secrets") if linux && remote.is_some() => {
            return Err("secrets runs on the host itself, as the account that owns its state folder.".into());
        }
        #[cfg(target_os = "linux")]
        Some("secrets") if linux && !options.start => return secrets::parse(&words[1..]).map(Cli::Secrets),
        Some("bulk") if !options.start => {
            return parse_bulk(&words[1..]).map(|(action, json)| Cli::HostAction(action, json, remote));
        }
        Some("check") if !options.start => {
            return parse_check_fix(&words[1..]).map(|(action, json)| Cli::HostAction(action, json, remote));
        }
        Some("countdown") if !options.start => {
            let usage = "Use countdown cancel <profile-id> [--json]";
            if words.get(1).is_none_or(|word| word != "cancel") {
                return Err(usage.into());
            }
            return parse_one_server(&words[2..], usage, |id| HostAction::CancelCountdown { id })
                .map(|(action, json)| Cli::HostAction(action, json, remote));
        }
        Some("update") if !options.start && words.get(1).is_some_and(|word| word == "cancel") => {
            let usage = "Use update cancel <profile-id> [--json]";
            return parse_one_server(&words[2..], usage, |id| HostAction::CancelUpdate { id })
                .map(|(action, json)| Cli::HostAction(action, json, remote));
        }
        Some("queue") if !options.start => {
            let usage = "Use queue cancel <profile-id> [--json] or queue cancel --kind all|starts|updates|restarts|countdowns [--json]";
            if words.get(1).is_none_or(|word| word != "cancel") {
                return Err(usage.into());
            }
            let rest = &words[2..];
            if let Some(at) = rest.iter().position(|word| word == "--kind") {
                let kind = rest.get(at + 1).ok_or_else(|| usage.to_owned())?.clone();
                if !matches!(kind.as_str(), "all" | "starts" | "updates" | "restarts" | "countdowns") {
                    return Err(usage.into());
                }
                let others: Vec<&String> = rest
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| *i != at && *i != at + 1)
                    .map(|(_, w)| w)
                    .collect();
                if others.iter().any(|word| *word != "--json") {
                    return Err(usage.into());
                }
                return Ok(Cli::HostAction(HostAction::CancelQueue { kind }, !others.is_empty(), remote));
            }
            return parse_one_server(rest, usage, |id| HostAction::CancelQueued { id })
                .map(|(action, json)| Cli::HostAction(action, json, remote));
        }
        Some("mods") if !options.start && is_host_mods(&words[1..], linux, remote.is_some()) => {
            return parse_host_mods(&words[1..], remote).map(Cli::HostMods);
        }
        Some("ini" | "folder" | "copy" | "settings-copy" | "move" | "remove" | "folders" | "import" | "import-files") if !options.start => {
            if let Some(parsed) = parse_host_files(words, remote.clone()) {
                return parsed.map(Cli::HostFiles);
            }
        }
        Some("transfer") if !options.start => {
            if let Some(parsed) = parse_host_transfer(words, remote.clone()) {
                return parsed.map(Cli::HostTransfer);
            }
        }
        _ => {}
    }
    if !options.start && (linux || remote.is_some() || words.iter().any(|word| word == "--validate")) {
        if let Some(parsed) = parse_host_profile_lifecycle(words) {
            return parsed.map(|(action, json)| Cli::HostAction(action, json, remote));
        }
    }
    if !options.start && (linux || remote.is_some()) {
        let read = match words.first().map(String::as_str) {
            Some("version" | "--version") => Some(HostRead::Version),
            Some("capabilities") => Some(HostRead::Capabilities),
            Some("identity") => Some(HostRead::Identity),
            Some("status") if words.len() == 1 || words.len() == 2 && words[1] == "--json" => Some(HostRead::Status),
            Some("facts") => Some(HostRead::Facts),
            _ => None,
        };
        if let Some(read) = read {
            return match &words[1..] {
                [] => Ok(Cli::HostRead(read, false, remote)),
                [flag] if flag == "--json" => Ok(Cli::HostRead(read, true, remote)),
                _ => Err("This command takes only --json.".into()),
            };
        }
    }
    if !options.start && (linux || remote.is_some()) {
        if let Some(parsed) = parse_host_backup(words, remote.clone()) {
            return parsed.map(Cli::HostBackup);
        }
        if let Some(parsed) = parse_host_players(words, remote.clone()) {
            return parsed.map(Cli::HostPlayers);
        }
    }
    let (tool, length) = command(words).ok_or_else(|| format!("Unknown command. Run {name} help."))?;
    let mut rest = words[length..].iter().map(String::as_str);
    if rest.clone().eq(["--help"]) {
        return Ok(Cli::Help(Some(tool)));
    }
    let mut run = Run {
        tool,
        args: json!({}),
        options,
    };
    while let Some(word) = rest.next() {
        match word {
            "--json" => run.options.json = true,
            "--yes" => run.options.yes = true,
            "--all" => run.options.all = true,
            "--start" if run.options.remote => return Err("--start is only available for local commands".into()),
            "--start" if linux => return Err(START_ON_LINUX.into()),
            "--start" => run.options.start = true,
            "--follow" if tool.name == "get_events" => run.options.follow = true,
            "--wait" if tool.args.iter().any(|arg| arg.name == "wait") => run.args["wait"] = json!(true),
            word if word.starts_with('-') => {
                let word = if word == "-n" && tool.name == "read_server_log" {
                    "--lines"
                } else {
                    word
                };
                let arg = tool
                    .args
                    .iter()
                    .filter(|arg| !matches!(arg.name, "id" | "confirm" | "wait"))
                    .find(|arg| word == flag(arg.name))
                    .ok_or_else(|| format!("Unknown option {word}"))?;
                if run.args.get(arg.name).is_some() {
                    return Err(format!("Repeated option {word}"));
                }
                let text = rest.next().ok_or_else(|| format!("Missing value for {word}"))?;
                if text.starts_with("--") {
                    return Err(format!("Missing value for {word}"));
                }
                run.args[arg.name] = arg.kind.parse(text).map_err(|error| format!("{word}: {error}"))?;
            }
            id if tool.has_server() && run.args.get("id").is_none() => run.args["id"] = json!(id),
            _ => return Err("Unexpected positional argument".into()),
        }
    }
    if run.options.all && (!tool.has_server() || run.args.get("id").is_some()) {
        return Err("Use --all in place of a server id on a server command".into());
    }
    if run.options.all && tool.risky(&run.args) {
        return Err(ALL_RISKY.into());
    }
    let mut check = run.args.clone();
    if run.options.all {
        check["id"] = json!("all");
    }
    if tool.risky(&check) && check.get("id").is_some() {
        check["confirm"] = check["id"].clone();
    }
    tool.validate(&check)?;
    if (linux || remote.is_some()) && !run.options.all {
        if let Some(action) = host_players_from_run(&run) {
            return Ok(Cli::HostPlayers(HostPlayers {
                profile_id: value_text(&run.args["id"], "").to_owned(),
                action,
                json: run.options.json,
                yes: run.options.yes,
                remote,
                legacy: Some(run),
            }));
        }
    }
    Ok(match remote {
        Some(remote) => Cli::Remote(run, remote),
        None => Cli::Run(run),
    })
}

fn parse_verify(words: &[String]) -> Result<VerifyOptions, String> {
    const USAGE: &str = "Usage: verify <archive> [--sums FILE] [--signature FILE]";
    let mut archive = None;
    let mut sums = None;
    let mut signature = None;
    let mut iter = words.iter();
    while let Some(word) = iter.next() {
        let slot = match word.as_str() {
            "--sums" => &mut sums,
            "--signature" => &mut signature,
            flag if flag.starts_with('-') => return Err(format!("Unknown option {flag}. {USAGE}")),
            _ => &mut archive,
        };
        let value = if word.starts_with("--") {
            next_flag_value(&mut iter, word)?.to_owned()
        } else {
            word.clone()
        };
        if slot.replace(std::path::PathBuf::from(value)).is_some() {
            return Err(format!("{word} was given twice. {USAGE}"));
        }
    }
    Ok(VerifyOptions {
        archive: archive.ok_or(USAGE)?,
        sums,
        signature,
    })
}

/// Checks the archive with the release keys built into this program; exit 1 with one line when it fails.
fn run_verify(options: &VerifyOptions) -> u8 {
    verify_with_keys(options, &ark_server_hub::release_sig::embedded_keys())
}

fn verify_with_keys(options: &VerifyOptions, keys: &[ark_server_hub::release_sig::ReleaseKey]) -> u8 {
    use ark_server_hub::release_sig;
    let sums = options.sums.clone().unwrap_or_else(|| {
        let folder = options.archive.parent().filter(|folder| !folder.as_os_str().is_empty());
        folder.unwrap_or(std::path::Path::new(".")).join("SHA256SUMS.txt")
    });
    let signature = options.signature.clone().unwrap_or_else(|| {
        let mut path = sums.clone().into_os_string();
        path.push(".minisig");
        path.into()
    });
    match release_sig::verify(&options.archive, &sums, &signature, keys, std::env::consts::ARCH) {
        Ok(verified) => {
            println!("{verified}");
            0
        }
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

fn help(tool: Option<&Tool>, name: &str) {
    if let Some(tool) = tool {
        let server = if tool.has_server() { " <id> or --all" } else { "" };
        println!("{name} {}{server} [options]\n{}", tool.cli, tool.description);
        for arg in tool.args.iter().filter(|arg| !matches!(arg.name, "id" | "confirm")) {
            let value = if arg.name == "wait" { "" } else { arg.kind.name() };
            let required = if arg.required { " (required)" } else { "" };
            println!("  {} {value}{required}  {}", flag(arg.name), arg.description);
        }
        if tool.name == "get_events" {
            println!("  --follow  Keep polling for new events");
        }
        if tool.args.iter().any(|arg| arg.name == "confirm") {
            println!("  --yes  Confirm a risky action using the target's server id");
        }
        if tool.name == "kill_server" {
            println!("  --confirm TEXT  With --yes in a script, the server id or name the Hub's preview shows");
        }
    } else {
        println!("Usage: {name} <command> [options]\n");
        for tool in TOOLS {
            let id = if tool.has_server() { " <id>" } else { "" };
            println!("  {:<23} {}", format!("{}{id}", tool.cli), tool.description);
        }
        println!("  {:<23} Serve MCP over standard input and output", "mcp");
        println!("  {:<23} Print MCP client settings", "mcp config <client>");
        println!("  {:<23} Show command usage", "help [command]");
        println!("  {:<23} Check a release download's checksum and signature", "verify <archive>");
        println!("  {:<23} Rename a profile via the host API", "profile rename <id>");
        println!("  {:<23} Edit profile settings via the host API", "profile edit <id>");
        println!("  {:<23} Add mod IDs to a profile", "mods add <id> <mods>");
        println!("  {:<23} Remove mod IDs or --all from a profile", "mods remove <id>");
        println!("  {:<23} Check updates, toggle flags, reorder or sync mods", "mods update <id>");
        println!("  {:<23} Copy mods from one profile to another", "mods copy <id>");
        println!(
            "  {:<23} Use the preview’s copyRevision with --replace --copy-revision REV",
            "--replace --preview"
        );
        println!("  {:<23} Preview or import a mod list or server folder", "mods import <id>");
        println!("  {:<23} Preview and delete unused mod folders", "mods clean <id>");
        println!("  {:<23} Preview and reset downloaded mod files", "mods reset <id>");
        println!("  {:<23} Preview and delete cached mod files", "mods delete-cache <id>");
        println!("  {:<23} Chat, broadcast or whisper to players", "message <id> --text T");
        println!("  {:<23} Ask a running server to save its world", "saveworld <id>");
        println!("  {:<23} Page or search a server log", "logs <id>");
        println!("  {:<23} Show the admin list", "admins <id>");
        println!("  {:<23} Add, remove or set admins", "admins edit <id>");
        println!("  {:<23} Add or remove banned player ids", "bans edit <id>");
        println!("  {:<23} Read or edit profile INI files with SHA-256 guard", "ini <read|edit> <id>");
        println!("  {:<23} Change a stopped profile's install folder", "folder <id> --folder P");
        println!("  {:<23} Copy a profile (and optionally its files)", "copy <id> --name N");
        println!("  {:<23} Copy INI settings to another profile", "settings-copy <id>");
        println!("  {:<23} Preview and move a profile's install folder", "move <id> --folder P");
        println!("  {:<23} Preview and remove a profile (or its files)", "remove <id>");
        println!("  {:<23} Manage resumable host file transfers", "transfer <cmd>");
        println!("  {:<23} List the host's folders, or those in P", "folders [--path P]");
        println!("  {:<23} Preview and add servers already on the host", "import --kind K --folder P");
        println!(
            "  {:<23} Preview and copy a host folder's server files in",
            "import-files <id> --folder P"
        );
        println!("  {:<23} List the players a server has seen", "history <id>");
        #[cfg(target_os = "linux")]
        {
            println!("  {:<23} Show the client and host builds", "version");
            println!("  {:<23} Show host capabilities", "capabilities");
            println!("  {:<23} Show host status", "status");
            println!("  {:<23} Show the host ID and TLS pin", "identity");
            println!("  {:<23} Show the host's name, addresses and cores", "facts");
            println!("  {:<23} Check this machine's packages, accounts, units and folders", "doctor");
            println!("  {:<23} Create a manual or full backup", "backup create <id>");
            println!("  {:<23} Search backups for a player or tribe", "backup search <id>");
            println!(
                "  {:<23} Save a private ZIP with --file <archive> --output <new-file>",
                "backup download <id>"
            );
            println!("  {:<23} Preview and prune old automatic backups", "backup prune <id>");
            println!("  {:<23} Cancel a backup that waits for its turn", "backup cancel <id>");
            println!(
                "  {:<23} Preview and keep a world that came back much smaller",
                "backup keep-world <id>"
            );
            println!("  {:<23} List a server's player profile backups", "backup players <id>");
            println!("  {:<23} List a server's settings file backups", "backup settings <id>");
            println!("  {:<23} Back up a server's settings files now", "backup settings-now <id>");
            println!(
                "  {:<23} Preview and restore or delete one",
                "backup player-restore|player-delete|settings-restore|settings-delete <id> --file F"
            );
            println!("  {:<23} Preview and move a server's backups", "backup folder <id> --folder P");
            println!("  {:<23} Preview and undo the last restore", "undo-restore <id>");
            println!("  key create --sets read[,operate,...] --days N [--label TEXT]");
            println!("  key list | key revoke <id> | key rotate <id> [--days N]");
            println!("  secrets status | export-key FILE | import-key FILE | new-key --discard-unreadable");
        }
        println!("  {:<23} Preview and run a bulk stop, restart or update", "bulk <op>");
        println!("  {:<23} Apply a smart-check fix for a server", "check fix <id> <check>");
        println!("  {:<23} List the host's smart checks for a server", "check list <id>");
        println!("  {:<23} Call off a server's countdown or queued restart", "countdown cancel <id>");
        println!("  {:<23} Stop a server's running install or update", "update cancel <id>");
        println!("  {:<23} Take a server out of the waiting line", "queue cancel <id>");
        println!("  {:<23} Drop every waiting job of a kind", "queue cancel --kind K");
        println!("\nRemote: {name} --host https://HOST:PORT [--trust SHA256] <command> [options]");
        #[cfg(not(target_os = "linux"))]
        println!("  Remote host reads include version, capabilities and status.");
        println!("  Set ARK_HUB_TOKEN or ARK_HUB_TOKEN_FILE for remote authentication.");
        println!("  mcp with --host serves the paired host's tools over pinned TLS.");
        println!("  A Watch only key can read servers over --host and mcp, but change nothing.");
    }
    println!("\n  --json  Print one JSON body per reply");
    #[cfg(not(target_os = "linux"))]
    println!("  --start  Start Ark Server Hub in the background if needed");
}

fn client_exit(error: &ClientError) -> u8 {
    match error {
        ClientError::NotRunning | ClientError::AccessOff => 3,
        ClientError::Denied => 4,
        #[cfg(target_os = "linux")]
        ClientError::SocketDenied(_) => 4,
        ClientError::Timeout => 5,
        ClientError::Busy => 6,
        ClientError::Invalid(_) => 2,
        ClientError::Internal(_) => 1,
        ClientError::Remote { exit, .. } => *exit,
    }
}

fn reply_exit(reply: &PipeReply) -> u8 {
    match reply.status {
        _ if reply.ok() => 0,
        403 if access_off(reply) => 3,
        401 | 403 => 4,
        404 if reply.body["error"] == "server_not_found" => 4,
        408 | 504 => 5,
        409 => 6,
        429 => 7,
        _ => 1,
    }
}

/// `--all` shares the hub's request limit with every other client, so it waits out a refusal rather than skip a server.
fn retry_all(reply: &PipeReply, all: bool, retries: u32) -> bool {
    all && reply.status == 429 && retries < 5
}

/// The pipe carries no Retry-After, so wait for the hub's window to free a place: reads count over
/// 1 s, changes over 60 s, and five waits of 15 s outlast that.
fn retry_wait(tool: &Tool) -> Duration {
    Duration::from_secs(if tool.method == "POST" { 15 } else { 1 })
}

fn all_spacing(tool: &Tool, servers: usize) -> Duration {
    if tool.method == "POST" && servers > 20 {
        POST_SPACING
    } else {
        ALL_SPACING
    }
}

/// A wait that ended at its timeout with no event, which scripts see as exit code 5.
fn no_event(tool: &Tool, reply: &PipeReply) -> bool {
    tool.name == "wait_for_event" && reply.body["missed"] != true && reply.body["events"].as_array().is_some_and(Vec::is_empty)
}

fn print_error(error: &ClientError, json: bool) -> u8 {
    if json {
        println!("{}", error.body());
    } else if let ClientError::Remote { body, .. } = error {
        let code = value_text(&body["error"], "remote_error");
        let message = error.message();
        if code == message {
            eprintln!("{code}");
        } else {
            eprintln!("{code}: {message}");
        }
    } else {
        eprintln!("{}", error.message());
    }
    client_exit(error)
}

fn value_text<'a>(value: &'a Value, fallback: &'a str) -> &'a str {
    value.as_str().unwrap_or(fallback)
}

/// What an update of a running server goes through, from the host's reply; empty for a stopped one.
fn restart_note(reply: &Value) -> String {
    if reply["restart"] != true {
        return String::new();
    }
    let warned = match reply["minutes"].as_u64().unwrap_or(0) {
        0 => "it saves, stops, updates and restarts now".to_string(),
        1 => "players get a 1-minute warning, then it saves, stops, updates and restarts".to_string(),
        m => format!("players get a {m}-minute warning, then it saves, stops, updates and restarts"),
    };
    let also: Vec<String> = reply["alsoRestarting"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(escape_control)
        .collect();
    match also.len() {
        0 => format!("  ({warned})"),
        1 => format!("  ({warned}; {} restarts with it)", also[0]),
        _ => format!("  ({warned}; {} restart with it)", also.join(", ")),
    }
}

/// A host's text for a terminal: control characters (a folder or player name can hold any) are shown escaped.
fn escape_control(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() {
                c.escape_default().to_string()
            } else {
                c.to_string()
            }
        })
        .collect()
}

fn print_reply(tool: &Tool, reply: &PipeReply, json: bool) -> u8 {
    let body = &reply.body;
    if json {
        println!("{body}");
    } else if !reply.ok() {
        eprintln!("{}", reply.message());
    } else if let Some(events) = body["events"].as_array() {
        if body["missed"] == true {
            eprintln!("Some earlier events are no longer available");
        }
        for event in events {
            println!(
                "{}  {}  {}",
                value_text(&event["at"], ""),
                value_text(&event["serverId"], ""),
                value_text(&event["text"], "")
            );
        }
    } else if let Some(lines) = body["lines"].as_array() {
        for line in lines.iter().filter_map(Value::as_str) {
            println!("{line}");
        }
    } else if tool.name == "list_servers" {
        if let Some(servers) = body.as_array() {
            if servers.is_empty() {
                println!("No servers are shared");
            }
            for server in servers {
                println!(
                    "{}  {}  {}",
                    value_text(&server["id"], ""),
                    value_text(&server["state"], ""),
                    value_text(&server["name"], "")
                );
            }
        }
    } else if let Some(status) = body["status"].as_str() {
        println!(
            "{}  {status}  {}",
            value_text(&body["id"], ""),
            value_text(&body["action"], tool.cli)
        );
        if let Some(response) = body["response"].as_str().filter(|response| !response.is_empty()) {
            println!("{response}");
        }
        if let Some(message) = body["message"].as_str().or_else(|| body["responseWarning"].as_str()) {
            println!("{message}");
        }
    } else if let Some(state) = body["state"].as_str().filter(|_| tool.name != "server_health") {
        println!("{}  {state}  {}", value_text(&body["id"], ""), value_text(&body["name"], ""));
        if let Some(players) = body["playerCount"].as_u64() {
            println!("{players} players");
        }
    } else if tool.name == "get_history" {
        // Each point is in --json; here only what a person reads at a glance.
        println!(
            "{}  last {}  {} samples",
            value_text(&body["id"], ""),
            value_text(&body["range"], ""),
            body["samples"]
        );
        for (key, name) in [("players", "Players"), ("cpu", "CPU %"), ("memory", "Memory bytes")] {
            let at = |part: &str| {
                body[part][key]
                    .as_f64()
                    .map_or_else(|| "-".to_owned(), |value| format!("{value:.1}"))
            };
            println!("{name}: latest {}, peak {}, average {}", at("latest"), at("peak"), at("average"));
        }
    } else {
        println!("{}", serde_json::to_string_pretty(body).unwrap_or_default());
    }
    reply_exit(reply)
}

/// The hub turned access off after it opened the pipe, which scripts see like a closed pipe.
fn access_off(reply: &PipeReply) -> bool {
    reply.status == 403 && reply.body["error"] == "tools_disabled"
}

/// How long a hub may hold its instance lock without a pipe before access counts as off.
/// It takes the lock at once but opens the pipe only once its engine is loaded.
#[cfg(any(windows, test))]
const PIPE_GRACE: Duration = Duration::from_secs(20);

/// What one probe of a starting hub means. None keeps waiting; `held` is when its lock was first seen.
#[cfg(any(windows, test))]
fn started(probe: Result<PipeReply, ClientError>, held: &mut Option<Instant>, now: Instant) -> Option<Result<(), ClientError>> {
    match probe {
        Ok(reply) if reply.ok() => Some(Ok(())),
        Ok(reply) if access_off(&reply) => Some(Err(ClientError::AccessOff)),
        Ok(reply) => Some(Err(ClientError::Internal(reply.message()))),
        Err(ClientError::AccessOff) if now.saturating_duration_since(*held.get_or_insert(now)) >= PIPE_GRACE => {
            Some(Err(ClientError::AccessOff))
        }
        Err(ClientError::NotRunning | ClientError::AccessOff | ClientError::Busy) => None,
        Err(error) => Some(Err(error)),
    }
}

#[cfg(windows)]
fn start_hub() -> Result<(), ClientError> {
    let mut hub = Command::new(pipe_client::sibling().map_err(|error| ClientError::Internal(error.to_string()))?)
        .arg("--background")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| ClientError::Internal(format!("Couldn't start Ark Server Hub: {error}")))?;
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut held = None;
    loop {
        let mut request = mcp::get(mcp::HELLO, "cli", CLIENT);
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ClientError::Timeout);
        }
        request.timeout = request.timeout.min(remaining);
        if let Some(outcome) = started(pipe_client::exchange(request), &mut held, Instant::now()) {
            return outcome;
        }
        if let Some(status) = hub.try_wait().map_err(|error| ClientError::Internal(error.to_string()))? {
            if !status.success() {
                return Err(ClientError::Internal(format!("Ark Server Hub exited with {status}")));
            }
        }
        thread::sleep(Duration::from_millis(500).min(remaining));
    }
}

/// Prints how a wait goes. An MCP client is told every time, as that keeps its call from timing out, but a person
/// reads each state once.
struct ConsoleProgress<W> {
    out: W,
    said: String,
}

impl<W: Write> ConsoleProgress<W> {
    fn new(out: W) -> Self {
        Self { out, said: String::new() }
    }
}

impl<W: Write> Sink for ConsoleProgress<W> {
    fn send(&mut self, message: Value) -> io::Result<()> {
        let now = value_text(&message["params"]["message"], "");
        if now == self.said {
            return Ok(());
        }
        self.said = now.to_owned();
        writeln!(self.out, "{}", self.said)
    }
}

fn confirm(args: &mut Value, options: &Options, id: &str) -> Result<(), (u8, &'static str)> {
    if !options.yes {
        if !io::stdin().is_terminal() {
            return Err((2, "Use --yes to confirm a risky action in a script"));
        }
        eprint!("Type the server id {id} to confirm: ");
        if io::stderr().flush().is_err() {
            return Err((1, "Could not display the confirmation prompt"));
        }
        let mut answer = String::new();
        if io::stdin().read_line(&mut answer).is_err() || answer.trim_end_matches(['\r', '\n']) != id {
            return Err((1, "Confirmation declined"));
        }
    }
    args["confirm"] = json!(id);
    Ok(())
}

fn run_one(tool: &Tool, mut args: Value, options: &Options, transport: &mut Transport<'_>) -> u8 {
    if tool.risky(&args) {
        let id = args["id"].as_str().unwrap_or_default().to_owned();
        if let Err((code, message)) = confirm(&mut args, options, &id) {
            eprintln!("{message}");
            return code;
        }
    }
    let token = json!("cli");
    let mut output = ConsoleProgress::new(io::stderr());
    let mut progress = Progress::new(&mut output, Some(&token));
    let mut retries = 0;
    loop {
        let reply = match mcp::invoke(tool, &args, ("cli", CLIENT), transport, &mut progress) {
            Ok(reply) => reply,
            Err(error) => return print_error(&error, options.json),
        };
        if retry_all(&reply, options.all, retries) {
            retries += 1;
            thread::sleep(retry_wait(tool));
            continue;
        }
        // The hub can ask for a confirmation the client couldn't foresee, such as a schedule change
        // on a server with a wipe date set. It names the canonical id; --all never confirms.
        if !options.all && reply.status == 428 && reply.body["error"] == "confirmation_required" && args.get("confirm").is_none() {
            let id = value_text(&reply.body["id"], value_text(&args["id"], "")).to_owned();
            if let Err((code, message)) = confirm(&mut args, options, &id) {
                eprintln!("{message}");
                return code;
            }
            continue;
        }
        let code = match print_reply(tool, &reply, options.json) {
            0 if no_event(tool, &reply) => 5,
            code => code,
        };
        if code != 0 || !options.follow {
            return code;
        }
        if !reply.body["cursor"].is_string() {
            return print_error(&ClientError::Internal("The event reply has no cursor".into()), options.json);
        }
        args["since"] = reply.body["cursor"].clone();
        thread::sleep(Duration::from_secs(2));
    }
}

fn run(run: Run, transport: &mut Transport<'_>) -> u8 {
    let Run { tool, mut args, options } = run;
    if tool.risky(&args) && !options.yes && !io::stdin().is_terminal() {
        eprintln!("Use --yes to confirm a risky action in a script");
        return 2;
    }
    #[cfg(windows)]
    if options.start {
        match pipe_client::exchange(mcp::get(mcp::HELLO, "cli", CLIENT)) {
            Err(ClientError::NotRunning) => {
                if let Err(error) = start_hub() {
                    return print_error(&error, options.json);
                }
            }
            Err(error) => return print_error(&error, options.json),
            Ok(_) => {}
        }
    }
    if !options.all {
        return run_one(tool, args, &options, transport);
    }
    // Without --minutes each server would get the saved countdown, so it is read once and sent to each of them.
    // Zero is refused like --minutes 0, before any server is touched.
    if matches!(tool.name, "stop_server" | "restart_server") && args.get("minutes").is_none() {
        let minutes = match transport(mcp::get("/api/v1/status", "cli", CLIENT)) {
            Ok(reply) if reply.ok() => reply.body["restartCountdownMinutes"].as_u64(),
            Ok(reply) => return print_reply(tool, &reply, options.json),
            Err(error) => return print_error(&error, options.json),
        };
        match minutes {
            Some(0) => {
                eprintln!("{ALL_RISKY}");
                return 2;
            }
            Some(minutes) => args["minutes"] = json!(minutes),
            None => {
                return print_error(
                    &ClientError::Internal("The status reply has no restart countdown".into()),
                    options.json,
                )
            }
        }
    }
    let reply = match transport(mcp::get("/api/v1/servers", "cli", CLIENT)) {
        Ok(reply) if reply.ok() => reply,
        Ok(reply) => return print_reply(tool, &reply, options.json),
        Err(error) => return print_error(&error, options.json),
    };
    let Some(servers) = reply.body.as_array() else {
        return print_error(&ClientError::Internal("The server list is invalid".into()), options.json);
    };
    let mut code = 0;
    for id in servers.iter().filter_map(|server| server["id"].as_str()) {
        // The hub answers at most 10 reads a second and 20 changes a minute, so a long list would otherwise be refused partway.
        thread::sleep(all_spacing(tool, servers.len()));
        args["id"] = json!(id);
        let result = run_one(tool, args.clone(), &options, transport);
        if code == 0 {
            code = result;
        }
        if options.remote && result != 0 {
            break;
        }
    }
    if servers.is_empty() && !options.json {
        println!("No servers are shared");
    }
    code
}

impl From<host_client::Error> for ClientError {
    fn from(error: host_client::Error) -> Self {
        Self::Remote {
            exit: error.exit,
            body: error.body,
        }
    }
}

fn run_remote(run: Run, remote: RemoteOptions) -> u8 {
    let needs_minutes = run.tool.countdown() && run.args.get("minutes").is_none();
    let prepare = || {
        let client = host_client::Client::new(&remote.address, remote.trust.as_deref())?;
        let peer = client.probe(needs_minutes)?;
        Ok::<_, host_client::Error>((client, peer))
    };
    let (client, peer) = match prepare() {
        Ok(prepared) => prepared,
        Err(error) => return print_error(&error.into(), run.options.json),
    };
    run_remote_with_peer(run, client, peer)
}

fn run_remote_with_peer(mut run: Run, client: host_client::Client, peer: host_client::Peer) -> u8 {
    if let Err(error) = peer.check(run.tool.method, run.tool.path) {
        return print_error(&error.into(), run.options.json);
    }
    let needs_minutes = run.tool.countdown() && run.args.get("minutes").is_none();
    let minutes = match needs_minutes.then(|| peer.countdown_minutes()).transpose() {
        Ok(minutes) => minutes,
        Err(error) => return print_error(&error.into(), run.options.json),
    };
    if let Some(minutes) = minutes {
        if minutes == 0 && run.options.all {
            return print_error(&ClientError::Invalid(ALL_RISKY.into()), run.options.json);
        }
        run.args["minutes"] = json!(minutes);
    }
    let mut exchange = |request: mcp::PipeRequest| {
        let reply = client.exchange(&peer, request.method, &request.path, &request.body, request.timeout)?;
        Ok(PipeReply {
            v: 1,
            status: reply.status,
            body: reply.body,
        })
    };
    self::run(run, &mut exchange)
}

impl HostRead {
    fn path(self) -> &'static str {
        match self {
            Self::Version | Self::Capabilities => CAPABILITIES,
            Self::Identity => IDENTITY,
            Self::Status => HOST_STATUS,
            Self::Facts => FACTS,
        }
    }

    fn output(self, name: &str, body: Value, json: bool) -> Result<String, ClientError> {
        Ok(match self {
            Self::Version => {
                let version = required_text(&body, "appVersion")?;
                let commit = required_text(&body, "commit")?;
                if json {
                    json!({"clientVersion": VERSION, "clientCommit": env!("HUB_GIT_HASH"), "appVersion": version, "commit": commit})
                        .to_string()
                } else {
                    format!("{name} {VERSION} ({})\nHost {version} ({commit})", env!("HUB_GIT_HASH"))
                }
            }
            Self::Identity => {
                let host = required_text(&body, "hostId")?;
                let pin = required_hex(&body, "spkiSha256")?;
                if json {
                    json!({"hostId": host, "spkiSha256": pin}).to_string()
                } else {
                    format!("Host ID {host}\nSPKI SHA-256 {pin}")
                }
            }
            Self::Facts if json => body.to_string(),
            Self::Facts => {
                let list = |field: &str| {
                    body[field]
                        .as_array()
                        .map(Vec::as_slice)
                        .unwrap_or_default()
                        .iter()
                        .map(|item| item.as_str().map_or_else(|| item.to_string(), escape_control))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                format!(
                    "Host {}\nAddresses {}\nPublic address {}\nCPU cores {}",
                    escape_control(value_text(&body["hostName"], "unknown")),
                    list("addresses"),
                    escape_control(value_text(&body["publicAddress"], "unknown")),
                    body["cpuCores"].as_u64().unwrap_or(0)
                )
            }
            Self::Capabilities | Self::Status if json => body.to_string(),
            Self::Capabilities | Self::Status => serde_json::to_string_pretty(&body).unwrap_or_default(),
        })
    }
}

fn required_text<'a>(body: &'a Value, field: &str) -> Result<&'a str, ClientError> {
    body[field]
        .as_str()
        .filter(|text| !text.is_empty())
        .ok_or_else(|| ClientError::Internal(format!("The host reply has no valid {field}")))
}

fn required_hex<'a>(body: &'a Value, field: &str) -> Result<&'a str, ClientError> {
    let text = required_text(body, field)?;
    if text.len() != 64 || !text.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)) {
        return Err(ClientError::Internal(format!("The host reply has no valid {field}")));
    }
    Ok(text)
}

fn local_body(reply: PipeReply) -> Result<Value, ClientError> {
    if reply.ok() {
        Ok(reply.body)
    } else {
        Err(ClientError::Remote {
            exit: reply_exit(&reply),
            body: reply.body,
        })
    }
}

fn remote_host_read(read: HostRead, remote: RemoteOptions) -> Result<Value, ClientError> {
    let client = host_client::Client::new(&remote.address, remote.trust.as_deref())?;
    let peer = client.probe(false)?;
    if let Some(refusal) = peer.watch_only_refusal().filter(|_| !matches!(read, HostRead::Status)) {
        return Err(refusal.into());
    }
    if matches!(read, HostRead::Status | HostRead::Facts) {
        let request = mcp::get(read.path(), "cli", CLIENT);
        let reply = if matches!(read, HostRead::Facts) {
            client.exchange_host(&peer, "hostFacts", request.method, &request.path, &request.body, request.timeout)?
        } else {
            client.exchange(&peer, request.method, &request.path, &request.body, request.timeout)?
        };
        return local_body(PipeReply {
            v: 1,
            status: reply.status,
            body: reply.body,
        });
    }
    peer.capabilities()
        .cloned()
        .ok_or_else(|| ClientError::Internal("This Hub does not provide a capability document.".into()))
}

fn host_read(
    read: HostRead,
    json: bool,
    remote: Option<RemoteOptions>,
    name: &str,
    transport: &mut Transport<'_>,
) -> Result<String, ClientError> {
    let body = match remote {
        Some(remote) => remote_host_read(read, remote)?,
        None => local_body(transport(mcp::get(read.path(), "cli", CLIENT))?)?,
    };
    read.output(name, body, json)
}

fn key_body(reply: PipeReply, group: &impl Fn() -> String) -> Result<Value, ClientError> {
    if reply.status == 403 {
        let message = format!("This account is not a hub administrator. The socket group is {}.", group());
        return Err(ClientError::Remote {
            exit: 4,
            body: json!({"error": "access_denied", "message": message}),
        });
    }
    local_body(reply)
}

fn new_request_id() -> Result<String, ClientError> {
    use ring::rand::{SecureRandom, SystemRandom};

    let mut bytes = [0u8; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| ClientError::Internal("Could not generate a request ID".into()))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn encode_segment(text: &str) -> String {
    use std::fmt::Write as _;
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn host_post(path: &str, body: Value) -> mcp::PipeRequest {
    let mut request = mcp::get(path, "cli", CLIENT);
    request.method = "POST";
    request.body = body;
    // Match the server-side waits so synchronous RCON commands (up to 20s) and backup searches (15s) do not time out early.
    request.timeout = Duration::from_secs(match path.rsplit('/').next() {
        Some("kick" | "ban" | "unban" | "message" | "rcon") => 35,
        Some("player-search") => 25,
        Some("download") => 60,
        _ => 10,
    });
    request
}

fn capabilities_has_op(caps: &Value, op: &str) -> bool {
    caps["operations"].get(op).and_then(Value::as_u64) == Some(1)
}

fn resolve_host_minutes(
    explicit: Option<u64>,
    caps: &Value,
    exchange: &mut dyn FnMut(mcp::PipeRequest) -> Result<PipeReply, ClientError>,
) -> Result<u64, ClientError> {
    if let Some(minutes) = explicit {
        return Ok(minutes);
    }
    if !capabilities_has_op(caps, "restartCountdownMinutes") {
        return Err(ClientError::Invalid(
            "This Hub does not provide restartCountdownMinutes. Supply --minutes.".into(),
        ));
    }
    let status = local_body(exchange(mcp::get(HOST_STATUS, "cli", CLIENT))?)?;
    status["restartCountdownMinutes"]
        .as_u64()
        .filter(|minutes| *minutes <= 120)
        .ok_or_else(|| ClientError::Invalid("This Hub does not provide restartCountdownMinutes. Supply --minutes.".into()))
}

fn expected_bulk_confirm(plan: &Value, cluster: Option<&str>) -> Result<Option<(String, Option<String>)>, ClientError> {
    let targets = plan["targets"]["targets"]
        .as_array()
        .ok_or_else(|| ClientError::Internal("The bulk preview plan has no valid target list".into()))?;
    match targets.as_slice() {
        [] => Ok(None),
        [only] => {
            let name = only["name"].as_str().unwrap_or_default();
            let id = only["profileId"].as_str().unwrap_or_default();
            let primary = if name.is_empty() { id } else { name };
            if primary.is_empty() {
                return Err(ClientError::Internal("The bulk preview target has no server name or ID".into()));
            }
            Ok(Some((primary.to_owned(), (!id.is_empty()).then(|| id.to_owned()))))
        }
        _ => Ok(Some((cluster.unwrap_or("all").to_owned(), None))),
    }
}

fn print_bulk_preview(op: BulkKind, plan: &Value, out: &mut impl Write) -> io::Result<()> {
    writeln!(
        out,
        "Preview {} (plan {}, expires {}):",
        op.segment(),
        value_text(&plan["id"], ""),
        plan["expiresAtMs"].as_i64().unwrap_or_default()
    )?;
    if let Some(targets) = plan["targets"]["targets"].as_array() {
        if targets.is_empty() {
            writeln!(out, "  Targets: none")?;
        } else {
            writeln!(out, "  Targets ({}):", targets.len())?;
            for target in targets {
                writeln!(
                    out,
                    "    {}  {}  [{}]  {} players  -> {}",
                    value_text(&target["profileId"], ""),
                    value_text(&target["name"], ""),
                    value_text(&target["state"], ""),
                    target["playersOnline"].as_u64().unwrap_or(0),
                    value_text(&target["action"], "")
                )?;
            }
        }
    }
    if let Some(skipped) = plan["targets"]["skipped"].as_array().filter(|list| !list.is_empty()) {
        writeln!(out, "  Skipped ({}):", skipped.len())?;
        for item in skipped {
            writeln!(
                out,
                "    {}  {}  ({})",
                value_text(&item["profileId"], ""),
                value_text(&item["name"], ""),
                value_text(&item["reason"], "")
            )?;
        }
    }
    match plan["targets"]["oneFirst"].as_bool() {
        Some(true) => writeln!(
            out,
            "  Update one installation first: yes. The rest wait until it runs. If it doesn't come up, they keep the old version. To turn this off, add --no-one-first."
        )?,
        Some(false) => writeln!(out, "  Update one installation first: no")?,
        None => {}
    }
    if let Some(warnings) = plan["warnings"].as_array() {
        for warning in warnings.iter().filter_map(Value::as_str) {
            writeln!(out, "  Warning: {warning}")?;
        }
    }
    Ok(())
}

fn confirm_bulk(
    plan: &Value,
    cluster: Option<&str>,
    yes: bool,
    provided: Option<&str>,
    interactive: bool,
    prompt_out: &mut impl Write,
    input: &mut impl BufRead,
) -> Result<(), ClientError> {
    let expected = expected_bulk_confirm(plan, cluster)?;
    if !yes {
        if !interactive {
            let hint = match &expected {
                Some((token, _)) => format!("Use --yes --confirm \"{token}\" to execute this bulk plan"),
                None => "Use --yes to execute this bulk plan".into(),
            };
            return Err(ClientError::Invalid(hint));
        }
        let Some((token, alt)) = expected else {
            return Ok(());
        };
        write!(prompt_out, "Type \"{token}\" to confirm: ")
            .and_then(|()| prompt_out.flush())
            .map_err(|_| ClientError::Internal("Could not display the confirmation prompt".into()))?;
        let mut line = String::new();
        if input.read_line(&mut line).is_err() {
            return Err(ClientError::Internal("Confirmation declined".into()));
        }
        let answer = line.trim_end_matches(['\r', '\n']);
        if answer != token && alt.as_deref() != Some(answer) {
            return Err(ClientError::Internal("Confirmation declined".into()));
        }
        return Ok(());
    }
    if let Some((token, alt)) = expected {
        match provided {
            Some(answer) if answer == token || alt.as_deref() == Some(answer) => {}
            _ => {
                return Err(ClientError::Invalid(format!(
                    "Supply --confirm \"{token}\" along with --yes to execute this bulk plan"
                )));
            }
        }
    }
    Ok(())
}

fn confirm_zero_minutes(
    id: &str,
    yes: bool,
    interactive: bool,
    prompt_out: &mut impl Write,
    input: &mut impl BufRead,
) -> Result<(), ClientError> {
    if yes {
        return Ok(());
    }
    if !interactive {
        return Err(ClientError::Invalid(
            "Use --yes to confirm a zero-minute stop, restart or update in a script".into(),
        ));
    }
    write!(prompt_out, "Type the server id {id} to confirm: ")
        .and_then(|()| prompt_out.flush())
        .map_err(|_| ClientError::Internal("Could not display the confirmation prompt".into()))?;
    let mut line = String::new();
    if input.read_line(&mut line).is_err() || line.trim_end_matches(['\r', '\n']) != id {
        return Err(ClientError::Internal("Confirmation declined".into()));
    }
    Ok(())
}

struct HostIo<'a, O, E, I> {
    stdout: &'a mut O,
    stderr: &'a mut E,
    stdin: &'a mut I,
    interactive: bool,
}

fn execute_host_action<O: Write, E: Write, I: BufRead>(
    action: &HostAction,
    caps: &Value,
    json: bool,
    exchange: &mut dyn FnMut(mcp::PipeRequest) -> Result<PipeReply, ClientError>,
    io: &mut HostIo<'_, O, E, I>,
) -> Result<(), ClientError> {
    let host_id = required_text(caps, "hostId")?;
    let write_err = |error: io::Error| ClientError::Internal(format!("Could not write output: {error}"));
    let check_op = |op: &str| {
        if capabilities_has_op(caps, op) {
            Ok(())
        } else {
            Err(ClientError::Remote {
                exit: 1,
                body: json!({"error": "unsupported", "message": format!("This Hub does not support host operation {op}")}),
            })
        }
    };

    match action {
        HostAction::Start { id } => {
            check_op("start")?;
            let path = format!("/api/host/1/profiles/{}/start", encode_segment(id));
            let body = json!({"hostId": host_id, "requestId": new_request_id()?});
            let reply = local_body(exchange(host_post(&path, body))?)?;
            if json {
                writeln!(io.stdout, "{reply}").map_err(write_err)
            } else {
                writeln!(
                    io.stdout,
                    "{id}  {}  job {}",
                    value_text(&reply["result"], "started"),
                    value_text(&reply["jobId"], "-")
                )
                .map_err(write_err)
            }
        }
        HostAction::Update { id, validate, yes } => {
            check_op("update")?;
            // A running server's update restarts it, so with no warning it is confirmed like a zero-minute restart.
            // A details read that fails is a refusal, not a pass. When --yes is already given, no prompt is needed.
            if !*validate && !*yes {
                let details_path = format!("/api/v1/servers/{}", encode_segment(id));
                let details = local_body(exchange(mcp::get(&details_path, "cli", CLIENT))?)?;
                let unwarned = details["updateWarningMinutes"].as_u64().is_none_or(|minutes| minutes == 0);
                if details["state"] == "Running" && unwarned {
                    confirm_zero_minutes(id, *yes, io.interactive, io.stderr, io.stdin)?;
                }
            }
            let path = format!("/api/host/1/profiles/{}/update", encode_segment(id));
            let mut body = json!({"hostId": host_id, "requestId": new_request_id()?});
            if *validate {
                body["validate"] = json!(true);
            }
            let reply = local_body(exchange(host_post(&path, body))?)?;
            if json {
                writeln!(io.stdout, "{reply}").map_err(write_err)
            } else {
                writeln!(
                    io.stdout,
                    "{id}  {}  job {}{}",
                    value_text(&reply["result"], "started"),
                    value_text(&reply["jobId"], "-"),
                    restart_note(&reply)
                )
                .map_err(write_err)
            }
        }
        HostAction::Stop { id, minutes, reason, yes } | HostAction::Restart { id, minutes, reason, yes } => {
            let op = if matches!(action, HostAction::Stop { .. }) {
                "stop"
            } else {
                "restart"
            };
            check_op(op)?;
            let minutes = resolve_host_minutes(*minutes, caps, exchange)?;
            if minutes == 0 {
                confirm_zero_minutes(id, *yes, io.interactive, io.stderr, io.stdin)?;
            }
            let path = format!("/api/host/1/profiles/{}/{op}", encode_segment(id));
            let mut body = json!({"hostId": host_id, "requestId": new_request_id()?, "minutes": minutes});
            if let Some(reason) = reason {
                body["reason"] = json!(reason);
            }
            let reply = local_body(exchange(host_post(&path, body))?)?;
            if json {
                writeln!(io.stdout, "{reply}").map_err(write_err)
            } else {
                writeln!(io.stdout, "{id}  {op}  job {}", value_text(&reply["jobId"], "-")).map_err(write_err)
            }
        }
        HostAction::Bulk {
            op,
            cluster,
            minutes,
            reason,
            update,
            one_first,
            yes,
            confirm,
        } => {
            check_op(op.operation())?;
            let minutes = if op.needs_minutes() {
                Some(resolve_host_minutes(*minutes, caps, exchange)?)
            } else {
                *minutes
            };
            let preview_path = format!("/api/host/1/bulk/{}/preview", op.segment());
            let mut preview_body = json!({"hostId": host_id});
            if let Some(cluster) = cluster {
                preview_body["cluster"] = json!(cluster);
            }
            if let Some(minutes) = minutes {
                preview_body["minutes"] = json!(minutes);
            }
            if let Some(reason) = reason {
                preview_body["reason"] = json!(reason);
            }
            if *op == BulkKind::Restart && *update {
                preview_body["update"] = json!(true);
            }
            if !*one_first {
                preview_body["oneFirst"] = json!(false);
            }
            let preview = local_body(exchange(host_post(&preview_path, preview_body))?)?;
            let plan = &preview["plan"];
            let plan_id = required_text(plan, "id")?;
            if json {
                let _ = print_bulk_preview(*op, plan, io.stderr);
            } else {
                print_bulk_preview(*op, plan, io.stdout).map_err(write_err)?;
            }
            confirm_bulk(
                plan,
                cluster.as_deref(),
                *yes,
                confirm.as_deref(),
                io.interactive,
                io.stderr,
                io.stdin,
            )?;
            let execute_path = format!("/api/host/1/bulk/{}/execute", op.segment());
            let execute_body = json!({"hostId": host_id, "requestId": new_request_id()?, "planId": plan_id});
            let reply = local_body(exchange(host_post(&execute_path, execute_body))?)?;
            if json {
                writeln!(io.stdout, "{reply}").map_err(write_err)
            } else {
                let count = reply["targets"].as_array().map_or(0, Vec::len);
                writeln!(
                    io.stdout,
                    "bulk {} accepted for {count} server(s)  job {}",
                    op.segment(),
                    value_text(&reply["jobId"], "-")
                )
                .map_err(write_err)
            }
        }
        HostAction::CheckFix {
            id,
            check_id,
            minutes,
            reason,
            yes,
            confirm,
            confirm_group,
        } => {
            check_op("applyCheckFix")?;
            if *minutes == Some(0) && confirm.is_none() {
                confirm_zero_minutes(id, *yes, io.interactive, io.stderr, io.stdin)?;
            }
            let path = format!(
                "/api/host/1/profiles/{}/checks/{}/fix",
                encode_segment(id),
                encode_segment(check_id)
            );
            let mut body = json!({"hostId": host_id, "requestId": new_request_id()?});
            if let Some(minutes) = minutes {
                body["minutes"] = json!(minutes);
            }
            if let Some(reason) = reason {
                body["reason"] = json!(reason);
            }
            if let Some(confirm) = confirm {
                body["confirm"] = json!(confirm);
            } else if *minutes == Some(0) {
                body["confirm"] = json!(id);
            }
            if *confirm_group {
                body["confirmGroup"] = json!(true);
            }
            let reply = local_body(exchange(host_post(&path, body))?)?;
            if json {
                writeln!(io.stdout, "{reply}").map_err(write_err)
            } else if let Some(link) = reply["link"].as_str() {
                writeln!(io.stdout, "{link}").map_err(write_err)
            } else if let Some(kind) = reply["confirmationRequired"].as_str() {
                writeln!(io.stdout, "Confirmation required ({kind}) for check {check_id} on {id}").map_err(write_err)
            } else {
                writeln!(
                    io.stdout,
                    "{id}  check {check_id}  {}  job {}",
                    value_text(&reply["result"], "applied"),
                    value_text(&reply["jobId"], "-")
                )
                .map_err(write_err)
            }
        }
        HostAction::Kill { id, yes, confirm } => {
            check_op("kill")?;
            let base = format!("/api/host/1/profiles/{}/kill", encode_segment(id));
            let preview = local_body(exchange(host_post(&format!("{base}/preview"), json!({"hostId": host_id})))?)?;
            let plan = &preview["plan"];
            let plan_id = required_text(plan, "id")?;
            print_plan_summary(plan, io.stderr)?;
            confirm_plan(plan, *yes, confirm.as_deref(), io.stdin, io.interactive, io.stderr)?;
            let body = json!({"hostId": host_id, "requestId": new_request_id()?, "planId": plan_id});
            let reply = local_body(exchange(host_post(&format!("{base}/execute"), body))?)?;
            if json {
                writeln!(io.stdout, "{reply}").map_err(write_err)
            } else {
                writeln!(io.stdout, "{id}  kill  job {}", value_text(&reply["jobId"], "-")).map_err(write_err)
            }
        }
        HostAction::Checks { id } => {
            check_op("checks")?;
            let path = format!("/api/host/1/profiles/{}/checks", encode_segment(id));
            let reply = local_body(exchange(mcp::get(&path, "cli", CLIENT))?)?;
            if json {
                return writeln!(io.stdout, "{reply}").map_err(write_err);
            }
            let checks = reply["checks"].as_array().map(Vec::as_slice).unwrap_or_default();
            if checks.is_empty() {
                writeln!(io.stdout, "No checks for {id}").map_err(write_err)?;
            }
            for check in checks {
                let fix = check["fix"]["label"]
                    .as_str()
                    // A page of the desktop app is nothing to do here.
                    .filter(|_| !check["fix"]["kind"].as_str().is_some_and(|kind| kind.starts_with("open_")))
                    .map(|label| format!("  (fix: {label})"))
                    .unwrap_or_default();
                writeln!(
                    io.stdout,
                    "{}  {}  {}{fix}",
                    escape_control(value_text(&check["id"], "")),
                    value_text(&check["level"], ""),
                    escape_control(value_text(&check["text"], ""))
                )
                .map_err(write_err)?;
            }
            Ok(())
        }
        HostAction::CancelCountdown { id } => {
            check_op("cancelCountdown")?;
            let path = format!("/api/host/1/profiles/{}/countdown/cancel", encode_segment(id));
            let body = json!({"hostId": host_id, "requestId": new_request_id()?});
            let reply = local_body(exchange(host_post(&path, body))?)?;
            if json {
                writeln!(io.stdout, "{reply}").map_err(write_err)
            } else {
                writeln!(io.stdout, "{id}  countdown {}", value_text(&reply["result"], "-")).map_err(write_err)
            }
        }
        HostAction::CancelUpdate { id } | HostAction::CancelQueued { id } => {
            let (operation, rest, what) = if matches!(action, HostAction::CancelUpdate { .. }) {
                ("cancelUpdate", "update/cancel", "update")
            } else {
                ("cancelQueued", "queue/cancel", "queue")
            };
            check_op(operation)?;
            let path = format!("/api/host/1/profiles/{}/{rest}", encode_segment(id));
            let body = json!({"hostId": host_id, "requestId": new_request_id()?});
            let reply = local_body(exchange(host_post(&path, body))?)?;
            if json {
                writeln!(io.stdout, "{reply}").map_err(write_err)
            } else {
                writeln!(io.stdout, "{id}  {what} {}", value_text(&reply["result"], "-")).map_err(write_err)
            }
        }
        HostAction::CancelQueue { kind } => {
            check_op("cancelQueue")?;
            let body = json!({"hostId": host_id, "requestId": new_request_id()?, "kind": kind});
            let reply = local_body(exchange(host_post("/api/host/1/queue/cancel", body))?)?;
            if json {
                writeln!(io.stdout, "{reply}").map_err(write_err)
            } else {
                writeln!(io.stdout, "waiting {kind} {}", value_text(&reply["result"], "-")).map_err(write_err)
            }
        }
        HostAction::Backup { id } => {
            check_op("backupCreate")?;
            let path = format!("/api/host/1/profiles/{}/backups/create", encode_segment(id));
            let body = json!({"hostId": host_id, "requestId": new_request_id()?, "kind": "full"});
            let reply = local_body(exchange(host_post(&path, body))?)?;
            if json {
                writeln!(io.stdout, "{reply}").map_err(write_err)
            } else {
                writeln!(io.stdout, "{id}  backup  job {}", value_text(&reply["jobId"], "-")).map_err(write_err)
            }
        }
    }
}

fn legacy_fallback_run(action: &HostAction, json: bool, remote: bool) -> Option<Run> {
    let mut options = Options {
        json,
        remote,
        ..Options::default()
    };
    let (tool_name, mut args) = match action {
        HostAction::Start { id } => ("start_server", json!({"id": id})),
        HostAction::Update { id, validate: false, yes } => {
            options.yes = *yes;
            // The Hub asks for the id when the update restarts the server with no warning.
            let mut args = json!({"id": id});
            if *yes {
                args["confirm"] = json!(id);
            }
            ("update_server", args)
        }
        HostAction::Stop { id, minutes, reason, yes } => {
            options.yes = *yes;
            let mut args = json!({"id": id});
            if let Some(minutes) = minutes {
                args["minutes"] = json!(minutes);
            }
            if let Some(reason) = reason {
                args["reason"] = json!(reason);
            }
            ("stop_server", args)
        }
        HostAction::Restart { id, minutes, reason, yes } => {
            options.yes = *yes;
            let mut args = json!({"id": id});
            if let Some(minutes) = minutes {
                args["minutes"] = json!(minutes);
            }
            if let Some(reason) = reason {
                args["reason"] = json!(reason);
            }
            ("restart_server", args)
        }
        HostAction::Kill { id, yes, .. } => {
            options.yes = *yes;
            ("kill_server", json!({"id": id}))
        }
        HostAction::Backup { id } => ("backup_server", json!({"id": id})),
        _ => return None,
    };
    let tool = TOOLS.iter().find(|tool| tool.name == tool_name)?;
    if tool.risky(&args) && options.yes {
        args["confirm"] = args["id"].clone();
    }
    Some(Run { tool, args, options })
}

fn run_host_action(action: HostAction, json: bool, remote: Option<RemoteOptions>) -> u8 {
    let interactive = io::stdin().is_terminal();
    match remote {
        Some(remote) => {
            let needs_minutes = matches!(
                &action,
                HostAction::Stop { minutes: None, .. }
                    | HostAction::Restart { minutes: None, .. }
                    | HostAction::Bulk {
                        op: BulkKind::Stop | BulkKind::Restart,
                        minutes: None,
                        ..
                    }
            );
            let client = match host_client::Client::new(&remote.address, remote.trust.as_deref()) {
                Ok(client) => client,
                Err(error) => return print_error(&error.into(), json),
            };
            let peer = match client.probe(needs_minutes) {
                Ok(peer) => peer,
                Err(error) => return print_error(&error.into(), json),
            };
            let op_name = match &action {
                HostAction::Start { .. } => "start",
                HostAction::Update { .. } => "update",
                HostAction::Stop { .. } => "stop",
                HostAction::Restart { .. } => "restart",
                HostAction::Bulk { op, .. } => op.operation(),
                HostAction::CheckFix { .. } => "applyCheckFix",
                HostAction::Kill { .. } => "kill",
                HostAction::Backup { .. } => "backupCreate",
                HostAction::Checks { .. } => "checks",
                HostAction::CancelCountdown { .. } => "cancelCountdown",
                HostAction::CancelUpdate { .. } => "cancelUpdate",
                HostAction::CancelQueued { .. } => "cancelQueued",
                HostAction::CancelQueue { .. } => "cancelQueue",
            };
            let Some(caps) = peer.capabilities().filter(|_| peer.has_operation(op_name)).cloned() else {
                if let Some(fallback) = legacy_fallback_run(&action, json, true) {
                    return run_remote_with_peer(fallback, client, peer);
                }
                let refusal = peer.watch_only_refusal();
                if let (Some(_), HostAction::Checks { id }) = (&refusal, &action) {
                    return run_remote_with_peer(watch_only_read("list_checks", id, json), client, peer);
                }
                let unsupported = || ClientError::Remote {
                    exit: 1,
                    body: json!({"error": "unsupported", "message": format!("The remote Hub does not support host operation {op_name}")}),
                };
                return print_error(&refusal.map_or_else(unsupported, Into::into), json);
            };
            let prefetched_minutes = peer.countdown_minutes().ok();
            let action = match action {
                HostAction::Stop {
                    id,
                    minutes: None,
                    reason,
                    yes,
                } if prefetched_minutes.is_some() => HostAction::Stop {
                    id,
                    minutes: prefetched_minutes,
                    reason,
                    yes,
                },
                HostAction::Restart {
                    id,
                    minutes: None,
                    reason,
                    yes,
                } if prefetched_minutes.is_some() => HostAction::Restart {
                    id,
                    minutes: prefetched_minutes,
                    reason,
                    yes,
                },
                HostAction::Bulk {
                    op,
                    cluster,
                    minutes: None,
                    reason,
                    update,
                    one_first,
                    yes,
                    confirm,
                } if op.needs_minutes() && prefetched_minutes.is_some() => HostAction::Bulk {
                    op,
                    cluster,
                    minutes: prefetched_minutes,
                    reason,
                    update,
                    one_first,
                    yes,
                    confirm,
                },
                other => other,
            };
            let mut exchange = |request: mcp::PipeRequest| {
                let reply = if request.path.starts_with("/api/host/1/") {
                    client.exchange_host(&peer, op_name, request.method, &request.path, &request.body, request.timeout)?
                } else {
                    client.exchange(&peer, request.method, &request.path, &request.body, request.timeout)?
                };
                Ok(PipeReply {
                    v: 1,
                    status: reply.status,
                    body: reply.body,
                })
            };
            let mut out = io::stdout();
            let mut err = io::stderr();
            let mut stdin = io::stdin().lock();
            let mut host_io = HostIo {
                stdout: &mut out,
                stderr: &mut err,
                stdin: &mut stdin,
                interactive,
            };
            match execute_host_action(&action, &caps, json, &mut exchange, &mut host_io) {
                Ok(()) => 0,
                Err(error) => print_error(&error, json),
            }
        }
        None => {
            let caps = match pipe_client::exchange(mcp::get(CAPABILITIES, "cli", CLIENT)) {
                Ok(reply) if reply.ok() => reply.body,
                Ok(reply)
                    if reply.status == 404
                        || (reply.status == 403 && reply.body["error"].as_str() == Some("socket_administrator_required")) =>
                {
                    if let Some(fallback) = legacy_fallback_run(&action, json, false) {
                        return run(fallback, &mut pipe_client::exchange);
                    }
                    return print_error(
                        &ClientError::Remote {
                            exit: reply_exit(&reply),
                            body: reply.body,
                        },
                        json,
                    );
                }
                Ok(reply) => {
                    return print_error(
                        &ClientError::Remote {
                            exit: reply_exit(&reply),
                            body: reply.body,
                        },
                        json,
                    )
                }
                Err(error) => return print_error(&error, json),
            };
            let mut exchange = |request: mcp::PipeRequest| pipe_client::exchange(request);
            let mut out = io::stdout();
            let mut err = io::stderr();
            let mut stdin = io::stdin().lock();
            let mut host_io = HostIo {
                stdout: &mut out,
                stderr: &mut err,
                stdin: &mut stdin,
                interactive,
            };
            match execute_host_action(&action, &caps, json, &mut exchange, &mut host_io) {
                Ok(()) => 0,
                Err(error) => print_error(&error, json),
            }
        }
    }
}

fn create_key(
    options: KeyOptions,
    transport: &mut Transport<'_>,
    group: impl Fn() -> String,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> Result<(), ClientError> {
    let capabilities = key_body(transport(mcp::get(CAPABILITIES, "cli", CLIENT))?, &group)?;
    let host_id = required_text(&capabilities, "hostId")?;
    let request_id = new_request_id()?;
    let mut request = mcp::get(OPERATOR_KEYS, "cli", CLIENT);
    request.method = "POST";
    request.body = json!({
        "hostId": host_id, "requestId": request_id, "sets": options.sets, "expiresInDays": options.days,
        "label": options.label.as_deref().unwrap_or("hubctl key"),
    });
    let reply = key_body(transport(request)?, &group)?;
    if reply.get("token") == Some(&Value::Null) {
        return Err(ClientError::Internal(
            "The token was already shown and cannot be shown again.".into(),
        ));
    }
    let token = required_hex(&reply, "token")?;
    let id = required_text(&reply, "id")?;
    let expires = required_text(&reply, "expires")?;
    let sets = reply["sets"]
        .as_array()
        .ok_or_else(|| ClientError::Internal("The host reply has no valid sets".into()))?;
    let sets = sets
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| ClientError::Internal("The host reply has no valid sets".into()))?;
    let output_error = |error: io::Error| ClientError::Internal(format!("Could not print access key: {error}"));
    writeln!(stdout, "{token}").map_err(output_error)?;
    writeln!(
        stderr,
        "Key {id}, sets {}, expires {expires}. Store this token now. It is shown only once.",
        sets.join(",")
    )
    .map_err(output_error)
}

/// Lists, revokes or rotates an operator key. Listing never shows a token; rotation prints the new one alone.
fn manage_key(
    action: KeyAction,
    json: bool,
    transport: &mut Transport<'_>,
    group: impl Fn() -> String,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> Result<(), ClientError> {
    let output_error = |error: io::Error| ClientError::Internal(format!("Could not print access keys: {error}"));
    let (id, days) = match action {
        KeyAction::List => {
            let reply = key_body(transport(mcp::get(OPERATOR_KEYS, "cli", CLIENT))?, &group)?;
            if json {
                return writeln!(stdout, "{reply}").map_err(output_error);
            }
            let keys = reply["keys"].as_array().map(Vec::as_slice).unwrap_or_default();
            if keys.is_empty() {
                return writeln!(stdout, "No access keys").map_err(output_error);
            }
            for key in keys {
                let sets = key["sets"].as_array().map(Vec::as_slice).unwrap_or_default();
                let sets = sets.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",");
                writeln!(
                    stdout,
                    "{}  {sets}  expires {}  {}",
                    value_text(&key["id"], "-"),
                    value_text(&key["expires"], "-"),
                    value_text(&key["label"], "")
                )
                .map_err(output_error)?;
            }
            return Ok(());
        }
        KeyAction::Revoke { id } => (id, None),
        KeyAction::Rotate { id, days } => (id, Some(days)),
    };
    let capabilities = key_body(transport(mcp::get(CAPABILITIES, "cli", CLIENT))?, &group)?;
    let host_id = required_text(&capabilities, "hostId")?;
    let verb = if days.is_some() { "rotate" } else { "revoke" };
    let mut request = mcp::get(&format!("{OPERATOR_KEYS}/{}/{verb}", encode_segment(&id)), "cli", CLIENT);
    request.method = "POST";
    request.body = json!({"hostId": host_id, "requestId": new_request_id()?});
    if let Some(Some(days)) = days {
        request.body["expiresInDays"] = json!(days);
    }
    let reply = key_body(transport(request)?, &group)?;
    if days.is_none() {
        return if json {
            writeln!(stdout, "{reply}").map_err(output_error)
        } else {
            writeln!(stdout, "Key {id} revoked. Its token no longer works.").map_err(output_error)
        };
    }
    if reply.get("token") == Some(&Value::Null) {
        return Err(ClientError::Internal(
            "The token was already shown and cannot be shown again.".into(),
        ));
    }
    let token = required_hex(&reply, "token")?;
    let expires = required_text(&reply, "expires")?;
    writeln!(stdout, "{token}").map_err(output_error)?;
    writeln!(
        stderr,
        "Key {id} rotated, expires {expires}. The old token no longer works. Store this one now. It is shown only once."
    )
    .map_err(output_error)
}

fn parse_field_value(raw: &str, force_json: bool, current: Option<&Value>) -> Result<Value, ClientError> {
    if force_json {
        return serde_json::from_str(raw).map_err(|e| ClientError::Invalid(format!("Invalid JSON value: {e}")));
    }
    if matches!(current, Some(Value::String(_))) {
        return Ok(Value::String(raw.to_owned()));
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
        return Ok(parsed);
    }
    Ok(Value::String(raw.to_owned()))
}

fn require_capability(capabilities: &Value, operation: &str) -> Result<(), ClientError> {
    if capabilities_has_op(capabilities, operation) {
        Ok(())
    } else {
        Err(ClientError::Remote {
            exit: 14,
            body: json!({
                "error": "unsupported",
                "message": format!("This Hub does not support {operation}"),
            }),
        })
    }
}

fn check_capability(caps: &Value, operation: &str) -> Result<(), ClientError> {
    if caps["operations"].is_object() && !capabilities_has_op(caps, operation) {
        return Err(ClientError::Remote {
            exit: 14,
            body: json!({"error": "unsupported", "message": format!("This Hub does not support {operation}")}),
        });
    }
    Ok(())
}

fn print_plan_summary(plan: &Value, stderr: &mut impl Write) -> Result<(), ClientError> {
    let output_error = |error: io::Error| ClientError::Internal(format!("Could not print preview plan: {error}"));
    let targets = &plan["targets"];
    writeln!(
        stderr,
        "Preview plan {} (operation: {}, profile: {} / {}, state: {}, players online: {}, size: {} bytes)",
        value_text(&plan["id"], ""),
        value_text(&plan["operation"], ""),
        value_text(&targets["profileId"], ""),
        value_text(&targets["name"], ""),
        value_text(&targets["state"], ""),
        targets["playersOnline"].as_u64().unwrap_or(0),
        targets["sizeBytes"].as_u64().unwrap_or(0),
    )
    .map_err(output_error)?;
    if let Some(files) = targets["matchedFiles"].as_array() {
        writeln!(
            stderr,
            "  Restore archive: {} (scope: {}, {} file(s))",
            value_text(&targets["backupFileName"], ""),
            value_text(&targets["scope"], ""),
            files.len()
        )
        .map_err(output_error)?;
    }
    if let Some(undo_file) = targets["undoFile"].as_str() {
        writeln!(stderr, "  Undo snapshot: {undo_file}").map_err(output_error)?;
    }
    if let Some(delete_files) = targets["deleteFiles"].as_array() {
        writeln!(
            stderr,
            "  Archives to delete: {} (kept: {})",
            delete_files.len(),
            targets["keptCount"].as_u64().unwrap_or(0)
        )
        .map_err(output_error)?;
    }
    if targets["backup"].is_object() {
        writeln!(
            stderr,
            "  Pre-wipe backup: required={} map={} destination={}",
            targets["backup"]["required"].as_bool().unwrap_or(false),
            value_text(&targets["backup"]["map"], ""),
            value_text(&targets["backup"]["destination"], ""),
        )
        .map_err(output_error)?;
    }
    if let Some(warnings) = plan["warnings"].as_array() {
        for warning in warnings.iter().filter_map(Value::as_str) {
            writeln!(stderr, "  Warning: {warning}").map_err(output_error)?;
        }
    }
    Ok(())
}

fn confirm_plan(
    plan: &Value,
    yes: bool,
    confirm_arg: Option<&str>,
    stdin: &mut impl BufRead,
    is_tty: bool,
    stderr: &mut impl Write,
) -> Result<(), ClientError> {
    let profile_id = plan["targets"]["profileId"].as_str().unwrap_or_default();
    let profile_name = plan["targets"]["name"].as_str().unwrap_or_default();
    let matches_target = |text: &str| !text.is_empty() && (text == profile_id || (!profile_name.is_empty() && text == profile_name));
    if !yes {
        return Err(ClientError::Invalid(format!(
            "Destructive action not executed. Re-run with --yes --confirm \"{profile_id}\" (or server name \"{profile_name}\") to confirm."
        )));
    }
    if let Some(supplied) = confirm_arg {
        if matches_target(supplied) {
            return Ok(());
        }
        return Err(ClientError::Invalid(format!(
            "Confirmation {supplied:?} does not match server ID ({profile_id}) or server name ({profile_name})."
        )));
    }
    if !is_tty {
        return Err(ClientError::Invalid(format!(
            "Supply --confirm \"{profile_id}\" (or server name \"{profile_name}\") with --yes in non-interactive mode."
        )));
    }
    let io_err = |error: io::Error| ClientError::Internal(format!("Could not read confirmation: {error}"));
    write!(stderr, "Type the server name ({profile_name}) or ID ({profile_id}) to confirm: ").map_err(io_err)?;
    stderr.flush().map_err(io_err)?;
    let mut answer = String::new();
    stdin.read_line(&mut answer).map_err(io_err)?;
    let answer = answer.trim_end_matches(['\r', '\n']);
    if matches_target(answer) {
        Ok(())
    } else {
        Err(ClientError::Remote {
            exit: 13,
            body: json!({"error": "cancelled", "message": "Confirmation declined"}),
        })
    }
}

fn run_profile_rename(options: ProfileRenameOptions, json_out: bool, transport: &mut Transport<'_>) -> Result<String, ClientError> {
    let capabilities = local_body(transport(mcp::get(CAPABILITIES, "cli", CLIENT))?)?;
    require_capability(&capabilities, "profileRename")?;
    let host_id = required_text(&capabilities, "hostId")?.to_owned();
    let encoded_id = encode_segment(&options.id);

    let (base_revision, old_name) = match (options.base_revision, options.old_name) {
        (Some(rev), old) => (rev, old),
        (None, old) => {
            let profile_reply = local_body(transport(mcp::get(&format!("{PROFILES}/{encoded_id}"), "cli", CLIENT))?)?;
            let profile = &profile_reply["profile"];
            let rev = profile["revisions"]["identity_and_network"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ClientError::Internal("The profile reply has no identity_and_network revision".into()))?
                .to_owned();
            let old = old.or_else(|| profile["name"].as_str().map(str::to_owned));
            (rev, old)
        }
    };

    let request_id = match options.request_id {
        Some(id) => id,
        None => new_request_id()?,
    };
    let mut body = json!({
        "hostId": host_id,
        "requestId": request_id,
        "name": options.name,
        "baseRevision": base_revision,
    });
    if let Some(old_name) = old_name {
        body["oldName"] = json!(old_name);
    }

    let mut request = mcp::get(&format!("{PROFILES}/{encoded_id}/rename"), "cli", CLIENT);
    request.method = "POST";
    request.body = body;
    let reply = local_body(transport(request)?)?;
    if json_out {
        Ok(reply.to_string())
    } else {
        let name = value_text(&reply["profile"]["name"], &options.name);
        let job_id = value_text(&reply["jobId"], "");
        Ok(format!("{}  renamed  {name}  (job {job_id})", options.id))
    }
}

fn run_profile_edit(
    options: ProfileEditOptions,
    json_out: bool,
    transport: &mut Transport<'_>,
    stdin: &mut dyn Read,
) -> Result<String, ClientError> {
    const MAX_PROFILE_INPUT_BYTES: u64 = 64 * 1024;
    let capabilities = local_body(transport(mcp::get(CAPABILITIES, "cli", CLIENT))?)?;
    require_capability(&capabilities, "profileEdit")?;
    let host_id = required_text(&capabilities, "hostId")?.to_owned();
    let encoded_id = encode_segment(&options.id);

    let revisions = if options.revisions_stdin {
        let mut raw = Vec::new();
        stdin
            .take(MAX_PROFILE_INPUT_BYTES.saturating_add(1))
            .read_to_end(&mut raw)
            .map_err(|error| ClientError::Invalid(format!("Could not read --revisions from stdin: {error}")))?;
        if raw.len() as u64 > MAX_PROFILE_INPUT_BYTES {
            return Err(ClientError::Invalid(format!(
                "--revisions from stdin exceeds the {MAX_PROFILE_INPUT_BYTES}-byte limit"
            )));
        }
        let text = String::from_utf8(raw).map_err(|_| ClientError::Invalid("--revisions from stdin must be valid UTF-8".into()))?;
        let parsed: Value = serde_json::from_str(&text).map_err(|e| ClientError::Invalid(format!("--revisions: {e}")))?;
        if !parsed.is_object() {
            return Err(ClientError::Invalid("--revisions must be a JSON object".into()));
        }
        parsed
    } else if let Some(revisions_json) = options.revisions_json {
        revisions_json
    } else {
        let group = options
            .group
            .as_deref()
            .ok_or_else(|| ClientError::Invalid("Missing --group".into()))?;
        let is_passwords = group == "passwords";
        let mut explicit_bases = std::collections::BTreeMap::new();
        for (k, v, force_json) in &options.bases {
            explicit_bases.insert(k.as_str(), (v.as_str(), *force_json));
        }
        let mut resolved_sets: Vec<(String, String, bool)> = options.sets;
        for (field, path) in &options.set_files {
            let bytes = read_local_file_bounded(path, MAX_PROFILE_INPUT_BYTES)?;
            let text =
                String::from_utf8(bytes).map_err(|_| ClientError::Invalid(format!("--set-file {field}: {path} must be valid UTF-8")))?;
            let value = text
                .strip_suffix("\r\n")
                .or_else(|| text.strip_suffix('\n'))
                .unwrap_or(&text)
                .to_owned();
            resolved_sets.push((field.clone(), value, false));
        }
        let need_fetch = options.base_revision.is_none()
            || (!is_passwords
                && resolved_sets
                    .iter()
                    .map(|(k, _, _)| k.as_str())
                    .chain(options.unsets.iter().map(String::as_str))
                    .any(|field| !explicit_bases.contains_key(field)));
        let fetched = if need_fetch {
            let reply = local_body(transport(mcp::get(
                &format!("{PROFILES}/{encoded_id}?include=settings"),
                "cli",
                CLIENT,
            ))?)?;
            Some(reply["profile"].clone())
        } else {
            None
        };
        let base_revision = match options.base_revision {
            Some(rev) => rev,
            None => fetched
                .as_ref()
                .and_then(|p| p["revisions"][group].as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ClientError::Internal(format!("The profile reply has no revision for group {group}")))?
                .to_owned(),
        };
        let current_group = fetched.as_ref().and_then(|p| p["settings"][group].as_object());
        let mut fields = serde_json::Map::new();
        for (field, raw_val, force_json) in &resolved_sets {
            let current = current_group.and_then(|m| m.get(field));
            let value = if is_passwords && !*force_json {
                Value::String(raw_val.clone())
            } else {
                parse_field_value(raw_val, *force_json, current)?
            };
            if is_passwords {
                fields.insert(field.clone(), json!({"value": value}));
            } else {
                let base = match explicit_bases.get(field.as_str()) {
                    Some((raw_base, base_json)) => parse_field_value(raw_base, *base_json, current)?,
                    None => current
                        .cloned()
                        .ok_or_else(|| ClientError::Invalid(format!("Unknown field '{field}' in group '{group}'")))?,
                };
                fields.insert(field.clone(), json!({"base": base, "value": value}));
            }
        }
        for field in &options.unsets {
            let current = current_group.and_then(|m| m.get(field));
            if is_passwords {
                fields.insert(field.clone(), json!({"value": Value::Null}));
            } else {
                let base = match explicit_bases.get(field.as_str()) {
                    Some((raw_base, base_json)) => parse_field_value(raw_base, *base_json, current)?,
                    None => current
                        .cloned()
                        .ok_or_else(|| ClientError::Invalid(format!("Unknown field '{field}' in group '{group}'")))?,
                };
                fields.insert(field.clone(), json!({"base": base, "value": Value::Null}));
            }
        }
        json!({
            group: {
                "baseRevision": base_revision,
                "fields": fields,
            }
        })
    };

    let request_id = match options.request_id {
        Some(id) => id,
        None => new_request_id()?,
    };
    let mut request = mcp::get(&format!("{PROFILES}/{encoded_id}/edit"), "cli", CLIENT);
    request.method = "POST";
    request.body = json!({
        "hostId": host_id,
        "requestId": request_id,
        "revisions": revisions,
    });
    let reply = local_body(transport(request)?)?;
    if json_out {
        Ok(reply.to_string())
    } else {
        let changed = reply["changedFields"]
            .as_array()
            .map(|items| items.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))
            .unwrap_or_default();
        let job_id = value_text(&reply["jobId"], "");
        Ok(format!("{}  edited  {changed}  (job {job_id})", options.id))
    }
}

fn post_host_json(transport: &mut Transport<'_>, path: &str, body: Value) -> Result<Value, ClientError> {
    local_body(transport(host_post(path, body))?)
}

fn host_id_from_capabilities(transport: &mut Transport<'_>, operation: &str) -> Result<String, ClientError> {
    let capabilities = local_body(transport(mcp::get(CAPABILITIES, "cli", CLIENT))?)?;
    check_capability(&capabilities, operation)?;
    required_text(&capabilities, "hostId").map(str::to_owned)
}

fn with_host_transport<T>(
    remote: Option<RemoteOptions>,
    operation: &str,
    work: impl FnOnce(&mut Transport<'_>) -> Result<T, ClientError>,
) -> Result<T, ClientError> {
    match remote {
        None => work(&mut pipe_client::exchange),
        Some(remote) => {
            let client = host_client::Client::new(&remote.address, remote.trust.as_deref())?;
            let peer = client.probe(false)?;
            let Some(caps) = peer.capabilities().filter(|_| peer.has_operation(operation)).cloned() else {
                return Err(peer
                    .watch_only_refusal()
                    .map_or_else(|| unsupported_operation(operation), Into::into));
            };
            let mut transport = |request: mcp::PipeRequest| {
                if request.path == CAPABILITIES {
                    return Ok(PipeReply {
                        v: 1,
                        status: 200,
                        body: caps.clone(),
                    });
                }
                let reply = client.exchange_host(&peer, operation, request.method, &request.path, &request.body, request.timeout)?;
                Ok(PipeReply {
                    v: 1,
                    status: reply.status,
                    body: reply.body,
                })
            };
            work(&mut transport)
        }
    }
}

fn print_mod_plan(plan: &Value, stderr: &mut impl Write) -> Result<(), ClientError> {
    let write_err = |error: io::Error| ClientError::Internal(format!("Could not print preview plan: {error}"));
    let op = value_text(&plan["operation"], "mod_operation");
    let targets = &plan["targets"];
    let profile_id = value_text(&targets["profileId"], "");
    let name = value_text(&targets["name"], "");
    let folders = targets["folderCount"].as_u64().unwrap_or(0);
    let size = targets["sizeBytes"].as_u64().unwrap_or(0);
    writeln!(stderr, "Preview plan for {op}: server {profile_id} ({name})").map_err(write_err)?;
    writeln!(stderr, "  Targets: {folders} folder(s), {size} bytes").map_err(write_err)?;
    if let Some(warnings) = plan["warnings"].as_array() {
        for warning in warnings.iter().filter_map(Value::as_str) {
            writeln!(stderr, "  Warning: {warning}").map_err(write_err)?;
        }
    }
    Ok(())
}

fn run_host_mods(
    cmd: HostMods,
    transport: &mut Transport<'_>,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> Result<(), ClientError> {
    let write_err = |error: io::Error| ClientError::Internal(format!("Could not print mod result: {error}"));
    let base = format!("/api/host/1/profiles/{}/mods", encode_segment(&cmd.profile_id));
    let op_name = cmd.action.operation();
    let reply = match cmd.action {
        ModsAction::List => local_body(transport(mcp::get(&base, "cli", CLIENT))?)?,
        ModsAction::Add {
            mods,
            base_revision,
            force,
        } => {
            let host_id = host_id_from_capabilities(transport, op_name)?;
            let mut body = json!({"hostId": host_id, "requestId": new_request_id()?, "mods": mods});
            if let Some(rev) = base_revision {
                body["baseRevision"] = json!(rev);
            }
            if force {
                body["force"] = json!(true);
            }
            post_host_json(transport, &format!("{base}/add"), body)?
        }
        ModsAction::Remove {
            mods,
            all,
            base_revision,
            force,
        } => {
            let host_id = host_id_from_capabilities(transport, op_name)?;
            let mut body = json!({"hostId": host_id, "requestId": new_request_id()?});
            if all {
                body["all"] = json!(true);
            } else if let Some(ids) = mods {
                body["mods"] = json!(ids);
            }
            if let Some(rev) = base_revision {
                body["baseRevision"] = json!(rev);
            }
            if force {
                body["force"] = json!(true);
            }
            post_host_json(transport, &format!("{base}/remove"), body)?
        }
        ModsAction::Update {
            set,
            order,
            sync_targets,
            replace,
            auto_managed_mods,
            clean_mods_on_start,
            reset_mods_on_restart,
            base_revision,
            force,
        } => {
            let host_id = host_id_from_capabilities(transport, op_name)?;
            let mut body = json!({"hostId": host_id, "requestId": new_request_id()?});
            if let Some(set) = set {
                body["set"] = set;
            }
            if let Some(order) = order {
                body["order"] = json!(order);
            }
            if let Some(targets) = sync_targets {
                body["syncTargets"] = json!(targets);
            }
            if let Some(replace) = replace {
                body["replace"] = json!(replace);
            }
            if let Some(value) = auto_managed_mods {
                body["autoManagedMods"] = json!(value);
            }
            if let Some(value) = clean_mods_on_start {
                body["cleanModsOnStart"] = json!(value);
            }
            if let Some(value) = reset_mods_on_restart {
                body["resetModsOnRestart"] = json!(value);
            }
            if let Some(rev) = base_revision {
                body["baseRevision"] = json!(rev);
            }
            if force {
                body["force"] = json!(true);
            }
            post_host_json(transport, &format!("{base}/update"), body)?
        }
        ModsAction::Copy {
            target_profile_id,
            replace,
            include_passive,
            include_disabled,
            include_dev,
            preview,
            base_revision,
            copy_revision,
            force,
        } => {
            let host_id = host_id_from_capabilities(transport, if replace { "modCopyRevision" } else { op_name })?;
            let mut body = json!({
                "hostId": host_id,
                "targetProfileId": target_profile_id,
                "replace": replace,
                "includePassive": include_passive,
                "includeDisabled": include_disabled,
                "includeDev": include_dev,
            });
            if preview {
                body["preview"] = json!(true);
            } else {
                body["requestId"] = json!(new_request_id()?);
            }
            if let Some(rev) = base_revision {
                body["baseRevision"] = json!(rev);
            }
            if let Some(rev) = copy_revision {
                body["copyRevision"] = json!(rev);
            }
            if force {
                body["force"] = json!(true);
            }
            post_host_json(transport, &format!("{base}/copy"), body)?
        }
        ModsAction::Import {
            list_file,
            folder,
            replace,
            copy_files,
            preview,
            base_revision,
            force,
        } => {
            let host_id = host_id_from_capabilities(transport, op_name)?;
            let mut body = json!({"hostId": host_id});
            if !preview {
                body["requestId"] = json!(new_request_id()?);
            } else {
                body["preview"] = json!(true);
            }
            if let Some(file) = list_file {
                body["listFile"] = json!(file);
            }
            if let Some(dir) = folder {
                body["folder"] = json!(dir);
            }
            if replace {
                body["replace"] = json!(true);
            }
            if copy_files {
                body["copyFiles"] = json!(true);
            }
            if let Some(rev) = base_revision {
                body["baseRevision"] = json!(rev);
            }
            if force {
                body["force"] = json!(true);
            }
            post_host_json(transport, &format!("{base}/import"), body)?
        }
        ModsAction::Destructive(op) => {
            let host_id = host_id_from_capabilities(transport, op_name)?;
            let preview_path = format!("{base}/{}/preview", op.slug());
            let preview = post_host_json(transport, &preview_path, json!({"hostId": host_id}))?;
            let plan = &preview["plan"];
            let plan_id = required_text(plan, "id")?.to_owned();
            print_mod_plan(plan, stderr)?;
            let target_id = plan["targets"]["profileId"].as_str().unwrap_or(&cmd.profile_id);
            let target_name = plan["targets"]["name"].as_str().unwrap_or("");
            if !cmd.yes {
                return Err(ClientError::Invalid(format!(
                    "Destructive mod action requires --yes and --confirm <server-id-or-name> (server id: {target_id}, name: {target_name})"
                )));
            }
            let Some(confirm) = cmd.confirm.as_deref() else {
                return Err(ClientError::Invalid(format!(
                    "Destructive mod action requires --confirm matching server id ({target_id}) or name ({target_name})"
                )));
            };
            if confirm != target_id && (target_name.is_empty() || confirm != target_name) {
                return Err(ClientError::Invalid(format!(
                    "--confirm must match server id ({target_id}) or name ({target_name})"
                )));
            }
            let execute_path = format!("{base}/{}/execute", op.slug());
            post_host_json(
                transport,
                &execute_path,
                json!({"hostId": host_id, "requestId": new_request_id()?, "planId": plan_id}),
            )?
        }
    };
    if cmd.json {
        writeln!(stdout, "{reply}").map_err(write_err)?;
    } else {
        if let Some(warning) = reply["warning"].as_str() {
            writeln!(stderr, "Warning: {warning}").map_err(write_err)?;
        }
        writeln!(stdout, "{}", serde_json::to_string_pretty(&reply).unwrap_or_default()).map_err(write_err)?;
    }
    Ok(())
}

fn run_host_backup(
    cmd: HostBackupCommand,
    transport: &mut Transport<'_>,
    stdin: &mut impl BufRead,
    is_tty: bool,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> Result<(), ClientError> {
    let caps = local_body(transport(mcp::get(CAPABILITIES, "cli", CLIENT))?)?;
    let host_id = required_text(&caps, "hostId")?.to_owned();
    let base = format!("/api/host/1/profiles/{}", encode_segment(&cmd.profile_id));
    let output_error = |error: io::Error| ClientError::Internal(format!("Could not write CLI output: {error}"));

    match cmd.action {
        HostBackupAction::List => {
            check_capability(&caps, "backups")?;
            let reply = local_body(transport(mcp::get(&format!("{base}/backups"), "cli", CLIENT))?)?;
            if cmd.json {
                writeln!(stdout, "{reply}").map_err(output_error)?;
            } else {
                let list = reply["backups"].as_array().map(Vec::as_slice).unwrap_or_default();
                if list.is_empty() {
                    writeln!(stdout, "No backups found for {}", cmd.profile_id).map_err(output_error)?;
                } else {
                    for entry in list {
                        writeln!(
                            stdout,
                            "{}  {}  {} bytes  {}  verified={}  owner={}{}",
                            value_text(&entry["fileName"], ""),
                            value_text(&entry["utc"], ""),
                            entry["sizeBytes"].as_u64().unwrap_or(0),
                            value_text(&entry["kind"], ""),
                            entry["verified"].as_bool().unwrap_or(false),
                            value_text(&entry["owner"], ""),
                            match entry["keptFor"].as_str() {
                                Some("world_shrank") => "  kept: before the world shrank",
                                Some("after_world_shrank") => "  kept: after the world shrank",
                                Some("before_update") => "  kept: before an update",
                                _ => "",
                            },
                        )
                        .map_err(output_error)?;
                    }
                }
            }
            Ok(())
        }
        HostBackupAction::Download { file, output } => {
            check_capability(&caps, "backupDownload")?;
            let listing = local_body(transport(mcp::get(&format!("{base}/backups"), "cli", CLIENT))?)?;
            if listing["hostId"] != host_id || listing["profileId"] != cmd.profile_id || listing["backupGrants"]["download"] != true {
                return Err(ClientError::Invalid(
                    "The selected host and operator must allow backup downloads.".into(),
                ));
            }
            let row = listing["backups"]
                .as_array()
                .and_then(|rows| rows.iter().find(|row| row["fileName"] == file))
                .ok_or_else(|| ClientError::Invalid("Backup not found on the selected server.".into()))?;
            let failed = |e: io::Error| match e.kind() {
                io::ErrorKind::AlreadyExists | io::ErrorKind::InvalidInput => ClientError::Invalid(e.to_string()),
                _ => ClientError::Internal(format!("Could not save the selected backup: {e}")),
            };
            let mut download =
                host_client::download::Download::new(&host_id, &cmd.profile_id, row, std::path::Path::new(&output)).map_err(failed)?;
            loop {
                let reply = post_host_json(transport, &format!("{base}/backups/download"), download.request())?;
                if download.receive(&reply).map_err(failed)? {
                    break;
                }
            }
            let (bytes, _) = download.progress();
            if cmd.json {
                writeln!(stdout, "{}", json!({"fileName":file,"sizeBytes":bytes,"saved":true})).map_err(output_error)?;
            } else {
                writeln!(stdout, "Saved {bytes} bytes to {output}").map_err(output_error)?;
            }
            Ok(())
        }
        HostBackupAction::Create { kind } => {
            check_capability(&caps, "backupCreate")?;
            let request_id = new_request_id()?;
            let reply = local_body(transport(host_post(
                &format!("{base}/backups/create"),
                json!({"hostId": host_id, "requestId": request_id, "kind": kind}),
            ))?)?;
            if cmd.json {
                writeln!(stdout, "{reply}").map_err(output_error)?;
            } else {
                writeln!(
                    stdout,
                    "Backup ({kind}) accepted (job {})",
                    value_text(&reply["jobId"], "unrecorded")
                )
                .map_err(output_error)?;
            }
            Ok(())
        }
        HostBackupAction::Search { query, limit } => {
            check_capability(&caps, "backupPlayerSearch")?;
            let mut body = json!({"hostId": host_id, "query": query});
            if let Some(limit) = limit {
                body["limit"] = json!(limit);
            }
            let reply = local_body(transport(host_post(&format!("{base}/backups/player-search"), body))?)?;
            if cmd.json {
                writeln!(stdout, "{reply}").map_err(output_error)?;
            } else {
                let notes = host_client::SearchNotes::of(&reply, "No matching players or tribes found");
                if let Some(text) = notes.nobody {
                    writeln!(stdout, "{text}").map_err(output_error)?;
                }
                for item in reply["results"].as_array().into_iter().flatten() {
                    writeln!(
                        stdout,
                        "{}  {}  {}  {}  ({} bytes)",
                        value_text(&item["backupFileName"], ""),
                        value_text(&item["utc"], ""),
                        value_text(&item["who"], ""),
                        value_text(&item["file"], ""),
                        item["sizeBytes"].as_u64().unwrap_or(0),
                    )
                    .map_err(output_error)?;
                }
                for text in notes.folder.into_iter().chain(notes.unreadable.as_deref()) {
                    writeln!(stderr, "{text}").map_err(output_error)?;
                }
                if reply["truncated"] == true {
                    writeln!(stderr, "Results were truncated at the result limit.").map_err(output_error)?;
                }
            }
            Ok(())
        }
        HostBackupAction::Restore {
            file,
            scope,
            target,
            allow_other_owner,
        } => {
            check_capability(&caps, "backupRestore")?;
            let mut preview_body = json!({"hostId": host_id, "backupFileName": file, "scope": scope});
            if let Some(target) = target {
                preview_body["file"] = json!(target);
            }
            if allow_other_owner {
                preview_body["allowOtherOwner"] = json!(true);
            }
            execute_destructive_backup(
                &base,
                "backups/restore",
                &host_id,
                preview_body,
                cmd.yes,
                cmd.confirm.as_deref(),
                cmd.json,
                transport,
                stdin,
                is_tty,
                stdout,
                stderr,
            )
        }
        HostBackupAction::UndoRestore => {
            check_capability(&caps, "backupUndoRestore")?;
            execute_destructive_backup(
                &base,
                "backups/undo-restore",
                &host_id,
                json!({"hostId": host_id}),
                cmd.yes,
                cmd.confirm.as_deref(),
                cmd.json,
                transport,
                stdin,
                is_tty,
                stdout,
                stderr,
            )
        }
        HostBackupAction::Wipe => {
            check_capability(&caps, "wipe")?;
            execute_destructive_backup(
                &base,
                "wipe",
                &host_id,
                json!({"hostId": host_id}),
                cmd.yes,
                cmd.confirm.as_deref(),
                cmd.json,
                transport,
                stdin,
                is_tty,
                stdout,
                stderr,
            )
        }
        HostBackupAction::SideList { player } => {
            check_capability(&caps, if player { "playerBackups" } else { "settingsBackups" })?;
            let kind = if player { "players" } else { "settings" };
            let reply = local_body(transport(mcp::get(&format!("{base}/backups/{kind}"), "cli", CLIENT))?)?;
            if cmd.json {
                writeln!(stdout, "{reply}").map_err(output_error)?;
            } else {
                let list = reply["backups"].as_array().map(Vec::as_slice).unwrap_or_default();
                if list.is_empty() {
                    writeln!(stdout, "No {kind} backups found for {}", cmd.profile_id).map_err(output_error)?;
                }
                for entry in list {
                    writeln!(
                        stdout,
                        "{}  {}  {} bytes{}",
                        value_text(&entry["fileName"], ""),
                        value_text(&entry["utc"], ""),
                        entry["sizeBytes"].as_u64().unwrap_or(0),
                        entry["name"].as_str().map(|name| format!("  {name}")).unwrap_or_default(),
                    )
                    .map_err(output_error)?;
                }
            }
            Ok(())
        }
        HostBackupAction::SettingsNow => {
            check_capability(&caps, "settingsBackupCreate")?;
            let reply = local_body(transport(host_post(
                &format!("{base}/backups/settings/create"),
                json!({"hostId": host_id, "requestId": new_request_id()?}),
            ))?)?;
            if cmd.json {
                writeln!(stdout, "{reply}").map_err(output_error)
            } else {
                writeln!(
                    stdout,
                    "settings backup accepted (job {})",
                    value_text(&reply["jobId"], "unrecorded")
                )
                .map_err(output_error)
            }
        }
        HostBackupAction::SideChange { player, restore, file } => {
            let operation = match (player, restore) {
                (true, true) => "playerBackupRestore",
                (true, false) => "playerBackupDelete",
                (false, true) => "settingsBackupRestore",
                (false, false) => "settingsBackupDelete",
            };
            check_capability(&caps, operation)?;
            let subpath = format!(
                "backups/{}/{}",
                if player { "players" } else { "settings" },
                if restore { "restore" } else { "delete" }
            );
            execute_destructive_backup(
                &base,
                &subpath,
                &host_id,
                json!({"hostId": host_id, "fileName": file}),
                cmd.yes,
                cmd.confirm.as_deref(),
                cmd.json,
                transport,
                stdin,
                is_tty,
                stdout,
                stderr,
            )
        }
        HostBackupAction::Folder { folder } => {
            check_capability(&caps, "backupFolderMove")?;
            execute_destructive_backup(
                &base,
                "backups/folder",
                &host_id,
                json!({"hostId": host_id, "folder": folder}),
                cmd.yes,
                cmd.confirm.as_deref(),
                cmd.json,
                transport,
                stdin,
                is_tty,
                stdout,
                stderr,
            )
        }
        HostBackupAction::Cancel => {
            check_capability(&caps, "backupCancel")?;
            let reply = local_body(transport(host_post(
                &format!("{base}/backups/cancel"),
                json!({"hostId": host_id, "requestId": new_request_id()?}),
            ))?)?;
            if cmd.json {
                writeln!(stdout, "{reply}").map_err(output_error)
            } else {
                writeln!(stdout, "Backup cancelled").map_err(output_error)
            }
        }
        HostBackupAction::KeepWorld => {
            check_capability(&caps, "backupKeepWorld")?;
            execute_destructive_backup(
                &base,
                "backups/keep-world",
                &host_id,
                json!({"hostId": host_id}),
                cmd.yes,
                cmd.confirm.as_deref(),
                cmd.json,
                transport,
                stdin,
                is_tty,
                stdout,
                stderr,
            )
        }
        HostBackupAction::Prune => {
            check_capability(&caps, "backupPrune")?;
            execute_destructive_backup(
                &base,
                "backups/prune",
                &host_id,
                json!({"hostId": host_id}),
                cmd.yes,
                cmd.confirm.as_deref(),
                cmd.json,
                transport,
                stdin,
                is_tty,
                stdout,
                stderr,
            )
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_destructive_backup(
    base: &str,
    subpath: &str,
    host_id: &str,
    preview_body: Value,
    yes: bool,
    confirm_arg: Option<&str>,
    json_out: bool,
    transport: &mut Transport<'_>,
    stdin: &mut impl BufRead,
    is_tty: bool,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> Result<(), ClientError> {
    let deletes_files = preview_body["deleteFiles"] == true;
    let preview = local_body(transport(host_post(&format!("{base}/{subpath}/preview"), preview_body))?)?;
    let plan = &preview["plan"];
    let plan_id = required_text(plan, "id")?.to_owned();
    print_plan_summary(plan, stderr)?;
    confirm_plan(plan, yes, confirm_arg, stdin, is_tty, stderr)?;
    let request_id = new_request_id()?;
    let wipes = subpath == "wipe";
    let mut reply = transport(host_post(
        &format!("{base}/{subpath}/execute"),
        json!({"hostId": host_id, "requestId": request_id, "planId": plan_id}),
    ))
    .and_then(local_body)
    .map_err(|error| maybe_going_on(error, wipes, &request_id))?;
    let output_error = |error: io::Error| ClientError::Internal(format!("Could not write CLI output: {error}"));
    // An older host answers once the wipe is over.
    let wiped = reply["result"] == "wiped";
    // The server is gone from the list whether or not its files could be deleted, so this waits to say which. A wipe
    // goes on after the host's answer, and can still fail.
    let followed = reply["jobId"]
        .as_str()
        .filter(|_| deletes_files || wipes && !wiped)
        .map(str::to_owned);
    let mut follow = |job: &str| {
        let id = value_text(&plan["targets"]["profileId"], "");
        let mut console = ConsoleProgress::new(io::stderr());
        let mut progress = Progress::new(&mut console, None);
        let request = (job, Some(request_id.as_str()));
        mcp::wait_host_job(id, request, Duration::ZERO, ("cli", CLIENT), transport, &mut progress).and_then(local_body)
    };
    if json_out {
        if let Some(job) = &followed {
            reply["job"] = follow(job)?["job"].take();
            if wipes {
                (reply["result"], reply["backupKept"]) = (json!("wiped"), json!(true));
            }
        }
        writeln!(stdout, "{reply}").map_err(output_error)?;
    } else {
        writeln!(
            stdout,
            "{} accepted (job {})",
            value_text(&plan["operation"], subpath),
            value_text(&reply["jobId"], "unrecorded")
        )
        .map_err(output_error)?;
        if let Some(warning) = reply["warning"].as_str() {
            writeln!(stderr, "Warning: {warning}").map_err(output_error)?;
        }
        if let Some(job) = &followed {
            let what = if wipes {
                "Backing up and wiping the world"
            } else {
                "Deleting the files"
            };
            writeln!(stderr, "{what}. Waiting for the host to finish.").map_err(output_error)?;
            follow(job)?;
        }
        if wiped || followed.is_some() && wipes {
            writeln!(stdout, "The world was wiped. A backup was kept.").map_err(output_error)?;
        } else if followed.is_some() {
            writeln!(stdout, "The server was removed and its files were deleted").map_err(output_error)?;
        }
    }
    Ok(())
}

/// `error` from asking a host to carry out a plan. With no answer in time the host may still be at work, as one from
/// before wipes ran as jobs is until the wipe is over, so a script must not take it for a failure and send it again.
fn maybe_going_on(error: ClientError, wipes: bool, request_id: &str) -> ClientError {
    let mut body = error.body();
    if !matches!(body["error"].as_str(), Some("timeout" | "remote_connection")) || body["refused"] == true {
        return error;
    }
    let what = if wipes { "The wipe" } else { "The work" };
    let reason = error.message().trim_end_matches('.');
    body["message"] = json!(format!(
        "{reason}. {what} may still be going on, so look at the server before trying again."
    ));
    body["outcome"] = json!("unknown");
    body["requestId"] = json!(request_id);
    ClientError::Remote {
        exit: client_exit(&error),
        body,
    }
}

const TRANSFERS: &str = "/api/host/1/transfers";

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
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

const MAX_LOCAL_FILE_BYTES: u64 = 64 * 1024 * 1024;

fn read_local_file_bounded(path: &str, max_bytes: u64) -> Result<Vec<u8>, ClientError> {
    let mut open = std::fs::OpenOptions::new();
    open.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.custom_flags(libc::O_NONBLOCK);
    }
    let file = open
        .open(path)
        .map_err(|error| ClientError::Invalid(format!("Could not read {path}: {error}")))?;
    let meta = file
        .metadata()
        .map_err(|error| ClientError::Invalid(format!("Could not read {path}: {error}")))?;
    if !meta.is_file() {
        return Err(ClientError::Invalid(format!("{path} is not a regular file")));
    }
    if meta.len() > max_bytes {
        return Err(ClientError::Invalid(format!("{path} exceeds the {max_bytes}-byte limit")));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len().min(max_bytes)).unwrap_or(0));
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| ClientError::Invalid(format!("Could not read {path}: {error}")))?;
    if bytes.len() as u64 > max_bytes {
        return Err(ClientError::Invalid(format!("{path} exceeds the {max_bytes}-byte limit")));
    }
    Ok(bytes)
}

fn read_local_file(path: &str) -> Result<Vec<u8>, ClientError> {
    read_local_file_bounded(path, MAX_LOCAL_FILE_BYTES)
}

/// The INI file as the host has it now, for its revision and the values a key edit is based on.
fn current_ini(transport: &mut Transport<'_>, profile_id: &str, file: &str) -> Result<Value, ClientError> {
    let path = format!("{PROFILES}/{}/ini?file={}", encode_segment(profile_id), encode_segment(file));
    let reply = local_body(transport(mcp::get(&path, "cli", CLIENT))?)?;
    Ok(reply["file"].clone())
}

fn current_revision(current: &Value) -> Result<String, ClientError> {
    current["revision"]
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| ClientError::Internal("The INI reply has no revision".into()))
}

fn write_accepted(reply: &Value, what: &str, stdout: &mut impl Write, stderr: &mut impl Write) -> Result<(), ClientError> {
    let output_error = |error: io::Error| ClientError::Internal(format!("Could not write CLI output: {error}"));
    writeln!(stdout, "{what} accepted (job {})", value_text(&reply["jobId"], "unrecorded")).map_err(output_error)?;
    if let Some(warning) = reply["warning"].as_str() {
        writeln!(stderr, "Warning: {warning}").map_err(output_error)?;
    }
    Ok(())
}

fn run_host_files(
    cmd: HostFilesCommand,
    transport: &mut Transport<'_>,
    stdin: &mut impl BufRead,
    is_tty: bool,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> Result<(), ClientError> {
    let caps = local_body(transport(mcp::get(CAPABILITIES, "cli", CLIENT))?)?;
    check_capability(&caps, cmd.action.operation())?;
    let host_id = required_text(&caps, "hostId")?.to_owned();
    let base = format!("{PROFILES}/{}", encode_segment(&cmd.profile_id));
    let output_error = |error: io::Error| ClientError::Internal(format!("Could not write CLI output: {error}"));
    let request_id = || cmd.request_id.clone().map_or_else(new_request_id, Ok);
    let (reply, what) = match cmd.action {
        HostFilesAction::IniRead { file } => {
            let query = file.map(|file| format!("?file={}", encode_segment(&file))).unwrap_or_default();
            let reply = local_body(transport(mcp::get(&format!("{base}/ini{query}"), "cli", CLIENT))?)?;
            if cmd.json {
                writeln!(stdout, "{reply}").map_err(output_error)?;
            } else if reply["file"].is_object() {
                write!(stdout, "{}", value_text(&reply["file"]["content"], "")).map_err(output_error)?;
                writeln!(stderr, "revision {}", value_text(&reply["file"]["revision"], "")).map_err(output_error)?;
            } else if let Some(files) = reply["files"].as_object() {
                for (name, view) in files {
                    writeln!(
                        stdout,
                        "{name}  {}  {} bytes  exists={}",
                        value_text(&view["revision"], ""),
                        view["sizeBytes"].as_u64().unwrap_or(0),
                        view["exists"].as_bool().unwrap_or(false)
                    )
                    .map_err(output_error)?;
                }
            }
            return Ok(());
        }
        HostFilesAction::IniEdit {
            file,
            content,
            content_file,
            edits,
            base_revision,
            force,
        } => {
            let content = match (content, content_file) {
                (Some(content), _) => Some(content),
                (None, Some(path)) => Some(
                    String::from_utf8(read_local_file(&path)?)
                        .map_err(|_| ClientError::Invalid(format!("{path} is not UTF-8 text; upload it with transfer upload")))?,
                ),
                (None, None) => None,
            };
            // Without an explicit revision the file is read now, and each edited key's value as read becomes its
            // base, so an edit to another key meanwhile still applies and one to the same key is refused.
            let current = match base_revision {
                Some(_) => None,
                None => Some(current_ini(transport, &cmd.profile_id, &file)?),
            };
            let base_revision = match (base_revision, &current) {
                (Some(revision), _) => revision,
                (None, Some(current)) => current_revision(current)?,
                (None, None) => unreachable!("read above"),
            };
            let mut body = json!({"hostId": host_id, "requestId": request_id()?, "file": file, "baseRevision": base_revision});
            if let Some(content) = content {
                body["content"] = json!(content);
            } else {
                let keys = current.as_ref().and_then(|current| current["keys"].as_array());
                let edits: Vec<Value> = edits
                    .into_iter()
                    .map(|mut edit| {
                        if let Some(keys) = keys {
                            let same = |field: &str, entry: &Value| {
                                entry[field]
                                    .as_str()
                                    .unwrap_or_default()
                                    .eq_ignore_ascii_case(edit[field].as_str().unwrap_or_default())
                            };
                            let found = keys.iter().find(|entry| same("section", entry) && same("key", entry));
                            edit["base"] = found.map_or(Value::Null, |entry| entry["value"].clone());
                        }
                        edit
                    })
                    .collect();
                body["edits"] = json!(edits);
            }
            if force {
                body["force"] = json!(true);
            }
            let reply = post_host_json(transport, &format!("{base}/ini"), body)?;
            if !cmd.json {
                writeln!(stderr, "revision {}", value_text(&reply["revision"], "")).map_err(output_error)?;
            }
            (reply, "INI edit")
        }
        HostFilesAction::Folder { folder, base_revision } => {
            let mut body = json!({"hostId": host_id, "requestId": request_id()?, "folder": folder});
            if let Some(revision) = base_revision {
                body["baseRevision"] = json!(revision);
            }
            (post_host_json(transport, &format!("{base}/folder"), body)?, "Folder change")
        }
        HostFilesAction::Copy { name, folder, with_files } => {
            let body = json!({"hostId": host_id, "requestId": request_id()?, "name": name, "folder": folder, "withFiles": with_files});
            (post_host_json(transport, &format!("{base}/copy"), body)?, "Copy")
        }
        HostFilesAction::SettingsCopy { target_profile_id } => {
            let body = json!({"hostId": host_id, "requestId": request_id()?, "targetProfileId": target_profile_id});
            (post_host_json(transport, &format!("{base}/settings-copy"), body)?, "Settings copy")
        }
        HostFilesAction::Move { folder } => {
            return execute_destructive_backup(
                &base,
                "move",
                &host_id,
                json!({"hostId": host_id, "folder": folder}),
                cmd.yes,
                cmd.confirm.as_deref(),
                cmd.json,
                transport,
                stdin,
                is_tty,
                stdout,
                stderr,
            );
        }
        HostFilesAction::Folders { path } => {
            let query = path.map(|path| format!("?path={}", encode_segment(&path))).unwrap_or_default();
            let reply = local_body(transport(mcp::get(&format!("{FOLDERS}{query}"), "cli", CLIENT))?)?;
            if cmd.json {
                writeln!(stdout, "{reply}").map_err(output_error)?;
            } else {
                print_folders(&reply, stdout).map_err(output_error)?;
            }
            return Ok(());
        }
        HostFilesAction::Import {
            kind,
            folder,
            name,
            servers,
        } => {
            let mut body = json!({"hostId": host_id, "kind": if kind == "install" { "install" } else { "manager" }, "folder": folder});
            match kind.as_str() {
                "install" => {
                    if let Some(name) = name {
                        body["name"] = json!(name);
                    }
                }
                "arkasm" => {
                    body["manager"] = json!("arkasm");
                    body["servers"] = json!(servers);
                }
                _ => body["manager"] = json!("asadm"),
            }
            let preview = local_body(transport(host_post(&format!("{PROFILES}/import/preview"), body))?)?;
            let plan = &preview["plan"];
            let plan_id = required_text(plan, "id")?.to_owned();
            print_import_plan(plan, stderr).map_err(output_error)?;
            if !cmd.yes {
                return Err(ClientError::Invalid(
                    "Nothing was imported. Re-run with --yes to import what the preview lists.".into(),
                ));
            }
            let body = json!({"hostId": host_id, "requestId": new_request_id()?, "planId": plan_id});
            (post_host_json(transport, &format!("{PROFILES}/import/execute"), body)?, "Import")
        }
        HostFilesAction::ImportFiles { folder, without_saves } => {
            return execute_destructive_backup(
                &base,
                "import-files",
                &host_id,
                json!({"hostId": host_id, "folder": folder, "withoutSaves": without_saves}),
                cmd.yes,
                cmd.confirm.as_deref(),
                cmd.json,
                transport,
                stdin,
                is_tty,
                stdout,
                stderr,
            );
        }
        HostFilesAction::Remove { delete_files } => {
            return execute_destructive_backup(
                &base,
                "remove",
                &host_id,
                json!({"hostId": host_id, "deleteFiles": delete_files}),
                cmd.yes,
                cmd.confirm.as_deref(),
                cmd.json,
                transport,
                stdin,
                is_tty,
                stdout,
                stderr,
            );
        }
    };
    if cmd.json {
        writeln!(stdout, "{reply}").map_err(output_error)
    } else {
        write_accepted(&reply, what, stdout, stderr)
    }
}

/// The host's folders: its starting points, or one folder's subfolders with what the service account may do there.
fn print_folders(reply: &Value, out: &mut impl Write) -> io::Result<()> {
    if let Some(path) = reply["path"].as_str() {
        writeln!(out, "{}", escape_control(path))?;
        if reply["readable"] == false {
            writeln!(out, "  (the Hub service can't read this folder)")?;
        } else if reply["writable"] == false {
            writeln!(out, "  (the Hub service can't write in this folder)")?;
        }
        for folder in reply["folders"].as_array().map(Vec::as_slice).unwrap_or_default() {
            writeln!(out, "  {}", escape_control(folder["path"].as_str().unwrap_or_default()))?;
        }
        if reply["truncated"] == true {
            writeln!(out, "  (more folders than are listed)")?;
        }
        return Ok(());
    }
    for (title, list) in [("Hub folders", &reply["places"]), ("Roots", &reply["roots"])] {
        writeln!(out, "{title}:")?;
        for item in list.as_array().map(Vec::as_slice).unwrap_or_default() {
            writeln!(
                out,
                "  {}  {}",
                escape_control(item["path"].as_str().unwrap_or_default()),
                escape_control(item["name"].as_str().unwrap_or_default())
            )?;
        }
    }
    Ok(())
}

/// What an import would add, from its preview.
fn print_import_plan(plan: &Value, out: &mut impl Write) -> io::Result<()> {
    let targets = &plan["targets"];
    writeln!(
        out,
        "Preview plan {} (operation: {})",
        value_text(&plan["id"], ""),
        value_text(&plan["operation"], "")
    )?;
    let profiles = targets["profiles"].as_array().map(Vec::as_slice).unwrap_or_default();
    if profiles.is_empty() {
        writeln!(out, "  No servers to add")?;
    }
    for profile in profiles {
        write!(out, "  Add {}", escape_control(profile["name"].as_str().unwrap_or_default()))?;
        if let Some(folder) = profile["folder"].as_str() {
            write!(out, " in {}", escape_control(folder))?;
        }
        if let (Some(port), Some(rcon)) = (profile["port"].as_u64(), profile["rconPort"].as_u64()) {
            write!(out, ", game port {port}, console port {rcon}")?;
        }
        writeln!(out)?;
    }
    if let Some(settings) = targets["settings"].as_str() {
        writeln!(out, "  Settings: {settings}")?;
    }
    for path in targets["unmapped"].as_array().map(Vec::as_slice).unwrap_or_default() {
        writeln!(
            out,
            "  Left out until mapped: {}",
            escape_control(path.as_str().unwrap_or_default())
        )?;
    }
    for warning in plan["warnings"].as_array().map(Vec::as_slice).unwrap_or_default() {
        writeln!(out, "  Warning: {}", value_text(warning, ""))?;
    }
    Ok(())
}

/// The body that starts an upload of `bytes`. An INI upload replaces the file as it is now unless a revision is given.
fn transfer_start_body(
    transport: &mut Transport<'_>,
    host_id: &str,
    request_id: String,
    profile_id: &str,
    purpose: &str,
    (length, sha256): (u64, String),
    base_revision: Option<String>,
) -> Result<Value, ClientError> {
    let mut body = json!({
        "hostId": host_id,
        "requestId": request_id,
        "purpose": purpose,
        "profileId": profile_id,
        "length": length,
        "sha256": sha256,
    });
    let file = match purpose {
        "ini_game" => Some("game"),
        "ini_gus" => Some("gus"),
        _ => None,
    };
    let base_revision = match (base_revision, file) {
        (Some(revision), _) => Some(revision),
        (None, Some(file)) => Some(current_revision(&current_ini(transport, profile_id, file)?)?),
        (None, None) => None,
    };
    if let Some(revision) = base_revision {
        body["baseRevision"] = json!(revision);
    }
    Ok(body)
}

fn print_transfer(transfer: &Value, stdout: &mut impl Write) -> Result<(), ClientError> {
    writeln!(
        stdout,
        "{}  {}  {}  {}/{} bytes  {}",
        value_text(&transfer["id"], ""),
        value_text(&transfer["purpose"], ""),
        value_text(&transfer["profileId"], ""),
        transfer["receivedBytes"].as_u64().unwrap_or(0),
        transfer["declaredLength"].as_u64().unwrap_or(0),
        value_text(&transfer["state"], ""),
    )
    .map_err(|error| ClientError::Internal(format!("Could not write CLI output: {error}")))
}

fn run_host_transfer(
    cmd: HostTransferCommand,
    transport: &mut Transport<'_>,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> Result<(), ClientError> {
    let caps = local_body(transport(mcp::get(CAPABILITIES, "cli", CLIENT))?)?;
    check_capability(&caps, "transfers")?;
    let host_id = required_text(&caps, "hostId")?.to_owned();
    let output_error = |error: io::Error| ClientError::Internal(format!("Could not write CLI output: {error}"));
    let request_id = || cmd.request_id.clone().map_or_else(new_request_id, Ok);
    let reply = match cmd.action {
        HostTransferAction::List => {
            let reply = local_body(transport(mcp::get(TRANSFERS, "cli", CLIENT))?)?;
            if !cmd.json {
                for transfer in reply["transfers"].as_array().map(Vec::as_slice).unwrap_or_default() {
                    print_transfer(transfer, stdout)?;
                }
                return Ok(());
            }
            reply
        }
        HostTransferAction::Status { transfer_id } => local_body(transport(mcp::get(
            &format!("{TRANSFERS}/{}", encode_segment(&transfer_id)),
            "cli",
            CLIENT,
        ))?)?,
        HostTransferAction::Start {
            profile_id,
            purpose,
            file,
            length,
            sha256,
            base_revision,
        } => {
            let declared = match file {
                Some(path) => {
                    let bytes = read_local_file(&path)?;
                    (bytes.len() as u64, sha256_hex(&bytes))
                }
                None => (length.unwrap_or_default(), sha256.unwrap_or_default()),
            };
            let body = transfer_start_body(transport, &host_id, request_id()?, &profile_id, &purpose, declared, base_revision)?;
            post_host_json(transport, TRANSFERS, body)?
        }
        HostTransferAction::Upload {
            profile_id,
            purpose,
            file,
            chunk_size,
            base_revision,
            transfer_id,
        } => {
            let bytes = read_local_file(&file)?;
            let (length, sha256) = (bytes.len() as u64, sha256_hex(&bytes));
            // A given transfer id resumes where the host says that upload got to.
            let transfer = match transfer_id {
                Some(id) => {
                    let status = local_body(transport(mcp::get(&format!("{TRANSFERS}/{}", encode_segment(&id)), "cli", CLIENT))?)?;
                    let transfer = status["transfer"].clone();
                    if transfer["declaredLength"].as_u64() != Some(length) || transfer["sha256"].as_str() != Some(sha256.as_str()) {
                        return Err(ClientError::Invalid(format!("Transfer {id} was started for a different file")));
                    }
                    transfer
                }
                None => {
                    let body = transfer_start_body(
                        transport,
                        &host_id,
                        new_request_id()?,
                        &profile_id,
                        &purpose,
                        (length, sha256),
                        base_revision,
                    )?;
                    post_host_json(transport, TRANSFERS, body)?["transfer"].clone()
                }
            };
            let id = required_text(&transfer, "id")?.to_owned();
            let chunk_path = format!("{TRANSFERS}/{}/chunk", encode_segment(&id));
            let mut offset = transfer["nextOffset"].as_u64().unwrap_or(0);
            while offset < length {
                let start = usize::try_from(offset).map_err(|_| ClientError::Internal("The upload is too large".into()))?;
                let end = start.saturating_add(chunk_size).min(bytes.len());
                let reply = post_host_json(
                    transport,
                    &chunk_path,
                    json!({"hostId": host_id, "offset": offset, "data": base64_encode(&bytes[start..end])}),
                )?;
                let next = reply["transfer"]["nextOffset"].as_u64().unwrap_or(0);
                if next <= offset || next > length {
                    return Err(ClientError::Internal(format!(
                        "The host returned an invalid offset {next} on transfer {id} (expected {}..={length})",
                        offset.saturating_add(1)
                    )));
                }
                offset = next;
            }
            let reply = post_host_json(
                transport,
                &format!("{TRANSFERS}/{}/finalize", encode_segment(&id)),
                json!({"hostId": host_id, "requestId": request_id()?}),
            )?;
            if !cmd.json {
                writeln!(
                    stdout,
                    "Uploaded {file} as {} (transfer {id})",
                    value_text(&reply["publishedName"], "")
                )
                .map_err(output_error)?;
                return Ok(());
            }
            reply
        }
        HostTransferAction::Finalize { transfer_id } => post_host_json(
            transport,
            &format!("{TRANSFERS}/{}/finalize", encode_segment(&transfer_id)),
            json!({"hostId": host_id, "requestId": request_id()?}),
        )?,
        HostTransferAction::Cancel { transfer_id } => post_host_json(
            transport,
            &format!("{TRANSFERS}/{}/cancel", encode_segment(&transfer_id)),
            json!({"hostId": host_id, "requestId": request_id()?}),
        )?,
    };
    if cmd.json {
        writeln!(stdout, "{reply}").map_err(output_error)
    } else if reply["transfer"].is_object() {
        print_transfer(&reply["transfer"], stdout)?;
        if let Some(warning) = reply["warning"].as_str() {
            writeln!(stderr, "Warning: {warning}").map_err(output_error)?;
        }
        Ok(())
    } else {
        write_accepted(&reply, "Transfer", stdout, stderr)
    }
}

type Output = Arc<Mutex<dyn Write + Send>>;

/// A message for stdout, with the cancel flag of the call it belongs to. None ends the writer.
type Outgoing = Option<(Value, Option<Arc<AtomicBool>>)>;
type Queue = mpsc::SyncSender<Outgoing>;

/// Messages waiting for stdout, so a client that stops reading it can't stall the input loop.
const OUTPUT_QUEUE: usize = 64;
/// How long queued replies may take to reach stdout after the end of input.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// The one thread that writes to stdout, in the order messages were queued. How it ended is sent
/// on the returned receiver, so shutdown can wait for it with a bound.
/// Sends a player, console or log command over `/api/host/1/`, or over `/api/v1` to a Hub without it.
fn run_host_players_cli(mut cmd: HostPlayers) -> u8 {
    let json = cmd.json;
    let op = cmd.action.operation();
    let legacy = cmd.legacy.take();
    let interactive = io::stdin().is_terminal();
    let (mut stdout, mut stderr, mut stdin) = (io::stdout(), io::stderr(), io::stdin().lock());
    let outcome = match cmd.remote.take() {
        Some(remote) => {
            let prepare = || {
                let client = host_client::Client::new(&remote.address, remote.trust.as_deref())?;
                let peer = client.probe(false)?;
                Ok::<_, host_client::Error>((client, peer))
            };
            let (client, peer) = match prepare() {
                Ok(prepared) => prepared,
                Err(error) => return print_error(&error.into(), json),
            };
            let Some(caps) = peer.capabilities().filter(|_| peer.has_operation(op)).cloned() else {
                return match legacy {
                    Some(run) => run_remote_with_peer(run, client, peer),
                    None => print_error(
                        &peer.watch_only_refusal().map_or_else(|| unsupported_operation(op), Into::into),
                        json,
                    ),
                };
            };
            let mut transport = |request: mcp::PipeRequest| {
                let reply = client.exchange_host(&peer, op, request.method, &request.path, &request.body, request.timeout)?;
                Ok(PipeReply {
                    v: 1,
                    status: reply.status,
                    body: reply.body,
                })
            };
            run_host_players(cmd, &caps, &mut transport, (&mut stdin, interactive), &mut stdout, &mut stderr)
        }
        None => {
            let reply = match pipe_client::exchange(mcp::get(CAPABILITIES, "cli", CLIENT)) {
                Ok(reply) => reply,
                Err(error) => return print_error(&error, json),
            };
            let older = reply.status == 404
                || (reply.status == 403 && reply.body["error"] == "socket_administrator_required")
                || (reply.ok() && !capabilities_has_op(&reply.body, op));
            match legacy {
                Some(run) if older => return self::run(run, &mut pipe_client::exchange),
                _ => {}
            }
            local_body(reply).and_then(|caps| {
                run_host_players(
                    cmd,
                    &caps,
                    &mut pipe_client::exchange,
                    (&mut stdin, interactive),
                    &mut stdout,
                    &mut stderr,
                )
            })
        }
    };
    outcome.unwrap_or_else(|error| print_error(&error, json))
}

fn unsupported_operation(op: &str) -> ClientError {
    ClientError::Remote {
        exit: 14,
        body: json!({"error": "unsupported", "message": format!("This Hub does not support {op}")}),
    }
}

/// A list of one server as a Watch only key can read it, over `/api/v1`.
fn watch_only_read(tool: &str, id: &str, json: bool) -> Run {
    Run {
        tool: TOOLS.iter().find(|known| known.name == tool).expect("a tool of ours"),
        args: json!({"id": id}),
        options: Options {
            json,
            remote: true,
            ..Options::default()
        },
    }
}

/// Returns the exit code: 0, or 1 when the host sent a game command whose outcome it could not verify.
fn run_host_players(
    cmd: HostPlayers,
    caps: &Value,
    transport: &mut Transport<'_>,
    (stdin, interactive): (&mut impl BufRead, bool),
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> Result<u8, ClientError> {
    let output_error = |error: io::Error| ClientError::Internal(format!("Could not write CLI output: {error}"));
    let op = cmd.action.operation();
    if !capabilities_has_op(caps, op) {
        return Err(unsupported_operation(op));
    }
    let host_id = required_text(caps, "hostId")?;
    if cmd.action.risky() && !cmd.yes {
        if !interactive {
            return Err(ClientError::Invalid("Use --yes to confirm a risky action in a script".into()));
        }
        write!(stderr, "Type the server id {} to confirm: ", cmd.profile_id).map_err(output_error)?;
        stderr.flush().map_err(output_error)?;
        let mut answer = String::new();
        stdin.read_line(&mut answer).map_err(output_error)?;
        if answer.trim_end_matches(['\r', '\n']) != cmd.profile_id {
            return Err(ClientError::Internal("Confirmation declined".into()));
        }
    }
    let (segment, mut body) = cmd.action.request();
    let path = format!("/api/host/1/profiles/{}/{segment}", encode_segment(&cmd.profile_id));
    if let (PlayersAction::AdminsEdit(_), Some(body)) = (&cmd.action, body.as_mut()) {
        // Admin lists are a settings group: without --base-revision, the edit begins from the list as it is now.
        if body.get("baseRevision").is_none() {
            let current = local_body(transport(mcp::get(&path, "cli", CLIENT))?)?;
            body["baseRevision"] = json!(required_text(&current, "revision")?);
        }
    }
    let request = match body {
        None => mcp::get(&path, "cli", CLIENT),
        Some(mut body) => {
            body["hostId"] = json!(host_id);
            body["requestId"] = json!(new_request_id()?);
            host_post(&path, body)
        }
    };
    let reply = local_body(transport(request)?)?;
    if cmd.json {
        writeln!(stdout, "{reply}").map_err(output_error)?;
    } else {
        print_players_reply(&cmd.action, &reply, stdout, stderr).map_err(output_error)?;
    }
    Ok(u8::from(reply["jobState"] == "unknown"))
}

fn print_players_reply(action: &PlayersAction, reply: &Value, out: &mut impl Write, err: &mut impl Write) -> io::Result<()> {
    let list = |field: &str| reply[field].as_array().cloned().unwrap_or_default();
    let ids = |out: &mut dyn Write, field: &str, empty: &str| {
        let items = list(field);
        if items.is_empty() {
            writeln!(out, "{empty}")?;
        }
        items.iter().try_for_each(|id| writeln!(out, "{}", value_text(id, "")))
    };
    match action {
        PlayersAction::List => {
            let players = list("players");
            if players.is_empty() {
                writeln!(out, "No players online")?;
            }
            for player in &players {
                writeln!(out, "{}  {}", value_text(&player["id"], ""), value_text(&player["name"], ""))?;
            }
            if reply["partial"] == true {
                writeln!(err, "The console's last answer was incomplete, so this list may be missing players")?;
            }
        }
        PlayersAction::History => {
            let players = list("players");
            if players.is_empty() {
                writeln!(out, "No players seen yet")?;
            }
            for player in &players {
                writeln!(
                    out,
                    "{}  {}  last seen {}  sessions {}",
                    escape_control(value_text(&player["id"], "")),
                    escape_control(value_text(&player["name"], "")),
                    value_text(&player["lastSeen"], "unknown"),
                    player["sessions"].as_u64().unwrap_or(0)
                )?;
            }
        }
        PlayersAction::Whitelist | PlayersAction::WhitelistEdit { .. } => ids(out, "whitelist", "The whitelist is empty")?,
        PlayersAction::Bans | PlayersAction::BansEdit { .. } => ids(out, "bans", "No players are banned")?,
        PlayersAction::Admins | PlayersAction::AdminsEdit(_) => {
            let managed = if reply["manageAdmins"] == true { "on" } else { "off" };
            writeln!(out, "Managed admin list: {managed}")?;
            ids(out, "admins", "No admins")?;
        }
        PlayersAction::Logs { .. } => {
            if reply["exists"] == false {
                writeln!(err, "{} doesn't exist yet", value_text(&reply["logName"], "The log"))?;
            }
            if reply["rotated"] == true {
                writeln!(err, "The log was replaced since the last read, so this reads from its start")?;
            }
            for line in list("lines") {
                writeln!(out, "{}", value_text(&line, ""))?;
            }
            for found in list("matches") {
                writeln!(out, "{}: {}", found["offset"], value_text(&found["line"], ""))?;
            }
            if reply["hasMore"] == true {
                writeln!(
                    err,
                    "More: --cursor {} --file-id {}",
                    reply["nextCursor"],
                    value_text(&reply["fileId"], "")
                )?;
            }
        }
        PlayersAction::Rcon { .. } => {
            let response = value_text(&reply["response"], "");
            if response.is_empty() {
                writeln!(out, "Sent (job {})", value_text(&reply["jobId"], "unrecorded"))?;
            } else {
                writeln!(out, "{response}")?;
            }
        }
        PlayersAction::Kick { .. } | PlayersAction::Ban { .. } | PlayersAction::Unban { .. } | PlayersAction::Message { .. } => {
            writeln!(
                out,
                "{} {} (job {})",
                action.operation(),
                value_text(&reply["jobState"], "accepted"),
                value_text(&reply["jobId"], "unrecorded")
            )?;
        }
    }
    if let Some(warning) = reply["warning"].as_str() {
        writeln!(err, "{warning}")?;
    }
    Ok(())
}

fn writer(out: Output) -> (Queue, mpsc::Receiver<io::Result<()>>) {
    let (queue, waiting) = mpsc::sync_channel::<Outgoing>(OUTPUT_QUEUE);
    let (done, ended) = mpsc::channel();
    thread::spawn(move || {
        let wrote = (|| {
            while let Ok(Some((message, cancelled))) = waiting.recv() {
                let line = mcp::frame(&message)?;
                // Checked once encoded, right before it is written, so nothing of a call is written once its
                // cancel is seen. The flag is held until then, so the input loop still finds the call (`prune`).
                if cancelled.as_ref().is_some_and(|cancelled| cancelled.load(Ordering::SeqCst)) {
                    continue;
                }
                let mut out = out.lock().unwrap();
                out.write_all(line.as_bytes())?;
                out.flush()?;
            }
            Ok(())
        })();
        let _ = done.send(wrote);
    });
    (queue, ended)
}

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "stdout was closed")
}

/// Queues a reply of the input loop itself without waiting. A reply is never dropped, so one
/// stdout can't take now means the client stopped reading it: that ends the session.
fn send(out: &Queue, message: &Value) -> io::Result<()> {
    queue(out, message.clone(), None)
}

fn queue(out: &Queue, message: Value, cancelled: Option<Arc<AtomicBool>>) -> io::Result<()> {
    match out.try_send(Some((message, cancelled))) {
        Ok(()) => Ok(()),
        Err(mpsc::TrySendError::Full(_)) => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "stdout isn't being read, so a reply couldn't be sent",
        )),
        Err(mpsc::TrySendError::Disconnected(_)) => Err(closed()),
    }
}

/// What a call does when stdout can't take its message: as for the input loop's own replies, the session ends.
type Stuck = Arc<dyn Fn() + Send + Sync>;

struct StdioSink {
    out: Queue,
    cancelled: Arc<AtomicBool>,
    stuck: Stuck,
}

impl Sink for StdioSink {
    fn send(&mut self, message: Value) -> io::Result<()> {
        if self.cancelled.load(Ordering::SeqCst) {
            return Ok(());
        }
        // Progress too: the writer drops what a cancel overtakes, but never what stdout can't take.
        let queued = queue(&self.out, message, Some(self.cancelled.clone()));
        if queued.as_ref().is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock) {
            (self.stuck)();
        }
        queued
    }

    fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

struct Worker {
    id: Value,
    cancelled: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

/// Calls running at once, not counting cancelled ones.
const ACTIVE_CALLS: usize = 4;
/// Pipe exchanges at once, counting cancelled calls whose exchange hasn't ended.
const LIVE_EXCHANGES: usize = 8;

fn running(workers: &[Worker]) -> impl Iterator<Item = &Worker> {
    workers.iter().filter(|worker| !worker.thread.is_finished())
}

fn active(workers: &[Worker]) -> impl Iterator<Item = &Worker> {
    running(workers).filter(|worker| !worker.cancelled.load(Ordering::SeqCst))
}

/// A cancelled call frees its active slot at once and sends nothing more. Its thread is left to
/// finish its pipe exchange, bounded by the request timeout, and counts toward LIVE_EXCHANGES
/// until then. Only a flag is set, so a stuck stdout never blocks this.
fn cancel(workers: &[Worker], id: &Value) {
    for worker in workers.iter().filter(|worker| worker.id == *id) {
        worker.cancelled.store(true, Ordering::SeqCst);
    }
}

/// Forgets calls that have ended and whose reply the writer has written or discarded. Until then
/// the queued reply holds a clone of the cancel flag, which a later cancel must still reach.
fn prune(workers: &mut Vec<Worker>) {
    workers.retain(|worker| !worker.thread.is_finished() || Arc::strong_count(&worker.cancelled) > 1);
}

fn serve<T>(input: impl BufRead, stdout: Output, session: mcp::Session, transport: T, stuck: Stuck) -> io::Result<()>
where
    T: Fn(mcp::PipeRequest) -> Result<PipeReply, ClientError> + Clone + Send + 'static,
{
    let (out, ended) = writer(stdout);
    // On a failure, such as a reply stdout can't take, the writer is not waited for.
    read_requests(input, &out, session, transport, stuck)?;
    // At the end of input what was queued is still written if stdout takes it in time; calls in
    // flight are not waited for. The end marker waits for room on its own thread, so a stuck
    // stdout holds up neither.
    thread::spawn(move || {
        let _ = out.send(None);
    });
    match ended.recv_timeout(SHUTDOWN_GRACE) {
        Ok(wrote) => wrote,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            eprintln!("MCP stdout isn't being read, so queued replies were not written");
            Ok(())
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(io::Error::other("the stdout writer stopped unexpectedly")),
    }
}

fn read_requests<T>(mut input: impl BufRead, out: &Queue, mut session: mcp::Session, transport: T, stuck: Stuck) -> io::Result<()>
where
    T: Fn(mcp::PipeRequest) -> Result<PipeReply, ClientError> + Clone + Send + 'static,
{
    const INPUT_LIMIT: u64 = 1024 * 1024;
    let mut workers: Vec<Worker> = Vec::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        if (&mut input).take(INPUT_LIMIT).read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        if line.last() != Some(&b'\n') {
            let message = if line.len() as u64 == INPUT_LIMIT {
                "JSON input exceeds 1 MiB"
            } else {
                "JSON input must end with a newline"
            };
            send(out, &mcp::error(&Value::Null, -32700, message))?;
            input.skip_until(b'\n')?;
            continue;
        }
        let message = match serde_json::from_slice(&line) {
            Ok(message) => message,
            Err(_) => {
                send(out, &mcp::error(&Value::Null, -32700, "Malformed JSON"))?;
                continue;
            }
        };
        prune(&mut workers);
        match session.prepare(message) {
            Incoming::Ignore => {}
            Incoming::Reply(reply) => send(out, &reply)?,
            Incoming::Cancel(id) => cancel(&workers, &id),
            Incoming::Work(call) => {
                if active(&workers).any(|worker| worker.id == call.id) {
                    send(out, &mcp::error(&call.id, -32600, "A request with this id is already active"))?;
                    continue;
                }
                if active(&workers).count() >= ACTIVE_CALLS || running(&workers).count() >= LIVE_EXCHANGES {
                    send(out, &mcp::error(&call.id, -32603, "The MCP server is busy. Try again shortly."))?;
                    continue;
                }
                let id = call.id.clone();
                let cancelled = Arc::new(AtomicBool::new(false));
                let mut sink = StdioSink {
                    out: out.clone(),
                    cancelled: cancelled.clone(),
                    stuck: stuck.clone(),
                };
                let mut transport = transport.clone();
                let worker = thread::Builder::new().spawn(move || {
                    if let Err(error) = call.handle(&mut transport, &mut sink) {
                        eprintln!("Could not write an MCP reply: {error}");
                    }
                });
                match worker {
                    Ok(thread) => workers.push(Worker { id, cancelled, thread }),
                    Err(error) => {
                        eprintln!("Could not start an MCP worker: {error}");
                        send(out, &mcp::error(&id, -32603, "Internal error"))?;
                    }
                }
            }
        }
    }
}

/// `--host <address> mcp`: one pinned client for the session, probed on first use and then reused.
struct RemoteMcp {
    client: host_client::Client,
    peer: Mutex<Option<Arc<host_client::Peer>>>,
}

struct RemotePeer<'a> {
    client: &'a host_client::Client,
    peer: Arc<host_client::Peer>,
}

impl RemoteMcp {
    fn exchange(&self, request: mcp::PipeRequest) -> Result<PipeReply, ClientError> {
        let saved = self.peer.lock().unwrap().clone();
        let peer = match saved {
            Some(peer) => peer,
            // A failed probe (no trust yet, a pin mismatch, a login failure) is reported and tried again next call.
            None => {
                let probed = Arc::new(self.client.probe(false)?);
                self.peer.lock().unwrap().get_or_insert(probed).clone()
            }
        };
        mcp::remote_exchange(
            &mut RemotePeer {
                client: &self.client,
                peer,
            },
            request,
        )
    }
}

fn pipe_reply(reply: host_client::Reply) -> PipeReply {
    PipeReply {
        v: 1,
        status: reply.status,
        body: reply.body,
    }
}

impl mcp::RemoteHost for RemotePeer<'_> {
    fn caps(&mut self) -> Result<mcp::HostCaps, ClientError> {
        Ok(mcp::HostCaps {
            capabilities: self.peer.capabilities().cloned(),
            read_only: self.peer.check("POST", "/api/v1/servers/id/start").is_err(),
            refused: TOOLS
                .iter()
                .filter(|tool| self.peer.watch_only_refusal().is_some() && self.peer.check(tool.method, tool.path).is_err())
                .map(|tool| tool.name)
                .collect(),
        })
    }

    fn v1(&mut self, method: &'static str, path: &str, body: &Value, timeout: Duration) -> Result<PipeReply, ClientError> {
        Ok(pipe_reply(self.client.exchange(&self.peer, method, path, body, timeout)?))
    }

    fn host(
        &mut self,
        operation: &str,
        method: &'static str,
        path: &str,
        body: &Value,
        timeout: Duration,
    ) -> Result<PipeReply, ClientError> {
        Ok(pipe_reply(
            self.client.exchange_host(&self.peer, operation, method, path, body, timeout)?,
        ))
    }

    fn request_id(&mut self) -> Result<String, ClientError> {
        new_request_id()
    }
}

fn serve_mcp<T>(session: mcp::Session, transport: T) -> u8
where
    T: Fn(mcp::PipeRequest) -> Result<PipeReply, ClientError> + Clone + Send + 'static,
{
    match serve(
        io::stdin().lock(),
        Arc::new(Mutex::new(io::stdout())),
        session,
        transport,
        // A call's thread can't stop the input loop, which waits on stdin, so it ends the process.
        Arc::new(|| {
            eprintln!("MCP stdio: stdout isn't being read, so a reply couldn't be sent");
            std::process::exit(1);
        }),
    ) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("MCP stdio: {error}");
            1
        }
    }
}

fn main() -> ExitCode {
    #[cfg(target_os = "linux")]
    ark_server_hub::linux::sealer::set_private_umask();
    std::hint::black_box(BUILD_ID);
    let mut args = std::env::args();
    let name = cli_name(&args.next().unwrap_or_default());
    let words: Vec<_> = args.collect();
    let code = match parse(&words, name, cfg!(target_os = "linux")) {
        Ok(Cli::Help(tool)) => {
            help(tool, name);
            0
        }
        Ok(Cli::Version) => {
            println!("{name} {VERSION} ({} {})", env!("HUB_GIT_HASH"), env!("HUB_BUILD_TARGET"));
            0
        }
        Ok(Cli::Config(client, remote)) => match std::env::current_exe() {
            Ok(exe) => match remote {
                // Check the address now rather than when the assistant first starts the server.
                Some(remote) => match host_client::Client::new(&remote.address, None) {
                    Ok(_) => {
                        print!("{}", mcp_settings_with(&exe, &client, &["--host", &remote.address, "mcp"]));
                        0
                    }
                    Err(error) => print_error(&error.into(), false),
                },
                None => {
                    print!("{}", mcp_settings(&exe, &client));
                    0
                }
            },
            Err(error) => print_error(&ClientError::Internal(error.to_string()), false),
        },
        Ok(Cli::Mcp(None)) => serve_mcp(mcp::Session::default(), pipe_client::exchange),
        Ok(Cli::Mcp(Some(remote))) => match host_client::Client::new(&remote.address, remote.trust.as_deref()) {
            Ok(client) => {
                let remote = Arc::new(RemoteMcp {
                    client,
                    peer: Mutex::new(None),
                });
                serve_mcp(mcp::Session::remote(), move |request| remote.exchange(request))
            }
            Err(error) => print_error(&error.into(), false),
        },
        Ok(Cli::Remote(command, remote)) => run_remote(command, remote),
        Ok(Cli::Run(command)) => run(command, &mut pipe_client::exchange),
        Ok(Cli::HostRead(read, json, remote)) => match host_read(read, json, remote, name, &mut pipe_client::exchange) {
            Ok(output) => {
                println!("{output}");
                0
            }
            Err(error) => print_error(&error, json),
        },
        Ok(Cli::HostAction(action, json, remote)) => run_host_action(action, json, remote),
        #[cfg(target_os = "linux")]
        Ok(Cli::Secrets(command)) => secrets::run(command, &mut secrets::Prompt, &mut io::stdout(), &mut io::stderr()),
        Ok(Cli::KeyCreate(options)) => {
            #[cfg(target_os = "linux")]
            let group = pipe_client::socket_group;
            #[cfg(not(target_os = "linux"))]
            let group = || String::from("unavailable");
            match create_key(options, &mut pipe_client::exchange, group, &mut io::stdout(), &mut io::stderr()) {
                Ok(()) => 0,
                Err(error) => print_error(&error, false),
            }
        }
        Ok(Cli::Key(action, json)) => {
            #[cfg(target_os = "linux")]
            let group = pipe_client::socket_group;
            #[cfg(not(target_os = "linux"))]
            let group = || String::from("unavailable");
            match manage_key(
                action,
                json,
                &mut pipe_client::exchange,
                group,
                &mut io::stdout(),
                &mut io::stderr(),
            ) {
                Ok(()) => 0,
                Err(error) => print_error(&error, json),
            }
        }
        Ok(Cli::ProfileRename(mut options, json)) => {
            let remote = options.remote.take();
            match with_host_transport(remote, "profileRename", |transport| run_profile_rename(options, json, transport)) {
                Ok(output) => {
                    println!("{output}");
                    0
                }
                Err(error) => print_error(&error, json),
            }
        }
        Ok(Cli::ProfileEdit(mut options, json)) => {
            let remote = options.remote.take();
            match with_host_transport(remote, "profileEdit", |transport| {
                run_profile_edit(options, json, transport, &mut io::stdin().lock())
            }) {
                Ok(output) => {
                    println!("{output}");
                    0
                }
                Err(error) => print_error(&error, json),
            }
        }
        Ok(Cli::HostMods(mut cmd)) => {
            let json = cmd.json;
            let remote = cmd.remote.take();
            let op_name = cmd.action.operation();
            match with_host_transport(remote, op_name, |transport| {
                run_host_mods(cmd, transport, &mut io::stdout(), &mut io::stderr())
            }) {
                Ok(()) => 0,
                Err(error) => print_error(&error, json),
            }
        }
        Ok(Cli::HostPlayers(cmd)) => run_host_players_cli(cmd),
        Ok(Cli::HostBackup(mut cmd)) => {
            let json = cmd.json;
            let remote = cmd.remote.take();
            let op_name = cmd.action.operation();
            let is_tty = io::stdin().is_terminal();
            let over_v1 = remote
                .clone()
                .filter(|_| matches!(cmd.action, HostBackupAction::List))
                .map(|remote| (watch_only_read("list_backups", &cmd.profile_id, json), remote));
            match with_host_transport(remote, op_name, |transport| {
                run_host_backup(
                    cmd,
                    transport,
                    &mut io::stdin().lock(),
                    is_tty,
                    &mut io::stdout(),
                    &mut io::stderr(),
                )
            }) {
                Ok(()) => 0,
                Err(ClientError::Remote { body, .. }) if over_v1.is_some() && body["error"] == "watch_only" => {
                    let (run, remote) = over_v1.expect("checked above");
                    run_remote(run, remote)
                }
                Err(error) => print_error(&error, json),
            }
        }
        Ok(Cli::HostFiles(mut cmd)) => {
            let json = cmd.json;
            let remote = cmd.remote.take();
            let op_name = cmd.action.operation();
            let is_tty = io::stdin().is_terminal();
            match with_host_transport(remote, op_name, |transport| {
                run_host_files(
                    cmd,
                    transport,
                    &mut io::stdin().lock(),
                    is_tty,
                    &mut io::stdout(),
                    &mut io::stderr(),
                )
            }) {
                Ok(()) => 0,
                Err(error) => print_error(&error, json),
            }
        }
        #[cfg(target_os = "linux")]
        Ok(Cli::Doctor(json)) => doctor::run(json),
        #[cfg(target_os = "linux")]
        Ok(Cli::Game { id, stop }) => {
            let (name, result) = if stop {
                ("game-stop", ark_server_hub::linux::game::stop(&id))
            } else {
                ("game-run", ark_server_hub::linux::game::run(&id))
            };
            match result {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("{name} for {id}: {error}");
                    1
                }
            }
        }
        Ok(Cli::Verify(options)) => run_verify(&options),
        Ok(Cli::HostTransfer(mut cmd)) => {
            let json = cmd.json;
            let remote = cmd.remote.take();
            match with_host_transport(remote, "transfers", |transport| {
                run_host_transfer(cmd, transport, &mut io::stdout(), &mut io::stderr())
            }) {
                Ok(()) => 0,
                Err(error) => print_error(&error, json),
            }
        }
        Err(message) => {
            eprintln!("{message}");
            2
        }
    };
    ExitCode::from(code)
}

/// `hubctl doctor`: whether this machine has what the headless Hub needs, read from files only. It prints the
/// fix for each problem, including the exact `apt install` line, and changes nothing. packaging/linux/install.sh
/// checks the same packages before it installs, and doctor repeats that because a later apt removal breaks
/// a running install (LINUX_RELEASE_PLAN.md rows 4 and 7).
#[cfg(target_os = "linux")]
mod doctor {
    use std::collections::BTreeSet;
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    use serde_json::{json, Value};

    const SERVICE_USER: &str = "arkhub";
    const SOCKET_GROUP: &str = "ark-server-hub";
    const HUB_UNIT: &str = "ark-server-hub.service";
    const UNITS: &[&str] = &[
        HUB_UNIT,
        "ark-hub-game@.service",
        "ark-hub-weight-low@.service",
        "ark-hub-weight-normal@.service",
        "ark-hub-weight-high@.service",
    ];
    const UNIT_DIRS: &[&str] = &[
        "etc/systemd/system",
        "usr/local/lib/systemd/system",
        "usr/lib/systemd/system",
        "lib/systemd/system",
    ];
    const RULE: &str = "50-ark-server-hub.rules";
    const RULE_DIRS: &[&str] = &["etc/polkit-1/rules.d", "usr/share/polkit-1/rules.d"];
    const RELEASES: &[&str] = &["24.04", "26.04"];
    /// The packages the host role needs, in the order install.sh lists them:
    /// (name, only on this architecture, only on this Ubuntu release).
    const PACKAGES: &[(&str, Option<&str>, Option<&str>)] = &[
        ("polkitd", None, None),
        ("tzdata", None, None),
        ("ca-certificates", None, None),
        ("lib32gcc-s1", Some("x86_64"), None),
        ("xvfb", None, None),
        ("bubblewrap", None, None),
        ("tar", None, None),
        ("gzip", None, None),
        ("xz-utils", None, None),
        ("python3", None, None),
        ("util-linux", None, None),
        ("apparmor-profiles", None, Some("24.04")),
    ];
    const REINSTALL: &str = "Run install.sh from the Ark Server Hub archive again.";

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Status {
        Ok,
        Warn,
        Fail,
    }

    #[derive(Debug)]
    struct Check {
        name: &'static str,
        status: Status,
        detail: String,
        fix: Option<String>,
    }

    impl Check {
        fn ok(name: &'static str, detail: impl Into<String>) -> Self {
            Self {
                name,
                status: Status::Ok,
                detail: detail.into(),
                fix: None,
            }
        }

        fn warn(name: &'static str, detail: impl Into<String>, fix: Option<String>) -> Self {
            Self {
                name,
                status: Status::Warn,
                detail: detail.into(),
                fix,
            }
        }

        fn fail(name: &'static str, detail: impl Into<String>, fix: impl Into<String>) -> Self {
            Self {
                name,
                status: Status::Fail,
                detail: detail.into(),
                fix: Some(fix.into()),
            }
        }
    }

    /// The account that runs doctor: its UID and the groups this login holds.
    struct Caller {
        uid: u32,
        groups: Vec<u32>,
    }

    struct Account {
        name: String,
        id: u32,
        members: Vec<String>,
    }

    /// name:x:id:... lines of `etc/passwd` (third field the UID) or `etc/group` (fourth field the members).
    fn accounts(root: &Path, file: &str) -> Vec<Account> {
        fs::read_to_string(root.join(file))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                let fields: Vec<_> = line.split(':').collect();
                Some(Account {
                    name: fields.first()?.to_string(),
                    id: fields.get(2)?.parse().ok()?,
                    members: match file {
                        "etc/group" => fields.get(3)?.split(',').filter(|m| !m.is_empty()).map(str::to_owned).collect(),
                        _ => Vec::new(),
                    },
                })
            })
            .collect()
    }

    fn os_release(root: &Path) -> (String, String) {
        let text = fs::read_to_string(root.join("etc/os-release")).unwrap_or_default();
        let field = |key: &str| {
            text.lines()
                .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
                .map(|value| value.trim().trim_matches('"').to_owned())
                .unwrap_or_default()
        };
        (field("ID"), field("VERSION_ID"))
    }

    /// The installed package names in dpkg's status file, or None when there is none to read.
    fn installed(root: &Path) -> Option<BTreeSet<String>> {
        let text = fs::read_to_string(root.join("var/lib/dpkg/status")).ok()?;
        let mut found = BTreeSet::new();
        for stanza in text.split("\n\n") {
            let field = |key: &str| stanza.lines().find_map(|line| line.strip_prefix(key)).map(str::trim);
            if let (Some(name), Some(status)) = (field("Package:"), field("Status:")) {
                if status.split_whitespace().last() == Some("installed") {
                    found.insert(name.to_owned());
                }
            }
        }
        Some(found)
    }

    fn mode(meta: &fs::Metadata) -> String {
        format!("{:04o}", meta.mode() & 0o7777)
    }

    fn polkit_rule(root: &Path) -> Check {
        const NAME: &str = "polkit rule";
        let mut unreadable = None;
        for dir in RULE_DIRS {
            match fs::metadata(root.join(dir).join(RULE)) {
                Ok(meta) if meta.is_file() => return Check::ok(NAME, RULE),
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => unreadable = Some(error),
                _ => {}
            }
        }
        match unreadable {
            Some(error) => Check::warn(
                NAME,
                format!("couldn't verify {RULE} ({error})"),
                Some("sudo ark-server-hubctl doctor".into()),
            ),
            None => Check::fail(NAME, format!("{RULE} is missing"), REINSTALL),
        }
    }

    /// A folder only the service account may use: /var/lib/ark-server-hub or /srv/ark-server-hub.
    fn private_folder(root: &Path, name: &'static str, path: &str, owner: Option<u32>, missing_fix: &str) -> Check {
        let shown = format!("/{path}");
        let Ok(meta) = fs::symlink_metadata(root.join(path)) else {
            return Check::fail(name, format!("{shown} is missing"), missing_fix);
        };
        if !meta.is_dir() {
            return Check::fail(
                name,
                format!("{shown} is not a folder"),
                format!("Move it aside, then: {missing_fix}"),
            );
        }
        if owner.is_some_and(|uid| meta.uid() != uid) {
            return Check::fail(
                name,
                format!("{shown} belongs to UID {}, not {SERVICE_USER}", meta.uid()),
                format!("sudo chown {SERVICE_USER}:{SERVICE_USER} {shown}"),
            );
        }
        if meta.mode() & 0o077 != 0 {
            return Check::fail(
                name,
                format!("{shown} has mode {}, so other accounts can reach it", mode(&meta)),
                format!("sudo chmod 0700 {shown}"),
            );
        }
        Check::ok(name, format!("{shown} belongs to {SERVICE_USER}, mode {}", mode(&meta)))
    }

    fn checks(root: &Path, caller: &Caller, arch: &str) -> (Vec<Check>, Vec<&'static str>) {
        let mut checks = Vec::new();
        let (id, release) = os_release(root);
        checks.push(if id == "ubuntu" && RELEASES.contains(&release.as_str()) {
            Check::ok("system", format!("Ubuntu {release}"))
        } else {
            Check::warn(
                "system",
                format!(
                    "{} {}: this preview is qualified on Ubuntu 24.04 and 26.04 only",
                    or_unknown(&id),
                    or_unknown(&release)
                ),
                None,
            )
        });

        let wanted: Vec<_> = PACKAGES
            .iter()
            .filter(|(_, only_arch, only_release)| only_arch.is_none_or(|a| a == arch) && only_release.is_none_or(|r| r == release))
            .map(|(name, _, _)| *name)
            .collect();
        let mut missing = Vec::new();
        checks.push(match installed(root) {
            None => Check::fail("packages", "can't read /var/lib/dpkg/status", "Run doctor on an Ubuntu host."),
            Some(found) => {
                missing = wanted.iter().copied().filter(|name| !found.contains(*name)).collect();
                if missing.is_empty() {
                    Check::ok("packages", wanted.join(", "))
                } else {
                    Check::fail("packages", format!("missing {}", missing.join(", ")), apt_line(&missing))
                }
            }
        });

        let users = accounts(root, "etc/passwd");
        let groups = accounts(root, "etc/group");
        let service = users.iter().find(|user| user.name == SERVICE_USER);
        checks.push(match service {
            None => Check::fail("service account", format!("no account named {SERVICE_USER}"), REINSTALL),
            Some(user) if user.id == 0 => Check::fail(
                "service account",
                format!("{SERVICE_USER} has UID 0; the Hub never runs as root"),
                "Give the account its own UID, then run install.sh again.",
            ),
            Some(user) => Check::ok("service account", format!("{SERVICE_USER}, UID {}", user.id)),
        });
        let socket_group = groups.iter().find(|group| group.name == SOCKET_GROUP);
        checks.push(match socket_group {
            None => Check::fail("socket group", format!("no group named {SOCKET_GROUP}"), REINSTALL),
            Some(group) => Check::ok("socket group", format!("{SOCKET_GROUP}, GID {}", group.id)),
        });
        let me = users
            .iter()
            .find(|user| user.id == caller.uid)
            .map_or_else(|| format!("UID {}", caller.uid), |user| user.name.clone());
        checks.push(match socket_group {
            _ if caller.uid == 0 => Check::ok("your access", "root"),
            _ if service.is_some_and(|user| user.id == caller.uid) => Check::ok("your access", "the service account"),
            None => Check::fail(
                "your access",
                format!("{me} can't use the Hub's socket without its group"),
                REINSTALL,
            ),
            Some(group) if caller.groups.contains(&group.id) => Check::ok("your access", format!("{me} is in {SOCKET_GROUP}")),
            Some(group) if group.members.contains(&me) => Check::fail(
                "your access",
                format!("{me} was added to {SOCKET_GROUP} after this login started"),
                "Log out and back in, then run doctor again.",
            ),
            Some(_) => Check::fail(
                "your access",
                format!("{me} is not in {SOCKET_GROUP}, which gives full control of the service account"),
                format!("sudo usermod --append --groups {SOCKET_GROUP} {me}"),
            ),
        });

        let absent: Vec<_> = UNITS
            .iter()
            .filter(|unit| !UNIT_DIRS.iter().any(|dir| root.join(dir).join(unit).is_file()))
            .copied()
            .collect();
        checks.push(if absent.is_empty() {
            Check::ok("units", format!("{} unit files", UNITS.len()))
        } else {
            Check::fail("units", format!("missing {}", absent.join(", ")), REINSTALL)
        });
        let wants = root.join("etc/systemd/system/multi-user.target.wants").join(HUB_UNIT);
        checks.push(if fs::symlink_metadata(wants).is_ok() {
            Check::ok("starts at boot", format!("{HUB_UNIT} is enabled"))
        } else {
            Check::fail(
                "starts at boot",
                format!("{HUB_UNIT} is not enabled"),
                format!("sudo systemctl enable --now {HUB_UNIT}"),
            )
        });
        checks.push(polkit_rule(root));
        let current = root.join("opt/ark-server-hub/current");
        checks.push(match fs::read_link(&current) {
            Ok(target) if current.join("ark-server-hubd").is_file() && current.join("ark-server-hubctl").is_file() => {
                Check::ok("programs", format!("current is {}", target.display()))
            }
            Ok(target) => Check::fail(
                "programs",
                format!("current points at {}, which lacks the programs", target.display()),
                REINSTALL,
            ),
            Err(_) => Check::fail("programs", "/opt/ark-server-hub/current is missing", REINSTALL),
        });

        let owner = service.map(|user| user.id);
        let start = format!("sudo systemctl start {HUB_UNIT}");
        checks.push(private_folder(root, "state folder", "var/lib/ark-server-hub", owner, &start));
        checks.push(recovery_copy(root));
        checks.push(private_folder(root, "game folder", "srv/ark-server-hub", owner, REINSTALL));
        checks.push(socket_folder(root, owner, socket_group.map(|group| group.id)));

        for (name, result) in ark_server_hub::linux::weight::runner_checks(root) {
            checks.push(match result {
                Ok(detail) => Check::ok(name, detail),
                Err(detail) if name == "open-file hard limit" => Check::warn(
                    name,
                    format!("This process: {detail}"),
                    Some("Check LimitNOFILE in ark-hub-game@.service, then rerun doctor with the service limit.".to_owned()),
                ),
                Err(detail) => Check::fail(
                    name,
                    detail,
                    if name == "vm.max_map_count" {
                        "sudo sysctl -w vm.max_map_count=1048576"
                    } else {
                        REINSTALL
                    },
                ),
            });
        }
        (checks, missing)
    }

    /// Whether the sealing key has a verified recovery copy, as `hubctl secrets status` says. Only the service
    /// account may read the key, so anyone else is told how to ask as that account.
    fn recovery_copy(root: &Path) -> Check {
        use ark_server_hub::state_dirs::{self, Recovery};
        const NAME: &str = "key recovery";
        let hubctl = "/opt/ark-server-hub/current/ark-server-hubctl";
        match state_dirs::recovery(&root.join("var/lib/ark-server-hub")) {
            Ok(Recovery::NoKey) => Check::ok(NAME, "no sealing key yet, so nothing is sealed"),
            Ok(Recovery::Verified { key_id, .. }) => Check::ok(NAME, format!("sealing key {key_id} has a verified recovery copy")),
            Ok(Recovery::Unverified { key_id }) => Check::warn(
                NAME,
                format!("sealing key {key_id} has no verified recovery copy, so a new machine would need every password again"),
                Some(format!(
                    "sudo -u {SERVICE_USER} {hubctl} secrets export-key FILE, and keep FILE outside the backups"
                )),
            ),
            Err(error) => Check::warn(
                NAME,
                format!("couldn't read the sealing key ({error}); only {SERVICE_USER} can"),
                Some(format!("sudo -u {SERVICE_USER} {hubctl} secrets status")),
            ),
        }
    }

    fn socket_folder(root: &Path, owner: Option<u32>, group: Option<u32>) -> Check {
        const NAME: &str = "socket folder";
        let restart = format!("sudo systemctl restart {HUB_UNIT}");
        let Ok(meta) = fs::symlink_metadata(root.join("run/ark-server-hub")) else {
            return Check::warn(
                NAME,
                "/run/ark-server-hub is missing, so the Hub isn't running",
                Some(format!("sudo systemctl start {HUB_UNIT}")),
            );
        };
        if !meta.is_dir()
            || owner.is_some_and(|uid| meta.uid() != uid)
            || group.is_some_and(|gid| meta.gid() != gid)
            || meta.mode() & 0o7777 != 0o750
        {
            return Check::fail(
                NAME,
                format!(
                    "/run/ark-server-hub is UID {}, GID {}, mode {}, not {SERVICE_USER}:{SOCKET_GROUP} 0750",
                    meta.uid(),
                    meta.gid(),
                    mode(&meta)
                ),
                restart,
            );
        }
        match fs::symlink_metadata(root.join("run/ark-server-hub/control.sock")) {
            Ok(socket)
                if socket.mode() & 0o7777 != 0o660
                    || owner.is_some_and(|uid| socket.uid() != uid)
                    || group.is_some_and(|gid| socket.gid() != gid) =>
            {
                Check::fail(
                    NAME,
                    format!(
                        "control.sock is UID {}, GID {}, mode {}, not {SERVICE_USER}:{SOCKET_GROUP} 0660",
                        socket.uid(),
                        socket.gid(),
                        mode(&socket)
                    ),
                    restart,
                )
            }
            Ok(_) => Check::ok(NAME, format!("/run/ark-server-hub and control.sock belong to {SOCKET_GROUP}")),
            Err(_) => Check::warn(NAME, "the Hub has not opened control.sock", Some(restart)),
        }
    }

    fn or_unknown(text: &str) -> &str {
        if text.is_empty() {
            "unknown"
        } else {
            text
        }
    }

    fn apt_line(missing: &[&str]) -> String {
        format!("sudo apt install {}", missing.join(" "))
    }

    /// The CLI table: 0 when nothing failed (warnings included), 9 when a check failed.
    fn exit_code(checks: &[Check]) -> u8 {
        if checks.iter().any(|check| check.status == Status::Fail) {
            9
        } else {
            0
        }
    }

    fn render(checks: &[Check], missing: &[&str], json: bool) -> String {
        if json {
            let rows: Vec<Value> = checks
                .iter()
                .map(|check| {
                    let status = match check.status {
                        Status::Ok => "ok",
                        Status::Warn => "warn",
                        Status::Fail => "fail",
                    };
                    json!({"name": check.name, "status": status, "detail": check.detail, "fix": check.fix})
                })
                .collect();
            let apt = (!missing.is_empty()).then(|| apt_line(missing));
            return json!({"ok": exit_code(checks) == 0, "checks": rows, "apt": apt}).to_string();
        }
        let mut out = String::new();
        for check in checks {
            let status = match check.status {
                Status::Ok => "ok",
                Status::Warn => "warn",
                Status::Fail => "FAIL",
            };
            out.push_str(&format!("{status:<5} {:<16} {}\n", check.name, check.detail));
            if let Some(fix) = &check.fix {
                out.push_str(&format!("{:<22} fix: {fix}\n", ""));
            }
        }
        if !missing.is_empty() {
            out.push_str(&format!("\nInstall the missing packages with:\n  {}\n", apt_line(missing)));
        }
        out.push_str("\ndoctor changed nothing.");
        out
    }

    pub(super) fn run(json: bool) -> u8 {
        // SAFETY: geteuid and getegid have no preconditions; getgroups writes at most `count` entries into a buffer that long.
        let caller = unsafe {
            let count = libc::getgroups(0, std::ptr::null_mut());
            let mut groups = if count > 0 {
                let mut groups = vec![0; usize::try_from(count).unwrap_or(0)];
                let filled = libc::getgroups(count, groups.as_mut_ptr());
                groups.truncate(usize::try_from(filled).unwrap_or(0));
                groups
            } else {
                Vec::new()
            };
            groups.push(libc::getegid());
            Caller {
                uid: libc::geteuid(),
                groups,
            }
        };
        let (checks, missing) = checks(Path::new("/"), &caller, std::env::consts::ARCH);
        println!("{}", render(&checks, &missing, json));
        exit_code(&checks)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::fs::{symlink, PermissionsExt};
        use std::path::PathBuf;

        const ALL: &str =
            "polkitd tzdata ca-certificates lib32gcc-s1 xvfb bubblewrap tar gzip xz-utils python3 util-linux apparmor-profiles";

        struct Host {
            root: PathBuf,
            caller: Caller,
            uid: u32,
            gid: u32,
        }

        impl Drop for Host {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.root);
            }
        }

        impl Host {
            /// A healthy Ubuntu 24.04 host as install.sh leaves it, owned by whoever runs the test.
            fn new() -> Self {
                static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
                let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let root = std::env::temp_dir().join(format!("hubctl-doctor-{}-{next}", std::process::id()));
                fs::create_dir(&root).unwrap();
                // As root the fixture's folders are given to a stand-in service account, as the installer does;
                // otherwise they stay the runner's, who then plays the service account.
                // SAFETY: geteuid has no preconditions.
                let (uid, gid) = if unsafe { libc::geteuid() } == 0 {
                    (4321, 4321)
                } else {
                    // SAFETY: getuid has no preconditions.
                    (unsafe { libc::getuid() }, fs::metadata(&root).unwrap().gid())
                };
                let host = Self {
                    root,
                    caller: Caller {
                        uid: 4000,
                        groups: vec![4000, gid],
                    },
                    uid,
                    gid,
                };
                host.write("etc/os-release", "NAME=\"Ubuntu\"\nID=ubuntu\nVERSION_ID=\"24.04\"\n");
                host.packages(ALL);
                host.write("etc/passwd", &format!("root:x:0:0::/root:/bin/bash\narkhub:x:{uid}:{gid}::/var/lib/ark-server-hub:/usr/sbin/nologin\nalice:x:4000:4000::/home/alice:/bin/bash\n"));
                host.write("etc/group", &format!("root:x:0:\narkhub:x:{gid}:\nark-server-hub:x:{gid}:alice\n"));
                for unit in UNITS {
                    host.write(&format!("usr/local/lib/systemd/system/{unit}"), "[Unit]\n");
                }
                host.dir("etc/systemd/system/multi-user.target.wants", 0o755);
                symlink(
                    "/usr/local/lib/systemd/system/ark-server-hub.service",
                    host.root.join("etc/systemd/system/multi-user.target.wants/ark-server-hub.service"),
                )
                .unwrap();
                host.write("etc/polkit-1/rules.d/50-ark-server-hub.rules", "polkit.addRule()\n");
                host.write("opt/ark-server-hub/0.2.0/ark-server-hubd", "");
                host.write("opt/ark-server-hub/0.2.0/ark-server-hubctl", "");
                symlink("0.2.0", host.root.join("opt/ark-server-hub/current")).unwrap();
                host.dir("var/lib/ark-server-hub", 0o700);
                host.dir("srv/ark-server-hub", 0o700);
                host.dir("run/ark-server-hub", 0o750);
                host.write("run/ark-server-hub/control.sock", "");
                fs::set_permissions(host.root.join("run/ark-server-hub/control.sock"), fs::Permissions::from_mode(0o660)).unwrap();
                host.write("proc/sys/kernel/apparmor_restrict_unprivileged_userns", "1\n");
                host.write(
                    "sys/kernel/security/apparmor/profiles",
                    "bwrap (unconfined)\nunpriv_bwrap (enforce)\n",
                );
                host.write("proc/self/limits", "Max open files 1024 524288 files\n");
                host.write("proc/sys/vm/max_map_count", "1048576\n");
                for path in [
                    "var/lib/ark-server-hub",
                    "srv/ark-server-hub",
                    "run/ark-server-hub",
                    "run/ark-server-hub/control.sock",
                ] {
                    host.own(path);
                }
                host
            }

            fn write(&self, path: &str, text: &str) {
                let path = self.root.join(path);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, text).unwrap();
            }

            fn own(&self, path: &str) {
                // SAFETY: geteuid has no preconditions.
                if unsafe { libc::geteuid() } == 0 {
                    std::os::unix::fs::lchown(self.root.join(path), Some(self.uid), Some(self.gid)).unwrap();
                }
            }

            fn dir(&self, path: &str, mode: u32) {
                fs::create_dir_all(self.root.join(path)).unwrap();
                fs::set_permissions(self.root.join(path), fs::Permissions::from_mode(mode)).unwrap();
            }

            fn packages(&self, names: &str) {
                let status: Vec<_> = names
                    .split_whitespace()
                    .map(|name| format!("Package: {name}\nStatus: install ok installed\nArchitecture: amd64\n"))
                    .collect();
                self.write(
                    "var/lib/dpkg/status",
                    &(status.join("\n") + "\nPackage: xvfb-old\nStatus: deinstall ok config-files\n"),
                );
            }

            fn check(&self, arch: &str) -> (Vec<Check>, Vec<&'static str>) {
                checks(&self.root, &self.caller, arch)
            }

            fn find(&self, name: &str) -> Check {
                self.check("x86_64").0.into_iter().find(|check| check.name == name).unwrap()
            }
        }

        #[test]
        fn doctor_passes_a_host_as_the_installer_leaves_it() {
            let host = Host::new();
            let (checks, missing) = host.check("x86_64");
            let failed: Vec<_> = checks.iter().filter(|check| check.status != Status::Ok).collect();
            assert!(failed.is_empty(), "{failed:#?}");
            assert_eq!(checks.len(), 17);
            assert!(missing.is_empty());
            assert_eq!(exit_code(&checks), 0);
            let text = render(&checks, &missing, false);
            assert!(
                text.contains(
                    "ok    packages         polkitd, tzdata, ca-certificates, lib32gcc-s1, xvfb, bubblewrap, tar, gzip, xz-utils, python3, util-linux, apparmor-profiles\n"
                ),
                "{text}"
            );
            assert!(text.ends_with("\ndoctor changed nothing."), "{text}");
            assert!(!text.contains("apt install"), "{text}");
        }

        #[test]
        fn doctor_prints_one_apt_line_for_the_packages_this_release_and_architecture_need() {
            let host = Host::new();
            host.packages("tzdata ca-certificates lib32gcc-s1 bubblewrap tar gzip xz-utils python3 util-linux");
            let (checks, missing) = host.check("x86_64");
            assert_eq!(missing, ["polkitd", "xvfb", "apparmor-profiles"]);
            assert_eq!(exit_code(&checks), 9);
            let text = render(&checks, &missing, false);
            assert!(
                text.contains("\nInstall the missing packages with:\n  sudo apt install polkitd xvfb apparmor-profiles\n"),
                "{text}"
            );
            let parsed: Value = serde_json::from_str(&render(&checks, &missing, true)).unwrap();
            assert_eq!(parsed["apt"], "sudo apt install polkitd xvfb apparmor-profiles");
            assert_eq!(parsed["ok"], false);
            let packages = parsed["checks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["name"] == "packages")
                .unwrap();
            assert_eq!(
                (packages["status"].as_str(), packages["fix"].as_str()),
                (Some("fail"), Some("sudo apt install polkitd xvfb apparmor-profiles"))
            );

            host.packages("");
            host.write("etc/os-release", "ID=ubuntu\nVERSION_ID=26.04\n");
            assert_eq!(
                host.check("aarch64").1,
                [
                    "polkitd",
                    "tzdata",
                    "ca-certificates",
                    "xvfb",
                    "bubblewrap",
                    "tar",
                    "gzip",
                    "xz-utils",
                    "python3",
                    "util-linux"
                ]
            );
            assert_eq!(host.check("x86_64").1.len(), 11);
        }

        #[test]
        fn doctor_says_how_to_join_the_socket_group() {
            let mut host = Host::new();
            host.caller.groups = vec![4000];
            let check = host.find("your access");
            assert_eq!(check.status, Status::Fail);
            assert_eq!(check.fix.as_deref(), Some("Log out and back in, then run doctor again."));
            host.write("etc/group", &format!("arkhub:x:{0}:\nark-server-hub:x:{0}:\n", host.gid));
            assert_eq!(
                host.find("your access").fix.as_deref(),
                Some("sudo usermod --append --groups ark-server-hub alice")
            );
            host.caller.uid = 0;
            assert_eq!(host.find("your access").status, Status::Ok);
            fs::remove_file(host.root.join("etc/group")).unwrap();
            host.caller.uid = 4000;
            assert_eq!(host.find("socket group").status, Status::Fail);
            assert_eq!(host.find("your access").fix.as_deref(), Some(REINSTALL));
        }

        #[test]
        fn doctor_names_the_folder_fix_without_changing_it() {
            let host = Host::new();
            fs::set_permissions(host.root.join("var/lib/ark-server-hub"), fs::Permissions::from_mode(0o750)).unwrap();
            let check = host.find("state folder");
            assert_eq!(
                (check.status, check.fix.as_deref()),
                (Status::Fail, Some("sudo chmod 0700 /var/lib/ark-server-hub"))
            );
            assert_eq!(
                fs::metadata(host.root.join("var/lib/ark-server-hub")).unwrap().mode() & 0o777,
                0o750
            );
            host.write("etc/passwd", "arkhub:x:4999:4999::/:/usr/sbin/nologin\n");
            assert_eq!(
                host.find("game folder").fix.as_deref(),
                Some("sudo chown arkhub:arkhub /srv/ark-server-hub")
            );
            fs::remove_dir(host.root.join("srv/ark-server-hub")).unwrap();
            assert_eq!(host.find("game folder").detail, "/srv/ark-server-hub is missing");
        }

        #[test]
        fn doctor_reports_units_rule_programs_and_profile() {
            let host = Host::new();
            fs::remove_file(host.root.join("usr/local/lib/systemd/system/ark-hub-game@.service")).unwrap();
            fs::remove_file(host.root.join("etc/systemd/system/multi-user.target.wants/ark-server-hub.service")).unwrap();
            fs::remove_file(host.root.join("etc/polkit-1/rules.d/50-ark-server-hub.rules")).unwrap();
            fs::remove_file(host.root.join("opt/ark-server-hub/0.2.0/ark-server-hubd")).unwrap();
            host.write("sys/kernel/security/apparmor/profiles", "other (enforce)\n");
            assert_eq!(host.find("units").detail, "missing ark-hub-game@.service");
            assert_eq!(
                host.find("starts at boot").fix.as_deref(),
                Some("sudo systemctl enable --now ark-server-hub.service")
            );
            assert_eq!(host.find("polkit rule").status, Status::Fail);
            assert_eq!(host.find("programs").detail, "current points at 0.2.0, which lacks the programs");
            assert_eq!(
                host.find("bwrap profile").detail,
                "AppArmor restricts unprivileged user namespaces and bwrap-userns-restrict is missing or could not be verified"
            );
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn doctor_warns_when_it_cannot_check_the_polkit_rule() {
            // Root can traverse a directory regardless of its mode.
            // SAFETY: geteuid has no preconditions.
            if unsafe { libc::geteuid() } == 0 {
                return;
            }
            let host = Host::new();
            host.dir("etc/polkit-1/rules.d", 0o000);
            let inaccessible = host.find("polkit rule");
            host.write("usr/share/polkit-1/rules.d/50-ark-server-hub.rules", "");
            let readable = host.find("polkit rule");
            host.dir("etc/polkit-1/rules.d", 0o700);
            assert_eq!(inaccessible.status, Status::Warn);
            assert_eq!(inaccessible.fix.as_deref(), Some("sudo ark-server-hubctl doctor"));
            assert_eq!(readable.status, Status::Ok);
        }

        #[test]
        fn doctor_warns_but_passes_while_the_hub_is_stopped_and_fails_a_wrong_socket_mode() {
            let host = Host::new();
            fs::set_permissions(host.root.join("run/ark-server-hub/control.sock"), fs::Permissions::from_mode(0o666)).unwrap();
            let check = host.find("socket folder");
            assert_eq!(
                (check.status, check.fix.as_deref()),
                (Status::Fail, Some("sudo systemctl restart ark-server-hub.service"))
            );
            fs::remove_dir_all(host.root.join("run/ark-server-hub")).unwrap();
            assert_eq!(host.find("socket folder").status, Status::Warn);
            host.write("etc/os-release", "ID=debian\nVERSION_ID=13\n");
            let (checks, _) = host.check("x86_64");
            assert_eq!(
                checks[0].detail,
                "debian 13: this preview is qualified on Ubuntu 24.04 and 26.04 only"
            );
            assert!(checks
                .iter()
                .any(|check| check.name == "bwrap profile" && check.status == Status::Ok));
            assert_eq!(exit_code(&checks), 0);
            fs::remove_file(host.root.join("var/lib/dpkg/status")).unwrap();
            assert_eq!(exit_code(&host.check("x86_64").0), 9);
        }

        #[test]
        fn doctor_says_whether_the_sealing_key_has_a_verified_recovery_copy() {
            use ark_server_hub::state_dirs;
            let host = Host::new();
            let state = host.root.join("var/lib/ark-server-hub");
            assert_eq!(host.find("key recovery").detail, "no sealing key yet, so nothing is sealed");
            let (id, _) = state_dirs::replace_lost_sealing_key(&state).unwrap();
            let check = host.find("key recovery");
            assert_eq!(check.status, Status::Warn, "{check:?}");
            assert!(check.detail.contains(&id), "{check:?}");
            assert!(check.fix.as_deref().unwrap().contains("secrets export-key FILE"), "{check:?}");
            assert_eq!(exit_code(&host.check("x86_64").0), 0, "a missing copy warns and fails nothing");
            state_dirs::export_sealing_key(&state, &host.root.join("recovery.key"), b"a long enough passphrase").unwrap();
            let check = host.find("key recovery");
            assert_eq!(
                (check.status, check.detail.as_str()),
                (Status::Ok, format!("sealing key {id} has a verified recovery copy").as_str())
            );
            // A key others could read is never loaded, so doctor sends the reader to the service account.
            fs::set_permissions(state.join(state_dirs::SEALING_KEY), fs::Permissions::from_mode(0o644)).unwrap();
            let check = host.find("key recovery");
            assert_eq!(check.status, Status::Warn);
            assert!(
                check.fix.as_deref().unwrap().ends_with("ark-server-hubctl secrets status"),
                "{check:?}"
            );
            let state_folder = host.find("state folder");
            assert_eq!(state_folder.status, Status::Ok, "{state_folder:?}");
        }

        #[test]
        fn doctor_parses_on_linux_only_and_checks_this_machine_only() {
            let words = |list: &[&str]| list.iter().map(|word| (*word).to_owned()).collect::<Vec<_>>();
            assert!(matches!(
                crate::parse(&words(&["doctor"]), "hubctl", true),
                Ok(crate::Cli::Doctor(false))
            ));
            assert!(matches!(
                crate::parse(&words(&["doctor", "--json"]), "hubctl", true),
                Ok(crate::Cli::Doctor(true))
            ));
            assert_eq!(
                crate::parse(&words(&["doctor", "--fix"]), "hubctl", true).err().as_deref(),
                Some("doctor takes only --json.")
            );
            let remote = crate::parse(&words(&["--host", "https://h:8443", "doctor"]), "hubctl", true)
                .err()
                .unwrap();
            assert!(remote.starts_with("doctor checks this machine"), "{remote}");
            assert!(crate::parse(&words(&["doctor"]), "hubctl", false).is_err());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn cli(words: &[&str]) -> Result<Cli, String> {
        parse(&words.iter().map(|word| (*word).to_owned()).collect::<Vec<_>>(), "arkhub", false)
    }

    #[test]
    fn a_wait_prints_each_state_once_when_it_changes() {
        let mut out = Vec::new();
        let mut console = ConsoleProgress::new(&mut out);
        for state in ["Stopped", "Stopped", "Backing up 10%", "Backing up 10%", "Stopped", "Stopped"] {
            console.send(json!({"params": {"message": state}})).unwrap();
        }
        assert_eq!(String::from_utf8(out).unwrap(), "Stopped\nBacking up 10%\nStopped\n");
    }

    #[test]
    fn reg_f2_a_host_update_that_restarts_without_warning_is_confirmed_like_a_zero_minute_restart() {
        let caps = json!({"hostId": "host-1", "operations": {"update": 1}});
        let run = |details: Result<PipeReply, ClientError>, yes: bool| {
            let mut details = Some(details);
            let (mut gets, mut posts, mut stdout, mut stderr) = (0, 0, Vec::new(), Vec::new());
            let mut empty_in = io::Cursor::new(Vec::<u8>::new());
            let mut host_io = HostIo {
                stdout: &mut stdout,
                stderr: &mut stderr,
                stdin: &mut empty_in,
                interactive: false,
            };
            let update = HostAction::Update {
                id: "island".into(),
                validate: false,
                yes,
            };
            let mut exchange = |request: mcp::PipeRequest| {
                if request.method == "GET" {
                    assert_eq!(request.path, "/api/v1/servers/island");
                    gets += 1;
                    return details.take().unwrap();
                }
                posts += 1;
                answer(
                    202,
                    json!({"hostId": "host-1", "jobId": "job-upd", "result": "started", "minutes": 0, "restart": true}),
                )
            };
            let done = execute_host_action(&update, &caps, true, &mut exchange, &mut host_io);
            (done.map_err(|error| error.body()), gets, posts)
        };
        let unwarned = || answer(200, json!({"state": "Running", "updateWarningMinutes": 0}));
        let (done, gets, posts) = run(unwarned(), false);
        assert!(done.unwrap_err().to_string().contains("--yes"));
        assert_eq!((gets, posts), (1, 0), "nothing is sent unconfirmed");
        // --yes skips the /api/v1/servers/{id} details pre-check completely.
        assert_eq!(run(unwarned(), true), (Ok(()), 0, 1));
        assert_eq!(
            run(answer(200, json!({"state": "Running", "updateWarningMinutes": 5})), false),
            (Ok(()), 1, 1)
        );
        assert_eq!(run(answer(200, json!({"state": "Stopped"})), false), (Ok(()), 1, 1));
        // A details read that fails when confirmation has not been supplied is a refusal.
        let (done, gets, posts) = run(answer(429, json!({"error": "rate_limited", "message": "Too many requests"})), false);
        assert!(done.is_err());
        assert_eq!((gets, posts), (1, 0));
    }

    #[test]
    fn reg_f2_a_host_update_of_a_running_server_says_it_restarts_and_who_with() {
        assert_eq!(restart_note(&json!({"result": "queued"})), "");
        assert_eq!(
            restart_note(&json!({"restart": true, "minutes": 15, "alsoRestarting": ["Center"]})),
            "  (players get a 15-minute warning, then it saves, stops, updates and restarts; Center restarts with it)"
        );
        assert_eq!(
            restart_note(&json!({"restart": true, "minutes": 0, "alsoRestarting": []})),
            "  (it saves, stops, updates and restarts now)"
        );
    }

    fn action(words: &[&str]) -> Run {
        let Ok(Cli::Run(run)) = cli(words) else {
            panic!("Expected a runnable command: {words:?}");
        };
        run
    }

    #[test]
    fn linux_refuses_start_before_contacting_the_hub() {
        for args in [["--start", "servers"], ["servers", "--start"]] {
            let words = args.map(str::to_owned);
            let Err(message) = parse(&words, env!("CARGO_BIN_NAME"), true) else {
                panic!("Linux accepted --start in {args:?}");
            };
            assert!(message.contains("systemctl start ark-server-hub"), "{message}");
        }
    }

    #[test]
    fn cli_version_is_a_standalone_argument_under_either_name() {
        for (invoked_as, expected) in [("arkhub.exe", "arkhub"), ("ark-server-hubctl", "ark-server-hubctl")] {
            let name = cli_name(invoked_as);
            assert_eq!(name, expected);
            assert!(matches!(parse(&["--version".into()], name, true), Ok(Cli::Version)));
            assert!(parse(&["--version".into(), "--unknown".into()], name, true).is_err());
        }
    }

    #[test]
    fn verify_parses_on_every_os_and_needs_no_hub() {
        for linux in [false, true] {
            let words = |words: &[&str]| -> Vec<String> { words.iter().map(|word| (*word).to_owned()).collect() };
            let verify = |args: &[&str]| parse(&words(args), "ark-server-hubctl", linux);
            let Ok(Cli::Verify(plain)) = verify(&["verify", "dl/ark.tar.gz"]) else {
                panic!("verify did not parse");
            };
            assert_eq!(
                plain,
                VerifyOptions {
                    archive: "dl/ark.tar.gz".into(),
                    sums: None,
                    signature: None
                }
            );
            let Ok(Cli::Verify(full)) = verify(&["verify", "--sums", "S", "a.zip", "--signature", "G"]) else {
                panic!("verify with files did not parse");
            };
            assert_eq!((full.sums, full.signature), (Some("S".into()), Some("G".into())));
            for bad in [
                &["verify"][..],
                &["verify", "a", "b"],
                &["verify", "a", "--sums"],
                &["verify", "a", "--sums", "x", "--sums", "y"],
                &["verify", "a", "--bogus", "x"],
                &["--host", "https://h:1", "verify", "a"],
            ] {
                assert!(verify(bad).is_err(), "{bad:?}");
            }
        }
    }

    #[test]
    fn verify_reads_the_checksums_beside_the_archive_and_fails_with_exit_1() {
        let folder = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/release");
        let options = |name: &str| VerifyOptions {
            archive: folder.join(name),
            sums: None,
            signature: None,
        };
        let archive = options("ark-server-hub-0.2.0.zip");
        assert_eq!(run_verify(&archive), 1, "the shipping CLI must reject test signatures");
        let fixture = include_str!("../../packaging/release-keys/ark-server-hub-TEST-ONLY.pub");
        let keys = [ark_server_hub::release_sig::ReleaseKey::parse("fixture", fixture).unwrap()];
        assert_eq!(verify_with_keys(&archive, &keys), 0);
        assert_eq!(verify_with_keys(&options("ark-server-hub-0.1.0.zip"), &keys), 1, "missing archive");
        let wrong_signature = VerifyOptions {
            signature: Some(folder.join("SHA256SUMS.txt")),
            ..options("ark-server-hub-0.2.0.zip")
        };
        assert_eq!(verify_with_keys(&wrong_signature, &keys), 1);
    }

    #[test]
    fn host_read_commands_select_the_expected_transport() {
        for (word, path) in [
            ("version", CAPABILITIES),
            ("capabilities", CAPABILITIES),
            ("status", HOST_STATUS),
            ("identity", IDENTITY),
        ] {
            let words = [word.to_owned(), "--json".to_owned()];
            let Ok(Cli::HostRead(read, true, None)) = parse(&words, "hubctl", true) else {
                panic!("Expected local host read: {word}");
            };
            assert_eq!(read.path(), path);
            let remote = cli(&["--host", "https://host:443", word, "--json"]);
            if word == "identity" {
                assert!(matches!(remote, Err(message) if message == LOCAL_IDENTITY));
            } else {
                let Ok(Cli::HostRead(read, true, Some(remote))) = remote else {
                    panic!("Expected remote host read: {word}");
                };
                assert_eq!(remote.address, "https://host:443");
                assert_eq!(read.path(), path);
            }
        }
        let words = ["status".to_owned(), "profile-id".to_owned()];
        assert!(matches!(parse(&words, "hubctl", true), Ok(Cli::Run(run)) if run.args["id"] == "profile-id"));
    }

    #[test]
    fn host_reads_report_client_and_daemon_version_and_socket_identity() {
        let mut exchange = |request: mcp::PipeRequest| {
            let body = match request.path.as_str() {
                CAPABILITIES => json!({"appVersion":"0.2.1", "commit":"daemon-sha", "operations": {"profiles":1}}),
                IDENTITY => json!({"hostId":"paired-host", "spkiSha256":"a".repeat(64)}),
                _ => panic!("Unexpected host route {}", request.path),
            };
            Ok(PipeReply { v: 1, status: 200, body })
        };
        let version = host_read(HostRead::Version, false, None, "hubctl", &mut exchange).unwrap();
        assert!(version.contains(&format!("hubctl {VERSION} ({})", env!("HUB_GIT_HASH"))));
        assert!(version.contains("Host 0.2.1 (daemon-sha)"));
        let identity = host_read(HostRead::Identity, true, None, "hubctl", &mut exchange).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&identity).unwrap(),
            json!({"hostId":"paired-host", "spkiSha256":"a".repeat(64)})
        );
        let capabilities = host_read(HostRead::Capabilities, true, None, "hubctl", &mut exchange).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&capabilities).unwrap()["operations"]["profiles"], 1);
    }

    #[test]
    fn key_create_validates_arguments_and_requires_the_local_linux_socket() {
        let valid = ["key", "create", "--sets", "read,operate", "--days", "365", "--label", "CI reader"];
        let words = valid.map(str::to_owned);
        assert!(matches!(parse(&words, "hubctl", true), Ok(Cli::KeyCreate(options))
            if options.sets == ["read", "operate"] && options.days == 365 && options.label.as_deref() == Some("CI reader")));
        assert!(matches!(parse(&words, "hubctl", false), Err(message) if message.contains("unavailable on Windows")));
        // The desktop and the guide give this command to paste.
        let command = host_client::key_command();
        assert!(include_str!("../../GUIDE.md").contains(&command), "{command}");
        let pasted: Vec<_> = command.split(' ').skip(4).map(str::to_owned).collect();
        assert!(matches!(parse(&pasted, "hubctl", true), Ok(Cli::KeyCreate(options))
            if options.sets == KEY_SETS && options.days == host_client::KEY_DAYS && options.label.as_deref() == Some("second-pc")));
        let remote: Vec<_> = ["--host", "https://host:443"].into_iter().chain(valid).map(str::to_owned).collect();
        assert!(matches!(parse(&remote, "hubctl", true), Err(message) if message.contains("local Linux socket")));
        for (sets, days) in [
            ("bad", "1"),
            ("read,read", "1"),
            ("read,", "1"),
            ("", "1"),
            ("read", "0"),
            ("read", "366"),
            ("read", "abc"),
        ] {
            let words = ["key", "create", "--sets", sets, "--days", days].map(str::to_owned);
            assert!(parse(&words, "hubctl", true).is_err(), "{words:?}");
        }
        let missing = ["key", "create", "--sets", "read"].map(str::to_owned);
        assert!(parse(&missing, "hubctl", true).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn key_create_uses_socket_and_prints_only_token_to_stdout() {
        let fixture = pipe_client::Fixture::new();
        let token = "a".repeat(64);
        let server = fixture.reply(vec![
            (200, json!({"hostId": "fixture-host"})),
            (
                202,
                json!({"id":"key-1", "token":token, "sets":["read","operate"], "expires":"2027-01-01T00:00:00Z"}),
            ),
            (200, json!({"hostId": "fixture-host"})),
            (202, json!({"token":null})),
        ]);
        let mut transport = |request| fixture.exchange(request);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let options = || KeyOptions {
            sets: vec!["read".into(), "operate".into()],
            days: 8,
            label: Some("fixture".into()),
        };
        create_key(options(), &mut transport, || "fixture".into(), &mut stdout, &mut stderr).unwrap();
        assert_eq!(stdout, format!("{token}\n").as_bytes());
        let summary = String::from_utf8(stderr).unwrap();
        assert!(summary.contains("Key key-1, sets read,operate, expires 2027-01-01T00:00:00Z"));
        assert!(summary.contains("shown only once"));
        assert!(!summary.contains(&token));
        stdout.clear();
        let without_label = KeyOptions { label: None, ..options() };
        let replay = create_key(without_label, &mut transport, || "fixture".into(), &mut stdout, &mut Vec::new()).unwrap_err();
        assert_ne!(client_exit(&replay), 0);
        assert!(replay.message().contains("already shown and cannot be shown again"));
        assert!(stdout.is_empty());
        let requests = server.join().unwrap();
        assert_eq!(requests[0]["path"], CAPABILITIES);
        assert_eq!(requests[0]["method"], "GET");
        assert_eq!(requests[1]["path"], OPERATOR_KEYS);
        assert_eq!(requests[1]["method"], "POST");
        let id = requests[1]["body"]["requestId"].as_str().unwrap();
        assert_eq!(id.len(), 32);
        assert_ne!(requests[1]["body"]["requestId"], requests[3]["body"]["requestId"]);
        assert_eq!(requests[3]["body"]["label"], "hubctl key");
        assert_eq!(
            requests[1]["body"],
            json!({
                "hostId": "fixture-host", "requestId": id, "sets": ["read", "operate"], "expiresInDays": 8, "label": "fixture"
            })
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn key_list_revoke_and_rotate_use_the_socket_and_never_list_a_token() {
        let words = |text: &str| text.split(' ').map(str::to_owned).collect::<Vec<_>>();
        assert!(matches!(
            parse(&words("key list --json"), "hubctl", true),
            Ok(Cli::Key(KeyAction::List, true))
        ));
        assert!(
            matches!(parse(&words("key revoke key-1"), "hubctl", true), Ok(Cli::Key(KeyAction::Revoke { id }, false)) if id == "key-1")
        );
        assert!(matches!(
            parse(&words("key rotate key-1 --days 30"), "hubctl", true),
            Ok(Cli::Key(KeyAction::Rotate { id, days: Some(30) }, false)) if id == "key-1"
        ));
        for bad in [
            "key revoke",
            "key rotate key-1 --json",
            "key rotate key-1 --days 0",
            "key list extra",
        ] {
            assert!(parse(&words(bad), "hubctl", true).is_err(), "{bad}");
        }
        assert!(parse(&words("--host https://example.invalid:1 key list"), "hubctl", true).is_err());

        let fixture = pipe_client::Fixture::new();
        let token = "b".repeat(64);
        let server = fixture.reply(vec![
            (
                200,
                json!({"keys": [{"id": "key-1", "token": null, "sets": ["read"], "expires": "2027-01-01T00:00:00Z", "label": "ops"}]}),
            ),
            (200, json!({"hostId": "fixture-host"})),
            (
                202,
                json!({"id": "key-1", "token": token, "sets": ["read"], "expires": "2027-02-01T00:00:00Z"}),
            ),
            (200, json!({"hostId": "fixture-host"})),
            (202, json!({"id": "key-1", "token": null, "revoked": true})),
        ]);
        let mut transport = |request| fixture.exchange(request);
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        manage_key(
            KeyAction::List,
            false,
            &mut transport,
            || "fixture".into(),
            &mut stdout,
            &mut stderr,
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(stdout.clone()).unwrap(),
            "key-1  read  expires 2027-01-01T00:00:00Z  ops\n"
        );
        stdout.clear();
        let rotate = KeyAction::Rotate {
            id: "key-1".into(),
            days: Some(31),
        };
        manage_key(rotate, false, &mut transport, || "fixture".into(), &mut stdout, &mut stderr).unwrap();
        assert_eq!(stdout, format!("{token}\n").as_bytes(), "only the token goes to stdout");
        assert!(!String::from_utf8_lossy(&stderr).contains(&token));
        stdout.clear();
        let revoke = KeyAction::Revoke { id: "key-1".into() };
        manage_key(revoke, true, &mut transport, || "fixture".into(), &mut stdout, &mut stderr).unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&stdout).unwrap()["revoked"], true);
        let requests = server.join().unwrap();
        assert_eq!(
            (&requests[0]["method"], &requests[0]["path"]),
            (&json!("GET"), &json!(OPERATOR_KEYS))
        );
        assert_eq!(requests[2]["path"], format!("{OPERATOR_KEYS}/key-1/rotate"));
        assert_eq!(requests[2]["body"]["expiresInDays"], 31);
        assert_eq!(requests[4]["path"], format!("{OPERATOR_KEYS}/key-1/revoke"));
        for index in [2, 4] {
            assert_eq!(requests[index]["method"], "POST");
            assert_eq!(requests[index]["body"]["hostId"], "fixture-host");
            assert_eq!(requests[index]["body"]["requestId"].as_str().unwrap().len(), 32);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn key_create_reports_socket_group_for_non_administrator() {
        let fixture = pipe_client::Fixture::new();
        let server = fixture.reply(vec![(403, json!({"error": "forbidden"}))]);
        let mut stdout = Vec::new();
        let error = create_key(
            KeyOptions {
                sets: vec!["read".into()],
                days: 1,
                label: None,
            },
            &mut |request| fixture.exchange(request),
            || "arkhub-admin".into(),
            &mut stdout,
            &mut Vec::new(),
        )
        .unwrap_err();
        assert_eq!(client_exit(&error), 4);
        assert!(error.message().contains("not a hub administrator"));
        assert!(error.message().contains("arkhub-admin"));
        assert!(stdout.is_empty());
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn cli_parses_catalogue_commands_and_options() {
        let run = action(&[
            "--start",
            "stop",
            "island",
            "--minutes",
            "5",
            "--reason",
            "game update",
            "--wait",
            "--json",
        ]);
        assert_eq!(run.tool.name, "stop_server");
        assert_eq!(
            run.args,
            json!({"id": "island", "minutes": 5, "reason": "game update", "wait": true})
        );
        assert!(run.options.start && run.options.json);
        assert_eq!(action(&["log", "island", "-n", "100"]).args, json!({"id": "island", "lines": 100}));
        let stats = action(&["stats", "island", "--range", "7d"]);
        assert_eq!((stats.tool.name, stats.tool.path), ("get_history", "/api/v1/servers/{id}/history"));
        assert_eq!(stats.args, json!({"id": "island", "range": "7d"}));
        assert!(action(&["events", "--follow"]).options.follow);
        assert!(action(&["start", "--all"]).options.all);
        assert!(action(&["stop", "--all", "--minutes", "1"]).options.all);
        assert_eq!(
            action(&["mods", "edit", "island", "--add", "[123,456]"]).args["add"],
            json!([123, 456])
        );
        assert!(matches!(cli(&["help", "settings", "set"]), Ok(Cli::Help(Some(tool))) if tool.name == "set_setting"));
        assert!(matches!(cli(&["mcp"]), Ok(Cli::Mcp(None))));
        assert!(matches!(cli(&["mcp", "config", "codex"]), Ok(Cli::Config(client, None)) if client == "codex"));
    }

    #[test]
    fn mcp_takes_the_remote_host_before_or_after_the_command() {
        let pin = "a".repeat(64);
        let remote = |cli: Result<Cli, String>| match cli {
            Ok(Cli::Mcp(Some(RemoteOptions { address, trust }))) => (address, trust),
            Ok(Cli::Config(client, Some(RemoteOptions { address, trust: None }))) => (address, Some(client)),
            other => panic!("Expected remote MCP: {:?}", other.err()),
        };
        let host = "https://hub.lan:8443".to_owned();
        assert_eq!(remote(cli(&["--host", &host, "mcp"])), (host.clone(), None));
        assert_eq!(
            remote(cli(&["--host", &host, "--trust", &pin, "mcp"])),
            (host.clone(), Some(pin.clone()))
        );
        assert_eq!(
            remote(cli(&["mcp", "--host", &host, "--trust", &pin])),
            (host.clone(), Some(pin.clone()))
        );
        assert_eq!(
            remote(cli(&["--host", &host, "mcp", "--trust", &pin])),
            (host.clone(), Some(pin.clone()))
        );
        assert_eq!(
            remote(cli(&["mcp", "config", "cursor", "--host", &host])),
            (host.clone(), Some("cursor".into()))
        );
        assert_eq!(
            remote(cli(&["--host", &host, "mcp", "config", "vscode"])),
            (host.clone(), Some("vscode".into()))
        );
        for (words, message) in [
            (&["mcp", "--trust", &pin][..], "--trust requires --host"),
            (&["mcp", "--host"][..], "Missing address for --host"),
            (&["mcp", "--host", "--trust", &pin][..], "Missing address for --host"),
            (&["--host", &host, "mcp", "--host", &host][..], "Repeated option --host"),
            (&["mcp", "--start"][..], "--start is unavailable for mcp"),
        ] {
            assert_eq!(cli(words).err().as_deref(), Some(message), "{words:?}");
        }
        // A saved client config must not carry --trust: the pin is saved once, when pairing.
        assert!(cli(&["mcp", "config", "codex", "--host", &host, "--trust", &pin])
            .is_err_and(|message| message.contains("Pair the host first")));
        assert!(cli(&["mcp", "config", "unknown", "--host", &host]).is_err());
        assert!(cli(&["mcp", "serve"]).is_err());
        let linux = parse(&["mcp".to_owned(), "--start".to_owned()], "ark-server-hubctl", true);
        assert_eq!(linux.err().as_deref(), Some(START_ON_LINUX));
    }

    #[test]
    fn cli_rejects_invalid_arguments() {
        for words in [
            &["servers", "--all"][..],
            &["start", "island", "--all"],
            &["start"],
            &["servers", "--wait"],
            &["log", "island", "-n", "501"],
            &["stop", "island", "--minutes", "-1"],
            &["stop", "island", "--reason", "--yes"],
            &["stop", "island", "--confirm", "island"],
            &["mods", "edit", "island", "--add", "[123]", "--remove", "456"],
            &["mcp", "config", "unknown"],
            &["kill", "--all", "--yes"],
            &["wipe", "--all", "--yes"],
            &["rcon", "--all", "--command", "SaveWorld", "--yes"],
            &["destroy-wild-dinos", "--all", "--yes"],
            &["restore", "--all", "--file", "b.zip", "--yes"],
            &["stop", "--all", "--minutes", "0", "--yes"],
            &["restart", "--all", "--minutes", "0", "--yes"],
        ] {
            assert!(cli(words).is_err(), "{words:?}");
        }
    }

    #[test]
    fn cli_yes_confirms_with_the_exact_server_id() {
        let mut run = action(&["restart", "island", "--minutes", "0", "--yes"]);
        assert!(run.tool.risky(&run.args));
        assert!(run.args.get("confirm").is_none());
        confirm(&mut run.args, &run.options, "island").unwrap();
        assert_eq!(run.args["confirm"], "island");
        assert!(!action(&["stop", "island", "--minutes", "1"]).tool.risky(&json!({"minutes": 1})));
    }

    #[test]
    fn cli_exit_codes_cover_client_and_server_errors() {
        for (error, code) in [
            (ClientError::Internal("".into()), 1),
            (ClientError::Invalid("".into()), 2),
            (ClientError::NotRunning, 3),
            (ClientError::AccessOff, 3),
            (ClientError::Denied, 4),
            (ClientError::Timeout, 5),
            (ClientError::Busy, 6),
        ] {
            assert_eq!(client_exit(&error), code);
        }
        for (status, error, code) in [
            (200, "", 0),
            (202, "", 0),
            (400, "refused", 1),
            (403, "forbidden", 4),
            (403, "tools_disabled", 3),
            (404, "server_not_found", 4),
            (404, "unknown_route", 1),
            (504, "timeout", 5),
            (409, "busy", 6),
            (429, "rate_limited", 7),
        ] {
            assert_eq!(
                reply_exit(&PipeReply {
                    v: 1,
                    status,
                    body: json!({"error": error})
                }),
                code
            );
        }
        let wait = TOOLS.iter().find(|tool| tool.name == "wait_for_event").unwrap();
        let events = |body| PipeReply { v: 1, status: 200, body };
        assert!(no_event(wait, &events(json!({"cursor": "b.1", "events": [], "missed": false}))));
        assert!(!no_event(
            wait,
            &events(json!({"cursor": "b.2", "events": [{"seq": 2}], "missed": false}))
        ));
        assert!(!no_event(wait, &events(json!({"cursor": "b.2", "events": [], "missed": true}))));
        let read = TOOLS.iter().find(|tool| tool.name == "get_events").unwrap();
        assert!(!no_event(read, &events(json!({"cursor": "b.1", "events": [], "missed": false}))));
    }

    #[test]
    fn mcp_cancel_frees_the_worker_slot_at_once() {
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let wait = Arc::new(Mutex::new(wait));
        let workers: Vec<_> = (0..4)
            .map(|id| {
                let wait = wait.clone();
                Worker {
                    id: json!(id),
                    cancelled: Arc::new(AtomicBool::new(false)),
                    thread: thread::spawn(move || {
                        let _ = wait.lock().unwrap().recv();
                    }),
                }
            })
            .collect();
        cancel(&workers, &json!(2));
        assert_eq!(
            active(&workers).count(),
            3,
            "a fifth call can start while the cancelled one runs on"
        );
        assert!(workers[2].cancelled.load(Ordering::SeqCst), "the cancelled call sends nothing more");
        assert_eq!(workers.len(), 4, "its exchange still counts toward the live limit");
        cancel(&workers, &json!(9));
        assert_eq!(active(&workers).count(), 3);
        drop(release);
    }

    /// Standard input fed line by line by the test; dropping the sender is end of input.
    struct Feed(mpsc::Receiver<Vec<u8>>, Vec<u8>, usize);

    impl Read for Feed {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.2 == self.1.len() {
                match self.0.recv() {
                    Ok(bytes) => (self.1, self.2) = (bytes, 0),
                    Err(_) => return Ok(0),
                }
            }
            let count = buf.len().min(self.1.len() - self.2);
            buf[..count].copy_from_slice(&self.1[self.2..self.2 + count]);
            self.2 += count;
            Ok(count)
        }
    }

    /// Reports each entry, then blocks until the test drops the release sender.
    #[derive(Clone)]
    struct Gate(mpsc::Sender<()>, Arc<Mutex<mpsc::Receiver<()>>>);

    impl Gate {
        fn new() -> (Self, mpsc::Receiver<()>, mpsc::Sender<()>) {
            let (entered, entries) = mpsc::channel();
            let (release, released) = mpsc::channel();
            (Self(entered, Arc::new(Mutex::new(released))), entries, release)
        }

        fn block(&self) {
            let _ = self.0.send(());
            let _ = self.1.lock().unwrap().recv();
        }
    }

    impl Write for Gate {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.block();
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    const WAIT: Duration = Duration::from_secs(5);

    fn spawn_serve<T>(out: Output, transport: T) -> (mpsc::Sender<Vec<u8>>, mpsc::Receiver<io::Result<()>>)
    where
        T: Fn(mcp::PipeRequest) -> Result<PipeReply, ClientError> + Clone + Send + 'static,
    {
        spawn_serve_with(out, transport, Arc::new(|| {}))
    }

    fn spawn_serve_with<T>(out: Output, transport: T, stuck: Stuck) -> (mpsc::Sender<Vec<u8>>, mpsc::Receiver<io::Result<()>>)
    where
        T: Fn(mcp::PipeRequest) -> Result<PipeReply, ClientError> + Clone + Send + 'static,
    {
        let (lines, feed) = mpsc::channel();
        let (done, finished) = mpsc::channel();
        thread::spawn(move || {
            let _ = done.send(serve(
                io::BufReader::new(Feed(feed, Vec::new(), 0)),
                out,
                mcp::Session::default(),
                transport,
                stuck,
            ));
        });
        (lines, finished)
    }

    fn ping(id: u64) -> Vec<u8> {
        line(json!({"jsonrpc": "2.0", "id": id, "method": "ping"}))
    }

    /// A stdout stuck writing the reply to call 1, with `pings` more replies queued behind it.
    fn stuck_stdout(pings: usize) -> (mpsc::Sender<Vec<u8>>, mpsc::Receiver<io::Result<()>>, mpsc::Sender<()>) {
        let (stdout, written, unblock) = Gate::new();
        let (lines, finished) = spawn_serve(Arc::new(Mutex::new(stdout)), |_| answer(200, json!([])));
        lines.send(call(1)).unwrap();
        written.recv_timeout(WAIT).expect("the first reply is being written");
        for id in 0..pings {
            lines.send(ping(100 + id as u64)).unwrap();
        }
        (lines, finished, unblock)
    }

    #[test]
    fn mcp_exits_when_stdout_cant_take_a_reply() {
        // One ping more than the queue holds: its reply can't be dropped, so the loop gives up.
        let (lines, finished, unblock) = stuck_stdout(OUTPUT_QUEUE + 1);
        let ended = finished.recv_timeout(WAIT);
        drop(lines);
        drop(unblock);
        let error = ended
            .expect("the input loop stopped before end of input")
            .expect_err("a reply that can't be queued is a transport failure");
        assert!(error.to_string().contains("isn't being read"), "{error}");
    }

    #[test]
    fn mcp_ends_when_stdout_cant_take_a_calls_reply() {
        let (stdout, written, unblock) = Gate::new();
        let (stuck, noted) = mpsc::channel();
        let stuck = Mutex::new(stuck);
        let (lines, _finished) = spawn_serve_with(
            Arc::new(Mutex::new(stdout)),
            |_| answer(200, json!([])),
            Arc::new(move || {
                let _ = stuck.lock().unwrap().send(());
            }),
        );
        lines.send(call(1)).unwrap();
        written.recv_timeout(WAIT).expect("the first reply is being written");
        // The queue is full behind it when the second call replies.
        for id in 0..OUTPUT_QUEUE {
            lines.send(ping(100 + id as u64)).unwrap();
        }
        lines.send(call(2)).unwrap();
        let ended = noted.recv_timeout(WAIT);
        drop(lines);
        drop(unblock);
        ended.expect("a call's reply is never dropped or waited on, so the session ends");
    }

    #[test]
    fn mcp_writer_keeps_a_cancel_flag_until_the_reply_is_written() {
        let (stdout, written, unblock) = Gate::new();
        let (queue, ended) = writer(Arc::new(Mutex::new(stdout)));
        let cancelled = Arc::new(AtomicBool::new(false));
        queue.send(Some((json!({"id": 1}), Some(cancelled.clone())))).unwrap();
        written.recv_timeout(WAIT).expect("the reply is being written");
        let held = Arc::strong_count(&cancelled);
        drop(unblock);
        queue.send(None).unwrap();
        ended.recv_timeout(WAIT).unwrap().unwrap();
        assert_eq!(held, 2, "the input loop still finds the call (prune) while its reply is written");
        assert_eq!(Arc::strong_count(&cancelled), 1, "and lets it go once written");
    }

    #[test]
    fn mcp_end_of_input_doesnt_wait_on_a_stuck_stdout() {
        let (lines, finished, unblock) = stuck_stdout(OUTPUT_QUEUE);
        drop(lines);
        let ended = finished.recv_timeout(SHUTDOWN_GRACE + WAIT);
        drop(unblock);
        ended.expect("shutdown is bounded").unwrap();
    }

    #[test]
    fn mcp_keeps_a_cancel_flag_until_its_reply_is_written() {
        let cancelled = Arc::new(AtomicBool::new(false));
        // The clone a finished call's reply holds while it waits in the output queue.
        let queued = cancelled.clone();
        let thread = thread::spawn(|| {});
        while !thread.is_finished() {
            thread::yield_now();
        }
        let mut workers = vec![Worker {
            id: json!(2),
            cancelled,
            thread,
        }];
        prune(&mut workers);
        assert_eq!(active(&workers).count(), 0, "a finished call holds no slot");
        cancel(&workers, &json!(2));
        assert!(queued.load(Ordering::SeqCst), "the writer discards the reply");
        drop(queued);
        prune(&mut workers);
        assert!(workers.is_empty(), "dropped once its reply is gone");
    }

    fn line(message: Value) -> Vec<u8> {
        format!("{message}\n").into_bytes()
    }

    fn call(id: u64) -> Vec<u8> {
        line(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {
            "name": "list_servers", "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        }}))
    }

    fn cancel_note(id: u64) -> Vec<u8> {
        line(json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": id}}))
    }

    #[test]
    fn mcp_input_goes_on_while_stdout_is_stuck() {
        let (stdout, written, unblock) = Gate::new();
        let (pipe, exchanges, release) = Gate::new();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (lines, finished) = spawn_serve(Arc::new(Mutex::new(stdout)), move |_| {
            // The first call answers at once; the others wait in the pipe.
            if calls.fetch_add(1, Ordering::SeqCst) > 0 {
                pipe.block();
            }
            Ok(PipeReply {
                v: 1,
                status: 200,
                body: json!([]),
            })
        });
        lines.send(call(1)).unwrap();
        written
            .recv_timeout(WAIT)
            .expect("the reply is being written to a stdout nobody reads");
        // A ping answered by the input loop itself, then four calls that fill the active slots.
        lines.send(line(json!({"jsonrpc": "2.0", "id": 99, "method": "ping"}))).unwrap();
        for id in 2..=5 {
            lines.send(call(id)).unwrap();
            exchanges.recv_timeout(WAIT).expect("the input loop read on past the ping");
        }
        // Only a cancel seen by the input loop frees a slot for the sixth.
        lines.send(cancel_note(2)).unwrap();
        lines.send(call(6)).unwrap();
        let sixth = exchanges.recv_timeout(WAIT);
        drop(lines);
        drop(release);
        drop(unblock);
        sixth.expect("the cancel was handled while stdout was stuck");
        finished
            .recv_timeout(SHUTDOWN_GRACE + WAIT)
            .expect("the input loop reached end of input")
            .unwrap();
    }

    #[test]
    fn mcp_caps_live_exchanges_including_cancelled_ones() {
        let (pipe, exchanges, unblock) = Gate::new();
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let (lines, finished) = spawn_serve(buffer.clone(), move |_| {
            pipe.block();
            Err(ClientError::Timeout)
        });
        let entered = |count| {
            for _ in 0..count {
                exchanges.recv_timeout(WAIT).expect("a call reached the pipe");
            }
        };
        for id in 1..=4 {
            lines.send(call(id)).unwrap();
        }
        entered(4);
        for id in 1..=4 {
            lines.send(cancel_note(id)).unwrap();
        }
        for id in 5..=8 {
            lines.send(call(id)).unwrap();
        }
        entered(4);
        for id in 5..=8 {
            lines.send(cancel_note(id)).unwrap();
        }
        lines.send(call(9)).unwrap();
        drop(lines);
        let read_on = finished.recv_timeout(WAIT);
        let ninth = exchanges.recv_timeout(Duration::from_millis(200));
        let output = String::from_utf8(buffer.lock().unwrap().clone()).unwrap();
        drop(unblock);
        read_on.expect("the input loop reached end of input").unwrap();
        assert!(ninth.is_err(), "eight exchanges were still running");
        let replies: Vec<Value> = output.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(replies.len(), 1, "{output}");
        assert_eq!(replies[0]["id"], 9);
        assert_eq!(replies[0]["error"]["message"], "The MCP server is busy. Try again shortly.");
    }

    fn tool(name: &str) -> &'static Tool {
        TOOLS.iter().find(|tool| tool.name == name).unwrap()
    }

    fn answer(status: u16, body: Value) -> Result<PipeReply, ClientError> {
        Ok(PipeReply { v: 1, status, body })
    }

    fn body(request: &mcp::PipeRequest) -> Value {
        serde_json::to_value(request).unwrap()["body"].clone()
    }

    fn needs_confirm() -> Result<PipeReply, ClientError> {
        answer(
            428,
            json!({"error": "confirmation_required", "message": "Set confirm to the server id to request this action.", "id": "island"}),
        )
    }

    #[test]
    fn cli_confirms_a_hub_confirmation_request_with_the_canonical_id() {
        let mut sent = Vec::new();
        let yes = Options {
            yes: true,
            ..Options::default()
        };
        let code = run_one(
            tool("set_schedule"),
            json!({"id": "Island", "fields": {"wipeEnabled": true}}),
            &yes,
            &mut |request| {
                sent.push(body(&request));
                if sent.len() == 1 {
                    needs_confirm()
                } else {
                    answer(200, json!({"status": "saved", "id": "island"}))
                }
            },
        );
        assert_eq!(code, 0);
        assert_eq!(sent.len(), 2);
        assert!(sent[0].get("confirm").is_none());
        assert_eq!(sent[1]["confirm"], "island");
        assert_eq!(sent[1]["fields"], json!({"wipeEnabled": true}));
    }

    #[test]
    fn cli_all_never_confirms_and_refuses_a_zero_default_countdown() {
        let all = Options {
            all: true,
            yes: true,
            ..Options::default()
        };
        let servers = || answer(200, json!([{"id": "a"}, {"id": "b"}]));
        // Without --minutes the saved countdown is read once: zero is refused before any server is
        // touched, and any other value is sent to each server as asked for.
        for countdown in [0, 5] {
            for name in ["stop_server", "restart_server"] {
                let mut sent = Vec::new();
                let run_all = Run {
                    tool: tool(name),
                    args: json!({}),
                    options: Options { ..all },
                };
                let code = run(run_all, &mut |request| match request.path.as_str() {
                    "/api/v1/servers" => servers(),
                    "/api/v1/status" => answer(200, json!({"status": "ok", "restartCountdownMinutes": countdown})),
                    _ => {
                        sent.push(body(&request));
                        answer(202, json!({"status": "started"}))
                    }
                });
                if countdown == 0 {
                    assert_eq!((code, sent.len()), (2, 0), "{name}");
                } else {
                    assert_eq!((code, sent.len()), (0, 2), "{name}");
                    assert!(
                        sent.iter()
                            .all(|body| body["minutes"] == countdown && body.get("confirm").is_none()),
                        "{sent:?}"
                    );
                }
            }
        }
        let mut posts = 0;
        let schedule = Run {
            tool: tool("set_schedule"),
            args: json!({"fields": {"wipeEnabled": true}}),
            options: Options { ..all },
        };
        let code = run(schedule, &mut |request| {
            if request.path == "/api/v1/servers" {
                return servers();
            }
            assert!(body(&request).get("confirm").is_none());
            posts += 1;
            needs_confirm()
        });
        assert_eq!((code, posts), (1, 2), "each server reports its own refusal");
    }

    #[test]
    fn start_reports_access_off_once_the_hub_is_up() {
        let at = Instant::now();
        let mut held = None;
        let probe = |error| Err(error);
        assert!(started(probe(ClientError::NotRunning), &mut held, at).is_none());
        assert!(held.is_none());
        assert!(started(probe(ClientError::AccessOff), &mut held, at).is_none());
        assert!(started(probe(ClientError::AccessOff), &mut held, at + PIPE_GRACE / 2).is_none());
        assert!(matches!(
            started(probe(ClientError::AccessOff), &mut held, at + PIPE_GRACE),
            Some(Err(ClientError::AccessOff))
        ));
        assert!(PIPE_GRACE < Duration::from_secs(120));
        let disabled = PipeReply {
            v: 1,
            status: 403,
            body: json!({"error": "tools_disabled", "message": "AI and script access is off."}),
        };
        let mut fresh = None;
        assert!(matches!(started(Ok(disabled), &mut fresh, at), Some(Err(ClientError::AccessOff))));
        let hello = PipeReply {
            v: 1,
            status: 200,
            body: json!({}),
        };
        assert!(matches!(started(Ok(hello), &mut fresh, at), Some(Ok(()))));
    }

    #[test]
    fn cli_all_stays_under_the_hub_read_limit() {
        // The list call plus one read per server, against the hub's 10 GET per second (ipc::RateLimits).
        assert!(ALL_SPACING * 9 > Duration::from_secs(1));
        let limited = PipeReply {
            v: 1,
            status: 429,
            body: json!({"error": "rate_limited"}),
        };
        assert!(retry_all(&limited, true, 0) && retry_all(&limited, true, 4));
        assert!(!retry_all(&limited, true, 5), "bounded");
        assert!(!retry_all(&limited, false, 0), "single commands report exit 7");
        let refused = PipeReply {
            v: 1,
            status: 403,
            body: json!({"error": "watch_only"}),
        };
        assert!(!retry_all(&refused, true, 0));
    }

    #[test]
    fn cli_all_paces_changes_under_the_hub_change_limit() {
        let tool = |name| TOOLS.iter().find(|tool| tool.name == name).unwrap();
        let start = tool("start_server");
        // 20 changes a minute (ipc::RateLimits): spaced out only when there are more than 20.
        assert_eq!(all_spacing(start, 20), ALL_SPACING);
        assert!(all_spacing(start, 21) * 20 > Duration::from_secs(60));
        assert_eq!(all_spacing(tool("get_server"), 100), ALL_SPACING);
        // Five retries outlast each window.
        assert!(retry_wait(start) * 5 > Duration::from_secs(60));
        assert!(retry_wait(tool("get_server")) * 5 > Duration::from_secs(1));
    }

    #[test]
    fn profile_rename_and_edit_parse_and_send_host_api_requests() {
        let rename_words = [
            "profile",
            "rename",
            "srv-1",
            "--name",
            "The Island",
            "--base-revision",
            "rev-1",
            "--old-name",
            "Island",
            "--json",
        ]
        .map(str::to_owned);
        let Ok(Cli::ProfileRename(rename_opts, true)) = parse(&rename_words, "hubctl", true) else {
            panic!("expected ProfileRename");
        };
        assert_eq!(rename_opts.id, "srv-1");
        assert_eq!(rename_opts.name, "The Island");
        assert_eq!(rename_opts.base_revision.as_deref(), Some("rev-1"));
        assert_eq!(rename_opts.old_name.as_deref(), Some("Island"));

        let mut seen = Vec::new();
        let mut transport = |req: mcp::PipeRequest| {
            seen.push((req.method.to_owned(), req.path.clone(), req.body.clone()));
            let reply = match req.path.as_str() {
                CAPABILITIES => (
                    200,
                    json!({"hostId": "host-abc", "operations": {"profileRename": 1, "profileEdit": 1}}),
                ),
                "/api/host/1/profiles/srv-1/rename" => (
                    202,
                    json!({"hostId": "host-abc", "jobId": "job-1", "profile": {"id": "srv-1", "name": "The Island"}}),
                ),
                _ => panic!("unexpected path {}", req.path),
            };
            Ok(PipeReply {
                v: 1,
                status: reply.0,
                body: reply.1,
            })
        };
        let out = run_profile_rename(rename_opts, true, &mut transport).unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["jobId"], "job-1");
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1].0, "POST");
        assert_eq!(seen[1].1, "/api/host/1/profiles/srv-1/rename");
        assert_eq!(seen[1].2["hostId"], "host-abc");
        assert_eq!(seen[1].2["name"], "The Island");
        assert_eq!(seen[1].2["baseRevision"], "rev-1");
        assert_eq!(seen[1].2["oldName"], "Island");
        assert_eq!(seen[1].2["requestId"].as_str().unwrap().len(), 32);

        // Edit auto-fetches settings & revision when --base-revision/--base are omitted.
        let edit_words = ["profile", "edit", "srv-1", "--group", "identity_and_network", "--set", "port=7779"].map(str::to_owned);
        let Ok(Cli::ProfileEdit(edit_opts, false)) = parse(&edit_words, "hubctl", true) else {
            panic!("expected ProfileEdit");
        };
        let mut edit_seen = Vec::new();
        let mut edit_transport = |req: mcp::PipeRequest| {
            edit_seen.push((req.method.to_owned(), req.path.clone(), req.body.clone()));
            let reply = match req.path.as_str() {
                CAPABILITIES => (200, json!({"hostId": "host-abc", "operations": {"profileEdit": 1}})),
                "/api/host/1/profiles/srv-1?include=settings" => (
                    200,
                    json!({
                        "profile": {
                            "id": "srv-1",
                            "revisions": {"identity_and_network": "rev-auto"},
                            "settings": {"identity_and_network": {"port": 7777}}
                        }
                    }),
                ),
                "/api/host/1/profiles/srv-1/edit" => (202, json!({"hostId": "host-abc", "jobId": "job-2", "changedFields": ["port"]})),
                _ => panic!("unexpected path {}", req.path),
            };
            Ok(PipeReply {
                v: 1,
                status: reply.0,
                body: reply.1,
            })
        };
        let mut empty_in = io::Cursor::new(Vec::<u8>::new());
        let human = run_profile_edit(edit_opts, false, &mut edit_transport, &mut empty_in).unwrap();
        assert!(human.contains("srv-1") && human.contains("port") && human.contains("job-2"));
        assert_eq!(edit_seen.len(), 3);
        assert_eq!(edit_seen[2].2["revisions"]["identity_and_network"]["baseRevision"], "rev-auto");
        assert_eq!(edit_seen[2].2["revisions"]["identity_and_network"]["fields"]["port"]["base"], 7777);
        assert_eq!(edit_seen[2].2["revisions"]["identity_and_network"]["fields"]["port"]["value"], 7779);

        // --set-file reads a secret from a file (stripping one trailing newline) without putting it in argv.
        let secret_dir = std::env::temp_dir().join(format!("hubctl-set-file-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&secret_dir);
        let secret_file = secret_dir.join("rcon.txt");
        std::fs::write(&secret_file, "file-secret-val\r\n").unwrap();
        let set_file_arg = format!("rcon_password={}", secret_file.display());
        let pw_words = [
            "profile",
            "edit",
            "srv-1",
            "--group",
            "passwords",
            "--base-revision",
            "pw-rev",
            "--set-file",
            &set_file_arg,
        ]
        .map(str::to_owned);
        let Ok(Cli::ProfileEdit(pw_opts, false)) = parse(&pw_words, "hubctl", true) else {
            panic!("expected ProfileEdit with --set-file");
        };
        let mut pw_seen = Vec::new();
        let mut pw_transport = |req: mcp::PipeRequest| {
            pw_seen.push((req.method.to_owned(), req.path.clone(), req.body.clone()));
            let reply = match req.path.as_str() {
                CAPABILITIES => (200, json!({"hostId": "host-abc", "operations": {"profileEdit": 1}})),
                "/api/host/1/profiles/srv-1/edit" => (
                    202,
                    json!({"hostId": "host-abc", "jobId": "job-3", "changedFields": ["rcon_password"]}),
                ),
                _ => panic!("unexpected path {}", req.path),
            };
            Ok(PipeReply {
                v: 1,
                status: reply.0,
                body: reply.1,
            })
        };
        run_profile_edit(pw_opts, false, &mut pw_transport, &mut empty_in).unwrap();
        assert_eq!(pw_seen[1].2["revisions"]["passwords"]["baseRevision"], "pw-rev");
        assert_eq!(
            pw_seen[1].2["revisions"]["passwords"]["fields"]["rcon_password"]["value"],
            "file-secret-val"
        );
        let _ = std::fs::remove_dir_all(&secret_dir);

        // --revisions - reads the revisions JSON object from stdin.
        let stdin_words = ["profile", "edit", "srv-1", "--revisions", "-"].map(str::to_owned);
        let Ok(Cli::ProfileEdit(stdin_opts, false)) = parse(&stdin_words, "hubctl", true) else {
            panic!("expected ProfileEdit with --revisions -");
        };
        let mut stdin_seen = Vec::new();
        let mut stdin_transport = |req: mcp::PipeRequest| {
            stdin_seen.push((req.method.to_owned(), req.path.clone(), req.body.clone()));
            let reply = match req.path.as_str() {
                CAPABILITIES => (200, json!({"hostId": "host-abc", "operations": {"profileEdit": 1}})),
                "/api/host/1/profiles/srv-1/edit" => (
                    202,
                    json!({"hostId": "host-abc", "jobId": "job-4", "changedFields": ["rcon_password"]}),
                ),
                _ => panic!("unexpected path {}", req.path),
            };
            Ok(PipeReply {
                v: 1,
                status: reply.0,
                body: reply.1,
            })
        };
        let mut revs_in = io::Cursor::new(
            json!({"passwords": {"baseRevision": "pw-rev-2", "fields": {"rcon_password": {"value": "stdin-secret"}}}})
                .to_string()
                .into_bytes(),
        );
        run_profile_edit(stdin_opts, false, &mut stdin_transport, &mut revs_in).unwrap();
        assert_eq!(
            stdin_seen[1].2["revisions"]["passwords"]["fields"]["rcon_password"]["value"],
            "stdin-secret"
        );
    }

    #[test]
    fn host_cli_sends_kill_and_full_backup_over_host_api_and_falls_back_on_old_hubs() {
        let linux_parse = |words: &[&str]| {
            parse(
                &words.iter().map(|word| (*word).to_owned()).collect::<Vec<_>>(),
                "ark-server-hubctl",
                true,
            )
        };
        assert!(matches!(
            linux_parse(&["kill", "island", "--yes", "--confirm", "The Island"]),
            Ok(Cli::HostAction(HostAction::Kill { id, yes: true, confirm: Some(name) }, false, None)) if id == "island" && name == "The Island"
        ));
        assert!(matches!(
            linux_parse(&["backup", "island", "--json"]),
            Ok(Cli::HostAction(HostAction::Backup { id }, true, None)) if id == "island"
        ));
        assert!(matches!(linux_parse(&["backup", "create", "island"]), Ok(Cli::HostBackup(_))));
        assert!(matches!(linux_parse(&["backup", "island", "--wait"]), Ok(Cli::Run(_))));
        assert!(linux_parse(&["kill", "island", "--confirm"]).is_err());
        assert!(linux_parse(&["backup", "island", "--yes"]).is_err());

        let caps = json!({"hostId": "host-1", "operations": {"kill": 1, "backupCreate": 1}});
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let mut empty_in = io::Cursor::new(Vec::<u8>::new());
        let mut host_io = HostIo {
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdin: &mut empty_in,
            interactive: false,
        };
        let mut seen = Vec::new();
        let plan = json!({"hostId": "host-1", "plan": {"id": "plan-kill", "operation": "kill", "warnings": ["A force stop can lose unsaved game data"],
            "targets": {"profileId": "island", "name": "The Island", "state": "running", "playersOnline": 2}}});
        let kill =
            |confirm: Option<&str>, seen: &mut Vec<(String, Value)>, host_io: &mut HostIo<'_, Vec<u8>, Vec<u8>, io::Cursor<Vec<u8>>>| {
                execute_host_action(
                    &HostAction::Kill {
                        id: "island".into(),
                        yes: true,
                        confirm: confirm.map(str::to_owned),
                    },
                    &caps,
                    true,
                    &mut |request| {
                        seen.push((request.path.clone(), request.body.clone()));
                        if request.path.ends_with("/preview") {
                            answer(200, plan.clone())
                        } else {
                            answer(202, json!({"hostId": "host-1", "jobId": "job-kill"}))
                        }
                    },
                    host_io,
                )
            };
        // Without the server's name a script is refused after the preview and nothing is executed.
        assert!(matches!(kill(None, &mut seen, &mut host_io), Err(ClientError::Invalid(_))));
        assert_eq!(seen.len(), 1);
        seen.clear();
        kill(Some("The Island"), &mut seen, &mut host_io).unwrap();
        assert_eq!(
            seen[0],
            ("/api/host/1/profiles/island/kill/preview".into(), json!({"hostId": "host-1"}))
        );
        assert_eq!(seen[1].0, "/api/host/1/profiles/island/kill/execute");
        assert_eq!(seen[1].1["planId"], "plan-kill");
        assert_eq!(seen[1].1["hostId"], "host-1");
        assert_eq!(seen[1].1["requestId"].as_str().unwrap().len(), 32);
        assert!(String::from_utf8_lossy(host_io.stderr).contains("players online: 2"));

        seen.clear();
        execute_host_action(
            &HostAction::Backup { id: "island".into() },
            &caps,
            true,
            &mut |request| {
                seen.push((request.path.clone(), request.body.clone()));
                answer(202, json!({"hostId": "host-1", "jobId": "job-backup"}))
            },
            &mut host_io,
        )
        .unwrap();
        assert_eq!(seen[0].0, "/api/host/1/profiles/island/backups/create");
        assert_eq!(seen[0].1["kind"], "full");
        assert_eq!(seen[0].1["requestId"].as_str().unwrap().len(), 32);

        // A Hub without the host routes gets the same command on its own /api/v1 path.
        let kill = legacy_fallback_run(
            &HostAction::Kill {
                id: "island".into(),
                yes: true,
                confirm: None,
            },
            false,
            true,
        )
        .unwrap();
        assert_eq!(
            (kill.tool.name, &kill.args),
            ("kill_server", &json!({"id": "island", "confirm": "island"}))
        );
        assert!(kill.options.yes && kill.options.remote);
        let backup = legacy_fallback_run(&HostAction::Backup { id: "island".into() }, true, false).unwrap();
        assert_eq!((backup.tool.name, &backup.args), ("backup_server", &json!({"id": "island"})));
    }

    #[test]
    fn host_lifecycle_cli_parses_single_bulk_and_check_fix_commands() {
        let linux_parse = |words: &[&str]| {
            parse(
                &words.iter().map(|word| (*word).to_owned()).collect::<Vec<_>>(),
                "ark-server-hubctl",
                true,
            )
        };
        assert!(matches!(
            linux_parse(&["start", "island"]),
            Ok(Cli::HostAction(HostAction::Start { id }, false, None)) if id == "island"
        ));
        assert!(matches!(
            linux_parse(&["update", "island", "--validate", "--json"]),
            Ok(Cli::HostAction(HostAction::Update { id, validate: true, yes: false }, true, None)) if id == "island"
        ));
        assert!(matches!(
            linux_parse(&["bulk", "stop-all", "--cluster", "pve", "--minutes", "5", "--yes", "--confirm", "pve"]),
            Ok(Cli::HostAction(
                HostAction::Bulk {
                    op: BulkKind::Stop,
                    cluster: Some(cluster),
                    minutes: Some(5),
                    yes: true,
                    confirm: Some(confirm),
                    ..
                },
                false,
                None
            )) if cluster == "pve" && confirm == "pve"
        ));
        assert!(matches!(
            linux_parse(&["bulk", "restart-all", "--update", "--minutes", "2"]),
            Ok(Cli::HostAction(
                HostAction::Bulk {
                    op: BulkKind::Restart,
                    minutes: Some(2),
                    update: true,
                    ..
                },
                false,
                None
            ))
        ));
        assert!(matches!(
            linux_parse(&["bulk", "update-all", "--json"]),
            Ok(Cli::HostAction(HostAction::Bulk { op: BulkKind::Update, .. }, true, None))
        ));
        assert!(matches!(
            linux_parse(&["check", "fix", "island", "restart:island", "--minutes", "0", "--yes"]),
            Ok(Cli::HostAction(
                HostAction::CheckFix {
                    id,
                    check_id,
                    minutes: Some(0),
                    yes: true,
                    ..
                },
                false,
                None
            )) if id == "island" && check_id == "restart:island"
        ));
        assert!(linux_parse(&["bulk", "restart-all", "--no-one-first"]).is_err());
        assert!(linux_parse(&["bulk", "unknown"]).is_err());
        assert!(linux_parse(&["bulk", "stop-all", "--minutes", "121"]).is_err());
        assert!(linux_parse(&["check", "fix", "island"]).is_err());
    }

    #[test]
    fn host_lifecycle_cli_routes_start_update_bulk_and_check_fix_over_host_api() {
        let caps = json!({
            "hostId": "host-1",
            "operations": {
                "start": 1,
                "update": 1,
                "stop": 1,
                "restart": 1,
                "restartCountdownMinutes": 1,
                "bulkStopAll": 1,
                "bulkRestartAll": 1,
                "bulkUpdateAll": 1,
                "applyCheckFix": 1
            }
        });
        let mut seen = Vec::new();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut empty_in = io::Cursor::new(Vec::<u8>::new());

        // Start + update --validate send hostId + requestId over /api/host/1/.
        let mut host_io = HostIo {
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdin: &mut empty_in,
            interactive: false,
        };
        execute_host_action(
            &HostAction::Start { id: "island".into() },
            &caps,
            true,
            &mut |request| {
                seen.push((request.method, request.path.clone(), request.body.clone()));
                answer(202, json!({"hostId": "host-1", "jobId": "job-start", "result": "started"}))
            },
            &mut host_io,
        )
        .unwrap();
        assert_eq!(seen[0].0, "POST");
        assert_eq!(seen[0].1, "/api/host/1/profiles/island/start");
        assert_eq!(seen[0].2["hostId"], "host-1");
        assert_eq!(seen[0].2["requestId"].as_str().unwrap().len(), 32);

        seen.clear();
        host_io.stdout.clear();
        execute_host_action(
            &HostAction::Update {
                id: "island".into(),
                validate: true,
                yes: false,
            },
            &caps,
            true,
            &mut |request| {
                seen.push((request.method, request.path.clone(), request.body.clone()));
                answer(202, json!({"hostId": "host-1", "jobId": "job-upd", "result": "queued"}))
            },
            &mut host_io,
        )
        .unwrap();
        assert_eq!(seen[0].1, "/api/host/1/profiles/island/update");
        assert_eq!(seen[0].2["validate"], true);

        // Check fix handles HTTP 200 link and HTTP 202 applied job with encoded check id.
        seen.clear();
        host_io.stdout.clear();
        execute_host_action(
            &HostAction::CheckFix {
                id: "island".into(),
                check_id: "runtime".into(),
                minutes: None,
                reason: None,
                yes: false,
                confirm: None,
                confirm_group: false,
            },
            &caps,
            false,
            &mut |request| {
                seen.push((request.method, request.path.clone(), request.body.clone()));
                answer(200, json!({"hostId": "host-1", "link": "https://example.invalid/runtime"}))
            },
            &mut host_io,
        )
        .unwrap();
        assert_eq!(seen[0].1, "/api/host/1/profiles/island/checks/runtime/fix");
        assert_eq!(
            String::from_utf8(host_io.stdout.clone()).unwrap().trim(),
            "https://example.invalid/runtime"
        );

        // Bulk stop-all previews, displays plan, validates --yes + --confirm <server name>, then executes with planId.
        seen.clear();
        host_io.stdout.clear();
        host_io.stderr.clear();
        execute_host_action(
            &HostAction::Bulk {
                op: BulkKind::Stop,
                cluster: None,
                minutes: Some(3),
                reason: Some("maintenance".into()),
                update: false,
                one_first: true,
                yes: true,
                confirm: Some("The Island".into()),
            },
            &caps,
            false,
            &mut |request| {
                seen.push((request.method, request.path.clone(), request.body.clone()));
                if request.path.ends_with("/preview") {
                    answer(
                        200,
                        json!({
                            "hostId": "host-1",
                            "plan": {
                                "id": "plan-1",
                                "expiresAtMs": 601_000,
                                "warnings": ["1 player online"],
                                "targets": {
                                    "targets": [{"profileId": "island", "name": "The Island", "state": "running", "playersOnline": 1, "action": "stop"}],
                                    "skipped": []
                                }
                            }
                        }),
                    )
                } else {
                    answer(202, json!({"hostId": "host-1", "jobId": "job-bulk", "targets": ["island"]}))
                }
            },
            &mut host_io,
        )
        .unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].1, "/api/host/1/bulk/stop-all/preview");
        assert_eq!(seen[0].2["minutes"], 3);
        assert_eq!(seen[1].1, "/api/host/1/bulk/stop-all/execute");
        assert_eq!(seen[1].2["planId"], "plan-1");
        assert_eq!(seen[1].2["hostId"], "host-1");
        let output = String::from_utf8(stdout).unwrap();
        assert!(output.contains("Preview stop-all (plan plan-1"), "{output}");
        assert!(output.contains("The Island"), "{output}");
        assert!(output.contains("job job-bulk"), "{output}");
    }

    #[test]
    fn update_all_says_that_one_installation_goes_first_and_can_turn_it_off() {
        let caps = json!({"hostId": "host-1", "operations": {"bulkUpdateAll": 1}});
        for (flag, asked) in [(None, Value::Null), (Some("--no-one-first"), json!(false))] {
            let words: Vec<_> = ["bulk", "update-all", "--yes", "--confirm", "all"]
                .into_iter()
                .chain(flag)
                .map(str::to_owned)
                .collect();
            let Ok(Cli::HostAction(action, ..)) = parse(&words, "ark-server-hubctl", true) else {
                panic!("{words:?}")
            };
            let (mut stdout, mut stderr, mut stdin) = (Vec::new(), Vec::new(), io::Cursor::new(Vec::<u8>::new()));
            let mut host_io = HostIo {
                stdout: &mut stdout,
                stderr: &mut stderr,
                stdin: &mut stdin,
                interactive: false,
            };
            let target =
                |id: &str| json!({"profileId": id, "name": id, "state": "running", "playersOnline": 0, "action": "update_restart"});
            let mut previewed = Value::Null;
            execute_host_action(
                &action,
                &caps,
                false,
                &mut |request| {
                    if request.path.ends_with("/preview") {
                        previewed = request.body.clone();
                        let first = request.body["oneFirst"].as_bool().unwrap_or(true);
                        let targets = json!({"targets": [target("a"), target("b")], "skipped": [], "oneFirst": first});
                        answer(
                            200,
                            json!({"hostId": "host-1", "plan": {"id": "plan-1", "expiresAtMs": 1, "warnings": [], "targets": targets}}),
                        )
                    } else {
                        answer(202, json!({"hostId": "host-1", "jobId": "job", "targets": ["a", "b"]}))
                    }
                },
                &mut host_io,
            )
            .unwrap();
            assert_eq!(previewed["oneFirst"], asked);
            let said = String::from_utf8(stdout).unwrap();
            let line = if asked.is_null() {
                "Update one installation first: yes. The rest wait"
            } else {
                "Update one installation first: no"
            };
            assert!(said.contains(line), "{said}");
        }
    }

    #[test]
    fn host_lifecycle_cli_requires_minutes_when_peer_lacks_countdown_capability_and_enforces_bulk_confirm() {
        let no_countdown_caps = json!({
            "hostId": "host-1",
            "operations": {
                "stop": 1,
                "restart": 1,
                "bulkStopAll": 1,
                "bulkRestartAll": 1,
                "applyCheckFix": 1
            }
        });
        let mut empty_in = io::Cursor::new(Vec::<u8>::new());
        for action in [
            HostAction::Stop {
                id: "island".into(),
                minutes: None,
                reason: None,
                yes: true,
            },
            HostAction::Restart {
                id: "island".into(),
                minutes: None,
                reason: None,
                yes: true,
            },
            HostAction::Bulk {
                op: BulkKind::Stop,
                cluster: None,
                minutes: None,
                reason: None,
                update: false,
                one_first: true,
                yes: true,
                confirm: Some("all".into()),
            },
            HostAction::Bulk {
                op: BulkKind::Restart,
                cluster: None,
                minutes: None,
                reason: None,
                update: false,
                one_first: true,
                yes: true,
                confirm: Some("all".into()),
            },
        ] {
            let mut out = Vec::new();
            let mut err_buf = Vec::new();
            let mut host_io = HostIo {
                stdout: &mut out,
                stderr: &mut err_buf,
                stdin: &mut empty_in,
                interactive: false,
            };
            let err = execute_host_action(
                &action,
                &no_countdown_caps,
                false,
                &mut |_| panic!("must fail before calling the host"),
                &mut host_io,
            )
            .unwrap_err();
            assert_eq!(client_exit(&err), 2, "missing --minutes must exit 2 for {action:?}");
        }

        // Bulk execute is refused (exit 2) without --yes or without matching --confirm.
        let mut executed = false;
        let preview_reply = json!({
            "hostId": "host-1",
            "plan": {
                "id": "plan-2",
                "expiresAtMs": 601_000,
                "warnings": [],
                "targets": {
                    "targets": [{"profileId": "island", "name": "The Island", "state": "running", "playersOnline": 0, "action": "stop"}],
                    "skipped": []
                }
            }
        });
        for (yes, confirm) in [(false, None), (true, None), (true, Some("Wrong Name".into()))] {
            let mut out = Vec::new();
            let mut err_buf = Vec::new();
            let mut host_io = HostIo {
                stdout: &mut out,
                stderr: &mut err_buf,
                stdin: &mut empty_in,
                interactive: false,
            };
            let err = execute_host_action(
                &HostAction::Bulk {
                    op: BulkKind::Stop,
                    cluster: None,
                    minutes: Some(1),
                    reason: None,
                    update: false,
                    one_first: true,
                    yes,
                    confirm,
                },
                &no_countdown_caps,
                false,
                &mut |request| {
                    if request.path.ends_with("/execute") {
                        executed = true;
                    }
                    answer(200, preview_reply.clone())
                },
                &mut host_io,
            )
            .unwrap_err();
            assert_eq!(client_exit(&err), 2);
            assert!(!executed, "bulk execute must not run without explicit confirmation");
        }
    }

    #[test]
    fn host_mods_commands_parse_and_wire_host_id_and_request_id() {
        let parse_mods = |words: &[&str]| -> HostMods {
            let owned: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
            let Ok(Cli::HostMods(cmd)) = parse(&owned, "hubctl", true) else {
                panic!("Expected HostMods for {words:?}");
            };
            cmd
        };

        let mut seen = Vec::new();
        let mut transport = |request: mcp::PipeRequest| {
            let path = request.path.clone();
            let method = request.method.to_owned();
            let body = request.body.clone();
            seen.push((method, path.clone(), body));
            let reply = if path == CAPABILITIES {
                json!({"hostId": "host-abc"})
            } else {
                json!({"profileId": "srv-a", "jobId": "job-1", "mods": [101, 202]})
            };
            answer(200, reply)
        };

        let mut out = Vec::new();
        let mut err = Vec::new();
        run_host_mods(parse_mods(&["mods", "srv-a", "--json"]), &mut transport, &mut out, &mut err).unwrap();
        run_host_mods(
            parse_mods(&["mods", "add", "srv-a", "101", "202", "--base-revision", "rev0", "--force", "--json"]),
            &mut transport,
            &mut out,
            &mut err,
        )
        .unwrap();
        run_host_mods(
            parse_mods(&["mods", "remove", "srv-a", "--all", "--json"]),
            &mut transport,
            &mut out,
            &mut err,
        )
        .unwrap();
        run_host_mods(
            parse_mods(&["mods", "update", "srv-a", "--disable", "101", "--order", "202,101", "--json"]),
            &mut transport,
            &mut out,
            &mut err,
        )
        .unwrap();
        run_host_mods(
            parse_mods(&["mods", "import", "srv-a", "--file", "/srv/mods.json", "--replace", "--json"]),
            &mut transport,
            &mut out,
            &mut err,
        )
        .unwrap();

        assert_eq!(seen[0].0, "GET");
        assert_eq!(seen[0].1, "/api/host/1/profiles/srv-a/mods");

        assert_eq!(seen[2].0, "POST");
        assert_eq!(seen[2].1, "/api/host/1/profiles/srv-a/mods/add");
        assert_eq!(seen[2].2["hostId"], "host-abc");
        assert_eq!(seen[2].2["requestId"].as_str().unwrap().len(), 32);
        assert_eq!(seen[2].2["mods"], json!([101, 202]));
        assert_eq!(seen[2].2["baseRevision"], "rev0");
        assert_eq!(seen[2].2["force"], true);

        assert_eq!(seen[4].1, "/api/host/1/profiles/srv-a/mods/remove");
        assert_eq!(seen[4].2["all"], true);
        assert_ne!(seen[2].2["requestId"], seen[4].2["requestId"]);

        assert_eq!(seen[6].1, "/api/host/1/profiles/srv-a/mods/update");
        assert_eq!(seen[6].2["set"], json!({"id": 101, "disabled": true}));
        assert_eq!(seen[6].2["order"], json!([202, 101]));

        assert_eq!(seen[8].1, "/api/host/1/profiles/srv-a/mods/import");
        assert_eq!(seen[8].2["listFile"], "/srv/mods.json");
        assert_eq!(seen[8].2["replace"], true);
    }

    #[test]
    fn host_mods_destructive_commands_preview_and_require_yes_and_confirm() {
        let parse_mods = |words: &[&str]| -> HostMods {
            let owned: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
            let Ok(Cli::HostMods(cmd)) = parse(&owned, "hubctl", true) else {
                panic!("Expected HostMods for {words:?}");
            };
            cmd
        };

        for op in ["clean", "reset", "delete-cache"] {
            let preview_path = format!("/api/host/1/profiles/srv-a/mods/{op}/preview");
            let execute_path = format!("/api/host/1/profiles/srv-a/mods/{op}/execute");

            // Missing --yes, missing --confirm, and wrong --confirm must print preview and never call execute.
            for args in [
                vec!["mods", op, "srv-a"],
                vec!["mods", op, "srv-a", "--yes"],
                vec!["mods", op, "srv-a", "--yes", "--confirm", "wrong"],
            ] {
                let mut called_execute = false;
                let mut transport = |request: mcp::PipeRequest| {
                    if request.path == CAPABILITIES {
                        return answer(200, json!({"hostId": "host-abc"}));
                    }
                    if request.path == preview_path {
                        return answer(
                            200,
                            json!({
                                "plan": {
                                    "id": "plan-1",
                                    "operation": op,
                                    "targets": {"profileId": "srv-a", "name": "Island", "folderCount": 1, "sizeBytes": 128},
                                    "warnings": ["Destructive test warning"]
                                }
                            }),
                        );
                    }
                    if request.path == execute_path {
                        called_execute = true;
                    }
                    panic!("Unexpected path {}", request.path);
                };
                let mut out = Vec::new();
                let mut err = Vec::new();
                let failure = run_host_mods(parse_mods(&args), &mut transport, &mut out, &mut err).unwrap_err();
                assert_eq!(client_exit(&failure), 2);
                assert!(!called_execute, "execute must not run for {args:?}");
                let preview_text = String::from_utf8(err).unwrap();
                assert!(preview_text.contains("Preview plan"), "{preview_text}");
                assert!(preview_text.contains("Island"), "{preview_text}");
            }

            // Valid confirmation using either server ID ("srv-a") or server name ("Island") runs execute.
            for confirm_value in ["srv-a", "Island"] {
                let mut executed_body = None;
                let mut transport = |request: mcp::PipeRequest| {
                    if request.path == CAPABILITIES {
                        return answer(200, json!({"hostId": "host-abc"}));
                    }
                    if request.path == preview_path {
                        return answer(
                            200,
                            json!({
                                "plan": {
                                    "id": "plan-2",
                                    "operation": op,
                                    "targets": {"profileId": "srv-a", "name": "Island", "folderCount": 2, "sizeBytes": 512},
                                    "warnings": ["Will delete files"]
                                }
                            }),
                        );
                    }
                    if request.path == execute_path {
                        executed_body = Some(request.body.clone());
                        return answer(202, json!({"jobId": "job-9", "removedCount": 2}));
                    }
                    panic!("Unexpected path {}", request.path);
                };
                let mut out = Vec::new();
                let mut err = Vec::new();
                run_host_mods(
                    parse_mods(&["mods", op, "srv-a", "--yes", "--confirm", confirm_value, "--json"]),
                    &mut transport,
                    &mut out,
                    &mut err,
                )
                .unwrap();
                let sent = executed_body.expect("execute should have been called");
                assert_eq!(sent["hostId"], "host-abc");
                assert_eq!(sent["planId"], "plan-2");
                assert_eq!(sent["requestId"].as_str().unwrap().len(), 32);
                let stdout = String::from_utf8(out).unwrap();
                assert!(stdout.contains("job-9"), "{stdout}");
            }
        }
    }

    fn linux_cli(words: &[&str]) -> Result<Cli, String> {
        parse(&words.iter().map(|word| (*word).to_owned()).collect::<Vec<_>>(), "hubctl", true)
    }

    #[test]
    fn host_backup_cli_parses_all_backup_restore_undo_wipe_search_and_prune_commands() {
        assert!(matches!(
            linux_cli(&["backup","download","alpha","--file","archive.zip","--output","new.zip"]),
            Ok(Cli::HostBackup(cmd)) if cmd.profile_id == "alpha" && matches!(&cmd.action,
                HostBackupAction::Download{file,output} if file == "archive.zip" && output == "new.zip")
        ));
        assert!(linux_cli(&["backup", "download", "alpha", "--file", "archive.zip"]).is_err());
        assert!(linux_cli(&["backup", "download", "alpha", "--output", "new.zip"]).is_err());
        assert!(matches!(
            linux_cli(&["backups", "alpha", "--json"]),
            Ok(Cli::HostBackup(cmd)) if cmd.profile_id == "alpha" && cmd.json && matches!(cmd.action, HostBackupAction::List)
        ));
        assert!(matches!(
            linux_cli(&["backup", "create", "alpha", "--kind", "manual"]),
            Ok(Cli::HostBackup(cmd)) if cmd.profile_id == "alpha" && matches!(&cmd.action, HostBackupAction::Create { kind } if kind == "manual")
        ));
        assert!(matches!(
            linux_cli(&["backup", "search", "alpha", "--query", "rex", "--limit", "10"]),
            Ok(Cli::HostBackup(cmd)) if matches!(&cmd.action, HostBackupAction::Search { query, limit: Some(10) } if query == "rex")
        ));
        assert!(matches!(
            linux_cli(&[
                "restore",
                "alpha",
                "--file",
                "TheIsland_WP_01.01.2026_12.00.00.zip",
                "--scope",
                "one",
                "--target",
                "0002abc.arkprofile",
                "--allow-other-owner",
                "--yes",
                "--confirm",
                "Island Prime",
            ]),
            Ok(Cli::HostBackup(cmd))
                if cmd.yes
                    && cmd.confirm.as_deref() == Some("Island Prime")
                    && matches!(
                        &cmd.action,
                        HostBackupAction::Restore {
                            file,
                            scope,
                            target: Some(target),
                            allow_other_owner: true,
                        } if file == "TheIsland_WP_01.01.2026_12.00.00.zip" && scope == "one" && target == "0002abc.arkprofile"
                    )
        ));
        assert!(matches!(
            linux_cli(&["undo-restore", "alpha", "--yes", "--confirm", "alpha"]),
            Ok(Cli::HostBackup(cmd)) if cmd.yes && matches!(cmd.action, HostBackupAction::UndoRestore)
        ));
        assert!(matches!(
            linux_cli(&["wipe", "alpha", "--yes", "--confirm", "Island Prime"]),
            Ok(Cli::HostBackup(cmd)) if cmd.yes && matches!(cmd.action, HostBackupAction::Wipe)
        ));
        assert!(matches!(
            linux_cli(&["backup", "prune", "alpha", "--yes", "--confirm", "alpha"]),
            Ok(Cli::HostBackup(cmd)) if cmd.yes && matches!(cmd.action, HostBackupAction::Prune)
        ));
        assert!(matches!(
            linux_cli(&["backup", "keep-world", "alpha", "--yes", "--confirm", "alpha"]),
            Ok(Cli::HostBackup(cmd)) if cmd.yes && matches!(cmd.action, HostBackupAction::KeepWorld)
        ));
        assert!(matches!(
            linux_cli(&["backup", "cancel", "alpha"]),
            Ok(Cli::HostBackup(cmd)) if cmd.profile_id == "alpha" && matches!(cmd.action, HostBackupAction::Cancel)
        ));
        // The `backup <id>` alias is a full backup through the host API, with the /api/v1 call for older Hubs.
        assert!(matches!(linux_cli(&["backup", "alpha"]), Ok(Cli::HostAction(HostAction::Backup { id }, false, None)) if id == "alpha"));
        // Rejects invalid arguments.
        for bad in [
            &["backup", "create", "alpha", "--kind", "hourly"][..],
            &["backup", "search", "alpha"][..],
            &["restore", "alpha", "--file", "a.zip", "--scope", "one"][..],
            &["restore", "alpha", "--file", "a.zip", "--target", "x"][..],
            &["wipe", "--all", "--yes"][..],
            &["backup", "prune", "--all", "--yes"][..],
            &["backup", "keep-world", "--all", "--yes"][..],
            &["backup", "cancel"][..],
            &["backup", "cancel", "alpha", "--yes"][..],
        ] {
            assert!(linux_cli(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn host_backup_cli_download_pins_the_listing_and_saves_only_the_selected_bytes() {
        let dest = std::env::temp_dir().join(format!("hubctl-backup-{}.zip", std::process::id()));
        let Ok(Cli::HostBackup(cmd)) = linux_cli(&[
            "backup",
            "download",
            "alpha",
            "--file",
            "file.zip",
            "--output",
            dest.to_str().unwrap(),
        ]) else {
            panic!("expected backup download");
        };
        let ticket = format!("123.{}", "a".repeat(64));
        let mut out = Vec::new();
        run_host_backup(cmd, &mut |req| match req.path.as_str() {
            CAPABILITIES => answer(200, json!({"hostId":"hub","operations":{"backups":1,"backupDownload":1}})),
            "/api/host/1/profiles/alpha/backups" => answer(200, json!({"hostId":"hub","profileId":"alpha","backupGrants":{"download":true},
                "backups":[{"fileName":"file.zip","sizeBytes":3,"owner":"this_server","ownerEndpoint":"alpha","incomplete":false,"verified":true,"downloadTicket":ticket}]})),
            "/api/host/1/profiles/alpha/backups/download" => {
                assert_eq!(req.body, json!({"hostId":"hub","fileName":"file.zip","offset":0,"ticket":ticket}));
                answer(200, json!({"hostId":"hub","profileId":"alpha","fileName":"file.zip","sizeBytes":3,"offset":0,
                    "ticketDigest":sha256_hex(&serde_json::to_vec(&ticket).unwrap()),"nextTicket":null,"data":"616263","sha256":sha256_hex(b"abc")}))
            }
            path => panic!("unexpected path {path}"),
        }, &mut io::empty(), false, &mut out, &mut Vec::new()).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"abc");
        std::fs::remove_file(&dest).unwrap();
        assert!(!String::from_utf8(out).unwrap().contains(&ticket));
    }

    #[test]
    fn a_backup_search_never_calls_a_folder_it_could_not_read_empty() {
        let search = |reply: &Value, json: bool| {
            let mut words = vec!["backup", "search", "alpha", "--query", "rex"];
            words.extend(json.then_some("--json"));
            let Ok(Cli::HostBackup(cmd)) = linux_cli(&words) else {
                panic!("expected HostBackup");
            };
            let (mut out, mut told) = (Vec::new(), Vec::new());
            let mut transport = |req: mcp::PipeRequest| match req.path.as_str() {
                CAPABILITIES => answer(200, json!({"hostId": "hub", "operations": {"backupPlayerSearch": 1}})),
                "/api/host/1/profiles/alpha/backups/player-search" => answer(200, reply.clone()),
                path => panic!("unexpected path {path}"),
            };
            run_host_backup(cmd, &mut transport, &mut io::empty(), false, &mut out, &mut told).unwrap();
            [out, told].map(|text| String::from_utf8(text).unwrap())
        };
        let hit = json!([{"backupFileName": "a.zip", "utc": "", "file": "1.arkprofile", "who": "Rex", "sizeBytes": 1}]);
        let closed = "The backup folder on the server PC can't be opened, so no backup was searched. Connect its drive or network share there, then search again.\n";
        let partly = "Part of the backup folder on the server PC couldn't be read, so some backups weren't searched. Check its drive or network share there, then search again.\n";
        let unsure = "No backup that could be read has anyone by that name or ID. Names only work for players the Hub has seen join, so try the ID.\n";
        let found = "a.zip    Rex  1.arkprofile  (1 bytes)\n";
        for (reply, out, told) in [
            (json!({"results": []}), "No matching players or tribes found\n", ""),
            (json!({"results": hit}), found, ""),
            (
                json!({"results": [], "unreadableArchives": 2}),
                "No matching players or tribes found\n",
                "2 backups couldn't be read.\n",
            ),
            (
                json!({"results": [], "folder": "whole"}),
                "No backup has anyone by that name or ID. Names only work for players the Hub has seen join, so try the ID.\n",
                "",
            ),
            (json!({"results": [], "folder": "none"}), "This server has no backups yet.\n", ""),
            (json!({"results": [], "folder": "closed"}), "", closed),
            (json!({"results": [], "folder": "partly"}), unsure, partly),
            (json!({"results": hit, "folder": "partly"}), found, partly),
            (
                json!({"results": [], "folder": "whole", "unreadableArchives": 1}),
                unsure,
                "1 backup couldn't be read.\n",
            ),
        ] {
            assert_eq!(search(&reply, false), [out, told], "{reply}");
            let [printed, _] = search(&reply, true);
            assert_eq!(serde_json::from_str::<Value>(&printed).unwrap(), reply);
        }
    }

    #[test]
    fn host_backup_cli_sends_host_id_request_id_and_enforces_destructive_plan_confirmation() {
        let caps = json!({
            "hostId": "host-abc",
            "operations": {
                "backups": 1,
                "backupCreate": 1,
                "backupPlayerSearch": 1,
                "backupRestore": 1,
                "backupUndoRestore": 1,
                "wipe": 1,
                "backupPrune": 1,
                "backupCancel": 1,
                "backupKeepWorld": 1,
            }
        });
        let make_plan = |op: &str| {
            json!({
                "plan": {
                    "id": "plan-99",
                    "operation": op,
                    "targets": {
                        "profileId": "alpha",
                        "name": "Island Prime",
                        "state": "stopped",
                        "playersOnline": 0,
                        "sizeBytes": 4096,
                    },
                    "warnings": ["Destructive preview warning"],
                }
            })
        };

        // 1. Destructive restore without --yes prints preview and refuses without calling /execute.
        let mut seen = Vec::new();
        let Ok(Cli::HostBackup(cmd)) = linux_cli(&["restore", "alpha", "--file", "b.zip"]) else {
            panic!("expected HostBackup");
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let err = run_host_backup(
            cmd,
            &mut |req| {
                seen.push((req.method.to_owned(), req.path.clone(), req.body.clone()));
                match req.path.as_str() {
                    CAPABILITIES => answer(200, caps.clone()),
                    "/api/host/1/profiles/alpha/backups/restore/preview" => answer(200, make_plan("backup_restore")),
                    other => panic!("unexpected path {other}"),
                }
            },
            &mut io::Cursor::new(Vec::<u8>::new()),
            false,
            &mut stdout,
            &mut stderr,
        )
        .unwrap_err();
        assert_eq!(client_exit(&err), 2);
        let preview_text = String::from_utf8(stderr).unwrap();
        assert!(preview_text.contains("Preview plan plan-99"), "{preview_text}");
        assert!(preview_text.contains("Island Prime"), "{preview_text}");
        assert_eq!(seen.len(), 2, "must not call /execute without --yes");

        // 2. Destructive wipe with --yes and mismatched --confirm refuses without calling /execute.
        let Ok(Cli::HostBackup(cmd)) = linux_cli(&["wipe", "alpha", "--yes", "--confirm", "wrong-server"]) else {
            panic!("expected HostBackup");
        };
        let mut calls = 0;
        let err = run_host_backup(
            cmd,
            &mut |req| {
                calls += 1;
                match req.path.as_str() {
                    CAPABILITIES => answer(200, caps.clone()),
                    "/api/host/1/profiles/alpha/wipe/preview" => answer(200, make_plan("wipe")),
                    other => panic!("unexpected path {other}"),
                }
            },
            &mut io::Cursor::new(Vec::<u8>::new()),
            false,
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .unwrap_err();
        assert_eq!(client_exit(&err), 2);
        assert_eq!(calls, 2);

        // 3. Destructive wipe with --yes and matching server NAME executes with hostId + 32-hex requestId + planId!
        let Ok(Cli::HostBackup(cmd)) = linux_cli(&["wipe", "alpha", "--yes", "--confirm", "Island Prime", "--json"]) else {
            panic!("expected HostBackup");
        };
        let mut sent = Vec::new();
        let mut stdout = Vec::new();
        run_host_backup(
            cmd,
            &mut |req| {
                sent.push((req.method.to_owned(), req.path.clone(), req.body.clone()));
                match req.path.as_str() {
                    CAPABILITIES => answer(200, caps.clone()),
                    "/api/host/1/profiles/alpha/wipe/preview" => answer(200, make_plan("wipe")),
                    "/api/host/1/profiles/alpha/wipe/execute" => answer(202, json!({"hostId": "host-abc", "jobId": "job-42"})),
                    "/api/host/1/jobs/job-42" => answer(200, json!({"job": {"id": "job-42", "state": "succeeded"}})),
                    other => panic!("unexpected path {other}"),
                }
            },
            &mut io::Cursor::new(Vec::<u8>::new()),
            false,
            &mut stdout,
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(sent.len(), 4, "and the job is read once");
        assert_eq!(sent[2].1, "/api/host/1/profiles/alpha/wipe/execute");
        assert_eq!(sent[2].2["hostId"], "host-abc");
        assert_eq!(sent[2].2["planId"], "plan-99");
        let req_id = sent[2].2["requestId"].as_str().unwrap();
        assert_eq!(req_id.len(), 32);
        assert!(req_id.bytes().all(|b| b.is_ascii_hexdigit()));
        let printed: Value = serde_json::from_slice(&stdout).unwrap();
        assert_eq!(printed["jobId"], "job-42");

        // 4. backup create sends hostId + requestId + kind over /api/host/1/
        let Ok(Cli::HostBackup(cmd)) = linux_cli(&["backup", "create", "alpha", "--kind", "full"]) else {
            panic!("expected HostBackup");
        };
        let mut create_req = None;
        run_host_backup(
            cmd,
            &mut |req| match req.path.as_str() {
                CAPABILITIES => answer(200, caps.clone()),
                "/api/host/1/profiles/alpha/backups/create" => {
                    create_req = Some(req.body.clone());
                    answer(202, json!({"hostId": "host-abc", "jobId": "job-b1", "kind": "full"}))
                }
                other => panic!("unexpected path {other}"),
            },
            &mut io::Cursor::new(Vec::<u8>::new()),
            false,
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .unwrap();
        let create_req = create_req.unwrap();
        assert_eq!(create_req["hostId"], "host-abc");
        assert_eq!(create_req["kind"], "full");
        assert_eq!(create_req["requestId"].as_str().unwrap().len(), 32);

        // 5. backup cancel is one request; keep-world asks first, as whatever lets backups go does.
        let run = |words: &[&str]| {
            let Ok(Cli::HostBackup(cmd)) = linux_cli(words) else {
                panic!("expected HostBackup");
            };
            let mut paths = Vec::new();
            let mut stdout = Vec::new();
            let result = run_host_backup(
                cmd,
                &mut |req| match req.path.as_str() {
                    CAPABILITIES => answer(200, caps.clone()),
                    path => {
                        assert_eq!(req.body["hostId"], "host-abc");
                        paths.push(path.trim_start_matches("/api/host/1/profiles/alpha/backups/").to_owned());
                        if path.ends_with("/preview") {
                            answer(200, make_plan("backup_keep_world"))
                        } else {
                            assert_eq!(req.body["requestId"].as_str().unwrap().len(), 32);
                            answer(202, json!({"hostId": "host-abc", "jobId": "job-c1"}))
                        }
                    }
                },
                &mut io::Cursor::new(Vec::<u8>::new()),
                false,
                &mut stdout,
                &mut Vec::new(),
            );
            (result.is_ok(), paths, String::from_utf8(stdout).unwrap())
        };
        assert_eq!(
            run(&["backup", "cancel", "alpha"]),
            (true, vec!["cancel".to_owned()], "Backup cancelled\n".to_owned())
        );
        let (done, paths, _) = run(&["backup", "keep-world", "alpha"]);
        assert!(!done && paths == ["keep-world/preview"], "{paths:?}");
        let (done, paths, _) = run(&["backup", "keep-world", "alpha", "--yes", "--confirm", "alpha"]);
        assert!(done && paths == ["keep-world/preview", "keep-world/execute"], "{paths:?}");
    }

    const PLAYER: &str = "000a11b2c3d4e5f60718293a4b5c6d7e";

    fn host_players(cli: Result<Cli, String>) -> HostPlayers {
        match cli {
            Ok(Cli::HostPlayers(cmd)) => cmd,
            Ok(_) => panic!("expected a host players command"),
            Err(error) => panic!("expected a host players command: {error}"),
        }
    }

    #[test]
    fn host_players_cli_routes_v1_commands_over_the_host_api_on_linux_and_remote_only() {
        let whitelist_add = format!("[\"{PLAYER}\"]");
        let kick = host_players(linux_cli(&["kick", "alpha", "--player", PLAYER, "--json"]));
        assert_eq!(kick.profile_id, "alpha");
        assert!(kick.json && kick.remote.is_none());
        assert_eq!(kick.action, PlayersAction::Kick { player: PLAYER.into() });
        assert_eq!(kick.legacy.as_ref().map(|run| run.tool.name), Some("kick_player"));

        let remote = host_players(cli(&["--host", "https://host:443", "players", "alpha"]));
        assert_eq!(remote.action, PlayersAction::List);
        assert_eq!(
            remote.remote.as_ref().map(|remote| remote.address.as_str()),
            Some("https://host:443")
        );
        assert!(remote.legacy.is_some(), "an older remote Hub is served over /api/v1");

        for (words, action) in [
            (
                vec!["ban", "alpha", "--player", PLAYER],
                PlayersAction::Ban { player: PLAYER.into() },
            ),
            (
                vec!["unban", "alpha", "--player", PLAYER],
                PlayersAction::Unban { player: PLAYER.into() },
            ),
            (
                vec!["chat", "alpha", "--text", "hello"],
                PlayersAction::Message {
                    kind: "chat",
                    text: "hello".into(),
                    player: None,
                },
            ),
            (
                vec!["broadcast", "alpha", "--text", "restart soon"],
                PlayersAction::Message {
                    kind: "broadcast",
                    text: "restart soon".into(),
                    player: None,
                },
            ),
            (vec!["whitelist", "alpha"], PlayersAction::Whitelist),
            (
                vec!["whitelist", "edit", "alpha", "--add", whitelist_add.as_str()],
                PlayersAction::WhitelistEdit {
                    add: vec![PLAYER.into()],
                    remove: vec![],
                },
            ),
            (vec!["bans", "alpha"], PlayersAction::Bans),
            (
                vec!["save", "alpha"],
                PlayersAction::Rcon {
                    command: "SaveWorld".into(),
                },
            ),
            (
                vec!["saveworld", "alpha"],
                PlayersAction::Rcon {
                    command: "SaveWorld".into(),
                },
            ),
            (
                vec!["log", "alpha", "-n", "20"],
                PlayersAction::Logs {
                    query: "maxLines=20".into(),
                },
            ),
        ] {
            assert_eq!(host_players(linux_cli(&words)).action, action, "{words:?}");
        }
        let rcon = host_players(linux_cli(&["rcon", "alpha", "--command", "DestroyWildDinos", "--yes"]));
        assert!(rcon.yes && rcon.action.risky());
        assert!(!PlayersAction::Rcon {
            command: " saveworld ".into()
        }
        .risky());

        // Windows keeps /api/v1 over its pipe, and --all stays on /api/v1 everywhere.
        assert!(matches!(cli(&["kick", "alpha", "--player", PLAYER]), Ok(Cli::Run(run)) if run.tool.name == "kick_player"));
        assert!(matches!(linux_cli(&["players", "--all"]), Ok(Cli::Run(run)) if run.options.all));
        assert!(matches!(cli(&["help", "rcon"]), Ok(Cli::Help(Some(tool))) if tool.name == "send_rcon"));
    }

    #[test]
    fn host_players_cli_parses_host_only_message_logs_admins_and_bans_commands() {
        let whisper = host_players(linux_cli(&["message", "alpha", "--player", PLAYER, "--text", "psst"]));
        assert_eq!(
            whisper.action,
            PlayersAction::Message {
                kind: "whisper",
                text: "psst".into(),
                player: Some(PLAYER.into()),
            }
        );
        assert!(whisper.legacy.is_none());
        let server = host_players(cli(&[
            "--host",
            "https://host:443",
            "message",
            "alpha",
            "--kind",
            "server",
            "--text",
            "hi",
        ]));
        assert!(matches!(server.action, PlayersAction::Message { kind: "server", .. }));

        let logs = host_players(linux_cli(&[
            "logs",
            "alpha",
            "--log",
            "ShooterGame.log",
            "--cursor",
            "10",
            "--file-id",
            "abc",
            "--search",
            "a b&c",
        ]));
        assert_eq!(
            logs.action,
            PlayersAction::Logs {
                query: "log=ShooterGame.log&cursor=10&fileId=abc&search=a%20b%26c".into()
            }
        );
        assert_eq!(
            host_players(linux_cli(&["logs", "alpha"])).action,
            PlayersAction::Logs { query: String::new() }
        );

        assert_eq!(host_players(linux_cli(&["admins", "alpha"])).action, PlayersAction::Admins);
        let admins = host_players(linux_cli(&[
            "admins",
            "edit",
            "alpha",
            "--add",
            format!("{PLAYER}, {PLAYER}").as_str(),
            "--manage",
            "true",
            "--base-revision",
            "rev-1",
        ]));
        assert_eq!(
            admins.action,
            PlayersAction::AdminsEdit(json!({"add": [PLAYER, PLAYER], "manageAdmins": true, "baseRevision": "rev-1"}))
        );
        assert_eq!(
            host_players(linux_cli(&["admins", "edit", "alpha", "--set", "[]"])).action,
            PlayersAction::AdminsEdit(json!({"set": []}))
        );
        assert_eq!(
            host_players(linux_cli(&["bans", "edit", "alpha", "--remove", PLAYER])).action,
            PlayersAction::BansEdit {
                add: vec![],
                remove: vec![PLAYER.into()],
            }
        );

        for (words, message) in [
            (vec!["message", "alpha"], "Missing value for --text"),
            (
                vec!["message", "alpha", "--text", "x", "--kind", "whisper"],
                "A whisper needs --player",
            ),
            (
                vec!["message", "alpha", "--text", "x", "--kind", "chat", "--player", PLAYER],
                "A whisper needs --player",
            ),
            (vec!["message", "alpha", "--text", "x", "--kind", "shout"], "--kind must be"),
            (vec!["logs", "alpha", "--cursor", "-1"], "--cursor must be a whole number"),
            (vec!["logs", "alpha", "--max-lines", "many"], "--max-lines must be a whole number"),
            (
                vec!["admins", "edit", "alpha", "--base-revision", "r"],
                "Supply --add, --remove, --set or --manage",
            ),
            (vec!["bans", "edit", "alpha"], "Supply --add or --remove"),
            (vec!["bans", "edit", "alpha", "--add", "a,,b"], "--add: expected player ids"),
            (vec!["saveworld"], "Missing server id"),
            (vec!["saveworld", "alpha", "--all"], "--all is not available"),
            (vec!["admins", "alpha", "--add", PLAYER], "Unknown option --add"),
        ] {
            let Err(error) = linux_cli(&words) else {
                panic!("{words:?} should be refused");
            };
            assert!(error.contains(message), "{words:?}: {error}");
        }
        // Without Linux or --host these host-only commands do not exist.
        assert!(cli(&["saveworld", "alpha"]).is_err());
    }

    #[test]
    fn host_players_cli_sends_host_id_and_request_id_and_reports_unverified_commands() {
        let caps = json!({
            "hostId": "host-abc",
            "operations": {"players": 1, "playerKick": 1, "playerMessage": 1, "rcon": 1, "logs": 1, "adminsEdit": 1},
        });
        let run_cmd = |words: &[&str], reply: Value| {
            let cmd = host_players(linux_cli(words));
            let mut seen = Vec::new();
            let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
            let result = run_host_players(
                cmd,
                &caps,
                &mut |request: mcp::PipeRequest| {
                    seen.push((request.method, request.path.clone(), request.body.clone()));
                    answer(202, reply.clone())
                },
                (&mut io::Cursor::new(Vec::<u8>::new()), false),
                &mut stdout,
                &mut stderr,
            );
            (result, seen, String::from_utf8(stdout).unwrap(), String::from_utf8(stderr).unwrap())
        };

        let (code, seen, stdout, _) = run_cmd(
            &["kick", "alpha", "--player", PLAYER],
            json!({"jobId": "job-1", "jobState": "succeeded"}),
        );
        assert_eq!(code.unwrap(), 0);
        let [(method, path, body)] = seen.as_slice() else {
            panic!("expected one request: {seen:?}");
        };
        assert_eq!((*method, path.as_str()), ("POST", "/api/host/1/profiles/alpha/players/kick"));
        assert_eq!(body["hostId"], "host-abc");
        assert_eq!(body["playerId"], PLAYER);
        assert_eq!(body["requestId"].as_str().unwrap().len(), 32);
        assert_eq!(stdout, "playerKick succeeded (job job-1)\n");

        // A command that was sent but not verified exits 1, with the host's warning, and is never resent.
        let (code, seen, stdout, stderr) = run_cmd(
            &["saveworld", "alpha", "--json"],
            json!({"jobId": "job-2", "jobState": "unknown", "warning": "The command was sent, but its execution could not be verified"}),
        );
        assert_eq!(code.unwrap(), 1);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].2["command"], "SaveWorld");
        assert_eq!(serde_json::from_str::<Value>(stdout.trim()).unwrap()["jobState"], "unknown");
        assert!(stderr.is_empty(), "--json prints only the body: {stderr}");

        // Risky console commands need --yes in a script and send nothing without it.
        let (code, seen, _, _) = run_cmd(&["rcon", "alpha", "--command", "DestroyWildDinos"], json!({}));
        assert_eq!(client_exit(&code.unwrap_err()), 2);
        assert!(seen.is_empty());

        let (code, seen, stdout, stderr) = run_cmd(
            &["logs", "alpha", "--max-lines", "2"],
            json!({"lines": ["one", "two"], "hasMore": true, "nextCursor": 8, "fileId": "f1"}),
        );
        assert_eq!(code.unwrap(), 0);
        assert_eq!(
            (seen[0].0, seen[0].1.as_str()),
            ("GET", "/api/host/1/profiles/alpha/logs?maxLines=2")
        );
        assert_eq!(stdout, "one\ntwo\n");
        assert!(stderr.contains("--cursor 8 --file-id f1"), "{stderr}");

        let (code, seen, stdout, stderr) = run_cmd(
            &["players", "alpha"],
            json!({"players": [{"id": PLAYER, "name": "Rex"}], "partial": true}),
        );
        assert_eq!(code.unwrap(), 0);
        assert_eq!(seen[0].1, "/api/host/1/profiles/alpha/players");
        assert_eq!(stdout, format!("{PLAYER}  Rex\n"));
        assert!(stderr.contains("may be missing players"), "{stderr}");

        // An admin list edit without --base-revision begins from the host's current revision.
        let (code, seen, _, _) = run_cmd(
            &["admins", "edit", "alpha", "--add", PLAYER],
            json!({"revision": "rev-now", "admins": [PLAYER], "manageAdmins": true}),
        );
        assert_eq!(code.unwrap(), 0);
        let [(get, read_path, _), (post, edit_path, body)] = seen.as_slice() else {
            panic!("expected a read then an edit: {seen:?}");
        };
        assert_eq!((*get, read_path.as_str()), ("GET", "/api/host/1/profiles/alpha/admins"));
        assert_eq!((*post, edit_path.as_str()), ("POST", "/api/host/1/profiles/alpha/admins"));
        assert_eq!(body["baseRevision"], "rev-now");
        let (_, seen, _, _) = run_cmd(
            &["admins", "edit", "alpha", "--add", PLAYER, "--base-revision", "rev-1"],
            json!({"admins": [PLAYER], "manageAdmins": true}),
        );
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].2["baseRevision"], "rev-1");

        // An operation the Hub does not advertise is refused before anything is sent.
        let (code, seen, _, _) = run_cmd(&["bans", "edit", "alpha", "--add", PLAYER], json!({}));
        assert_eq!(client_exit(&code.unwrap_err()), 14);
        assert!(seen.is_empty());
    }

    #[test]
    fn host_files_cli_parses_ini_folder_copy_settings_copy_move_and_remove() {
        assert!(matches!(
            linux_cli(&["ini", "read", "alpha", "--file", "gus", "--json"]),
            Ok(Cli::HostFiles(cmd)) if cmd.profile_id == "alpha" && cmd.json
                && matches!(&cmd.action, HostFilesAction::IniRead { file: Some(file) } if file == "gus")
        ));
        assert!(matches!(
            linux_cli(&["ini", "edit", "alpha", "--file", "gus", "--set", "ServerSettings:Rate=2", "--remove", "Other:Speed"]),
            Ok(Cli::HostFiles(cmd)) if matches!(&cmd.action, HostFilesAction::IniEdit { file, edits, base_revision: None, .. }
                if file == "gus" && edits.len() == 2 && edits[0]["value"] == "2" && edits[1]["value"].is_null())
        ));
        assert!(matches!(
            linux_cli(&["folder", "alpha", "--folder", "/srv/ark/alpha", "--request-id", "r1"]),
            Ok(Cli::HostFiles(cmd)) if cmd.request_id.as_deref() == Some("r1")
                && matches!(&cmd.action, HostFilesAction::Folder { folder, .. } if folder == "/srv/ark/alpha")
        ));
        assert!(matches!(
            linux_cli(&["copy", "alpha", "--name", "Copy", "--folder", "/srv/ark/copy", "--with-files"]),
            Ok(Cli::HostFiles(cmd)) if matches!(&cmd.action, HostFilesAction::Copy { with_files: true, .. })
        ));
        assert!(matches!(
            linux_cli(&["settings-copy", "alpha", "--target", "beta"]),
            Ok(Cli::HostFiles(cmd)) if matches!(&cmd.action, HostFilesAction::SettingsCopy { target_profile_id } if target_profile_id == "beta")
        ));
        assert!(matches!(
            linux_cli(&["move", "alpha", "--folder", "/srv/ark/new", "--yes", "--confirm", "Island"]),
            Ok(Cli::HostFiles(cmd)) if cmd.yes && cmd.confirm.as_deref() == Some("Island")
                && matches!(cmd.action, HostFilesAction::Move { .. })
        ));
        assert!(matches!(
            linux_cli(&["--host", "https://host:443", "remove", "alpha", "--delete-files", "--yes", "--confirm", "alpha"]),
            Ok(Cli::HostFiles(cmd)) if cmd.remote.is_some() && matches!(cmd.action, HostFilesAction::Remove { delete_files: true })
        ));
        for bad in [
            &["ini", "alpha"][..],
            &["ini", "edit", "alpha", "--file", "gus"][..],
            &["ini", "edit", "alpha", "--file", "gus", "--content", "x", "--set", "S:K=V"][..],
            &["ini", "edit", "alpha", "--file", "gus", "--set", "nokey"][..],
            &["folder", "alpha"][..],
            &["copy", "alpha", "--folder", "/x"][..],
            &["settings-copy", "alpha"][..],
            &["move", "alpha", "--folder", "/x", "--request-id", "r"][..],
            &["remove", "alpha", "--force"][..],
        ] {
            assert!(linux_cli(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn cancel_and_side_backup_commands_parse() {
        assert!(matches!(
            linux_cli(&["update", "cancel", "alpha", "--json"]),
            Ok(Cli::HostAction(HostAction::CancelUpdate { id }, true, None)) if id == "alpha"
        ));
        assert!(matches!(
            linux_cli(&["queue", "cancel", "alpha"]),
            Ok(Cli::HostAction(HostAction::CancelQueued { id }, false, None)) if id == "alpha"
        ));
        assert!(matches!(
            linux_cli(&["queue", "cancel", "--kind", "restarts"]),
            Ok(Cli::HostAction(HostAction::CancelQueue { kind }, false, None)) if kind == "restarts"
        ));
        assert!(linux_cli(&["queue", "cancel", "--kind", "everything"]).is_err());
        assert!(
            matches!(
                linux_cli(&["update", "alpha"]),
                Ok(Cli::HostAction(HostAction::Update { .. }, _, _))
            ),
            "a plain update is still an update"
        );
        assert!(matches!(
            linux_cli(&["backup", "players", "alpha", "--json"]),
            Ok(Cli::HostBackup(cmd)) if cmd.json && matches!(cmd.action, HostBackupAction::SideList { player: true })
        ));
        assert!(matches!(
            linux_cli(&["backup", "settings-restore", "alpha", "--file", "Config-1.zip", "--yes", "--confirm", "alpha"]),
            Ok(Cli::HostBackup(cmd)) if cmd.yes && matches!(&cmd.action,
                HostBackupAction::SideChange { player: false, restore: true, file } if file == "Config-1.zip")
        ));
        assert!(matches!(
            linux_cli(&["backup", "folder", "alpha", "--folder", "/srv/backups"]),
            Ok(Cli::HostBackup(cmd)) if matches!(&cmd.action, HostBackupAction::Folder { folder } if folder == "/srv/backups")
        ));
        assert!(linux_cli(&["backup", "player-delete", "alpha"]).is_err(), "--file is required");
        assert!(matches!(
            linux_cli(&["bulk", "kill-all", "--cluster", "pve", "--yes", "--confirm", "pve"]),
            Ok(Cli::HostAction(HostAction::Bulk { op: BulkKind::KillAll, cluster: Some(cluster), yes: true, .. }, false, None)) if cluster == "pve"
        ));
        assert!(linux_cli(&["bulk", "kill-all", "--minutes", "5"]).is_err());
    }

    #[test]
    fn folders_import_history_checks_countdown_and_facts_commands_parse() {
        assert!(matches!(
            linux_cli(&["folders", "--path", "/srv/ark", "--json"]),
            Ok(Cli::HostFiles(cmd)) if cmd.json && matches!(&cmd.action, HostFilesAction::Folders { path: Some(path) } if path == "/srv/ark")
        ));
        assert!(matches!(
            linux_cli(&["folders"]),
            Ok(Cli::HostFiles(cmd)) if matches!(cmd.action, HostFilesAction::Folders { path: None })
        ));
        assert!(matches!(
            linux_cli(&["import", "--kind", "install", "--folder", "/srv/found", "--name", "Found", "--yes"]),
            Ok(Cli::HostFiles(cmd)) if cmd.yes
                && matches!(&cmd.action, HostFilesAction::Import { kind, name: Some(name), .. } if kind == "install" && name == "Found")
        ));
        assert!(matches!(
            linux_cli(&["import", "--kind", "arkasm", "--folder", "/srv/Arkasm.db", "--servers"]),
            Ok(Cli::HostFiles(cmd)) if matches!(&cmd.action, HostFilesAction::Import { servers: true, .. })
        ));
        assert!(matches!(
            linux_cli(&["import-files", "alpha", "--folder", "/srv/source", "--without-saves", "--yes", "--confirm", "alpha"]),
            Ok(Cli::HostFiles(cmd)) if cmd.profile_id == "alpha" && cmd.confirm.as_deref() == Some("alpha")
                && matches!(cmd.action, HostFilesAction::ImportFiles { without_saves: true, .. })
        ));
        assert!(matches!(
            linux_cli(&["history", "alpha", "--json"]),
            Ok(Cli::HostPlayers(cmd)) if cmd.json && cmd.profile_id == "alpha" && cmd.action == PlayersAction::History
        ));
        assert!(matches!(
            linux_cli(&["check", "list", "alpha"]),
            Ok(Cli::HostAction(HostAction::Checks { id }, false, None)) if id == "alpha"
        ));
        assert!(matches!(
            linux_cli(&["countdown", "cancel", "alpha", "--json"]),
            Ok(Cli::HostAction(HostAction::CancelCountdown { id }, true, None)) if id == "alpha"
        ));
        assert!(matches!(
            linux_cli(&["facts", "--json"]),
            Ok(Cli::HostRead(HostRead::Facts, true, None))
        ));
        for bad in [
            &["import", "--folder", "/srv/found"][..],
            &["import", "--kind", "asadm", "--folder", "/x", "--name", "N"][..],
            &["import", "--kind", "other", "--folder", "/x"][..],
            &["folders", "alpha"][..],
            &["import-files", "alpha"][..],
            &["countdown", "alpha"][..],
            &["check", "list"][..],
            &["history"][..],
        ] {
            assert!(linux_cli(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_removal_with_files_waits_and_says_how_the_deletion_ended() {
        let run = |words: &[&str], job: Value| {
            let Ok(Cli::HostFiles(cmd)) = linux_cli(words) else {
                panic!("expected HostFiles")
            };
            let (mut asked, mut stdout) = (0, Vec::new());
            let result = run_host_files(
                cmd,
                &mut |req| match req.path.as_str() {
                    CAPABILITIES => answer(200, json!({"hostId": "h", "operations": {"profileRemove": 1, "jobs": 1}})),
                    "/api/host/1/profiles/alpha/remove/preview" => {
                        let targets = json!({"profileId": "alpha", "name": "Island"});
                        answer(
                            200,
                            json!({"plan": {"id": "p", "operation": "profile_remove", "targets": targets, "warnings": []}}),
                        )
                    }
                    "/api/host/1/profiles/alpha/remove/execute" => answer(202, json!({"jobId": "job-1", "result": "removed"})),
                    "/api/host/1/jobs/job-1" => {
                        asked += 1;
                        answer(200, json!({"job": job.clone()}))
                    }
                    other => panic!("unexpected path {other}"),
                },
                &mut io::Cursor::new(Vec::<u8>::new()),
                false,
                &mut stdout,
                &mut Vec::new(),
            );
            (result, asked, String::from_utf8(stdout).unwrap())
        };
        let delete = ["remove", "alpha", "--delete-files", "--yes", "--confirm", "Island"];
        let failed = json!({"id": "job-1", "state": "failed", "message": "On the server PC, delete D:/ark by hand."});
        let (result, asked, _) = run(&delete, failed.clone());
        let error = result.unwrap_err();
        assert_eq!((error.message(), asked), ("On the server PC, delete D:/ark by hand.", 1));
        assert_ne!(client_exit(&error), 0);
        let (result, _, stdout) = run(&[&delete[..], &["--json"]].concat(), failed);
        assert!(
            result.is_err() && stdout.is_empty(),
            "a script is not told it was accepted: {stdout}"
        );
        let (result, _, stdout) = run(&delete, json!({"id": "job-1", "state": "succeeded"}));
        assert!(result.is_ok() && stdout.contains("its files were deleted"), "{stdout}");
        let (result, asked, _) = run(&["remove", "alpha", "--yes", "--confirm", "Island"], Value::Null);
        assert!(result.is_ok() && asked == 0, "keeping the files is over at once");
    }

    #[test]
    fn a_wipe_waits_for_its_job_and_never_takes_a_late_answer_for_a_failure() {
        let run = |words: &[&str], execute: &dyn Fn() -> Result<PipeReply, ClientError>, job: Value| {
            let Ok(Cli::HostBackup(cmd)) = linux_cli(words) else {
                panic!("expected HostBackup")
            };
            let (mut asked, mut stdout) = (0, Vec::new());
            let result = run_host_backup(
                cmd,
                &mut |req| match req.path.as_str() {
                    CAPABILITIES => answer(200, json!({"hostId": "h", "operations": {"wipe": 1, "jobs": 1}})),
                    "/api/host/1/profiles/alpha/wipe/preview" => {
                        let targets = json!({"profileId": "alpha", "name": "Island"});
                        let plan = json!({"id": "p", "operation": "wipe", "targets": targets, "warnings": []});
                        answer(200, json!({"plan": plan}))
                    }
                    "/api/host/1/profiles/alpha/wipe/execute" => execute(),
                    "/api/host/1/jobs/job-1" => {
                        asked += 1;
                        answer(200, json!({"job": job.clone()}))
                    }
                    other => panic!("unexpected path {other}"),
                },
                &mut io::Cursor::new(Vec::<u8>::new()),
                false,
                &mut stdout,
                &mut Vec::new(),
            );
            (result, asked, String::from_utf8(stdout).unwrap())
        };
        let words = ["wipe", "alpha", "--yes", "--confirm", "Island"];
        let json_words = [&words[..], &["--json"]].concat();
        let started = || answer(202, json!({"jobId": "job-1", "result": "started"}));
        let done = json!({"id": "job-1", "state": "succeeded"});
        let (result, asked, stdout) = run(&words, &started, done.clone());
        assert!(result.is_ok() && asked == 1 && stdout.contains("The world was wiped"), "{stdout}");
        let (_, _, stdout) = run(&json_words, &started, done);
        let printed: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(
            (&printed["result"], &printed["job"]["state"]),
            (&json!("wiped"), &json!("succeeded"))
        );

        let failed = json!({"id": "job-1", "state": "failed", "message": "The backup folder is full."});
        for words in [&words[..], &json_words] {
            let (result, _, stdout) = run(words, &started, failed.clone());
            let error = result.unwrap_err();
            assert_eq!((error.message(), client_exit(&error)), ("The backup folder is full.", 1));
            assert!(!stdout.contains("The world was wiped"), "{stdout}");
        }
        let (result, ..) = run(&words, &started, json!({"id": "job-1", "state": "unknown"}));
        assert_eq!(client_exit(&result.unwrap_err()), 1);

        // A host from before wipes ran as jobs has wiped once it answers, if this waits long enough to hear it.
        let over = || answer(202, json!({"jobId": "job-1", "result": "wiped", "backupKept": true}));
        let (result, asked, stdout) = run(&words, &over, Value::Null);
        assert!(result.is_ok() && asked == 0 && stdout.contains("The world was wiped"), "{stdout}");
        let late = || Err(host_client::Error::new(5, "timeout", "Timed out waiting for the remote Hub").into());
        for late in [&late as &dyn Fn() -> Result<PipeReply, ClientError>, &|| Err(ClientError::Timeout)] {
            let error = run(&words, late, Value::Null).0.unwrap_err();
            assert_eq!(client_exit(&error), 5);
            let said = error.message();
            assert!(
                said.contains("may still be going on") && said.contains("before trying again"),
                "{said}"
            );
            assert_eq!(error.body()["requestId"].as_str().unwrap().len(), 32);
        }
        let refused = || answer(409, json!({"error": "plan_stale", "message": "The saves changed"}));
        assert_eq!(run(&words, &refused, Value::Null).0.unwrap_err().message(), "The saves changed");
    }

    #[test]
    fn a_wipe_still_going_on_when_the_wait_ends_is_no_failure() {
        struct Clock(Instant);
        impl mcp::Sink for Clock {
            fn send(&mut self, _: Value) -> io::Result<()> {
                Ok(())
            }
            fn cancelled(&self) -> bool {
                false
            }
            fn now(&self) -> Instant {
                self.0
            }
            fn pause(&mut self, wait: Duration) {
                self.0 += wait;
            }
        }
        let mut clock = Clock(Instant::now());
        let mut progress = Progress::new(&mut clock, None);
        let running = &mut |_| answer(200, json!({"job": {"id": "job-1", "state": "running"}}));
        let request = ("job-1", Some("r"));
        let ended = mcp::wait_host_job("alpha", request, Duration::ZERO, ("cli", CLIENT), running, &mut progress);
        let error = ended.and_then(local_body).unwrap_err();
        assert_eq!(client_exit(&error), 5);
        assert!(error.message().contains("didn't finish within 10 minutes"), "{}", error.message());
        assert_eq!(error.body()["outcome"], "unknown");
    }

    #[test]
    fn the_backup_list_says_why_one_is_kept() {
        let Ok(Cli::HostBackup(cmd)) = linux_cli(&["backups", "alpha"]) else {
            panic!("expected HostBackup")
        };
        let mut stdout = Vec::new();
        let rows = json!([
            {"fileName": "a.zip", "keptFor": "world_shrank"}, {"fileName": "b.zip", "keptFor": "before_update"},
            {"fileName": "c.zip"}, {"fileName": "d.zip", "keptFor": "something newer"},
            {"fileName": "e.zip", "keptFor": "after_world_shrank"}]);
        run_host_backup(
            cmd,
            &mut |req| match req.path.as_str() {
                CAPABILITIES => answer(200, json!({"hostId": "h", "operations": {"backups": 1}})),
                "/api/host/1/profiles/alpha/backups" => answer(200, json!({"backups": rows})),
                other => panic!("unexpected path {other}"),
            },
            &mut io::Cursor::new(Vec::<u8>::new()),
            false,
            &mut stdout,
            &mut Vec::new(),
        )
        .unwrap();
        let printed = String::from_utf8(stdout).unwrap();
        let ends: Vec<_> = printed
            .lines()
            .map(|line| line.split_once("  kept: ").map(|(_, why)| why))
            .collect();
        let (before, after) = (Some("before the world shrank"), Some("after the world shrank"));
        assert_eq!(ends, [before, Some("before an update"), None, None, after], "{printed}");
    }

    #[test]
    fn import_previews_on_the_host_and_runs_only_with_yes() {
        let caps = json!({"hostId": "host-abc", "operations": {"profileImport": 1, "folders": 1}});
        let plan = json!({"plan": {"id": "plan-1", "operation": "profile_import", "targets": {
            "kind": "install", "profiles": [{"name": "Found", "folder": "/srv/found", "port": 7779, "rconPort": 27021}],
            "unmapped": [], "settings": null}, "warnings": []}});
        let run = |words: &[&str]| {
            let Ok(Cli::HostFiles(cmd)) = linux_cli(words) else {
                panic!("expected HostFiles")
            };
            let mut sent = Vec::new();
            let mut stderr = Vec::new();
            let result = run_host_files(
                cmd,
                &mut |req| {
                    sent.push((req.method.to_owned(), req.path.clone(), req.body.clone()));
                    match req.path.as_str() {
                        CAPABILITIES => answer(200, caps.clone()),
                        "/api/host/1/profiles/import/preview" => answer(200, plan.clone()),
                        "/api/host/1/profiles/import/execute" => answer(202, json!({"hostId": "host-abc", "jobId": "job-9"})),
                        other => panic!("unexpected path {other}"),
                    }
                },
                &mut io::Cursor::new(Vec::<u8>::new()),
                false,
                &mut Vec::new(),
                &mut stderr,
            );
            (result, sent, String::from_utf8(stderr).unwrap())
        };
        let (refused, sent, said) = run(&["import", "--kind", "install", "--folder", "/srv/found"]);
        assert!(matches!(refused, Err(ClientError::Invalid(_))));
        assert_eq!(sent.len(), 2, "previewed, never executed");
        assert_eq!(sent[1].2, json!({"hostId": "host-abc", "kind": "install", "folder": "/srv/found"}));
        assert!(
            said.contains("Add Found in /srv/found, game port 7779, console port 27021"),
            "{said}"
        );
        let (done, sent, _) = run(&["import", "--kind", "install", "--folder", "/srv/found", "--yes"]);
        done.unwrap();
        assert_eq!(sent[2].1, "/api/host/1/profiles/import/execute");
        assert_eq!(sent[2].2["planId"], "plan-1");
        assert_eq!(sent[2].2["requestId"].as_str().unwrap().len(), 32);
    }

    #[test]
    fn countdown_cancel_and_check_list_go_to_the_host() {
        let caps = json!({"hostId": "host-1", "operations": {"checks": 1, "cancelCountdown": 1}});
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let mut empty_in = io::Cursor::new(Vec::<u8>::new());
        let mut host_io = HostIo {
            stdout: &mut stdout,
            stderr: &mut stderr,
            stdin: &mut empty_in,
            interactive: false,
        };
        let mut seen = Vec::new();
        execute_host_action(
            &HostAction::CancelCountdown { id: "island".into() },
            &caps,
            false,
            &mut |request| {
                seen.push((request.method, request.path.clone(), request.body.clone()));
                answer(200, json!({"hostId": "host-1", "result": "cancelled", "jobId": "j"}))
            },
            &mut host_io,
        )
        .unwrap();
        execute_host_action(
            &HostAction::Checks { id: "island".into() },
            &caps,
            false,
            &mut |request| {
                seen.push((request.method, request.path.clone(), request.body.clone()));
                answer(200, json!({"checks": [{"id": "restart:island", "level": "advice", "text": "Restart\u{1b}now", "fix": {"label": "Restart"}}]}))
            },
            &mut host_io,
        )
        .unwrap();
        assert_eq!(
            (seen[0].0, seen[0].1.as_str()),
            ("POST", "/api/host/1/profiles/island/countdown/cancel")
        );
        assert_eq!(seen[0].2["hostId"], "host-1");
        assert_eq!((seen[1].0, seen[1].1.as_str()), ("GET", "/api/host/1/profiles/island/checks"));
        let out = String::from_utf8(stdout).unwrap();
        assert!(out.contains("island  countdown cancelled"), "{out}");
        assert!(out.contains("restart:island  advice  Restart\\u{1b}now  (fix: Restart)"), "{out}");
    }

    #[test]
    fn host_files_cli_bases_key_edits_on_the_values_read_and_confirms_a_move() {
        let caps = json!({"hostId": "host-abc", "operations": {"iniRead": 1, "iniEdit": 1, "profileMove": 1}});
        let Ok(Cli::HostFiles(cmd)) = linux_cli(&["ini", "edit", "alpha", "--file", "gus", "--set", "serversettings:rate=4"]) else {
            panic!("expected HostFiles");
        };
        let mut sent = Vec::new();
        run_host_files(
            cmd,
            &mut |req| {
                sent.push((req.method.to_owned(), req.path.clone(), req.body.clone()));
                match req.path.as_str() {
                    CAPABILITIES => answer(200, caps.clone()),
                    "/api/host/1/profiles/alpha/ini?file=gus" => answer(
                        200,
                        json!({"file": {"revision": "rev-1", "keys": [{"section": "ServerSettings", "key": "Rate", "value": "1"}]}}),
                    ),
                    "/api/host/1/profiles/alpha/ini" => answer(202, json!({"hostId": "host-abc", "jobId": "job-1", "revision": "rev-2"})),
                    other => panic!("unexpected path {other}"),
                }
            },
            &mut io::Cursor::new(Vec::<u8>::new()),
            false,
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .unwrap();
        let edit = &sent[2].2;
        assert_eq!(sent[2].0, "POST");
        assert_eq!(edit["hostId"], "host-abc");
        assert_eq!(edit["baseRevision"], "rev-1");
        assert_eq!(edit["edits"][0]["base"], "1", "{edit}");
        assert_eq!(edit["requestId"].as_str().unwrap().len(), 32);

        let plan = json!({"plan": {"id": "plan-7", "operation": "profile_move", "targets": {"profileId": "alpha", "name": "Island"}}});
        let Ok(Cli::HostFiles(cmd)) = linux_cli(&["move", "alpha", "--folder", "/srv/new"]) else {
            panic!("expected HostFiles");
        };
        let mut calls = Vec::new();
        let refused = run_host_files(
            cmd,
            &mut |req| {
                calls.push(req.path.clone());
                match req.path.as_str() {
                    CAPABILITIES => answer(200, caps.clone()),
                    "/api/host/1/profiles/alpha/move/preview" => answer(200, plan.clone()),
                    other => panic!("unexpected path {other}"),
                }
            },
            &mut io::Cursor::new(Vec::<u8>::new()),
            false,
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .unwrap_err();
        assert_eq!(client_exit(&refused), 2);
        assert_eq!(calls.len(), 2, "no execute without --yes");

        let Ok(Cli::HostFiles(cmd)) = linux_cli(&["move", "alpha", "--folder", "/srv/new", "--yes", "--confirm", "Island"]) else {
            panic!("expected HostFiles");
        };
        let mut sent = Vec::new();
        run_host_files(
            cmd,
            &mut |req| {
                sent.push((req.path.clone(), req.body.clone()));
                match req.path.as_str() {
                    CAPABILITIES => answer(200, caps.clone()),
                    "/api/host/1/profiles/alpha/move/preview" => answer(200, plan.clone()),
                    "/api/host/1/profiles/alpha/move/execute" => answer(202, json!({"jobId": "job-9"})),
                    other => panic!("unexpected path {other}"),
                }
            },
            &mut io::Cursor::new(Vec::<u8>::new()),
            false,
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(sent[1].1["folder"], "/srv/new");
        assert_eq!(sent[2].1["planId"], "plan-7");
        assert_eq!(sent[2].1["hostId"], "host-abc");
    }

    #[test]
    fn host_transfers_cli_parses_and_resumes_an_upload_from_the_hosts_offset() {
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
        assert_eq!(base64_encode(b"hi"), "aGk=");
        assert_eq!(base64_encode(b"abc"), "YWJj");
        assert!(matches!(linux_cli(&["transfer", "list", "--json"]), Ok(Cli::HostTransfer(cmd)) if cmd.json));
        assert!(matches!(
            linux_cli(&["transfer", "start", "alpha", "--purpose", "backup_archive", "--length", "10", "--sha256", "ab"]),
            Ok(Cli::HostTransfer(cmd)) if matches!(cmd.action, HostTransferAction::Start { length: Some(10), .. })
        ));
        for bad in [
            &["transfer"][..],
            &["transfer", "start", "alpha", "--purpose", "backup_archive"][..],
            &["transfer", "upload", "alpha", "--file", "x"][..],
            &[
                "transfer",
                "upload",
                "alpha",
                "--purpose",
                "ini_gus",
                "--file",
                "x",
                "--chunk-size",
                "0",
            ][..],
            &["transfer", "status"][..],
        ] {
            assert!(linux_cli(bad).is_err(), "{bad:?}");
        }

        let bytes: Vec<u8> = (0..100u8).collect();
        let path = std::env::temp_dir().join(format!("hubctl-upload-{}.zip", std::process::id()));
        std::fs::write(&path, &bytes).unwrap();
        let file = path.to_string_lossy().into_owned();
        let Ok(Cli::HostTransfer(cmd)) = linux_cli(&[
            "transfer",
            "upload",
            "alpha",
            "--purpose",
            "backup_archive",
            "--file",
            &file,
            "--chunk-size",
            "40",
            "--transfer-id",
            "abc123",
        ]) else {
            panic!("expected HostTransfer");
        };
        let caps = json!({"hostId": "host-abc", "operations": {"transfers": 1}});
        let digest = sha256_hex(&bytes);
        let mut chunks = Vec::new();
        let mut finalized = None;
        run_host_transfer(
            cmd,
            &mut |req| match req.path.as_str() {
                CAPABILITIES => answer(200, caps.clone()),
                "/api/host/1/transfers/abc123" => answer(
                    200,
                    json!({"transfer": {"id": "abc123", "declaredLength": 100, "sha256": digest, "nextOffset": 40}}),
                ),
                "/api/host/1/transfers/abc123/chunk" => {
                    let offset = req.body["offset"].as_u64().unwrap();
                    chunks.push((offset, req.body["data"].as_str().unwrap().to_owned()));
                    let next = (offset + 40).min(100);
                    answer(200, json!({"transfer": {"id": "abc123", "nextOffset": next}}))
                }
                "/api/host/1/transfers/abc123/finalize" => {
                    finalized = Some(req.body.clone());
                    answer(202, json!({"publishedName": "Upload_2026-12-01_10-00-00.zip", "jobId": "job-1"}))
                }
                other => panic!("unexpected path {other}"),
            },
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            chunks,
            [(40, base64_encode(&bytes[40..80])), (80, base64_encode(&bytes[80..]))],
            "resumed at the host's offset"
        );
        let finalized = finalized.unwrap();
        assert_eq!(finalized["hostId"], "host-abc");
        assert_eq!(finalized["requestId"].as_str().unwrap().len(), 32);
    }

    #[test]
    fn host_mods_copy_cli_parses_flags_validates_and_dispatches() {
        let Ok(Cli::HostMods(cmd)) = linux_cli(&[
            "mods",
            "copy",
            "alpha",
            "--target",
            "dragontopia",
            "--replace",
            "--no-passive",
            "--no-disabled",
            "--no-dev",
            "--base-revision",
            "rev-1",
            "--copy-revision",
            "plan-1",
            "--force",
            "--json",
        ]) else {
            panic!("expected HostMods");
        };
        assert_eq!(cmd.profile_id, "alpha");
        assert!(cmd.json);
        let caps = json!({"hostId": "host-abc", "operations": {"modCopy": 1, "modCopyRevision": 1}});
        let mut seen = Vec::new();
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        run_host_mods(
            cmd,
            &mut |req| match req.path.as_str() {
                CAPABILITIES => answer(200, caps.clone()),
                other => {
                    seen.push((req.method, other.to_owned(), req.body.clone()));
                    answer(
                        202,
                        json!({"sourceProfileId": "alpha", "targetProfileId": "dragontopia", "added": 3}),
                    )
                }
            },
            &mut stdout,
            &mut stderr,
        )
        .unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!((seen[0].0, seen[0].1.as_str()), ("POST", "/api/host/1/profiles/alpha/mods/copy"));
        assert_eq!(seen[0].2["hostId"], "host-abc");
        assert_eq!(seen[0].2["targetProfileId"], "dragontopia");
        assert_eq!(seen[0].2["replace"], true);
        assert_eq!(seen[0].2["includePassive"], false);
        assert_eq!(seen[0].2["includeDisabled"], false);
        assert_eq!(seen[0].2["includeDev"], false);
        assert_eq!(seen[0].2["baseRevision"], "rev-1");
        assert_eq!(seen[0].2["copyRevision"], "plan-1");
        assert_eq!(seen[0].2["force"], true);
        assert!(linux_cli(&["mods", "copy", "alpha", "--target", "dragontopia", "--replace"]).is_err());
        assert!(seen[0].2["requestId"].as_str().is_some_and(|s| !s.is_empty()));

        // Preview omits requestId and sets preview: true.
        let Ok(Cli::HostMods(preview_cmd)) = linux_cli(&["mods", "copy", "alpha", "--target", "dragontopia", "--preview"]) else {
            panic!("expected HostMods");
        };
        seen.clear();
        run_host_mods(
            preview_cmd,
            &mut |req| match req.path.as_str() {
                CAPABILITIES => answer(200, caps.clone()),
                other => {
                    seen.push((req.method, other.to_owned(), req.body.clone()));
                    answer(200, json!({"preview": true, "selectedCount": 3}))
                }
            },
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(seen[0].2["preview"], true);
        assert!(seen[0].2.get("requestId").is_none());

        // Validation errors.
        assert!(linux_cli(&["mods", "copy", "alpha"]).is_err());
        assert!(linux_cli(&["mods", "copy", "alpha", "--target", "alpha"]).is_err());
        assert!(linux_cli(&["mods", "copy", "alpha", "--target", "a", "--target", "b"]).is_err());
    }

    #[test]
    fn host_post_sets_longer_timeouts_for_rcon_and_backup_search() {
        for path in [
            "/api/host/1/profiles/a/rcon",
            "/api/host/1/profiles/a/players/kick",
            "/api/host/1/profiles/a/players/ban",
            "/api/host/1/profiles/a/players/unban",
            "/api/host/1/profiles/a/players/message",
        ] {
            let req = host_post(path, json!({}));
            assert_eq!(req.method, "POST");
            assert_eq!(req.timeout, Duration::from_secs(35), "{path}");
        }
        assert_eq!(
            host_post("/api/host/1/profiles/a/backups/player-search", json!({})).timeout,
            Duration::from_secs(25)
        );
        assert_eq!(
            host_post("/api/host/1/profiles/a/start", json!({})).timeout,
            Duration::from_secs(10)
        );
    }

    #[test]
    fn top_level_host_and_trust_flags_reject_missing_values_and_verify_rejects_short_flags() {
        let words = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            parse(&words(&["--host", "--trust", "abc", "status"]), "hubctl", true)
                .err()
                .as_deref(),
            Some("Missing address for --host")
        );
        assert_eq!(
            parse(&words(&["--host", "https://h:8443", "--trust", "--json", "status"]), "hubctl", true)
                .err()
                .as_deref(),
            Some("Missing fingerprint for --trust")
        );
        assert_eq!(
            parse(&words(&["--trust", "abc", "status"]), "hubctl", true).err().as_deref(),
            Some("--trust requires --host")
        );
        assert!(parse(&words(&["verify", "-x"]), "hubctl", true)
            .err()
            .unwrap()
            .contains("Unknown option -x"));
        assert!(parse(&words(&["verify", "archive.zip", "-x"]), "hubctl", true)
            .err()
            .unwrap()
            .contains("Unknown option -x"));
        assert_eq!(
            parse(
                &words(&["backup", "folder", "srv1", "--folder", "/a", "--folder", "/b"]),
                "hubctl",
                true
            )
            .err()
            .as_deref(),
            Some("Repeated option --folder")
        );
    }

    #[test]
    fn confirm_bulk_fails_closed_on_malformed_plan_targets() {
        let mut stderr = Vec::new();
        let mut stdin = io::Cursor::new(Vec::<u8>::new());
        let missing = json!({"id": "plan-1", "targets": {}});
        assert!(confirm_bulk(&missing, None, true, Some("all"), false, &mut stderr, &mut stdin).is_err());
        let empty_target = json!({"id": "plan-2", "targets": {"targets": [{"profileId": "", "name": ""}]}});
        assert!(confirm_bulk(&empty_target, None, true, Some(""), false, &mut stderr, &mut stdin).is_err());
        let empty_list = json!({"id": "plan-3", "targets": {"targets": []}});
        assert!(confirm_bulk(&empty_list, None, true, None, false, &mut stderr, &mut stdin).is_ok());
    }

    #[test]
    fn capability_checks_require_version_one() {
        for bad in [
            json!({"operations": {"profileEdit": 0}}),
            json!({"operations": {"profileEdit": false}}),
            json!({"operations": {"profileEdit": null}}),
            json!({"operations": {}}),
        ] {
            assert_eq!(client_exit(&require_capability(&bad, "profileEdit").unwrap_err()), 14);
            assert_eq!(client_exit(&check_capability(&bad, "profileEdit").unwrap_err()), 14);
        }
        let good = json!({"operations": {"profileEdit": 1}});
        assert!(require_capability(&good, "profileEdit").is_ok());
        assert!(check_capability(&good, "profileEdit").is_ok());
    }

    #[test]
    fn read_local_file_bounded_rejects_directories_and_oversized_files() {
        let dir = std::env::temp_dir().join(format!("hubctl-read-bounded-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("payload.bin");
        std::fs::write(&file, b"0123456789").unwrap();

        assert!(read_local_file_bounded(dir.to_str().unwrap(), 1024).is_err());
        assert_eq!(read_local_file_bounded(file.to_str().unwrap(), 10).unwrap(), b"0123456789");
        let oversized = read_local_file_bounded(file.to_str().unwrap(), 9).unwrap_err();
        assert_eq!(client_exit(&oversized), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn transfer_upload_rejects_out_of_bounds_next_offset() {
        let dir = std::env::temp_dir().join(format!("hubctl-transfer-bounds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("small.ini");
        std::fs::write(&file, b"hello").unwrap();

        let words: Vec<String> = [
            "transfer",
            "upload",
            "srv1",
            "--purpose",
            "ini_game",
            "--file",
            file.to_str().unwrap(),
            "--base-revision",
            "rev-1",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let Ok(Cli::HostTransfer(cmd)) = parse(&words, "hubctl", true) else {
            panic!("expected HostTransfer");
        };
        let caps = json!({"hostId": "host-abc", "operations": {"transfers": 1}});
        let mut transport = |req: mcp::PipeRequest| match req.path.as_str() {
            CAPABILITIES => answer(200, caps.clone()),
            TRANSFERS => answer(200, json!({"transfer": {"id": "tx-1", "nextOffset": 0}})),
            "/api/host/1/transfers/tx-1/chunk" => answer(200, json!({"transfer": {"id": "tx-1", "nextOffset": 999}})),
            other => panic!("unexpected path {other}"),
        };
        let err = run_host_transfer(cmd, &mut transport, &mut Vec::new(), &mut Vec::new()).unwrap_err();
        assert_eq!(client_exit(&err), 1);
        assert!(err.message().contains("invalid offset 999"), "{}", err.message());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
