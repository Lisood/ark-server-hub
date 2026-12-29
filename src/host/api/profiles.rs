use std::collections::BTreeMap;

use ring::hmac;
use serde_json::{json, Map, Value};

use crate::{
    config::Server,
    engine::{Engine, Live, State},
};

use super::super::{canonical_digest, hex, revisions::ProfileGroup};
use super::{error, ErrorCode, HostError};

fn state_name(state: State) -> String {
    state.label().to_ascii_lowercase()
}

pub(super) fn snapshots(engine: &Engine) -> Vec<(Server, State, usize)> {
    let config = engine.config();
    let live = engine.live();
    config
        .servers
        .iter()
        .zip(live.iter())
        .filter(|(server, _)| !server.endpoint.is_empty())
        .map(|(server, live)| (server.clone(), live.state, live.players.len()))
        .collect()
}

/// Seconds left of each running stop or restart countdown, by profile id.
pub(super) fn countdowns(engine: &Engine) -> std::collections::BTreeMap<String, u32> {
    let config = engine.config();
    let live = engine.live();
    config
        .servers
        .iter()
        .zip(live.iter())
        .filter(|(server, _)| !server.endpoint.is_empty())
        .filter_map(|(server, live)| live.countdown.map(|left| (server.endpoint.clone(), left)))
        .collect()
}

/// What each server waits in line to do, by profile id.
pub(super) fn waiting(engine: &Engine) -> std::collections::BTreeMap<String, crate::engine::Waiting> {
    let config = engine.config();
    let waiting = engine.waiting_snapshot(&engine.live());
    config
        .servers
        .iter()
        .zip(waiting)
        .filter(|(server, _)| !server.endpoint.is_empty())
        .filter_map(|(server, waiting)| waiting.map(|job| (server.endpoint.clone(), job)))
        .collect()
}

pub(super) fn snapshot(engine: &Engine, id: &str) -> Result<(Server, State, usize), HostError> {
    let config = engine.config();
    let live = engine.live();
    config
        .servers
        .iter()
        .zip(live.iter())
        .find(|(server, _)| !id.is_empty() && server.endpoint == id)
        .map(|(server, live)| (server.clone(), live.state, live.players.len()))
        .ok_or_else(no_server)
}

pub(super) fn find(engine: &Engine, id: &str) -> Result<(usize, String), HostError> {
    let config = engine.config();
    config
        .servers
        .iter()
        .enumerate()
        .find(|(_, server)| !id.is_empty() && server.endpoint == id)
        .map(|(index, server)| (index, server.name.clone()))
        .ok_or_else(no_server)
}

pub(super) fn no_server() -> HostError {
    error(ErrorCode::ServerNotFound, "Profile not found").with_fields(["profileId"])
}

/// The same refusal for a server its owner keeps from tools. The caller already has it in its server list, so this
/// says what to change instead of claiming it is gone.
pub(super) fn hidden_server() -> HostError {
    error(
        ErrorCode::ServerNotFound,
        "This server is hidden from tools, so this is not available here. On the server PC, change that in App settings, CLI and MCP.",
    )
    .with_fields(["profileId"])
}

pub(super) const PASSWORD_FIELDS: [&str; 3] = ["rcon_password", "server_password", "webhook_url"];

pub(super) const NON_SECRET_GROUPS: [ProfileGroup; 9] = [
    ProfileGroup::IdentityAndNetwork,
    ProfileGroup::LaunchAndMap,
    ProfileGroup::Mods,
    ProfileGroup::Schedule,
    ProfileGroup::Messages,
    ProfileGroup::Backups,
    ProfileGroup::Alerts,
    ProfileGroup::LiveSettings,
    ProfileGroup::AdminLists,
];

pub(super) fn parse_group(name: &str) -> Option<ProfileGroup> {
    Some(match name {
        "identity_and_network" => ProfileGroup::IdentityAndNetwork,
        "passwords" => ProfileGroup::Passwords,
        "launch_and_map" => ProfileGroup::LaunchAndMap,
        "mods" => ProfileGroup::Mods,
        "schedule" => ProfileGroup::Schedule,
        "messages" => ProfileGroup::Messages,
        "backups" => ProfileGroup::Backups,
        "alerts" => ProfileGroup::Alerts,
        "live_settings" => ProfileGroup::LiveSettings,
        "admin_lists" => ProfileGroup::AdminLists,
        _ => return None,
    })
}

pub(super) fn group_name(group: &ProfileGroup) -> &'static str {
    match group {
        ProfileGroup::IdentityAndNetwork => "identity_and_network",
        ProfileGroup::Passwords => "passwords",
        ProfileGroup::LaunchAndMap => "launch_and_map",
        ProfileGroup::Mods => "mods",
        ProfileGroup::Schedule => "schedule",
        ProfileGroup::Messages => "messages",
        ProfileGroup::Backups => "backups",
        ProfileGroup::Alerts => "alerts",
        ProfileGroup::LiveSettings => "live_settings",
        ProfileGroup::AdminLists => "admin_lists",
    }
}

pub(super) fn view(secret: &hmac::Key, host: &str, server: &Server, state: State, players: usize) -> Value {
    json!({"hostId": host, "id": server.endpoint, "name": server.name, "map": server.map,
        "state": state_name(state), "playersOnline": players, "revisions": revisions(secret, server)})
}

pub(super) fn settings_view(s: &Server, include_admins: bool) -> Value {
    let mut out = Map::new();
    for group in NON_SECRET_GROUPS {
        if group == ProfileGroup::AdminLists && !include_admins {
            continue;
        }
        out.insert(group_name(&group).into(), Value::Object(group_fields(s, &group)));
    }
    out.insert("passwords".into(), Value::Object(password_states(s)));
    Value::Object(out)
}

