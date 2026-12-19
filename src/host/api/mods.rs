//! Host API handlers for profile mod management (`/api/host/1/profiles/<id>/mods*`).

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use serde_json::{json, Value};

use crate::{
    config::Server,
    engine::{Engine, Live, ModCopyCheckedError, State},
    mods::{ModCopyItem, ModCopyOptions, ModCopyPreview, ModImportSource, ModMarks},
};

use super::super::{
    audit::{AuditEvent, MutationPolicy, SafetyAction},
    canonical_digest,
    error::{ErrorCode, HostError},
};
use super::{error, invalid_field, lock, profiles, validate_host_path_arg, ApiFailure, Caller, HostApi, Input, Result, ACCEPTED, OK};

const IMPORT_PREVIEW_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DestructiveModKind {
    Clean,
    Reset,
    DeleteCache,
}

impl DestructiveModKind {
    fn plan_operation(self) -> &'static str {
        match self {
            Self::Clean => "mod_clean",
            Self::Reset => "mod_reset",
            Self::DeleteCache => "mod_delete_cache",
        }
    }

    fn audit_operation(self) -> &'static str {
        match self {
            Self::Clean => "mod_clean",
            Self::Reset => "mod_reset",
            Self::DeleteCache => "delete_cache",
        }
    }

    fn policy(self) -> MutationPolicy {
        match self {
            Self::Clean | Self::Reset => MutationPolicy::Privileged,
            Self::DeleteCache => MutationPolicy::Safety(SafetyAction::DeleteCache),
        }
    }

    fn job_label(self) -> &'static str {
        match self {
            Self::Clean => "Cleaning the mods folder",
            Self::Reset => "Deleting mod files",
            Self::DeleteCache => "Deleting mod cache",
        }
    }
}

struct BusyGuard<'a> {
    engine: &'a Engine,
    endpoint: String,
}

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        let config = self.engine.config();
        let mut live = self.engine.live();
        if let Some(index) = config.servers.iter().position(|s| s.endpoint == self.endpoint) {
            if let Some(entry) = live.get_mut(index) {
                if entry.state == State::Busy {
                    entry.state = State::Stopped;
                    entry.job = None;
                }
            }
        }
    }
}

struct ModFlagPatch {
    id: u64,
    disabled: Option<bool>,
    passive: Option<bool>,
    dev: Option<bool>,
}

fn state_name(state: State) -> String {
    state.label().to_ascii_lowercase()
}

fn is_active(state: State) -> bool {
    matches!(state, State::Starting | State::Running | State::Stopping)
}

fn parse_mod_ids(input: &Input, field: &str) -> Result<Vec<u64>> {
    let items = input
        .0
        .get(field)
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())
        .ok_or_else(|| invalid_field(field, "Expected a non-empty array of positive mod IDs"))?;
    let mut ids = Vec::with_capacity(items.len());
    for item in items {
        let id = item
            .as_u64()
            .filter(|id| *id > 0)
            .ok_or_else(|| invalid_field(field, "Every mod ID must be a positive integer"))?;
        ids.push(id);
    }
    Ok(ids)
}

fn parse_optional_bool(input: &Input, field: &str) -> Result<Option<bool>> {
    match input.0.get(field) {
        None => Ok(None),
        Some(value) => value.as_bool().map(Some).ok_or_else(|| invalid_field(field, "Expected a boolean")),
    }
}

fn parse_optional_revision<'a>(input: &'a Input, field: &str) -> Result<Option<&'a str>> {
    match input.0.get(field) {
        None => Ok(None),
        Some(value) => value
            .as_str()
            .filter(|text| !text.is_empty())
            .map(Some)
            .ok_or_else(|| invalid_field(field, "Expected a non-empty revision string")),
    }
}

fn parse_flag_patch(value: &Value) -> Result<ModFlagPatch> {
    let map = value
        .as_object()
        .ok_or_else(|| invalid_field("set", "Expected an object with id and mod flags"))?;
    let unknown: Vec<_> = map
        .keys()
        .filter(|key| !matches!(key.as_str(), "id" | "disabled" | "passive" | "dev"))
        .map(|key| format!("set.{key}"))
        .collect();
    if !unknown.is_empty() {
        return Err(error(ErrorCode::UnknownField, "Request contains unknown fields").with_fields(unknown));
    }
    let id = map
        .get("id")
        .and_then(Value::as_u64)
        .filter(|id| *id > 0)
        .ok_or_else(|| invalid_field("set.id", "Expected a positive mod ID"))?;
    let flag = |name: &str| match map.get(name) {
        None => Ok(None),
        Some(v) => v
            .as_bool()
            .map(Some)
            .ok_or_else(|| invalid_field(&format!("set.{name}"), "Expected a boolean")),
    };
    let disabled = flag("disabled")?;
    let passive = flag("passive")?;
    let dev = flag("dev")?;
    if disabled.is_none() && passive.is_none() && dev.is_none() {
        return Err(invalid_field("set", "Supply at least one of disabled, passive, or dev"));
    }
    Ok(ModFlagPatch {
        id,
        disabled,
        passive,
        dev,
    })
}

fn parse_sync_targets(input: &Input) -> Result<Option<Vec<String>>> {
    let Some(value) = input.0.get("syncTargets") else {
        return Ok(None);
    };
    let items = value
        .as_array()
        .filter(|items| !items.is_empty())
        .ok_or_else(|| invalid_field("syncTargets", "Expected a non-empty array of profile IDs"))?;
    let mut targets = Vec::with_capacity(items.len());
    for item in items {
        let id = item
            .as_str()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| invalid_field("syncTargets", "Every target profile ID must be a non-empty string"))?;
        targets.push(id.to_owned());
    }
    Ok(Some(targets))
}

/// Strictly refuses empty paths, `..` parent traversal segments (with either separator), and NUL bytes at API entry.
fn validate_import_path(field: &str, raw: &str) -> Result<PathBuf> {
    if raw.trim().is_empty() {
        return Err(invalid_field(field, "Path must not be empty"));
    }
    validate_host_path_arg(field, raw)?;
    Ok(PathBuf::from(raw))
}

fn mod_id_of(folder: &Path) -> Option<u64> {
    folder.file_name()?.to_str()?.split('_').next()?.parse().ok()
}

fn sibling_needed_mods(engine: &Engine, server: &Server) -> Vec<u64> {
    if server.folder.trim().is_empty() {
        return Vec::new();
    }
    let others: Vec<Server> = {
        let config = engine.config();
        config
            .servers
            .iter()
            .filter(|other| other.endpoint != server.endpoint && !other.folder.trim().is_empty())
            .cloned()
            .collect()
    };
    let own = Path::new(&server.folder);
    others
        .iter()
        .filter(|other| crate::paths::host::same_folder(own, Path::new(&other.folder)))
        .flat_map(crate::mods::needed_mods)
        .collect()
}

fn scan_mod_folders(mods_dir: &Path, choose: impl Fn(u64) -> bool) -> Result<(Vec<u64>, usize, u64)> {
    let entries = match fs::read_dir(mods_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), 0, 0)),
        Err(err) => {
            return Err(error(
                ErrorCode::OperationRefused,
                format!("The mods folder could not be read: {err}"),
            ))
        }
    };
    let mut ids = Vec::new();
    let mut count = 0usize;
    let mut bytes = 0u64;
    for entry in entries {
        let entry = entry.map_err(|err| error(ErrorCode::OperationRefused, format!("The mods folder could not be read: {err}")))?;
        let file_type = entry
            .file_type()
            .map_err(|err| error(ErrorCode::OperationRefused, format!("The mods folder could not be read: {err}")))?;
        if file_type.is_dir() {
            let path = entry.path();
            if let Some(id) = mod_id_of(&path).filter(|id| choose(*id)) {
                ids.push(id);
                count += 1;
                bytes = bytes.saturating_add(crate::process::folder_size(&path));
            }
        }
    }
    ids.sort_unstable();
    ids.dedup();
    Ok((ids, count, bytes))
}

fn free_of_file_work(live: &Live) -> bool {
    !live.backing_up && !live.writing_settings && !live.settings_zip
}

fn run_digest(live: &Live) -> String {
    let process = live.process.as_ref().map(|process| (process.pid(), process.created()));
    canonical_digest(&json!([
        live.run_generation,
        state_name(live.state),
        process,
        live.backing_up,
        live.writing_settings,
        live.settings_zip,
        live.players.len(),
    ]))
}

fn check_config_writable(locked_while_running: bool, force: bool, live: &Live) -> Result<()> {
    if locked_while_running && !force && is_active(live.state) {
        return Err(error(
            ErrorCode::OperationRefused,
            "The server is running and settings are locked; pass force: true to override",
        ));
    }
    if live.state == State::Busy || live.state.is_steam_job() {
        return Err(error(
            ErrorCode::OperationRefused,
            "Wait for the server's current work to finish before editing its mods",
        ));
    }
    Ok(())
}

