//! Three-way profile edit and rename operations (`POST /api/host/1/profiles/<id>/edit` and `/rename`).

use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use serde::de::DeserializeOwned;
use serde_json::{json, Value};

use crate::{
    config::{DynamicProfile, ManagedPassword, Message, SavedMap, Server, TOOL_ACCESS},
    engine::{lock, Engine},
    events::EventRule,
    webhooks::AlertRule,
};

use super::{
    super::{
        audit::{AuditEvent, MutationPolicy},
        error::ErrorCode,
        revisions::{Commit, CommitError, FieldConflict, FieldEdit, GroupConflict, GroupEdit, ProfileGroup, SettingsGroup},
    },
    error, invalid_field, profiles, validate_host_path_arg, ApiFailure, Caller, HostApi, Input, Result,
};

const MAX_PRIORITY: u8 = 5;

#[derive(Debug)]
struct ParsedPasswordEdit {
    base_revision: String,
    /// `Some(secret)` sets the secret; `None` unsets (clears) it.
    fields: BTreeMap<String, Option<String>>,
}

#[derive(Debug)]
pub(super) struct ParsedEdit {
    non_secret: BTreeMap<ProfileGroup, GroupEdit>,
    passwords: Option<ParsedPasswordEdit>,
    /// When `rename` is called without `oldName`, require an exact `identity_and_network` revision match.
    strict_rename_revision: Option<String>,
}

impl ParsedEdit {
    pub(super) fn requires_host_permission(&self) -> bool {
        self.non_secret
            .values()
            .any(|group| group.fields.keys().any(|field| HOST_FIELDS.contains(&field.as_str())))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn requires_operate_permission(&self) -> bool {
        self.non_secret.values().any(|group| {
            group.fields.iter().any(|(field, edit)| {
                OPERATE_FIELDS.contains(&field.as_str())
                    || (field == "messages" && (messages_have_rcon(edit.value.as_ref()) || messages_have_rcon(edit.base.as_ref())))
            })
        })
    }

    #[cfg(target_os = "linux")]
    pub(super) fn requires_credentials_permission(&self) -> bool {
        self.passwords.is_some()
    }

    fn new_folder(&self) -> Option<&str> {
        self.non_secret
            .get(&ProfileGroup::IdentityAndNetwork)?
            .fields
            .get("folder")?
            .value
            .as_ref()?
            .as_str()
    }
}

pub(super) fn parse_edit(input: &Input) -> Result<ParsedEdit> {
    let revisions_map = input
        .0
        .get("revisions")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid_field("revisions", "Expected an object mapping settings group names to edits"))?;
    if revisions_map.is_empty() {
        return Err(invalid_field("revisions", "Specify at least one settings group to edit"));
    }

    let mut non_secret = BTreeMap::new();
    let mut passwords = None;
    let default_server = Server::default();

    for (raw_group, group_value) in revisions_map {
        let group = profiles::parse_group(raw_group).ok_or_else(|| {
            error(ErrorCode::UnknownField, format!("Unknown settings group '{raw_group}'")).with_fields([raw_group.as_str()])
        })?;
        let group_obj = group_value
            .as_object()
            .ok_or_else(|| invalid_field(raw_group, "Group edit must be an object with baseRevision and fields"))?;
        let unknown_keys: Vec<_> = group_obj
            .keys()
            .filter(|k| !matches!(k.as_str(), "baseRevision" | "fields"))
            .collect();
        if !unknown_keys.is_empty() {
            return Err(error(ErrorCode::UnknownField, "Group edit contains unknown fields").with_fields(unknown_keys));
        }
        let base_revision = group_obj
            .get("baseRevision")
            .and_then(Value::as_str)
            .filter(|rev| !rev.is_empty())
            .ok_or_else(|| invalid_field("baseRevision", "Group edit requires a non-empty baseRevision string"))?
            .to_owned();
        let fields_obj = group_obj
            .get("fields")
            .and_then(Value::as_object)
            .ok_or_else(|| invalid_field("fields", "Group edit requires a fields object"))?;
        if fields_obj.is_empty() {
            return Err(invalid_field("fields", "Group edit must include at least one field"));
        }

        if group == ProfileGroup::Passwords {
            let mut pw_fields = BTreeMap::new();
            for (field, edit_value) in fields_obj {
                if !profiles::PASSWORD_FIELDS.contains(&field.as_str()) {
                    return Err(error(ErrorCode::UnknownField, "Field is outside the passwords group").with_fields([field.as_str()]));
                }
                let edit_obj = edit_value
                    .as_object()
                    .ok_or_else(|| invalid_field(field, "Password field edit must be an object with a value"))?;
                let bad_keys: Vec<_> = edit_obj.keys().filter(|k| !matches!(k.as_str(), "value" | "base")).collect();
                if !bad_keys.is_empty() {
                    return Err(error(ErrorCode::UnknownField, "Field edit contains unknown keys").with_fields(bad_keys));
                }
                // Never compare caller-supplied base against plaintext secrets (oracle protection).
                if let Some(base) = edit_obj.get("base") {
                    if !base.is_null() {
                        return Err(invalid_field(
                            field,
                            "Password fields are write-only; omit base or set it to null and use baseRevision",
                        ));
                    }
                }
                let next = match edit_obj.get("value") {
                    None => return Err(invalid_field(field, "Missing required 'value' field")),
                    Some(Value::Null) => None,
                    Some(Value::String(text)) => {
                        if text.contains('\0') {
                            return Err(invalid_field(field, "Password value must not contain NUL bytes"));
                        }
                        if text.is_empty() {
                            None
                        } else {
                            if field == "webhook_url" {
                                crate::webhooks::validate_webhook_url(text).map_err(|why| invalid_field(field, &why))?;
                            }
                            Some(text.clone())
                        }
                    }
                    Some(_) => return Err(invalid_field(field, "Expected a string or null")),
                };
                pw_fields.insert(field.clone(), next);
            }
            passwords = Some(ParsedPasswordEdit {
                base_revision,
                fields: pw_fields,
            });
            continue;
        }

        let allowed = profiles::group_fields(&default_server, &group);
        let mut parsed_fields = BTreeMap::new();
        for (field, edit_value) in fields_obj {
            if !allowed.contains_key(field) {
                return Err(error(
                    ErrorCode::UnknownField,
                    format!("Field '{field}' is outside the '{raw_group}' settings group"),
                )
                .with_fields([field.as_str()]));
            }
            let edit_obj = edit_value
                .as_object()
                .ok_or_else(|| invalid_field(field, "Field edit must be an object with base and value"))?;
            let bad_keys: Vec<_> = edit_obj.keys().filter(|k| !matches!(k.as_str(), "base" | "value")).collect();
            if !bad_keys.is_empty() {
                return Err(error(ErrorCode::UnknownField, "Field edit contains unknown keys").with_fields(bad_keys));
            }
            let base = edit_obj
                .get("base")
                .cloned()
                .ok_or_else(|| invalid_field(field, "Field edit requires a base value"))?;
            let value = edit_obj
                .get("value")
                .cloned()
                .ok_or_else(|| invalid_field(field, "Field edit requires a value"))?;
            validate_field_value(&group, field, &value)?;
            parsed_fields.insert(
                field.clone(),
                FieldEdit {
                    base: Some(base),
                    value: Some(value),
                },
            );
        }
        non_secret.insert(
            group,
            GroupEdit {
                base_revision,
                fields: parsed_fields,
            },
        );
    }

    Ok(ParsedEdit {
        non_secret,
        passwords,
        strict_rename_revision: None,
    })
}

pub(super) fn parse_rename(input: &Input) -> Result<ParsedEdit> {
    let new_name = input.text("name")?;
    validate_name(new_name)?;
    let base_revision = input.text("baseRevision")?;
    if base_revision.is_empty() {
        return Err(invalid_field("baseRevision", "baseRevision must not be empty"));
    }
    let old_name = match input.0.get("oldName") {
        Some(value) => Some(
            value
                .as_str()
                .ok_or_else(|| invalid_field("oldName", "Expected a string"))?
                .to_owned(),
        ),
        None => None,
    };

    let mut non_secret = BTreeMap::new();
    let strict_rename_revision = if old_name.is_none() { Some(base_revision.to_owned()) } else { None };
    let fields = BTreeMap::from([(
        "name".to_owned(),
        FieldEdit {
            base: old_name.map(Value::String),
            value: Some(Value::String(new_name.to_owned())),
        },
    )]);
    non_secret.insert(
        ProfileGroup::IdentityAndNetwork,
        GroupEdit {
            base_revision: base_revision.to_owned(),
            fields,
        },
    );
    Ok(ParsedEdit {
        non_secret,
        passwords: None,
        strict_rename_revision,
    })
}

/// Fields only a caller that may change the host itself can edit.
const HOST_FIELDS: &[&str] = &[
    "folder",
    "tool_access",
    "firewall_rule",
    "backup_dir",
    "cluster_dir",
    "extra_args",
    "use_server_api",
    "auto_update_api",
    "cpu_mask",
    "cpu_extra",
    "priority",
    "lock_ini",
];

/// Fields that run commands or start and stop the server.
#[cfg(target_os = "linux")]
const OPERATE_FIELDS: &[&str] = &[
    "broadcast_command",
    "countdown_command",
    "shutdown_command",
    "auto_start",
    "auto_update",
    "restart_enabled",
    "restart_time",
    "restarts_per_day",
    "auto_times",
    "manual_times",
    "restart_days",
    "restart_update",
    "restart_every_hours",
    "memory_restart_gb",
    "respawn_after_restart",
    "dino_wipe",
    "dino_wipe_minutes",
    "wipe_day",
    "wipe_weeks",
    "wipe_frequency",
    "schedule_events",
    "events",
    "restart_on_mod_update",
];