pub(super) fn password_states(s: &Server) -> Map<String, Value> {
    let state_of = |field: &str, hold_label: Option<&str>, value: &str| {
        if !value.is_empty() {
            "set"
        } else if s.has_kept_secret(field) || hold_label.is_some_and(|label| s.missing_secrets.iter().any(|m| m == label)) {
            "unreadable"
        } else {
            "unset"
        }
    };
    let mut map = Map::new();
    map.insert(
        "rcon_password".into(),
        json!(state_of("rcon_password", Some("The admin password"), &s.rcon_password)),
    );
    map.insert(
        "server_password".into(),
        json!(state_of("server_password", Some("The join password"), &s.server_password)),
    );
    map.insert("webhook_url".into(), json!(state_of("webhook_url", None, &s.webhook_url)));
    map
}

pub(super) fn password_revision(key: &hmac::Key, s: &Server) -> String {
    // The public revision must not let a client test password guesses offline.
    let secrets = json!({
        "rcon_password": s.rcon_password,
        "server_password": s.server_password,
        "webhook_url": s.webhook_url,
    });
    hex(hmac::sign(key, secrets.to_string().as_bytes()).as_ref())
}

pub(super) fn group_fields(s: &Server, group: &ProfileGroup) -> Map<String, Value> {
    macro_rules! fields {
        ($($field:ident),+ $(,)?) => {
            match json!({ $((stringify!($field)): s.$field),+ }) {
                Value::Object(map) => map,
                _ => unreachable!(),
            }
        };
    }
    // Select settings explicitly. Host-maintained history, versions and one-shot state stay out.
    match group {
        ProfileGroup::IdentityAndNetwork => fields!(
            name,
            folder,
            session_name,
            port,
            rcon_port,
            udp_port,
            rcon_enabled,
            max_players,
            multihome_ip,
            firewall_rule,
            hide_from_status,
            tool_access,
            tab_order
        ),
        ProfileGroup::LaunchAndMap => {
            let mut fields = fields!(
                map,
                custom_map,
                map_mod,
                saved_maps,
                battleye,
                platforms,
                no_wild_babies,
                force_respawn_dinos,
                no_game_analytics,
                no_hang_detection,
                no_anti_speed_hack,
                clamp_item_quality,
                exclusive_join,
                cluster_id,
                cluster_dir,
                use_server_api,
                auto_update_api,
                cpu_mask,
                cpu_extra,
                priority,
                lock_ini
            );
            fields.insert("extra_args".into(), json!(crate::launch::clean_extra_args(&s.extra_args)));
            fields
        }
        ProfileGroup::Mods => fields!(
            mods,
            disabled_mods,
            passive_mods,
            dev_mods,
            mod_names,
            auto_managed_mods,
            clean_mods_on_start,
            hold_empty_mods,
            reset_mods_on_restart,
            restart_on_mod_update,
            broadcast_mod,
            broadcast_mod_id
        ),
        ProfileGroup::Schedule => fields!(
            auto_start,
            auto_update,
            steam_auto_branch,
            update_check_minutes,
            update_warn_minutes,
            startup_timeout_minutes,
            skip_multi,
            restart_enabled,
            restart_time,
            restarts_per_day,
            auto_times,
            manual_times,
            restart_days,
            restart_update,
            warning_times,
            restart_every_hours,
            memory_restart_gb,
            respawn_after_restart,
            dino_wipe,
            dino_wipe_minutes,
            schedule_events,
            events,
            wipe_day,
            wipe_weeks,
            wipe_frequency
        ),
        ProfileGroup::Messages => fields!(
            messages,
            pause_messages,
            advanced_messages,
            console_timestamps,
            omit_start,
            countdown_command,
            shutdown_command,
            motd,
            motd_seconds,
            broadcast_command
        ),
        ProfileGroup::Backups => fields!(
            backup_dir,
            backup_minutes,
            max_backups,
            settings_backup,
            settings_backup_minutes,
            settings_backup_keep,
            player_backup,
            player_backup_keep,
            advanced_backups,
            include_profiles,
            include_cluster,
            tiered_backups,
            keep_all_hours,
            per_day_days,
            per_day,
            daily_days
        ),
        ProfileGroup::Alerts => fields!(alerts, alert_folder_name, alert_ten_seconds),
        ProfileGroup::LiveSettings => fields!(
            active_event,
            manual_event_mod,
            event_colour_chance,
            dynamic_enabled,
            dynamic_base,
            dynamic_tuning,
            dynamic_profiles,
            dynamic_override_id,
            dynamic_override_until,
            dynamic_paused
        ),
        ProfileGroup::AdminLists => fields!(manage_admins, admins, admin_tags),
        ProfileGroup::Passwords => Map::new(),
    }
}

pub(super) fn revisions(key: &hmac::Key, s: &Server) -> BTreeMap<String, String> {
    let mut revisions: BTreeMap<_, _> = NON_SECRET_GROUPS
        .into_iter()
        .map(|group| {
            let values = Value::Object(group_fields(s, &group));
            (group_name(&group).into(), canonical_digest(&values))
        })
        .collect();
    revisions.insert("passwords".into(), password_revision(key, s));
    revisions
}

pub(super) fn kill_facts(server: &Server, live: &Live) -> (Value, String) {
    let target = json!({"profileId": server.endpoint, "name": server.name, "state": state_name(live.state),
        "playersOnline": live.players.len(), "sizeBytes": null, "backup": null});
    let process = live.process.as_ref().map(|process| (process.pid(), process.created()));
    let run = canonical_digest(&json!([live.run_generation, process, live.on_loader, live.exit_asked]));
    (target, run)
}

pub(super) fn killable(live: &Live) -> bool {
    matches!(live.state, State::Running | State::Starting | State::Stopping)
}
