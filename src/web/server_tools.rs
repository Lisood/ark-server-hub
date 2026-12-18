//! Player lists, settings and other per-server actions shared by REST and the local tools.
use super::{decoded, Engine, Refusal, Reply, Server, State, Target, BAD_REQUEST, CONFLICT, LIST_MOVED, UNAVAILABLE};
use crate::{banlist, checks, ipc, settings_file};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::{path::Path, sync::Arc, time::Instant};

pub(super) fn route(
    engine: &Arc<Engine>,
    target: Target,
    method: &str,
    action: &str,
    query: &str,
    body: &str,
    pipe: bool,
) -> Option<Reply> {
    Some(match (method, action) {
        ("GET", "players") => players(engine, target),
        ("GET", "checks") => server_checks(engine, target, pipe),
        ("GET", "bans" | "whitelist") => player_list(target, action),
        ("GET", "mods") => {
            let s = target.server;
            let mods: Vec<_> = s
                .mods
                .iter()
                .map(|id| {
                    json!({
                        "id": id, "name": s.mod_names.get(id), "disabled": s.disabled_mods.contains(id),
                        "passive": s.passive_mods.contains(id), "dev": s.dev_mods.contains(id),
                    })
                })
                .collect();
            Ok(json!({ "id": target.id, "mods": mods }))
        }
        ("GET", "settings") => get_settings(engine, target, query, pipe),
        ("GET", "schedule") => Ok(json!({ "id": target.id, "fields": schedule_fields(target.server) })),
        ("POST", "chat" | "broadcast") => message(engine, target, action, body, pipe),
        ("POST", "whitelist") => edit_whitelist(engine, target, body, pipe),
        ("POST", "mods") => edit_mods(engine, target, body, pipe),
        ("POST", "settings") => set_setting(engine, target, body, pipe),
        ("POST", "schedule") => edit_schedule(engine, target, body, pipe),
        ("POST", "wipe") => wipe(engine, target, body, pipe),
        _ => return None,
    })
}

fn from_body<T: serde::de::DeserializeOwned>(target: Target, action: &str, body: &str) -> Result<T, Refusal> {
    serde_json::from_str(body).map_err(|_| {
        target.refuse(
            BAD_REQUEST,
            "invalid_json",
            action,
            "Send a JSON object with the expected fields and types.",
        )
    })
}

pub(super) fn write_refusal(target: Target, action: &str, why: String) -> Refusal {
    if why == ipc::AFFECTS_HIDDEN_SERVER {
        target.refuse("403 Forbidden", "affects_hidden_server", action, why)
    } else if why == ipc::NO_LONGER_ALLOWED {
        target.refuse("403 Forbidden", "access_changed", action, why)
    } else if why == settings_file::RUNNING_LOCK {
        target.refuse(CONFLICT, "locked_while_running", action, why)
    } else if why.ends_with(settings_file::PENDING_ELSEWHERE) || why.ends_with(settings_file::PENDING_MEANWHILE) {
        target.refuse(CONFLICT, "pending_edits_conflict", action, why)
    } else if why == settings_file::REDACTED_VALUE {
        target.refuse(CONFLICT, "redacted_value", action, why)
    } else if why.ends_with(settings_file::FILE_CHANGED) {
        target.refuse(CONFLICT, "file_changed", action, why)
    } else if why.ends_with(settings_file::DUPLICATE_KEY) {
        target.refuse(CONFLICT, "duplicate_key", action, why)
    } else {
        target.refuse(CONFLICT, format!("{action}_failed"), action, why)
    }
}

fn players(engine: &Engine, target: Target) -> Reply {
    let config = engine.config();
    let secrets = config.secret_values();
    let live = engine.live();
    let entry = live
        .get(target.index)
        .filter(|_| {
            config
                .servers
                .get(target.index)
                .is_some_and(|s| s.endpoint == target.server.endpoint)
        })
        .ok_or_else(|| target.refuse(CONFLICT, "server_changed", "players", LIST_MOVED))?;
    let clean = ipc::Redactor::with_live_secrets(secrets, &live);
    let players: Vec<_> = entry
        .players
        .iter()
        .filter(|p| p.id.len() == 32 && super::safe_player(&p.id))
        .map(|p| json!({ "id": p.id, "name": clean.text(&p.name, 64) }))
        .collect();
    Ok(json!({ "id": target.id, "players": players }))
}