/// The fields an edit from `caller` is refused for, whatever their value.
pub(super) fn refused_fields(caller: &Caller) -> Vec<&'static str> {
    let mut refused = Vec::new();
    if !caller.allows_host_changes() {
        refused.extend(HOST_FIELDS);
    }
    #[cfg(target_os = "linux")]
    {
        if !caller.allows(super::operators::Set::Operate) {
            refused.extend(OPERATE_FIELDS);
        }
        if !caller.allows(super::operators::Set::Credentials) {
            refused.extend(profiles::PASSWORD_FIELDS);
        }
    }
    refused
}

#[cfg(target_os = "linux")]
fn messages_have_rcon(value: Option<&Value>) -> bool {
    value
        .and_then(|v| serde_json::from_value::<Vec<Message>>(v.clone()).ok())
        .is_some_and(|msgs| msgs.iter().any(|m| m.rcon))
}

fn validate_name(name: &str) -> Result<()> {
    if name.trim().is_empty() {
        return Err(invalid_field("name", "Profile name must not be empty"));
    }
    if name.contains('\0') || name.contains('\r') || name.contains('\n') {
        return Err(invalid_field("name", "Profile name must not contain NUL or newline characters"));
    }
    Ok(())
}

fn validate_field_value(group: &ProfileGroup, field: &str, value: &Value) -> Result<()> {
    let mut scratch = Server::default();
    apply_non_secret_field(&mut scratch, group, field, value)?;
    match field {
        "name" => validate_name(&scratch.name)?,
        "folder" => validate_host_path_arg("folder", &scratch.folder)?,
        "backup_dir" => validate_host_path_arg("backup_dir", &scratch.backup_dir)?,
        "cluster_dir" => validate_host_path_arg("cluster_dir", &scratch.cluster_dir)?,
        "port" if scratch.port == 0 => return Err(invalid_field("port", "Game port must be from 1 to 65535")),
        "udp_port" if scratch.udp_port == Some(0) => return Err(invalid_field("udp_port", "UDP port must be from 1 to 65535 or null")),
        "max_players" if scratch.max_players == 0 => return Err(invalid_field("max_players", "Max players must be at least 1")),
        "multihome_ip" if !scratch.multihome_ip.trim().is_empty() => {
            if scratch.multihome_ip.trim().parse::<IpAddr>().is_err() {
                return Err(invalid_field("multihome_ip", "Server IP must be a valid IP address or empty"));
            }
        }
        "tool_access" if usize::from(scratch.tool_access) >= TOOL_ACCESS.len() => {
            return Err(invalid_field("tool_access", "Tool access must be 0, 1, or 2"));
        }
        "priority" if scratch.priority > MAX_PRIORITY => {
            return Err(invalid_field("priority", "Priority value is out of range"));
        }
        "event_colour_chance" => {
            if let Some(chance) = scratch.event_colour_chance {
                if !chance.is_finite() || chance < 0.0 {
                    return Err(invalid_field(
                        "event_colour_chance",
                        "Event colour chance must be a non-negative finite number",
                    ));
                }
            }
        }
        "cluster_id" if !scratch.cluster_id.is_empty() && !crate::launch::valid_cluster_id(&scratch.cluster_id) => {
            return Err(invalid_field(
                "cluster_id",
                "Cluster ID must be empty or 1 to 64 ASCII letters, digits, underscores, or hyphens",
            ));
        }
        "active_event" if !scratch.active_event.is_empty() && !crate::launch::valid_event_code(&scratch.active_event) => {
            return Err(invalid_field(
                "active_event",
                "Active event code must be empty or 1 to 64 ASCII letters, digits, underscores, or hyphens",
            ));
        }
        "events" => {
            for event in &scratch.events {
                if !event.code.is_empty() && !crate::launch::valid_event_code(&event.code) {
                    return Err(invalid_field(
                        "events",
                        "Event code must be empty or 1 to 64 ASCII letters, digits, underscores, or hyphens",
                    ));
                }
            }
        }
        "platforms" if scratch.platforms.iter().any(|p| !crate::launch::valid_platform(p)) => {
            return Err(invalid_field("platforms", "Platforms must be PC, PS5, XSX, WINGDK, or ALL"));
        }
        "broadcast_command" | "countdown_command" | "shutdown_command" => {
            let text = match field {
                "broadcast_command" => &scratch.broadcast_command,
                "countdown_command" => &scratch.countdown_command,
                _ => &scratch.shutdown_command,
            };
            if text.chars().any(char::is_control) {
                return Err(invalid_field(field, "RCON command must not contain control characters"));
            }
        }
        "messages" if scratch.messages.iter().any(|m| m.rcon && m.text.chars().any(char::is_control)) => {
            return Err(invalid_field(
                "messages",
                "RCON message commands must not contain control characters",
            ));
        }
        "extra_args" if crate::launch::has_password_option(&scratch.extra_args) => {
            return Err(invalid_field(
                "extra_args",
                "Launch options must not contain password arguments. Set passwords in the passwords group.",
            ));
        }
        _ => {}
    }
    Ok(())
}

fn parse_typed<T: DeserializeOwned>(field: &str, value: &Value) -> Result<T> {
    serde_json::from_value(value.clone()).map_err(|why| invalid_field(field, &format!("Invalid value for {field}: {why}")))
}

