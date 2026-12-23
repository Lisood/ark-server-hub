//! Host API handlers for players, RCON, bans, whitelist, admins, and logs (`/api/host/1/profiles/<id>/*`).

use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use serde_json::{json, Value};

use crate::{
    banlist,
    config::Server,
    engine::{lock, BanFailure, Engine, Live, State},
    host::revisions::{ProfileGroup, SettingsGroup},
    logwatch, paths,
    rcon::safe_player_id,
};

use super::{
    super::{
        audit::{AuditEvent, AuditOutcome, MutationPolicy, SafetyAction},
        canonical_digest,
        error::{ErrorCode, HostError},
        jobs::JobState,
    },
    error, invalid_field, job_reply, profiles, safety_state_failure, validate_host_path_arg, ApiFailure, Caller, HostApi, Input, Result,
    ACCEPTED, OK,
};

const MAX_MESSAGE_BYTES: usize = 512;
const MAX_RCON_COMMAND_BYTES: usize = 4096;
const DEFAULT_LOG_MAX_BYTES: u64 = 64 * 1024;
const MAX_LOG_MAX_BYTES: u64 = 256 * 1024;
const DEFAULT_LOG_MAX_LINES: usize = 500;
const MAX_LOG_MAX_LINES: usize = 2_000;
const DEFAULT_SEARCH_MAX_MATCHES: usize = 200;
const MAX_SEARCH_MAX_MATCHES: usize = 500;
const MAX_SEARCH_QUERY_BYTES: usize = 256;
const MAX_SEARCH_SCAN_BYTES: u64 = 16 * 1024 * 1024;
const MAX_LOG_LINE_BYTES: u64 = 64 * 1024;
const MAX_LOG_LINE_DISPLAY: usize = 4096;
const MAX_RCON_REPLY_DISPLAY: usize = 64 * 1024;
const MAX_AVAILABLE_LOGS: usize = 64;

fn state_name(state: State) -> String {
    state.label().to_ascii_lowercase()
}

fn is_save_world_command(command: &str) -> bool {
    command.trim().eq_ignore_ascii_case("saveworld")
}

fn command_verb_for_audit(command: &str) -> String {
    let trimmed = command.trim();
    if is_save_world_command(trimmed) {
        return "SaveWorld".into();
    }
    trimmed.split_whitespace().next().unwrap_or("rcon").chars().take(64).collect()
}

type RconOutcome = std::result::Result<crate::rcon::Answer, (bool, String)>;

#[cfg(test)]
type RconStub = Box<dyn FnMut(&str) -> RconOutcome>;

#[cfg(test)]
thread_local! {
    /// Answers RCON commands sent from this test thread in place of a live run, which Linux cannot hold yet.
    static RCON_STUB: std::cell::RefCell<Option<RconStub>> = std::cell::RefCell::new(None);
}

/// Sends `command` to the profile's current run. The error says whether it may already have been sent.
fn send_rcon(engine: &Engine, index: usize, profile_id: &str, command: &str) -> RconOutcome {
    #[cfg(test)]
    if let Some(outcome) = RCON_STUB.with(|stub| stub.borrow_mut().as_mut().map(|answer| answer(command))) {
        return outcome;
    }
    engine
        .active_run(index, profile_id)
        .map_err(|why| (false, why))
        .and_then(|run| engine.rcon_checked_on(&run, command))
}

fn make_redactor(engine: &Engine) -> crate::ipc::Redactor {
    let config = engine.config();
    let secrets = config.secret_values();
    let live = engine.live();
    crate::ipc::Redactor::with_live_secrets(secrets, &live)
}

fn read_server_copy(engine: &Engine, id: &str) -> Result<(usize, Server)> {
    let config = engine.config();
    config
        .servers
        .iter()
        .enumerate()
        .find(|(_, server)| !id.is_empty() && server.endpoint == id)
        .map(|(index, server)| (index, server.clone()))
        .ok_or_else(profiles::no_server)
}

fn require_install_folder(server: &Server) -> Result<()> {
    if !Path::new(server.folder.trim()).is_absolute() {
        return Err(error(ErrorCode::OperationRefused, "Choose an install folder first"));
    }
    Ok(())
}

fn read_whitelist_ids(server: &Server) -> Result<Vec<String>> {
    require_install_folder(server)?;
    crate::ini::read_text(&server.join_list())
        .map(|text| {
            let mut seen = std::collections::HashSet::new();
            text.lines()
                .map(|line| line.trim().to_ascii_lowercase())
                .filter(|id| banlist::valid_id(id) && seen.insert(id.clone()))
                .collect()
        })
        .map_err(|err| error(ErrorCode::OperationRefused, format!("Could not read the whitelist: {err}")))
}

fn read_ban_ids(server: &Server) -> Result<Vec<String>> {
    require_install_folder(server)?;
    banlist::read(&server.ban_list()).map_err(|err| error(ErrorCode::OperationRefused, format!("Could not read the ban list: {err}")))
}

fn parse_valid_id_array(input: &Input, field: &str) -> Result<Option<Vec<String>>> {
    let Some(value) = input.0.get(field) else {
        return Ok(None);
    };
    let items = value
        .as_array()
        .ok_or_else(|| invalid_field(field, "Expected an array of player IDs"))?;
    let mut ids = Vec::with_capacity(items.len());
    let mut seen = std::collections::HashSet::new();
    for item in items {
        let raw = item
            .as_str()
            .ok_or_else(|| invalid_field(field, "Every player ID must be a string"))?
            .trim();
        if !banlist::valid_id(raw) {
            return Err(invalid_field(field, banlist::ID_HELP));
        }
        let lower = raw.to_ascii_lowercase();
        if seen.insert(lower.clone()) {
            ids.push(lower);
        }
    }
    Ok(Some(ids))
}

/// The players to add and take off a list: as given in `add` and `remove`, or worked out from `set`, the whole
/// list wanted, against the list as it is now (`current`). None when `set` matches the list already.
fn changes_or_set(input: &Input, current: impl FnOnce() -> Result<Vec<String>>) -> Result<Option<(Vec<String>, Vec<String>)>> {
    let add = parse_valid_id_array(input, "add")?.unwrap_or_default();
    let remove = parse_valid_id_array(input, "remove")?.unwrap_or_default();
    if let Some(set) = parse_valid_id_array(input, "set")? {
        if !add.is_empty() || !remove.is_empty() {
            return Err(invalid_field("set", "Send set alone, or add and remove").with_fields(["set", "add", "remove"]));
        }
        let now: Vec<String> = current()?.iter().map(|id| id.to_ascii_lowercase()).collect();
        let add: Vec<String> = set.iter().filter(|id| !now.contains(id)).cloned().collect();
        let remove: Vec<String> = now.iter().filter(|id| !set.contains(id)).cloned().collect();
        return Ok((!add.is_empty() || !remove.is_empty()).then_some((add, remove)));
    }
    if add.is_empty() && remove.is_empty() {
        return Err(error(ErrorCode::InvalidRequest, "Supply at least one player ID in add or remove").with_fields(["add", "remove"]));
    }
    Ok(Some((add, remove)))
}

fn parse_optional_reason(input: &Input) -> Result<Option<String>> {
    let Some(value) = input.0.get("reason") else {
        return Ok(None);
    };
    let text = value.as_str().ok_or_else(|| invalid_field("reason", "Expected a string"))?.trim();
    if text.len() > MAX_MESSAGE_BYTES || text.chars().any(char::is_control) {
        return Err(invalid_field(
            "reason",
            "Reason must be at most 512 bytes with no control characters",
        ));
    }
    Ok((!text.is_empty()).then(|| text.to_owned()))
}

fn validate_message_text(raw: &str) -> Result<&str> {
    let text = raw.trim();
    if text.is_empty()
        || text.len() > MAX_MESSAGE_BYTES
        || text.chars().any(char::is_control)
        || text.contains(['|', ';', '\u{2028}', '\u{2029}'])
    {
        return Err(invalid_field(
            "text",
            "Send one line of text up to 512 bytes, without command separators",
        ));
    }
    Ok(text)
}

/// Applies an RCON `ListPlayers` answer onto `live` while preserving the partial-RCON invariant:
/// a partial answer (`!answer.complete`) marks `live.roster_partial = true` and NEVER drops known
/// players from `live.players`.
pub(super) fn apply_rcon_roster(live: &mut Live, answer: &crate::rcon::Answer) {
    let fresh = logwatch::players(&answer.text);
    if answer.complete {
        live.roster_partial = false;
        live.roster_pending = None;
        live.players = logwatch::keep_profiles(fresh, &live.players);
        live.roster_at = Some(Instant::now());
    } else {
        live.roster_partial = true;
        for player in fresh {
            if !live.players.iter().any(|existing| existing.id.eq_ignore_ascii_case(&player.id)) {
                live.players.push(player);
            }
        }
    }
}

fn merge_warning(body: &mut Value, extra: &str) {
    match body["warning"].as_str() {
        Some(existing) if !existing.contains(extra) => body["warning"] = json!(format!("{existing}. {extra}")),
        None => body["warning"] = json!(extra),
        _ => {}
    }
}

struct LogsQuery {
    log: Option<String>,
    cursor: Option<u64>,
    file_id: Option<String>,
    max_bytes: u64,
    max_lines: Option<usize>,
    search: Option<String>,
}

fn parse_logs_query(query: &str) -> Result<LogsQuery> {
    let mut parsed = LogsQuery {
        log: None,
        cursor: None,
        file_id: None,
        max_bytes: DEFAULT_LOG_MAX_BYTES,
        max_lines: None,
        search: None,
    };
    let mut saw_max_bytes = false;
    if query.is_empty() {
        return Ok(parsed);
    }
    for part in query.split('&') {
        let Some((key, raw_value)) = part.split_once('=') else {
            return Err(error(ErrorCode::InvalidRequest, "Invalid log query parameter"));
        };
        let value = crate::web::decoded(raw_value);
        match key {
            "log" if parsed.log.is_none() => {
                validate_host_path_arg("log", &value)?;
                if value.is_empty() || value.len() > 255 {
                    return Err(invalid_field("log", "Log name must be between 1 and 255 bytes"));
                }
                if !matches!(value.as_str(), "current" | "primary") && (value.contains(['/', '\\', ':']) || value == "." || value == "..") {
                    return Err(invalid_field(
                        "log",
                        "Log name must be 'current', 'primary', or a plain file name in the server logs folder",
                    ));
                }
                parsed.log = Some(value);
            }
            "cursor" if parsed.cursor.is_none() => {
                let offset = value
                    .parse::<u64>()
                    .map_err(|_| invalid_field("cursor", "Cursor must be a non-negative integer byte offset"))?;
                parsed.cursor = Some(offset);
            }
            "fileId" if parsed.file_id.is_none() => {
                if value.is_empty() || value.len() > 128 || !value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) {
                    return Err(invalid_field("fileId", "Invalid log file identity"));
                }
                parsed.file_id = Some(value);
            }
            "maxBytes" if !saw_max_bytes => {
                let bytes = value
                    .parse::<u64>()
                    .ok()
                    .filter(|&n| (1..=MAX_LOG_MAX_BYTES).contains(&n))
                    .ok_or_else(|| invalid_field("maxBytes", "maxBytes must be an integer from 1 to 262144"))?;
                parsed.max_bytes = bytes;
                saw_max_bytes = true;
            }
            "maxLines" if parsed.max_lines.is_none() => {
                let lines = value
                    .parse::<usize>()
                    .ok()
                    .filter(|&n| (1..=MAX_LOG_MAX_LINES).contains(&n))
                    .ok_or_else(|| invalid_field("maxLines", "maxLines must be an integer from 1 to 2000"))?;
                parsed.max_lines = Some(lines);
            }
            "search" if parsed.search.is_none() => {
                if value.contains('\0') {
                    return Err(invalid_field("search", "Search query must not contain NUL bytes"));
                }
                let trimmed = value.trim();
                if trimmed.is_empty() || trimmed.len() > MAX_SEARCH_QUERY_BYTES {
                    return Err(invalid_field(
                        "search",
                        "Search query must be between 1 and 256 non-whitespace bytes",
                    ));
                }
                parsed.search = Some(trimmed.to_owned());
            }
            _ => {
                return Err(error(
                    ErrorCode::InvalidRequest,
                    "Supported log query parameters are log, cursor, fileId, maxBytes, maxLines and search",
                ));
            }
        }
    }
    if parsed.search.is_some() && parsed.max_lines.is_some_and(|n| n > MAX_SEARCH_MAX_MATCHES) {
        return Err(invalid_field("maxLines", "Search maxLines must be an integer from 1 to 500"));
    }
    Ok(parsed)
}