fn server_checks(engine: &Engine, target: Target, pipe: bool) -> Reply {
    let (snapshot, facts) = {
        let config = engine.config();
        if config
            .servers
            .get(target.index)
            .is_none_or(|s| s.endpoint != target.server.endpoint || (pipe && !ipc::visible(s)))
        {
            return Err(target.refuse(CONFLICT, "server_changed", "checks", LIST_MOVED));
        }
        let now = Instant::now();
        let facts: Vec<_> = engine.live().iter().map(|l| checks::CheckLive::new(l, now)).collect();
        (config.clone(), facts)
    };
    let checks: Vec<_> = checks::issues_with_facts(&snapshot, &facts)
        .into_iter()
        .filter(|issue| {
            issue.servers.contains(&target.index)
                && (!pipe
                    || issue
                        .servers
                        .iter()
                        .chain(&issue.peers)
                        .all(|&i| snapshot.servers.get(i).is_some_and(ipc::visible)))
        })
        .map(|issue| {
            let level = if issue.level == checks::Level::Problem {
                "problem"
            } else {
                "advice"
            };
            json!({ "level": level, "text": issue.text })
        })
        .collect();
    Ok(json!({ "id": target.id, "checks": checks }))
}

fn player_list(target: Target, action: &str) -> Reply {
    if !Path::new(&target.server.folder).is_absolute() {
        return Err(target.refuse(CONFLICT, "install_folder_required", action, "Choose an install folder first."));
    }
    let ids = if action == "bans" {
        banlist::read(&target.server.ban_list())
    } else {
        crate::ini::read_text(&target.server.join_list()).map(|text| {
            let mut seen = std::collections::HashSet::new();
            text.lines()
                .map(|line| line.trim().to_ascii_lowercase())
                .filter(|id| banlist::valid_id(id) && seen.insert(id.clone()))
                .collect()
        })
    }
    .map_err(|err| {
        target.refuse(
            CONFLICT,
            "player_list_unavailable",
            action,
            format!("Could not read the player list: {err}"),
        )
    })?;
    Ok(json!({ "id": target.id, (action): ids }))
}

fn get_settings(engine: &Engine, target: Target, query: &str, pipe: bool) -> Reply {
    let file = ipc::query_value(query, "file").map(decoded).unwrap_or_default();
    let name = settings_file::ini_filename(&file)
        .ok_or_else(|| target.refuse(BAD_REQUEST, "invalid_file", "settings", "Choose game or gus for file."))?;
    // A tool's reply is at most 1 MiB, so a larger file, as waiting or on disk, isn't even decoded for one.
    let most = if pipe { settings_file::MAX_INI_BYTES } else { 4 << 20 };
    let text = settings_file::read_ini_within(target.server, name, most).map_err(|why| {
        if why != settings_file::TOO_LARGE {
            return write_refusal(target, "settings", why);
        }
        let most = most / 1024;
        target.refuse(
            "413 Payload Too Large",
            "settings_too_large",
            "settings",
            format!("{name} is larger than {most} KB. Open it in the app."),
        )
    })?;
    let clean = ipc::Redactor::with_live_secrets(engine.config().secret_values(), &engine.live());
    // The owner's own file, bounded by its size for tools, so its lines are never cut.
    let lines: Vec<_> = text.lines().map(|line| clean.text(line, usize::MAX)).collect();
    Ok(json!({ "id": target.id, "file": file, "lines": lines }))
}

