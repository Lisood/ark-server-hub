//! The host's app-wide settings over `/api/host/1/settings`, read and changed as three-way commits like profile
//! edits, with an app-wide revision.
//!
//! Which `Config` fields are the host's and which stay with each client (the desktop, its window and its screens):
//!
//! | Side | Fields | Over the API |
//! | --- | --- | --- |
//! | Host, host set | `steamcmd_path`, `servers_folder`, `web_enabled`, `web_lan`, `web_port`, `web_user`, `web_hosts`, `cli_enabled`, `cli_allow_risky`, `run_as_admin`, `login_task`, `allow_mod_dev`, `dynamic_port`, `update_project`, `check_certificates`, `use_cpu_settings`, `bot_enabled`, `bot_guild`, `status_channel`, `bot_permissions` | group `app` |
//! | Host, configure set | alert links `hooks` (names; each link is write-only), shared rate profiles `shared_profiles`, `global_messages`, `global_messages_enabled` (RCON global messages also require operate), the countdown, stop, start, update and restart policies (`restart_countdown`, `stop_countdown`, `stop_minutes`, `stop_update`, `stop_texts`, `shutdown_reason`, `countdown_broadcast`, `countdown_chat`, `skip_countdown_if_empty`, `skip_messages_if_empty`, `one_start_at_a_time`, `start_memory_gib`, `one_restart_at_a_time`, `update_on_start_all`, `update_retries`, `auto_start_pause_minutes`, `always_validate`, `redownload_mods_after_update`, `restart_after_ip_change`, `allow_force_kill`, `server_timeout_minutes`, `check_duplicate_sessions`, `update_test_releases`), the mod cache (`shared_cache`, `smart_copy`), INI handling (`repeatable_settings`, `display_ini_changes`, `ini_change_warning`), `show_console_on_start`, bot display flags (`bot_folder_names`, `bot_folder_and_name`), `eos_client_id`, `eos_deployment` | group `app` |
//! | Host, credentials set, write-only | `curseforge_key`, `discord_token`, `eos_client_secret`, `web_password`, and each alert link's URL | group `passwords`: set, unset or unreadable |
//! | Host only, not over this route | `api_keys` (web page keys, shown once where made), `rcon_profiles`/`rcon_commands` of the host's own window | none |
//! | Host-written, outside every group | `restarts_handled`, `world_marks`, `lost_worlds`, `dinos_cleared`, `worlds_watched_since`, `one_shot_runs`, `down_marks`, `held_builds`, `load_problem`, `skipped_wipes`, `countdowns_were_silent`, `recovery`, `no_save`, `lost_secrets`, `kept` | none |
//! | This client only | `window_size`, `window_pos`, `window_maximized`, `window_state`, `last_server`, `ui_scale`, `always_on_top`, `rail_wide`, `tabs_locked`, `lock_while_running`, `tab_style`, `title_style`, `editor_path`, `editor_args`, `editor_mode`, `mod_page_size`, `mod_compact`, `favourite_mods`, `mod_searches`, `hide_public_ip`, `directx`, `mesa_tip_hidden`, and the remote console's `rcon_profiles`/`rcon_commands` (it connects from the client) | stays in the client's own settings |

use std::collections::{BTreeMap, BTreeSet};

use ring::hmac;
use serde_json::{json, Map, Value};

use crate::{
    config::{Config, NamedHook},
    engine::{lock, Engine},
};

use super::{
    super::{
        audit::MutationPolicy,
        error::ErrorCode,
        hex,
        revisions::{Commit, CommitError, FieldEdit, GroupEdit, SettingsGroup},
    },
    error, invalid_field, validate_host_path_arg, ApiFailure, Caller, HostApi, Input, Result, OK,
};

#[cfg(target_os = "linux")]
use super::operators;

/// The group name of the editable app-wide fields.
pub(crate) const APP_GROUP: &str = "app";
/// The group name of the write-only app-wide secrets.
pub(crate) const SECRETS_GROUP: &str = "passwords";
/// The alert links field: `[{name, url, at}]`, where `url` is the link's state (`set`, `unset`, `unreadable`) and
/// `at` its place, or in an edit a new link.
pub(crate) const HOOKS: &str = "hooks";

macro_rules! plain_fields {
    ($($field:ident),+ $(,)?) => {
        /// The editable app-wide fields but the alert links, by name.
        pub(crate) const PLAIN_FIELDS: &[&str] = &[$(stringify!($field)),+];

        fn plain_values(c: &Config) -> Map<String, Value> {
            let mut map = Map::new();
            $(map.insert(stringify!($field).into(), json!(c.$field));)+
            map
        }

        /// Sets one plain field from its served value. False for a field that isn't one.
        fn set_plain(c: &mut Config, field: &str, value: &Value) -> std::result::Result<bool, String> {
            match field {
                $(stringify!($field) => {
                    c.$field = serde_json::from_value(value.clone()).map_err(|why| format!("{field}: {why}"))?;
                    Ok(true)
                })+
                _ => Ok(false),
            }
        }
    };
}