fn list_available_logs(logs_dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(logs_dir) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for entry in entries.flatten() {
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if meta.file_type().is_symlink() || paths::is_reparse(&meta) || !meta.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.is_empty() && !name.contains(['/', '\\', '\0']) {
            names.push(name);
        }
    }
    names.sort();
    names.truncate(MAX_AVAILABLE_LOGS);
    names
}

fn resolve_log_path(server: &Server, requested: Option<&str>) -> (PathBuf, String) {
    let path = match requested {
        None | Some("current") => server.current_log(),
        Some("primary") => server.log_file(),
        Some(name) => server.logs_dir().join(name),
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "ShooterGame.log".into());
    (path, name)
}

fn file_identity_token(file: &File) -> Result<String> {
    let id =
        paths::FileId::of(file).map_err(|err| error(ErrorCode::OperationRefused, format!("Could not read log file identity: {err}")))?;
    Ok(canonical_digest(&json!(id)))
}

fn read_log_page(
    file: &mut File,
    file_size: u64,
    start_offset: u64,
    tail_align: bool,
    max_bytes: u64,
    max_lines: usize,
    redactor: &crate::ipc::Redactor,
) -> Result<(u64, u64, Vec<String>)> {
    if start_offset >= file_size {
        return Ok((file_size, file_size, Vec::new()));
    }
    file.seek(SeekFrom::Start(start_offset))
        .map_err(|err| error(ErrorCode::OperationRefused, format!("Could not seek log file: {err}")))?;
    let mut buf = Vec::new();
    file.take(max_bytes)
        .read_to_end(&mut buf)
        .map_err(|err| error(ErrorCode::OperationRefused, format!("Could not read log file: {err}")))?;
    let read_len = buf.len() as u64;
    let at_eof = start_offset.saturating_add(read_len) >= file_size;

    let (effective_start, slice) = if tail_align && start_offset > 0 {
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            (start_offset + pos as u64 + 1, &buf[pos + 1..])
        } else {
            (start_offset, buf.as_slice())
        }
    } else {
        (start_offset, buf.as_slice())
    };

    let mut taken: Vec<&[u8]> = Vec::new();
    for line_bytes in slice.split_inclusive(|&b| b == b'\n') {
        // A tail keeps reading to the end of its window and then keeps the newest lines.
        if !tail_align && taken.len() >= max_lines {
            break;
        }
        if !at_eof && !line_bytes.ends_with(b"\n") && !taken.is_empty() {
            break;
        }
        taken.push(line_bytes);
    }
    let skipped = taken.len().saturating_sub(max_lines);
    let effective_start = effective_start + taken[..skipped].iter().map(|line| line.len() as u64).sum::<u64>();
    let consumed: u64 = taken[skipped..].iter().map(|line| line.len() as u64).sum();
    let lines = taken[skipped..]
        .iter()
        .map(|line_bytes| {
            let text = String::from_utf8_lossy(line_bytes).trim_end_matches(['\r', '\n']).to_owned();
            redactor.text(&text, MAX_LOG_LINE_DISPLAY)
        })
        .collect();
    let next_cursor = effective_start.saturating_add(consumed);
    Ok((effective_start, next_cursor, lines))
}

struct SearchOutcome {
    matches: Vec<Value>,
    next_cursor: u64,
    scanned_bytes: u64,
    truncated: bool,
}

fn search_log_file(
    file: &mut File,
    file_size: u64,
    start_offset: u64,
    needle: &str,
    max_matches: usize,
    redactor: &crate::ipc::Redactor,
) -> Result<SearchOutcome> {
    if start_offset >= file_size {
        return Ok(SearchOutcome {
            matches: Vec::new(),
            next_cursor: file_size,
            scanned_bytes: 0,
            truncated: false,
        });
    }
    file.seek(SeekFrom::Start(start_offset))
        .map_err(|err| error(ErrorCode::OperationRefused, format!("Could not seek log file: {err}")))?;
    let mut reader = BufReader::new(file);
    let needle_lower = needle.to_lowercase();
    let mut offset = start_offset;
    let mut scanned = 0u64;
    let mut line_number = 0u64;
    let mut matches = Vec::new();
    let mut truncated = false;
    let mut raw = Vec::new();

    loop {
        if scanned >= MAX_SEARCH_SCAN_BYTES {
            truncated = offset < file_size;
            break;
        }
        raw.clear();
        let remaining = (MAX_SEARCH_SCAN_BYTES - scanned).min(MAX_LOG_LINE_BYTES);
        let read = (&mut reader)
            .take(remaining)
            .read_until(b'\n', &mut raw)
            .map_err(|err| error(ErrorCode::OperationRefused, format!("Could not search log file: {err}")))?;
        if read == 0 {
            break;
        }
        let line_offset = offset;
        offset = offset.saturating_add(read as u64);
        scanned = scanned.saturating_add(read as u64);
        line_number += 1;

        let text = String::from_utf8_lossy(&raw).trim_end_matches(['\r', '\n']).to_owned();
        let safe = redactor.text(&text, MAX_LOG_LINE_DISPLAY);
        if safe.to_lowercase().contains(&needle_lower) {
            if matches.len() >= max_matches {
                // Rewind nextCursor to this unreturned matching line so the caller can resume cleanly.
                offset = line_offset;
                truncated = true;
                break;
            }
            matches.push(json!({
                "offset": line_offset,
                "lineNumber": line_number,
                "line": safe,
            }));
        }
    }

    Ok(SearchOutcome {
        matches,
        next_cursor: offset,
        scanned_bytes: scanned,
        truncated,
    })
}