pub(super) fn apply_non_secret_field(server: &mut Server, group: &ProfileGroup, field: &str, value: &Value) -> Result<()> {
    match (group, field) {
        (ProfileGroup::IdentityAndNetwork, "name") => server.name = parse_typed(field, value)?,
        (ProfileGroup::IdentityAndNetwork, "folder") => server.folder = parse_typed(field, value)?,
        (ProfileGroup::IdentityAndNetwork, "session_name") => server.session_name = parse_typed(field, value)?,
        (ProfileGroup::IdentityAndNetwork, "port") => server.port = parse_typed(field, value)?,
        (ProfileGroup::IdentityAndNetwork, "rcon_port") => server.rcon_port = parse_typed(field, value)?,
        (ProfileGroup::IdentityAndNetwork, "udp_port") => server.udp_port = parse_typed(field, value)?,
        (ProfileGroup::IdentityAndNetwork, "rcon_enabled") => server.rcon_enabled = parse_typed(field, value)?,
        (ProfileGroup::IdentityAndNetwork, "max_players") => server.max_players = parse_typed(field, value)?,
        (ProfileGroup::IdentityAndNetwork, "multihome_ip") => server.multihome_ip = parse_typed(field, value)?,
        (ProfileGroup::IdentityAndNetwork, "firewall_rule") => server.firewall_rule = parse_typed(field, value)?,
        (ProfileGroup::IdentityAndNetwork, "hide_from_status") => server.hide_from_status = parse_typed(field, value)?,
        (ProfileGroup::IdentityAndNetwork, "tool_access") => server.tool_access = parse_typed(field, value)?,
        (ProfileGroup::IdentityAndNetwork, "tab_order") => server.tab_order = parse_typed(field, value)?,

        (ProfileGroup::LaunchAndMap, "map") => server.map = parse_typed(field, value)?,
        (ProfileGroup::LaunchAndMap, "custom_map") => server.custom_map = parse_typed(field, value)?,
        (ProfileGroup::LaunchAndMap, "map_mod") => server.map_mod = parse_typed(field, value)?,
        (ProfileGroup::LaunchAndMap, "saved_maps") => server.saved_maps = parse_typed::<Vec<SavedMap>>(field, value)?,
        (ProfileGroup::LaunchAndMap, "battleye") => server.battleye = parse_typed(field, value)?,
        (ProfileGroup::LaunchAndMap, "platforms") => server.platforms = parse_typed(field, value)?,
        (ProfileGroup::LaunchAndMap, "no_wild_babies") => server.no_wild_babies = parse_typed(field, value)?,
        (ProfileGroup::LaunchAndMap, "force_respawn_dinos") => server.force_respawn_dinos = parse_typed(field, value)?,
        (ProfileGroup::LaunchAndMap, "no_game_analytics") => server.no_game_analytics = parse_typed(field, value)?,
        (ProfileGroup::LaunchAndMap, "no_hang_detection") => server.no_hang_detection = parse_typed(field, value)?,
        (ProfileGroup::LaunchAndMap, "no_anti_speed_hack") => server.no_anti_speed_hack = parse_typed(field, value)?,
        (ProfileGroup::LaunchAndMap, "clamp_item_quality") => server.clamp_item_quality = parse_typed(field, value)?,
        (ProfileGroup::LaunchAndMap, "exclusive_join") => server.exclusive_join = parse_typed(field, value)?,
        (ProfileGroup::LaunchAndMap, "cluster_id") => server.cluster_id = parse_typed(field, value)?,
        (ProfileGroup::LaunchAndMap, "cluster_dir") => server.cluster_dir = parse_typed(field, value)?,
        (ProfileGroup::LaunchAndMap, "extra_args") => server.extra_args = parse_typed(field, value)?,
        (ProfileGroup::LaunchAndMap, "use_server_api") => server.use_server_api = parse_typed(field, value)?,
        (ProfileGroup::LaunchAndMap, "auto_update_api") => server.auto_update_api = parse_typed(field, value)?,
        (ProfileGroup::LaunchAndMap, "cpu_mask") => server.cpu_mask = parse_typed(field, value)?,
        (ProfileGroup::LaunchAndMap, "cpu_extra") => server.cpu_extra = parse_typed(field, value)?,
        (ProfileGroup::LaunchAndMap, "priority") => server.priority = parse_typed(field, value)?,
        (ProfileGroup::LaunchAndMap, "lock_ini") => server.lock_ini = parse_typed(field, value)?,

        (ProfileGroup::Mods, "mods") => server.mods = parse_typed(field, value)?,
        (ProfileGroup::Mods, "disabled_mods") => server.disabled_mods = parse_typed(field, value)?,
        (ProfileGroup::Mods, "passive_mods") => server.passive_mods = parse_typed(field, value)?,
        (ProfileGroup::Mods, "dev_mods") => server.dev_mods = parse_typed(field, value)?,
        (ProfileGroup::Mods, "mod_names") => server.mod_names = parse_typed(field, value)?,
        (ProfileGroup::Mods, "auto_managed_mods") => server.auto_managed_mods = parse_typed(field, value)?,
        (ProfileGroup::Mods, "clean_mods_on_start") => server.clean_mods_on_start = parse_typed(field, value)?,
        (ProfileGroup::Mods, "hold_empty_mods") => server.hold_empty_mods = parse_typed(field, value)?,
        (ProfileGroup::Mods, "reset_mods_on_restart") => server.reset_mods_on_restart = parse_typed(field, value)?,
        (ProfileGroup::Mods, "restart_on_mod_update") => server.restart_on_mod_update = parse_typed(field, value)?,
        (ProfileGroup::Mods, "broadcast_mod") => server.broadcast_mod = parse_typed(field, value)?,
        (ProfileGroup::Mods, "broadcast_mod_id") => server.broadcast_mod_id = parse_typed(field, value)?,

        (ProfileGroup::Schedule, "auto_start") => server.auto_start = parse_typed(field, value)?,
        (ProfileGroup::Schedule, "auto_update") => server.auto_update = parse_typed(field, value)?,
        (ProfileGroup::Schedule, "steam_auto_branch") => server.steam_auto_branch = parse_typed(field, value)?,
        (ProfileGroup::Schedule, "update_check_minutes") => server.update_check_minutes = parse_typed(field, value)?,
        (ProfileGroup::Schedule, "update_warn_minutes") => server.update_warn_minutes = parse_typed(field, value)?,
        (ProfileGroup::Schedule, "startup_timeout_minutes") => server.startup_timeout_minutes = parse_typed(field, value)?,
        (ProfileGroup::Schedule, "skip_multi") => server.skip_multi = parse_typed(field, value)?,
        (ProfileGroup::Schedule, "restart_enabled") => server.restart_enabled = parse_typed(field, value)?,
        (ProfileGroup::Schedule, "restart_time") => server.restart_time = parse_typed(field, value)?,
        (ProfileGroup::Schedule, "restarts_per_day") => server.restarts_per_day = parse_typed(field, value)?,
        (ProfileGroup::Schedule, "auto_times") => server.auto_times = parse_typed(field, value)?,
        (ProfileGroup::Schedule, "manual_times") => server.manual_times = parse_typed(field, value)?,
        (ProfileGroup::Schedule, "restart_days") => server.restart_days = parse_typed(field, value)?,
        (ProfileGroup::Schedule, "restart_update") => server.restart_update = parse_typed(field, value)?,
        (ProfileGroup::Schedule, "warning_times") => server.warning_times = parse_typed(field, value)?,
        (ProfileGroup::Schedule, "restart_every_hours") => server.restart_every_hours = parse_typed(field, value)?,
        (ProfileGroup::Schedule, "memory_restart_gb") => server.memory_restart_gb = parse_typed(field, value)?,
        (ProfileGroup::Schedule, "respawn_after_restart") => server.respawn_after_restart = parse_typed(field, value)?,
        (ProfileGroup::Schedule, "dino_wipe") => server.dino_wipe = parse_typed(field, value)?,
        (ProfileGroup::Schedule, "dino_wipe_minutes") => server.dino_wipe_minutes = parse_typed(field, value)?,
        (ProfileGroup::Schedule, "schedule_events") => server.schedule_events = parse_typed(field, value)?,
        (ProfileGroup::Schedule, "events") => server.events = parse_typed::<Vec<EventRule>>(field, value)?,
        (ProfileGroup::Schedule, "wipe_day") => server.wipe_day = parse_typed(field, value)?,
        (ProfileGroup::Schedule, "wipe_weeks") => server.wipe_weeks = parse_typed(field, value)?,
        (ProfileGroup::Schedule, "wipe_frequency") => server.wipe_frequency = parse_typed(field, value)?,

        (ProfileGroup::Messages, "messages") => server.messages = parse_typed::<Vec<Message>>(field, value)?,
        (ProfileGroup::Messages, "pause_messages") => server.pause_messages = parse_typed(field, value)?,
        (ProfileGroup::Messages, "advanced_messages") => server.advanced_messages = parse_typed(field, value)?,
        (ProfileGroup::Messages, "console_timestamps") => server.console_timestamps = parse_typed(field, value)?,
        (ProfileGroup::Messages, "omit_start") => server.omit_start = parse_typed(field, value)?,
        (ProfileGroup::Messages, "countdown_command") => server.countdown_command = parse_typed(field, value)?,
        (ProfileGroup::Messages, "shutdown_command") => server.shutdown_command = parse_typed(field, value)?,
        (ProfileGroup::Messages, "motd") => server.motd = parse_typed(field, value)?,
        (ProfileGroup::Messages, "motd_seconds") => server.motd_seconds = parse_typed(field, value)?,
        (ProfileGroup::Messages, "broadcast_command") => server.broadcast_command = parse_typed(field, value)?,

        (ProfileGroup::Backups, "backup_dir") => server.backup_dir = parse_typed(field, value)?,
        (ProfileGroup::Backups, "backup_minutes") => server.backup_minutes = parse_typed(field, value)?,
        (ProfileGroup::Backups, "max_backups") => server.max_backups = parse_typed(field, value)?,
        (ProfileGroup::Backups, "settings_backup") => server.settings_backup = parse_typed(field, value)?,
        (ProfileGroup::Backups, "settings_backup_minutes") => server.settings_backup_minutes = parse_typed(field, value)?,
        (ProfileGroup::Backups, "settings_backup_keep") => server.settings_backup_keep = parse_typed(field, value)?,
        (ProfileGroup::Backups, "player_backup") => server.player_backup = parse_typed(field, value)?,
        (ProfileGroup::Backups, "player_backup_keep") => server.player_backup_keep = parse_typed(field, value)?,
        (ProfileGroup::Backups, "advanced_backups") => server.advanced_backups = parse_typed(field, value)?,
        (ProfileGroup::Backups, "include_profiles") => server.include_profiles = parse_typed(field, value)?,
        (ProfileGroup::Backups, "include_cluster") => server.include_cluster = parse_typed(field, value)?,
        (ProfileGroup::Backups, "tiered_backups") => server.tiered_backups = parse_typed(field, value)?,
        (ProfileGroup::Backups, "keep_all_hours") => server.keep_all_hours = parse_typed(field, value)?,
        (ProfileGroup::Backups, "per_day_days") => server.per_day_days = parse_typed(field, value)?,
        (ProfileGroup::Backups, "per_day") => server.per_day = parse_typed(field, value)?,
        (ProfileGroup::Backups, "daily_days") => server.daily_days = parse_typed(field, value)?,

        (ProfileGroup::Alerts, "alerts") => server.alerts = parse_typed::<Vec<AlertRule>>(field, value)?,
        (ProfileGroup::Alerts, "alert_folder_name") => server.alert_folder_name = parse_typed(field, value)?,
        (ProfileGroup::Alerts, "alert_ten_seconds") => server.alert_ten_seconds = parse_typed(field, value)?,

        (ProfileGroup::LiveSettings, "active_event") => server.active_event = parse_typed(field, value)?,
        (ProfileGroup::LiveSettings, "manual_event_mod") => server.manual_event_mod = parse_typed(field, value)?,
        (ProfileGroup::LiveSettings, "event_colour_chance") => server.event_colour_chance = parse_typed(field, value)?,
        (ProfileGroup::LiveSettings, "dynamic_enabled") => server.dynamic_enabled = parse_typed(field, value)?,
        (ProfileGroup::LiveSettings, "dynamic_base") => server.dynamic_base = parse_typed(field, value)?,
        (ProfileGroup::LiveSettings, "dynamic_tuning") => server.dynamic_tuning = parse_typed(field, value)?,
        (ProfileGroup::LiveSettings, "dynamic_profiles") => server.dynamic_profiles = parse_typed::<Vec<DynamicProfile>>(field, value)?,
        (ProfileGroup::LiveSettings, "dynamic_override_id") => server.dynamic_override_id = parse_typed(field, value)?,
        (ProfileGroup::LiveSettings, "dynamic_override_until") => server.dynamic_override_until = parse_typed(field, value)?,
        (ProfileGroup::LiveSettings, "dynamic_paused") => server.dynamic_paused = parse_typed(field, value)?,

        (ProfileGroup::AdminLists, "manage_admins") => server.manage_admins = parse_typed(field, value)?,
        (ProfileGroup::AdminLists, "admins") => server.admins = parse_typed(field, value)?,
        (ProfileGroup::AdminLists, "admin_tags") => server.admin_tags = parse_typed(field, value)?,

        _ => {
            return Err(error(ErrorCode::UnknownField, format!("Unknown editable field '{field}'")).with_fields([field]));
        }
    }
    Ok(())
}