plain_fields!(
    steamcmd_path,
    servers_folder,
    web_enabled,
    web_lan,
    web_port,
    web_user,
    web_hosts,
    cli_enabled,
    cli_allow_risky,
    run_as_admin,
    login_task,
    allow_mod_dev,
    dynamic_port,
    update_project,
    check_certificates,
    use_cpu_settings,
    shared_profiles,
    global_messages,
    global_messages_enabled,
    restart_countdown,
    stop_countdown,
    stop_minutes,
    stop_update,
    stop_texts,
    shutdown_reason,
    countdown_broadcast,
    countdown_chat,
    skip_countdown_if_empty,
    skip_messages_if_empty,
    one_start_at_a_time,
    start_memory_gib,
    max_parallel_starts,
    one_restart_at_a_time,
    update_on_start_all,
    update_retries,
    auto_start_pause_minutes,
    always_validate,
    redownload_mods_after_update,
    restart_after_ip_change,
    allow_force_kill,
    server_timeout_minutes,
    check_duplicate_sessions,
    check_alert_links,
    update_test_releases,
    shared_cache,
    smart_copy,
    repeatable_settings,
    display_ini_changes,
    ini_change_warning,
    show_console_on_start,
    bot_enabled,
    bot_guild,
    bot_folder_names,
    bot_folder_and_name,
    status_channel,
    bot_permissions,
    eos_client_id,
    eos_deployment,
);

/// Fields that set paths, executables or who may reach the host: the host permission set.
pub(crate) const HOST_FIELDS: &[&str] = &[
    "steamcmd_path",
    "servers_folder",
    "web_enabled",
    "web_lan",
    "web_port",
    "web_user",
    "web_hosts",
    "cli_enabled",
    "cli_allow_risky",
    "run_as_admin",
    "login_task",
    "allow_mod_dev",
    "dynamic_port",
    "update_project",
    "check_certificates",
    "use_cpu_settings",
    "bot_enabled",
    "bot_guild",
    "bot_permissions",
    "status_channel",
];

/// The write-only secrets, in `Config::kept`'s order.
pub(crate) const SECRET_FIELDS: [&str; 4] = ["curseforge_key", "discord_token", "eos_client_secret", "web_password"];

fn secret_mut<'a>(c: &'a mut Config, field: &str) -> Option<(&'a mut String, &'a mut String)> {
    let [curseforge, discord, eos, web] = &mut c.kept;
    Some(match field {
        "curseforge_key" => (&mut c.curseforge_key, curseforge),
        "discord_token" => (&mut c.discord_token, discord),
        "eos_client_secret" => (&mut c.eos_client_secret, eos),
        "web_password" => (&mut c.web_password, web),
        _ => return None,
    })
}

fn secret_state(value: &str, kept: &str) -> &'static str {
    if !value.is_empty() {
        "set"
    } else if !kept.is_empty() {
        "unreadable"
    } else {
        "unset"
    }
}

/// The alert links as served: each name with its link's state and place, never the link. A set link carries a keyed
/// tag of its URL, so replacing it changes what was served and an edit begun before is a conflict, never a silent
/// overwrite; keyed, so the tag can't be used to test guesses offline.
fn hooks_value(key: &hmac::Key, hooks: &[NamedHook]) -> Value {
    Value::Array(
        hooks
            .iter()
            .enumerate()
            .map(|(at, hook)| {
                let state = secret_state(&hook.url, &hook.kept);
                let mut item = json!({"name": hook.name, "url": state, "at": at});
                if state == "set" {
                    item["tag"] = json!(hex(&hmac::sign(key, hook.url.as_bytes()).as_ref()[..8]));
                }
                item
            })
            .collect(),
    )
}

/// The `app` group as served.
fn app_values(key: &hmac::Key, c: &Config) -> Map<String, Value> {
    let mut map = plain_values(c);
    map.insert(HOOKS.into(), hooks_value(key, &c.hooks));
    map
}

fn editable() -> Vec<String> {
    PLAIN_FIELDS.iter().map(|f| (*f).to_owned()).chain([HOOKS.to_owned()]).collect()
}

fn secret_values(c: &Config) -> [&str; SECRET_FIELDS.len()] {
    [&c.curseforge_key, &c.discord_token, &c.eos_client_secret, &c.web_password]
}

fn secret_states(c: &Config) -> Map<String, Value> {
    SECRET_FIELDS
        .iter()
        .zip(secret_values(c))
        .zip(&c.kept)
        .map(|((field, value), kept)| ((*field).to_owned(), json!(secret_state(value, kept))))
        .collect()
}