fn message(engine: &Engine, target: Target, action: &str, body: &str, pipe: bool) -> Reply {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Message {
        text: String,
    }
    let Message { text } = from_body(target, action, body)?;
    let text = text.trim();
    if text.is_empty() || text.len() > 512 || text.chars().any(char::is_control) || text.contains(['|', ';', '\u{2028}', '\u{2029}']) {
        return Err(target.refuse(
            BAD_REQUEST,
            "invalid_message",
            action,
            "Send one line of text up to 512 bytes, without command separators.",
        ));
    }
    if pipe {
        ipc::write_access(engine, target.server, action).map_err(|why| write_refusal(target, action, why))?;
    }
    let run = engine
        .active_run(target.index, &target.server.endpoint)
        .map_err(|why| write_refusal(target, action, why))?;
    let command = if action == "chat" {
        format!("ServerChat {text}")
    } else if !pipe || target.server.broadcast_command == crate::launch::BROADCAST_MOD_COMMAND {
        crate::launch::broadcast(target.server, text)
    } else {
        // A custom prefix is an arbitrary console command, which has its own tool permission.
        format!("Broadcast {text}")
    };
    let answer = engine.rcon_kept(&run, &command);
    let clean = ipc::Redactor::with_live_secrets(engine.config().secret_values(), &engine.live());
    match answer {
        Ok(mut answer) => {
            answer.text = clean.text(&answer.text, usize::MAX);
            Ok(target.console_reply(action, answer))
        }
        Err(why) => Err(target.refuse(UNAVAILABLE, "rcon_unavailable", action, clean.text(&why, 4096))),
    }
}