impl HostApi<'_> {
    fn mods_revision(&self, server: &Server) -> String {
        profiles::revisions(&self.revision_key, server).remove("mods").unwrap_or_default()
    }

    fn mods_view(&self, server: &Server) -> Value {
        json!({
            "profileId": server.endpoint,
            "mods": server.mods,
            "disabledMods": server.disabled_mods,
            "passiveMods": server.passive_mods,
            "devMods": server.dev_mods,
            "modNames": server.mod_names,
            "autoManagedMods": server.auto_managed_mods,
            "cleanModsOnStart": server.clean_mods_on_start,
            "holdEmptyMods": server.hold_empty_mods,
            "resetModsOnRestart": server.reset_mods_on_restart,
            "revision": self.mods_revision(server),
        })
    }

    fn check_base_revision(&self, server: &Server, expected: Option<&str>) -> Result<()> {
        if let Some(expected) = expected {
            let current = self.mods_revision(server);
            if current != expected {
                return Err(error(ErrorCode::RevisionConflict, "Mods changed since editing began").with_fields(["baseRevision"]));
            }
        }
        Ok(())
    }

    pub(super) fn mod_get(&self, engine: &Engine, id: &str) -> Result<(u16, Value)> {
        let id = crate::web::decoded(id);
        let (server, _, _) = profiles::snapshot(engine, &id)?;
        Ok((OK, self.mods_view(&server)))
    }

    pub(super) fn mod_add(&self, engine: &Engine, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "mods"], &["baseRevision", "force"])?;
        let ids = parse_mod_ids(&input, "mods")?;
        let base_revision = parse_optional_revision(&input, "baseRevision")?;
        let force = parse_optional_bool(&input, "force")?.unwrap_or(false);
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, request_recorded| {
            let (server, _, _) = profiles::snapshot(engine, &id)?;
            event.operation = "mod_add".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(server.name.clone());
            event.revisions.insert("mods".into(), self.mods_revision(&server));
            event.changed_fields = vec!["mods".into()];
            self.run_job(event, policy, precreated_job, request_recorded, || {
                engine.commit_mod_edit(
                    |config, live| {
                        let locked = config.lock_while_running;
                        let index = config
                            .servers
                            .iter()
                            .position(|s| !id.is_empty() && s.endpoint == id)
                            .ok_or_else(profiles::no_server)?;
                        let entry = live.get(index).ok_or_else(profiles::no_server)?;
                        self.check_base_revision(&config.servers[index], base_revision)?;
                        check_config_writable(locked, force, entry)?;
                        let server = &mut config.servers[index];
                        for mod_id in &ids {
                            server.add_mod(*mod_id);
                        }
                        Ok(self.mods_view(server))
                    },
                    |why| error(ErrorCode::StateUnavailable, why),
                )
            })
            .map_err(ApiFailure::from)
        })
    }

    pub(super) fn mod_remove(&self, engine: &Engine, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId"], &["mods", "all", "baseRevision", "force"])?;
        let mods = input.0.contains_key("mods").then(|| parse_mod_ids(&input, "mods")).transpose()?;
        let all = parse_optional_bool(&input, "all")?.unwrap_or(false);
        if (mods.is_some() && all) || (mods.is_none() && !all) {
            return Err(error(ErrorCode::InvalidRequest, "Supply either mods or all: true").with_fields(["mods", "all"]));
        }
        let base_revision = parse_optional_revision(&input, "baseRevision")?;
        let force = parse_optional_bool(&input, "force")?.unwrap_or(false);
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, request_recorded| {
            let (server, _, _) = profiles::snapshot(engine, &id)?;
            event.operation = "mod_remove".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(server.name.clone());
            event.revisions.insert("mods".into(), self.mods_revision(&server));
            event.changed_fields = vec!["mods".into()];
            self.run_job(event, policy, precreated_job, request_recorded, || {
                engine.commit_mod_edit(
                    |config, live| {
                        let locked = config.lock_while_running;
                        let index = config
                            .servers
                            .iter()
                            .position(|s| !id.is_empty() && s.endpoint == id)
                            .ok_or_else(profiles::no_server)?;
                        let entry = live.get(index).ok_or_else(profiles::no_server)?;
                        self.check_base_revision(&config.servers[index], base_revision)?;
                        check_config_writable(locked, force, entry)?;
                        let server = &mut config.servers[index];
                        if all {
                            server.mods.clear();
                            server.disabled_mods.clear();
                            server.passive_mods.clear();
                            server.dev_mods.clear();
                        } else if let Some(ids) = &mods {
                            for mod_id in ids {
                                server.remove_mod(*mod_id);
                            }
                        }
                        Ok(self.mods_view(server))
                    },
                    |why| error(ErrorCode::StateUnavailable, why),
                )
            })
            .map_err(ApiFailure::from)
        })
    }

    pub(super) fn mod_update(&self, engine: &Engine, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(
            body,
            &["hostId", "requestId"],
            &[
                "baseRevision",
                "force",
                "set",
                "order",
                "syncTargets",
                "replace",
                "autoManagedMods",
                "cleanModsOnStart",
                "holdEmptyMods",
                "resetModsOnRestart",
            ],
        )?;
        let base_revision = parse_optional_revision(&input, "baseRevision")?;
        let force = parse_optional_bool(&input, "force")?.unwrap_or(false);
        let set = input.0.get("set").map(parse_flag_patch).transpose()?;
        let order = input.0.contains_key("order").then(|| parse_mod_ids(&input, "order")).transpose()?;
        if let Some(ids) = &order {
            let unique: HashSet<u64> = ids.iter().copied().collect();
            if unique.len() != ids.len() {
                return Err(invalid_field("order", "Order must not contain duplicate mod IDs"));
            }
        }
        let sync_targets = parse_sync_targets(&input)?;
        let replace = parse_optional_bool(&input, "replace")?;
        if replace.is_some() && sync_targets.is_none() {
            return Err(invalid_field("replace", "replace requires syncTargets"));
        }
        let auto_managed = parse_optional_bool(&input, "autoManagedMods")?;
        let clean_on_start = parse_optional_bool(&input, "cleanModsOnStart")?;
        let hold_empty = parse_optional_bool(&input, "holdEmptyMods")?;
        if hold_empty.is_some() && !caller.allows_check_permission(crate::checks::Permission::Configure) {
            return Err(error(
                ErrorCode::PermissionRequired,
                "Changing the empty mod hold requires configuration permission",
            ));
        }
        if hold_empty.is_some() {
            if base_revision.is_none() {
                return Err(invalid_field(
                    "baseRevision",
                    "Review the current mod settings before changing the empty mod hold",
                ));
            }
            if force {
                return Err(invalid_field("force", "The empty mod hold cannot override a running server lock"));
            }
        }
        let reset_on_restart = parse_optional_bool(&input, "resetModsOnRestart")?;
        let has_config_edit = set.is_some()
            || order.is_some()
            || auto_managed.is_some()
            || clean_on_start.is_some()
            || reset_on_restart.is_some()
            || hold_empty.is_some();
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, request_recorded| {
            let (server, _, _) = profiles::snapshot(engine, &id)?;
            event.operation = "mod_update".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(server.name.clone());
            event.revisions.insert("mods".into(), self.mods_revision(&server));
            if has_config_edit {
                event.changed_fields.push("mods".into());
            }
            self.run_job(event, policy, precreated_job, request_recorded, || {
                engine.commit_mod_edit(
                    |config, live| {
                        let index = config
                            .servers
                            .iter()
                            .position(|s| !id.is_empty() && s.endpoint == id)
                            .ok_or_else(profiles::no_server)?;
                        self.check_base_revision(&config.servers[index], base_revision)?;
                        if has_config_edit {
                            if hold_empty.is_some() && caller.tool_controls && !crate::ipc::controls(&config.servers[index]) {
                                return Err(error(ErrorCode::PermissionRequired, "This server does not allow mod changes"));
                            }
                            let entry = live.get(index).ok_or_else(profiles::no_server)?;
                            check_config_writable(config.lock_while_running, force, entry)?;
                            let server = &mut config.servers[index];
                            if let Some(ids) = &order {
                                let existing: HashSet<u64> = server.mods.iter().copied().collect();
                                let proposed: HashSet<u64> = ids.iter().copied().collect();
                                if ids.len() != server.mods.len() || existing != proposed {
                                    return Err(invalid_field("order", "Order must list the exact set of configured mod IDs"));
                                }
                            }
                            if let Some(patch) = &set {
                                if !server.mods.contains(&patch.id) {
                                    return Err(invalid_field("set.id", "That mod is not configured on this server"));
                                }
                            }
                            if let Some(ids) = &order {
                                server.mods = ids.clone();
                            }
                            if let Some(patch) = &set {
                                if let Some(disabled) = patch.disabled {
                                    Server::set_mod_flag(&server.mods, &mut server.disabled_mods, patch.id, disabled);
                                }
                                if let Some(passive) = patch.passive {
                                    Server::set_mod_flag(&server.mods, &mut server.passive_mods, patch.id, passive);
                                }
                                if let Some(dev) = patch.dev {
                                    Server::set_mod_flag(&server.mods, &mut server.dev_mods, patch.id, dev);
                                }
                            }
                            if let Some(value) = auto_managed {
                                server.auto_managed_mods = value;
                            }
                            if let Some(value) = clean_on_start {
                                server.clean_mods_on_start = value;
                            }
                            if let Some(value) = hold_empty {
                                server.hold_empty_mods = value;
                            }
                            if let Some(value) = reset_on_restart {
                                server.reset_mods_on_restart = value;
                            }
                        }
                        let mut reply = self.mods_view(&config.servers[index]);
                        if let Some(targets) = &sync_targets {
                            if !config.servers[index].mods.iter().any(|id| *id > 0) {
                                return Err(error(
                                    ErrorCode::OperationRefused,
                                    "The source has no mods. Use Remove all on the destination to clear its list.",
                                ));
                            }
                            let (changed, unchanged, skipped) =
                                Engine::sync_mod_lists_in(config, live, &id, targets, None, force, replace.unwrap_or(false));
                            reply["synced"] = json!(changed);
                            reply["changed"] = json!(changed);
                            reply["processed"] = json!(changed + unchanged);
                            reply["unchanged"] = json!(unchanged);
                            reply["skipped"] = json!(skipped);
                        } else if !has_config_edit {
                            let entry = live.get_mut(index).ok_or_else(profiles::no_server)?;
                            entry.next_mod_check = Some(Instant::now());
                            reply["updateCheckScheduled"] = json!(true);
                        }
                        Ok(reply)
                    },
                    |why| error(ErrorCode::StateUnavailable, why),
                )
            })
            .map_err(ApiFailure::from)
        })
    }

    pub(super) fn mod_copy(&self, engine: &Engine, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(
            body,
            &["hostId", "targetProfileId"],
            &[
                "requestId",
                "replace",
                "includePassive",
                "includeDisabled",
                "includeDev",
                "preview",
                "baseRevision",
                "copyRevision",
                "force",
            ],
        )?;
        let target_id = input.text("targetProfileId")?;
        validate_host_path_arg("targetProfileId", target_id)?;
        if target_id.trim().is_empty() {
            return Err(invalid_field("targetProfileId", "targetProfileId must not be empty"));
        }
        let id = crate::web::decoded(id);
        if target_id == id {
            return Err(invalid_field("targetProfileId", "Cannot copy mods from a profile onto itself"));
        }
        let options = ModCopyOptions {
            replace: parse_optional_bool(&input, "replace")?.unwrap_or(false),
            include_passive: parse_optional_bool(&input, "includePassive")?.unwrap_or(true),
            include_disabled: parse_optional_bool(&input, "includeDisabled")?.unwrap_or(true),
            include_dev: parse_optional_bool(&input, "includeDev")?.unwrap_or(true),
        };
        let preview_only = parse_optional_bool(&input, "preview")?.unwrap_or(false);
        let base_revision = parse_optional_revision(&input, "baseRevision")?;
        let copy_revision = parse_optional_revision(&input, "copyRevision")?;
        let force = parse_optional_bool(&input, "force")?.unwrap_or(false);
        let check_access = |source: &Server, target: &Server| {
            if caller.tool_controls {
                if !crate::ipc::visible(source) || !crate::ipc::visible(target) {
                    return Err(profiles::no_server());
                }
                if !crate::ipc::controls(target) {
                    return Err(error(ErrorCode::PermissionRequired, "The target server does not allow mod changes"));
                }
            }
            Ok(())
        };

        if preview_only {
            self.check_host(&input)?;
            let (source, _, _) = profiles::snapshot(engine, &id)?;
            let (target, target_state, _) = profiles::snapshot(engine, target_id)?;
            check_access(&source, &target)?;
            let preview = crate::mods::preview_mod_copy(&source, &target, options);
            let mut response = mod_copy_preview_json(&id, target_id, &self.mods_revision(&target), is_active(target_state), &preview);
            response["sourceRevision"] = json!(self.mods_revision(&source));
            response["copyRevision"] = json!(crate::mods::mod_copy_revision(&source, &target, options));
            return Ok((OK, response));
        }

        let _ = input.request_id()?;
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, request_recorded| {
            let (source, _, _) = profiles::snapshot(engine, &id)?;
            let (target_before, _, _) = profiles::snapshot(engine, target_id)?;
            check_access(&source, &target_before)?;
            event.operation = "mod_copy".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(source.name.clone());
            event.target = Some(target_id.to_owned());
            event.revisions.insert("mods".into(), self.mods_revision(&target_before));
            event.changed_fields = vec!["mods".into()];
            self.run_job(event, policy, precreated_job, request_recorded, || {
                let result = engine
                    .copy_mods_between_checked(&id, target_id, force.then_some(target_id), options, |source, target| {
                        check_access(source, target)?;
                        self.check_base_revision(target, base_revision)?;
                        if let Some(expected) = copy_revision {
                            if expected != crate::mods::mod_copy_revision(source, target, options) {
                                return Err(error(
                                    ErrorCode::RevisionConflict,
                                    "Mods or filters changed. Review a fresh copy preview before applying.",
                                )
                                .with_fields(["copyRevision"]));
                            }
                        } else if options.replace {
                            return Err(error(
                                ErrorCode::OperationRefused,
                                "Preview the replacement first and submit its copyRevision to confirm.",
                            )
                            .with_fields(["copyRevision"]));
                        }
                        Ok(())
                    })
                    .map_err(|err| match err {
                        ModCopyCheckedError::NotFound => profiles::no_server(),
                        ModCopyCheckedError::Check(host_err) => host_err,
                        ModCopyCheckedError::Refused(why) => error(ErrorCode::OperationRefused, why),
                        ModCopyCheckedError::SaveFailed(why) => error(ErrorCode::StateUnavailable, why),
                    })?;
                let (updated, _, _) = profiles::snapshot(engine, target_id)?;
                let mut reply = self.mods_view(&updated);
                reply["sourceProfileId"] = json!(id);
                reply["targetProfileId"] = json!(target_id);
                reply["added"] = json!(result.added);
                reply["kept"] = json!(result.kept);
                reply["removed"] = json!(result.removed);
                reply["skipped"] = json!(result.skipped);
                reply["changed"] = json!(result.changed);
                reply["targetRunning"] = json!(result.target_running);
                reply["summary"] = json!(result.summary(options.replace));
                Ok(reply)
            })
            .map_err(ApiFailure::from)
        })
    }

    pub(super) fn mod_import(&self, engine: &Arc<Engine>, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(
            body,
            &["hostId"],
            &[
                "requestId",
                "listFile",
                "folder",
                "replace",
                "copyFiles",
                "preview",
                "baseRevision",
                "force",
            ],
        )?;
        let list_file = input.0.contains_key("listFile").then(|| input.text("listFile")).transpose()?;
        let folder = input.0.contains_key("folder").then(|| input.text("folder")).transpose()?;
        let source_path = match (list_file, folder) {
            (Some(raw), None) => (true, validate_import_path("listFile", raw)?),
            (None, Some(raw)) => (false, validate_import_path("folder", raw)?),
            _ => {
                return Err(error(ErrorCode::InvalidRequest, "Supply exactly one of listFile or folder").with_fields(["listFile", "folder"]))
            }
        };
        let replace = parse_optional_bool(&input, "replace")?.unwrap_or(false);
        let copy_files = parse_optional_bool(&input, "copyFiles")?.unwrap_or(false);
        let preview_only = parse_optional_bool(&input, "preview")?.unwrap_or(false);
        let base_revision = parse_optional_revision(&input, "baseRevision")?;
        let force = parse_optional_bool(&input, "force")?.unwrap_or(false);
        if copy_files && source_path.0 {
            return Err(invalid_field("copyFiles", "copyFiles is only valid when importing from a folder"));
        }
        if !caller.allows_host_changes() {
            return Ok((
                403,
                json!({"error": "permission_required", "message": "Importing mods from host paths requires the host permission", "fields": []}),
            ));
        }
        #[cfg(target_os = "linux")]
        if copy_files && !caller.allows(super::operators::Set::Files) {
            return Ok((
                403,
                json!({"error": "permission_required", "message": "Copying mod files requires the files permission", "fields": []}),
            ));
        }

        let make_source = || {
            if source_path.0 {
                ModImportSource::ListFile(source_path.1.clone())
            } else {
                ModImportSource::Folder(source_path.1.clone())
            }
        };
        let id = crate::web::decoded(id);

        if preview_only {
            self.check_host(&input)?;
            let (server, _, _) = profiles::snapshot(engine, &id)?;
            let preview = run_import_preview(engine, &id, make_source())?;
            return Ok((
                OK,
                import_preview_json(
                    &id,
                    &self.mods_revision(&server),
                    &preview.list,
                    &preview.marks,
                    preview.source.is_some(),
                ),
            ));
        }

        let _ = input.request_id()?;
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, request_recorded| {
            let (server, _, _) = profiles::snapshot(engine, &id)?;
            event.operation = "mod_import".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(server.name.clone());
            event.revisions.insert("mods".into(), self.mods_revision(&server));
            event.changed_fields = vec!["mods".into()];
            let prepare_import = || -> Result<(crate::mods::ModImportPreview, usize)> {
                {
                    let config = engine.config();
                    let live = engine.live();
                    let index = config
                        .servers
                        .iter()
                        .position(|s| !id.is_empty() && s.endpoint == id)
                        .ok_or_else(profiles::no_server)?;
                    let entry = live.get(index).ok_or_else(profiles::no_server)?;
                    self.check_base_revision(&config.servers[index], base_revision)?;
                    if copy_files {
                        if entry.state != State::Stopped || !free_of_file_work(entry) {
                            return Err(error(
                                ErrorCode::OperationRefused,
                                "Stop the server and wait for its backup or current task to finish first",
                            ));
                        }
                    } else {
                        check_config_writable(config.lock_while_running, force, entry)?;
                    }
                }
                let preview = run_import_preview(engine, &id, make_source())?;
                if preview.list.is_empty() {
                    return Err(invalid_field(
                        if source_path.0 { "listFile" } else { "folder" },
                        "No valid mod IDs were found in the import source",
                    ));
                }
                {
                    let (server, _, _) = profiles::snapshot(engine, &id)?;
                    self.check_base_revision(&server, base_revision)?;
                }
                let imported_count = preview.list.len();
                Ok((preview, imported_count))
            };
            if copy_files {
                self.run_reported_job(event, policy, precreated_job, request_recorded, |done| {
                    let (preview, imported_count) = prepare_import()?;
                    let root = preview
                        .source
                        .ok_or_else(|| invalid_field("copyFiles", "Folder import is required to copy files"))?;
                    let handle = engine
                        .import_mod_files(&id, root, preview.list, replace)
                        .map_err(|why| error(ErrorCode::OperationRefused, why))?;
                    std::thread::spawn(move || {
                        let ok = matches!(handle.join(), Ok(Ok(_)));
                        let _ = done.send(ok);
                    });
                    let (current, _, _) = profiles::snapshot(engine, &id)?;
                    let mut reply = self.mods_view(&current);
                    reply["importedCount"] = json!(imported_count);
                    reply["copiedFiles"] = json!(true);
                    reply["result"] = json!("copying");
                    Ok(reply)
                })
                .map_err(ApiFailure::from)
            } else {
                self.run_job(event, policy, precreated_job, request_recorded, || {
                    let (preview, imported_count) = prepare_import()?;
                    let handle = engine
                        .import_mod_list(&id, force.then_some(id.as_str()), preview.list, preview.marks, replace, None)
                        .map_err(|why| error(ErrorCode::OperationRefused, why))?;
                    let outcome = handle
                        .join()
                        .map_err(|_| error(ErrorCode::OperationRefused, "Mod import stopped unexpectedly"))?;
                    outcome.map_err(|why| error(ErrorCode::OperationRefused, why))?;
                    let (updated, _, _) = profiles::snapshot(engine, &id)?;
                    let mut reply = self.mods_view(&updated);
                    reply["importedCount"] = json!(imported_count);
                    reply["copiedFiles"] = json!(false);
                    Ok(reply)
                })
                .map_err(ApiFailure::from)
            }
        })
    }

    fn destructive_snapshot(&self, engine: &Engine, id: &str, kind: DestructiveModKind) -> Result<(Value, BTreeMap<String, String>)> {
        let (server, state, players, run) = {
            let config = engine.config();
            let live = engine.live();
            let (server, live) = config
                .servers
                .iter()
                .zip(live.iter())
                .find(|(server, _)| !id.is_empty() && server.endpoint == id)
                .ok_or_else(profiles::no_server)?;
            if live.state != State::Stopped || !free_of_file_work(live) {
                return Err(error(
                    ErrorCode::OperationRefused,
                    "Stop the server and wait for its backup or current task to finish first",
                ));
            }
            (server.clone(), live.state, live.players.len(), run_digest(live))
        };
        if server.folder.trim().is_empty() || !Path::new(&server.folder).is_absolute() {
            return Err(error(ErrorCode::OperationRefused, "This server has no full folder path set"));
        }
        let others = sibling_needed_mods(engine, &server);
        let mods_dir = server.mods_dir();
        let target = match kind {
            DestructiveModKind::Clean => {
                let keep = crate::mods::needed_mods(&server);
                let (unused_ids, count, bytes) =
                    scan_mod_folders(&mods_dir, |mod_id| !keep.contains(&mod_id) && !others.contains(&mod_id))?;
                json!({
                    "profileId": server.endpoint,
                    "name": server.name,
                    "state": state_name(state),
                    "playersOnline": players,
                    "modsDir": mods_dir.to_string_lossy(),
                    "unusedModIds": unused_ids,
                    "folderCount": count,
                    "sizeBytes": bytes,
                    "backup": null,
                })
            }
            DestructiveModKind::Reset => {
                let (managed, _) = crate::launch::managed_mods(&crate::launch::arguments(&server)).ok_or_else(|| {
                    error(
                        ErrorCode::OperationRefused,
                        "This server's launch options don't let it fetch mods, so the files wouldn't come back",
                    )
                })?;
                let (reset_ids, count, bytes) =
                    scan_mod_folders(&mods_dir, |mod_id| managed.contains(&mod_id) && !others.contains(&mod_id))?;
                json!({
                    "profileId": server.endpoint,
                    "name": server.name,
                    "state": state_name(state),
                    "playersOnline": players,
                    "modsDir": mods_dir.to_string_lossy(),
                    "resetModIds": reset_ids,
                    "folderCount": count,
                    "sizeBytes": bytes,
                    "backup": null,
                })
            }
            DestructiveModKind::DeleteCache => {
                let (cached_ids, count, mut bytes) = scan_mod_folders(&mods_dir, |mod_id| !others.contains(&mod_id))?;
                let temp = mods_dir.join(".temp");
                let has_temp = fs::symlink_metadata(&temp).is_ok();
                if has_temp {
                    bytes = bytes.saturating_add(crate::process::folder_size(&temp));
                }
                json!({
                    "profileId": server.endpoint,
                    "name": server.name,
                    "state": state_name(state),
                    "playersOnline": players,
                    "modsDir": mods_dir.to_string_lossy(),
                    "cachedModIds": cached_ids,
                    "folderCount": count,
                    "hasTemp": has_temp,
                    "sizeBytes": bytes,
                    "backup": null,
                })
            }
        };
        let mut revisions = profiles::revisions(&self.revision_key, &server);
        revisions.insert("run".into(), run);
        Ok((target, revisions))
    }

    pub(super) fn mod_destructive_preview(
        &self,
        engine: &Engine,
        id: &str,
        body: &str,
        caller: &Caller,
        kind: DestructiveModKind,
    ) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId"], &[])?;
        self.check_host(&input)?;
        let id = crate::web::decoded(id);
        let (target, revisions) = self.destructive_snapshot(engine, &id, kind)?;
        let warning = match kind {
            DestructiveModKind::Clean => "Unused mod folders will be deleted from disk",
            DestructiveModKind::Reset => "Downloaded mod files for this server will be deleted and re-downloaded on next start",
            DestructiveModKind::DeleteCache => "Cached mod files for this server will be deleted from disk",
        };
        let plan = lock(&self.plans).preview(
            &caller.id,
            &self.host_id,
            kind.plan_operation(),
            target,
            revisions,
            vec![warning.into()],
        );
        Ok((OK, json!({"plan": plan})))
    }

    pub(super) fn mod_destructive_execute(
        &self,
        engine: &Engine,
        (id, path, body): (&str, &str, &str),
        caller: &Caller,
        kind: DestructiveModKind,
        unavailable: Option<HostError>,
    ) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "planId"], &[])?;
        let plan_id = input.text("planId")?.to_owned();
        let id = crate::web::decoded(id);
        let policy = kind.policy();
        let work = |event: &mut AuditEvent, precreated_job: Option<String>, request_recorded: bool| {
            let preview = lock(&self.plans).claim(&plan_id, &caller.id, &self.host_id, kind.plan_operation())?;
            let (target, current_revisions) = self
                .destructive_snapshot(engine, &id, kind)
                .map_err(|why| error(ErrorCode::PlanStale, why.message))?;
            if preview.targets != target || preview.revisions != current_revisions {
                return Err(error(ErrorCode::PlanStale, "The profile, its mods, or its running state changed").into());
            }
            let revisions = preview.revisions;
            let (_, name) = profiles::find(engine, &id)?;
            event.operation = kind.audit_operation().into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(name);
            event.target = Some(plan_id.clone());
            event.revisions.clone_from(&revisions);
            self.run_job(event, policy, precreated_job, request_recorded, || {
                let (_index, server, _guard) = self.acquire_mod_busy(engine, &id, kind.job_label(), &revisions)?;
                match kind {
                    DestructiveModKind::Clean => {
                        let cleaned = engine
                            .on_install_mods_as(&id, |others| crate::mods::clean_folder(&server, others))
                            .and_then(|done| done)
                            .map_err(|why| error(ErrorCode::OperationRefused, why))?;
                        let removed: Vec<String> = cleaned.removed.iter().map(|p| p.display().to_string()).collect();
                        Ok(json!({
                            "profileId": id,
                            "removedCount": cleaned.removed.len(),
                            "removed": removed,
                            "failedCount": cleaned.failures.len(),
                        }))
                    }
                    DestructiveModKind::Reset => {
                        let (removed, failed) = engine
                            .on_install_mods_as(&id, |others| crate::mods::reset_all(&server, others))
                            .and_then(|done| done)
                            .map_err(|why| error(ErrorCode::OperationRefused, why))?;
                        Ok(json!({
                            "profileId": id,
                            "removedCount": removed,
                            "failedCount": failed,
                        }))
                    }
                    DestructiveModKind::DeleteCache => {
                        let (removed, failed, temp_removed) = engine
                            .on_install_mods_as(&id, |others| {
                                let (removed, failed) = crate::mods::remove_all(&server, others)?;
                                let temp = server.mods_dir().join(".temp");
                                let mut temp_removed = false;
                                let mut temp_failed = 0usize;
                                if let Ok(meta) = fs::symlink_metadata(&temp) {
                                    if !meta.file_type().is_symlink()
                                        && !crate::paths::is_reparse(&meta)
                                        && crate::paths::ensure_inside(&temp, Path::new(&server.folder)).is_ok()
                                    {
                                        match fs::remove_dir_all(&temp) {
                                            Ok(()) => temp_removed = true,
                                            Err(_) => temp_failed = 1,
                                        }
                                    }
                                }
                                Ok::<_, String>((removed, failed + temp_failed, temp_removed))
                            })
                            .and_then(|done| done)
                            .map_err(|why| error(ErrorCode::OperationRefused, why))?;
                        Ok(json!({
                            "profileId": id,
                            "removedCount": removed,
                            "failedCount": failed,
                            "tempRemoved": temp_removed,
                        }))
                    }
                }
            })
            .map_err(ApiFailure::from)
        };
        if let Some(why) = unavailable {
            self.check_host(&input)?;
            let mut event = self.request_event(input.request_id()?, caller);
            log::error!("Host state unavailable for {}: {why}", kind.audit_operation());
            return match work(&mut event, None, false) {
                Ok(value) => Ok((ACCEPTED, value)),
                Err(failure) => Ok(failure.into_reply()),
            };
        }
        self.mutate_with_job(engine, &input, caller, path, policy, work)
    }

    fn acquire_mod_busy<'e>(
        &self,
        engine: &'e Engine,
        id: &str,
        label: &str,
        expected_revisions: &BTreeMap<String, String>,
    ) -> Result<(usize, Server, BusyGuard<'e>)> {
        let config = engine.config();
        let mut live = engine.live();
        let index = config
            .servers
            .iter()
            .position(|s| !id.is_empty() && s.endpoint == id)
            .ok_or_else(profiles::no_server)?;
        let server = &config.servers[index];
        let entry = live.get_mut(index).ok_or_else(profiles::no_server)?;
        if entry.state != State::Stopped || !free_of_file_work(entry) {
            return Err(error(ErrorCode::PlanStale, "The server is no longer stopped and idle"));
        }
        let mut current = profiles::revisions(&self.revision_key, server);
        current.insert("run".into(), run_digest(entry));
        if &current != expected_revisions {
            return Err(error(ErrorCode::PlanStale, "The profile, its mods, or its running state changed"));
        }
        entry.state = State::Busy;
        entry.job = Some(crate::engine::Job::new(label));
        Ok((
            index,
            server.clone(),
            BusyGuard {
                engine,
                endpoint: id.to_owned(),
            },
        ))
    }
}