/// The secrets' revision. Keyed, so it can't be used to test guesses offline.
fn secrets_revision(key: &hmac::Key, c: &Config) -> String {
    let secrets = json!([c.curseforge_key, c.discord_token, c.eos_client_secret, c.web_password]);
    hex(hmac::sign(key, secrets.to_string().as_bytes()).as_ref())
}

fn revisions_of(key: &hmac::Key, c: &Config) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert(
        APP_GROUP.into(),
        json!(super::super::canonical_digest(&Value::Object(app_values(key, c)))),
    );
    map.insert(SECRETS_GROUP.into(), json!(secrets_revision(key, c)));
    map
}

/// One alert link of an edit: keep the link at `at`, or set a new one, or none.
#[derive(Debug, PartialEq)]
enum HookLink {
    Keep(usize),
    New(String),
    None,
}

fn parse_hooks(value: &Value) -> Result<Vec<(String, HookLink)>> {
    let items = value
        .as_array()
        .ok_or_else(|| invalid_field(HOOKS, "Alert links must be an array of {name, url}"))?;
    items
        .iter()
        .map(|item| {
            let name = item["name"]
                .as_str()
                .filter(|name| !name.contains('\0'))
                .ok_or_else(|| invalid_field(HOOKS, "Each alert link needs a name"))?;
            let url = item["url"]
                .as_str()
                .ok_or_else(|| invalid_field(HOOKS, "Each alert link needs a url: set, unset, unreadable or a new link"))?;
            let link = match url {
                "" | "unset" => HookLink::None,
                "set" | "unreadable" => HookLink::Keep(
                    item["at"]
                        .as_u64()
                        .ok_or_else(|| invalid_field(HOOKS, "A kept alert link names its place with at"))? as usize,
                ),
                new => {
                    crate::webhooks::validate_webhook_url(new).map_err(|why| invalid_field(HOOKS, &why))?;
                    HookLink::New(new.to_owned())
                }
            };
            Ok((name.to_owned(), link))
        })
        .collect()
}

fn check_path(field: &str, value: &Value) -> Result<()> {
    let text = value.as_str().ok_or_else(|| invalid_field(field, "Expected a string"))?;
    validate_host_path_arg(field, text)?;
    if !text.trim().is_empty() && !std::path::Path::new(text.trim()).is_absolute() {
        return Err(invalid_field(field, "Path must be empty or an absolute host path"));
    }
    Ok(())
}

pub(super) struct ParsedAppEdit {
    app: Option<GroupEdit>,
    secrets: Option<(String, BTreeMap<String, Option<String>>)>,
    hooks: Option<Vec<(String, HookLink)>>,
}

impl ParsedAppEdit {
    #[cfg(target_os = "linux")]
    fn needs_host(&self) -> bool {
        self.app
            .as_ref()
            .is_some_and(|app| app.fields.keys().any(|f| HOST_FIELDS.contains(&f.as_str())))
    }

    #[cfg(target_os = "linux")]
    fn needs_operate(&self) -> bool {
        let has_rcon = |value: Option<&Value>| {
            value
                .and_then(|v| serde_json::from_value::<Vec<crate::config::Message>>(v.clone()).ok())
                .is_some_and(|msgs| msgs.iter().any(|m| m.rcon))
        };
        self.app
            .as_ref()
            .and_then(|app| app.fields.get("global_messages"))
            .is_some_and(|edit| has_rcon(edit.value.as_ref()) || has_rcon(edit.base.as_ref()))
    }

    #[cfg(target_os = "linux")]
    fn needs_credentials(&self) -> bool {
        self.secrets.is_some()
            || self
                .hooks
                .as_ref()
                .is_some_and(|hooks| hooks.iter().any(|(_, link)| matches!(link, HookLink::New(_))))
    }
}

fn parse_group<'a>(value: &'a Value, group: &str) -> Result<(String, &'a Map<String, Value>)> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid_field(group, "Group edit must be an object with baseRevision and fields"))?;
    let unknown: Vec<&String> = object.keys().filter(|k| !matches!(k.as_str(), "baseRevision" | "fields")).collect();
    if !unknown.is_empty() {
        return Err(error(ErrorCode::UnknownField, "Group edit contains unknown fields").with_fields(unknown));
    }
    let base = object
        .get("baseRevision")
        .and_then(Value::as_str)
        .filter(|rev| !rev.is_empty())
        .ok_or_else(|| invalid_field("baseRevision", "Group edit requires a non-empty baseRevision string"))?;
    let fields = object
        .get("fields")
        .and_then(Value::as_object)
        .filter(|fields| !fields.is_empty())
        .ok_or_else(|| invalid_field("fields", "Group edit requires at least one field"))?;
    Ok((base.to_owned(), fields))
}