fn edit_whitelist(engine: &Engine, target: Target, body: &str, pipe: bool) -> Reply {
    #[derive(Default, Deserialize)]
    #[serde(default, deny_unknown_fields)]
    struct Edit {
        add: Vec<String>,
        remove: Vec<String>,
    }
    let Edit { add, remove } = from_body(target, "whitelist", body)?;
    if add.is_empty() && remove.is_empty() {
        return Err(target.refuse(
            BAD_REQUEST,
            "invalid_whitelist_edit",
            "whitelist",
            "Send at least one player ID to add or remove.",
        ));
    }
    if add.iter().chain(&remove).any(|id| !banlist::valid_id(id)) {
        return Err(target.refuse(BAD_REQUEST, "invalid_player_id", "whitelist", banlist::ID_HELP));
    }
    if !Path::new(&target.server.folder).is_absolute() {
        return Err(target.refuse(CONFLICT, "install_folder_required", "whitelist", "Choose an install folder first."));
    }
    let edits: Vec<_> = add
        .into_iter()
        .map(|id| (id.to_ascii_lowercase(), true))
        .chain(remove.into_iter().map(|id| (id.to_ascii_lowercase(), false)))
        .collect();
    engine
        .change_whitelist_as(target.server, &edits, pipe)
        .map_err(|why| write_refusal(target, "whitelist", why))?;
    Ok(target.reply("completed", "whitelist"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModFlag {
    id: u64,
    #[serde(default)]
    disabled: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModEdit {
    add: Option<Vec<u64>>,
    remove: Option<u64>,
    set: Option<ModFlag>,
    #[serde(default)]
    force: bool,
}

fn edit_mods(engine: &Arc<Engine>, target: Target, body: &str, pipe: bool) -> Reply {
    let edit: ModEdit = from_body(target, "mods", body)?;
    let valid = match (&edit.add, edit.remove, &edit.set) {
        (Some(ids), None, None) => !ids.is_empty() && !ids.contains(&0),
        (None, Some(id), None) => id != 0,
        (None, None, Some(set)) => set.id != 0,
        _ => false,
    };
    if !valid {
        return Err(target.refuse(
            BAD_REQUEST,
            "invalid_mod_edit",
            "mods",
            "Send exactly one of add, remove or set with positive mod IDs.",
        ));
    }
    if pipe {
        ipc::write_access(engine, target.server, "mods").map_err(|why| write_refusal(target, "mods", why))?;
    }
    engine
        .edit_server(&target.server.endpoint, |config, index, live| {
            let locked = config.lock_while_running;
            let s = &mut config.servers[index];
            if pipe && (!config.cli_enabled || !ipc::controls(s)) {
                return Err(ipc::NO_LONGER_ALLOWED.into());
            }
            if s.folder != target.server.folder {
                return Err(LIST_MOVED.into());
            }
            if locked && !edit.force && matches!(live.state, State::Starting | State::Running | State::Stopping) {
                return Err(settings_file::RUNNING_LOCK.into());
            }
            if live.state == State::Busy || live.state.is_steam_job() {
                return Err("Wait for the server's current work to finish before editing its mods.".into());
            }
            if let Some(ids) = edit.add {
                for id in ids {
                    s.add_mod(id);
                }
            }
            if let Some(id) = edit.remove {
                s.remove_mod(id);
            }
            if let Some(set) = edit.set {
                if !s.mods.contains(&set.id) {
                    return Err("That mod is not configured on this server.".into());
                }
                Server::set_mod_flag(&s.mods, &mut s.disabled_mods, set.id, set.disabled);
            }
            Ok(true)
        })
        .map_err(|why| write_refusal(target, "mods", why))?;
    Ok(target.reply("completed", "mods"))
}

fn set_setting(engine: &Arc<Engine>, target: Target, body: &str, pipe: bool) -> Reply {
    let edit: settings_file::SettingEdit = from_body(target, "settings", body)?;
    let file = edit
        .file()
        .map_err(|why| target.refuse(BAD_REQUEST, "invalid_setting", "settings", why))?;
    settings_file::edit_setting(engine, target.index, target.server, file, &edit, pipe)
        .map_err(|why| write_refusal(target, "settings", why))?;
    Ok(target.reply("completed", "settings"))
}

// Keep the readable and writable fields together. Wipe dates and commands are outside schedule edits.
macro_rules! schedule_fields {
    ($($field:ident: $ty:ty => $valid:expr),+ $(,)?) => {
        fn schedule_fields(s: &Server) -> Value {
            json!({ $((stringify!($field)): s.$field),+ })
        }

        fn apply_schedule(s: &mut Server, fields: Map<String, Value>) -> Result<bool, String> {
            let mut next = s.clone();
            let mut changed = false;
            for (field, value) in fields {
                match field.as_str() {
                    $(stringify!($field) => {
                        let value: $ty = serde_json::from_value(value).map_err(|_| format!("Invalid value for {field}."))?;
                        if !($valid)(&value) { return Err(format!("Invalid value for {field}.")); }
                        changed |= value != s.$field;
                        next.$field = value;
                    })+
                    _ => return Err("That schedule field is not editable.".into()),
                }
            }
            if changed { *s = next; }
            Ok(changed)
        }
    };
}

fn clock(value: &str) -> bool {
    chrono::NaiveTime::parse_from_str(value, "%H:%M").is_ok()
}

schedule_fields! {
    restart_enabled: bool => |_| true,
    restart_days: u8 => |n: &u8| *n <= 127,
    auto_times: bool => |_| true,
    restart_time: String => |time: &String| clock(time),
    restarts_per_day: u32 => |n: &u32| (1..=24).contains(n),
    manual_times: Vec<String> => |times: &Vec<String>| times.len() <= 24 && times.iter().all(|time| clock(time)),
    restart_update: bool => |_| true,
    warning_times: String => |text: &String| text.split([',', ';', ' ']).all(|part| part.is_empty() || part.parse::<u32>().is_ok_and(|n| n <= 120)),
    restart_every_hours: u32 => |n: &u32| *n <= crate::supervise::TIMED_HOURS_MOST,
    memory_restart_gb: u32 => |n: &u32| *n <= 512,
    auto_start: bool => |_| true,
    auto_update: bool => |_| true,
    update_check_minutes: u32 => |n: &u32| *n == 0 || crate::supervise::UPDATE_CHECK_CHOICES.contains(n),
    update_warn_minutes: Option<u32> => |n: &Option<u32>| n.is_none_or(|n| crate::supervise::UPDATE_WARN_CHOICES.contains(&n)),
    startup_timeout_minutes: u32 => |n: &u32| *n == 0 || crate::supervise::STARTUP_TIMEOUT_CHOICES.contains(n),
}

const RISKY_OFF: &str = "Risky actions are disabled in App settings.";
const CONFIRM: &str = "Set confirm to the server id to request this action.";

fn edit_schedule(engine: &Arc<Engine>, target: Target, body: &str, pipe: bool) -> Reply {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Edit {
        fields: Map<String, Value>,
        // Needed while a wipe is armed.
        #[serde(default)]
        confirm: Option<String>,
    }
    let Edit { fields, confirm } = from_body(target, "schedule", body)?;
    // Found on disk before the settings are held.
    let peers = if pipe {
        schedule_peers(engine, target.server)
    } else {
        SchedulePeers::default()
    };
    apply_schedule_edit(engine, target, fields, confirm, pipe, &peers)
}

fn apply_schedule_edit(
    engine: &Arc<Engine>,
    target: Target,
    fields: Map<String, Value>,
    confirm: Option<String>,
    pipe: bool,
    peers: &SchedulePeers,
) -> Reply {
    let SchedulePeers { install, saves, inputs } = peers;
    let invalid = |why| target.refuse(BAD_REQUEST, "invalid_schedule", "schedule", why);
    let mut bad = None;
    engine
        .edit_server_as(&target.server.endpoint, pipe, |config, index, live| {
            let server = &config.servers[index];
            if server.folder != target.server.folder {
                return Err(LIST_MOVED.into());
            }
            let mut next = server.clone();
            let changed = apply_schedule(&mut next, fields).inspect_err(|why| bad = Some(why.clone()))?;
            // Asked in the hold that changes the schedule, as the app may arm a wipe or turn on updates meanwhile.
            if pipe {
                // A profile added or repointed since the peers were found may share files they don't list.
                if sharing_inputs(&config.servers) != *inputs {
                    return Err(LIST_MOVED.into());
                }
                let controlled = |peers: &[String]| {
                    peers
                        .iter()
                        .all(|id| config.servers.iter().find(|s| &s.endpoint == id).is_none_or(ipc::controls))
                };
                if !config.cli_enabled || !ipc::controls(server) {
                    return Err(ipc::NO_LONGER_ALLOWED.into());
                }
                // The scheduled restart wipes an armed world, so any change to when it runs is a wipe's.
                if server.next_wipe.is_some() {
                    if !config.cli_allow_risky {
                        return Err(RISKY_OFF.into());
                    }
                    if confirm.as_deref() != Some(target.id) {
                        return Err(CONFIRM.into());
                    }
                    if !controlled(saves) {
                        return Err(ipc::AFFECTS_HIDDEN_SERVER.into());
                    }
                }
                // Each turned on can update the install, which every server on it shares, as can a start that applies an update.
                // With auto update on, any restart starts again through a waiting update.
                // Scheduled restarts happen only when on with at least one day picked.
                let restarts = |s: &Server| s.restart_enabled && s.restart_days & crate::schedule::ALL_DAYS != 0;
                let updates = |s: &Server| {
                    [
                        s.auto_update,
                        s.restart_update,
                        s.restart_update && restarts(s),
                        s.restart_every_hours > 0,
                        s.auto_update && restarts(s),
                        s.auto_update && s.memory_restart_gb > 0,
                    ]
                };
                let updating_start = !server.auto_start && next.auto_start && (next.auto_update || live.update_available);
                if (updating_start || updates(server).iter().zip(updates(&next)).any(|(was, now)| !was && now)) && !controlled(install) {
                    return Err(ipc::AFFECTS_HIDDEN_SERVER.into());
                }
            }
            config.servers[index] = next;
            Ok(changed)
        })
        .map_err(|why| match why.as_str() {
            _ if bad.is_some() => invalid(why),
            RISKY_OFF => target.refuse("403 Forbidden", "risky_disabled", "schedule", why),
            CONFIRM => target.refuse("428 Precondition Required", "confirmation_required", "schedule", why),
            LIST_MOVED if pipe => target.refuse(CONFLICT, "list_moved", "schedule", why),
            _ => write_refusal(target, "schedule", why),
        })?;
    Ok(target.reply("completed", "schedule"))
}

/// Each profile's id, install, save and settings folders, map, and whether its saves can be placed: what decides which
/// share files.
type SharingInputs = Vec<(String, String, std::path::PathBuf, std::path::PathBuf, String, bool)>;

fn sharing_inputs(servers: &[Server]) -> SharingInputs {
    servers
        .iter()
        .map(|s| {
            (
                s.endpoint.clone(),
                s.folder.clone(),
                s.saves_dir(),
                s.ini_dir(),
                s.map.clone(),
                crate::launch::alt_save_unusable(&s.extra_args),
            )
        })
        .collect()
}

#[derive(Default)]
struct SchedulePeers {
    install: Vec<String>,
    saves: Vec<String>,
    /// As they were when the peers were found, checked again in the hold.
    inputs: SharingInputs,
}

/// The other servers on this one's install, and those whose world its saves overlap. Reads the disk.
fn schedule_peers(engine: &Engine, target: &Server) -> SchedulePeers {
    let servers = engine.config().servers.clone();
    let inputs = sharing_inputs(&servers);
    // The server as it is in that copy, so its own save folder and map are among what the hold checks again.
    let found = servers.iter().find(|s| s.endpoint == target.endpoint).cloned();
    let Some(server) = found.filter(|s| !s.folder.trim().is_empty()) else {
        return SchedulePeers {
            inputs,
            ..SchedulePeers::default()
        };
    };
    let server = &server;
    let others: Vec<_> = servers
        .into_iter()
        .filter(|o| o.endpoint != server.endpoint && !o.folder.trim().is_empty())
        .collect();
    let install = others
        .iter()
        .filter(|o| ipc::same_tool_path(Path::new(&server.folder), Path::new(&o.folder)))
        .map(|o| o.endpoint.clone())
        .collect();
    let saves = others
        .iter()
        .filter(|o| engine.tool_saves_shared_with(server, |planned| planned.endpoint == o.endpoint))
        .map(|o| o.endpoint.clone())
        .collect();
    SchedulePeers { install, saves, inputs }
}

fn wipe(engine: &Arc<Engine>, target: Target, body: &str, pipe: bool) -> Reply {
    let body: Value = if body.is_empty() {
        Value::Null
    } else {
        from_body(target, "wipe", body)?
    };
    if body["confirm"].as_str() != Some(target.id) {
        return Err(target.refuse(
            "428 Precondition Required",
            "confirmation_required",
            "wipe",
            "Set confirm to the server id to request this action.",
        ));
    }
    let (done, result) = std::sync::mpsc::channel();
    let worker = engine.clone();
    let expected = target.server.clone();
    let index = target.index;
    std::thread::Builder::new()
        .spawn(move || {
            let outcome = worker.wipe_as(index, &expected, pipe);
            if let Err(std::sync::mpsc::SendError(Err(why))) = done.send(outcome) {
                worker.notify(Some(&expected), crate::notices::Tone::Bad, &format!("Server wipe: {why}"));
            }
        })
        .map_err(|error| {
            target.refuse(
                UNAVAILABLE,
                "wipe_unavailable",
                "wipe",
                format!("Could not start the wipe: {error}"),
            )
        })?;
    match result.recv_timeout(super::RESTORE_WAIT) {
        Ok(Ok(())) => Ok(target.reply("completed", "wipe")),
        Ok(Err(why)) => Err(write_refusal(target, "wipe", why)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Ok(target.reply(super::STARTED, "wipe")),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(target.refuse(
            super::FAILED,
            "wipe_failed",
            "wipe",
            "The wipe stopped before reporting its result. Check the app before starting the server.",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tool_schedule_edit_is_refused_when_a_profile_starts_sharing_after_its_peers_were_found() {
        let control = (crate::config::TOOL_ACCESS.len() - 1) as u8;
        let root = std::env::temp_dir().join(crate::config::new_id());
        let folder = |name: &str| root.join(name).to_string_lossy().into_owned();
        let servers = [("one", control, folder("one")), ("hidden", 0, folder("other"))].map(|(endpoint, tool_access, folder)| Server {
            endpoint: endpoint.into(),
            folder,
            tool_access,
            ..Server::default()
        });
        let engine = Engine::new(
            crate::config::Config {
                cli_enabled: true,
                no_save: true,
                servers: servers.into(),
                ..Default::default()
            },
            false,
        );
        let id = super::super::api_id(&engine.config().servers, 0);
        let checked = engine.server(0).unwrap();
        let target = Target {
            index: 0,
            id: &id,
            server: &checked,
        };
        let peers = schedule_peers(&engine, &checked);
        // Repointed onto the same install between finding the peers and the hold that applies the edit.
        engine.config().servers[1].folder = folder("one");
        let fields = |value: Value| value.as_object().unwrap().clone();
        let refused = apply_schedule_edit(&engine, target, fields(json!({ "auto_update": true })), None, true, &peers).unwrap_err();
        assert_eq!(refused.error, "list_moved");
        assert!(!engine.server(0).unwrap().auto_update);
        // Looked up again, the shared install is seen.
        let refused = edit_schedule(&engine, target, &json!({ "fields": { "auto_update": true } }).to_string(), true).unwrap_err();
        assert_eq!(refused.error, "affects_hidden_server");
    }

    /// A Control server and a hidden one on the same install.
    fn on_one_install(one: Server) -> (Arc<Engine>, String) {
        let control = (crate::config::TOOL_ACCESS.len() - 1) as u8;
        let folder = std::env::temp_dir().join(crate::config::new_id()).to_string_lossy().into_owned();
        let servers = vec![
            Server {
                endpoint: "one".into(),
                folder: folder.clone(),
                tool_access: control,
                ..one
            },
            Server {
                endpoint: "hidden".into(),
                folder,
                tool_access: 0,
                map: "Ragnarok_WP".into(),
                ..Server::default()
            },
        ];
        let engine = Engine::new(
            crate::config::Config {
                cli_enabled: true,
                cli_allow_risky: true,
                no_save: true,
                servers,
                ..Default::default()
            },
            false,
        );
        let id = super::super::api_id(&engine.config().servers, 0);
        (engine, id)
    }

    #[test]
    fn a_tool_schedule_edit_finds_the_worlds_it_shares_from_the_servers_current_map() {
        let (engine, id) = on_one_install(Server {
            map: "TheIsland_WP".into(),
            next_wipe: Some("armed".into()),
            ..Server::default()
        });
        let checked = engine.server(0).unwrap();
        let target = Target {
            index: 0,
            id: &id,
            server: &checked,
        };
        // Moved onto the hidden server's world after the request found the server, before the peers are looked up.
        engine.config().servers[0].map = "Ragnarok_WP".into();
        let refused = edit_schedule(
            &engine,
            target,
            &json!({ "fields": { "warning_times": "5" }, "confirm": id }).to_string(),
            true,
        )
        .unwrap_err();
        assert_eq!(refused.error, "affects_hidden_server");
    }

    #[test]
    fn a_tool_schedule_edit_that_gives_restarts_a_day_with_auto_update_on_counts_as_an_update() {
        let (engine, id) = on_one_install(Server {
            auto_update: true,
            restart_enabled: true,
            restart_days: 0,
            ..Server::default()
        });
        let checked = engine.server(0).unwrap();
        let target = Target {
            index: 0,
            id: &id,
            server: &checked,
        };
        let refused = edit_schedule(&engine, target, &json!({ "fields": { "restart_days": 1 } }).to_string(), true).unwrap_err();
        assert_eq!(refused.error, "affects_hidden_server");
        assert_eq!(engine.server(0).unwrap().restart_days, 0);
    }

    #[test]
    fn edit_mods_rechecks_cli_enabled_and_returns_access_changed_when_disabled() {
        let control = (crate::config::TOOL_ACCESS.len() - 1) as u8;
        let engine = Engine::new(
            crate::config::Config {
                cli_enabled: false,
                no_save: true,
                servers: vec![Server {
                    endpoint: "one".into(),
                    tool_access: control,
                    ..Server::default()
                }],
                ..Default::default()
            },
            false,
        );
        let id = super::super::api_id(&engine.config().servers, 0);
        let checked = engine.server(0).unwrap();
        let target = Target {
            index: 0,
            id: &id,
            server: &checked,
        };
        let refused = edit_mods(&engine, target, r#"{"add":[42]}"#, true).unwrap_err();
        assert_eq!((refused.status, refused.error.as_str()), ("403 Forbidden", "access_changed"));
        assert!(engine.server(0).unwrap().mods.is_empty());
    }
}