fn run_import_preview(engine: &Arc<Engine>, id: &str, source: ModImportSource) -> Result<crate::mods::ModImportPreview> {
    let rx = engine
        .preview_mod_import(id, source)
        .map_err(|why| error(ErrorCode::OperationRefused, why))?;
    rx.recv_timeout(IMPORT_PREVIEW_TIMEOUT)
        .map_err(|_| error(ErrorCode::OperationRefused, "Timed out reading the mod import source"))?
        .map_err(|why| error(ErrorCode::InvalidRequest, why))
}

fn import_preview_json(id: &str, revision: &str, list: &[(u64, String)], marks: &ModMarks, has_files: bool) -> Value {
    let mut disabled: Vec<u64> = marks.off.iter().copied().collect();
    let mut passive: Vec<u64> = marks.passive.iter().copied().collect();
    let mut dev: Vec<u64> = marks.dev.iter().copied().collect();
    disabled.sort_unstable();
    passive.sort_unstable();
    dev.sort_unstable();
    let mods: Vec<Value> = list.iter().map(|(mod_id, name)| json!({"id": mod_id, "name": name})).collect();
    json!({
        "preview": true,
        "profileId": id,
        "mods": mods,
        "marks": {
            "disabled": disabled,
            "passive": passive,
            "dev": dev,
        },
        "hasFiles": has_files,
        "revision": revision,
    })
}