pub(super) fn parse_edit(input: &Input) -> Result<ParsedAppEdit> {
    let groups = input
        .0
        .get("revisions")
        .and_then(Value::as_object)
        .filter(|groups| !groups.is_empty())
        .ok_or_else(|| invalid_field("revisions", "Expected an object naming the app and passwords groups"))?;
    let mut parsed = ParsedAppEdit {
        app: None,
        secrets: None,
        hooks: None,
    };
    let probe = Config::default();
    for (group, edit) in groups {
        match group.as_str() {
            APP_GROUP => {
                let (base_revision, fields) = parse_group(edit, group)?;
                let mut edits = BTreeMap::new();
                for (field, change) in fields {
                    if field != HOOKS && !PLAIN_FIELDS.contains(&field.as_str()) {
                        return Err(error(ErrorCode::UnknownField, format!("Field '{field}' is outside the app group"))
                            .with_fields([field.as_str()]));
                    }
                    let change = change
                        .as_object()
                        .ok_or_else(|| invalid_field(field, "Field edit must be an object with base and value"))?;
                    let bad: Vec<&String> = change.keys().filter(|k| !matches!(k.as_str(), "base" | "value")).collect();
                    if !bad.is_empty() {
                        return Err(error(ErrorCode::UnknownField, "Field edit contains unknown keys").with_fields(bad));
                    }
                    let base = change
                        .get("base")
                        .cloned()
                        .ok_or_else(|| invalid_field(field, "Field edit requires a base value"))?;
                    let value = change
                        .get("value")
                        .cloned()
                        .ok_or_else(|| invalid_field(field, "Field edit requires a value"))?;
                    if field == HOOKS {
                        parsed.hooks = Some(parse_hooks(&value)?);
                    } else {
                        if matches!(field.as_str(), "steamcmd_path" | "servers_folder") {
                            check_path(field, &value)?;
                        }
                        let mut typed = probe.clone();
                        set_plain(&mut typed, field, &value).map_err(|why| invalid_field(field, &why))?;
                        if typed.start_memory_gib > crate::config::MAX_START_MEMORY_GIB {
                            return Err(invalid_field(field, "Expected 0 to 1024 GiB"));
                        }
                        if !(1..=crate::config::MAX_PARALLEL_STARTS).contains(&typed.max_parallel_starts) {
                            return Err(invalid_field(field, "Expected 1 to 12 simultaneous starts"));
                        }
                        if field == "global_messages"
                            && typed.global_messages.iter().any(|m| m.rcon && m.text.chars().any(char::is_control))
                        {
                            return Err(invalid_field(field, "RCON message commands must not contain control characters"));
                        }
                    }
                    edits.insert(
                        field.clone(),
                        FieldEdit {
                            base: Some(base),
                            value: Some(value),
                        },
                    );
                }
                parsed.app = Some(GroupEdit {
                    base_revision,
                    fields: edits,
                });
            }
            SECRETS_GROUP => {
                let (base_revision, fields) = parse_group(edit, group)?;
                let mut secrets = BTreeMap::new();
                for (field, change) in fields {
                    if !SECRET_FIELDS.contains(&field.as_str()) {
                        return Err(error(ErrorCode::UnknownField, "Field is outside the passwords group").with_fields([field.as_str()]));
                    }
                    let change = change
                        .as_object()
                        .ok_or_else(|| invalid_field(field, "Secret edit must be an object with a value"))?;
                    if change.keys().any(|k| k != "value" && k != "base") || change.get("base").is_some_and(|base| !base.is_null()) {
                        return Err(invalid_field(field, "Secrets are write-only: send only value, a string or null"));
                    }
                    let next = match change.get("value") {
                        Some(Value::Null) => None,
                        Some(Value::String(text)) if text.contains('\0') => {
                            return Err(invalid_field(field, "A secret must not contain NUL bytes"))
                        }
                        Some(Value::String(text)) => Some(text.clone()).filter(|t| !t.is_empty()),
                        _ => return Err(invalid_field(field, "Expected a string or null")),
                    };
                    secrets.insert(field.clone(), next);
                }
                parsed.secrets = Some((base_revision, secrets));
            }
            other => {
                return Err(error(ErrorCode::UnknownField, format!("Unknown settings group '{other}'")).with_fields([other]));
            }
        }
    }
    Ok(parsed)
}

fn conflict_reply(groups: Vec<super::super::revisions::GroupConflict>) -> ApiFailure {
    let fields: BTreeSet<String> = groups.iter().flat_map(|g| g.fields.iter().map(|f| f.field.clone())).collect();
    ApiFailure::Conflict(json!({
        "error": ErrorCode::RevisionConflict,
        "message": "Settings changed since editing began",
        "fields": fields.into_iter().collect::<Vec<_>>(),
        "groups": groups,
        "iniFiles": [],
    }))
}

