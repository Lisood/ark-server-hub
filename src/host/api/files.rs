//! Host API file, INI, folder, copy, settings-copy, move, and remove routes.

use std::{
    cell::RefCell,
    collections::BTreeMap,
    fs,
    io::{self, Read},
    path::Path,
    sync::{atomic::AtomicBool, mpsc, Arc},
};

use serde_json::{json, Map, Value};

use crate::{
    config::Server,
    engine::{Engine, Live, State},
    ini,
    paths::Real,
    settings_file,
};

use super::{
    super::{
        audit::{AuditEvent, AuditOutcome, MutationPolicy},
        canonical_digest,
        error::ErrorCode,
        jobs::JobState,
        revisions::{Change, IniFile},
        sha256_hex,
    },
    backups, error, invalid_field, job_reply, lock, profiles, validate_host_path_arg, Access, ApiFailure, Caller, HostApi, Input, Result,
    OK,
};

#[cfg(target_os = "linux")]
use super::operators;

fn canonical_ini_name(field: &str, raw: &str) -> Result<&'static str> {
    validate_host_path_arg(field, raw)?;
    match raw {
        "game" | "Game.ini" => Ok("Game.ini"),
        "gus" | "GameUserSettings.ini" => Ok("GameUserSettings.ini"),
        _ => Err(invalid_field(
            field,
            "INI file must be game, gus, Game.ini, or GameUserSettings.ini",
        )),
    }
}

pub(super) fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(super) fn optional_bool(input: &Input, field: &str) -> Result<bool> {
    match input.0.get(field) {
        None => Ok(false),
        Some(value) => value.as_bool().ok_or_else(|| invalid_field(field, "Expected a boolean")),
    }
}

fn validate_non_empty_absolute_path(field: &str, raw: &str) -> Result<String> {
    validate_host_path_arg(field, raw)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() || !Path::new(trimmed).is_absolute() {
        return Err(invalid_field(field, "Path must be a non-empty absolute host path"));
    }
    Ok(trimmed.to_owned())
}

fn validate_optional_absolute_path(field: &str, raw: &str) -> Result<String> {
    validate_host_path_arg(field, raw)?;
    let trimmed = raw.trim();
    if !trimmed.is_empty() && !Path::new(trimmed).is_absolute() {
        return Err(invalid_field(field, "Path must be empty or an absolute host path"));
    }
    Ok(trimmed.to_owned())
}

fn validate_profile_name(name: &str) -> Result<()> {
    if name.trim().is_empty() {
        return Err(invalid_field("name", "Profile name must not be empty"));
    }
    if name.contains('\0') || name.contains('\r') || name.contains('\n') {
        return Err(invalid_field("name", "Profile name must not contain NUL or newline characters"));
    }
    Ok(())
}

fn read_ini_raw(server: &Server, file: &'static str) -> Result<(Vec<u8>, bool)> {
    if server.folder.trim().is_empty() || !Path::new(&server.folder).is_absolute() {
        return Err(error(ErrorCode::OperationRefused, "This server has no install folder set yet"));
    }
    let path = server.ini_dir().join(file);
    let read = || -> io::Result<Vec<u8>> {
        let root = Path::new(&server.folder);
        crate::paths::ensure_inside(&path, root)?;
        if !fs::symlink_metadata(&path)?.is_file() || crate::paths::is_linked_file(&path)? {
            return Err(io::Error::other("Expected an unlinked regular INI file"));
        }
        #[cfg(target_os = "linux")]
        let source = {
            use std::os::fd::AsFd;
            let folder = fs::File::open(root)?;
            let relative = path.strip_prefix(root).map_err(io::Error::other)?;
            crate::linux::fs::open_regular(folder.as_fd(), relative)?
        };
        #[cfg(not(target_os = "linux"))]
        let source = fs::File::open(&path)?;
        let mut bytes = Vec::new();
        source.take(settings_file::MAX_INI_BYTES + 1).read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    match read() {
        Ok(bytes) => {
            if bytes.len() as u64 > settings_file::MAX_INI_BYTES {
                return Err(error(ErrorCode::OperationRefused, settings_file::TOO_LARGE));
            }
            Ok((bytes, true))
        }
        Err(why) if why.kind() == std::io::ErrorKind::NotFound => Ok((Vec::new(), false)),
        Err(why) => Err(error(ErrorCode::OperationRefused, format!("Could not read {file}: {why}"))),
    }
}

const WAITING_CONFLICT: &str = "Review the protected waiting changes on the host before editing this file.";

/// What an INI read serves, and so what its revision hashes: when edits wait for `file`, the text the next
/// start will write, so a whole file saved from it keeps them; otherwise the bytes on disk as they are. Also
/// whether the file is on disk, and whether edits wait for it.
pub(super) fn served_ini(server: &Server, file: &'static str) -> Result<(Vec<u8>, bool, Option<Vec<u8>>)> {
    let (bytes, exists) = read_ini_raw(server, file)?;
    let disk = ini::decode_checked(&bytes).map_err(|why| error(ErrorCode::OperationRefused, why.to_string()))?;
    if disk.contains('\0') || disk.len() as u64 > settings_file::MAX_INI_BYTES {
        return Err(error(ErrorCode::OperationRefused, "Invalid or oversized settings text"));
    }
    let prepared = crate::ini_guard::guarded_text(server, file, exists.then_some(bytes.as_slice()))
        .map_err(|_| error(ErrorCode::OperationRefused, WAITING_CONFLICT))?;
    if let Some(waiting) = prepared.or_else(|| crate::launch::queued_over(server, file, &disk)) {
        if waiting.contains('\0') || waiting.len() as u64 > settings_file::MAX_INI_BYTES {
            return Err(error(ErrorCode::OperationRefused, settings_file::TOO_LARGE));
        }
        return Ok((waiting.into_bytes(), exists, Some(bytes)));
    }
    Ok((bytes, exists, None))
}

fn parse_ini_keys(redacted: &str) -> Vec<Value> {
    let built_in: Vec<String> = ini::REPEATABLE.iter().map(|s| (*s).to_owned()).collect();
    ini::entries_with(redacted, &built_in)
        .into_iter()
        .map(|entry| {
            let values: Vec<String> = entry
                .lines
                .iter()
                .filter_map(|line| line.split_once('=').map(|(_, value)| value.trim().to_owned()))
                .collect();
            json!({
                "section": entry.section,
                "key": entry.key,
                "list": entry.list,
                "value": values.last().cloned().unwrap_or_default(),
                "values": values,
            })
        })
        .collect()
}

// A history preview must not disclose comments, private directives, arbitrary
// section names or text values. Return recognised scalar settings in source
// order, including repeated keys. The preview can never be submitted as a file.
fn history_scalars(file: &str, text: &str) -> (String, bool) {
    let known: std::collections::HashMap<_, _> = crate::catalog::all()
        .iter()
        .filter(|s| s.file == file)
        .map(|s| ((Some(s.section.to_lowercase()), s.key.to_lowercase()), s))
        .collect();
    let mut result = String::new();
    let mut section = "";
    for (_, key, raw) in settings_file::ini_values(text) {
        let Some(setting) = known.get(&key) else { continue };
        let value = raw.trim();
        if value.len() > 64
            || settings_file::is_secret(setting.key, value)
            || !(value.eq_ignore_ascii_case("true")
                || value.eq_ignore_ascii_case("false")
                || value.parse::<f64>().is_ok_and(f64::is_finite))
        {
            continue;
        }
        if result.len() >= 16 * 1024 {
            return (result, true);
        }
        if section != setting.section {
            section = setting.section;
            result.push_str(&format!("[{section}]\n"));
        }
        result.push_str(&format!("{}={value}\n", setting.key));
    }
    (result, false)
}

// Let authorised clients group linked installs without exposing host paths or volume IDs.
fn installation_token(key: &ring::hmac::Key, server: &Server) -> Option<String> {
    let id = crate::paths::FileId::directory(std::path::Path::new(&server.folder)).ok()?;
    Some(super::super::hex(
        ring::hmac::sign(key, format!("ini-install\0{id:?}").as_bytes()).as_ref(),
    ))
}

// A plain digest of a redacted file's original bytes would let a reader guess the missing values offline.
fn ini_revision(key: &ring::hmac::Key, bytes: &[u8], hidden: bool) -> String {
    if !hidden {
        return sha256_hex(bytes);
    }
    let mut signature = ring::hmac::Context::with_key(key);
    signature.update(b"ini\0");
    signature.update(bytes);
    super::super::hex(signature.sign().as_ref())
}

/// The zips a server's own backups left inside its install folder, which deleting that folder takes too.
fn backups_inside(server: &Server) -> std::io::Result<usize> {
    let install = Real::of(Path::new(&server.folder))?;
    let chosen = Path::new(server.backup_dir.trim());
    // Earlier maps keep theirs in folders beside the current one. An install chosen as its own backup folder also
    // holds the game's files, so only the map's folder counts there.
    let chosen = if chosen.as_os_str().is_empty() || Real::of(chosen).is_ok_and(|chosen| chosen == install) {
        server.backups_dir()
    } else {
        chosen.to_path_buf()
    };
    let mut waiting = Vec::new();
    for base in [server.game_dir().join("Saved").join("SavedArks"), chosen] {
        match fs::metadata(&base) {
            Ok(_) if Real::of(&base)?.within(&install) => waiting.push(fs::canonicalize(&base)?),
            Ok(_) => {}
            Err(why) if why.kind() == std::io::ErrorKind::NotFound => {}
            Err(why) => return Err(why),
        }
    }
    let mut found = std::collections::HashSet::new();
    while let Some(folder) = waiting.pop() {
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            // Deleting the install removes a link, not what it leads to.
            if kind.is_dir() {
                waiting.push(entry.path());
            } else if kind.is_file() && crate::backup::is_archive(&entry.path()) {
                found.insert(entry.path());
            }
        }
    }
    Ok(found.len())
}

fn overlay_revision(key: &ring::hmac::Key, caller: &Caller, s: &Server, file: &str, exists: bool, disk: &[u8], served: &[u8]) -> String {
    let mut mac = ring::hmac::Context::with_key(key);
    mac.update(b"waiting-ini-v1");
    mac.update(&[u8::from(exists)]);
    for part in [
        caller.id.as_bytes(),
        s.endpoint.as_bytes(),
        s.folder.as_bytes(),
        file.as_bytes(),
        s.ini_guards.get(file).map_or(&[][..], |v| v.as_bytes()),
        disk,
        served,
    ] {
        mac.update(&(part.len() as u64).to_le_bytes());
        mac.update(part);
    }
    for row in s.pending_ini.iter().filter(|r| r[0] == file) {
        for value in row {
            mac.update(&(value.len() as u64).to_le_bytes());
            mac.update(value.as_bytes());
        }
    }
    super::super::hex(mac.sign().as_ref())
}

fn ini_view(key: &ring::hmac::Key, file: &'static str, bytes: &[u8], exists: bool, waiting: bool, last_change: Option<&Change>) -> Value {
    let decoded = ini::decode(bytes);
    let redacted = settings_file::without_passwords(&decoded);
    let hidden = redacted != decoded;
    json!({
        "name": file,
        "exists": exists,
        "waitingForNextStart": waiting,
        "revision": ini_revision(key, bytes, hidden),
        "sizeBytes": if hidden { redacted.len() } else { bytes.len() },
        "content": redacted,
        "sections": ini::sections(&redacted),
        "keys": parse_ini_keys(&redacted),
        "lastChange": last_change,
    })
}

pub(super) struct ParsedIniKeyEdit {
    section: String,
    key: String,
    value: Option<String>,
    /// `Some(None)` means the caller asserted the key was absent; `Some(Some(v))` asserts value `v`;
    /// `None` means the caller omitted `base` (requiring strict whole-file SHA-256 match).
    base: Option<Option<String>>,
}

pub(super) enum ParsedIniBody {
    WholeFile(String),
    KeyEdits(Vec<ParsedIniKeyEdit>),
}