fn apply_password_field(server: &mut Server, field: &str, value: Option<&str>) -> bool {
    let next = value.unwrap_or_default();
    match field {
        "rcon_password" => {
            let changed = ManagedPassword::Admin.set(server, next.to_owned());
            let before_missing = server.missing_secrets.len();
            server.missing_secrets.retain(|what| what != "The admin password");
            let cleared_missing = server.missing_secrets.len() != before_missing;
            let cleared_kept = server.clear_kept_secret("rcon_password");
            changed || cleared_missing || cleared_kept
        }
        "server_password" => {
            let changed = ManagedPassword::Join.set(server, next.to_owned());
            let before_missing = server.missing_secrets.len();
            server.missing_secrets.retain(|what| what != "The join password");
            let cleared_missing = server.missing_secrets.len() != before_missing;
            let cleared_kept = server.clear_kept_secret("server_password");
            changed || cleared_missing || cleared_kept
        }
        "webhook_url" => {
            let changed = server.webhook_url != next;
            server.webhook_url = next.to_owned();
            let cleared_kept = server.clear_kept_secret("webhook_url");
            changed || cleared_kept
        }
        _ => false,
    }
}

fn check_duplicates_in_memory(servers: &[Server], index: usize, candidate: &Server, touched_fields: &BTreeSet<String>) -> Result<()> {
    let check_name = touched_fields.contains("name");
    let check_folder = touched_fields.contains("folder") && !candidate.folder.trim().is_empty();
    let check_ports = touched_fields
        .iter()
        .any(|f| matches!(f.as_str(), "port" | "rcon_port" | "udp_port" | "rcon_enabled" | "multihome_ip"));
    if check_ports && candidate.udp_port == Some(candidate.port) {
        return Err(invalid_field("udp_port", "UDP port must differ from the game port"));
    }
    let candidate_folder_key = check_folder.then(|| crate::paths::host::tidy_path(Path::new(&candidate.folder)));
    let candidate_udp = udp_ports(candidate);

    for (other_idx, other) in servers.iter().enumerate() {
        if other_idx == index || other.endpoint.is_empty() {
            continue;
        }
        if check_name && other.name.trim().eq_ignore_ascii_case(candidate.name.trim()) {
            return Err(error(
                ErrorCode::OperationRefused,
                format!("Another profile is already named '{}'", other.name),
            )
            .with_fields(["name"]));
        }
        if let Some(cand_key) = &candidate_folder_key {
            if !other.folder.trim().is_empty() && crate::paths::host::tidy_path(Path::new(&other.folder)) == *cand_key {
                return Err(error(
                    ErrorCode::OperationRefused,
                    format!("Install folder is already used by '{}'", other.name),
                )
                .with_fields(["folder"]));
            }
        }
        if check_ports {
            let other_udp = udp_ports(other);
            let same_udp_scope = cfg!(target_os = "linux") || same_bind_ip(&candidate.multihome_ip, &other.multihome_ip);
            if same_udp_scope {
                for (field, port) in &candidate_udp {
                    if other_udp.iter().any(|(_, other_port)| other_port == port) {
                        return Err(error(
                            ErrorCode::OperationRefused,
                            format!("UDP port {port} conflicts with '{}'", other.name),
                        )
                        .with_fields([*field]));
                    }
                }
            }
            if candidate.rcon_enabled
                && candidate.rcon_port != 0
                && other.rcon_enabled
                && other.rcon_port == candidate.rcon_port
                && same_bind_ip(&candidate.multihome_ip, &other.multihome_ip)
            {
                return Err(error(
                    ErrorCode::OperationRefused,
                    format!("RCON port {} conflicts with '{}'", candidate.rcon_port, other.name),
                )
                .with_fields(["rcon_port"]));
            }
        }
    }
    Ok(())
}

fn udp_ports(server: &Server) -> Vec<(&'static str, u16)> {
    let mut ports = vec![("port", server.port)];
    if let Some(udp) = server.udp_port {
        ports.push(("udp_port", udp));
    }
    ports
}

fn same_bind_ip(a: &str, b: &str) -> bool {
    let a = a.trim();
    let b = b.trim();
    a.is_empty() || b.is_empty() || a.eq_ignore_ascii_case(b)
}

fn conflict_reply(groups: Vec<GroupConflict>) -> ApiFailure {
    let fields: BTreeSet<String> = groups.iter().flat_map(|g| g.fields.iter().map(|f| f.field.clone())).collect();
    ApiFailure::Conflict(json!({
        "error": ErrorCode::RevisionConflict,
        "message": "Settings changed since editing began",
        "fields": fields.into_iter().collect::<Vec<_>>(),
        "groups": groups,
        "iniFiles": [],
    }))
}

struct AppliedEdit {
    server: Server,
    state: crate::engine::State,
    players: usize,
    changed_fields: Vec<String>,
    changed_passwords: Vec<String>,
    commit: Commit,
    cancel_auto_update: Option<Arc<AtomicBool>>,
    clear_auto_start_pause: bool,
    unlock_ini_dir: Option<std::path::PathBuf>,
    should_save: bool,
    rollback: RollbackFields,
}

// Saving releases both locks. A different stop may have started in the meantime.
fn apply_live_flags(engine: &Engine, id: &str, cancel_auto_update: Option<Arc<AtomicBool>>, clear_auto_start_pause: bool) {
    if cancel_auto_update.is_none() && !clear_auto_start_pause {
        return;
    }
    let config = engine.config();
    let Some(index) = config.servers.iter().position(|server| server.endpoint == id) else {
        return;
    };
    let mut live = engine.live();
    let Some(entry) = live.get_mut(index) else {
        return;
    };
    if clear_auto_start_pause && config.servers[index].auto_start {
        entry.auto_start_paused_until = None;
    }
    if !config.servers[index].auto_update
        && entry.state == crate::engine::State::Stopping
        && entry.in_countdown
        && cancel_auto_update.is_some_and(|token| Arc::ptr_eq(&token, &entry.cancel))
    {
        entry.cancel.store(true, Ordering::Relaxed);
        let group = entry.stop_group;
        crate::engine::call_off_group(&live, group);
    }
}