impl HostApi<'_> {
    /// Contract: `GET /api/host/1/settings`, operation `appSettings`, read set (not a legacy login). `{settings:
    /// {app: {field: value}, passwords: {field: "set" | "unset" | "unreadable"}}, revisions: {app, passwords},
    /// hostFields: [...], modChecksAvailable: bool, builtInModConnection: bool}`. Alert links and secrets are never served.
    pub(super) fn app_settings(&self, engine: &Engine) -> Result<(u16, Value)> {
        let config = engine.config();
        Ok((
            OK,
            json!({
                "settings": {APP_GROUP: app_values(&self.revision_key, &config), SECRETS_GROUP: secret_states(&config)},
                "revisions": revisions_of(&self.revision_key, &config),
                "hostFields": HOST_FIELDS,
                "modChecksAvailable": crate::mods::has_connection(&config.curseforge_key),
                "builtInModConnection": crate::mods::has_connection(""),
            }),
        ))
    }

    /// Contract: `POST /api/host/1/settings/edit` `{hostId, requestId, revisions: {app?: {baseRevision, fields:
    /// {field: {base, value}}}, passwords?: {baseRevision, fields: {field: {value: string | null}}}}}`, operation
    /// `appSettingsEdit`, configure set, plus host for `HOST_FIELDS` and credentials for secrets and new alert
    /// links or removal of existing links. A three-way commit: applied when each named field still has its base value, whatever else moved,
    /// else `409 revision_conflict` with `groups: [{group, currentRevision, fields: [{field, current,
    /// lastChange}]}]`. `202 {jobId, changedFields, revisions}`.
    pub(super) fn app_settings_edit(&self, engine: &Engine, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "revisions"], &[])?;
        let parsed = parse_edit(&input)?;
        #[cfg(target_os = "linux")]
        {
            if parsed.needs_host() && !caller.allows(operators::Set::Host) {
                return Ok((
                    403,
                    json!({"error": "permission_required", "message": "Changing host paths or who may reach the host requires the host permission", "fields": []}),
                ));
            }
            if parsed.needs_operate() && !caller.allows(operators::Set::Operate) {
                return Ok((
                    403,
                    json!({"error": "permission_required", "message": "Editing RCON global messages requires the operate permission", "fields": []}),
                ));
            }
            if parsed.needs_credentials() && !caller.allows(operators::Set::Credentials) {
                return Ok((
                    403,
                    json!({"error": "permission_required", "message": "Changing secrets or alert links requires the credentials permission", "fields": []}),
                ));
            }
        }
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated, recorded| {
            event.operation = "app_settings_edit".into();
            self.run_job_with_failure(event, policy, precreated, recorded, |event| {
                self.commit_app_edit(engine, &parsed, caller, event)
            })
        })
    }

    fn commit_app_edit(
        &self,
        engine: &Engine,
        parsed: &ParsedAppEdit,
        caller: &Caller,
        event: &mut super::AuditEvent,
    ) -> std::result::Result<Value, ApiFailure> {
        let group = SettingsGroup::App;
        let (before, changed, changed_secrets, commit, written_app) = {
            let mut revisions = lock(&self.revisions);
            let mut config = engine.config();
            revisions.sync_group(group.clone(), editable(), app_values(&self.revision_key, &config));
            let mut commit = Commit::default();
            let mut conflicts = Vec::new();
            if let Some(app) = &parsed.app {
                let fields = app
                    .fields
                    .iter()
                    .map(|(field, edit)| {
                        (
                            field.clone(),
                            FieldEdit {
                                base: edit.base.clone(),
                                value: edit.value.clone(),
                            },
                        )
                    })
                    .collect();
                commit.groups.insert(
                    group.clone(),
                    GroupEdit {
                        base_revision: app.base_revision.clone(),
                        fields,
                    },
                );
                match revisions.check_commit(&commit) {
                    Ok(()) => {}
                    Err(CommitError::Conflict(conflict)) => conflicts.extend(conflict.groups),
                    Err(CommitError::Invalid(why)) => return Err(why.into()),
                }
            }
            if let Some((base, fields)) = &parsed.secrets {
                let current = secrets_revision(&self.revision_key, &config);
                if *base != current {
                    conflicts.push(super::super::revisions::GroupConflict {
                        group: SettingsGroup::AppSecrets,
                        base_revision: base.clone(),
                        current_revision: current,
                        fields: fields
                            .keys()
                            .map(|field| super::super::revisions::FieldConflict {
                                field: field.clone(),
                                current: None,
                                last_change: revisions.last_change(&SettingsGroup::AppSecrets, field).cloned(),
                            })
                            .collect(),
                    });
                }
            }
            if !conflicts.is_empty() {
                return Err(conflict_reply(conflicts));
            }
            #[cfg(target_os = "linux")]
            if !caller.allows(operators::Set::Operate)
                && config.global_messages.iter().any(|m| m.rcon)
                && parsed
                    .app
                    .as_ref()
                    .is_some_and(|app| app.fields.contains_key("global_messages") || app.fields.contains_key("global_messages_enabled"))
            {
                return Err(error(
                    ErrorCode::PermissionRequired,
                    "Editing or enabling RCON global messages requires the operate permission",
                )
                .into());
            }
            // Check omissions against the locked settings, including links we cannot decrypt.
            #[cfg(target_os = "linux")]
            if let Some(links) = &parsed.hooks {
                if !caller.allows(operators::Set::Credentials) {
                    let mut retained = vec![false; config.hooks.len()];
                    for (_, link) in links {
                        if let HookLink::Keep(at) = link {
                            let slot = retained.get_mut(*at).ok_or_else(|| invalid_field(HOOKS, "Unknown alert link"))?;
                            if std::mem::replace(slot, true) {
                                return Err(invalid_field(HOOKS, "An alert link can only be kept once").into());
                            }
                        }
                    }
                    if config
                        .hooks
                        .iter()
                        .zip(retained)
                        .any(|(hook, keep)| !keep && (!hook.url.is_empty() || !hook.kept.is_empty()))
                    {
                        return Err(error(
                            ErrorCode::PermissionRequired,
                            "Removing alert links requires the credentials permission",
                        )
                        .into());
                    }
                }
            }
            let before = config.clone();
            // A field refused part way puts back what the fields before it changed, so nothing of the edit stays.
            let applied = (|| -> Result<Vec<String>> {
                let mut changed = Vec::new();
                if let Some(app) = &parsed.app {
                    for (field, edit) in &app.fields {
                        let Some(value) = &edit.value else { continue };
                        if edit.base.as_ref() == Some(value) {
                            continue;
                        }
                        if field == HOOKS {
                            let links = parsed.hooks.as_ref().expect("parsed with the app group");
                            let old = config.hooks.clone();
                            let mut hooks = Vec::with_capacity(links.len());
                            for (name, link) in links {
                                let mut hook = NamedHook {
                                    name: name.clone(),
                                    ..NamedHook::default()
                                };
                                match link {
                                    HookLink::Keep(at) => {
                                        let kept = old
                                            .get(*at)
                                            .ok_or_else(|| invalid_field(HOOKS, "A kept alert link names a place that isn't there"))?;
                                        hook.url.clone_from(&kept.url);
                                        hook.kept.clone_from(&kept.kept);
                                    }
                                    HookLink::New(url) => hook.url.clone_from(url),
                                    HookLink::None => {}
                                }
                                hooks.push(hook);
                            }
                            config.hooks = hooks;
                        } else {
                            set_plain(&mut config, field, value).map_err(|why| invalid_field(field, &why))?;
                        }
                        changed.push(field.clone());
                    }
                }
                Ok(changed)
            })();
            let changed = match applied {
                Ok(changed) => changed,
                Err(why) => {
                    *config = before;
                    return Err(why.into());
                }
            };
            let mut changed_secrets = Vec::new();
            if let Some((_, fields)) = &parsed.secrets {
                for (field, next) in fields {
                    let (value, kept) = secret_mut(&mut config, field).expect("parsed as a secret field");
                    let next = next.clone().unwrap_or_default();
                    if *value != next || !kept.is_empty() {
                        *value = next;
                        kept.clear();
                        changed_secrets.push(field.clone());
                    }
                }
            }
            if let Some(group_edit) = commit.groups.get_mut(&group) {
                if let Some(hooks_edit) = group_edit.fields.get_mut(HOOKS) {
                    // Store only the redacted hooks representation in Revisions so plaintext webhook URLs
                    // are never retained in memory and sync_group preserves last_changes attribution.
                    hooks_edit.value = Some(hooks_value(&self.revision_key, &config.hooks));
                }
            }
            let written_app = (!changed.is_empty()).then(|| app_values(&self.revision_key, &config));
            (before, changed, changed_secrets, commit, written_app)
        };
        let all_changed: Vec<String> = changed.iter().chain(&changed_secrets).cloned().collect();
        if !all_changed.is_empty() && !engine.config().no_save {
            if let Err(why) = engine.try_save() {
                // Only the fields this edit changed go back, so what the host wrote meanwhile stays.
                let mut config = engine.config();
                for field in &changed {
                    if field == HOOKS {
                        config.hooks = before.hooks.clone();
                    } else if let Some(value) = plain_values(&before).get(field) {
                        let _ = set_plain(&mut config, field, value);
                    }
                }
                for field in &changed_secrets {
                    let mut old = before.clone();
                    let (value, kept) = secret_mut(&mut old, field).expect("a secret field");
                    let (value, kept) = (value.clone(), kept.clone());
                    if let Some((now, now_kept)) = secret_mut(&mut config, field) {
                        *now = value;
                        *now_kept = kept;
                    }
                }
                return Err(error(ErrorCode::StateUnavailable, format!("Could not persist the app settings: {why}")).into());
            }
        }
        {
            let mut revisions = lock(&self.revisions);
            if revisions.commit(&caller.id, commit).is_err() {
                if let Some(written) = written_app {
                    let config = engine.config();
                    let live = app_values(&self.revision_key, &config);
                    let still_matching: Vec<String> = changed.iter().filter(|f| live.get(*f) == written.get(*f)).cloned().collect();
                    revisions.sync_and_record_changes(group, editable(), live, still_matching, &caller.id);
                }
            }
            if !changed_secrets.is_empty() {
                revisions.record_secret_changes(SettingsGroup::AppSecrets, SECRET_FIELDS, changed_secrets, &caller.id);
            }
        }
        let current = revisions_of(&self.revision_key, &engine.config());
        event.changed_fields.clone_from(&all_changed);
        for (group, revision) in &current {
            event
                .revisions
                .insert(group.clone(), revision.as_str().unwrap_or_default().to_owned());
        }
        Ok(json!({"changedFields": all_changed, "revisions": current}))
    }
}