fn mod_copy_item_json(item: &ModCopyItem) -> Value {
    json!({
        "id": item.id,
        "name": item.name,
        "disabled": item.disabled,
        "passive": item.passive,
        "dev": item.dev,
    })
}

fn mod_copy_preview_json(source_id: &str, target_id: &str, target_revision: &str, target_running: bool, preview: &ModCopyPreview) -> Value {
    json!({
        "preview": true,
        "sourceProfileId": source_id,
        "targetProfileId": target_id,
        "targetRevision": target_revision,
        "targetRunning": target_running,
        "selectedCount": preview.selected_count,
        "wouldChange": preview.would_change,
        "added": preview.added.iter().map(mod_copy_item_json).collect::<Vec<_>>(),
        "kept": preview.kept.iter().map(mod_copy_item_json).collect::<Vec<_>>(),
        "removed": preview.removed.iter().map(mod_copy_item_json).collect::<Vec<_>>(),
        "skipped": preview.skipped.iter().map(mod_copy_item_json).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
    };

    use serde_json::{json, Value};

    use super::super::{dispatch_at, identity, lock, HostApi, Reply};
    use crate::{
        config::{Config, Server},
        engine::{Engine, State},
        host::{TestClock, TestRandom},
        paths::own_dir,
    };

    const AUTH: &str = "Bearer synthetic-mods-one";
    const OTHER: &str = "Bearer synthetic-mods-two";
    const HOST_ID: &str = "fixture-host";
    const BASE: &str = "/api/host/1";

    fn server_with_folder(name: &str, id: &str, folder: &Path) -> Server {
        Server {
            name: name.into(),
            endpoint: id.into(),
            folder: folder.to_string_lossy().into_owned(),
            ..Server::default()
        }
    }

    fn engine_with(servers: Vec<Server>, no_save: bool) -> Arc<Engine> {
        Engine::new(
            Config {
                servers,
                no_save,
                ..Config::default()
            },
            false,
        )
    }

    fn fixture_with(servers: Vec<Server>, test: impl FnOnce(&HostApi<'_>, &Arc<Engine>, &TestClock, &Path)) {
        let dir = own_dir("host-api-mods");
        let clock = Arc::new(TestClock::new(1_000));
        let random = TestRandom::new(37);
        let api = HostApi::open_with_key(&dir, HOST_ID.to_string(), b"fixture", &clock, &random, 8).unwrap();
        let engine = engine_with(servers, true);
        test(&api, &engine, &clock, &dir);
    }

    fn call(api: &HostApi<'_>, engine: &Arc<Engine>, path: &str, body: Value) -> Reply {
        request(api, engine, path, body, AUTH)
    }

    fn request(api: &HostApi<'_>, engine: &Arc<Engine>, path: &str, body: Value, auth: &str) -> Reply {
        if body.is_null() {
            api.dispatch(engine, "GET", &format!("{BASE}{path}"), "", auth, None)
        } else {
            api.dispatch(engine, "POST", &format!("{BASE}{path}"), &body.to_string(), auth, None)
        }
    }

    fn expect(reply: Reply, status: &str) -> Value {
        assert_eq!(reply.0, status, "{}", reply.1);
        reply.1
    }

    fn expect_error(reply: Reply, status: &str, code: &str) -> Value {
        let body = expect(reply, status);
        assert_eq!(body["error"], code, "{body}");
        assert!(body["message"].is_string());
        assert!(body["fields"].is_array());
        body
    }

    fn write_mod_folder(server: &Server, folder_name: &str, bytes: &[u8]) -> PathBuf {
        let dir = server.mods_dir().join(folder_name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("mod.pak"), bytes).unwrap();
        dir
    }

    fn write_library(server: &Server, entries: Value) {
        let path = crate::mods::library_path(server);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, serde_json::to_vec(&json!({"installedMods": entries})).unwrap()).unwrap();
    }

    #[test]
    fn mods_capabilities_advertise_all_mod_operations() {
        let folder = own_dir("host-mods-caps");
        fixture_with(vec![server_with_folder("Island", "srv-a", &folder)], |api, engine, _, _| {
            let caps = expect(api.dispatch(engine, "GET", "/api/host/capabilities", "", AUTH, None), "200 OK");
            for op in [
                "mods",
                "modAdd",
                "modRemove",
                "modUpdate",
                "modCopy",
                "modCopyRevision",
                "modImport",
                "modClean",
                "modReset",
                "modDeleteCache",
            ] {
                assert_eq!(caps["operations"][op], 1, "missing capability {op}: {caps}");
            }
        });
    }

    #[test]
    fn mods_resolve_by_stable_id_across_reordering_and_reject_missing() {
        let root = own_dir("host-mods-stable-id");
        let a = server_with_folder("Alpha", "id-alpha", &root.join("alpha"));
        let b = server_with_folder("Beta", "id-beta", &root.join("beta"));
        fixture_with(vec![a, b], |api, engine, _, _| {
            // Move Beta from index 1 to index 0 by swapping in config and live.
            {
                let mut config = engine.config();
                let mut live = engine.live();
                config.servers.swap(0, 1);
                live.swap(0, 1);
            }
            let added = expect(
                call(
                    api,
                    engine,
                    "/profiles/id-beta/mods/add",
                    json!({"hostId": HOST_ID, "requestId": "add-beta", "mods": [929420]}),
                ),
                "202 Accepted",
            );
            assert_eq!(added["profileId"], "id-beta");
            assert_eq!(added["mods"], json!([929420]));
            assert!(added["jobId"].is_string());

            let alpha = expect(call(api, engine, "/profiles/id-alpha/mods", Value::Null), "200 OK");
            assert_eq!(alpha["mods"], json!([]));
            let beta = expect(call(api, engine, "/profiles/id-beta/mods", Value::Null), "200 OK");
            assert_eq!(beta["mods"], json!([929420]));

            expect_error(
                call(api, engine, "/profiles/0/mods", Value::Null),
                "404 Not Found",
                "server_not_found",
            );
            expect_error(
                call(
                    api,
                    engine,
                    "/profiles/missing-id/mods/add",
                    json!({"hostId": HOST_ID, "requestId": "add-missing", "mods": [123]}),
                ),
                "404 Not Found",
                "server_not_found",
            );
        });
    }

    #[test]
    fn mods_add_remove_and_update_detect_stale_base_revision() {
        let root = own_dir("host-mods-revisions");
        let mut s = server_with_folder("Island", "srv-a", &root.join("a"));
        s.mod_names.insert(100, "First".into());
        s.mods = vec![100];
        let b = server_with_folder("Scorched", "srv-b", &root.join("b"));
        fixture_with(vec![s, b], |api, engine, _, _| {
            let initial = expect(call(api, engine, "/profiles/srv-a/mods", Value::Null), "200 OK");
            assert_eq!(initial["mods"], json!([100]));
            assert_eq!(initial["disabledMods"], json!([]));
            assert_eq!(initial["passiveMods"], json!([]));
            assert_eq!(initial["devMods"], json!([]));
            assert_eq!(initial["modNames"]["100"], "First");
            assert_eq!(initial["autoManagedMods"], true);
            assert_eq!(initial["cleanModsOnStart"], false);
            assert_eq!(initial["holdEmptyMods"], false);
            assert_eq!(initial["resetModsOnRestart"], false);
            let rev0 = initial["revision"].as_str().unwrap().to_owned();
            assert_eq!(rev0.len(), 64);

            // Valid add with matching baseRevision.
            let added = expect(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/mods/add",
                    json!({"hostId": HOST_ID, "requestId": "add-1", "mods": [200, 300], "baseRevision": rev0}),
                ),
                "202 Accepted",
            );
            assert_eq!(added["mods"], json!([100, 200, 300]));
            let rev1 = added["revision"].as_str().unwrap().to_owned();
            assert_ne!(rev1, rev0);

            // Stale baseRevision -> 409 revision_conflict.
            let conflict = expect_error(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/mods/add",
                    json!({"hostId": HOST_ID, "requestId": "add-stale", "mods": [400], "baseRevision": rev0}),
                ),
                "409 Conflict",
                "revision_conflict",
            );
            assert_eq!(conflict["fields"], json!(["baseRevision"]));

            for (body, field) in [
                (
                    json!({"hostId": HOST_ID, "requestId": "hold-unreviewed", "holdEmptyMods": true}),
                    "baseRevision",
                ),
                (
                    json!({"hostId": HOST_ID, "requestId": "hold-force", "holdEmptyMods": true, "baseRevision": rev1, "force": true}),
                    "force",
                ),
            ] {
                let refused = expect(call(api, engine, "/profiles/srv-a/mods/update", body), "400 Bad Request");
                assert_eq!(refused["fields"], json!([field]));
            }

            // Toggle disable + reorder via mods/update.
            let updated = expect(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/mods/update",
                    json!({
                        "hostId": HOST_ID,
                        "requestId": "upd-1",
                        "holdEmptyMods": true,
                        "baseRevision": rev1,
                        "set": {"id": 200, "disabled": true, "passive": true},
                        "order": [300, 200, 100]
                    }),
                ),
                "202 Accepted",
            );
            assert_eq!(updated["mods"], json!([300, 200, 100]));
            assert_eq!(updated["holdEmptyMods"], true);
            assert_eq!(updated["disabledMods"], json!([200]));
            assert_eq!(updated["passiveMods"], json!([200]));
            let rev2 = updated["revision"].as_str().unwrap().to_owned();

            // Sync mod list to srv-b.
            let synced = expect(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/mods/update",
                    json!({"hostId": HOST_ID, "requestId": "sync-1", "syncTargets": ["srv-b"], "replace": true}),
                ),
                "202 Accepted",
            );
            assert_eq!(synced["synced"], 1);
            let target = expect(call(api, engine, "/profiles/srv-b/mods", Value::Null), "200 OK");
            assert_eq!(target["mods"], json!([300, 200, 100]));

            // Bare update triggers mod update check.
            let check = expect(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/mods/update",
                    json!({"hostId": HOST_ID, "requestId": "check-1"}),
                ),
                "202 Accepted",
            );
            assert_eq!(check["updateCheckScheduled"], true);
            assert!(engine.live()[0].next_mod_check.is_some());

            // Running lock enforced unless force: true.
            engine.config().lock_while_running = true;
            engine.live()[0].state = State::Running;
            expect_error(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/mods/remove",
                    json!({"hostId": HOST_ID, "requestId": "rem-locked", "mods": [200]}),
                ),
                "409 Conflict",
                "operation_refused",
            );
            let forced = expect(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/mods/remove",
                    json!({"hostId": HOST_ID, "requestId": "rem-forced", "mods": [200], "baseRevision": rev2, "force": true}),
                ),
                "202 Accepted",
            );
            assert_eq!(forced["mods"], json!([300, 100]));
            assert_eq!(forced["disabledMods"], json!([]));

            // Remove all cleanly.
            let cleared = expect(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/mods/remove",
                    json!({"hostId": HOST_ID, "requestId": "rem-all", "all": true, "force": true}),
                ),
                "202 Accepted",
            );
            assert_eq!(cleared["mods"], json!([]));
        });
    }

    #[test]
    fn mods_import_refuses_traversal_and_nul_at_entry_and_imports_list_and_folder() {
        let root = own_dir("host-mods-import");
        let dest = server_with_folder("Dest", "srv-dest", &root.join("dest"));
        fs::create_dir_all(dest.mods_dir()).unwrap();
        let list_file = root.join("mods.json");
        fs::write(
            &list_file,
            r#"[{"Id":"929420","Name":"Spyglass","Off":true},{"Id":"1799095","Name":"WAK","Passive":true}]"#,
        )
        .unwrap();

        let source_srv = server_with_folder("Source", "srv-src", &root.join("source"));
        let source_exe = Path::new(&source_srv.folder)
            .join("ShooterGame")
            .join("Binaries")
            .join("Win64")
            .join("ArkAscendedServer.exe");
        fs::create_dir_all(source_exe.parent().unwrap()).unwrap();
        fs::write(&source_exe, b"stub").unwrap();
        write_mod_folder(&source_srv, "4242_Sample", b"mod-payload");
        write_library(
            &source_srv,
            json!([
                {"details": {"iD": 4242, "name": "Sample"}, "pathOnDisk": "83374/4242_Sample", "installedFile": {"iD": 9}}
            ]),
        );

        let dir = own_dir("host-api-mods-import-state");
        let clock = Arc::new(TestClock::new(1_000));
        let random = TestRandom::new(39);
        let api = HostApi::open_with_key(&dir, HOST_ID.to_string(), b"fixture", &clock, &random, 8).unwrap();
        let engine = engine_with(vec![dest.clone()], false);
        engine.use_test_settings_target(&root.join("config.json"));

        // Traversal and NUL bytes must be refused at API entry even for a nonexistent profile.
        for (field, bad_path) in [
            ("listFile", "/tmp/../etc/passwd"),
            ("listFile", r"C:\mods\..\secret.json"),
            ("listFile", "/tmp/mods.json\0.txt"),
            ("folder", ".."),
            ("folder", "/srv/ark/../other"),
            ("folder", "/srv/ark\0evil"),
        ] {
            let err = expect_error(
                call(
                    &api,
                    &engine,
                    "/profiles/nonexistent-profile/mods/import",
                    json!({"hostId": HOST_ID, "requestId": "bad-path", field: bad_path}),
                ),
                "400 Bad Request",
                "invalid_request",
            );
            assert_eq!(err["fields"], json!([field]), "field={field} path={bad_path:?}");
        }

        // Preview valid list file.
        let preview = expect(
            call(
                &api,
                &engine,
                "/profiles/srv-dest/mods/import",
                json!({"hostId": HOST_ID, "listFile": list_file.to_string_lossy(), "preview": true}),
            ),
            "200 OK",
        );
        assert_eq!(preview["preview"], true);
        assert_eq!(preview["mods"].as_array().unwrap().len(), 2);
        assert_eq!(preview["marks"]["disabled"], json!([929420]));
        assert_eq!(preview["marks"]["passive"], json!([1799095]));

        // Execute list import.
        let imported = expect(
            call(
                &api,
                &engine,
                "/profiles/srv-dest/mods/import",
                json!({
                    "hostId": HOST_ID,
                    "requestId": "import-list-1",
                    "listFile": list_file.to_string_lossy(),
                    "replace": true
                }),
            ),
            "202 Accepted",
        );
        assert!(imported["jobId"].is_string());
        assert_eq!(imported["mods"], json!([929420, 1799095]));
        assert_eq!(imported["disabledMods"], json!([929420]));
        assert_eq!(imported["passiveMods"], json!([1799095]));

        // Execute folder import with copyFiles: true (runs asynchronously as a tracked job).
        let copied = expect(
            call(
                &api,
                &engine,
                "/profiles/srv-dest/mods/import",
                json!({
                    "hostId": HOST_ID,
                    "requestId": "import-folder-1",
                    "folder": source_srv.folder,
                    "copyFiles": true,
                    "replace": false
                }),
            ),
            "202 Accepted",
        );
        let copy_job_id = copied["jobId"].as_str().expect("async copy jobId").to_owned();
        assert_eq!(copied["copiedFiles"], true);
        assert_eq!(copied["result"], "copying");
        let mut finished = false;
        for _ in 0..400 {
            let job = expect(call(&api, &engine, &format!("/jobs/{copy_job_id}"), Value::Null), "200 OK");
            if job["job"]["state"] == "succeeded" {
                finished = true;
                break;
            }
            assert_ne!(job["job"]["state"], "failed", "mod copy job failed: {job}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(finished, "async mod copy job did not finish");
        let after_copy = expect(call(&api, &engine, "/profiles/srv-dest/mods", Value::Null), "200 OK");
        assert_eq!(after_copy["mods"], json!([929420, 1799095, 4242]));
        assert_eq!(
            fs::read(dest.mods_dir().join("4242_Sample").join("mod.pak")).unwrap(),
            b"mod-payload"
        );
    }

    #[test]
    fn mods_destructive_preview_execute_enforces_stale_single_use_expiry_and_caller() {
        let root = own_dir("host-mods-destructive");
        let shared = root.join("shared-install");
        let mut a = server_with_folder("Alpha", "srv-a", &shared);
        a.mods = vec![101];
        a.auto_managed_mods = true;
        let mut sibling = server_with_folder("Sibling", "srv-b", &shared);
        sibling.mods = vec![202];
        let keep_own = write_mod_folder(&a, "101_keep", b"own-mod");
        let keep_sibling = write_mod_folder(&a, "202_sibling", b"sibling-mod");
        let unused = write_mod_folder(&a, "303_unused", b"unused-mod");
        write_library(
            &a,
            json!([
                {"details": {"iD": 101, "name": "Keep"}, "pathOnDisk": "83374/101_keep", "installedFile": {"iD": 1}},
                {"details": {"iD": 202, "name": "Sib"}, "pathOnDisk": "83374/202_sibling", "installedFile": {"iD": 2}},
                {"details": {"iD": 303, "name": "Old"}, "pathOnDisk": "83374/303_unused", "installedFile": {"iD": 3}},
            ]),
        );

        fixture_with(vec![a, sibling], |api, engine, clock, _| {
            // 1. Clean preview -> wrong caller, stale, expired, single-use, then success.
            let plan = expect(
                call(api, engine, "/profiles/srv-a/mods/clean/preview", json!({"hostId": HOST_ID})),
                "200 OK",
            );
            assert_eq!(plan["plan"]["expiresAtMs"], 601_000);
            assert_eq!(plan["plan"]["targets"]["unusedModIds"], json!([303]));
            let plan_id = plan["plan"]["id"].as_str().unwrap().to_owned();

            // Wrong caller -> 403 plan_not_yours.
            expect_error(
                request(
                    api,
                    engine,
                    "/profiles/srv-a/mods/clean/execute",
                    json!({"hostId": HOST_ID, "requestId": "wrong-caller", "planId": plan_id}),
                    OTHER,
                ),
                "403 Forbidden",
                "plan_not_yours",
            );

            // Change mods after preview -> 409 plan_stale, and consumes plan -> 409 plan_used.
            engine.config().servers[0].mods.push(999);
            expect_error(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/mods/clean/execute",
                    json!({"hostId": HOST_ID, "requestId": "stale-mods", "planId": plan_id}),
                ),
                "409 Conflict",
                "plan_stale",
            );
            expect_error(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/mods/clean/execute",
                    json!({"hostId": HOST_ID, "requestId": "stale-again", "planId": plan_id}),
                ),
                "409 Conflict",
                "plan_used",
            );
            engine.config().servers[0].mods.pop();

            // Running state change -> 409 plan_stale.
            let plan_state = expect(
                call(api, engine, "/profiles/srv-a/mods/clean/preview", json!({"hostId": HOST_ID})),
                "200 OK",
            );
            engine.live()[0].state = State::Running;
            expect_error(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/mods/clean/execute",
                    json!({"hostId": HOST_ID, "requestId": "stale-running", "planId": plan_state["plan"]["id"]}),
                ),
                "409 Conflict",
                "plan_stale",
            );
            engine.live()[0].state = State::Stopped;

            // Expired plan -> 410 plan_expired.
            let plan_exp = expect(
                call(api, engine, "/profiles/srv-a/mods/clean/preview", json!({"hostId": HOST_ID})),
                "200 OK",
            );
            clock.advance(600_000);
            expect_error(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/mods/clean/execute",
                    json!({"hostId": HOST_ID, "requestId": "expired-clean", "planId": plan_exp["plan"]["id"]}),
                ),
                "410 Gone",
                "plan_expired",
            );

            // Fresh clean execute -> deletes unused (303), preserves own (101) and sibling (202).
            let plan_ok = expect(
                call(api, engine, "/profiles/srv-a/mods/clean/preview", json!({"hostId": HOST_ID})),
                "200 OK",
            );
            let cleaned = expect(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/mods/clean/execute",
                    json!({"hostId": HOST_ID, "requestId": "clean-ok", "planId": plan_ok["plan"]["id"]}),
                ),
                "202 Accepted",
            );
            assert_eq!(cleaned["removedCount"], 1);
            assert!(!unused.exists());
            assert!(keep_own.is_dir());
            assert!(keep_sibling.is_dir());

            // Plan single-use -> 409 plan_used with a new requestId.
            expect_error(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/mods/clean/execute",
                    json!({"hostId": HOST_ID, "requestId": "clean-reuse-plan", "planId": plan_ok["plan"]["id"]}),
                ),
                "409 Conflict",
                "plan_used",
            );

            // 2. Reset preview + execute -> deletes own managed mod (101), preserves sibling (202).
            let reset_plan = expect(
                call(api, engine, "/profiles/srv-a/mods/reset/preview", json!({"hostId": HOST_ID})),
                "200 OK",
            );
            assert_eq!(reset_plan["plan"]["targets"]["resetModIds"], json!([101]));
            let reset = expect(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/mods/reset/execute",
                    json!({"hostId": HOST_ID, "requestId": "reset-ok", "planId": reset_plan["plan"]["id"]}),
                ),
                "202 Accepted",
            );
            assert_eq!(reset["removedCount"], 1);
            assert!(!keep_own.exists());
            assert!(keep_sibling.is_dir());
        });
    }

    #[test]
    fn mods_delete_cache_safety_action_runs_when_audit_or_state_unavailable() {
        // Case 1: audit log unavailable -> 202 with warning + deferred unrecorded line on recovery.
        let dir = own_dir("host-mods-delete-cache-audit");
        let audit_path = dir.join("host-audit.jsonl");
        fs::create_dir(&audit_path).unwrap();
        let server_dir = own_dir("host-mods-delete-cache-srv1");
        let server = server_with_folder("Island", "srv-a", &server_dir);
        let cached = write_mod_folder(&server, "555_cached", b"cached-payload");
        let temp = server.mods_dir().join(".temp");
        fs::create_dir_all(&temp).unwrap();
        fs::write(temp.join("partial"), b"tmp").unwrap();

        let clock = Arc::new(TestClock::new(1_000));
        let random = TestRandom::new(41);
        let engine = engine_with(vec![server], true);
        let api = HostApi::open_with_key(&dir, HOST_ID.into(), b"fixture", &clock, &random, 4).unwrap();

        let plan = expect(
            call(
                &api,
                &engine,
                "/profiles/srv-a/mods/delete-cache/preview",
                json!({"hostId": HOST_ID}),
            ),
            "200 OK",
        );
        let body = expect(
            call(
                &api,
                &engine,
                "/profiles/srv-a/mods/delete-cache/execute",
                json!({"hostId": HOST_ID, "requestId": "del-cache-audit", "planId": plan["plan"]["id"]}),
            ),
            "202 Accepted",
        );
        assert!(body["warning"].is_string(), "{body}");
        assert!(!cached.exists());
        assert!(!temp.exists());

        fs::remove_dir(&audit_path).unwrap();
        lock(&api.state).refresh_stops(&engine, clock.as_ref()).unwrap();
        let log = fs::read_to_string(&audit_path).expect("deferred audit log was not written");
        assert!(
            log.lines()
                .any(|line| line.contains("\"operation\":\"delete_cache\"") && line.contains("\"outcome\":\"unrecorded\"")),
            "{log}"
        );

        // Case 2: startup state unavailable -> delete-cache preview & execute still run with warning + unrecorded.
        let dir2 = own_dir("host-mods-delete-cache-state");
        let blocked = dir2.join("host-state.automation-held");
        fs::create_dir(&blocked).unwrap();
        let identity = identity::Identity::open(&dir2, &random).unwrap();
        let cache = Mutex::new(None);
        let server_dir2 = own_dir("host-mods-delete-cache-srv2");
        let server2 = server_with_folder("Island", "srv-a", &server_dir2);
        let cached2 = write_mod_folder(&server2, "777_cached", b"cached-payload-2");
        let engine2 = engine_with(vec![server2], true);

        let post = |route: &str, body: Value| {
            let path = format!("{BASE}/profiles/srv-a/mods/{route}");
            dispatch_at(
                &cache,
                &dir2,
                &clock,
                &random,
                &engine2,
                ("POST", &path, &body.to_string(), super::super::Authentication::Test(AUTH), None),
            )
        };
        let plan2 = expect(post("delete-cache/preview", json!({"hostId": identity.id})), "200 OK");
        let body2 = expect(
            post(
                "delete-cache/execute",
                json!({"hostId": identity.id, "requestId": "del-cache-state", "planId": plan2["plan"]["id"]}),
            ),
            "202 Accepted",
        );
        assert!(body2["warning"].is_string(), "{body2}");
        assert_eq!(body2.get("jobId"), Some(&Value::Null));
        assert!(!cached2.exists());

        fs::remove_dir(&blocked).unwrap();
        let api2 = lock(&cache).clone().unwrap();
        lock(&api2.state).refresh_stops(&engine2, clock.as_ref()).unwrap();
        let log2 = fs::read_to_string(dir2.join("host-audit.jsonl")).expect("state recovery did not flush unrecorded audit");
        assert!(
            log2.lines()
                .any(|line| line.contains("\"operation\":\"delete_cache\"") && line.contains("\"outcome\":\"unrecorded\"")),
            "{log2}"
        );
    }

    #[test]
    fn mods_drop_reply_after_commit_replays_with_exactly_one_effect() {
        let root = own_dir("host-mods-replay");
        let mut s = server_with_folder("Island", "srv-a", &root.join("srv"));
        s.mods = vec![10];
        let unused = write_mod_folder(&s, "999_unused", b"unused");
        fixture_with(vec![s], |api, engine, _, _| {
            // 1. mods/add replay
            let add_body = json!({"hostId": HOST_ID, "requestId": "replay-add", "mods": [20]});
            let first = expect(call(api, engine, "/profiles/srv-a/mods/add", add_body.clone()), "202 Accepted");
            assert_eq!(engine.config().servers[0].mods, vec![10, 20]);
            // Mutate outside to prove replay returns cached reply without re-executing add.
            engine.config().servers[0].mods.retain(|id| *id != 20);
            let replayed = expect(call(api, engine, "/profiles/srv-a/mods/add", add_body.clone()), "202 Accepted");
            assert_eq!(first, replayed);
            assert_eq!(engine.config().servers[0].mods, vec![10], "replay must not re-apply add");
            let mut different = add_body;
            different["mods"] = json!([30]);
            expect_error(
                call(api, engine, "/profiles/srv-a/mods/add", different),
                "409 Conflict",
                "request_id_reused",
            );

            // 2. mods/remove replay
            engine.config().servers[0].mods = vec![10, 20];
            let rem_body = json!({"hostId": HOST_ID, "requestId": "replay-remove", "mods": [20]});
            let first_rem = expect(call(api, engine, "/profiles/srv-a/mods/remove", rem_body.clone()), "202 Accepted");
            assert_eq!(engine.config().servers[0].mods, vec![10]);
            engine.config().servers[0].mods.push(20);
            let replayed_rem = expect(call(api, engine, "/profiles/srv-a/mods/remove", rem_body), "202 Accepted");
            assert_eq!(first_rem, replayed_rem);
            assert_eq!(engine.config().servers[0].mods, vec![10, 20], "replay must not re-apply remove");

            // 3. mods/clean/execute replay
            engine.config().servers[0].mods = vec![10];
            let plan = expect(
                call(api, engine, "/profiles/srv-a/mods/clean/preview", json!({"hostId": HOST_ID})),
                "200 OK",
            );
            let clean_body = json!({"hostId": HOST_ID, "requestId": "replay-clean", "planId": plan["plan"]["id"]});
            let first_clean = expect(
                call(api, engine, "/profiles/srv-a/mods/clean/execute", clean_body.clone()),
                "202 Accepted",
            );
            assert!(!unused.exists());
            // Re-create the folder to verify replay does NOT execute deletion a second time.
            fs::create_dir_all(&unused).unwrap();
            let replayed_clean = expect(call(api, engine, "/profiles/srv-a/mods/clean/execute", clean_body), "202 Accepted");
            assert_eq!(first_clean, replayed_clean);
            assert!(unused.is_dir(), "replay must not re-execute clean");
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mods_operator_key_permissions_enforce_sets() {
        use super::super::operators::{self, Set};
        use super::super::Route;
        let cases = [
            ("GET", "/api/host/1/profiles/srv-a/mods", Some(Set::Read)),
            ("POST", "/api/host/1/profiles/srv-a/mods/add", Some(Set::Operate)),
            ("POST", "/api/host/1/profiles/srv-a/mods/remove", Some(Set::Operate)),
            ("POST", "/api/host/1/profiles/srv-a/mods/update", Some(Set::Operate)),
            ("POST", "/api/host/1/profiles/srv-a/mods/copy", Some(Set::Operate)),
            ("POST", "/api/host/1/profiles/srv-a/mods/import", Some(Set::Configure)),
            ("POST", "/api/host/1/profiles/srv-a/mods/clean/preview", Some(Set::Configure)),
            ("POST", "/api/host/1/profiles/srv-a/mods/clean/execute", Some(Set::Configure)),
            ("POST", "/api/host/1/profiles/srv-a/mods/reset/preview", Some(Set::Configure)),
            ("POST", "/api/host/1/profiles/srv-a/mods/reset/execute", Some(Set::Configure)),
            ("POST", "/api/host/1/profiles/srv-a/mods/delete-cache/preview", Some(Set::Host)),
            ("POST", "/api/host/1/profiles/srv-a/mods/delete-cache/execute", Some(Set::Host)),
        ];
        for (method, path, expected) in cases {
            let route = Route::parse(method, path).expect("mod route should parse");
            assert!(route.permission() == expected, "{method} {path}");
        }
        // Verify dispatch rejects an operator key missing the required set.
        let root = own_dir("host-mods-perm");
        let srv = server_with_folder("Island", "srv-a", &root.join("srv"));
        fixture_with(vec![srv], |api, engine, _, dir| {
            let now = chrono::Utc::now();
            let (_, token) = operators::mint(dir, "read-only-id".into(), vec![Set::Read], 7, "ro".into(), now).unwrap();
            let key = operators::authenticate(dir, Some(&format!("Bearer {token}")), now).unwrap();
            let ok = api.dispatch_authenticated(
                engine,
                "GET",
                "/api/host/1/profiles/srv-a/mods",
                "",
                super::super::Authentication::Operator(&key),
                None,
            );
            assert_eq!(ok.0, "200 OK");
            let denied = api.dispatch_authenticated(
                engine,
                "POST",
                "/api/host/1/profiles/srv-a/mods/add",
                &json!({"hostId": HOST_ID, "requestId": "perm-denied", "mods": [123]}).to_string(),
                super::super::Authentication::Operator(&key),
                None,
            );
            expect_error(denied, "403 Forbidden", "permission_required");
            let (_, op_token) = operators::mint(dir, "operate-only".into(), vec![Set::Operate], 7, "op".into(), now).unwrap();
            let op = operators::authenticate(dir, Some(&format!("Bearer {op_token}")), now).unwrap();
            for (path, body) in [
                (
                    "/api/host/1/profiles/srv-a/mods/update",
                    json!({"hostId": HOST_ID, "requestId": "deny-hold", "holdEmptyMods": false}),
                ),
                (
                    "/api/host/1/profiles/srv-a/start",
                    json!({"hostId": HOST_ID, "requestId": "deny-once", "emptyStartRevision": "1234567890abcdef"}),
                ),
            ] {
                expect_error(
                    api.dispatch_authenticated(
                        engine,
                        "POST",
                        path,
                        &body.to_string(),
                        super::super::Authentication::Operator(&op),
                        None,
                    ),
                    "403 Forbidden",
                    "permission_required",
                );
            }
            let (_, cfg_token) = operators::mint(dir, "cfg-only-id".into(), vec![Set::Configure], 7, "cfg".into(), now).unwrap();
            let cfg_key = operators::authenticate(dir, Some(&format!("Bearer {cfg_token}")), now).unwrap();
            let import_no_host = api.dispatch_authenticated(
                engine,
                "POST",
                "/api/host/1/profiles/srv-a/mods/import",
                &json!({"hostId": HOST_ID, "folder": root.to_string_lossy(), "preview": true}).to_string(),
                super::super::Authentication::Operator(&cfg_key),
                None,
            );
            expect_error(import_no_host, "403 Forbidden", "permission_required");
            let (_, host_token) = operators::mint(
                dir,
                "cfg-host-id".into(),
                vec![Set::Configure, Set::Host],
                7,
                "cfg-host".into(),
                now,
            )
            .unwrap();
            let host_key = operators::authenticate(dir, Some(&format!("Bearer {host_token}")), now).unwrap();
            let copy_no_files = api.dispatch_authenticated(
                engine,
                "POST",
                "/api/host/1/profiles/srv-a/mods/import",
                &json!({"hostId": HOST_ID, "requestId": "imp-copy", "folder": root.to_string_lossy(), "copyFiles": true}).to_string(),
                super::super::Authentication::Operator(&host_key),
                None,
            );
            expect_error(copy_no_files, "403 Forbidden", "permission_required");
        });
    }

    #[test]
    fn failed_mod_writes_leave_no_live_or_later_persisted_changes() {
        use std::sync::atomic::Ordering;
        let root = own_dir("host-mod-failure");
        let mut source = server_with_folder("Island", "srv-a", &root.join("a"));
        source.mods = vec![100, 200];
        let mut target = server_with_folder("Other", "srv-b", &root.join("b"));
        target.mods = vec![900];
        fixture_with(vec![source, target], |api, engine, _, dir| {
            let settings = dir.join("settings.json");
            engine.use_test_settings_target(&settings);
            engine.config().no_save = false;
            let read = |id: &str| expect(call(api, engine, &format!("/profiles/{id}/mods"), Value::Null), "200 OK");
            let initial = [read("srv-a"), read("srv-b")];
            engine.fail_saves.store(true, Ordering::SeqCst);
            for (index, (action, mut body)) in [
                ("add", json!({"mods": [300]})),
                ("remove", json!({"mods": [100]})),
                ("update", json!({"order": [200, 100]})),
                (
                    "update",
                    json!({"set": {"id": 100, "disabled": true, "passive": true, "dev": true}}),
                ),
                (
                    "update",
                    json!({"cleanModsOnStart": true, "syncTargets": ["srv-b"], "replace": true}),
                ),
            ]
            .into_iter()
            .enumerate()
            {
                body["hostId"] = json!(HOST_ID);
                body["requestId"] = json!(format!("failure-{index}"));
                expect_error(
                    call(api, engine, &format!("/profiles/srv-a/mods/{action}"), body),
                    "503 Service Unavailable",
                    "state_unavailable",
                );
                assert_eq!([read("srv-a"), read("srv-b")], initial);
            }
            engine.fail_saves.store(false, Ordering::SeqCst);
            engine.try_save().unwrap();
            let persisted: Config = serde_json::from_slice(&fs::read(settings).unwrap()).unwrap();
            assert_eq!(persisted.servers[0].mods, [100, 200]);
            assert_eq!(persisted.servers[1].mods, [900]);
            assert!(persisted.servers[0].disabled_mods.is_empty());
            assert!(!persisted.servers[0].clean_mods_on_start);
            let retry = expect(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/mods/add",
                    json!({"hostId": HOST_ID, "requestId": "retry", "baseRevision": initial[0]["revision"], "mods": [300]}),
                ),
                "202 Accepted",
            );
            assert_eq!(retry["mods"], json!([100, 200, 300]));
        });
    }

    #[test]
    fn legacy_sync_refuses_empty_source_and_counts_distinct_changes() {
        let root = own_dir("host-sync-empty");
        let source = server_with_folder("Island", "src", &root.join("a"));
        let mut target = server_with_folder("Other", "dst", &root.join("b"));
        target.mods = vec![42];
        let mut locked = server_with_folder("Locked", "locked", &root.join("c"));
        locked.mods = vec![43];
        fixture_with(vec![source, target, locked], |api, engine, _, _| {
            engine.config().lock_while_running = true;
            engine.live()[2].state = State::Running;
            let sync = |id: &str| {
                call(
                    api,
                    engine,
                    "/profiles/src/mods/update",
                    json!({"hostId": HOST_ID, "requestId": id, "syncTargets": ["dst", "dst", "locked", "missing"], "replace": true}),
                )
            };
            expect_error(sync("sync-empty"), "409 Conflict", "operation_refused");
            assert_eq!(engine.config().servers[1].mods, [42]);
            engine.config().servers[0].mods = vec![100];
            let updated = expect(sync("sync-new"), "202 Accepted");
            assert_eq!(updated["processed"], 1);
            assert_eq!(updated["changed"], 1);
            assert_eq!(updated["unchanged"], 0);
            assert_eq!(updated["skipped"], 2);
            let same = expect(sync("sync-again"), "202 Accepted");
            assert_eq!(same["synced"], 0);
            assert_eq!(same["unchanged"], 1);
            assert_eq!(same["skipped"], 2);
            assert_eq!(engine.config().servers[2].mods, [43]);
        });
    }

    #[test]
    fn web_copy_checks_both_profiles_on_preview_and_again_when_applying() {
        let root = own_dir("web-mods-copy");
        let mut source = server_with_folder("Source", "srv-a", &root.join("a"));
        source.mods = vec![100];
        source.tool_access = crate::config::CONTROL;
        let mut target = server_with_folder("Target", "srv-b", &root.join("b"));
        target.tool_access = crate::config::CONTROL;
        fixture_with(vec![source, target], |api, engine, _, _| {
            let post = |body: Value| {
                api.dispatch_authenticated(
                    engine,
                    "POST",
                    "/api/host/1/profiles/srv-a/mods/copy",
                    &body.to_string(),
                    super::super::Authentication::Legacy(AUTH),
                    None,
                )
            };
            let preview = || post(json!({"hostId": HOST_ID, "targetProfileId": "srv-b", "preview": true}));
            let plan = expect(preview(), "200 OK");
            engine.config().servers[1].tool_access = crate::config::WATCH_ONLY;
            expect(preview(), "403 Forbidden");
            expect(
                post(json!({"hostId": HOST_ID, "requestId": "revoked", "targetProfileId": "srv-b",
                "baseRevision": plan["targetRevision"], "copyRevision": plan["copyRevision"]})),
                "403 Forbidden",
            );
            engine.config().servers[1].tool_access = 0;
            expect(preview(), "404 Not Found");
            engine.config().servers[1].tool_access = crate::config::CONTROL;
            engine.config().servers[0].tool_access = 0;
            expect(preview(), "404 Not Found");
            assert!(engine.config().servers[1].mods.is_empty());
        });
    }

    #[test]
    fn mods_copy_previews_merges_replaces_checks_base_revision_and_enforces_guards() {
        let root = own_dir("host-mods-copy");
        let mut src = server_with_folder("Island", "srv-a", &root.join("a"));
        src.mods = vec![100, 200, 300, 400];
        src.passive_mods = vec![200];
        src.disabled_mods = vec![300];
        src.dev_mods = vec![400];
        src.mod_names.insert(100, "Core".into());
        src.mod_names.insert(200, "Cosmetic".into());
        let mut dst = server_with_folder("Dragontopia", "srv-b", &root.join("b"));
        dst.mods = vec![900];
        dst.mod_names.insert(900, "Existing".into());
        let empty = server_with_folder("Empty", "srv-empty", &root.join("e"));

        fixture_with(vec![src, dst, empty], |api, engine, _, _| {
            // Self-copy rejected.
            expect_error(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/mods/copy",
                    json!({"hostId": HOST_ID, "requestId": "copy-self", "targetProfileId": "srv-a"}),
                ),
                "400 Bad Request",
                "invalid_request",
            );

            // Preview returns structured diff without mutating target.
            let preview = expect(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/mods/copy",
                    json!({
                        "hostId": HOST_ID,
                        "targetProfileId": "srv-b",
                        "preview": true,
                        "replace": true,
                        "includePassive": false,
                        "includeDisabled": false
                    }),
                ),
                "200 OK",
            );
            assert_eq!(preview["preview"], true);
            assert_eq!(preview["selectedCount"], 2);
            assert_eq!(preview["wouldChange"], true);
            assert_eq!(preview["added"].as_array().unwrap().len(), 2);
            assert_eq!(preview["removed"].as_array().unwrap().len(), 1);
            assert_eq!(preview["skipped"].as_array().unwrap().len(), 2);
            let rev0 = preview["targetRevision"].as_str().unwrap().to_owned();
            assert_eq!(engine.config().servers[1].mods, [900], "preview must not mutate target");
            assert!(preview["sourceRevision"].is_string());
            let reviewed = preview["copyRevision"].as_str().unwrap();
            let replace = |request: &str, include_passive: bool| {
                call(
                    api,
                    engine,
                    "/profiles/srv-a/mods/copy",
                    json!({
                        "hostId": HOST_ID, "targetProfileId": "srv-b", "requestId": request, "replace": true,
                        "includePassive": include_passive, "includeDisabled": false, "copyRevision": reviewed
                    }),
                )
            };
            expect_error(replace("stale-options", true), "409 Conflict", "revision_conflict");
            engine.config().servers[0].passive_mods.push(100);
            expect_error(replace("stale-source-flags", false), "409 Conflict", "revision_conflict");
            engine.config().servers[0].passive_mods.pop();
            engine.config().servers[0].mods.swap(0, 1);
            expect_error(replace("stale-source-order", false), "409 Conflict", "revision_conflict");
            engine.config().servers[0].mods.swap(0, 1);
            engine.config().servers[1].mods.push(901);
            expect_error(replace("stale-destination", false), "409 Conflict", "revision_conflict");
            assert_eq!(engine.config().servers[1].mods, [900, 901]);
            engine.config().servers[1].mods.pop();
            expect_error(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/mods/copy",
                    json!({"hostId": HOST_ID, "targetProfileId": "srv-b", "requestId": "legacy-replace", "replace": true}),
                ),
                "409 Conflict",
                "operation_refused",
            );

            // Execute merge with valid target baseRevision.
            let merged = expect(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/mods/copy",
                    json!({
                        "hostId": HOST_ID,
                        "requestId": "copy-merge-1",
                        "targetProfileId": "srv-b",
                        "baseRevision": rev0,
                        "includeDisabled": false
                    }),
                ),
                "202 Accepted",
            );
            assert_eq!(merged["sourceProfileId"], "srv-a");
            assert_eq!(merged["targetProfileId"], "srv-b");
            assert_eq!(merged["added"], 3);
            assert_eq!(merged["kept"], 1);
            assert_eq!(merged["removed"], 0);
            assert_eq!(merged["skipped"], 1);
            assert_eq!(merged["changed"], true);
            assert_eq!(merged["mods"], json!([900, 100, 200, 400]));
            assert_eq!(merged["passiveMods"], json!([200]));
            assert_eq!(merged["devMods"], json!([400]));
            assert_eq!(merged["disabledMods"], json!([]));

            // Stale baseRevision -> 409 revision_conflict.
            let conflict = expect_error(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/mods/copy",
                    json!({
                        "hostId": HOST_ID,
                        "requestId": "copy-stale",
                        "targetProfileId": "srv-b",
                        "baseRevision": rev0
                    }),
                ),
                "409 Conflict",
                "revision_conflict",
            );
            assert_eq!(conflict["fields"], json!(["baseRevision"]));

            // Empty source refused even with replace: true.
            expect_error(
                call(
                    api,
                    engine,
                    "/profiles/srv-empty/mods/copy",
                    json!({
                        "hostId": HOST_ID,
                        "requestId": "copy-empty",
                        "targetProfileId": "srv-b",
                        "replace": true
                    }),
                ),
                "409 Conflict",
                "operation_refused",
            );
            assert_eq!(engine.config().servers[1].mods, [900, 100, 200, 400]);

            // Locked running target refused without force, succeeds with force: true.
            let replacement = expect(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/mods/copy",
                    json!({"hostId": HOST_ID, "targetProfileId": "srv-b", "replace": true, "preview": true}),
                ),
                "200 OK",
            );
            engine.config().lock_while_running = true;
            engine.live()[1].state = State::Running;
            expect_error(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/mods/copy",
                    json!({
                        "hostId": HOST_ID,
                        "requestId": "copy-locked",
                        "targetProfileId": "srv-b",
                        "copyRevision": replacement["copyRevision"],
                        "replace": true
                    }),
                ),
                "409 Conflict",
                "operation_refused",
            );
            let replaced = expect(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/mods/copy",
                    json!({
                        "hostId": HOST_ID,
                        "requestId": "copy-forced",
                        "targetProfileId": "srv-b",
                        "copyRevision": replacement["copyRevision"],
                        "replace": true,
                        "force": true
                    }),
                ),
                "202 Accepted",
            );
            assert_eq!(replaced["mods"], json!([100, 200, 300, 400]));
            assert_eq!(replaced["removed"], 1);
            assert_eq!(replaced["targetRunning"], true);
        });
    }
}