fn validate_ini_key_edit(file: &'static str, item: &Value) -> Result<ParsedIniKeyEdit> {
    let obj = item
        .as_object()
        .ok_or_else(|| invalid_field("edits", "Each INI edit must be an object with section, key, and value"))?;
    let unknown: Vec<_> = obj
        .keys()
        .filter(|k| !matches!(k.as_str(), "section" | "key" | "value" | "base"))
        .map(|k| format!("edits.{k}"))
        .collect();
    if !unknown.is_empty() {
        return Err(error(ErrorCode::UnknownField, "INI edit contains unknown fields").with_fields(unknown));
    }
    let section = obj
        .get("section")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_field("edits.section", "Expected a section string"))?;
    let key = obj
        .get("key")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_field("edits.key", "Expected a key string"))?;
    let value = match obj.get("value") {
        None => return Err(invalid_field("edits.value", "Missing required value field")),
        Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return Err(invalid_field("edits.value", "Expected a string or null")),
    };
    let base = match obj.get("base") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(text)) => Some(Some(text.clone())),
        Some(_) => return Err(invalid_field("edits.base", "Expected a string or null")),
    };
    if section.is_empty()
        || section != section.trim()
        || section.contains(['[', ']', '='])
        || section.chars().any(char::is_control)
        || key.is_empty()
        || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || (file == "Game.ini" && section.eq_ignore_ascii_case("ServerSettings"))
    {
        return Err(invalid_field(
            "edits",
            "INI edit section and key must be valid single-line names for the selected file",
        ));
    }
    if let Some(ref val) = value {
        if val.chars().any(char::is_control) {
            return Err(invalid_field("edits.value", "INI value must not contain control characters"));
        }
        if val.contains("[hidden]") {
            return Err(invalid_field("edits.value", settings_file::REDACTED_VALUE));
        }
    }
    let check_val = value.as_deref().unwrap_or("");
    if key.eq_ignore_ascii_case("AdminListURL") || settings_file::is_secret(key, check_val) || settings_file::is_secret(key, "") {
        return Err(invalid_field("edits.key", settings_file::CREDENTIAL_SETTING));
    }
    Ok(ParsedIniKeyEdit {
        section: section.to_owned(),
        key: key.to_owned(),
        value,
        base,
    })
}

fn parse_ini_body(file: &'static str, input: &Input) -> Result<ParsedIniBody> {
    let has_content = input.0.contains_key("content");
    let has_edits = input.0.contains_key("edits");
    if has_content == has_edits {
        return Err(error(ErrorCode::InvalidRequest, "Supply exactly one of content or edits").with_fields(["content", "edits"]));
    }
    if has_content {
        let content = input.text("content")?;
        if content.contains('\0') {
            return Err(invalid_field("content", "INI content must not contain NUL bytes"));
        }
        if content.len() as u64 > settings_file::MAX_INI_BYTES {
            return Err(invalid_field("content", settings_file::TOO_LARGE));
        }
        return Ok(ParsedIniBody::WholeFile(content.to_owned()));
    }
    let items = input
        .0
        .get("edits")
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())
        .ok_or_else(|| invalid_field("edits", "Expected a non-empty array of INI edits"))?;
    let mut parsed = Vec::with_capacity(items.len());
    for item in items {
        parsed.push(validate_ini_key_edit(file, item)?);
    }
    Ok(ParsedIniBody::KeyEdits(parsed))
}

fn run_digest(live: &Live) -> String {
    let process = live.process.as_ref().map(|process| (process.pid(), process.created()));
    canonical_digest(&json!([
        live.state.label(),
        live.run_generation,
        process,
        live.backing_up,
        live.writing_settings,
        live.settings_zip,
        live.players.len(),
    ]))
}

fn profile_live_snapshot(engine: &Engine, id: &str) -> Result<(usize, Server, State, usize, String)> {
    let config = engine.config();
    let live = engine.live();
    let (index, (server, entry)) = config
        .servers
        .iter()
        .zip(live.iter())
        .enumerate()
        .find(|(_, (server, _))| !id.is_empty() && server.endpoint == id)
        .ok_or_else(profiles::no_server)?;
    Ok((index, server.clone(), entry.state, entry.players.len(), run_digest(entry)))
}

struct MoveSnapshot {
    source_folder: String,
    other_volume: bool,
    targets: Value,
    revisions: BTreeMap<String, String>,
    warnings: Vec<String>,
}