/// What a client's screens keep of the host's app-wide settings: its served groups put on the client's own copy,
/// and that copy read back as the same groups to tell what the person changed. Fields outside these groups are
/// the client's own and are never touched.
#[cfg(feature = "desktop")]
pub(crate) mod mirror {
    use serde_json::{json, Map, Value};

    use crate::config::{Config, NamedHook};

    use super::{APP_GROUP, HOOKS, SECRETS_GROUP, SECRET_FIELDS};

    /// A link the host keeps and this client never sees stands in the copy as this, with its place and state.
    const KEPT_LINK: &str = "\u{0}host-link:";

    /// A saved URL is write-only. Its marker is metadata, never editable text.
    pub(crate) fn kept_link_state(url: &str) -> Option<&str> {
        let (_, rest) = url.strip_prefix(KEPT_LINK)?.split_once(':')?;
        rest.split_once(':').map(|(state, _)| state)
    }

    /// A test by name can only reach the saved destination, never a draft URL.
    pub(crate) fn saved_link(url: &str, index: usize) -> bool {
        url.strip_prefix(KEPT_LINK)
            .and_then(|s| s.split_once(':'))
            .is_some_and(|(at, state)| at.parse::<usize>() == Ok(index) && state.starts_with("set:"))
    }

    /// Sets each field of the served `app` group on `config`. Returns the fields that couldn't be read.
    pub(crate) fn apply(config: &mut Config, served: &Value) -> Vec<String> {
        let mut unread = Vec::new();
        for (field, value) in served["settings"][APP_GROUP].as_object().into_iter().flatten() {
            if field == HOOKS {
                config.hooks = value
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                    .iter()
                    .map(|hook| NamedHook {
                        name: hook["name"].as_str().unwrap_or_default().to_owned(),
                        url: match hook["url"].as_str() {
                            Some(state @ ("set" | "unreadable")) => {
                                let tag = hook["tag"].as_str().unwrap_or_default();
                                format!("{KEPT_LINK}{}:{state}:{tag}", hook["at"].as_u64().unwrap_or_default())
                            }
                            Some("unset") | None => String::new(),
                            // A new link typed on this window and not saved yet.
                            Some(new) => new.to_owned(),
                        },
                        ..NamedHook::default()
                    })
                    .collect();
            } else if !matches!(super::set_plain(config, field, value), Ok(true)) {
                unread.push(field.clone());
            }
        }
        // Write-only here: the copy holds none of the host's secrets.
        for field in SECRET_FIELDS {
            if let Some((value, kept)) = super::secret_mut(config, field) {
                value.clear();
                kept.clear();
            }
        }
        unread
    }