impl HostApi<'_> {
    #[allow(clippy::too_many_arguments)]
    fn mutate_with_safety_fallback(
        &self,
        engine: &Engine,
        input: &Input,
        caller: &Caller,
        path: &str,
        policy: MutationPolicy,
        unavailable: Option<&HostError>,
        work: impl FnOnce(&mut AuditEvent, Option<String>, bool) -> std::result::Result<Value, ApiFailure>,
    ) -> Result<(u16, Value)> {
        if let Some(why) = unavailable {
            if !matches!(policy, MutationPolicy::Safety(_)) {
                return Err(why.clone());
            }
            self.check_host(input)?;
            let mut event = self.request_event(input.request_id()?, caller);
            log::error!("Host state unavailable for {path}: {why}");
            return match work(&mut event, None, false) {
                Ok(value) => Ok((ACCEPTED, value)),
                Err(failure) => Ok(failure.into_reply()),
            };
        }
        self.mutate_with_job(engine, input, caller, path, policy, work)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_rcon_job(
        &self,
        engine: &Engine,
        index: usize,
        profile_id: &str,
        command: &str,
        event: &mut AuditEvent,
        policy: MutationPolicy,
        precreated_job: Option<String>,
        request_recorded: bool,
        extra: Value,
    ) -> std::result::Result<Value, ApiFailure> {
        let (job_id, unrecorded) = {
            let mut state = lock(&self.state);
            self.start_job(&mut state, event, policy, precreated_job, request_recorded, false)?
        };
        // Execute RCON with no locks held.
        let rcon_outcome = send_rcon(engine, index, profile_id, command);

        let redactor = make_redactor(engine);
        let (next_state, audit_outcome, payload): (JobState, AuditOutcome, Result<(Value, Option<String>)>) = match rcon_outcome {
            Ok(answer) if answer.complete => {
                let text = redactor.text(&answer.text, MAX_RCON_REPLY_DISPLAY);
                (
                    JobState::Succeeded,
                    AuditOutcome::Succeeded,
                    Ok((
                        json!({
                            "jobState": "succeeded",
                            "verified": true,
                            "response": text,
                            "responseComplete": true,
                        }),
                        None,
                    )),
                )
            }
            Ok(answer) => {
                let text = redactor.text(&answer.text, MAX_RCON_REPLY_DISPLAY);
                (
                    JobState::Unknown,
                    AuditOutcome::Unknown,
                    Ok((
                        json!({
                            "jobState": "unknown",
                            "verified": false,
                            "response": text,
                            "responseComplete": false,
                        }),
                        Some("The RCON reply was incomplete and execution could not be verified".into()),
                    )),
                )
            }
            Err((true, why)) => (
                JobState::Unknown,
                AuditOutcome::Unknown,
                Ok((
                    json!({
                        "jobState": "unknown",
                        "verified": false,
                        "response": Value::Null,
                        "responseComplete": false,
                    }),
                    Some(format!("The command was sent, but its execution could not be verified: {why}")),
                )),
            ),
            Err((false, why)) => (JobState::Failed, AuditOutcome::Failed, Err(error(ErrorCode::OperationRefused, why))),
        };

        let mut state = lock(&self.state);
        let clock = self.clock.as_ref();
        let finished = event.job_id.as_deref().map_or(Ok(()), |id| state.finish_job(id, next_state, clock));
        let safety_write_failed = finished
            .as_ref()
            .err()
            .is_some_and(|why| safety_state_failure(policy, &event.operation, why));
        if safety_write_failed {
            state.defer_safety_write(clock, event, policy, unrecorded);
        }
        state.audit_result(clock, event, audit_outcome);
        let final_job_id = if safety_write_failed {
            None
        } else {
            finished?;
            job_id
        };
        drop(state);

        let (mut body, extra_warning) = payload?;
        if let (Some(dst), Some(src)) = (body.as_object_mut(), extra.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        let mut reply = job_reply(body, final_job_id.as_deref(), unrecorded);
        if let Some(warning) = extra_warning {
            merge_warning(&mut reply, &warning);
        }
        Ok(reply)
    }

    pub(super) fn list_players(&self, engine: &Engine, id: &str, query: &str, caller: &Caller) -> Result<(u16, Value)> {
        let refresh = match query {
            "" | "refresh=false" => false,
            "refresh=true" => true,
            _ => {
                return Err(error(
                    ErrorCode::InvalidRequest,
                    "Only refresh=true or refresh=false is supported on player reads",
                ));
            }
        };
        let id = crate::web::decoded(id);
        let permitted = |server: &crate::config::Server| {
            !id.is_empty() && server.endpoint == id && (!caller.tool_controls || crate::ipc::visible(server))
        };
        let index = engine.config().servers.iter().position(permitted).ok_or_else(profiles::no_server)?;
        if refresh {
            let answer = send_rcon(engine, index, &id, "ListPlayers");
            let config = engine.config();
            let pos = config.servers.iter().position(permitted).ok_or_else(profiles::no_server)?;
            let answer = answer.map_err(|(_, why)| error(ErrorCode::OperationRefused, why))?;
            let mut live = engine.live();
            if let Some(entry) = live.get_mut(pos) {
                apply_rcon_roster(entry, &answer);
            }
        }

        let (state, partial, players, running_map) = {
            let config = engine.config();
            let secrets = config.secret_values();
            let live = engine.live();
            let (_, entry) = config
                .servers
                .iter()
                .zip(live.iter())
                .find(|(server, _)| permitted(server))
                .ok_or_else(profiles::no_server)?;
            let clean = crate::ipc::Redactor::with_live_secrets(secrets, &live);
            // A previously complete list stops proving absence after a disconnect,
            // a restart or a missed poll. Keep known names but flag the gap.
            let partial = !entry.has_fresh_roster();
            let players: Vec<Value> = entry
                .players
                .iter()
                .map(|p| {
                    json!({
                        "id": p.id,
                        "name": clean.text(&p.name, 64),
                        "profile": clean.text(&p.profile, 64),
                    })
                })
                .collect();
            (entry.state, partial, players, entry.roster_map().map(|map| clean.text(map, 256)))
        };
        let can_authorize_empty_maintenance = players.is_empty() && !partial;
        Ok((
            OK,
            json!({
                "profileId": id,
                "state": state_name(state),
                "runningMap": running_map,
                "partial": partial,
                "canAuthorizeEmptyMaintenance": can_authorize_empty_maintenance,
                "players": players,
            }),
        ))
    }

    pub(super) fn kick_player(
        &self,
        engine: &Engine,
        id: &str,
        path: &str,
        body: &str,
        caller: &Caller,
        unavailable: Option<&HostError>,
    ) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "playerId"], &["reason"])?;
        let player_id = input.text("playerId")?.trim();
        if !safe_player_id(player_id) {
            return Err(invalid_field("playerId", "Player ID must be 1 to 64 ASCII letters and digits"));
        }
        let reason = parse_optional_reason(&input)?;
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Safety(SafetyAction::Kick);
        self.mutate_with_safety_fallback(
            engine,
            &input,
            caller,
            path,
            policy,
            unavailable,
            |event, precreated_job, recorded| {
                let (index, name, running, online, partial) = {
                    let config = engine.config();
                    let live = engine.live();
                    let (index, (server, entry)) = config
                        .servers
                        .iter()
                        .zip(live.iter())
                        .enumerate()
                        .find(|(_, (s, _))| !id.is_empty() && s.endpoint == id)
                        .ok_or_else(profiles::no_server)?;
                    let online = entry.players.iter().any(|p| p.id.eq_ignore_ascii_case(player_id));
                    (
                        index,
                        server.name.clone(),
                        entry.state == State::Running,
                        online,
                        entry.is_roster_partial(),
                    )
                };
                if !running {
                    return Err(ApiFailure::from(error(ErrorCode::OperationRefused, "The server isn't running")));
                }
                if !online && !partial {
                    return Err(ApiFailure::from(
                        error(ErrorCode::PlayerNotFound, "That player isn't connected to this server").with_fields(["playerId"]),
                    ));
                }
                event.operation = "kick".into();
                event.profile_id = Some(id.clone());
                event.profile_name = Some(name);
                event.target = Some(player_id.to_owned());
                event.cause = reason;
                self.run_rcon_job(
                    engine,
                    index,
                    &id,
                    &format!("KickPlayer {player_id}"),
                    event,
                    policy,
                    precreated_job,
                    recorded,
                    json!({"profileId": id, "playerId": player_id}),
                )
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn ban_or_unban_player(
        &self,
        engine: &Engine,
        id: &str,
        path: &str,
        body: &str,
        caller: &Caller,
        banning: bool,
        unavailable: Option<&HostError>,
    ) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "playerId"], &["reason"])?;
        let raw_player = input.text("playerId")?.trim();
        if !banlist::valid_id(raw_player) {
            return Err(invalid_field("playerId", banlist::ID_HELP));
        }
        let player_id = raw_player.to_ascii_lowercase();
        let reason = parse_optional_reason(&input)?;
        let id = crate::web::decoded(id);
        let policy = if banning {
            MutationPolicy::Safety(SafetyAction::Ban)
        } else {
            MutationPolicy::Privileged
        };
        let op = if banning { "ban" } else { "unban" };
        self.mutate_with_safety_fallback(
            engine,
            &input,
            caller,
            path,
            policy,
            unavailable,
            |event, precreated_job, recorded| {
                let (index, name, online) = {
                    let config = engine.config();
                    let live = engine.live();
                    let (index, (server, entry)) = config
                        .servers
                        .iter()
                        .zip(live.iter())
                        .enumerate()
                        .find(|(_, (s, _))| !id.is_empty() && s.endpoint == id)
                        .ok_or_else(profiles::no_server)?;
                    let online = entry.players.iter().any(|p| p.id.eq_ignore_ascii_case(&player_id));
                    (index, server.name.clone(), online)
                };
                event.operation = op.into();
                event.profile_id = Some(id.clone());
                event.profile_name = Some(name);
                event.target = Some(player_id.clone());
                event.cause = reason;
                self.run_job(event, policy, precreated_job, recorded, || {
                    let mode = if banning && online { "rcon" } else { "file" };
                    let changed = match engine.change_ban_told(index, Some(&id), &player_id, banning, false) {
                        Ok(changed) => changed,
                        // The server was told and may hold the ban already: never report that as a failure.
                        Err(BanFailure { sent: true, why }) => {
                            return Ok(json!({
                                "profileId": id,
                                "playerId": player_id,
                                "mode": mode,
                                "jobState": "unknown",
                                "verified": false,
                                "warning": format!("The ban was sent, but it could not be verified: {why}"),
                            }))
                        }
                        Err(BanFailure { why, .. }) => return Err(error(ErrorCode::OperationRefused, why)),
                    };
                    Ok(json!({
                        "profileId": id,
                        "playerId": player_id,
                        "mode": mode,
                        "changed": changed,
                        "alreadyBanned": banning && !changed,
                    }))
                })
                .map_err(ApiFailure::from)
            },
        )
    }

    pub(super) fn message_players(&self, engine: &Engine, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "text"], &["kind", "playerId"])?;
        let text = validate_message_text(input.text("text")?)?;
        let explicit_player = match input.0.get("playerId") {
            Some(value) => {
                let raw = value.as_str().ok_or_else(|| invalid_field("playerId", "Expected a string"))?.trim();
                if !safe_player_id(raw) {
                    return Err(invalid_field("playerId", "Player ID must be 1 to 64 ASCII letters and digits"));
                }
                Some(raw.to_owned())
            }
            None => None,
        };
        let kind = match input.0.get("kind") {
            Some(value) => {
                let k = value.as_str().ok_or_else(|| invalid_field("kind", "Expected a string"))?;
                match k {
                    "chat" | "broadcast" | "whisper" | "server" => k,
                    _ => {
                        return Err(invalid_field(
                            "kind",
                            "Message kind must be 'chat', 'broadcast', 'whisper', or 'server'",
                        ));
                    }
                }
            }
            None => {
                if explicit_player.is_some() {
                    "whisper"
                } else {
                    "chat"
                }
            }
        };
        if kind == "whisper" && explicit_player.is_none() {
            return Err(invalid_field("playerId", "Whisper messages require a playerId"));
        }
        if kind != "whisper" && explicit_player.is_some() {
            return Err(invalid_field("playerId", "playerId is only valid for whisper messages"));
        }
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, recorded| {
            let (index, server) = read_server_copy(engine, &id)?;
            let command = match kind {
                "chat" => format!("ServerChat {text}"),
                "server" => crate::launch::chat(&server, text),
                "broadcast" => crate::launch::broadcast(&server, text),
                "whisper" => format!("ServerChatTo \"{}\" {text}", explicit_player.as_deref().unwrap_or_default()),
                _ => unreachable!(),
            };
            event.operation = "player_message".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(server.name.clone());
            event.target = explicit_player.clone().or_else(|| Some(kind.to_owned()));
            let mut extra = json!({
                "profileId": id,
                "kind": kind,
            });
            if let Some(ref player_id) = explicit_player {
                extra["playerId"] = json!(player_id);
            }
            self.run_rcon_job(engine, index, &id, &command, event, policy, precreated_job, recorded, extra)
        })
    }

    pub(super) fn get_whitelist(&self, engine: &Engine, id: &str) -> Result<(u16, Value)> {
        let id = crate::web::decoded(id);
        let (_, server) = read_server_copy(engine, &id)?;
        let whitelist = read_whitelist_ids(&server)?;
        Ok((
            OK,
            json!({
                "profileId": id,
                "whitelist": whitelist,
            }),
        ))
    }

    pub(super) fn edit_whitelist(&self, engine: &Engine, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId"], &["add", "remove", "set"])?;
        let id = crate::web::decoded(id);
        let (add, remove) = match changes_or_set(&input, || read_whitelist_ids(&read_server_copy(engine, &id)?.1))? {
            Some(changes) => changes,
            // Recorded too, so a replay of this request answers the same instead of undoing what came after it.
            None => {
                return self.mutate(engine, &input, caller, path, MutationPolicy::Privileged, |event, _| {
                    event.operation = "whitelist_edit".into();
                    event.profile_id = Some(id.clone());
                    Ok(json!({"profileId": id, "unchanged": true}))
                })
            }
        };
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, recorded| {
            let (_, server) = read_server_copy(engine, &id)?;
            require_install_folder(&server)?;
            event.operation = "whitelist_edit".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(server.name.clone());
            event.changed_fields = [(!add.is_empty()).then_some("add"), (!remove.is_empty()).then_some("remove")]
                .into_iter()
                .flatten()
                .map(str::to_owned)
                .collect();
            self.run_job(event, policy, precreated_job, recorded, || {
                let edits: Vec<(String, bool)> = add
                    .iter()
                    .map(|p| (p.clone(), true))
                    .chain(remove.iter().map(|p| (p.clone(), false)))
                    .collect();
                engine
                    .change_whitelist_as(&server, &edits, false)
                    .map_err(|why| error(ErrorCode::OperationRefused, why))?;
                let whitelist = read_whitelist_ids(&server)?;
                Ok(json!({
                    "profileId": id,
                    "added": add,
                    "removed": remove,
                    "whitelist": whitelist,
                }))
            })
            .map_err(ApiFailure::from)
        })
    }

    pub(super) fn get_bans(&self, engine: &Engine, id: &str) -> Result<(u16, Value)> {
        let id = crate::web::decoded(id);
        let (_, server) = read_server_copy(engine, &id)?;
        let bans = read_ban_ids(&server)?;
        Ok((
            OK,
            json!({
                "profileId": id,
                "bans": bans,
            }),
        ))
    }

    pub(super) fn edit_bans(
        &self,
        engine: &Engine,
        id: &str,
        path: &str,
        body: &str,
        caller: &Caller,
        unavailable: Option<&HostError>,
    ) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId"], &["add", "remove", "set"])?;
        let id = crate::web::decoded(id);
        let (add, remove) = match changes_or_set(&input, || read_ban_ids(&read_server_copy(engine, &id)?.1))? {
            Some(changes) => changes,
            // Recorded too, so a replay of this request answers the same instead of undoing what came after it.
            None => {
                if let Some(why) = unavailable {
                    return Err(why.clone());
                }
                return self.mutate(engine, &input, caller, path, MutationPolicy::Privileged, |event, _| {
                    event.operation = "bans_edit".into();
                    event.profile_id = Some(id.clone());
                    Ok(json!({"profileId": id, "unchanged": true}))
                });
            }
        };
        // Only a ban is a safety action. An unban in the same request makes it a privileged change.
        let policy = if !add.is_empty() && remove.is_empty() {
            MutationPolicy::Safety(SafetyAction::Ban)
        } else {
            MutationPolicy::Privileged
        };
        self.mutate_with_safety_fallback(
            engine,
            &input,
            caller,
            path,
            policy,
            unavailable,
            |event, precreated_job, recorded| {
                let (index, server) = read_server_copy(engine, &id)?;
                require_install_folder(&server)?;
                event.operation = if !add.is_empty() { "ban" } else { "bans_edit" }.into();
                event.profile_id = Some(id.clone());
                event.profile_name = Some(server.name.clone());
                event.changed_fields = [(!add.is_empty()).then_some("add"), (!remove.is_empty()).then_some("remove")]
                    .into_iter()
                    .flatten()
                    .map(str::to_owned)
                    .collect();
                self.run_job(event, policy, precreated_job, recorded, || {
                    let mut changed_count = 0usize;
                    let mut applied: Vec<&String> = Vec::new();
                    let changes = add
                        .iter()
                        .map(|player| (player, true))
                        .chain(remove.iter().map(|player| (player, false)));
                    for (player, banning) in changes {
                        match engine.change_ban_told(index, Some(&id), player, banning, false) {
                            Ok(changed) => changed_count += usize::from(changed),
                            // Stop at the first change that was sent but not confirmed, and say which ones held.
                            Err(BanFailure { sent: true, why }) => {
                                return Ok(json!({
                                    "profileId": id,
                                    "applied": applied,
                                    "unverified": player,
                                    "changedCount": changed_count,
                                    "jobState": "unknown",
                                    "verified": false,
                                    "warning": format!("The change for {player} was sent, but it could not be verified: {why}"),
                                }));
                            }
                            Err(BanFailure { why, .. }) if applied.is_empty() => return Err(error(ErrorCode::OperationRefused, why)),
                            Err(BanFailure { why, .. }) => {
                                let held = applied.iter().map(|id| id.as_str()).collect::<Vec<_>>().join(", ");
                                return Err(error(
                                    ErrorCode::OperationRefused,
                                    format!("{why}. These changes were already made: {held}"),
                                )
                                .with_fields(["add", "remove"]));
                            }
                        }
                        applied.push(player);
                    }
                    let bans = read_ban_ids(&server)?;
                    Ok(json!({
                        "profileId": id,
                        "added": add,
                        "removed": remove,
                        "changedCount": changed_count,
                        "bans": bans,
                    }))
                })
                .map_err(ApiFailure::from)
            },
        )
    }

    pub(super) fn get_admins(&self, engine: &Engine, id: &str) -> Result<(u16, Value)> {
        let id = crate::web::decoded(id);
        let (_, server) = read_server_copy(engine, &id)?;
        let revision = profiles::revisions(&self.revision_key, &server)
            .remove("admin_lists")
            .unwrap_or_default();
        Ok((
            OK,
            json!({
                "profileId": id,
                "manageAdmins": server.manage_admins,
                "admins": server.admins,
                "revision": revision,
            }),
        ))
    }

    pub(super) fn edit_admins(&self, engine: &Arc<Engine>, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(
            body,
            &["hostId", "requestId"],
            &["add", "remove", "set", "manageAdmins", "baseRevision"],
        )?;
        let add = parse_valid_id_array(&input, "add")?;
        let remove = parse_valid_id_array(&input, "remove")?;
        let set = parse_valid_id_array(&input, "set")?;
        let manage_admins = match input.0.get("manageAdmins") {
            Some(value) => Some(value.as_bool().ok_or_else(|| invalid_field("manageAdmins", "Expected a boolean"))?),
            None => None,
        };
        // Admin lists are a settings group: every commit names the revision its edit began from.
        let base_revision = input
            .0
            .get("baseRevision")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| invalid_field("baseRevision", "Expected the admin list revision the edit began from"))?
            .to_owned();
        if set.is_some() && (add.is_some() || remove.is_some()) {
            return Err(
                error(ErrorCode::InvalidRequest, "Supply either set or add/remove for admins, not both")
                    .with_fields(["set", "add", "remove"]),
            );
        }
        let add_list = add.unwrap_or_default();
        let remove_list = remove.unwrap_or_default();
        if set.is_none() && add_list.is_empty() && remove_list.is_empty() && manage_admins.is_none() {
            return Err(error(
                ErrorCode::InvalidRequest,
                "Supply at least one of add, remove, set, or manageAdmins",
            )
            .with_fields(["add", "remove", "set", "manageAdmins"]));
        }

        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, recorded| {
            let (_, server) = read_server_copy(engine, &id)?;
            event.operation = "admins_edit".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(server.name.clone());
            self.run_job_with_failure(event, policy, precreated_job, recorded, |event| {
                let mut result_snapshot: Option<(bool, Vec<String>, String, Vec<String>)> = None;
                let mut conflict: Option<Value> = None;
                let edit_res = engine.edit_server(&id, |config, index, _live| {
                    let dynamic_port = config.dynamic_port;
                    let s = &mut config.servers[index];
                    let current_rev = profiles::revisions(&self.revision_key, s).remove("admin_lists").unwrap_or_default();
                    if base_revision != current_rev {
                        conflict = Some(json!({
                            "error": ErrorCode::RevisionConflict,
                            "message": "Admin list settings changed since editing began",
                            "fields": ["baseRevision"],
                            "currentRevision": current_rev,
                            "current": {
                                "manageAdmins": s.manage_admins,
                                "admins": s.admins,
                            }
                        }));
                        return Err("revision_conflict".into());
                    }
                    let before_managed = s.manage_admins;
                    let before_admins = s.admins.clone();

                    if let Some(ref replacement) = set {
                        s.admins = replacement.clone();
                        if manage_admins.is_none() {
                            s.manage_admins = true;
                        }
                    } else {
                        for admin_id in &remove_list {
                            s.admins.retain(|a| !a.eq_ignore_ascii_case(admin_id));
                        }
                        for admin_id in &add_list {
                            if !s.admins.iter().any(|a| a.eq_ignore_ascii_case(admin_id)) {
                                s.admins.push(admin_id.clone());
                            }
                        }
                        if !add_list.is_empty() && manage_admins.is_none() {
                            s.manage_admins = true;
                        }
                    }
                    if let Some(managed) = manage_admins {
                        s.manage_admins = managed;
                        if !managed && s.admin_link_written && s.admin_list_written.is_empty() {
                            s.admin_list_written = crate::launch::admin_list_url(s, index, dynamic_port);
                        }
                        s.admin_link_written &= managed;
                    }

                    let mut changed_fields = Vec::new();
                    if s.admins != before_admins {
                        changed_fields.push("admins".into());
                    }
                    if s.manage_admins != before_managed {
                        changed_fields.push("manage_admins".into());
                    }
                    let changed = !changed_fields.is_empty();
                    let new_rev = profiles::revisions(&self.revision_key, s).remove("admin_lists").unwrap_or_default();
                    result_snapshot = Some((s.manage_admins, s.admins.clone(), new_rev, changed_fields));
                    Ok(changed)
                });
                if let Some(body) = conflict {
                    return Err(ApiFailure::Conflict(body));
                }
                edit_res.map_err(|why| ApiFailure::from(error(ErrorCode::OperationRefused, why)))?;
                let (managed, admins, revision, changed_fields) =
                    result_snapshot.ok_or_else(|| ApiFailure::from(error(ErrorCode::ServerNotFound, "Profile not found")))?;
                if !changed_fields.is_empty() {
                    let mut revisions = lock(&self.revisions);
                    let config = engine.config();
                    if let Some(server) = config.servers.iter().find(|s| s.endpoint == id) {
                        let live_fields = profiles::group_fields(server, &ProfileGroup::AdminLists);
                        let editable: Vec<String> = live_fields.keys().cloned().collect();
                        revisions.sync_and_record_changes(
                            SettingsGroup::Profile {
                                profile_id: id.clone(),
                                group: ProfileGroup::AdminLists,
                            },
                            editable,
                            live_fields,
                            changed_fields,
                            &caller.id,
                        );
                    }
                }
                let group_name = profiles::group_name(&ProfileGroup::AdminLists);
                event.revisions.insert(group_name.into(), revision.clone());
                event.changed_fields = vec!["admins".into(), "manage_admins".into()];
                Ok(json!({
                    "profileId": id,
                    "manageAdmins": managed,
                    "admins": admins,
                    "revision": revision,
                }))
            })
        })
    }

    pub(super) fn run_rcon(
        &self,
        engine: &Engine,
        id: &str,
        path: &str,
        body: &str,
        caller: &Caller,
        unavailable: Option<&HostError>,
    ) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "command"], &[])?;
        let raw_command = input.text("command")?;
        let command = raw_command.trim();
        if command.is_empty() || command.len() > MAX_RCON_COMMAND_BYTES || command.chars().any(|c| matches!(c, '\0' | '\r' | '\n')) {
            return Err(invalid_field("command", "Command must be a single non-empty line up to 4096 bytes"));
        }
        let save_world = is_save_world_command(command);
        let policy = if save_world {
            MutationPolicy::Safety(SafetyAction::SaveWorld)
        } else {
            MutationPolicy::Privileged
        };
        let id = crate::web::decoded(id);
        self.mutate_with_safety_fallback(
            engine,
            &input,
            caller,
            path,
            policy,
            unavailable,
            |event, precreated_job, recorded| {
                let (index, name) = profiles::find(engine, &id)?;
                event.operation = if save_world { "save_world" } else { "rcon" }.into();
                event.profile_id = Some(id.clone());
                event.profile_name = Some(name);
                event.target = Some(command_verb_for_audit(command));
                self.run_rcon_job(
                    engine,
                    index,
                    &id,
                    command,
                    event,
                    policy,
                    precreated_job,
                    recorded,
                    json!({
                        "profileId": id,
                        "saveWorld": save_world,
                    }),
                )
            },
        )
    }

    pub(super) fn read_logs(&self, engine: &Engine, id: &str, query: &str) -> Result<(u16, Value)> {
        let params = parse_logs_query(query)?;
        let id = crate::web::decoded(id);
        let (_, server) = read_server_copy(engine, &id)?;
        require_install_folder(&server)?;

        let logs_dir = server.logs_dir();
        let (target_path, log_name) = resolve_log_path(&server, params.log.as_deref());
        let available_logs = list_available_logs(&logs_dir);

        let meta = match fs::symlink_metadata(&target_path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok((
                    OK,
                    json!({
                        "profileId": id,
                        "exists": false,
                        "logName": log_name,
                        "fileId": Value::Null,
                        "fileSize": 0,
                        "offset": 0,
                        "nextCursor": 0,
                        "rotated": false,
                        "hasMore": false,
                        "lines": [],
                        "availableLogs": available_logs,
                    }),
                ));
            }
            Err(err) => {
                return Err(error(ErrorCode::OperationRefused, format!("Could not inspect log file: {err}")));
            }
        };
        if meta.file_type().is_symlink() || paths::is_reparse(&meta) || !meta.is_file() {
            return Err(invalid_field("log", "Log target must be an ordinary file"));
        }

        let mut file =
            File::open(&target_path).map_err(|err| error(ErrorCode::OperationRefused, format!("Could not open log file: {err}")))?;
        let file_meta = file
            .metadata()
            .map_err(|err| error(ErrorCode::OperationRefused, format!("Could not read log metadata: {err}")))?;
        let file_size = file_meta.len();
        let file_id = file_identity_token(&file)?;
        let rotated =
            params.file_id.as_deref().is_some_and(|prev| prev != file_id) || params.cursor.is_some_and(|offset| offset > file_size);
        let redactor = make_redactor(engine);

        if let Some(search) = params.search.as_deref() {
            let start_offset = if rotated { 0 } else { params.cursor.unwrap_or(0) };
            let max_matches = params.max_lines.unwrap_or(DEFAULT_SEARCH_MAX_MATCHES);
            let found = search_log_file(&mut file, file_size, start_offset, search, max_matches, &redactor)?;
            return Ok((
                OK,
                json!({
                    "profileId": id,
                    "exists": true,
                    "logName": log_name,
                    "fileId": file_id,
                    "fileSize": file_size,
                    "offset": start_offset,
                    "nextCursor": found.next_cursor,
                    "rotated": rotated,
                    "hasMore": found.next_cursor < file_size,
                    "query": search,
                    "scannedBytes": found.scanned_bytes,
                    "truncated": found.truncated,
                    "matches": found.matches,
                    "availableLogs": available_logs,
                }),
            ));
        }

        let (start_offset, tail_align) = if rotated {
            (0, false)
        } else if let Some(cursor) = params.cursor {
            (cursor, false)
        } else {
            (file_size.saturating_sub(params.max_bytes), true)
        };
        let max_lines = params.max_lines.unwrap_or(DEFAULT_LOG_MAX_LINES);
        let (effective_offset, next_cursor, lines) = read_log_page(
            &mut file,
            file_size,
            start_offset,
            tail_align,
            params.max_bytes,
            max_lines,
            &redactor,
        )?;
        Ok((
            OK,
            json!({
                "profileId": id,
                "exists": true,
                "logName": log_name,
                "fileId": file_id,
                "fileSize": file_size,
                "offset": effective_offset,
                "nextCursor": next_cursor,
                "rotated": rotated,
                "hasMore": next_cursor < file_size,
                "lines": lines,
                "availableLogs": available_logs,
            }),
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        fs,
        path::Path,
        rc::Rc,
        sync::{Arc, Mutex},
        thread,
        time::Duration,
    };

    use serde_json::{json, Value};

    use crate::{
        config::{Config, Server},
        engine::{Engine, State},
        host::{
            api::{dispatch_at, identity, HostApi, Reply, PROBE},
            TestClock, TestRandom,
        },
        logwatch::Player,
        paths::own_dir,
        rcon::Answer,
    };

    use super::{RconOutcome, RCON_STUB};

    const AUTH: &str = "Bearer synthetic-players-one";
    const HOST_ID: &str = "fixture-host";
    const BASE: &str = "/api/host/1";
    const PLAYER_A: &str = "000a11b2c3d4e5f60718293a4b5c6d7e";
    const PLAYER_B: &str = "000b11b2c3d4e5f60718293a4b5c6d7e";
    const RCON_PASS: &str = "test-rcon-pass";

    fn server_with_folder(name: &str, endpoint: &str, folder: &Path) -> Server {
        fs::create_dir_all(folder).unwrap();
        Server {
            name: name.into(),
            endpoint: endpoint.into(),
            folder: folder.to_string_lossy().into_owned(),
            rcon_enabled: true,
            rcon_password: RCON_PASS.into(),
            ..Server::default()
        }
    }

    fn engine_with(servers: Vec<Server>) -> Arc<Engine> {
        Engine::new(
            Config {
                servers,
                no_save: true,
                ..Config::default()
            },
            false,
        )
    }

    fn fixture_with(servers: Vec<Server>, test: impl FnOnce(&HostApi<'_>, &Arc<Engine>, &TestClock, &Path)) {
        let dir = own_dir("host-players-api");
        let clock = Arc::new(TestClock::new(10_000));
        let random = TestRandom::new(71);
        let api = HostApi::open_with_key(&dir, HOST_ID.into(), b"players-fixture", &clock, &random, 8).unwrap();
        let engine = engine_with(servers);
        test(&api, &engine, &clock, &dir);
    }

    fn call(api: &HostApi<'_>, engine: &Arc<Engine>, path: &str, body: Value) -> Reply {
        if body.is_null() {
            api.dispatch(engine, "GET", &format!("{BASE}{path}"), "", AUTH, None)
        } else {
            api.dispatch(engine, "POST", &format!("{BASE}{path}"), &body.to_string(), AUTH, None)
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

    /// Marks the profile running, as kick and the console routes require.
    fn mark_running(engine: &Engine, index: usize) {
        engine.live()[index].state = State::Running;
    }

    /// Answers this thread's RCON sends with `answer` until dropped, recording each command in `sent`.
    struct StubRcon(Rc<RefCell<Vec<String>>>);

    impl StubRcon {
        fn install(mut answer: impl FnMut(usize, &str) -> RconOutcome + 'static) -> Self {
            let sent = Rc::new(RefCell::new(Vec::new()));
            let log = sent.clone();
            RCON_STUB.with(|stub| {
                *stub.borrow_mut() = Some(Box::new(move |command: &str| {
                    let n = log.borrow().len();
                    log.borrow_mut().push(command.to_owned());
                    answer(n, command)
                }));
            });
            Self(sent)
        }

        fn sent(&self) -> Vec<String> {
            self.0.borrow().clone()
        }
    }

    impl Drop for StubRcon {
        fn drop(&mut self) {
            RCON_STUB.with(|stub| *stub.borrow_mut() = None);
        }
    }

    fn whole(text: &str) -> RconOutcome {
        Ok(Answer {
            text: text.into(),
            complete: true,
        })
    }

    #[test]
    fn capabilities_advertise_all_player_rcon_and_log_operations() {
        let root = own_dir("host-players-caps");
        let srv = server_with_folder("Island", "srv-a", &root.join("srv"));
        fixture_with(vec![srv], |api, engine, _, _| {
            let caps = expect(api.dispatch(engine, "GET", PROBE, "", AUTH, None), "200 OK");
            for op in [
                "players",
                "playerKick",
                "playerBan",
                "playerUnban",
                "playerMessage",
                "playerWhitelist",
                "playerWhitelistEdit",
                "bans",
                "bansEdit",
                "admins",
                "adminsEdit",
                "rcon",
                "logs",
            ] {
                assert_eq!(caps["operations"][op], 1, "missing capability {op}: {caps}");
            }
        });
    }

    #[test]
    fn players_get_preserves_partial_flag_without_dropping_players_or_authorizing_empty_maintenance() {
        let root = own_dir("host-players-partial");
        let srv = server_with_folder("Island", "srv-a", &root.join("srv"));
        fixture_with(vec![srv], |api, engine, _, _| {
            // Seed two known players and a partial RCON roster answer containing only one player.
            {
                let run = crate::engine::RunFiles::capture(&engine.config().servers[0], "Ragnarok_WP?listen");
                let mut live = engine.live();
                live[0].state = State::Running;
                live[0].recovery_run = run;
                live[0].players = vec![
                    Player {
                        name: "Rex".into(),
                        id: PLAYER_A.into(),
                        profile: "SurvivorA".into(),
                    },
                    Player {
                        name: "Ann".into(),
                        id: PLAYER_B.into(),
                        profile: "SurvivorB".into(),
                    },
                ];
                super::apply_rcon_roster(
                    &mut live[0],
                    &crate::rcon::Answer {
                        text: format!("0. Rex, {PLAYER_A}\n"),
                        complete: false,
                    },
                );
            }

            let reply = expect(call(api, engine, "/profiles/srv-a/players", Value::Null), "200 OK");
            assert_eq!(reply["runningMap"], "Ragnarok_WP");
            assert_eq!(reply["partial"], true);
            assert_eq!(reply["canAuthorizeEmptyMaintenance"], false);
            let players = reply["players"].as_array().unwrap();
            assert_eq!(players.len(), 2, "partial RCON must never drop known players: {reply}");
            assert!(players.iter().any(|p| p["id"] == PLAYER_A && p["profile"] == "SurvivorA"));
            assert!(players.iter().any(|p| p["id"] == PLAYER_B && p["profile"] == "SurvivorB"));

            // Even if known roster is empty, partial: true must NEVER authorize empty-server maintenance.
            {
                let mut live = engine.live();
                live[0].players.clear();
                live[0].roster_partial = true;
            }
            let empty_partial = expect(call(api, engine, "/profiles/srv-a/players", Value::Null), "200 OK");
            assert_eq!(empty_partial["partial"], true);
            assert_eq!(empty_partial["players"], json!([]));
            assert_eq!(
                empty_partial["canAuthorizeEmptyMaintenance"], false,
                "partial empty roster must not authorize empty-server maintenance"
            );

            // Also verify Engine stop countdown does NOT skip countdown when skip_countdown_if_empty is true and roster is partial.
            {
                let mut cfg = engine.config();
                cfg.skip_countdown_if_empty = true;
                cfg.countdown_chat = false;
                cfg.countdown_broadcast = false;
            }
            {
                let mut live = engine.live();
                live[0].state = State::Running;
                live[0].players.clear();
                live[0].roster_partial = true;
            }
            let stop_reply = expect(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/stop",
                    json!({"hostId": HOST_ID, "requestId": "stop-partial", "minutes": 1}),
                ),
                "202 Accepted",
            );
            let job_id = stop_reply["jobId"].as_str().unwrap().to_owned();
            // Give the stop thread a brief moment; if it skipped countdown, in_countdown would immediately clear.
            thread::sleep(Duration::from_millis(150));
            assert!(
                engine.live()[0].in_countdown,
                "partial RCON roster must prevent skip_countdown_if_empty from skipping the countdown"
            );
            // Cancel cleanly so the test finishes immediately.
            expect(
                call(
                    api,
                    engine,
                    &format!("/jobs/{job_id}/cancel"),
                    json!({"hostId": HOST_ID, "requestId": "cancel-partial"}),
                ),
                "202 Accepted",
            );

            // Once a complete empty roster arrives, partial clears and empty maintenance is authorized.
            {
                let mut live = engine.live();
                super::apply_rcon_roster(
                    &mut live[0],
                    &crate::rcon::Answer {
                        text: "No Players Connected".into(),
                        complete: true,
                    },
                );
            }
            let confirmed_empty = expect(call(api, engine, "/profiles/srv-a/players", Value::Null), "200 OK");
            assert_eq!(confirmed_empty["partial"], false);
            assert_eq!(confirmed_empty["canAuthorizeEmptyMaintenance"], true);

            engine.live()[0].console_down = true;
            let disconnected = expect(call(api, engine, "/profiles/srv-a/players", Value::Null), "200 OK");
            assert_eq!(disconnected["partial"], true);
            assert_eq!(disconnected["canAuthorizeEmptyMaintenance"], false);
            {
                let mut live = engine.live();
                live[0].console_down = false;
                live[0].roster_at = None;
            }
            let unobserved = expect(call(api, engine, "/profiles/srv-a/players", Value::Null), "200 OK");
            assert_eq!(unobserved["partial"], true);
            assert_eq!(unobserved["canAuthorizeEmptyMaintenance"], false);
        });
    }

    #[test]
    fn kick_ban_unban_message_whitelist_bans_and_admins_work_end_to_end() {
        let root = own_dir("host-players-ops");
        let srv = server_with_folder("Island", "srv-a", &root.join("srv"));
        let rcon = StubRcon::install(|_, cmd| whole(&format!("ok:{cmd}")));

        fixture_with(vec![srv], |api, engine, _, dir| {
            mark_running(engine, 0);
            engine.live()[0].players = vec![Player {
                name: "Rex".into(),
                id: PLAYER_A.into(),
                profile: String::new(),
            }];

            // 1. Kick unknown player -> 404 player_not_found
            expect_error(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/players/kick",
                    json!({"hostId": HOST_ID, "requestId": "kick-missing", "playerId": PLAYER_B}),
                ),
                "404 Not Found",
                "player_not_found",
            );

            // 2. Kick online player -> 202 with SafetyAction::Kick audit operation "kick"
            let kick = expect(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/players/kick",
                    json!({"hostId": HOST_ID, "requestId": "kick-a", "playerId": PLAYER_A, "reason": "afk"}),
                ),
                "202 Accepted",
            );
            assert_eq!(kick["jobState"], "succeeded");
            assert_eq!(kick["verified"], true);
            assert_eq!(kick["playerId"], PLAYER_A);

            // 3. Messages: chat, broadcast, whisper
            let chat = expect(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/players/message",
                    json!({"hostId": HOST_ID, "requestId": "msg-chat", "kind": "chat", "text": "Hello ARK"}),
                ),
                "202 Accepted",
            );
            assert_eq!(chat["kind"], "chat");
            assert_eq!(chat["jobState"], "succeeded");

            let bcast = expect(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/players/message",
                    json!({"hostId": HOST_ID, "requestId": "msg-bcast", "kind": "broadcast", "text": "Restart soon"}),
                ),
                "202 Accepted",
            );
            assert_eq!(bcast["kind"], "broadcast");

            let whisper = expect(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/players/message",
                    json!({
                        "hostId": HOST_ID,
                        "requestId": "msg-whisper",
                        "kind": "whisper",
                        "playerId": PLAYER_A,
                        "text": "Private note"
                    }),
                ),
                "202 Accepted",
            );
            assert_eq!(whisper["kind"], "whisper");
            assert_eq!(whisper["playerId"], PLAYER_A);

            // Invalid whisper missing playerId -> 400
            expect_error(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/players/message",
                    json!({"hostId": HOST_ID, "requestId": "msg-bad", "kind": "whisper", "text": "Hi"}),
                ),
                "400 Bad Request",
                "invalid_request",
            );

            // 4. Offline Ban & Unban + GET/POST /bans
            let banned = expect(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/players/ban",
                    json!({"hostId": HOST_ID, "requestId": "ban-b", "playerId": PLAYER_B, "reason": "griefing"}),
                ),
                "202 Accepted",
            );
            assert_eq!(banned["changed"], true);
            assert_eq!(banned["mode"], "file");

            let bans_get = expect(call(api, engine, "/profiles/srv-a/bans", Value::Null), "200 OK");
            assert_eq!(bans_get["bans"], json!([PLAYER_B]));

            let unbanned = expect(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/players/unban",
                    json!({"hostId": HOST_ID, "requestId": "unban-b", "playerId": PLAYER_B}),
                ),
                "202 Accepted",
            );
            assert_eq!(unbanned["changed"], true);

            let bans_edit = expect(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/bans",
                    json!({"hostId": HOST_ID, "requestId": "bans-add", "add": [PLAYER_B]}),
                ),
                "202 Accepted",
            );
            assert_eq!(bans_edit["bans"], json!([PLAYER_B]));

            // 5. Whitelist GET & POST
            let wl_edit = expect(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/players/whitelist",
                    json!({"hostId": HOST_ID, "requestId": "wl-1", "add": [PLAYER_A, PLAYER_B]}),
                ),
                "202 Accepted",
            );
            assert_eq!(wl_edit["whitelist"], json!([PLAYER_A, PLAYER_B]));
            let wl_get = expect(call(api, engine, "/profiles/srv-a/players/whitelist", Value::Null), "200 OK");
            assert_eq!(wl_get["whitelist"], json!([PLAYER_A, PLAYER_B]));

            let wl_rem = expect(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/players/whitelist",
                    json!({"hostId": HOST_ID, "requestId": "wl-2", "remove": [PLAYER_A]}),
                ),
                "202 Accepted",
            );
            assert_eq!(wl_rem["whitelist"], json!([PLAYER_B]));

            // 6. Admins GET & POST + revision conflict
            let admins_before = expect(call(api, engine, "/profiles/srv-a/admins", Value::Null), "200 OK");
            assert_eq!(admins_before["manageAdmins"], false);
            let rev = admins_before["revision"].as_str().unwrap().to_owned();

            let admins_add = expect(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/admins",
                    json!({"hostId": HOST_ID, "requestId": "adm-1", "add": [PLAYER_A], "baseRevision": rev}),
                ),
                "202 Accepted",
            );
            assert_eq!(admins_add["manageAdmins"], true);
            assert_eq!(admins_add["admins"], json!([PLAYER_A]));

            // Stale baseRevision -> 409 revision_conflict
            expect_error(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/admins",
                    json!({"hostId": HOST_ID, "requestId": "adm-stale", "add": [PLAYER_B], "baseRevision": rev}),
                ),
                "409 Conflict",
                "revision_conflict",
            );

            // Check audit log recorded kick and ban operations.
            let audit = fs::read_to_string(dir.join("host-audit.jsonl")).unwrap();
            assert!(audit.contains("\"operation\":\"kick\""), "{audit}");
            assert!(audit.contains("\"operation\":\"ban\""), "{audit}");
        });

        assert_eq!(
            rcon.sent(),
            vec![
                format!("KickPlayer {PLAYER_A}"),
                "ServerChat Hello ARK".to_owned(),
                "Broadcast Restart soon".to_owned(),
                format!("ServerChatTo \"{PLAYER_A}\" Private note"),
            ]
        );
    }

    #[test]
    fn rcon_classifies_saveworld_safety_action_and_yields_unknown_when_unverified() {
        let root = own_dir("host-rcon-unknown");
        let srv = server_with_folder("Island", "srv-a", &root.join("srv"));
        // In order: a whole reply, a connection lost after sending, a cut-off reply, a refusal before
        // sending, then a whole reply while host state is unavailable.
        let rcon = StubRcon::install(|n, _| match n {
            0 | 4 => whole("World Saved"),
            1 => Err((true, "connection reset".into())),
            2 => Ok(Answer {
                text: "partial".into(),
                complete: false,
            }),
            _ => Err((false, "Allow console access is off under Launch options".into())),
        });

        fixture_with(vec![srv], |api, engine, _, dir| {
            mark_running(engine, 0);

            // 1. Trimmed case-insensitive SaveWorld classified as SafetyAction::SaveWorld.
            let save = expect(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/rcon",
                    json!({"hostId": HOST_ID, "requestId": "rcon-save", "command": "  saveworld  "}),
                ),
                "202 Accepted",
            );
            assert_eq!(save["saveWorld"], true);
            assert_eq!(save["jobState"], "succeeded");
            assert_eq!(save["verified"], true);
            assert_eq!(save["response"], "World Saved");
            let save_job = expect(
                call(api, engine, &format!("/jobs/{}", save["jobId"].as_str().unwrap()), Value::Null),
                "200 OK",
            );
            assert_eq!(save_job["job"]["state"], "succeeded");
            let audit = fs::read_to_string(dir.join("host-audit.jsonl")).unwrap();
            assert!(
                audit.contains("\"operation\":\"save_world\""),
                "SaveWorld must be audited under SafetyAction::SaveWorld: {audit}"
            );

            // 2 and 3. A lost connection after sending, or a cut-off reply, can't be verified: unknown.
            for (request, command) in [("rcon-drop", "DestroyWildDinos"), ("rcon-cut", "ListPlayers")] {
                let unknown = expect(
                    call(
                        api,
                        engine,
                        "/profiles/srv-a/rcon",
                        json!({"hostId": HOST_ID, "requestId": request, "command": command}),
                    ),
                    "202 Accepted",
                );
                assert_eq!(unknown["saveWorld"], false);
                assert_eq!(unknown["jobState"], "unknown", "{unknown}");
                assert_eq!(unknown["verified"], false);
                assert!(unknown["warning"].as_str().unwrap().contains("could not be verified"), "{unknown}");
                let job = expect(
                    call(api, engine, &format!("/jobs/{}", unknown["jobId"].as_str().unwrap()), Value::Null),
                    "200 OK",
                );
                assert_eq!(job["job"]["state"], "unknown");
            }
            let audit = fs::read_to_string(dir.join("host-audit.jsonl")).unwrap();
            assert!(
                audit.contains("\"outcome\":\"unknown\""),
                "Unverified RCON must write AuditOutcome::Unknown: {audit}"
            );

            // 4. Refused before anything was sent: a failed job, never unknown.
            let refused = expect_error(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/rcon",
                    json!({"hostId": HOST_ID, "requestId": "rcon-off", "command": "ListPlayers"}),
                ),
                "409 Conflict",
                "operation_refused",
            );
            assert!(refused["message"].as_str().unwrap().contains("console access is off"));
        });

        // 5. SaveWorld safety action still executes when host state is unavailable, while regular RCON is refused 503.
        let dir_unavail = own_dir("host-rcon-safety-unavail");
        let blocked = dir_unavail.join("host-state.automation-held");
        fs::create_dir(&blocked).unwrap();
        let clock = Arc::new(TestClock::new(20_000));
        let random = TestRandom::new(79);
        let id = identity::Identity::open(&dir_unavail, &random).unwrap();
        let cache = Mutex::new(None);
        let srv2 = server_with_folder("Island", "srv-a", &root.join("srv2"));
        let engine2 = engine_with(vec![srv2]);
        mark_running(&engine2, 0);

        let post = |body: Value| {
            dispatch_at(
                &cache,
                &dir_unavail,
                &clock,
                &random,
                &engine2,
                (
                    "POST",
                    "/api/host/1/profiles/srv-a/rcon",
                    &body.to_string(),
                    super::super::Authentication::Test(AUTH),
                    None,
                ),
            )
        };
        expect_error(
            post(json!({"hostId": id.id, "requestId": "priv-rcon", "command": "ListPlayers"})),
            "503 Service Unavailable",
            "state_unavailable",
        );
        let saved = expect(
            post(json!({"hostId": id.id, "requestId": "safe-save", "command": "SaveWorld"})),
            "202 Accepted",
        );
        assert_eq!(saved["saveWorld"], true);
        assert_eq!(saved["jobState"], "succeeded");
        assert!(saved["warning"].is_string());
        assert_eq!(
            rcon.sent(),
            [
                "  saveworld  ".trim(),
                "DestroyWildDinos",
                "ListPlayers",
                "ListPlayers",
                "SaveWorld"
            ]
        );
    }

    #[test]
    fn logs_support_byte_cursor_pagination_rotation_recovery_bounded_search_and_path_validation() {
        let root = own_dir("host-players-logs");
        let srv = server_with_folder("Island", "srv-a", &root.join("srv"));
        let logs_dir = srv.logs_dir();
        fs::create_dir_all(&logs_dir).unwrap();
        let log_file = srv.log_file();
        let content = format!(
            "2026.01.01_00.00.01: alpha boot\n\
             2026.01.01_00.00.02: beta player joined\n\
             2026.01.01_00.00.03: gamma secret={RCON_PASS}\n\
             2026.01.01_00.00.04: delta player left\n\
             2026.01.01_00.00.05: epsilon player joined\n"
        );
        fs::write(&log_file, &content).unwrap();

        fixture_with(vec![srv], |api, engine, _, _| {
            // 1. Path traversal / NUL rejection via validate_host_path_arg
            for bad in ["../secret.log", "sub/ShooterGame.log", "a%00b.log"] {
                expect_error(
                    call(api, engine, &format!("/profiles/srv-a/logs?log={bad}"), Value::Null),
                    "400 Bad Request",
                    "invalid_request",
                );
            }

            // 2. Forward byte-cursor pagination with maxLines=2 across all 5 lines + secret redaction
            let page1 = expect(call(api, engine, "/profiles/srv-a/logs?cursor=0&maxLines=2", Value::Null), "200 OK");
            assert_eq!(page1["rotated"], false);
            assert_eq!(page1["hasMore"], true);
            assert_eq!(page1["lines"].as_array().unwrap().len(), 2);
            let file_id = page1["fileId"].as_str().unwrap().to_owned();
            let c1 = page1["nextCursor"].as_u64().unwrap();

            let page2 = expect(
                call(
                    api,
                    engine,
                    &format!("/profiles/srv-a/logs?cursor={c1}&fileId={file_id}&maxLines=2"),
                    Value::Null,
                ),
                "200 OK",
            );
            assert_eq!(page2["rotated"], false);
            assert_eq!(page2["hasMore"], true);
            let p2_lines = page2["lines"].as_array().unwrap();
            assert_eq!(p2_lines.len(), 2);
            assert!(!p2_lines[0].as_str().unwrap().contains(RCON_PASS), "log line leaked secret");
            let c2 = page2["nextCursor"].as_u64().unwrap();

            let page3 = expect(
                call(
                    api,
                    engine,
                    &format!("/profiles/srv-a/logs?cursor={c2}&fileId={file_id}&maxLines=2"),
                    Value::Null,
                ),
                "200 OK",
            );
            assert_eq!(page3["rotated"], false);
            assert_eq!(page3["hasMore"], false);
            assert_eq!(page3["lines"].as_array().unwrap().len(), 1);
            let c3 = page3["nextCursor"].as_u64().unwrap();
            assert_eq!(c3, content.len() as u64);

            // 2b. With no cursor, a read is a tail: the newest lines, ending at the end of the file.
            let tail = expect(call(api, engine, "/profiles/srv-a/logs?maxLines=2", Value::Null), "200 OK");
            assert_eq!(
                tail["lines"],
                json!([
                    "2026.01.01_00.00.04: delta player left",
                    "2026.01.01_00.00.05: epsilon player joined"
                ])
            );
            assert_eq!(tail["nextCursor"].as_u64().unwrap(), content.len() as u64);
            let tail_offset = tail["offset"].as_u64().unwrap() as usize;
            assert!(content[tail_offset..].starts_with("2026.01.01_00.00.04"), "{tail}");
            assert_eq!(tail["hasMore"], false);

            // 3. Bounded search with maxLines=1 truncates and provides nextCursor to resume
            let search1 = expect(
                call(api, engine, "/profiles/srv-a/logs?search=player&maxLines=1", Value::Null),
                "200 OK",
            );
            assert_eq!(search1["truncated"], true);
            assert_eq!(search1["matches"].as_array().unwrap().len(), 1);
            let s_next = search1["nextCursor"].as_u64().unwrap();
            let search2 = expect(
                call(
                    api,
                    engine,
                    &format!("/profiles/srv-a/logs?search=player&cursor={s_next}&maxLines=10"),
                    Value::Null,
                ),
                "200 OK",
            );
            assert_eq!(search2["truncated"], false);
            assert_eq!(search2["matches"].as_array().unwrap().len(), 2);

            // 4. Rotation detection & recovery (truncation in place)
            let rotated_short = "2026.01.02_00.00.01: rotated fresh start\n";
            fs::write(&log_file, rotated_short).unwrap();
            let after_trunc = expect(
                call(
                    api,
                    engine,
                    &format!("/profiles/srv-a/logs?cursor={c3}&fileId={file_id}"),
                    Value::Null,
                ),
                "200 OK",
            );
            assert_eq!(after_trunc["rotated"], true);
            assert_eq!(after_trunc["offset"], 0);
            assert_eq!(after_trunc["lines"], json!(["2026.01.02_00.00.01: rotated fresh start"]));

            // 5. Rotation detection & recovery (file replaced with a new inode even when larger than cursor)
            let old_id = after_trunc["fileId"].as_str().unwrap().to_owned();
            let old_cursor = 5u64;
            let archived = logs_dir.join("ShooterGame-backup.log");
            fs::rename(&log_file, &archived).unwrap();
            fs::write(
                &log_file,
                "2026.01.03_00.00.01: brand new inode line 1\n2026.01.03_00.00.02: brand new inode line 2\n",
            )
            .unwrap();
            let after_replace = expect(
                call(
                    api,
                    engine,
                    &format!("/profiles/srv-a/logs?cursor={old_cursor}&fileId={old_id}"),
                    Value::Null,
                ),
                "200 OK",
            );
            assert_eq!(after_replace["rotated"], true);
            assert_eq!(after_replace["offset"], 0);
            assert_eq!(after_replace["lines"].as_array().unwrap().len(), 2);
            assert_ne!(after_replace["fileId"], old_id);
        });
    }

    #[test]
    fn players_and_rcon_drop_reply_after_commit_replay_executes_exactly_once() {
        let root = own_dir("host-players-replay");
        let srv = server_with_folder("Island", "srv-a", &root.join("srv"));
        let rcon = StubRcon::install(|_, cmd| whole(&format!("done:{cmd}")));

        fixture_with(vec![srv], |api, engine, _, _| {
            mark_running(engine, 0);

            // 1. RCON replay: execute once, drop reply, replay -> identical reply, 1 RCON call total.
            let rcon_body = json!({"hostId": HOST_ID, "requestId": "replay-rcon-1", "command": "SaveWorld"});
            let first = expect(call(api, engine, "/profiles/srv-a/rcon", rcon_body.clone()), "202 Accepted");
            assert_eq!(rcon.sent().len(), 1);
            let replayed = expect(call(api, engine, "/profiles/srv-a/rcon", rcon_body.clone()), "202 Accepted");
            assert_eq!(first, replayed);
            assert_eq!(rcon.sent().len(), 1, "replay must not re-send RCON");

            let mut different = rcon_body;
            different["command"] = json!("ListPlayers");
            expect_error(
                call(api, engine, "/profiles/srv-a/rcon", different),
                "409 Conflict",
                "request_id_reused",
            );

            // 2. Whitelist edit replay: commit once, mutate file externally, replay -> returns cached reply without re-editing.
            let wl_body = json!({"hostId": HOST_ID, "requestId": "replay-wl-1", "add": [PLAYER_A]});
            let first_wl = expect(
                call(api, engine, "/profiles/srv-a/players/whitelist", wl_body.clone()),
                "202 Accepted",
            );
            assert_eq!(first_wl["whitelist"], json!([PLAYER_A]));
            fs::write(engine.config().servers[0].join_list(), "").unwrap();
            let replayed_wl = expect(call(api, engine, "/profiles/srv-a/players/whitelist", wl_body), "202 Accepted");
            assert_eq!(first_wl, replayed_wl);
            assert_eq!(
                fs::read_to_string(engine.config().servers[0].join_list()).unwrap(),
                "",
                "replay must not re-write whitelist"
            );
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn players_rcon_and_logs_enforce_operator_permission_sets() {
        use super::super::operators::{self, Set};
        use super::super::Route;

        let cases = [
            ("GET", "/api/host/1/profiles/srv-a/players", Some(Set::Read)),
            ("POST", "/api/host/1/profiles/srv-a/players/kick", Some(Set::Operate)),
            ("POST", "/api/host/1/profiles/srv-a/players/ban", Some(Set::Operate)),
            ("POST", "/api/host/1/profiles/srv-a/players/unban", Some(Set::Operate)),
            ("POST", "/api/host/1/profiles/srv-a/players/message", Some(Set::Operate)),
            ("GET", "/api/host/1/profiles/srv-a/players/whitelist", Some(Set::Read)),
            ("POST", "/api/host/1/profiles/srv-a/players/whitelist", Some(Set::Operate)),
            ("GET", "/api/host/1/profiles/srv-a/bans", Some(Set::Read)),
            ("POST", "/api/host/1/profiles/srv-a/bans", Some(Set::Operate)),
            ("GET", "/api/host/1/profiles/srv-a/admins", Some(Set::Read)),
            ("POST", "/api/host/1/profiles/srv-a/admins", Some(Set::Configure)),
            ("POST", "/api/host/1/profiles/srv-a/rcon", Some(Set::Operate)),
            ("GET", "/api/host/1/profiles/srv-a/logs", Some(Set::Read)),
        ];
        for (method, path, expected) in cases {
            let route = Route::parse(method, path).expect("route should parse");
            assert!(route.permission() == expected, "{method} {path}");
        }

        let root = own_dir("host-players-perm");
        let mut srv = server_with_folder("Island", "srv-a", &root.join("srv"));
        srv.admins.push(PLAYER_B.into());
        srv.admin_tags = "private-admin-tag".into();
        fixture_with(vec![srv], |api, engine, _, dir| {
            let now = chrono::Utc::now();
            let (_, ro_token) = operators::mint(dir, "ro-key".into(), vec![Set::Read], 7, "ro".into(), now).unwrap();
            let ro_key = operators::authenticate(dir, Some(&format!("Bearer {ro_token}")), now).unwrap();
            let (_, op_token) = operators::mint(dir, "op-key".into(), vec![Set::Operate], 7, "op".into(), now).unwrap();
            let op_key = operators::authenticate(dir, Some(&format!("Bearer {op_token}")), now).unwrap();

            // Read-only key can read players, whitelist, bans, admins, logs...
            for path in [
                "/api/host/1/profiles/srv-a/players",
                "/api/host/1/profiles/srv-a/players/whitelist",
                "/api/host/1/profiles/srv-a/bans",
                "/api/host/1/profiles/srv-a/admins",
                "/api/host/1/profiles/srv-a/logs",
            ] {
                let ok = api.dispatch_authenticated(engine, "GET", path, "", super::super::Authentication::Operator(&ro_key), None);
                assert_eq!(ok.0, "200 OK", "{path}: {}", ok.1);
            }

            // ...but is denied on all operate mutations!
            for (path, body) in [
                (
                    "/api/host/1/profiles/srv-a/players/kick",
                    json!({"hostId": HOST_ID, "requestId": "p1", "playerId": PLAYER_A}),
                ),
                (
                    "/api/host/1/profiles/srv-a/players/ban",
                    json!({"hostId": HOST_ID, "requestId": "p2", "playerId": PLAYER_A}),
                ),
                (
                    "/api/host/1/profiles/srv-a/players/unban",
                    json!({"hostId": HOST_ID, "requestId": "p3", "playerId": PLAYER_A}),
                ),
                (
                    "/api/host/1/profiles/srv-a/players/message",
                    json!({"hostId": HOST_ID, "requestId": "p4", "text": "hi"}),
                ),
                (
                    "/api/host/1/profiles/srv-a/players/whitelist",
                    json!({"hostId": HOST_ID, "requestId": "p5", "add": [PLAYER_A]}),
                ),
                (
                    "/api/host/1/profiles/srv-a/bans",
                    json!({"hostId": HOST_ID, "requestId": "p6", "add": [PLAYER_A]}),
                ),
                (
                    "/api/host/1/profiles/srv-a/admins",
                    json!({"hostId": HOST_ID, "requestId": "p7", "add": [PLAYER_A]}),
                ),
                (
                    "/api/host/1/profiles/srv-a/rcon",
                    json!({"hostId": HOST_ID, "requestId": "p8", "command": "SaveWorld"}),
                ),
            ] {
                let denied = api.dispatch_authenticated(
                    engine,
                    "POST",
                    path,
                    &body.to_string(),
                    super::super::Authentication::Operator(&ro_key),
                    None,
                );
                expect_error(denied, "403 Forbidden", "permission_required");
            }

            // Legacy callers can see players only on visible profiles. Operator keys above use their own grants.
            let legacy = |path: &str| api.dispatch_authenticated(engine, "GET", path, "", super::super::Authentication::Legacy(AUTH), None);
            engine.config().servers[0].tool_access = 0;
            expect_error(legacy("/api/host/1/profiles/srv-a/players"), "404 Not Found", "server_not_found");
            engine.config().servers[0].tool_access = crate::config::WATCH_ONLY;
            assert_eq!(legacy("/api/host/1/profiles/srv-a/players").0, "200 OK");
            for path in ["/api/host/1/profiles/srv-a/logs", "/api/host/1/profiles/srv-a/admins"] {
                expect_error(legacy(path), "403 Forbidden", "permission_required");
            }
            let settings_path = "/api/host/1/profiles/srv-a?include=settings";
            let restricted = expect(legacy(settings_path), "200 OK");
            let settings = &restricted["profile"]["settings"];
            assert_eq!(settings["identity_and_network"]["name"], "Island");
            assert!(settings.get("admin_lists").is_none());
            assert!(!restricted.to_string().contains(PLAYER_B));
            assert!(!restricted.to_string().contains("private-admin-tag"));
            let authorized = api.dispatch_authenticated(
                engine,
                "GET",
                settings_path,
                "",
                super::super::Authentication::Operator(&ro_key),
                None,
            );
            let full = expect(authorized, "200 OK");
            let admins = &full["profile"]["settings"]["admin_lists"];
            assert_eq!(admins["admins"], json!([PLAYER_B]));
            assert_eq!(admins["admin_tags"], "private-admin-tag");

            // Admin lists are a settings group: operate alone cannot change them.
            let admins_by_operate = api.dispatch_authenticated(
                engine,
                "POST",
                "/api/host/1/profiles/srv-a/admins",
                &json!({"hostId": HOST_ID, "requestId": "op-adm-denied", "add": [PLAYER_A], "baseRevision": "r"}).to_string(),
                super::super::Authentication::Operator(&op_key),
                None,
            );
            expect_error(admins_by_operate, "403 Forbidden", "permission_required");

            // Operate-only key is allowed on operate mutations and denied on Read routes!
            let denied_read = api.dispatch_authenticated(
                engine,
                "GET",
                "/api/host/1/profiles/srv-a/players",
                "",
                super::super::Authentication::Operator(&op_key),
                None,
            );
            expect_error(denied_read, "403 Forbidden", "permission_required");

            let allowed_op = api.dispatch_authenticated(
                engine,
                "POST",
                "/api/host/1/profiles/srv-a/players/whitelist",
                &json!({"hostId": HOST_ID, "requestId": "op-wl", "add": [PLAYER_A]}).to_string(),
                super::super::Authentication::Operator(&op_key),
                None,
            );
            assert_eq!(allowed_op.0, "202 Accepted", "{}", allowed_op.1);

            // A configure key edits the admin list, and only from a named revision.
            let (_, cfg_token) = operators::mint(dir, "cfg-key".into(), vec![Set::Configure], 7, "cfg".into(), now).unwrap();
            let cfg_key = operators::authenticate(dir, Some(&format!("Bearer {cfg_token}")), now).unwrap();
            let unbased = api.dispatch_authenticated(
                engine,
                "POST",
                "/api/host/1/profiles/srv-a/admins",
                &json!({"hostId": HOST_ID, "requestId": "cfg-adm-0", "add": [PLAYER_A]}).to_string(),
                super::super::Authentication::Operator(&cfg_key),
                None,
            );
            expect_error(unbased, "400 Bad Request", "invalid_request");
            let current = api.dispatch_authenticated(
                engine,
                "GET",
                "/api/host/1/profiles/srv-a/admins",
                "",
                super::super::Authentication::Operator(&ro_key),
                None,
            );
            let revision = current.1["revision"].as_str().unwrap().to_owned();
            let allowed_cfg = api.dispatch_authenticated(
                engine,
                "POST",
                "/api/host/1/profiles/srv-a/admins",
                &json!({"hostId": HOST_ID, "requestId": "cfg-adm", "add": [PLAYER_A], "baseRevision": revision}).to_string(),
                super::super::Authentication::Operator(&cfg_key),
                None,
            );
            assert_eq!(allowed_cfg.0, "202 Accepted", "{}", allowed_cfg.1);
        });
    }

    #[test]
    fn log_search_matches_redacted_text_not_raw_secrets() {
        let root = own_dir("host-log-search-redact");
        let mut srv = server_with_folder("Island", "srv-a", &root.join("srv"));
        srv.server_password = "TopSecretServerPass99".into();
        fs::create_dir_all(srv.logs_dir()).unwrap();
        fs::write(
            srv.logs_dir().join("ShooterGame.log"),
            "Booting with ServerPassword=TopSecretServerPass99 ok\nNormal line here\n",
        )
        .unwrap();
        fixture_with(vec![srv], |api, engine, _, _| {
            let secret_query = expect(
                call(api, engine, "/profiles/srv-a/logs?search=TopSecretServerPass99", Value::Null),
                "200 OK",
            );
            assert_eq!(
                secret_query["matches"].as_array().unwrap().len(),
                0,
                "search must not act as an oracle for redacted secrets: {secret_query}"
            );
            let normal_query = expect(call(api, engine, "/profiles/srv-a/logs?search=Booting", Value::Null), "200 OK");
            let matches = normal_query["matches"].as_array().unwrap();
            assert_eq!(matches.len(), 1);
            let line = matches[0]["line"].as_str().unwrap();
            assert!(line.contains("[hidden]") && !line.contains("TopSecretServerPass99"), "{line}");
        });
    }

    #[test]
    fn bans_noop_set_returns_state_unavailable_when_db_is_unavailable() {
        let root = own_dir("host-bans-noop-unavailable");
        let srv = server_with_folder("Island", "srv-a", &root.join("srv"));
        let engine = engine_with(vec![srv]);
        let clock = Arc::new(TestClock::new(10_000));
        let random = TestRandom::new(77);
        // Point the HostApi state dir at a regular file so HostState::open fails (db remains None).
        let blocked_dir = root.join("not-a-dir");
        fs::write(&blocked_dir, b"file").unwrap();
        let api = HostApi::new(&blocked_dir, HOST_ID.into(), b"key", &clock, &random, 8);
        let reply = api.dispatch(
            &engine,
            "POST",
            &format!("{BASE}/profiles/srv-a/bans"),
            &json!({"hostId": HOST_ID, "requestId": "noop-1", "set": []}).to_string(),
            AUTH,
            None,
        );
        expect_error(reply, "503 Service Unavailable", "state_unavailable");
    }

    #[test]
    fn edit_admins_records_revision_attribution_for_subsequent_profile_edit_conflicts() {
        let root = own_dir("host-admins-attribution");
        let srv = server_with_folder("Island", "srv-a", &root.join("srv"));
        fixture_with(vec![srv], |api, engine, clock, _| {
            clock.set(20_000);
            let initial = expect(call(api, engine, "/profiles/srv-a?include=settings", Value::Null), "200 OK");
            let base_rev = initial["profile"]["revisions"]["admin_lists"].as_str().unwrap().to_owned();

            clock.set(21_000);
            expect(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/admins",
                    json!({"hostId": HOST_ID, "requestId": "adm-attr-1", "add": [PLAYER_A], "baseRevision": base_rev}),
                ),
                "202 Accepted",
            );

            // A stale profile edit against admin_lists should see lastChange attributed to the caller of /admins.
            let conflict = expect_error(
                call(
                    api,
                    engine,
                    "/profiles/srv-a/edit",
                    json!({
                        "hostId": HOST_ID,
                        "requestId": "adm-attr-conflict",
                        "revisions": {
                            "admin_lists": {
                                "baseRevision": base_rev,
                                "fields": {
                                    "admins": {"base": [], "value": [PLAYER_B]}
                                }
                            }
                        }
                    }),
                ),
                "409 Conflict",
                "revision_conflict",
            );
            let field = &conflict["groups"][0]["fields"][0];
            assert_eq!(field["field"], "admins", "{conflict}");
            assert_eq!(field["lastChange"]["operator"], api.caller_id(AUTH), "{conflict}");
            assert_eq!(field["lastChange"]["atMs"], 21_000, "{conflict}");
        });
    }
}