impl HostApi<'_> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn edit_profile(
        &self,
        engine: &Engine,
        id: &str,
        parsed: ParsedEdit,
        operation: &str,
        caller: &Caller,
        event: &mut AuditEvent,
        precreated_job: Option<String>,
        request_recorded: bool,
    ) -> std::result::Result<Value, ApiFailure> {
        let (_, profile_name) = profiles::find(engine, id)?;
        event.operation = operation.into();
        event.profile_id = Some(id.into());
        event.profile_name = Some(profile_name);

        // Pre-check physical folder collisions outside config/live locks (same_folder may stat/canonicalize).
        let checked_folders = self.check_folder_collision_outside_lock(engine, id, parsed.new_folder())?;

        self.run_job_with_failure(event, MutationPolicy::Privileged, precreated_job, request_recorded, |event| {
            self.commit_profile_edit(engine, id, parsed, checked_folders, caller, event)
        })
    }

    fn check_folder_collision_outside_lock(
        &self,
        engine: &Engine,
        id: &str,
        new_folder: Option<&str>,
    ) -> Result<Option<Vec<(String, String)>>> {
        let Some(new_folder) = new_folder.filter(|f| !f.trim().is_empty()) else {
            return Ok(None);
        };
        let others: Vec<(String, String, String)> = {
            let config = engine.config();
            config
                .servers
                .iter()
                .filter(|s| !s.endpoint.is_empty() && s.endpoint != id && !s.folder.trim().is_empty())
                .map(|s| (s.endpoint.clone(), s.name.clone(), s.folder.clone()))
                .collect()
        };
        for (_, other_name, other_folder) in &others {
            if crate::paths::host::same_folder(Path::new(other_folder), Path::new(new_folder)) {
                return Err(error(
                    ErrorCode::OperationRefused,
                    format!("Install folder is already used by '{other_name}'"),
                )
                .with_fields(["folder"]));
            }
        }
        Ok(Some(others.into_iter().map(|(ep, _, folder)| (ep, folder)).collect()))
    }

    fn commit_profile_edit(
        &self,
        engine: &Engine,
        id: &str,
        parsed: ParsedEdit,
        mut checked_folders: Option<Vec<(String, String)>>,
        caller: &Caller,
        event: &mut AuditEvent,
    ) -> std::result::Result<Value, ApiFailure> {
        let mut attempts = 0u8;
        let applied = loop {
            attempts += 1;
            let mut need_folder_recheck = false;
            let outcome = {
                let mut revisions = lock(&self.revisions);
                let mut config = engine.config();
                let Some(index) = config.servers.iter().position(|server| !id.is_empty() && server.endpoint == id) else {
                    return Err(profiles::no_server().into());
                };

                if let Some(expected) = &checked_folders {
                    let current: Vec<(String, String)> = config
                        .servers
                        .iter()
                        .filter(|s| !s.endpoint.is_empty() && s.endpoint != id && !s.folder.trim().is_empty())
                        .map(|s| (s.endpoint.clone(), s.folder.clone()))
                        .collect();
                    if &current != expected {
                        need_folder_recheck = true;
                        None
                    } else {
                        Some(self.apply_edit_under_locks(&mut revisions, &mut config, engine, index, id, &parsed, caller)?)
                    }
                } else {
                    Some(self.apply_edit_under_locks(&mut revisions, &mut config, engine, index, id, &parsed, caller)?)
                }
            };
            if let Some(applied) = outcome {
                break applied;
            }
            if need_folder_recheck && attempts < 3 {
                checked_folders = self.check_folder_collision_outside_lock(engine, id, parsed.new_folder())?;
                continue;
            }
            return Err(error(
                ErrorCode::OperationRefused,
                "Another profile's folder changed concurrently; retry the edit",
            )
            .with_fields(["folder"])
            .into());
        };
        let AppliedEdit {
            server: updated_server,
            state,
            players,
            changed_fields,
            changed_passwords,
            commit,
            cancel_auto_update,
            clear_auto_start_pause,
            unlock_ini_dir,
            should_save,
            rollback: rollback_values,
        } = applied;

        if should_save {
            if let Err(io_err) = engine.try_save() {
                // Roll back only the edited fields so concurrent host-written history stays intact.
                let mut config = engine.config();
                if let Some(server) = config.servers.iter_mut().find(|s| s.endpoint == id) {
                    rollback_values.restore(server);
                }
                return Err(error(ErrorCode::StateUnavailable, format!("Could not persist profile settings: {io_err}")).into());
            }
        }

        // Persist succeeded (or no save needed): now record revision attribution, apply live flags, and unlock INI.
        {
            let mut revisions = lock(&self.revisions);
            if revisions.commit(&caller.id, commit).is_err() && !changed_fields.is_empty() {
                let config = engine.config();
                if let Some(server) = config.servers.iter().find(|s| s.endpoint == id) {
                    for (group, group_edit) in &parsed.non_secret {
                        let sg = SettingsGroup::Profile {
                            profile_id: id.to_owned(),
                            group: group.clone(),
                        };
                        let live_fields = profiles::group_fields(server, group);
                        let written_fields = profiles::group_fields(&updated_server, group);
                        let editable: Vec<String> = live_fields.keys().cloned().collect();
                        let group_changed: Vec<String> = changed_fields
                            .iter()
                            .filter(|f| group_edit.fields.contains_key(*f) && live_fields.get(*f) == written_fields.get(*f))
                            .cloned()
                            .collect();
                        revisions.sync_and_record_changes(sg, editable, live_fields, group_changed, &caller.id);
                    }
                }
            }
            if !changed_passwords.is_empty() {
                revisions.record_secret_changes(
                    SettingsGroup::Profile {
                        profile_id: id.to_owned(),
                        group: ProfileGroup::Passwords,
                    },
                    profiles::PASSWORD_FIELDS,
                    changed_passwords,
                    &caller.id,
                );
            }
        }
        apply_live_flags(engine, id, cancel_auto_update, clear_auto_start_pause);
        if let Some(dir) = unlock_ini_dir {
            crate::ini::set_locked(&dir, false);
        }

        let new_revisions = profiles::revisions(&self.revision_key, &updated_server);
        event.profile_name = Some(updated_server.name.clone());
        event.changed_fields = changed_fields.clone();
        for group in parsed.non_secret.keys() {
            let name = profiles::group_name(group);
            if let Some(rev) = new_revisions.get(name) {
                event.revisions.insert(name.to_owned(), rev.clone());
            }
        }
        if parsed.passwords.is_some() {
            if let Some(rev) = new_revisions.get("passwords") {
                event.revisions.insert("passwords".to_owned(), rev.clone());
            }
        }

        let view = profiles::view(&self.revision_key, &self.host_id, &updated_server, state, players);
        Ok(json!({
            "profile": view,
            "changedFields": changed_fields,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_edit_under_locks(
        &self,
        revisions: &mut super::super::revisions::Revisions<'_>,
        config: &mut crate::config::Config,
        engine: &Engine,
        index: usize,
        id: &str,
        parsed: &ParsedEdit,
        caller: &Caller,
    ) -> std::result::Result<AppliedEdit, ApiFailure> {
        let current_server = &config.servers[index];
        let mut conflicts = Vec::new();
        let mut commit = Commit::default();

        for (group, group_edit) in &parsed.non_secret {
            let sg = SettingsGroup::Profile {
                profile_id: id.to_owned(),
                group: group.clone(),
            };
            let live_fields = profiles::group_fields(current_server, group);
            let editable: Vec<String> = live_fields.keys().cloned().collect();
            revisions.sync_group(sg.clone(), editable, live_fields);

            if let Some(strict_rev) = &parsed.strict_rename_revision {
                let current_rev = revisions.group_revision(&sg).unwrap_or_default();
                if &current_rev != strict_rev {
                    conflicts.push(GroupConflict {
                        group: sg.clone(),
                        base_revision: strict_rev.clone(),
                        current_revision: current_rev,
                        fields: vec![FieldConflict {
                            field: "name".into(),
                            current: Some(json!(current_server.name)),
                            last_change: revisions.last_change(&sg, "name").cloned(),
                        }],
                    });
                    continue;
                }
                let mut adjusted = BTreeMap::new();
                for (field, fe) in &group_edit.fields {
                    adjusted.insert(
                        field.clone(),
                        FieldEdit {
                            base: Some(json!(current_server.name)),
                            value: fe.value.clone(),
                        },
                    );
                }
                commit.groups.insert(
                    sg,
                    GroupEdit {
                        base_revision: group_edit.base_revision.clone(),
                        fields: adjusted,
                    },
                );
            } else {
                let fields = group_edit
                    .fields
                    .iter()
                    .map(|(k, v)| {
                        (
                            k.clone(),
                            FieldEdit {
                                base: v.base.clone(),
                                value: v.value.clone(),
                            },
                        )
                    })
                    .collect();
                commit.groups.insert(
                    sg,
                    GroupEdit {
                        base_revision: group_edit.base_revision.clone(),
                        fields,
                    },
                );
            }
        }

        if let Err(err) = revisions.check_commit(&commit) {
            match err {
                CommitError::Conflict(conflict) => conflicts.extend(conflict.groups),
                CommitError::Invalid(host_err) => return Err(host_err.into()),
            }
        }

        if let Some(pw) = &parsed.passwords {
            let current_pw_rev = profiles::password_revision(&self.revision_key, current_server);
            if current_pw_rev != pw.base_revision {
                let sg = SettingsGroup::Profile {
                    profile_id: id.to_owned(),
                    group: ProfileGroup::Passwords,
                };
                let fields = pw
                    .fields
                    .keys()
                    .map(|field| FieldConflict {
                        field: field.clone(),
                        current: None,
                        last_change: revisions.last_change(&sg, field).cloned(),
                    })
                    .collect();
                conflicts.push(GroupConflict {
                    group: sg,
                    base_revision: pw.base_revision.clone(),
                    current_revision: current_pw_rev,
                    fields,
                });
            }
        }

        if !conflicts.is_empty() {
            return Err(conflict_reply(conflicts));
        }

        #[cfg(target_os = "linux")]
        if !caller.allows(super::operators::Set::Operate)
            && current_server.messages.iter().any(|m| m.rcon)
            && parsed
                .non_secret
                .get(&ProfileGroup::Messages)
                .is_some_and(|g| g.fields.contains_key("messages") || g.fields.contains_key("pause_messages"))
        {
            return Err(error(
                ErrorCode::PermissionRequired,
                "Editing or unpausing RCON messages requires the operate permission",
            )
            .into());
        }

        // Build candidate to verify whole-profile invariants (safe_map_name, duplicate name/folder/port).
        let mut candidate = current_server.clone();
        let mut touched_fields = BTreeSet::new();
        for (group, group_edit) in &parsed.non_secret {
            for (field, fe) in &group_edit.fields {
                if let Some(val) = &fe.value {
                    apply_non_secret_field(&mut candidate, group, field, val)?;
                    touched_fields.insert(field.clone());
                }
            }
        }
        if (touched_fields.contains("map") || touched_fields.contains("custom_map")) && !candidate.safe_map_name() {
            return Err(invalid_field("map", "Map name is invalid or unsafe").into());
        }
        check_duplicates_in_memory(&config.servers, index, &candidate, &touched_fields)?;

        // Capture rollback values before mutating live config.
        let mut rollback_values = RollbackFields::default();
        let mut changed_fields = Vec::new();
        {
            let server = &mut config.servers[index];
            let (old_lock_ini, old_auto_update, old_auto_start) = (server.lock_ini, server.auto_update, server.auto_start);

            for (group, group_edit) in &parsed.non_secret {
                let before_map = profiles::group_fields(server, group);
                for (field, fe) in &group_edit.fields {
                    if let Some(val) = &fe.value {
                        let prev = before_map.get(field).cloned().unwrap_or(Value::Null);
                        if &prev != val {
                            rollback_values.non_secret.push((group.clone(), field.clone(), prev));
                            apply_non_secret_field(server, group, field, val)?;
                            changed_fields.push(field.clone());
                        }
                    }
                }
            }

            let mut changed_passwords = Vec::new();
            if let Some(pw) = &parsed.passwords {
                let prev_secret_meta = SecretRollbackMeta {
                    missing_secrets: server.missing_secrets.clone(),
                    kept: server.kept.clone(),
                    from_ini: server.from_ini.clone(),
                    pending_ini: server.pending_ini.clone(),
                };
                for (field, val) in &pw.fields {
                    let prev_val = match field.as_str() {
                        "rcon_password" => server.rcon_password.clone(),
                        "server_password" => server.server_password.clone(),
                        "webhook_url" => server.webhook_url.clone(),
                        _ => String::new(),
                    };
                    if apply_password_field(server, field, val.as_deref()) {
                        rollback_values.passwords.push((field.clone(), prev_val));
                        changed_fields.push(field.clone());
                        changed_passwords.push(field.clone());
                    }
                }
                if !changed_passwords.is_empty() {
                    rollback_values.secret_meta = Some(prev_secret_meta);
                }
            }

            // Lock ordering: config -> live (read-only snapshot; side effects apply after try_save succeeds).
            let live = engine.live();
            let (state, players) = live
                .get(index)
                .map_or((crate::engine::State::Stopped, 0), |entry| (entry.state, entry.players.len()));
            // Configure grants the schedule edit. Cancelling a running stop (possibly a group)
            // also requires the permission used by the explicit countdown cancel route.
            let cancel_auto_update = live
                .get(index)
                .filter(|entry| {
                    old_auto_update && !server.auto_update && entry.state == crate::engine::State::Stopping && entry.in_countdown
                })
                .filter(|_| caller.allows_check_permission(crate::checks::Permission::Operate))
                .map(|entry| entry.cancel.clone());
            let clear_auto_start_pause = !old_auto_start && server.auto_start;
            let unlock_ini_dir = (old_lock_ini && !server.lock_ini).then(|| server.ini_dir());
            let should_save = !config.no_save && !changed_fields.is_empty();
            Ok(AppliedEdit {
                server: server.clone(),
                state,
                players,
                changed_fields,
                changed_passwords,
                commit,
                cancel_auto_update,
                clear_auto_start_pause,
                unlock_ini_dir,
                should_save,
                rollback: rollback_values,
            })
        }
    }
}

struct SecretRollbackMeta {
    missing_secrets: Vec<String>,
    kept: Vec<crate::config::KeptSecret>,
    from_ini: Vec<String>,
    pending_ini: Vec<[String; 4]>,
}

#[derive(Default)]
struct RollbackFields {
    non_secret: Vec<(ProfileGroup, String, Value)>,
    passwords: Vec<(String, String)>,
    secret_meta: Option<SecretRollbackMeta>,
}

impl RollbackFields {
    fn restore(&self, server: &mut Server) {
        for (group, field, val) in &self.non_secret {
            let _ = apply_non_secret_field(server, group, field, val);
        }
        for (field, val) in &self.passwords {
            let _ = apply_password_field(server, field, Some(val.as_str()));
        }
        if let Some(meta) = &self.secret_meta {
            server.missing_secrets.clone_from(&meta.missing_secrets);
            server.kept.clone_from(&meta.kept);
            server.from_ini.clone_from(&meta.from_ini);
            server.pending_ini.clone_from(&meta.pending_ini);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn profile_webhook_edits_validate_destinations_and_allow_clearing() {
        let parse = |value: Value| {
            let body = json!({"revisions": {"passwords": {
                "baseRevision": "fixture", "fields": {"webhook_url": {"value": value}}
            }}});
            super::parse_edit(&super::Input(body.as_object().unwrap().clone()))
        };
        assert!(parse(json!("https://169.254.169.254/example")).is_err());
        assert!(parse(json!("https://user@example.org/hook")).is_err());
        assert!(parse(json!("https://example.org/hook")).is_ok());
        assert!(parse(json!("")).is_ok());
        assert!(parse(Value::Null).is_ok());
    }

    #[test]
    fn host_rejects_and_hides_password_arguments_on_every_platform() {
        let group = super::ProfileGroup::LaunchAndMap;
        let server = Server {
            extra_args: r#"-keep=1 ?Port=7777?serverADMINpassword="private-marker value""#.into(),
            ..Server::default()
        };
        assert!(super::validate_field_value(&group, "extra_args", &serde_json::json!(server.extra_args)).is_err());
        let shown = super::super::profiles::group_fields(&server, &group);
        assert_eq!(shown["extra_args"], "-keep=1 ?Port=7777");
    }

    use super::super::{validate_host_path_arg, HostApi, Reply};
    use crate::{
        config::{Config, Server},
        engine::{lock, Engine, State},
        host::{questions::QuestionSpec, TestClock, TestRandom},
        paths::own_dir,
    };
    use serde_json::{json, Value};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    const ALICE: &str = "Bearer synthetic-alice";
    const BOB: &str = "Bearer synthetic-bob";
    const HOST: &str = "fixture-host";
    const BASE: &str = "/api/host/1";

    fn two_server_engine() -> Arc<Engine> {
        Engine::new(
            Config {
                servers: vec![
                    Server {
                        name: "Island".into(),
                        endpoint: "srv-1".into(),
                        port: 7777,
                        rcon_port: 27020,
                        rcon_enabled: true,
                        folder: "/srv/ark/island".into(),
                        ..Server::default()
                    },
                    Server {
                        name: "Scorched".into(),
                        endpoint: "srv-2".into(),
                        port: 7787,
                        rcon_port: 27030,
                        rcon_enabled: true,
                        folder: "/srv/ark/scorched".into(),
                        ..Server::default()
                    },
                ],
                no_save: true,
                ..Config::default()
            },
            false,
        )
    }

    fn call(api: &HostApi<'_>, engine: &Arc<Engine>, path: &str, body: Value, auth: &str) -> Reply {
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

    #[test]
    fn a_persisted_profile_edit_never_cancels_a_replacement_countdown() {
        let engine = two_server_engine();
        engine.config().servers[0].auto_update = false;
        let previous = {
            let mut live = engine.live();
            for entry in live.iter_mut() {
                entry.state = State::Stopping;
                entry.in_countdown = true;
                entry.stop_group = Some(17);
            }
            std::mem::take(&mut live[0].cancel)
        };
        super::apply_live_flags(&engine, "srv-1", Some(previous), false);
        assert!(engine.live().iter().all(|entry| !entry.cancel.load(Ordering::Relaxed)));

        let current = engine.live()[0].cancel.clone();
        super::apply_live_flags(&engine, "srv-1", Some(current), false);
        assert!(engine.live().iter().all(|entry| entry.cancel.load(Ordering::Relaxed)));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn switching_off_updates_cancels_a_stop_group_only_with_operate() {
        use super::super::{
            operators::{self, Set},
            Authentication,
        };
        let dir = own_dir("host-profile-edit-countdown");
        let clock = Arc::new(TestClock::new(10_000));
        let random = TestRandom::new(51);
        let engine = two_server_engine();
        let api = HostApi::open_with_key(&dir, HOST.into(), b"fixture", &clock, &random, 8).unwrap();
        for entry in engine.live().iter_mut() {
            entry.state = State::Stopping;
            entry.in_countdown = true;
            entry.stop_group = Some(17);
        }
        let now = chrono::Utc::now();
        for (id, operate) in [("configure", false), ("operate", true)] {
            let mut sets = vec![Set::Read, Set::Configure];
            if operate {
                sets.push(Set::Operate);
            }
            let (_, token) = operators::mint(&dir, id.into(), sets, 7, id.into(), now).unwrap();
            let key = operators::authenticate(&dir, Some(&format!("Bearer {token}")), now).unwrap();
            engine.config().servers[0].auto_update = true;
            let initial = expect(
                call(&api, &engine, "/profiles/srv-1?include=settings", Value::Null, ALICE),
                "200 OK",
            );
            let body = json!({
                "hostId": HOST,
                "requestId": format!("switch-off-{id}"),
                "revisions": {"schedule": {
                    "baseRevision": initial["profile"]["revisions"]["schedule"],
                    "fields": {"auto_update": {"base": true, "value": false}}
                }}
            });
            let reply = api.dispatch_authenticated(
                &engine,
                "POST",
                &format!("{BASE}/profiles/srv-1/edit"),
                &body.to_string(),
                Authentication::Operator(&key),
                None,
            );
            if operate {
                expect(reply, "202 Accepted");
                assert!(!engine.config().servers[0].auto_update);
                assert!(engine.live().iter().all(|entry| entry.cancel.load(Ordering::Relaxed)));
            } else {
                let err = expect(reply, "403 Forbidden");
                assert_eq!(err["error"], "permission_required");
                assert!(engine.config().servers[0].auto_update);
                assert!(engine.live().iter().all(|entry| !entry.cancel.load(Ordering::Relaxed)));

                // Configure-only operators must also be denied custom RCON commands and RCON messages.
                let msg_rev = initial["profile"]["revisions"]["messages"].clone();
                for (req_id, fields) in [
                    ("rcon-cmd", json!({"broadcast_command": {"base": "", "value": "DestroyWildDinos"}})),
                    (
                        "rcon-msg",
                        json!({"messages": {"base": [], "value": [{"text": "DoExit", "rcon": true}]}}),
                    ),
                ] {
                    let rcon_body = json!({
                        "hostId": HOST,
                        "requestId": req_id,
                        "revisions": {"messages": {"baseRevision": msg_rev, "fields": fields}}
                    });
                    let denied = expect(
                        api.dispatch_authenticated(
                            &engine,
                            "POST",
                            &format!("{BASE}/profiles/srv-1/edit"),
                            &rcon_body.to_string(),
                            Authentication::Operator(&key),
                            None,
                        ),
                        "403 Forbidden",
                    );
                    assert_eq!(denied["error"], "permission_required");
                }
            }
        }
    }

    #[test]
    fn validate_host_path_arg_rejects_parent_components_and_nul() {
        for bad in ["../escape", "a/../b", "a\\..\\b", "foo\0bar", ".."] {
            let err = validate_host_path_arg("folder", bad).unwrap_err();
            assert_eq!(err.code, super::ErrorCode::InvalidRequest, "path: {bad}");
            assert_eq!(err.fields, ["folder"]);
        }
        for ok in ["", "/srv/ark/island", "C:\\ASA\\Island", "/srv/ark/v1..2/save"] {
            assert!(validate_host_path_arg("folder", ok).is_ok(), "path: {ok}");
        }
    }

    #[test]
    fn profile_rename_and_multi_group_edit_commit_and_detect_conflicts_without_leaking_secrets() {
        let dir = own_dir("host-profile-edit");
        let clock = Arc::new(TestClock::new(10_000));
        let random = TestRandom::new(41);
        let engine = two_server_engine();
        let api = HostApi::open_with_key(&dir, HOST.into(), b"fixture", &clock, &random, 8).unwrap();

        // Capabilities advertise profileEdit and profileRename.
        let caps = expect(api.dispatch(&engine, "GET", "/api/host/capabilities", "", ALICE, None), "200 OK");
        assert_eq!(caps["operations"]["profileEdit"], 1);
        assert_eq!(caps["operations"]["profileRename"], 1);

        // Read profile with settings; secrets are write-only states, never plaintext.
        engine.config().servers[0].rcon_password = "initial-secret-xyz".into();
        let initial = expect(
            call(&api, &engine, "/profiles/srv-1?include=settings", Value::Null, ALICE),
            "200 OK",
        );
        assert!(!initial.to_string().contains("initial-secret-xyz"));
        assert_eq!(initial["profile"]["settings"]["passwords"]["rcon_password"], "set");
        let rev_id_net = initial["profile"]["revisions"]["identity_and_network"].as_str().unwrap().to_owned();
        let rev_mods = initial["profile"]["revisions"]["mods"].as_str().unwrap().to_owned();
        let rev_pw = initial["profile"]["revisions"]["passwords"].as_str().unwrap().to_owned();

        // Rename via dedicated /rename route.
        let renamed = expect(
            call(
                &api,
                &engine,
                "/profiles/srv-1/rename",
                json!({
                    "hostId": HOST,
                    "requestId": "req-rename-1",
                    "name": "The Island",
                    "baseRevision": rev_id_net,
                    "oldName": "Island",
                }),
                ALICE,
            ),
            "202 Accepted",
        );
        assert!(renamed["jobId"].is_string());
        assert_eq!(renamed["profile"]["name"], "The Island");
        assert_eq!(engine.config().servers[0].name, "The Island");

        // Bob started editing from rev_id_net and edits `port` (a DIFFERENT field in identity_and_network) + `mods` + `passwords`:
        // Three-way merge succeeds despite Alice's rename!
        clock.set(11_000);
        let edited = expect(
            call(
                &api,
                &engine,
                "/profiles/srv-1/edit",
                json!({
                    "hostId": HOST,
                    "requestId": "req-edit-multi",
                    "revisions": {
                        "identity_and_network": {
                            "baseRevision": rev_id_net,
                            "fields": {
                                "port": { "base": 7777, "value": 7779 }
                            }
                        },
                        "mods": {
                            "baseRevision": rev_mods,
                            "fields": {
                                "mods": { "base": [], "value": [929420] }
                            }
                        },
                        "passwords": {
                            "baseRevision": rev_pw,
                            "fields": {
                                "rcon_password": { "value": "rotated-super-secret" },
                                "server_password": { "value": null }
                            }
                        }
                    }
                }),
                BOB,
            ),
            "202 Accepted",
        );
        assert!(!edited.to_string().contains("rotated-super-secret"));
        assert_eq!(engine.config().servers[0].name, "The Island");
        assert_eq!(engine.config().servers[0].port, 7779);
        assert_eq!(engine.config().servers[0].mods, vec![929420]);
        assert_eq!(engine.config().servers[0].rcon_password, "rotated-super-secret");

        // Alice now tries to edit `port` using her stale base value (7777) AND `rcon_password` using stale rev_pw -> 409 Conflict!
        clock.set(12_000);
        let conflict = expect(
            call(
                &api,
                &engine,
                "/profiles/srv-1/edit",
                json!({
                    "hostId": HOST,
                    "requestId": "req-conflict-1",
                    "revisions": {
                        "identity_and_network": {
                            "baseRevision": rev_id_net,
                            "fields": {
                                "port": { "base": 7777, "value": 7780 }
                            }
                        },
                        "passwords": {
                            "baseRevision": rev_pw,
                            "fields": {
                                "rcon_password": { "value": "alice-secret" }
                            }
                        }
                    }
                }),
                ALICE,
            ),
            "409 Conflict",
        );
        assert_eq!(conflict["error"], "revision_conflict");
        assert!(!conflict.to_string().contains("rotated-super-secret"));
        assert!(!conflict.to_string().contains("alice-secret"));
        let bob_id = api.caller_id(BOB);
        let groups = conflict["groups"].as_array().unwrap();
        assert_eq!(groups.len(), 2);
        let port_conflict = &groups[0]["fields"][0];
        assert_eq!(port_conflict["field"], "port");
        assert_eq!(port_conflict["current"], 7779);
        assert_eq!(port_conflict["lastChange"]["operator"], bob_id);
        assert_eq!(port_conflict["lastChange"]["atMs"], 11_000);
        let pw_conflict = &groups[1]["fields"][0];
        assert_eq!(pw_conflict["field"], "rcon_password");
        assert!(pw_conflict.get("current").is_none(), "secret value must never appear in conflict");
        assert_eq!(pw_conflict["lastChange"]["operator"], bob_id);
        assert_eq!(pw_conflict["lastChange"]["atMs"], 11_000);

        // Host-written fields are rejected with unknown_field.
        let host_field = expect(
            call(
                &api,
                &engine,
                "/profiles/srv-1/edit",
                json!({
                    "hostId": HOST,
                    "requestId": "req-host-field",
                    "revisions": {
                        "identity_and_network": {
                            "baseRevision": rev_id_net,
                            "fields": {
                                "history": { "base": [], "value": [] }
                            }
                        }
                    }
                }),
                ALICE,
            ),
            "400 Bad Request",
        );
        assert_eq!(host_field["error"], "unknown_field");

        // Path traversal on folder/backup_dir/cluster_dir rejected at API entry.
        let bad_path = expect(
            call(
                &api,
                &engine,
                "/profiles/srv-1/edit",
                json!({
                    "hostId": HOST,
                    "requestId": "req-bad-path",
                    "revisions": {
                        "identity_and_network": {
                            "baseRevision": rev_id_net,
                            "fields": {
                                "folder": { "base": "/srv/ark/island", "value": "/srv/ark/../etc" }
                            }
                        }
                    }
                }),
                ALICE,
            ),
            "400 Bad Request",
        );
        assert_eq!(bad_path["error"], "invalid_request");
        assert_eq!(bad_path["fields"], json!(["folder"]));

        // Duplicate name and duplicate port rejected with 409 operation_refused under reservation.
        let latest = expect(call(&api, &engine, "/profiles/srv-1", Value::Null, ALICE), "200 OK");
        let latest_rev = latest["profile"]["revisions"]["identity_and_network"].as_str().unwrap();
        let dup_name = expect(
            call(
                &api,
                &engine,
                "/profiles/srv-1/rename",
                json!({
                    "hostId": HOST,
                    "requestId": "req-dup-name",
                    "name": "scorched",
                    "baseRevision": latest_rev,
                    "oldName": "The Island",
                }),
                ALICE,
            ),
            "409 Conflict",
        );
        assert_eq!(dup_name["error"], "operation_refused");
        assert_eq!(dup_name["fields"], json!(["name"]));

        let dup_port = expect(
            call(
                &api,
                &engine,
                "/profiles/srv-1/edit",
                json!({
                    "hostId": HOST,
                    "requestId": "req-dup-port",
                    "revisions": {
                        "identity_and_network": {
                            "baseRevision": latest_rev,
                            "fields": {
                                "port": { "base": 7779, "value": 7787 }
                            }
                        }
                    }
                }),
                ALICE,
            ),
            "409 Conflict",
        );
        assert_eq!(dup_port["error"], "operation_refused");
        assert_eq!(dup_port["fields"], json!(["port"]));
    }

    #[test]
    fn profile_rename_drop_reply_after_commit_replays_exactly_once() {
        let dir = own_dir("host-profile-rename-replay");
        let clock = Arc::new(TestClock::new(1_000));
        let random = TestRandom::new(19);
        let engine = two_server_engine();
        let api = HostApi::open_with_key(&dir, HOST.into(), b"fixture", &clock, &random, 8).unwrap();

        let rev = expect(call(&api, &engine, "/profiles/srv-1", Value::Null, ALICE), "200 OK")["profile"]["revisions"]
            ["identity_and_network"]
            .as_str()
            .unwrap()
            .to_owned();
        let body = json!({
            "hostId": HOST,
            "requestId": "rename-drop-reply",
            "name": "Center",
            "baseRevision": rev,
            "oldName": "Island",
        });

        // First call commits; simulate reply dropped before reaching client.
        let dropped = expect(call(&api, &engine, "/profiles/srv-1/rename", body.clone(), ALICE), "202 Accepted");
        assert_eq!(engine.config().servers[0].name, "Center");

        // Even if another edit later changes the name, replaying the exact same requestId returns the stored result
        // without applying a second effect!
        engine.config().servers[0].name = "Ragnarok".into();
        let replayed = expect(call(&api, &engine, "/profiles/srv-1/rename", body.clone(), ALICE), "202 Accepted");
        assert_eq!(replayed, dropped);
        assert_eq!(engine.config().servers[0].name, "Ragnarok", "replay must not re-apply mutation");

        // Reusing the same requestId with a different body is refused with 409 request_id_reused.
        let mut altered = body;
        altered["name"] = json!("Valguero");
        let reused = expect(call(&api, &engine, "/profiles/srv-1/rename", altered, ALICE), "409 Conflict");
        assert_eq!(reused["error"], "request_id_reused");
        assert_eq!(reused["fields"], json!(["requestId"]));
    }

    #[test]
    fn concurrent_profile_edits_and_roster_history_writes_succeed_without_conflict_or_loss() {
        let dir = own_dir("host-profile-concurrent-roster");
        let clock = Arc::new(TestClock::new(2_000));
        let random = TestRandom::new(53);
        let engine = two_server_engine();
        let api = HostApi::open_with_key(&dir, HOST.into(), b"fixture", &clock, &random, 16).unwrap();

        let initial = expect(call(&api, &engine, "/profiles/srv-1", Value::Null, ALICE), "200 OK");
        let base_rev = initial["profile"]["revisions"]["identity_and_network"].as_str().unwrap().to_owned();

        // Spawn a background roster writer continuously mutating `server.history` while two clients edit different fields.
        let stop = AtomicBool::new(false);
        let (reply_a, reply_b, written_players) = std::thread::scope(|scope| {
            let roster = scope.spawn(|| {
                let mut tick = 0u32;
                while !stop.load(Ordering::Relaxed) || tick < 20 {
                    {
                        let mut config = engine.config();
                        config.servers[0].remember_player(&format!("Player{tick}"), &format!("eos-{tick}"), true);
                    }
                    tick += 1;
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                tick
            });

            let client_a = scope.spawn(|| {
                call(
                    &api,
                    &engine,
                    "/profiles/srv-1/edit",
                    json!({
                        "hostId": HOST,
                        "requestId": "concurrent-a",
                        "revisions": {
                            "identity_and_network": {
                                "baseRevision": base_rev,
                                "fields": {
                                    "name": { "base": "Island", "value": "Island Prime" }
                                }
                            }
                        }
                    }),
                    ALICE,
                )
            });

            let client_b = scope.spawn(|| {
                call(
                    &api,
                    &engine,
                    "/profiles/srv-1/edit",
                    json!({
                        "hostId": HOST,
                        "requestId": "concurrent-b",
                        "revisions": {
                            "identity_and_network": {
                                "baseRevision": base_rev,
                                "fields": {
                                    "max_players": { "base": 32, "value": 90 }
                                }
                            }
                        }
                    }),
                    BOB,
                )
            });

            let res_a = client_a.join().unwrap();
            let res_b = client_b.join().unwrap();
            stop.store(true, Ordering::Relaxed);
            let written_players = roster.join().unwrap() as usize;
            (expect(res_a, "202 Accepted"), expect(res_b, "202 Accepted"), written_players)
        });
        assert!(reply_a["jobId"].is_string());
        assert!(reply_b["jobId"].is_string());

        let config = engine.config();
        assert_eq!(config.servers[0].name, "Island Prime");
        assert_eq!(config.servers[0].max_players, 90);
        assert_eq!(config.servers[0].history.len(), written_players.min(1000));
    }

    #[test]
    fn state_full_within_seven_day_window_raises_notice_and_exempts_safety_stop() {
        let dir = own_dir("host-api-state-full-notice");
        let clock = Arc::new(TestClock::new(1_000));
        let random = TestRandom::new(71);
        let engine = two_server_engine();
        engine.live()[0].state = State::Starting;
        let api = HostApi::open_with_key(&dir, HOST.into(), b"fixture", &clock, &random, 8).unwrap();

        // Fill the request table to 50,000 records all finished within the 7-day window.
        lock(&api.state)
            .db()
            .db
            .execute_batch(
                "WITH RECURSIVE ids(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM ids WHERE n<50000)
                 INSERT INTO requests(id, caller, host, operation, digest, finished_ms, result)
                 SELECT 'r-' || n, 'caller', 'fixture-host', '/op', 'digest', 1000, '[202,{}]' FROM ids;",
            )
            .unwrap();

        let rev = expect(call(&api, &engine, "/profiles/srv-1", Value::Null, ALICE), "200 OK")["profile"]["revisions"]
            ["identity_and_network"]
            .as_str()
            .unwrap()
            .to_owned();
        let refused = expect(
            call(
                &api,
                &engine,
                "/profiles/srv-1/rename",
                json!({
                    "hostId": HOST,
                    "requestId": "blocked-by-7d-window",
                    "name": "Blocked",
                    "baseRevision": rev,
                    "oldName": "Island",
                }),
                ALICE,
            ),
            "503 Service Unavailable",
        );
        assert_eq!(refused["error"], "state_full");
        assert!(
            lock(&engine.notices).keys().any(|key| key == "host-state-full"),
            "expected host-state-full notice"
        );

        // Safety stop remains exempt and succeeds!
        let stopped = expect(
            call(
                &api,
                &engine,
                "/profiles/srv-1/stop",
                json!({"hostId": HOST, "requestId": "safety-stop-exempt", "minutes": 0}),
                ALICE,
            ),
            "202 Accepted",
        );
        assert!(stopped["jobId"].is_string());
        engine.live()[0].state = State::Stopped;
    }

    #[test]
    fn host_api_persists_questions_across_restart() {
        let dir = own_dir("host-api-questions-restart");
        let clock = Arc::new(TestClock::new(1_000));
        let random = TestRandom::new(83);
        let engine = two_server_engine();

        let qid = {
            let api = HostApi::open_with_key(&dir, HOST.into(), b"fixture", &clock, &random, 8).unwrap();
            let mut state = lock(&api.state);
            let id = lock(&api.questions)
                .raise_persisted(
                    state.db_mut(),
                    QuestionSpec {
                        server: "srv-1".into(),
                        choices: vec!["keep_running".into(), "force_stop".into()],
                        timeout_default: "keep_running".into(),
                        deadline_ms: 5_000,
                        started_by: "automatic".into(),
                    },
                )
                .unwrap()
                .id;
            id
        };

        // Reopen HostApi on the same directory: the pending question is reloaded from SQLite.
        let api = HostApi::open_with_key(&dir, HOST.into(), b"fixture", &clock, &random, 8).unwrap();
        let pending = expect(call(&api, &engine, "/questions", Value::Null, ALICE), "200 OK");
        assert_eq!(pending["questions"][0]["id"], qid);
        let answered = expect(
            call(
                &api,
                &engine,
                &format!("/questions/{qid}/answer"),
                json!({"hostId": HOST, "requestId": "ans-1", "choice": "force_stop"}),
                ALICE,
            ),
            "202 Accepted",
        );
        assert_eq!(answered["answer"]["choice"], "force_stop");
        drop(api);

        // Reopen again: question stays resolved and a second answer gets 409 question_answered.
        let api = HostApi::open_with_key(&dir, HOST.into(), b"fixture", &clock, &random, 8).unwrap();
        let again = expect(
            call(
                &api,
                &engine,
                &format!("/questions/{qid}/answer"),
                json!({"hostId": HOST, "requestId": "ans-2", "choice": "keep_running"}),
                BOB,
            ),
            "409 Conflict",
        );
        assert_eq!(again["error"], "question_answered");
    }

    #[test]
    fn validates_cluster_id_events_platforms_and_rcon_commands() {
        use super::ProfileGroup;
        assert!(super::validate_field_value(&ProfileGroup::LaunchAndMap, "cluster_id", &json!("")).is_ok());
        assert!(super::validate_field_value(&ProfileGroup::LaunchAndMap, "cluster_id", &json!("Main_Cluster-1")).is_ok());
        for bad in ["../escape", "bad cluster", "a?Port=1", &"a".repeat(65)] {
            assert!(
                super::validate_field_value(&ProfileGroup::LaunchAndMap, "cluster_id", &json!(bad)).is_err(),
                "cluster_id should reject: {bad}"
            );
        }

        assert!(super::validate_field_value(&ProfileGroup::LiveSettings, "active_event", &json!("")).is_ok());
        assert!(super::validate_field_value(&ProfileGroup::LiveSettings, "active_event", &json!("Winter_2026")).is_ok());
        assert!(super::validate_field_value(&ProfileGroup::LiveSettings, "active_event", &json!("Winter -NoBattlEye")).is_err());

        assert!(super::validate_field_value(&ProfileGroup::LaunchAndMap, "platforms", &json!(["PC", "PS5", "XSX"])).is_ok());
        assert!(super::validate_field_value(&ProfileGroup::LaunchAndMap, "platforms", &json!(["PC", "ALL"])).is_ok());
        assert!(super::validate_field_value(&ProfileGroup::LaunchAndMap, "platforms", &json!(["PC -NoBattlEye"])).is_err());

        let bad_events =
            json!([{"name": "Bad", "code": "Winter -flag", "is_mod": false, "scheduled": true, "start": [1, 1], "end": [1, 2]}]);
        assert!(super::validate_field_value(&ProfileGroup::Schedule, "events", &bad_events).is_err());
        let ok_events = json!([{"name": "Good", "code": "Birthday", "is_mod": false, "scheduled": true, "start": [6, 5], "end": [6, 17]}]);
        assert!(super::validate_field_value(&ProfileGroup::Schedule, "events", &ok_events).is_ok());

        for field in ["broadcast_command", "countdown_command", "shutdown_command"] {
            assert!(super::validate_field_value(&ProfileGroup::Messages, field, &json!("Broadcast {text}")).is_ok());
            assert!(super::validate_field_value(&ProfileGroup::Messages, field, &json!("Broadcast\nDoExit")).is_err());
        }
        let bad_msg = json!([{"text": "SaveWorld\r\nDoExit", "rcon": true}]);
        assert!(super::validate_field_value(&ProfileGroup::Messages, "messages", &bad_msg).is_err());
    }
}