#[cfg(test)]
thread_local! {
    /// Run once in place of what someone at the server PC can do while an install is being checked.
    static BEFORE_DELETION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

struct RemoveSnapshot {
    /// The folder to delete and which directory that is, when its files go too.
    install: Option<(String, String)>,
    targets: Value,
    revisions: BTreeMap<String, String>,
    warnings: Vec<String>,
}

impl HostApi<'_> {
    /// As `run_job`, for work that goes on in the background after `work` returns: the job and its audit
    /// end with what the engine later sends on the channel `work` is given, as `refresh_backup_jobs` sees it.
    /// `false`, an error, or the sender dropped unsent, fails it. An error from `work` itself fails it at once.
    pub(super) fn run_reported_job<T>(
        &self,
        event: &mut AuditEvent,
        policy: MutationPolicy,
        precreated_job: Option<String>,
        request_recorded: bool,
        work: impl FnOnce(mpsc::Sender<T>) -> Result<Value>,
    ) -> Result<Value>
    where
        backups::TrackedWork: From<mpsc::Receiver<T>>,
    {
        let (job_id, unrecorded) = {
            let mut state = lock(&self.state);
            self.start_job(&mut state, event, policy, precreated_job, request_recorded, false)?
        };
        let (done_tx, done_rx) = mpsc::channel();
        let started = match work(done_tx) {
            Ok(started) => started,
            Err(why) => {
                let mut state = lock(&self.state);
                let clock = self.clock.as_ref();
                if let Some(id) = &event.job_id {
                    let _ = state.finish_job(id, JobState::Failed, clock);
                }
                state.audit_result(clock, event, AuditOutcome::Failed);
                return Err(why);
            }
        };
        lock(&self.state)
            .backup_jobs
            .push(backups::TrackedJob::reported(done_rx, event.clone()));
        Ok(job_reply(started, job_id.as_deref(), unrecorded))
    }

    pub(super) fn ini_read(&self, engine: &Engine, id: &str, query: &str, caller: &Caller) -> Result<(u16, Value)> {
        let history = query.starts_with("history=");
        let selected = if query.is_empty() {
            None
        } else if let Some((key, value)) = query.split_once('=') {
            if !matches!(key, "file" | "history") || value.contains('&') {
                return Err(error(ErrorCode::InvalidRequest, "Only ?file=game|gus is supported on INI reads"));
            }
            let decoded = crate::web::decoded(value);
            Some(canonical_ini_name("file", &decoded)?)
        } else {
            return Err(error(ErrorCode::InvalidRequest, "Only ?file=game|gus is supported on INI reads"));
        };

        let id = crate::web::decoded(id);
        let (server, _, _) = profiles::snapshot(engine, &id)?;
        let check_profile = |current: &Server| {
            if current.folder != server.folder || current.map != server.map {
                return Err(profiles::no_server());
            }
            caller.access(current, Access::Visible)
        };
        check_profile(&server)?;
        let installation = installation_token(&self.revision_key, &server);
        if history {
            let name = selected.ok_or_else(|| error(ErrorCode::InvalidRequest, "Choose one INI file"))?;
            let rows = crate::ini_guard::history(&server, name).map_err(|why| {
                let safe = match why.as_str() {
                    "The latest file exceeds the 24 MiB history preview limit" | "No saved revisions could be unlocked for this file." => {
                        why
                    }
                    _ => "The host could not read the saved INI revisions.".into(),
                };
                error(ErrorCode::OperationRefused, safe)
            })?;
            let mut revisions = Vec::new();
            let mut limited = false;
            for (label, text) in rows {
                if text.len() as u64 > settings_file::MAX_INI_BYTES {
                    limited = true;
                    continue;
                }
                let (content, clipped) = history_scalars(name, &text);
                // Local labels include the private file length. Do not disclose it to a remote reader.
                let label = label.split(" · ").next().unwrap_or("Earlier file");
                revisions.push(json!({"label":label, "content":content, "truncated":clipped}));
            }
            check_profile(&profiles::snapshot(engine, &id)?.0)?;
            return Ok((OK, json!({"profileId": id, "name": name, "revisions":revisions, "limited":limited})));
        }
        let targets: &[&'static str] = match &selected {
            Some(name) => std::slice::from_ref(name),
            None => &settings_file::FILES,
        };

        let mut files_map = Map::new();
        let mut raw_files = Vec::new();
        {
            let _turn = engine.files_turn();
            for &name in targets {
                match served_ini(&server, name) {
                    Ok((bytes, exists, waiting)) => raw_files.push((name, bytes, exists, waiting)),
                    Err(why) if selected.is_none() && why.message == WAITING_CONFLICT => {
                        files_map.insert(name.to_owned(), json!({"unavailable":"waitingConflict"}));
                    }
                    Err(why) => return Err(why),
                }
            }
        }

        let changes = {
            let state = lock(&self.state);
            raw_files
                .iter()
                .map(|(name, _, _, _)| state.ini_changes.get(&(id.clone(), (*name).to_owned())).cloned())
                .collect::<Vec<_>>()
        };

        let mut single_view = None;
        for ((name, bytes, exists, waiting), change) in raw_files.into_iter().zip(changes) {
            let mut view = ini_view(&self.revision_key, name, &bytes, exists, waiting.is_some(), change.as_ref());
            if let Some(raw) = waiting {
                view["revision"] = json!(overlay_revision(&self.revision_key, caller, &server, name, exists, &raw, &bytes));
                // Only project known numeric and boolean values. A queued edit may
                // have removed sensitive lines that no client should recover.
                if let Ok(text) = ini::decode_checked(&raw) {
                    let (values, clipped) = history_scalars(name, &text);
                    if !clipped {
                        view["diskScalars"] = json!(values);
                    }
                }
            }
            if selected == Some(name) {
                single_view = Some(view.clone());
            }
            files_map.insert(name.to_owned(), view);
        }

        check_profile(&profiles::snapshot(engine, &id)?.0)?;
        if installation_token(&self.revision_key, &server) != installation {
            return Err(error(
                ErrorCode::OperationRefused,
                "The installation changed while reading settings. Refresh and try again.",
            ));
        }
        let mut reply = json!({
            "profileId": id,
            "installationRevision": installation,
            "files": Value::Object(files_map),
        });
        if let Some(view) = single_view {
            reply["file"] = view;
        }
        Ok((OK, reply))
    }

    pub(super) fn ini_edit(&self, engine: &Arc<Engine>, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(
            body,
            &["hostId", "requestId", "file", "baseRevision"],
            &["content", "edits", "force", "installationRevision"],
        )?;
        let file = canonical_ini_name("file", input.text("file")?)?;
        let base_revision = input.text("baseRevision")?;
        if !is_sha256_hex(base_revision) {
            return Err(invalid_field(
                "baseRevision",
                "baseRevision must be a 64-character lowercase SHA-256 hex digest",
            ));
        }
        let force = optional_bool(&input, "force")?;
        let installation = input
            .0
            .contains_key("installationRevision")
            .then(|| input.text("installationRevision"))
            .transpose()?;
        if installation.is_some_and(|s| !is_sha256_hex(s)) {
            return Err(invalid_field(
                "installationRevision",
                "Expected the installation revision from the reviewed settings",
            ));
        }
        let change = parse_ini_body(file, &input)?;
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Privileged;

        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, request_recorded| {
            let (_, name) = profiles::find(engine, &id)?;
            event.operation = "ini_edit".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(name);
            event.target = Some(file.into());
            event.changed_fields = vec![file.into()];
            self.run_job_with_failure(event, policy, precreated_job, request_recorded, |event| {
                self.write_ini(engine, &id, file, base_revision, installation, change, force, caller, event)
            })
        })
    }

    /// Writes `file` of profile `id` through the settings editor's hold, safety copy and queue. A whole file
    /// needs what `ini_read` serves (the text waiting for the next start when edits wait, else the bytes on
    /// disk) to still hash to `base_revision`. Key edits need that, or each edited key to still hold its `base` value. Otherwise refuses with 409 and the current values; the refused text is
    /// dropped with the request and never stored.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn write_ini(
        &self,
        engine: &Arc<Engine>,
        id: &str,
        file: &'static str,
        base_revision: &str,
        installation: Option<&str>,
        change: ParsedIniBody,
        force: bool,
        caller: &Caller,
        event: &mut AuditEvent,
    ) -> std::result::Result<Value, ApiFailure> {
        let (index, server) = {
            let config = engine.config();
            let index = config
                .servers
                .iter()
                .position(|server| !id.is_empty() && server.endpoint == id)
                .ok_or_else(profiles::no_server)?;
            (index, config.servers[index].clone())
        };
        caller.access(&server, Access::Control)?;
        if server.folder.trim().is_empty() || !Path::new(&server.folder).is_absolute() {
            return Err(error(ErrorCode::OperationRefused, "This server has no install folder set yet").into());
        }
        let _turn = lock(&self.ini_io);
        let last_change = lock(&self.state).ini_changes.get(&(id.to_owned(), file.to_owned())).cloned();
        let conflict = RefCell::new(None);
        #[cfg(target_os = "linux")]
        let mut denied = false;
        let stored = settings_file::edit_file_with(
            engine,
            index,
            &server,
            file,
            force,
            settings_file::EditSource::Host,
            &|| {},
            &|| {},
            |old, written| {
                // Hashed as `served_ini` does, so a whole file read with edits waiting replaces the text that
                // holds them, and one read before they were queued is refused rather than dropping them.
                let current = engine
                    .server(index)
                    .filter(|s| s.endpoint == server.endpoint && s.folder == server.folder)
                    .ok_or_else(|| "The selected server changed. Reopen the file.".to_owned())?;
                if caller.tool_controls && !crate::ipc::controls(&current) {
                    return Err("Control access changed. Reopen the file.".into());
                }
                let waiting = settings_file::waiting_for(&current, file);
                let old = old.map_err(|why| why.to_string())?;
                let redacted = settings_file::without_passwords(&old);
                let current_revision = if waiting {
                    overlay_revision(
                        &self.revision_key,
                        caller,
                        &current,
                        file,
                        !written.is_empty() || server.ini_dir().join(file).is_file(),
                        written,
                        old.as_bytes(),
                    )
                } else {
                    ini_revision(&self.revision_key, written, redacted != old)
                };
                let unchanged = current_revision == base_revision;
                let moved = installation.is_some_and(|token| installation_token(&self.revision_key, &current).as_deref() != Some(token));
                let refuse = |conflicts: Option<Vec<Value>>| {
                    let mut entry = json!({
                        "file": IniFile { profile_id: id.to_owned(), name: file.to_owned() },
                        "baseRevision": base_revision,
                        "currentRevision": current_revision,
                        "exists": !written.is_empty() || server.ini_dir().join(file).is_file(),
                        "content": redacted,
                        "lastChange": last_change,
                    });
                    if let Some(conflicts) = conflicts {
                        entry["conflicts"] = json!(conflicts);
                    }
                    let message = if moved {
                        "The installation changed. Read the files again before reviewing changes.".to_owned()
                    } else if installation.is_some() {
                        format!("{file} changed. Review the whole file again before applying these changes.")
                    } else {
                        format!("{file} changed since editing began")
                    };
                    *conflict.borrow_mut() = Some(json!({
                        "error": ErrorCode::RevisionConflict,
                        "message": message,
                        "fields": [if moved { "installationRevision" } else { "baseRevision" }],
                        "groups": [],
                        "iniFiles": [entry],
                    }));
                    Err(message)
                };
                if moved || ((waiting || installation.is_some()) && !unchanged) {
                    return refuse(None);
                }
                #[cfg(target_os = "linux")]
                let before = old.clone();
                let next = match change {
                    ParsedIniBody::WholeFile(content) => {
                        if !unchanged {
                            return refuse(None);
                        }
                        let next =
                            settings_file::keep_passwords(&content, &old).map_err(|why| format!("{file} was not replaced: {why}"))?;
                        let changed_secrets = !settings_file::same_protected(&old, &next);
                        // Accept blank placeholders. Reject explicit secret values even if guessed correctly,
                        // and reject removing or moving a protected setting by omission.
                        #[cfg(target_os = "linux")]
                        if !caller.allows(operators::Set::Credentials)
                            && (settings_file::without_passwords(&content) != content || changed_secrets)
                        {
                            denied = true;
                            return Err("Editing private settings requires the credentials permission".into());
                        }
                        if changed_secrets || settings_file::without_passwords(&content) != content {
                            return Err(
                                "Keep hidden settings in their original section and order. Use the credential controls to change them."
                                    .into(),
                            );
                        }
                        next
                    }
                    ParsedIniBody::KeyEdits(edits) => {
                        let conflicts: Vec<Value> = edits
                            .iter()
                            .filter_map(|edit| {
                                let current = ini::get(&old, &edit.section, &edit.key);
                                let hidden = current.as_deref().is_some_and(|value| settings_file::is_secret(&edit.key, value));
                                let agrees = unchanged || (!hidden && edit.base.as_ref().is_some_and(|base| *base == current));
                                (!agrees).then(|| {
                                    json!({
                                        "section": edit.section,
                                        "key": edit.key,
                                        "current": if hidden { Value::Null } else { json!(current) },
                                        "hidden": hidden,
                                        "lastChange": last_change,
                                    })
                                })
                            })
                            .collect();
                        if !conflicts.is_empty() {
                            return refuse(Some(conflicts));
                        }
                        let mut next = old;
                        for edit in &edits {
                            next = settings_file::apply_key(next, file, &edit.section, &edit.key, edit.value.as_deref())?;
                        }
                        next
                    }
                };
                #[cfg(target_os = "linux")]
                if !caller.allows(operators::Set::Credentials) {
                    if let Some((line, why)) = settings_file::unclear_line(&before, &next) {
                        denied = true;
                        return Err(format!("Line {line} {why}. Adding that requires the credentials permission"));
                    }
                }
                settings_file::check_ini(file, &next)?;
                if ini::encode_like(written, &next).len() as u64 > settings_file::MAX_INI_BYTES {
                    return Err(settings_file::TOO_LARGE.into());
                }
                Ok(next)
            },
        );
        if let Err(why) = stored {
            #[cfg(target_os = "linux")]
            if denied {
                return Err(error(ErrorCode::PermissionRequired, why).into());
            }
            return Err(match conflict.into_inner() {
                Some(body) => ApiFailure::Conflict(body),
                None => error(ErrorCode::OperationRefused, why).with_fields(["file"]).into(),
            });
        }
        let current = engine.server(index).filter(|current| current.endpoint == id).unwrap_or(server);
        let (bytes, exists, waiting) = served_ini(&current, file)?;
        let change = Change {
            operator: caller.id.clone(),
            at_ms: self.clock.now_ms(),
        };
        let mut view = ini_view(&self.revision_key, file, &bytes, exists, waiting.is_some(), Some(&change));
        if let Some(raw) = waiting {
            view["revision"] = json!(overlay_revision(&self.revision_key, caller, &current, file, exists, &raw, &bytes));
        }
        let revision = view["revision"].as_str().expect("INI revision is a string").to_owned();
        lock(&self.state)
            .ini_changes
            .insert((id.to_owned(), file.to_owned()), change.clone());
        event.revisions.insert(file.to_owned(), revision.clone());
        Ok(json!({
            "profileId": id,
            "file": view,
            "revision": revision,
            "previousRevision": base_revision,
        }))
    }

    pub(super) fn profile_folder(&self, engine: &Engine, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "folder"], &["baseRevision"])?;
        let folder = validate_optional_absolute_path("folder", input.text("folder")?)?;
        let base_revision = match input.0.get("baseRevision") {
            None => None,
            Some(v) => Some(
                v.as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| invalid_field("baseRevision", "Expected a non-empty revision string"))?,
            ),
        };
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Privileged;

        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, request_recorded| {
            let (server, _, _) = profiles::snapshot(engine, &id)?;
            event.operation = "profile_folder".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(server.name.clone());
            event.target = Some(folder.clone());
            event.changed_fields = vec!["folder".into()];

            self.run_job(event, policy, precreated_job, request_recorded, || {
                let (previous_folder, no_save) = {
                    let config = engine.config();
                    let current = config
                        .servers
                        .iter()
                        .find(|s| !id.is_empty() && s.endpoint == id)
                        .ok_or_else(profiles::no_server)?;
                    if let Some(expected) = base_revision {
                        let revs = profiles::revisions(&self.revision_key, current);
                        if revs.get("identity_and_network").map(String::as_str) != Some(expected) {
                            return Err(error(
                                ErrorCode::RevisionConflict,
                                "Profile identity_and_network settings changed since editing began",
                            )
                            .with_fields(["baseRevision"]));
                        }
                    }
                    (current.folder.clone(), config.no_save)
                };

                engine
                    .set_folder(&id, folder.clone(), None)
                    .map_err(|why| error(ErrorCode::OperationRefused, why).with_fields(["folder"]))?;

                if !no_save {
                    if let Err(io_err) = engine.try_save() {
                        let mut config = engine.config();
                        if let Some(s) = config.servers.iter_mut().find(|s| s.endpoint == id) {
                            s.folder = previous_folder;
                        }
                        return Err(error(
                            ErrorCode::StateUnavailable,
                            format!("Could not persist folder change: {io_err}"),
                        ));
                    }
                }

                let (updated, state, players) = profiles::snapshot(engine, &id)?;
                let view = profiles::view(&self.revision_key, &self.host_id, &updated, state, players);
                Ok(json!({
                    "profileId": id,
                    "folder": updated.folder,
                    "previousFolder": previous_folder,
                    "profile": view,
                }))
            })
            .map_err(ApiFailure::from)
        })
    }

    pub(super) fn profile_copy(&self, engine: &Arc<Engine>, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "name", "folder"], &["withFiles"])?;
        let name = input.text("name")?;
        validate_profile_name(name)?;
        let folder = validate_non_empty_absolute_path("folder", input.text("folder")?)?;
        let with_files = optional_bool(&input, "withFiles")?;
        #[cfg(target_os = "linux")]
        if with_files && !(caller.allows(operators::Set::Files) && caller.allows(operators::Set::Credentials)) {
            return Ok((
                403,
                json!({"error": "permission_required", "message": "Copying server files requires files and credentials permissions", "fields": []}),
            ));
        }
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Privileged;

        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, request_recorded| {
            let (_, source_name) = profiles::find(engine, &id)?;
            event.operation = "profile_copy".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(source_name);
            event.target = Some(folder.clone());

            if with_files {
                // The files copy in the background; the job ends once the copy is added and saved, or failed.
                return self
                    .run_reported_job(event, policy, precreated_job, request_recorded, |done| {
                        let off = Arc::new(AtomicBool::new(false));
                        engine
                            .copy_server_by_endpoint(&id, name.trim(), &folder, true, &off, Some(done))
                            .map_err(|why| error(ErrorCode::OperationRefused, why))?;
                        Ok(json!({
                            "sourceProfileId": id,
                            "name": name.trim(),
                            "folder": folder,
                            "withFiles": true,
                            "mode": "background",
                        }))
                    })
                    .map_err(ApiFailure::from);
            }

            self.run_job(event, policy, precreated_job, request_recorded, || {
                let off = Arc::new(AtomicBool::new(false));
                engine
                    .copy_server_by_endpoint(&id, name.trim(), &folder, false, &off, None)
                    .map_err(|why| error(ErrorCode::OperationRefused, why))?;

                let copied = {
                    let config = engine.config();
                    let live = engine.live();
                    config
                        .servers
                        .iter()
                        .zip(live.iter())
                        .find(|(s, _)| s.name.eq_ignore_ascii_case(name.trim()))
                        .map(|(s, l)| (s.clone(), l.state, l.players.len()))
                };
                match copied {
                    Some((server, state, players)) => {
                        let copied_id = server.endpoint.clone();
                        let view = profiles::view(&self.revision_key, &self.host_id, &server, state, players);
                        Ok(json!({
                            "sourceProfileId": id,
                            "copiedProfileId": copied_id,
                            "folder": server.folder,
                            "withFiles": false,
                            "profile": view,
                        }))
                    }
                    None => Ok(json!({
                        "sourceProfileId": id,
                        "name": name.trim(),
                        "folder": folder,
                        "withFiles": false,
                    })),
                }
            })
            .map_err(ApiFailure::from)
        })
    }

    pub(super) fn profile_settings_copy(&self, engine: &Engine, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "targetProfileId"], &[])?;
        let target_id = input.text("targetProfileId")?;
        validate_host_path_arg("targetProfileId", target_id)?;
        if target_id.trim().is_empty() {
            return Err(invalid_field("targetProfileId", "targetProfileId must not be empty"));
        }
        let id = crate::web::decoded(id);
        if target_id == id {
            return Err(invalid_field("targetProfileId", "Cannot copy settings from a profile onto itself"));
        }
        // The copy preserves built-in server passwords but may replace private values in mod sections.
        #[cfg(target_os = "linux")]
        if !caller.allows(operators::Set::Credentials) {
            return Err(error(
                ErrorCode::PermissionRequired,
                "Copying INI settings requires the credentials permission",
            ));
        }
        let policy = MutationPolicy::Privileged;

        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, request_recorded| {
            let (_, source_name) = profiles::find(engine, &id)?;
            let _ = profiles::find(engine, target_id)?;
            event.operation = "settings_copy".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(source_name);
            event.target = Some(target_id.to_owned());

            self.run_job(event, policy, precreated_job, request_recorded, || {
                let summary = engine
                    .copy_settings_between_sync(&id, target_id)
                    .map_err(|why| error(ErrorCode::OperationRefused, why))?;
                Ok(json!({
                    "sourceProfileId": id,
                    "targetProfileId": target_id,
                    "summary": summary,
                }))
            })
            .map_err(ApiFailure::from)
        })
    }

    fn move_snapshot(&self, engine: &Engine, id: &str, target_folder: &str) -> Result<MoveSnapshot> {
        let (_, server, state, players, run) = profile_live_snapshot(engine, id)?;
        let (affected, other_volume, size_bytes, source_identity) = engine
            .preview_move_by_endpoint(id, target_folder)
            .map_err(|why| error(ErrorCode::OperationRefused, why))?;

        let targets = json!({
            "profileId": id,
            "name": server.name,
            "state": state.label().to_ascii_lowercase(),
            "playersOnline": players,
            "sourceFolder": server.folder,
            "targetFolder": target_folder,
            "otherVolume": other_volume,
            "affectedProfiles": affected,
            "sizeBytes": size_bytes,
            "backup": null,
        });
        let mut revisions = profiles::revisions(&self.revision_key, &server);
        revisions.insert("run".into(), run);
        revisions.insert(
            "move".into(),
            canonical_digest(&json!([
                server.folder,
                target_folder,
                source_identity,
                other_volume,
                affected,
                size_bytes,
            ])),
        );
        let mut warnings = vec![format!("Moving {} from {} to {}", server.name, server.folder, target_folder)];
        if other_volume {
            warnings
                .push("The new folder is on another drive, so the files are copied first and the old folder is removed after that".into());
        }
        if affected.len() > 1 {
            warnings.push(format!("{} servers use this folder and are changed together", affected.len()));
        }
        Ok(MoveSnapshot {
            source_folder: server.folder,
            other_volume,
            targets,
            revisions,
            warnings,
        })
    }

    pub(super) fn preview_move(&self, engine: &Engine, id: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        #[cfg(target_os = "linux")]
        if !caller.allows(operators::Set::Files) {
            return Ok((
                403,
                json!({"error": "permission_required", "message": "Moving server files requires both host and files permissions", "fields": []}),
            ));
        }
        let input = Input::read(body, &["hostId", "folder"], &[])?;
        self.check_host(&input)?;
        let target_folder = validate_non_empty_absolute_path("folder", input.text("folder")?)?;
        let id = crate::web::decoded(id);
        let snap = self.move_snapshot(engine, &id, &target_folder)?;
        let plan = lock(&self.plans).preview(
            &caller.id,
            &self.host_id,
            "profile_move",
            snap.targets,
            snap.revisions,
            snap.warnings,
        );
        Ok((OK, json!({"plan": plan})))
    }

    pub(super) fn execute_move(&self, engine: &Arc<Engine>, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        #[cfg(target_os = "linux")]
        if !caller.allows(operators::Set::Files) {
            return Ok((
                403,
                json!({"error": "permission_required", "message": "Moving server files requires both host and files permissions", "fields": []}),
            ));
        }
        let input = Input::read(body, &["hostId", "requestId", "planId"], &[])?;
        let plan_id = input.text("planId")?;
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Privileged;

        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, request_recorded| {
            // Claim and consume plan under the plans lock, then perform all filesystem revalidation
            // and move I/O completely outside lock(&self.plans).
            let preview = lock(&self.plans).claim(plan_id, &caller.id, &self.host_id, "profile_move")?;
            if preview.targets["profileId"].as_str() != Some(id.as_str()) {
                return Err(error(ErrorCode::PlanStale, "Plan targets a different profile").into());
            }
            let target_folder = preview.targets["targetFolder"]
                .as_str()
                .ok_or_else(|| error(ErrorCode::PlanStale, "Plan is missing targetFolder"))?
                .to_owned();
            validate_host_path_arg("folder", &target_folder).map_err(|why| error(ErrorCode::PlanStale, why.message))?;

            let snap = self
                .move_snapshot(engine, &id, &target_folder)
                .map_err(|why| error(ErrorCode::PlanStale, why.message))?;
            if snap.targets != preview.targets || snap.revisions != preview.revisions {
                return Err(error(
                    ErrorCode::PlanStale,
                    "The server folder, destination, settings, or running state changed since preview",
                )
                .into());
            }

            let (_, name) = profiles::find(engine, &id)?;
            event.operation = "profile_move".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(name);
            event.target = Some(target_folder.clone());
            event.revisions = preview.revisions;

            let start = |done: Option<mpsc::Sender<bool>>| -> Result<Value> {
                let off = Arc::new(AtomicBool::new(false));
                engine
                    .move_install_by_endpoint(&id, &target_folder, &off, done)
                    .map_err(|why| error(ErrorCode::OperationRefused, why))?;
                Ok(json!({
                    "profileId": id,
                    "fromFolder": snap.source_folder,
                    "toFolder": target_folder,
                    "otherVolume": snap.other_volume,
                    "result": if snap.other_volume { "moving" } else { "moved" },
                }))
            };
            let started = if snap.other_volume {
                // Copied across in the background; the job ends once the settings name the new folder, or the move failed.
                self.run_reported_job(event, policy, precreated_job, request_recorded, |done| start(Some(done)))
            } else {
                self.run_job(event, policy, precreated_job, request_recorded, || start(None))
            };
            started.map_err(ApiFailure::from)
        })
    }

    fn remove_snapshot(&self, engine: &Engine, id: &str, delete_files: bool, caller: &Caller) -> Result<RemoveSnapshot> {
        // Deleting the files takes the world and the backups beside it, so it needs what a wipe does.
        if delete_files {
            caller.require_access(engine, id, Access::Risky)?;
        }
        let (_, server, state, players, run) = profile_live_snapshot(engine, id)?;
        let (size_bytes, dir_identity) = engine
            .preview_remove_by_endpoint(id, delete_files)
            .map_err(|why| error(ErrorCode::OperationRefused, why))?;
        let mut targets = json!({
            "profileId": id,
            "name": server.name,
            "folder": server.folder,
            "deleteFiles": delete_files,
            "state": state.label().to_ascii_lowercase(),
            "playersOnline": players,
            "sizeBytes": size_bytes,
            "backup": null,
        });
        let backups = delete_files.then(|| backups_inside(&server));
        if let Some(count) = &backups {
            targets["backupCount"] = json!(count.as_ref().ok());
        }
        let mut revisions = profiles::revisions(&self.revision_key, &server);
        revisions.insert("run".into(), run);
        revisions.insert(
            "remove".into(),
            canonical_digest(&json!([server.folder, delete_files, size_bytes, &dir_identity])),
        );
        let install = dir_identity.map(|identity| (server.folder.clone(), identity));
        let mut warnings = vec![format!("{} leaves this Hub", server.name)];
        if delete_files {
            warnings.push(format!(
                "Everything in {} ({}) is deleted for good",
                server.folder,
                crate::process::format_bytes(size_bytes)
            ));
            match backups {
                None | Some(Ok(0)) => {}
                Some(Ok(1)) => {
                    warnings.push("1 backup is inside this folder and will be deleted too. Copy it first if you want to keep it.".into());
                }
                Some(Ok(count)) => warnings.push(format!(
                    "{count} backups are inside this folder and will be deleted too. Copy any you want to keep first."
                )),
                Some(Err(why)) => {
                    log::warn!("Could not count the backups inside an install to delete: {why}");
                    warnings.push(
                        "The backups inside this folder could not be counted. Any there will be deleted too. Copy any you want to keep first."
                            .into(),
                    );
                }
            }
        } else {
            warnings.push(format!("Its files stay in {}", server.folder));
        }
        Ok(RemoveSnapshot {
            install,
            targets,
            revisions,
            warnings,
        })
    }

    pub(super) fn preview_remove(&self, engine: &Engine, id: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId"], &["deleteFiles"])?;
        self.check_host(&input)?;
        let delete_files = optional_bool(&input, "deleteFiles")?;
        let id = crate::web::decoded(id);
        let snap = self.remove_snapshot(engine, &id, delete_files, caller)?;
        let plan = lock(&self.plans).preview(
            &caller.id,
            &self.host_id,
            "profile_remove",
            snap.targets,
            snap.revisions,
            snap.warnings,
        );
        Ok((OK, json!({"plan": plan})))
    }

    pub(super) fn execute_remove(&self, engine: &Arc<Engine>, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "planId"], &[])?;
        let plan_id = input.text("planId")?;
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Privileged;

        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, request_recorded| {
            // Claim and consume plan under the plans lock, then perform all filesystem revalidation
            // and deletion completely outside lock(&self.plans).
            let preview = lock(&self.plans).claim(plan_id, &caller.id, &self.host_id, "profile_remove")?;
            if preview.targets["profileId"].as_str() != Some(id.as_str()) {
                return Err(error(ErrorCode::PlanStale, "Plan targets a different profile").into());
            }
            let delete_files = preview.targets["deleteFiles"].as_bool().unwrap_or(false);
            let snap = self
                .remove_snapshot(engine, &id, delete_files, caller)
                .map_err(backups::stale_or_denied)?;
            if snap.targets != preview.targets || snap.revisions != preview.revisions {
                return Err(error(
                    ErrorCode::PlanStale,
                    "The profile, its files, or running state changed since preview",
                )
                .into());
            }

            let (_, name) = profiles::find(engine, &id)?;
            event.operation = "profile_remove".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(name);
            event.target = Some(plan_id.into());
            event.revisions = preview.revisions;

            let removed = json!({
                "profileId": id,
                "deleteFiles": delete_files,
                "result": "removed",
            });
            let started = if delete_files {
                // The install is deleted in the background; the job ends once it is gone, or was kept.
                self.run_reported_job(event, policy, precreated_job, request_recorded, |done| {
                    #[cfg(test)]
                    if let Some(meanwhile) = BEFORE_DELETION.take() {
                        meanwhile();
                    }
                    let prepared = engine
                        .prepare_install_deletion_by_endpoint(&id)
                        .map_err(|why| error(ErrorCode::OperationRefused, why))?;
                    // The checks above read the whole install, so its folder and access can have changed meanwhile.
                    if !snap.install.is_some_and(|(folder, identity)| prepared.is_for(&folder, &identity)) {
                        return Err(error(
                            ErrorCode::PlanStale,
                            "The server's folder changed since the preview, so nothing was deleted. Preview it again.",
                        ));
                    }
                    caller.require_access(engine, &id, Access::Risky)?;
                    engine
                        .complete_install_deletion(prepared, Some(done))
                        .map_err(|why| error(ErrorCode::OperationRefused, why))?;
                    Ok(removed)
                })
            } else {
                self.run_job(event, policy, precreated_job, request_recorded, || {
                    engine
                        .remove_profile_by_endpoint(&id)
                        .map_err(|why| error(ErrorCode::OperationRefused, why))?;
                    Ok(removed)
                })
            };
            started.map_err(ApiFailure::from)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{history_scalars, served_ini};
    use std::{
        fs,
        path::{Path, PathBuf},
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
        time::{Duration, Instant},
    };

    use serde_json::{json, Value};

    use crate::{
        config::{Config, Server},
        engine::{lock, Engine, State},
        host::{
            api::{HostApi, Reply, PROBE},
            TestClock, TestRandom,
        },
        paths::own_dir,
    };

    const AUTH: &str = "Bearer synthetic-test-one";
    const OTHER: &str = "Bearer synthetic-test-two";
    const HOST_ID: &str = "fixture-host";
    const BASE: &str = "/api/host/1";
    const GAME: &str = "[ServerSettings]\nRate=1\n[Other]\nSpeed=2\n";

    fn installed(root: &Path, name: &str, endpoint: &str) -> Server {
        let server = Server {
            name: name.into(),
            endpoint: endpoint.into(),
            folder: root.join(endpoint).to_string_lossy().into_owned(),
            ..Server::default()
        };
        fs::create_dir_all(server.ini_dir()).unwrap();
        fs::write(
            server.ini_dir().join("Game.ini"),
            "[/Script/ShooterGame.ShooterGameMode]\nRate=1\nSpeed=2\n",
        )
        .unwrap();
        fs::write(server.ini_dir().join("GameUserSettings.ini"), GAME).unwrap();
        server
    }

    fn with_fixture(tag: &str, test: impl FnOnce(&HostApi<'_>, &Arc<Engine>, &TestClock, &Path)) {
        let root = own_dir(tag);
        let state_dir = root.join("state");
        fs::create_dir_all(&state_dir).unwrap();
        let clock = Arc::new(TestClock::new(1_700_000_000_000));
        let random = TestRandom::new(41);
        let api = HostApi::open_with_key(&state_dir, HOST_ID.into(), b"files-fixture", &clock, &random, 8).unwrap();
        let engine = Engine::new(
            Config {
                servers: vec![installed(&root, "Island", "alpha"), installed(&root, "Center", "beta")],
                ..Config::default()
            },
            false,
        );
        engine.use_test_settings_target(&root.join("app").join("config.json"));
        test(&api, &engine, &clock, &root);
    }

    fn request(api: &HostApi<'_>, engine: &Arc<Engine>, path: &str, body: Value, auth: &str) -> Reply {
        if body.is_null() {
            api.dispatch(engine, "GET", &format!("{BASE}{path}"), "", auth, None)
        } else {
            api.dispatch(engine, "POST", &format!("{BASE}{path}"), &body.to_string(), auth, None)
        }
    }

    fn call(api: &HostApi<'_>, engine: &Arc<Engine>, path: &str, body: Value) -> Reply {
        request(api, engine, path, body, AUTH)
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

    fn ini_path(engine: &Engine, index: usize, file: &str) -> PathBuf {
        engine.config().servers[index].ini_dir().join(file)
    }

    #[test]
    fn shared_standard_requires_current_scope_and_reproduces_values_on_host() {
        with_fixture("shared-standard", |api, engine, _, _| {
            let base = engine.config().servers[0].folder.clone();
            for (index, s) in engine.config().servers.iter_mut().enumerate() {
                s.cluster_id = if index == 0 { "alpha" } else { "Alpha" }.into();
                s.cluster_dir = base.clone();
            }
            for (index, rate) in [3, 2].into_iter().enumerate() {
                fs::write(
                    ini_path(engine, index, "GameUserSettings.ini"),
                    format!("[ServerSettings]\nXPMultiplier={rate}\nServerPassword=pw\n"),
                )
                .unwrap();
            }
            let path = "/profiles/alpha/standard";
            let read = || expect(call(api, engine, path, Value::Null), "200 OK");
            let publish = |revision: &Value, key: &str, value: &str| {
                call(
                    api,
                    engine,
                    path,
                    json!({
                        "hostId":HOST_ID,"requestId":crate::config::new_id(),"action":"publish","baseRevision":revision,
                        "standard":{"fields":[[{"file":1,"section":"serversettings","name":key},value]],"mods":null}
                    }),
                )
            };
            let first = read();
            assert!(first["standard"].is_null());
            assert_eq!(first["version"], 0);
            expect(publish(&first["revision"], "serverpassword", "pw"), "409 Conflict");
            expect(publish(&first["revision"], "xpmultiplier", "3"), "202 Accepted");
            expect(publish(&first["revision"], "xpmultiplier", "3"), "409 Conflict");
            let next = read();
            assert_eq!(next["standard"]["fields"][0][1], "3");
            let accept = |revision: &Value| {
                call(
                    api,
                    engine,
                    path,
                    json!({
                        "hostId":HOST_ID,"requestId":crate::config::new_id(),"action":"acceptSetting","baseRevision":revision,
                        "exception":{"reference":"alpha","target":"beta","key":{"file":1,"section":"serversettings","name":"xpmultiplier"},"values":[["3"],["2"]]}
                    }),
                )
            };
            expect(accept(&next["revision"]), "202 Accepted");
            let accepted = read();
            assert_eq!(accepted["settingExceptions"].as_array().unwrap().len(), 1);
            fs::write(ini_path(engine, 1, "GameUserSettings.ini"), "[ServerSettings]\nXPMultiplier=4\n").unwrap();
            expect(accept(&accepted["revision"]), "409 Conflict");
            assert_eq!(accepted["members"], json!(["alpha", "beta"]));
            let forget = |revision: &Value| {
                call(
                    api,
                    engine,
                    "/profiles/beta/standard",
                    json!({
                        "hostId":HOST_ID,"requestId":crate::config::new_id(),"action":"forgetSetting","baseRevision":revision,
                        "exception":accepted["settingExceptions"][0]
                    }),
                )
            };
            expect(forget(&accepted["revision"]), "202 Accepted");
            let cleared = read();
            assert_eq!(cleared["settingExceptions"], json!([]));
            expect(forget(&cleared["revision"]), "409 Conflict");
            let other_folder = engine.config().servers[1].folder.clone();
            engine.config().servers[1].cluster_dir = other_folder;
            let changed = read();
            assert_eq!(changed["members"], json!(["alpha"]));
            assert_ne!(changed["revision"], cleared["revision"]);
            assert_ne!(changed["revision"], accepted["revision"]);
            assert!(changed["standard"].is_null());
            assert_eq!(changed["settingExceptions"], json!([]));
            expect(publish(&accepted["revision"], "xpmultiplier", "3"), "409 Conflict");
        });
    }

    fn revision(api: &HostApi<'_>, engine: &Arc<Engine>, id: &str, file: &str) -> String {
        let body = expect(call(api, engine, &format!("/profiles/{id}/ini?file={file}"), Value::Null), "200 OK");
        body["file"]["revision"].as_str().unwrap().to_owned()
    }

    /// Every file under `dir`, for proving a refused edit's text was never stored.
    fn all_bytes(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut found = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(at) = stack.pop() {
            for entry in fs::read_dir(&at).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if let Ok(bytes) = fs::read(&path) {
                    found.push((path, bytes));
                }
            }
        }
        found
    }

    fn holds(bytes: &[u8], needle: &str) -> bool {
        bytes.windows(needle.len()).any(|window| window == needle.as_bytes())
    }

    #[test]
    fn host_files_capabilities_advertise_every_file_and_transfer_operation() {
        with_fixture("files-caps", |api, engine, _, _| {
            let caps = expect(api.dispatch(engine, "GET", PROBE, "", AUTH, None), "200 OK");
            for op in [
                "iniRead",
                "iniEdit",
                "profileFolder",
                "profileCopy",
                "settingsCopy",
                "profileMove",
                "profileRemove",
                "transfers",
            ] {
                assert_eq!(caps["operations"][op], 1, "missing capability {op}: {caps}");
            }
        });
    }

    #[test]
    fn host_files_path_arguments_refuse_parent_segments_and_nul_at_entry() {
        with_fixture("files-entry-paths", |api, engine, _, root| {
            let before = engine.config().servers.clone();
            let good = root.join("elsewhere").to_string_lossy().into_owned();
            let bad_paths = [
                format!("{good}/../escape"),
                format!("{good}\\..\\escape"),
                format!("{good}/a\u{0}b"),
                "..".to_string(),
            ];
            for bad in &bad_paths {
                let cases = [
                    (
                        "/profiles/alpha/folder",
                        json!({"hostId": HOST_ID, "requestId": "f", "folder": bad}),
                        "folder",
                    ),
                    (
                        "/profiles/alpha/copy",
                        json!({"hostId": HOST_ID, "requestId": "c", "name": "Copy", "folder": bad}),
                        "folder",
                    ),
                    ("/profiles/alpha/move/preview", json!({"hostId": HOST_ID, "folder": bad}), "folder"),
                    (
                        "/profiles/alpha/settings-copy",
                        json!({"hostId": HOST_ID, "requestId": "s", "targetProfileId": bad}),
                        "targetProfileId",
                    ),
                    (
                        "/transfers",
                        json!({"hostId": HOST_ID, "requestId": "t", "purpose": "backup_archive", "profileId": bad, "length": 1, "sha256": "0".repeat(64)}),
                        "profileId",
                    ),
                ];
                for (path, body, field) in cases {
                    let err = expect_error(call(api, engine, path, body), "400 Bad Request", "invalid_request");
                    assert_eq!(err["fields"], json!([field]), "{path} {bad:?}: {err}");
                }
            }
            for bad in ["../Game.ini", "..\\Game.ini", "Game.ini\u{0}"] {
                let body = json!({"hostId": HOST_ID, "requestId": "i", "file": bad, "baseRevision": "0".repeat(64), "content": "[S]\n"});
                let err = expect_error(call(api, engine, "/profiles/alpha/ini", body), "400 Bad Request", "invalid_request");
                assert_eq!(err["fields"], json!(["file"]), "{bad:?}: {err}");
            }
            let after = engine.config().servers.clone();
            assert_eq!(after.len(), before.len());
            assert!(after.iter().zip(&before).all(|(a, b)| a.folder == b.folder && a.name == b.name));
            assert!(!root.join("escape").exists() && !root.join("elsewhere").exists());
        });
    }

    #[test]
    fn protected_occurrences_follow_the_setting_not_unrelated_lines() {
        use crate::settings_file;
        let old = "[ServerSettings]\nServerPassword=hidden\nRate=1\n";
        let next = settings_file::keep_passwords("[ServerSettings]\n; note\nRate=2\nServerPassword=\n", old).unwrap();
        assert!(settings_file::same_protected(old, &next));
        for altered in [
            "[Other]\nServerPassword=hidden",
            "[ServerSettings]\nServerPassword=other",
            "[ServerSettings]\nRate=2",
        ] {
            assert!(!settings_file::same_protected(old, altered));
        }
    }

    #[test]
    fn ini_history_returns_only_known_numeric_or_boolean_settings() {
        let text = "[ServerSettings]\n; secret\nServerAdminPassword=123456\nXPMultiplier=2\nXPMultiplier=3\nXPMultiplier=4 ; private\nXPMultiplier=NaN\nUnknown=7\n[Private]\nXPMultiplier=23\n";
        let (preview, clipped) = history_scalars("GameUserSettings.ini", text);
        assert_eq!(preview, "[ServerSettings]\nXPMultiplier=2\nXPMultiplier=3\n");
        assert!(!clipped);
        assert!(history_scalars("Game.ini", text).0.is_empty());
        with_fixture("files-ini-history", |api, engine, _, _| {
            let body = expect(call(api, engine, "/profiles/alpha/ini?history=gus", Value::Null), "200 OK");
            assert!(body["revisions"].is_array());
            assert_eq!(body["name"], "GameUserSettings.ini");
            assert!(body.get("file").is_none());
        });
    }

    #[test]
    fn comparison_pin_rejects_the_same_file_on_a_different_installation() {
        with_fixture("ini-install-pin", |api, engine, _, _| {
            let body = expect(call(api, engine, "/profiles/alpha/ini?file=game", Value::Null), "200 OK");
            let pin = body["installationRevision"].as_str().unwrap();
            assert!(super::is_sha256_hex(pin));
            let edit = |id: &str, token: &str| {
                call(
                    api,
                    engine,
                    "/profiles/alpha/ini",
                    json!({
                        "hostId":HOST_ID,"requestId":id,"file":"game","baseRevision":body["file"]["revision"],
                        "installationRevision":token,"content":"[Foo]\n"
                    }),
                )
            };
            assert_eq!(edit("stale-install", &"0".repeat(64)).0, "409 Conflict");
            let fresh = edit("same-install", pin);
            assert!(fresh.0.starts_with('2'), "{fresh:?}");
        });
    }

    #[test]
    fn host_files_ini_read_reports_revisions_and_hides_passwords() {
        with_fixture("files-ini-read", |api, engine, _, _| {
            fs::write(
                ini_path(engine, 0, "GameUserSettings.ini"),
                "[ServerSettings]\nServerAdminPassword=TopSecret1\nRate=1\n",
            )
            .unwrap();
            let body = expect(call(api, engine, "/profiles/alpha/ini", Value::Null), "200 OK");
            let gus = &body["files"]["GameUserSettings.ini"];
            let bytes = fs::read(ini_path(engine, 0, "GameUserSettings.ini")).unwrap();
            assert_ne!(gus["revision"], crate::host::sha256_hex(&bytes));
            assert_eq!(gus["sizeBytes"], gus["content"].as_str().unwrap().len());
            assert!(!body.to_string().contains("TopSecret1"), "{body}");
            fs::write(
                ini_path(engine, 0, "GameUserSettings.ini"),
                "[ServerSettings]\nServerAdminPassword=LongerAndDifferent\nRate=1\n",
            )
            .unwrap();
            let changed = expect(call(api, engine, "/profiles/alpha/ini?file=gus", Value::Null), "200 OK");
            assert_eq!(changed["file"]["content"], gus["content"]);
            assert_eq!(changed["file"]["sizeBytes"], gus["sizeBytes"]);
            assert_ne!(changed["file"]["revision"], gus["revision"]);
            assert!(body["files"]["Game.ini"]["exists"].as_bool().unwrap());
            let one = expect(call(api, engine, "/profiles/alpha/ini?file=game", Value::Null), "200 OK");
            assert_eq!(one["file"]["name"], "Game.ini");
            expect_error(
                call(api, engine, "/profiles/alpha/ini?file=../x", Value::Null),
                "400 Bad Request",
                "invalid_request",
            );
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn configure_without_credentials_can_round_trip_but_not_edit_hidden_ini_values() {
        use crate::host::api::{operators, Authentication};
        with_fixture("files-ini-private", |api, engine, _, root| {
            let dir = root.join("keys");
            fs::create_dir_all(&dir).unwrap();
            let now = chrono::Utc::now();
            let (_, token) = operators::mint(&dir, "k-config".into(), vec![operators::Set::Configure], 1, "c".into(), now).unwrap();
            let key = operators::authenticate(&dir, Some(&format!("Bearer {token}")), now).unwrap();
            let path = ini_path(engine, 0, "GameUserSettings.ini");
            let original = "[ServerSettings]\nServerAdminPassword=PrivateValue\nRate=1\n";
            fs::write(&path, original).unwrap();
            let base = revision(api, engine, "alpha", "gus");
            expect_error(
                api.dispatch_authenticated(
                    engine,
                    "POST",
                    "/api/host/1/profiles/alpha/settings-copy",
                    &json!({"hostId": HOST_ID, "requestId": "copy-private", "targetProfileId": "beta"}).to_string(),
                    Authentication::Operator(&key),
                    None,
                ),
                "403 Forbidden",
                "permission_required",
            );
            let save = |id: &str, content: &str| {
                api.dispatch_authenticated(
                    engine,
                    "POST",
                    "/api/host/1/profiles/alpha/ini",
                    &json!({"hostId":HOST_ID,"requestId":id,"file":"gus","baseRevision":base,"content":content}).to_string(),
                    Authentication::Operator(&key),
                    None,
                )
            };
            for (id, text) in [
                ("replace", "[ServerSettings]\nServerAdminPassword=Other\n"),
                ("guess", original),
                ("delete", "[ServerSettings]\nRate=2\n"),
                ("insert", "[ServerSettings]\nServerAdminPassword=\nServerPassword=Other\n"),
            ] {
                expect_error(save(id, text), "403 Forbidden", "permission_required");
                assert_eq!(fs::read_to_string(&path).unwrap(), original);
            }
            let saved = expect(save("keep", "[ServerSettings]\nServerAdminPassword=\nRate=2\n"), "202 Accepted");
            assert!(!saved.to_string().contains("PrivateValue"));
            assert_eq!(fs::read_to_string(&path).unwrap(), original.replace("Rate=1", "Rate=2"));
            assert_eq!(saved["revision"], revision(api, engine, "alpha", "gus"));
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn host_files_ini_read_refuses_linked_or_oversized_files() {
        with_fixture("files-ini-linked", |_, engine, _, root| {
            let server = engine.server(0).unwrap();
            let file = "GameUserSettings.ini";
            let path = server.ini_dir().join(file);
            let other = root.join("other.ini");
            fs::rename(&path, &other).unwrap();
            std::os::unix::fs::symlink(&other, &path).unwrap();
            assert!(super::read_ini_raw(&server, file).is_err());
            fs::remove_file(&path).unwrap();
            fs::hard_link(&other, &path).unwrap();
            assert!(super::read_ini_raw(&server, file).is_err());
            fs::remove_file(&path).unwrap();
            fs::File::create(&path)
                .unwrap()
                .set_len(crate::settings_file::MAX_INI_BYTES + 1)
                .unwrap();
            assert!(super::read_ini_raw(&server, file).is_err());
        });
    }

    #[test]
    fn host_files_ini_conflict_returns_current_values_and_keeps_no_refused_text() {
        with_fixture("files-ini-conflict", |api, engine, _, root| {
            let path = ini_path(engine, 0, "GameUserSettings.ini");
            let base = revision(api, engine, "alpha", "gus");
            // Another program saves the file after this client read it.
            fs::write(&path, "[ServerSettings]\nRate=7\n[Other]\nSpeed=2\n").unwrap();
            let marker = "RefusedClientText4242";
            let refused = expect_error(
                call(
                    api,
                    engine,
                    "/profiles/alpha/ini",
                    json!({
                        "hostId": HOST_ID,
                        "requestId": "whole-conflict",
                        "file": "gus",
                        "baseRevision": base,
                        "content": format!("[ServerSettings]\nRate=3\n{marker}=1\n"),
                    }),
                ),
                "409 Conflict",
                "revision_conflict",
            );
            let entry = &refused["iniFiles"][0];
            assert_eq!(entry["file"]["name"], "GameUserSettings.ini");
            assert_eq!(entry["baseRevision"], base);
            assert_eq!(entry["currentRevision"], crate::host::sha256_hex(&fs::read(&path).unwrap()));
            assert!(entry["content"].as_str().unwrap().contains("Rate=7"), "{refused}");
            assert!(!refused.to_string().contains(marker));
            assert_eq!(fs::read_to_string(&path).unwrap(), "[ServerSettings]\nRate=7\n[Other]\nSpeed=2\n");
            // Once its client is gone nothing on the host holds the refused text: not the request record, the
            // audit log, the settings backups nor the settings folder.
            for (file, bytes) in all_bytes(root) {
                assert!(!holds(&bytes, marker), "refused text kept in {}", file.display());
            }
            // The same request replays its refusal from the record.
            let replay = call(
                api,
                engine,
                "/profiles/alpha/ini",
                json!({
                    "hostId": HOST_ID,
                    "requestId": "whole-conflict",
                    "file": "gus",
                    "baseRevision": base,
                    "content": format!("[ServerSettings]\nRate=3\n{marker}=1\n"),
                }),
            );
            assert_eq!(expect(replay, "409 Conflict"), refused);
        });
    }

    #[test]
    fn host_files_ini_key_edits_apply_over_other_changes_and_refuse_a_changed_key() {
        with_fixture("files-ini-keys", |api, engine, _, _| {
            let path = ini_path(engine, 0, "GameUserSettings.ini");
            let base = revision(api, engine, "alpha", "gus");
            fs::write(&path, "[ServerSettings]\nRate=5\n[Other]\nSpeed=2\n").unwrap();
            let applied = expect(
                call(
                    api,
                    engine,
                    "/profiles/alpha/ini",
                    json!({
                        "hostId": HOST_ID,
                        "requestId": "keys-other",
                        "file": "gus",
                        "baseRevision": base,
                        "edits": [{"section": "Other", "key": "Speed", "value": "9", "base": "2"}],
                    }),
                ),
                "202 Accepted",
            );
            let text = fs::read_to_string(&path).unwrap();
            assert!(text.contains("Rate=5") && text.contains("Speed=9"), "{text}");
            assert_eq!(applied["revision"], crate::host::sha256_hex(text.as_bytes()));
            assert!(applied["jobId"].is_string());

            let refused = expect_error(
                call(
                    api,
                    engine,
                    "/profiles/alpha/ini",
                    json!({
                        "hostId": HOST_ID,
                        "requestId": "keys-same",
                        "file": "gus",
                        "baseRevision": base,
                        "edits": [{"section": "ServerSettings", "key": "Rate", "value": "3", "base": "1"}],
                    }),
                ),
                "409 Conflict",
                "revision_conflict",
            );
            let conflict = &refused["iniFiles"][0]["conflicts"][0];
            assert_eq!(conflict["key"], "Rate");
            assert_eq!(conflict["current"], "5");
            assert!(conflict["lastChange"]["operator"].is_string(), "{refused}");
            assert_eq!(fs::read_to_string(&path).unwrap(), text);

            // A key that holds a password is never edited through the API.
            expect_error(
                call(
                    api,
                    engine,
                    "/profiles/alpha/ini",
                    json!({
                        "hostId": HOST_ID,
                        "requestId": "keys-secret",
                        "file": "gus",
                        "baseRevision": applied["revision"],
                        "edits": [{"section": "ServerSettings", "key": "ServerAdminPassword", "value": "x"}],
                    }),
                ),
                "400 Bad Request",
                "invalid_request",
            );
        });
    }

    #[test]
    fn host_files_two_clients_edit_different_keys_while_the_roster_writes_history() {
        with_fixture("files-ini-concurrent", |api, engine, _, _| {
            let path = ini_path(engine, 0, "GameUserSettings.ini");
            let base = revision(api, engine, "alpha", "gus");
            let stop = AtomicBool::new(false);
            let (a, b, written) = std::thread::scope(|scope| {
                let roster = scope.spawn(|| {
                    let mut tick = 0u32;
                    while !stop.load(Ordering::Relaxed) || tick < 20 {
                        engine.config().servers[0].remember_player(&format!("Player{tick}"), &format!("eos-{tick}"), true);
                        tick += 1;
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                    tick as usize
                });
                let edit = |id: &'static str, section: &'static str, key: &'static str, old: &'static str, value: &'static str, auth| {
                    let base = base.clone();
                    scope.spawn(move || {
                        request(
                            api,
                            engine,
                            "/profiles/alpha/ini",
                            json!({
                                "hostId": HOST_ID,
                                "requestId": id,
                                "file": "gus",
                                "baseRevision": base,
                                "edits": [{"section": section, "key": key, "value": value, "base": old}],
                            }),
                            auth,
                        )
                    })
                };
                let a = edit("concurrent-a", "ServerSettings", "Rate", "1", "4", AUTH);
                let b = edit("concurrent-b", "Other", "Speed", "2", "8", OTHER);
                let (a, b) = (a.join().unwrap(), b.join().unwrap());
                stop.store(true, Ordering::Relaxed);
                (a, b, roster.join().unwrap())
            });
            expect(a, "202 Accepted");
            expect(b, "202 Accepted");
            let text = fs::read_to_string(&path).unwrap();
            assert!(text.contains("Rate=4") && text.contains("Speed=8"), "{text}");
            assert_eq!(engine.config().servers[0].history.len(), written.min(1000));
        });
    }

    #[test]
    fn host_files_ini_edit_reply_lost_after_commit_replays_one_effect_and_reconnects_to_its_job() {
        with_fixture("files-ini-replay", |api, engine, _, _| {
            let path = ini_path(engine, 0, "GameUserSettings.ini");
            let base = revision(api, engine, "alpha", "gus");
            let body = json!({
                "hostId": HOST_ID,
                "requestId": "ini-drop",
                "file": "gus",
                "baseRevision": base,
                "edits": [{"section": "ServerSettings", "key": "Rate", "value": "6", "base": "1"}],
            });
            // The reply is lost on the way back.
            let dropped = expect(call(api, engine, "/profiles/alpha/ini", body.clone()), "202 Accepted");
            // Someone else edits the same key before the client reconnects.
            fs::write(&path, "[ServerSettings]\nRate=9\n").unwrap();
            let replayed = expect(call(api, engine, "/profiles/alpha/ini", body.clone()), "202 Accepted");
            assert_eq!(replayed, dropped);
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                "[ServerSettings]\nRate=9\n",
                "replay applied nothing"
            );
            let job = expect(
                call(api, engine, &format!("/jobs/{}", replayed["jobId"].as_str().unwrap()), Value::Null),
                "200 OK",
            );
            assert_eq!(job["job"]["state"], "succeeded", "{job}");
            let mut altered = body;
            altered["edits"][0]["value"] = json!("7");
            expect_error(
                call(api, engine, "/profiles/alpha/ini", altered),
                "409 Conflict",
                "request_id_reused",
            );
        });
    }

    #[test]
    fn host_files_folder_copy_and_settings_copy_change_the_host() {
        with_fixture("files-folder-copy", |api, engine, _, root| {
            fs::write(ini_path(engine, 0, "Game.ini"), "[/Script/ShooterGame.ShooterGameMode]\nRate=42\n").unwrap();
            expect(
                call(
                    api,
                    engine,
                    "/profiles/alpha/settings-copy",
                    json!({"hostId": HOST_ID, "requestId": "settings-copy", "targetProfileId": "beta"}),
                ),
                "202 Accepted",
            );
            assert!(fs::read_to_string(ini_path(engine, 1, "Game.ini")).unwrap().contains("Rate=42"));
            fs::remove_file(ini_path(engine, 0, "Game.ini")).unwrap();
            let again = expect(
                call(
                    api,
                    engine,
                    "/profiles/alpha/settings-copy",
                    json!({"hostId": HOST_ID, "requestId": "settings-copy-2", "targetProfileId": "beta"}),
                ),
                "202 Accepted",
            );
            assert_eq!(
                again["summary"],
                "Game settings copied to Center. Island has no Game.ini, so that file stayed as it was."
            );
            assert!(fs::read_to_string(ini_path(engine, 1, "Game.ini")).unwrap().contains("Rate=42"));
            let kept = engine.config().servers[1].backups_dir().join(crate::backup::SETTINGS_FOLDER);
            assert_eq!(fs::read_dir(kept).unwrap().count(), 2, "what each copy replaced");

            let copy_folder = root.join("copy-target").to_string_lossy().into_owned();
            let copied = expect(
                call(
                    api,
                    engine,
                    "/profiles/alpha/copy",
                    json!({"hostId": HOST_ID, "requestId": "copy", "name": "Island Copy", "folder": copy_folder}),
                ),
                "202 Accepted",
            );
            let id = copied["copiedProfileId"].as_str().unwrap().to_owned();
            assert!(engine.config().servers.iter().any(|s| s.endpoint == id && s.name == "Island Copy"));

            let new_folder = root.join("beta-new");
            fs::create_dir_all(&new_folder).unwrap();
            let changed = expect(
                call(
                    api,
                    engine,
                    "/profiles/beta/folder",
                    json!({"hostId": HOST_ID, "requestId": "folder", "folder": new_folder.to_string_lossy()}),
                ),
                "202 Accepted",
            );
            assert_eq!(changed["folder"], new_folder.to_string_lossy().as_ref());
            assert_eq!(engine.config().servers[1].folder, new_folder.to_string_lossy());
        });
    }

    fn preview(api: &HostApi<'_>, engine: &Arc<Engine>, route: &str, body: Value, auth: &str) -> Value {
        expect(
            request(api, engine, &format!("/profiles/alpha/{route}/preview"), body, auth),
            "200 OK",
        )["plan"]
            .clone()
    }

    fn execute(api: &HostApi<'_>, engine: &Arc<Engine>, route: &str, plan: &Value, request_id: &str, auth: &str) -> Reply {
        request(
            api,
            engine,
            &format!("/profiles/alpha/{route}/execute"),
            json!({"hostId": HOST_ID, "requestId": request_id, "planId": plan["id"]}),
            auth,
        )
    }

    #[test]
    fn host_files_move_is_bound_single_use_expiring_and_refused_when_stale() {
        with_fixture("files-move", |api, engine, clock, root| {
            let source = PathBuf::from(&engine.config().servers[0].folder);
            fs::create_dir_all(source.join("ShooterGame")).unwrap();
            let target = root.join("alpha-moved");
            let body = json!({"hostId": HOST_ID, "folder": target.to_string_lossy()});

            let plan = preview(api, engine, "move", body.clone(), AUTH);
            assert_eq!(plan["operation"], "profile_move");
            assert_eq!(plan["targets"]["targetFolder"], target.to_string_lossy().as_ref());
            expect_error(
                execute(api, engine, "move", &plan, "move-other", OTHER),
                "403 Forbidden",
                "plan_not_yours",
            );

            let plan = preview(api, engine, "move", body.clone(), AUTH);
            clock.advance(10 * 60 * 1000 + 1);
            expect_error(execute(api, engine, "move", &plan, "move-late", AUTH), "410 Gone", "plan_expired");

            let plan = preview(api, engine, "move", body.clone(), AUTH);
            fs::create_dir_all(&target).unwrap();
            expect_error(
                execute(api, engine, "move", &plan, "move-stale", AUTH),
                "409 Conflict",
                "plan_stale",
            );
            expect_error(execute(api, engine, "move", &plan, "move-again", AUTH), "409 Conflict", "plan_used");
            fs::remove_dir(&target).unwrap();
            assert!(source.is_dir(), "nothing moved yet");

            let plan = preview(api, engine, "move", body, AUTH);
            let moved = expect(execute(api, engine, "move", &plan, "move-go", AUTH), "202 Accepted");
            assert_eq!(moved["result"], "moved");
            assert!(!source.exists() && target.join("ShooterGame").is_dir());
            assert_eq!(engine.config().servers[0].folder, target.to_string_lossy());
            let replayed = expect(execute(api, engine, "move", &plan, "move-go", AUTH), "202 Accepted");
            assert_eq!(replayed, moved, "a lost reply replays without a second move");
        });
    }

    #[test]
    fn host_files_remove_previews_install_deletion_then_removes_once() {
        with_fixture("files-remove", |api, engine, _, _| {
            let folder = PathBuf::from(&engine.config().servers[1].folder);
            let beta =
                |api: &HostApi<'_>, route: &str, body: Value| request(api, engine, &format!("/profiles/beta/remove/{route}"), body, AUTH);
            // Deleting the install is judged as on Windows: refused only while the two fixture
            // profiles share files, never because this is Linux.
            let apart = std::mem::replace(&mut engine.config().servers[0].folder, folder.to_string_lossy().into_owned());
            let refused = expect_error(
                beta(api, "preview", json!({"hostId": HOST_ID, "deleteFiles": true})),
                "409 Conflict",
                "operation_refused",
            );
            assert_eq!(refused["message"], "Another server uses files in that folder", "{refused}");
            engine.config().servers[0].folder = apart;
            expect(beta(api, "preview", json!({"hostId": HOST_ID, "deleteFiles": true})), "200 OK");
            let plan = expect(beta(api, "preview", json!({"hostId": HOST_ID})), "200 OK")["plan"].clone();
            assert_eq!(plan["operation"], "profile_remove");
            assert_eq!(plan["targets"]["deleteFiles"], false);
            let execute = json!({"hostId": HOST_ID, "requestId": "remove", "planId": plan["id"]});
            let removed = expect(beta(api, "execute", execute.clone()), "202 Accepted");
            assert_eq!(removed["result"], "removed");
            assert!(engine.config().servers.iter().all(|s| s.endpoint != "beta"));
            assert!(folder.is_dir(), "files are kept");
            assert_eq!(expect(beta(api, "execute", execute), "202 Accepted"), removed);
            assert_eq!(engine.config().servers.len(), 1, "the replay removed nothing more");
        });
    }

    // A Linux host refuses a web password or access key any removal at all.
    #[cfg(not(target_os = "linux"))]
    #[test]
    fn deleting_a_servers_files_needs_what_a_wipe_does_and_counts_its_backups() {
        with_fixture("files-remove-gate", |api, engine, _, root| {
            engine.config().servers.truncate(1);
            engine.live().truncate(1);
            let folder = PathBuf::from(&engine.config().servers[0].folder);
            fs::create_dir_all(folder.join("ShooterGame")).unwrap();
            let saves = folder.join("ShooterGame/Saved/SavedArks");
            // Two maps, one player's folder, and a zip elsewhere in the install that is no backup.
            for zip in [
                "Island_WP/a.zip",
                "Island_WP/PlayerProfile/1/b.zip",
                "Old_WP/c.ZIP",
                "Old_WP/world.ark",
            ] {
                fs::create_dir_all(saves.join(zip).parent().unwrap()).unwrap();
                fs::write(saves.join(zip), "x").unwrap();
            }
            fs::write(folder.join("game.zip"), "x").unwrap();
            let post = |route: &str, body: Value| {
                let path = format!("{BASE}/profiles/alpha/remove/{route}");
                let auth = crate::host::api::Authentication::Legacy(AUTH);
                api.dispatch_authenticated(engine, "POST", &path, &body.to_string(), auth, None)
            };
            let preview = |delete: bool| post("preview", json!({"hostId": HOST_ID, "deleteFiles": delete}));
            let access = |level: u8, risky: bool| {
                let mut config = engine.config();
                config.servers[0].tool_access = level;
                config.cli_allow_risky = risky;
            };
            let refused = [
                (0, true, "404 Not Found"),
                (crate::config::WATCH_ONLY, true, "403 Forbidden"),
                (crate::config::CONTROL, false, "403 Forbidden"),
            ];
            for (level, risky, status) in refused {
                access(level, risky);
                expect(preview(true), status);
                // Taking it out of the app and keeping the files stays open to a full login.
                let kept = expect(preview(false), "200 OK")["plan"].clone();
                assert!(kept["targets"].get("backupCount").is_none());
            }
            for (at, (level, risky, status)) in refused.into_iter().enumerate() {
                access(crate::config::CONTROL, true);
                let plan = expect(preview(true), "200 OK")["plan"].clone();
                assert_eq!(plan["targets"]["backupCount"], 3, "{plan}");
                let warnings = plan["warnings"].to_string();
                assert!(
                    warnings.contains("3 backups are inside this folder and will be deleted too"),
                    "{warnings}"
                );
                let size = crate::process::format_bytes(plan["targets"]["sizeBytes"].as_u64().unwrap());
                assert!(warnings.contains(&format!("({size}) is deleted for good")), "{warnings}");
                access(level, risky);
                let body = json!({"hostId": HOST_ID, "requestId": format!("late-{at}"), "planId": plan["id"]});
                expect(post("execute", body), status_after_preview(status));
                assert!(folder.is_dir() && engine.config().servers.len() == 1);
            }
            access(crate::config::CONTROL, true);
            let plan = expect(preview(true), "200 OK")["plan"].clone();
            fs::write(saves.join("Island_WP/new.zip"), "x").unwrap();
            let body = json!({"hostId": HOST_ID, "requestId": "one-more", "planId": plan["id"]});
            expect_error(post("execute", body), "409 Conflict", "plan_stale");
            // A folder outside the install is not deleted with it, so its backups are not counted.
            let outside = root.join("elsewhere");
            fs::create_dir_all(outside.join("Island_WP")).unwrap();
            fs::write(outside.join("Island_WP/d.zip"), "x").unwrap();
            engine.config().servers[0].backup_dir = outside.to_string_lossy().into_owned();
            assert_eq!(super::backups_inside(&engine.server(0).unwrap()).unwrap(), 4);
            let plan = expect(preview(true), "200 OK")["plan"].clone();
            assert_eq!(plan["targets"]["backupCount"], 4);
            let body = json!({"hostId": HOST_ID, "requestId": "all-of-it", "planId": plan["id"]});
            expect(post("execute", body), "202 Accepted");
            let began = Instant::now();
            while folder.exists() && began.elapsed() < Duration::from_secs(20) {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(!folder.exists() && engine.config().servers.is_empty());
            assert!(outside.join("Island_WP/d.zip").is_file());
        });
    }

    /// The fixture with one server a dashboard login may delete, and a preview of deleting it with its files.
    #[cfg(not(target_os = "linux"))]
    fn with_deletion(tag: &str, test: impl FnOnce(&HostApi<'_>, &Arc<Engine>, &Path, Value, &dyn Fn(Value) -> Reply)) {
        with_fixture(tag, |api, engine, _, root| {
            engine.config().servers.truncate(1);
            engine.live().truncate(1);
            {
                let mut config = engine.config();
                config.servers[0].tool_access = crate::config::CONTROL;
                config.cli_allow_risky = true;
            }
            let post = |route: &str, body: Value| {
                let path = format!("{BASE}/profiles/alpha/remove/{route}");
                let auth = crate::host::api::Authentication::Legacy(AUTH);
                api.dispatch_authenticated(engine, "POST", &path, &body.to_string(), auth, None)
            };
            let plan = expect(post("preview", json!({"hostId": HOST_ID, "deleteFiles": true})), "200 OK")["plan"].clone();
            let body = json!({"hostId": HOST_ID, "requestId": "go", "planId": plan["id"]});
            test(api, engine, root, body, &|body| post("execute", body));
        });
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn the_folder_and_access_are_checked_again_right_before_deleting() {
        type Meanwhile = fn(&Engine, &Path);
        let cases: [(&str, Meanwhile, &str, &str); 3] = [
            (
                "files-remove-moved",
                |engine, root| engine.config().servers[0].folder = root.join("beta").to_string_lossy().into_owned(),
                "409 Conflict",
                "plan_stale",
            ),
            (
                "files-remove-swapped",
                |_, root| {
                    fs::rename(root.join("alpha"), root.join("away")).unwrap();
                    fs::create_dir_all(root.join("alpha/ShooterGame")).unwrap();
                },
                "409 Conflict",
                "plan_stale",
            ),
            (
                "files-remove-lowered",
                |engine, _| engine.config().cli_allow_risky = false,
                "403 Forbidden",
                "permission_required",
            ),
        ];
        for (tag, meanwhile, status, code) in cases {
            with_deletion(tag, |_, engine, root, body, execute| {
                let (there, place) = (engine.clone(), root.to_path_buf());
                super::BEFORE_DELETION.set(Some(Box::new(move || meanwhile(&there, &place))));
                expect_error(execute(body), status, code);
                assert_eq!(engine.config().servers.len(), 1, "{tag}: the server stays");
                for folder in ["alpha", "beta"] {
                    assert!(root.join(folder).join("ShooterGame").is_dir(), "{tag}: {folder}");
                }
            });
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_deletion_that_fails_ends_its_job_with_what_to_do_about_it() {
        use std::os::windows::fs::OpenOptionsExt;
        with_deletion("files-remove-held", |api, engine, root, body, execute| {
            let world = root.join("alpha/ShooterGame/world.ark");
            fs::write(&world, "world").unwrap();
            let held = fs::OpenOptions::new().read(true).share_mode(1).open(&world).unwrap();
            // Written after the preview, so the preview is asked for again.
            expect_error(execute(body), "409 Conflict", "plan_stale");
            let path = format!("{BASE}/profiles/alpha/remove");
            let post = |route: &str, body: Value| {
                let auth = crate::host::api::Authentication::Legacy(AUTH);
                api.dispatch_authenticated(engine, "POST", &format!("{path}/{route}"), &body.to_string(), auth, None)
            };
            let plan = expect(post("preview", json!({"hostId": HOST_ID, "deleteFiles": true})), "200 OK")["plan"].clone();
            let body = json!({"hostId": HOST_ID, "requestId": "again", "planId": plan["id"]});
            let accepted = expect(post("execute", body), "202 Accepted");
            assert_eq!(job_end(api, engine, &accepted), "failed");
            let job = format!("/jobs/{}", accepted["jobId"].as_str().unwrap());
            let job = expect(call(api, engine, &job, Value::Null), "200 OK")["job"].clone();
            let message = job["message"].as_str().unwrap_or_default();
            assert!(message.contains(root.join("alpha").to_str().unwrap()), "{job}");
            assert!(message.contains("close the programs using") && message.contains("by hand"), "{job}");
            drop(held);
            assert_eq!(fs::read_to_string(&world).unwrap(), "world");
        });
    }

    /// Once a plan exists, a server that has since been hidden makes it out of date rather than missing.
    #[cfg(not(target_os = "linux"))]
    fn status_after_preview(status: &'static str) -> &'static str {
        if status == "404 Not Found" {
            "409 Conflict"
        } else {
            status
        }
    }

    #[test]
    fn host_ini_refuses_explicit_private_values_even_when_unchanged() {
        with_fixture("files-private-placeholder", |api, engine, _, _| {
            let path = ini_path(engine, 0, "GameUserSettings.ini");
            let original = "[ServerSettings]\nServerPassword=fixture\nAdminListURL=https://example.invalid/key\nRate=1\n";
            fs::write(&path, original).unwrap();
            let base = revision(api, engine, "alpha", "gus");
            for (id, content) in [
                ("repeat", original.to_owned()),
                ("different", original.replace("fixture", "another")),
            ] {
                let reply = call(
                    api,
                    engine,
                    "/profiles/alpha/ini",
                    json!({
                        "hostId": HOST_ID, "requestId": id, "file": "gus", "baseRevision": base, "content": content
                    }),
                );
                assert_eq!(reply.1["error"], "operation_refused");
                assert_eq!(fs::read_to_string(&path).unwrap(), original);
            }
        });
    }

    #[test]
    fn host_edits_on_a_running_server_survive_the_games_shutdown_rewrite() {
        for saves in [1, 2] {
            with_fixture("files-running-rewrite", |api, engine, _, _| {
                let path = ini_path(engine, 0, "GameUserSettings.ini");
                engine.live()[0].state = crate::engine::State::Running;
                for (id, from, to) in [("one", "Rate=1", "Rate=3"), ("two", "Speed=2", "Speed=4")].into_iter().take(saves) {
                    let read = expect(call(api, engine, "/profiles/alpha/ini?file=gus", Value::Null), "200 OK")["file"].clone();
                    let content = read["content"].as_str().unwrap().replace(from, to);
                    let body = json!({"hostId": HOST_ID, "requestId": id, "file": "gus", "baseRevision": read["revision"],
                        "content": content, "force": true});
                    expect(call(api, engine, "/profiles/alpha/ini", body), "202 Accepted");
                }
                engine.live()[0].state = crate::engine::State::Stopped;
                // The game writes back the settings it started with.
                fs::write(&path, GAME).unwrap();
                crate::launch::apply_waiting(&engine.server(0).unwrap()).unwrap();
                let text = fs::read_to_string(&path).unwrap();
                assert!(text.contains("Rate=3"), "{saves} saves: {text}");
                assert!(saves == 1 || text.contains("Speed=4"), "{saves} saves: {text}");
            });
        }
    }

    #[test]
    fn a_connected_reset_on_a_running_server_survives_the_games_shutdown_rewrite() {
        with_fixture("files-running-reset", |api, engine, _, _| {
            let path = ini_path(engine, 0, "GameUserSettings.ini");
            engine.live()[0].state = crate::engine::State::Running;
            for (id, line, left) in [("one", "Rate=1", ""), ("two", "Speed=2", "Speed=4"), ("three", "Speed=4", "")] {
                let read = expect(call(api, engine, "/profiles/alpha/ini?file=gus", Value::Null), "200 OK")["file"].clone();
                let content = read["content"].as_str().unwrap();
                assert!(content.contains(line), "{content}");
                let content = content.replace(line, left);
                let body = json!({"hostId": HOST_ID, "requestId": id, "file": "gus", "baseRevision": read["revision"],
                    "content": content, "force": true});
                expect(call(api, engine, "/profiles/alpha/ini", body), "202 Accepted");
                // The game writes back the settings it started with.
                fs::write(&path, GAME).unwrap();
            }
            engine.live()[0].state = crate::engine::State::Stopped;
            crate::launch::apply_ini(&engine.server(0).unwrap(), 0, 27015).unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert!(!text.contains("Rate=") && !text.contains("Speed="), "{text}");
        });
    }

    #[test]
    fn guarded_host_view_refuses_a_conflict_and_reads_queued_bom_once() {
        with_fixture("files-guarded-view", |api, engine, _, _| {
            let file = "GameUserSettings.ini";
            let path = ini_path(engine, 0, file);
            let mut server = engine.server(0).unwrap();
            let mine = GAME.replace("Rate=1", "Rate=3");
            server.pending_files.push([file.into(), format!("\u{feff}{mine}")]);
            assert_eq!(served_ini(&server, file).unwrap().0, mine.as_bytes());
            server.pending_files[0][1] = mine.clone();
            let guard = crate::ini_guard::capture(&server, file, &mine, Some(GAME.as_bytes())).unwrap();
            server.ini_guards.insert(file.into(), guard);
            assert_eq!(served_ini(&server, file).unwrap().0, mine.as_bytes());
            fs::write(path, GAME.replace("Rate=1", "Rate=4")).unwrap();
            assert!(served_ini(&server, file).is_err());
            engine.config().servers[0] = server;
            let body = expect(call(api, engine, "/profiles/alpha/ini", Value::Null), "200 OK");
            assert_eq!(body["files"][file], json!({"unavailable":"waitingConflict"}));
            assert!(body["files"]["Game.ini"]["revision"].is_string());
        });
    }

    #[test]
    fn host_files_whole_ini_save_keeps_an_edit_waiting_for_the_next_start() {
        with_fixture("files-ini-waiting", |api, engine, _, _| {
            let path = ini_path(engine, 0, "GameUserSettings.ini");
            let disk = revision(api, engine, "alpha", "gus");
            assert_eq!(
                disk,
                crate::host::sha256_hex(&fs::read(&path).unwrap()),
                "nothing waits: the disk bytes"
            );
            // An edit queued for the next start, as one made while the server ran.
            engine.config().servers[0].pending_ini.push([
                "GameUserSettings.ini".into(),
                "ServerSettings".into(),
                "Rate".into(),
                "5".into(),
            ]);
            let read = expect(call(api, engine, "/profiles/alpha/ini?file=gus", Value::Null), "200 OK")["file"].clone();
            assert_eq!(read["waitingForNextStart"], true);
            let served = read["content"].as_str().unwrap().to_owned();
            assert!(served.contains("Rate=5"), "the read serves the waiting text: {served}");
            let served_revision = read["revision"].as_str().unwrap().to_owned();
            assert_ne!(
                served_revision,
                crate::host::sha256_hex(served.as_bytes()),
                "a waiting revision also authenticates the underlying disk and queue"
            );
            assert_ne!(served_revision, disk);

            // A whole file changed from the disk text read before the edit was queued would drop it, so it is refused.
            let save = |request_id: &str, base: &str, content: &str| {
                call(
                    api,
                    engine,
                    "/profiles/alpha/ini",
                    json!({"hostId": HOST_ID, "requestId": request_id, "file": "gus", "baseRevision": base, "content": content}),
                )
            };
            let refused = expect_error(
                save("whole-from-disk", &disk, &GAME.replace("Speed=2", "Speed=3")),
                "409 Conflict",
                "revision_conflict",
            );
            assert_eq!(refused["iniFiles"][0]["currentRevision"], served_revision.as_str());
            assert_eq!(fs::read_to_string(&path).unwrap(), GAME, "nothing was written");

            // Changed from what the read served, it saves, and the queued value is kept.
            fs::write(&path, GAME.replace("Rate=1", "Rate=77")).unwrap();
            assert_ne!(revision(api, engine, "alpha", "gus"), served_revision);
            expect_error(
                save("stale-underlay", &served_revision, &served),
                "409 Conflict",
                "revision_conflict",
            );
            fs::write(&path, GAME).unwrap();
            let saved = expect(
                save("whole-from-read", &served_revision, &served.replace("Speed=2", "Speed=3")),
                "202 Accepted",
            );
            let written = fs::read_to_string(&path).unwrap();
            assert!(written.contains("Rate=5") && written.contains("Speed=3"), "{written}");
            assert_eq!(saved["revision"], revision(api, engine, "alpha", "gus").as_str());
        });
    }

    fn job_state(api: &HostApi<'_>, engine: &Arc<Engine>, reply: &Value) -> String {
        let id = reply["jobId"].as_str().expect("the reply names its job");
        expect(call(api, engine, &format!("/jobs/{id}"), Value::Null), "200 OK")["job"]["state"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// The state a background job ends in.
    fn job_end(api: &HostApi<'_>, engine: &Arc<Engine>, reply: &Value) -> String {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let state = job_state(api, engine, reply);
            if state != "running" {
                return state;
            }
            assert!(Instant::now() < deadline, "the background job never ended");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_until_stopped(engine: &Engine, index: usize) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while engine.state_of(index) != Some(State::Stopped) {
            assert!(Instant::now() < deadline, "the server was never given back");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn host_files_copy_with_files_ends_its_job_with_the_copys_outcome() {
        with_fixture("files-copy-job", |api, engine, _, root| {
            let copy = |request_id: &str, name: &str, folder: &Path| {
                expect(
                    call(
                        api,
                        engine,
                        "/profiles/alpha/copy",
                        json!({"hostId": HOST_ID, "requestId": request_id, "name": name, "folder": folder.to_string_lossy(), "withFiles": true}),
                    ),
                    "202 Accepted",
                )
            };
            // The copy is added and saved only once its files are across; until then its job runs.
            let target = root.join("alpha-copy");
            let held = lock(&engine.save_lock);
            let started = copy("copy-files", "Island Copy", &target);
            assert_eq!(started["mode"], "background");
            assert_eq!(job_state(api, engine, &started), "running", "the job waits for the copy");
            drop(held);
            assert_eq!(job_end(api, engine, &started), "succeeded");
            assert!(engine
                .config()
                .servers
                .iter()
                .any(|s| s.name == "Island Copy" && s.folder == target.to_string_lossy()));
            assert!(target.join("ShooterGame").is_dir());
            wait_until_stopped(engine, 0);

            // A copy that fails in the background ends its job failed.
            engine.fail_saves.store(true, Ordering::SeqCst);
            let failed = copy("copy-files-fails", "Island Again", &root.join("alpha-again"));
            assert_eq!(job_end(api, engine, &failed), "failed");
            engine.fail_saves.store(false, Ordering::SeqCst);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn host_files_move_across_filesystems_ends_its_job_with_the_moves_outcome() {
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        with_fixture("files-move-job", |api, engine, _, _| {
            let shm = PathBuf::from("/dev/shm").join(format!("arkhub-files-move-{}", crate::config::new_id()));
            if fs::create_dir_all(&shm).is_err() {
                eprintln!("skipped: /dev/shm is not writable");
                return;
            }
            let _cleanup = Cleanup(shm.clone());
            let source = PathBuf::from(&engine.config().servers[0].folder);
            fs::create_dir_all(source.join("ShooterGame")).unwrap();
            let move_to = |request_id: &str, target: &Path| {
                let body = json!({"hostId": HOST_ID, "folder": target.to_string_lossy()});
                let plan = preview(api, engine, "move", body, AUTH);
                let other_volume = plan["targets"]["otherVolume"] == true;
                (
                    other_volume,
                    expect(execute(api, engine, "move", &plan, request_id, AUTH), "202 Accepted"),
                )
            };

            // The new folder can't be saved, so the server keeps its folder and the job fails.
            engine.fail_saves.store(true, Ordering::SeqCst);
            let (other_volume, failed) = move_to("move-fails", &shm.join("first"));
            if !other_volume {
                engine.fail_saves.store(false, Ordering::SeqCst);
                eprintln!("skipped: /dev/shm is on the same filesystem");
                return;
            }
            assert_eq!(failed["result"], "moving");
            assert_eq!(job_end(api, engine, &failed), "failed");
            assert_eq!(engine.config().servers[0].folder, source.to_string_lossy());
            engine.fail_saves.store(false, Ordering::SeqCst);
            wait_until_stopped(engine, 0);

            // A move that works runs until the saved settings name the new folder.
            let target = shm.join("second");
            let held = lock(&engine.save_lock);
            let (_, moved) = move_to("move-works", &target);
            assert_eq!(job_state(api, engine, &moved), "running", "the job waits for the move");
            drop(held);
            assert_eq!(job_end(api, engine, &moved), "succeeded");
            assert_eq!(engine.config().servers[0].folder, target.to_string_lossy());
            assert!(target.join("ShooterGame").is_dir());
        });
    }
}