    /// Puts a secret typed on this window back on the copy, as `apply` leaves them blank.
    pub(crate) fn set_secret(config: &mut Config, field: &str, text: &str) {
        if let Some((value, _)) = super::secret_mut(config, field) {
            text.clone_into(value);
        }
    }

    /// `config` read back as the host's groups: the `app` fields as they would be sent, and each secret typed here.
    pub(crate) fn groups_of(config: &Config) -> Map<String, Value> {
        let mut app = super::plain_values(config);
        let hooks: Vec<Value> = config
            .hooks
            .iter()
            .enumerate()
            .map(
                |(index, hook)| match hook.url.strip_prefix(KEPT_LINK).and_then(|rest| rest.split_once(':')) {
                    Some((at, rest)) => {
                        let (state, tag) = rest.split_once(':').unwrap_or((rest, ""));
                        let mut item = json!({"name": hook.name, "url": state, "at": at.parse::<u64>().unwrap_or_default()});
                        if !tag.is_empty() {
                            item["tag"] = json!(tag);
                        }
                        item
                    }
                    // The host serves a position even for an empty link. Dropping it makes an
                    // unrelated settings change look like an edit to the entire list.
                    None if hook.url.trim().is_empty() => json!({"name": hook.name, "url": "unset", "at": index}),
                    None => json!({"name": hook.name, "url": hook.url.trim()}),
                },
            )
            .collect();
        app.insert(HOOKS.into(), Value::Array(hooks));
        let mut secrets = Map::new();
        // Editing an app field must not clone every server and its settings on each keystroke.
        for (field, value) in SECRET_FIELDS.into_iter().zip(super::secret_values(config)) {
            if !value.is_empty() {
                secrets.insert(field.into(), json!(value));
            }
        }
        let mut groups = Map::new();
        groups.insert(APP_GROUP.into(), Value::Object(app));
        groups.insert(SECRETS_GROUP.into(), Value::Object(secrets));
        groups
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn served_hooks_round_trip_through_the_parsed_edit() {
        let config = Config {
            hooks: vec![
                NamedHook {
                    name: "Ops".into(),
                    url: "https://example.invalid/a".into(),
                    ..NamedHook::default()
                },
                NamedHook {
                    name: "Spare".into(),
                    ..NamedHook::default()
                },
            ],
            ..Config::default()
        };
        let key = hmac::Key::new(hmac::HMAC_SHA256, b"hooks-fixture");
        let served = hooks_value(&key, &config.hooks);
        let tag = served[0]["tag"].as_str().expect("a set link is tagged").to_owned();
        assert_eq!(
            served,
            json!([{"name": "Ops", "url": "set", "at": 0, "tag": tag}, {"name": "Spare", "url": "unset", "at": 1}])
        );
        let mut replaced = config.hooks.clone();
        replaced[0].url = "https://example.invalid/b".into();
        assert_ne!(hooks_value(&key, &replaced), served, "a replaced link is served differently");
        assert!(!served.to_string().contains("example.invalid"));
        #[cfg(feature = "desktop")]
        {
            let mut copy = Config::default();
            assert!(mirror::apply(&mut copy, &json!({"settings":{"app":{"hooks":served}}})).is_empty());
            assert_eq!(mirror::groups_of(&copy)[APP_GROUP][HOOKS], served);
        }
        let parsed = parse_hooks(&served).unwrap();
        assert_eq!(parsed, vec![("Ops".into(), HookLink::Keep(0)), ("Spare".into(), HookLink::None)]);
        assert!(parse_hooks(&json!([{"name": "x", "url": "ftp://nope"}])).is_err());
        assert!(parse_hooks(&json!([{"name": "x", "url": "http://discord.com/api/webhooks/token"}])).is_err());
        assert!(parse_hooks(&json!([{"name": "x", "url": "https://169.254.169.254/"}])).is_err());
        assert!(parse_hooks(&json!([{"name": "x", "url": "set"}])).is_err());
    }

    #[test]
    fn startup_memory_limit_accepts_zero_and_rejects_out_of_range_edits() {
        for (value, valid) in [(0, true), (1024, true), (1025, false), (-1, false)] {
            let edit = json!({"revisions": {"app": {
                "baseRevision": "revision", "fields": {"start_memory_gib": {"base": 4, "value": value}}
            }}});
            assert_eq!(parse_edit(&Input(edit.as_object().unwrap().clone())).is_ok(), valid, "{value}");
        }
    }

    #[test]
    fn parallel_start_limit_rejects_out_of_range_edits() {
        for (value, valid) in [(0, false), (1, true), (4, true), (12, true), (13, false), (-1, false)] {
            let edit = json!({"revisions": {"app": {
                "baseRevision": "revision", "fields": {"max_parallel_starts": {"base": 3, "value": value}}
            }}});
            assert_eq!(parse_edit(&Input(edit.as_object().unwrap().clone())).is_ok(), valid, "{value}");
        }
    }

    #[test]
    fn every_plain_field_reads_back_what_it_serves() {
        let config = Config::default();
        let served = plain_values(&config);
        assert_eq!(served.len(), PLAIN_FIELDS.len());
        assert_eq!(served["one_start_at_a_time"], true);
        assert_eq!(served["start_memory_gib"], 4);
        assert_eq!(served["max_parallel_starts"], crate::config::MAX_PARALLEL_STARTS);
        let mut copy = Config {
            web_port: 1,
            one_start_at_a_time: false,
            start_memory_gib: 0,
            ..Config::default()
        };
        for (field, value) in &served {
            assert_eq!(set_plain(&mut copy, field, value), Ok(true), "{field}");
        }
        assert_eq!(plain_values(&copy), served);
        for field in HOST_FIELDS {
            assert!(PLAIN_FIELDS.contains(field), "{field}");
        }
        for bot_field in ["bot_enabled", "bot_guild", "bot_permissions", "status_channel"] {
            assert!(HOST_FIELDS.contains(&bot_field), "{bot_field} must require host permission");
        }
    }

    #[test]
    fn global_messages_rejects_control_characters_in_rcon_commands() {
        let edit = json!({"revisions": {"app": {
            "baseRevision": "revision",
            "fields": {"global_messages": {"base": [], "value": [{"text": "SaveWorld\nDoExit", "rcon": true}]}}
        }}});
        assert!(parse_edit(&Input(edit.as_object().unwrap().clone())).is_err());
    }
}
