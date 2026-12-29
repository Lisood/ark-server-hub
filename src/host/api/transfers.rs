//! Host API resumable file transfers (`/api/host/1/transfers*`).

use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use chrono::TimeZone;
use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{config::Server, engine::Engine, ini, settings_file};

use super::{
    super::{audit::MutationPolicy, error::ErrorCode, hex, new_id},
    error,
    files::{is_sha256_hex, optional_bool, ParsedIniBody},
    invalid_field, lock, profiles, validate_host_path_arg, ApiFailure, Caller, HostApi, Input, Result, OK,
};

#[cfg(target_os = "linux")]
use super::operators;

const INTENT_KIND: &str = "transfer";
const STAGING_DIR_NAME: &str = ".arkhub-transfers";
const TRANSFER_IDLE_TIMEOUT_MS: i64 = 15 * 60 * 1_000;
const MAX_OPEN_PER_CALLER: usize = 4;
const MAX_OPEN_TOTAL: usize = 16;
const MAX_STAGED_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
const MAX_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_CHUNK_BYTES: usize = 40 * 1024;

const MAX_ZIP_ENTRIES: usize = 10_000;
const MAX_ZIP_ENTRY_NAME_BYTES: usize = 255;
const MAX_ZIP_SINGLE_ENTRY_BYTES: u64 = 128 * 1024 * 1024;
const MAX_ZIP_EXPANDED_BYTES: u64 = 256 * 1024 * 1024;
const MAX_ZIP_RATIO: u64 = 100;
const ZIP_RATIO_MIN_BYTES: u64 = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum TransferPurpose {
    IniGame,
    IniGus,
    BackupArchive,
}

impl TransferPurpose {
    fn parse(raw: &str) -> Result<Self> {
        match raw {
            "ini_game" => Ok(Self::IniGame),
            "ini_gus" => Ok(Self::IniGus),
            "backup_archive" => Ok(Self::BackupArchive),
            _ => Err(invalid_field(
                "purpose",
                "Purpose must be one of ini_game, ini_gus or backup_archive",
            )),
        }
    }

    fn max_bytes(self) -> u64 {
        match self {
            Self::IniGame | Self::IniGus => settings_file::MAX_INI_BYTES,
            Self::BackupArchive => MAX_ARCHIVE_BYTES,
        }
    }

    fn is_ini(self) -> bool {
        matches!(self, Self::IniGame | Self::IniGus)
    }

    fn ini_name(self) -> Option<&'static str> {
        match self {
            Self::IniGame => Some("Game.ini"),
            Self::IniGus => Some("GameUserSettings.ini"),
            Self::BackupArchive => None,
        }
    }

    /// Where the partial file is kept. An archive is staged beside the backups, so publishing it is a rename on
    /// one filesystem; settings are written through the settings editor, so theirs stay in the host's own folder.
    fn staging_root(self, server: &Server, state_dir: &Path) -> Result<PathBuf> {
        if server.folder.trim().is_empty() || !Path::new(&server.folder).is_absolute() {
            return Err(error(ErrorCode::OperationRefused, "This server has no install folder set yet"));
        }
        Ok(match self {
            Self::IniGame | Self::IniGus => state_dir.to_path_buf(),
            Self::BackupArchive => server.backups_dir(),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum TransferState {
    Open,
    Committed,
    Cancelled,
    Expired,
    /// Its bytes failed verification: they are deleted, and a new transfer is needed.
    Rejected,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TransferSession {
    id: String,
    caller: String,
    host_id: String,
    purpose: TransferPurpose,
    profile_id: String,
    declared_length: u64,
    declared_sha256: String,
    base_revision: Option<String>,
    staging_path: String,
    #[cfg(target_os = "linux")]
    #[serde(default)]
    staging_identity: Option<(u64, u64)>,
    received_bytes: u64,
    state: TransferState,
    created_ms: i64,
    last_progress_ms: i64,
    expires_at_ms: i64,
    published_name: Option<String>,
}

impl TransferSession {
    fn view(&self) -> Value {
        json!({
            "id": self.id,
            "hostId": self.host_id,
            "profileId": self.profile_id,
            "purpose": self.purpose,
            "declaredLength": self.declared_length,
            "sha256": self.declared_sha256,
            "receivedBytes": self.received_bytes,
            "nextOffset": self.received_bytes,
            "state": self.state,
            "createdMs": self.created_ms,
            "lastProgressMs": self.last_progress_ms,
            "expiresAtMs": self.expires_at_ms,
            "maxChunkBytes": MAX_CHUNK_BYTES,
            "publishedName": self.published_name,
        })
    }
}

fn validate_transfer_id(id: &str) -> Result<()> {
    validate_host_path_arg("transferId", id)?;
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid_field("transferId", "Invalid transfer id"));
    }
    Ok(())
}

// Hold the verified directory through each operation. Persist the ordinary path, never a process fd.
struct StagingFile {
    path: PathBuf,
    #[cfg(target_os = "linux")]
    dir: File,
}

impl StagingFile {
    #[cfg(target_os = "linux")]
    fn identity(file: &File) -> io::Result<(u64, u64)> {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(io::Error::other("Expected a single-link regular transfer file"));
        }
        Ok((meta.dev(), meta.ino()))
    }

    #[cfg(target_os = "linux")]
    fn check_identity(session: &TransferSession, file: &File) -> io::Result<()> {
        let current = Self::identity(file)?;
        if session.staging_identity.is_some_and(|saved| saved != current) {
            return Err(io::Error::other("Transfer staging file was replaced"));
        }
        Ok(())
    }

    fn open(path: &Path, id: &str, purpose: TransferPurpose, create: bool) -> io::Result<Self> {
        let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let root = dir.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let name = format!("transfer-{id}.part");
        if validate_transfer_id(id).is_err() || root.join(STAGING_DIR_NAME).join(&name) != path {
            return Err(io::Error::other("Invalid transfer staging path"));
        }
        let open = || {
            if create {
                fs::create_dir_all(root)?;
            }
            #[cfg(target_os = "linux")]
            let stage = {
                use std::os::{
                    fd::{AsFd, AsRawFd},
                    unix::fs::{MetadataExt, PermissionsExt},
                };
                let parent = File::open(root)?;
                let held = File::from(crate::linux::fs::child_dir(parent.as_fd(), STAGING_DIR_NAME.as_ref(), create)?);
                let meta = held.metadata()?;
                // SAFETY: geteuid has no preconditions.
                if meta.uid() != unsafe { libc::geteuid() } {
                    return Err(io::Error::other("Transfer staging folder is owned by another user"));
                }
                if meta.mode() & 0o077 != 0 {
                    if !create {
                        return Err(io::Error::other("Transfer staging folder is not private"));
                    }
                    held.set_permissions(fs::Permissions::from_mode(0o700))?;
                }
                let path = PathBuf::from(format!("/proc/self/fd/{}", held.as_raw_fd())).join(&name);
                Self { path, dir: held }
            };
            #[cfg(not(target_os = "linux"))]
            let stage = {
                crate::paths::ensure_inside(dir, root)?;
                if create {
                    fs::create_dir_all(dir)?;
                }
                // After the create, so a junction put in place of a missing folder is caught too.
                crate::paths::reject_reparse_root(dir)?;
                crate::paths::ensure_inside(path, root)?;
                Self { path: path.to_path_buf() }
            };
            if create {
                create_exclusive_private_file(&stage.path)?;
            } else {
                let meta = fs::symlink_metadata(&stage.path)?;
                if !meta.is_file() || crate::paths::is_reparse(&meta) || crate::paths::is_linked_file(&stage.path)? {
                    return Err(io::Error::other("Invalid transfer staging file"));
                }
            }
            Ok(stage)
        };
        if purpose.is_ini() {
            open()
        } else {
            crate::paths::host::within_backup_root(root, false, open)
        }
    }

    fn reader(&self) -> io::Result<File> {
        #[cfg(target_os = "linux")]
        {
            use std::os::{fd::AsFd, unix::fs::MetadataExt};
            let name = self.path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
            let file = crate::linux::fs::open_regular(self.dir.as_fd(), Path::new(name))?;
            let meta = file.metadata()?;
            if meta.nlink() != 1 || meta.uid() != self.dir.metadata()?.uid() {
                return Err(io::Error::other("Invalid transfer file ownership or link count"));
            }
            Ok(file)
        }
        #[cfg(not(target_os = "linux"))]
        File::open(&self.path)
    }

    fn resume(session: &TransferSession) -> Result<Self> {
        let opened = Self::open(Path::new(&session.staging_path), &session.id, session.purpose, false);
        #[cfg(target_os = "linux")]
        let opened = opened.and_then(|stage| {
            Self::check_identity(session, &stage.reader()?)?;
            Ok(stage)
        });
        opened.map_err(|why| error(ErrorCode::OperationRefused, format!("Transfer staging file is unavailable: {why}")))
    }
}

fn create_exclusive_private_file(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

fn remove_staging_file(session: &TransferSession) {
    if let Ok(stage) = StagingFile::resume(session) {
        let _ = fs::remove_file(&stage.path);
    }
}

fn decode_base64(input: &str) -> std::result::Result<Vec<u8>, &'static str> {
    let bytes = input.as_bytes();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return Err("data must be non-empty standard base64");
    }
    let val = |b: u8| -> std::result::Result<u8, &'static str> {
        match b {
            b'A'..=b'Z' => Ok(b - b'A'),
            b'a'..=b'z' => Ok(b - b'a' + 26),
            b'0'..=b'9' => Ok(b - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err("data contains invalid base64 characters"),
        }
    };
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for (idx, chunk) in bytes.chunks_exact(4).enumerate() {
        let is_last = (idx + 1) * 4 == bytes.len();
        let pad = match (chunk[2] == b'=', chunk[3] == b'=') {
            (false, false) => 0,
            (false, true) if is_last => 1,
            (true, true) if is_last => 2,
            _ => return Err("data has invalid base64 padding"),
        };
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        let c = if pad == 2 { 0 } else { val(chunk[2])? };
        let d = if pad >= 1 { 0 } else { val(chunk[3])? };
        if (pad == 2 && (b & 0x0f) != 0) || (pad == 1 && (c & 0x03) != 0) {
            return Err("data has non-canonical base64 padding bits");
        }
        out.push((a << 2) | (b >> 4));
        if pad < 2 {
            out.push((b << 4) | (c >> 2));
        }
        if pad == 0 {
            out.push((c << 6) | d);
        }
    }
    Ok(out)
}

fn sha256_file(stage: &StagingFile) -> io::Result<(u64, String)> {
    let mut file = stage.reader()?;
    let mut ctx = Context::new(&SHA256);
    let mut buf = [0u8; 32 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        ctx.update(&buf[..n]);
    }
    Ok((total, hex(ctx.finish().as_ref())))
}

struct ZipSafetyLimits {
    max_entries: usize,
    max_name_bytes: usize,
    max_single_bytes: u64,
    max_expanded_bytes: u64,
    max_ratio: u64,
    ratio_min_bytes: u64,
}

impl Default for ZipSafetyLimits {
    fn default() -> Self {
        Self {
            max_entries: MAX_ZIP_ENTRIES,
            max_name_bytes: MAX_ZIP_ENTRY_NAME_BYTES,
            max_single_bytes: MAX_ZIP_SINGLE_ENTRY_BYTES,
            max_expanded_bytes: MAX_ZIP_EXPANDED_BYTES,
            max_ratio: MAX_ZIP_RATIO,
            ratio_min_bytes: ZIP_RATIO_MIN_BYTES,
        }
    }
}

fn check_zip_entry_name(raw: &[u8], max_name_bytes: usize, seen_lower: &mut HashSet<String>) -> Result<String> {
    if raw.is_empty() {
        return Err(invalid_field("archive", "Archive contains an entry with an empty name"));
    }
    if raw.contains(&0) {
        return Err(invalid_field("archive", "Archive entry name contains a NUL byte"));
    }
    if raw.len() > max_name_bytes {
        return Err(invalid_field("archive", "Archive entry name exceeds the maximum length"));
    }
    let name = std::str::from_utf8(raw).map_err(|_| invalid_field("archive", "Archive entry name is not valid UTF-8"))?;
    if name.starts_with('/') || name.starts_with('\\') {
        return Err(invalid_field("archive", "Archive entry name must not be an absolute path"));
    }
    if name.contains('\\') {
        return Err(invalid_field("archive", "Archive entry name must not contain backslashes"));
    }
    if name.contains(':') {
        return Err(invalid_field("archive", "Archive entry name must not contain colons"));
    }
    validate_host_path_arg("archive", name)?;

    let trimmed = name.strip_suffix('/').unwrap_or(name);
    if trimmed.is_empty() {
        return Err(invalid_field("archive", "Archive contains an empty path entry"));
    }
    for segment in trimmed.split('/') {
        if !crate::paths::valid_transfer_component(segment) {
            return Err(invalid_field("archive", "Archive entry contains an unsafe or reserved file name"));
        }
    }
    // Unicode case, as a case-insensitive filesystem folds more than ASCII.
    let key = trimmed.to_lowercase();
    if !seen_lower.insert(key) {
        return Err(invalid_field(
            "archive",
            "Archive contains duplicate or case-conflicting entry names",
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_zip_safety(stage: &StagingFile, limits: &ZipSafetyLimits) -> Result<usize> {
    let file = stage
        .reader()
        .map_err(|why| error(ErrorCode::OperationRefused, format!("Could not open staged archive: {why}")))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|why| invalid_field("archive", &format!("Staged file is not a valid ZIP archive: {why}")))?;

    let entry_count = archive.len();
    if entry_count == 0 {
        return Err(invalid_field("archive", "ZIP archive must contain at least one entry"));
    }
    if entry_count > limits.max_entries {
        return Err(invalid_field(
            "archive",
            &format!("ZIP archive exceeds maximum entry count ({})", limits.max_entries),
        ));
    }

    archive
        .validate_header_consistency()
        .map_err(|why| invalid_field("archive", &format!("Inconsistent ZIP archive: {why}")))?;
    let mut seen_lower = HashSet::with_capacity(entry_count);
    let mut total_declared: u64 = 0;
    let mut total_actual: u64 = 0;
    let mut buf = [0u8; 16 * 1024];

    for i in 0..entry_count {
        let mut entry = archive
            .by_index(i)
            .map_err(|why| invalid_field("archive", &format!("Could not read ZIP entry {i}: {why}")))?;

        let _normalized = check_zip_entry_name(entry.name_raw(), limits.max_name_bytes, &mut seen_lower)?;

        if entry.is_symlink() {
            return Err(invalid_field("archive", "ZIP archive must not contain symbolic links"));
        }
        if let Some(mode) = entry.unix_mode() {
            let file_type = mode & 0o170000;
            if file_type != 0 && file_type != 0o100000 && file_type != 0o040000 {
                return Err(invalid_field(
                    "archive",
                    "ZIP archive must contain only regular files and directories (symlinks and special files are refused)",
                ));
            }
            if mode & 0o6000 != 0 {
                return Err(invalid_field("archive", "ZIP archive must not contain setuid or setgid files"));
            }
        }

        let declared = entry.size();
        let compressed = entry.compressed_size();
        if declared > limits.max_single_bytes {
            return Err(invalid_field("archive", "ZIP entry exceeds the maximum single-file expanded size"));
        }
        total_declared = total_declared.saturating_add(declared);
        if total_declared > limits.max_expanded_bytes {
            return Err(invalid_field("archive", "ZIP archive exceeds the maximum total expanded size"));
        }
        if declared > limits.ratio_min_bytes && declared / compressed.max(1) > limits.max_ratio {
            return Err(invalid_field(
                "archive",
                "ZIP entry exceeds the maximum compression ratio (possible zip bomb)",
            ));
        }

        if entry.is_dir() {
            if declared != 0 {
                return Err(invalid_field("archive", "ZIP directory entries must be empty"));
            }
            continue;
        }

        // Stream-decompress and verify actual byte count so spoofed ZIP headers cannot bypass limits.
        let mut actual_entry: u64 = 0;
        loop {
            let n = entry
                .read(&mut buf)
                .map_err(|why| invalid_field("archive", &format!("Could not decompress ZIP entry: {why}")))?;
            if n == 0 {
                break;
            }
            actual_entry = actual_entry.saturating_add(n as u64);
            total_actual = total_actual.saturating_add(n as u64);
            if actual_entry > limits.max_single_bytes {
                return Err(invalid_field("archive", "ZIP entry expanded past the maximum single-file size"));
            }
            if total_actual > limits.max_expanded_bytes {
                return Err(invalid_field("archive", "ZIP archive expanded past the maximum total size"));
            }
            if actual_entry > limits.ratio_min_bytes && actual_entry / compressed.max(1) > limits.max_ratio {
                return Err(invalid_field(
                    "archive",
                    "ZIP entry actual expansion ratio exceeds the safety limit (possible zip bomb)",
                ));
            }
        }
        if actual_entry != declared {
            return Err(invalid_field("archive", "ZIP entry size differs from its header"));
        }
    }
    Ok(entry_count)
}

/// A backup name ending in the stamp `backup::stamp_of` reads, so the upload is listed and restored like any other.
fn upload_backup_name(now_ms: i64, suffix: Option<u32>) -> String {
    let at = chrono::Local
        .timestamp_millis_opt(now_ms)
        .single()
        .unwrap_or_else(chrono::Local::now);
    let stamp = at.format("%Y-%m-%d_%H-%M-%S");
    match suffix {
        None => format!("Upload_{stamp}.zip"),
        Some(n) => format!("Upload_{n}_{stamp}.zip"),
    }
}

impl HostApi<'_> {
    /// Callers hold `transfer_io`, as expired staged files are deleted here.
    fn load_transfers_and_sweep(&self) -> Result<Vec<TransferSession>> {
        let now = self.clock.now_ms();
        let intents = {
            let state = lock(&self.state);
            state.db().load_intents(Some(INTENT_KIND))?
        };
        let mut sessions = Vec::with_capacity(intents.len());
        let mut expired_updates = Vec::new();
        for intent in intents {
            let Ok(mut session) = serde_json::from_value::<TransferSession>(intent.payload) else {
                continue;
            };
            if session.state == TransferState::Open && now >= session.expires_at_ms {
                session.state = TransferState::Expired;
                expired_updates.push(session.clone());
            }
            sessions.push(session);
        }
        // Clean up expired staging files outside self.state lock, then persist expired state.
        for expired in &expired_updates {
            remove_staging_file(expired);
        }
        if !expired_updates.is_empty() {
            let mut state = lock(&self.state);
            let clock = self.clock.as_ref();
            for expired in expired_updates {
                let _ = state
                    .db_mut()
                    .save_intent(&expired.id, INTENT_KIND, Some(&expired.profile_id), &json!(expired), clock);
            }
        }
        Ok(sessions)
    }

    fn load_transfer(&self, id: &str) -> Result<TransferSession> {
        let now = self.clock.now_ms();
        let intent = {
            let state = lock(&self.state);
            state.db().intent(id)?
        }
        .filter(|intent| intent.kind == INTENT_KIND)
        .ok_or_else(|| error(ErrorCode::RequestNotFound, "Transfer not found").with_fields(["transferId"]))?;
        let mut session: TransferSession =
            serde_json::from_value(intent.payload).map_err(|_| error(ErrorCode::StateDamaged, "Stored transfer session is invalid"))?;
        if session.state == TransferState::Open && now >= session.expires_at_ms {
            remove_staging_file(&session);
            session.state = TransferState::Expired;
            let mut state = lock(&self.state);
            state.db_mut().save_intent(
                &session.id,
                INTENT_KIND,
                Some(&session.profile_id),
                &json!(session),
                self.clock.as_ref(),
            )?;
        }
        Ok(session)
    }

    fn save_transfer(&self, session: &TransferSession) -> Result<()> {
        let mut state = lock(&self.state);
        state.db_mut().save_intent(
            &session.id,
            INTENT_KIND,
            Some(&session.profile_id),
            &json!(session),
            self.clock.as_ref(),
        )?;
        Ok(())
    }

    fn check_transfer_read_permission(&self, caller: &Caller) -> Option<(u16, Value)> {
        #[cfg(target_os = "linux")]
        if !caller.allows(operators::Set::Read) && !caller.allows(operators::Set::Files) {
            return Some((
                403,
                json!({"error": "permission_required", "message": "Reading transfer status requires read or files permission", "fields": []}),
            ));
        }
        let _ = caller;
        None
    }

    pub(super) fn transfer_list(&self, caller: &Caller) -> Result<(u16, Value)> {
        if let Some(denied) = self.check_transfer_read_permission(caller) {
            return Ok(denied);
        }
        // The sweep deletes expired staged files, so it waits for a finalize hashing or renaming one.
        let sessions = {
            let _io_guard = lock(&self.transfer_io);
            self.load_transfers_and_sweep()?
        };
        let visible: Vec<Value> = sessions
            .into_iter()
            .filter(|s| s.caller == caller.id && s.host_id == self.host_id)
            .map(|s| s.view())
            .collect();
        Ok((OK, json!({"transfers": visible})))
    }

    pub(super) fn transfer_status(&self, id: &str, caller: &Caller) -> Result<(u16, Value)> {
        if let Some(denied) = self.check_transfer_read_permission(caller) {
            return Ok(denied);
        }
        let id = crate::web::decoded(id);
        validate_transfer_id(&id)?;
        // Loading can delete an expired staged file, and the reconcile below saves the session: both wait for
        // chunk writes and finalize, which hold this while they use the file.
        let _io_guard = lock(&self.transfer_io);
        let mut session = self.load_transfer(&id)?;
        if session.caller != caller.id || session.host_id != self.host_id {
            return Err(error(ErrorCode::PlanNotYours, "Transfer belongs to another caller or host"));
        }
        // Reconcile receivedBytes with actual partial file size on disk (handles resume after restart).
        if session.state == TransferState::Open {
            if let Ok(stage) = StagingFile::resume(&session) {
                let meta = fs::symlink_metadata(&stage.path).map_err(|why| error(ErrorCode::OperationRefused, why.to_string()))?;
                if meta.is_file() && !meta.file_type().is_symlink() && !crate::paths::is_reparse(&meta) {
                    let disk_len = meta.len().min(session.declared_length);
                    if disk_len != session.received_bytes {
                        session.received_bytes = disk_len;
                        self.save_transfer(&session)?;
                    }
                }
            }
        }
        Ok((OK, json!({"transfer": session.view()})))
    }

    pub(super) fn transfer_start(&self, engine: &Engine, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(
            body,
            &["hostId", "requestId", "purpose", "profileId", "length", "sha256"],
            &["baseRevision"],
        )?;
        let purpose = TransferPurpose::parse(input.text("purpose")?)?;
        #[cfg(target_os = "linux")]
        if purpose.is_ini() && !caller.allows(operators::Set::Configure) {
            return Ok((
                403,
                json!({"error": "permission_required", "message": "Uploading INI files requires the configure permission", "fields": []}),
            ));
        }
        let profile_id = input.text("profileId")?;
        validate_host_path_arg("profileId", profile_id)?;
        if profile_id.trim().is_empty() {
            return Err(invalid_field("profileId", "profileId must not be empty"));
        }
        let declared_length = input.0["length"]
            .as_u64()
            .filter(|&len| len >= 1 && len <= purpose.max_bytes())
            .ok_or_else(|| {
                invalid_field(
                    "length",
                    &format!("Transfer length must be between 1 and {} bytes", purpose.max_bytes()),
                )
            })?;
        let declared_sha256 = input.text("sha256")?;
        if !is_sha256_hex(declared_sha256) {
            return Err(invalid_field("sha256", "sha256 must be a 64-character lowercase hex digest"));
        }
        let base_revision = match input.0.get("baseRevision") {
            None => None,
            Some(v) => {
                if !purpose.is_ini() {
                    return Err(invalid_field(
                        "baseRevision",
                        "baseRevision is only valid for INI transfer purposes",
                    ));
                }
                let rev = v
                    .as_str()
                    .filter(|s| is_sha256_hex(s))
                    .ok_or_else(|| invalid_field("baseRevision", "baseRevision must be a 64-character lowercase SHA-256 hex digest"))?;
                Some(rev.to_owned())
            }
        };
        if purpose.is_ini() && base_revision.is_none() {
            return Err(invalid_field(
                "baseRevision",
                "An INI upload needs the baseRevision of the file it replaces",
            ));
        }

        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, request_recorded| {
            let (server, _, _) = profiles::snapshot(engine, profile_id)?;
            let state_dir = lock(&self.state).dir.clone();
            let dest_root = purpose.staging_root(&server, &state_dir)?;
            event.operation = "transfer_start".into();
            event.profile_id = Some(profile_id.to_owned());
            event.profile_name = Some(server.name.clone());
            event.target = Some(format!("{purpose:?}"));

            self.run_job(event, policy, precreated_job, request_recorded, || {
                // Held so two starts can't both pass the limits below.
                let _io_guard = lock(&self.transfer_io);
                let existing = self.load_transfers_and_sweep()?;
                let open: Vec<&TransferSession> = existing
                    .iter()
                    .filter(|s| s.state == TransferState::Open && s.host_id == self.host_id)
                    .collect();
                if open.len() >= MAX_OPEN_TOTAL {
                    return Err(error(
                        ErrorCode::OperationRefused,
                        "Host reached the maximum number of active transfers",
                    ));
                }
                if open.iter().filter(|s| s.caller == caller.id).count() >= MAX_OPEN_PER_CALLER {
                    return Err(error(
                        ErrorCode::OperationRefused,
                        "Caller reached the maximum number of active transfers",
                    ));
                }
                let staged_bytes: u64 = open.iter().map(|s| s.declared_length).sum();
                if staged_bytes.saturating_add(declared_length) > MAX_STAGED_TOTAL_BYTES {
                    return Err(error(
                        ErrorCode::OperationRefused,
                        "Host reached the maximum staged transfer capacity",
                    ));
                }

                let transfer_id = new_id(self.random);
                // Stage on the destination filesystem inside a private owner-only directory so final
                // publication is an atomic same-filesystem rename.
                let staging_dir = dest_root.join(STAGING_DIR_NAME);
                let staging_path = staging_dir.join(format!("transfer-{transfer_id}.part"));
                let stage = StagingFile::open(&staging_path, &transfer_id, purpose, true).map_err(|why| {
                    error(
                        ErrorCode::OperationRefused,
                        format!("Could not create transfer staging file: {why}"),
                    )
                })?;
                #[cfg(target_os = "linux")]
                let staging_identity = stage.reader().and_then(|file| StagingFile::identity(&file)).map_err(|why| {
                    let _ = fs::remove_file(&stage.path);
                    error(
                        ErrorCode::OperationRefused,
                        format!("Could not identify transfer staging file: {why}"),
                    )
                })?;
                drop(stage);

                let now = self.clock.now_ms();
                let session = TransferSession {
                    id: transfer_id.clone(),
                    caller: caller.id.clone(),
                    host_id: self.host_id.clone(),
                    purpose,
                    profile_id: profile_id.to_owned(),
                    declared_length,
                    declared_sha256: declared_sha256.to_owned(),
                    base_revision: base_revision.clone(),
                    staging_path: staging_path.to_string_lossy().into_owned(),
                    #[cfg(target_os = "linux")]
                    staging_identity: Some(staging_identity),
                    received_bytes: 0,
                    state: TransferState::Open,
                    created_ms: now,
                    last_progress_ms: now,
                    expires_at_ms: now.saturating_add(TRANSFER_IDLE_TIMEOUT_MS),
                    published_name: None,
                };
                if let Err(why) = self.save_transfer(&session) {
                    remove_staging_file(&session);
                    return Err(why);
                }
                Ok(json!({"transfer": session.view()}))
            })
            .map_err(ApiFailure::from)
        })
    }

    pub(super) fn transfer_chunk(&self, id: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "offset", "data"], &[])?;
        self.check_host(&input)?;
        let id = crate::web::decoded(id);
        validate_transfer_id(&id)?;
        let offset = input.0["offset"]
            .as_u64()
            .ok_or_else(|| invalid_field("offset", "Expected a non-negative integer offset"))?;
        let encoded = input.text("data")?;
        let chunk = decode_base64(encoded).map_err(|why| invalid_field("data", why))?;
        if chunk.is_empty() || chunk.len() > MAX_CHUNK_BYTES {
            return Err(invalid_field(
                "data",
                &format!("Decoded chunk size must be between 1 and {MAX_CHUNK_BYTES} bytes"),
            ));
        }

        // Serialize chunk I/O on transfers without holding self.state or engine locks across disk writes.
        let _io_guard = lock(&self.transfer_io);
        let mut session = self.load_transfer(&id)?;
        if session.caller != caller.id || session.host_id != self.host_id {
            return Err(error(ErrorCode::PlanNotYours, "Transfer belongs to another caller or host"));
        }
        match session.state {
            TransferState::Open => {}
            TransferState::Expired => return Err(error(ErrorCode::PlanExpired, "Transfer expired due to inactivity")),
            TransferState::Cancelled => return Err(error(ErrorCode::OperationRefused, "Transfer was cancelled")),
            TransferState::Rejected => return Err(error(ErrorCode::OperationRefused, "Transfer was rejected; start a new one")),
            TransferState::Committed => return Err(error(ErrorCode::OperationRefused, "Transfer is already finalized")),
        }

        let end = offset
            .checked_add(chunk.len() as u64)
            .ok_or_else(|| invalid_field("offset", "Chunk offset overflows"))?;
        if end > session.declared_length {
            return Err(invalid_field("offset", "Chunk exceeds declared transfer length"));
        }

        let stage = StagingFile::resume(&session)?;
        let staging_path = &stage.path;
        let meta = fs::symlink_metadata(staging_path)
            .map_err(|why| error(ErrorCode::OperationRefused, format!("Transfer staging file is unavailable: {why}")))?;
        if !meta.is_file() || meta.file_type().is_symlink() || crate::paths::is_reparse(&meta) {
            return Err(error(ErrorCode::OperationRefused, "Transfer staging path is not a regular file"));
        }
        let disk_len = meta.len();
        if disk_len != session.received_bytes {
            session.received_bytes = disk_len;
        }

        if offset > session.received_bytes {
            return Err(error(
                ErrorCode::OperationRefused,
                format!("Chunk offset {offset} skips ahead of receivedBytes {}", session.received_bytes),
            )
            .with_fields(["offset"]));
        }

        if end <= session.received_bytes {
            // Idempotent chunk replay check: verify bytes match what was already staged.
            let mut file = stage
                .reader()
                .map_err(|why| error(ErrorCode::OperationRefused, format!("Could not read staged chunk: {why}")))?;
            file.seek(SeekFrom::Start(offset))
                .map_err(|why| error(ErrorCode::OperationRefused, format!("Could not seek staged file: {why}")))?;
            let mut existing = vec![0u8; chunk.len()];
            file.read_exact(&mut existing)
                .map_err(|why| error(ErrorCode::OperationRefused, format!("Could not verify staged chunk: {why}")))?;
            if existing != chunk {
                return Err(error(
                    ErrorCode::OperationRefused,
                    "Chunk bytes conflict with previously uploaded data at this offset",
                )
                .with_fields(["offset", "data"]));
            }
            return Ok((
                OK,
                json!({
                    "transfer": session.view(),
                    "duplicate": true,
                }),
            ));
        }

        // Handle either exact append (offset == received_bytes) or overlapping tail resume
        // (offset < received_bytes < end).
        let overlap = (session.received_bytes - offset) as usize;
        if overlap > 0 {
            let mut file = stage
                .reader()
                .map_err(|why| error(ErrorCode::OperationRefused, format!("Could not read staged chunk: {why}")))?;
            file.seek(SeekFrom::Start(offset))
                .map_err(|why| error(ErrorCode::OperationRefused, format!("Could not seek staged file: {why}")))?;
            let mut existing = vec![0u8; overlap];
            file.read_exact(&mut existing)
                .map_err(|why| error(ErrorCode::OperationRefused, format!("Could not verify staged prefix: {why}")))?;
            if existing != chunk[..overlap] {
                return Err(error(
                    ErrorCode::OperationRefused,
                    "Overlapping chunk prefix conflicts with previously uploaded data",
                )
                .with_fields(["offset", "data"]));
            }
        }

        let mut options = OpenOptions::new();
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY);
        }
        let mut file = options
            .write(true)
            .open(staging_path)
            .map_err(|why| error(ErrorCode::OperationRefused, format!("Could not open staging file for write: {why}")))?;
        #[cfg(target_os = "linux")]
        StagingFile::check_identity(&session, &file).map_err(|why| error(ErrorCode::OperationRefused, why.to_string()))?;
        file.seek(SeekFrom::Start(session.received_bytes))
            .map_err(|why| error(ErrorCode::OperationRefused, format!("Could not seek staging file: {why}")))?;
        file.write_all(&chunk[overlap..])
            .map_err(|why| error(ErrorCode::OperationRefused, format!("Could not write transfer chunk: {why}")))?;
        file.sync_data()
            .map_err(|why| error(ErrorCode::OperationRefused, format!("Could not sync transfer chunk: {why}")))?;

        let now = self.clock.now_ms();
        session.received_bytes = end;
        session.last_progress_ms = now;
        session.expires_at_ms = now.saturating_add(TRANSFER_IDLE_TIMEOUT_MS);
        self.save_transfer(&session)?;

        Ok((
            OK,
            json!({
                "transfer": session.view(),
                "duplicate": false,
            }),
        ))
    }

    pub(super) fn transfer_finalize(
        &self,
        engine: &Arc<Engine>,
        id: &str,
        path: &str,
        body: &str,
        caller: &Caller,
    ) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId"], &["force"])?;
        // As an INI edit's: past the lock on a running server's settings. Nothing else has one.
        let force = optional_bool(&input, "force")?;
        let id = crate::web::decoded(id);
        validate_transfer_id(&id)?;
        #[cfg(target_os = "linux")]
        if !caller.allows(operators::Set::Configure) {
            let _io_guard = lock(&self.transfer_io);
            if let Ok(session) = self.load_transfer(&id) {
                if session.caller == caller.id && session.host_id == self.host_id && session.purpose.is_ini() {
                    return Ok((
                        403,
                        json!({"error": "permission_required", "message": "Finalizing INI uploads requires the configure permission", "fields": []}),
                    ));
                }
            }
        }
        let policy = MutationPolicy::Privileged;

        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, request_recorded| {
            let _io_guard = lock(&self.transfer_io);
            let mut session = self.load_transfer(&id)?;
            if session.caller != caller.id || session.host_id != self.host_id {
                return Err(error(ErrorCode::PlanNotYours, "Transfer belongs to another caller or host").into());
            }
            match session.state {
                TransferState::Open => {}
                TransferState::Expired => return Err(error(ErrorCode::PlanExpired, "Transfer expired due to inactivity").into()),
                TransferState::Cancelled => return Err(error(ErrorCode::OperationRefused, "Transfer was cancelled").into()),
                TransferState::Rejected => return Err(error(ErrorCode::OperationRefused, "Transfer was rejected; start a new one").into()),
                TransferState::Committed => return Err(error(ErrorCode::OperationRefused, "Transfer is already finalized").into()),
            }

            let (_, profile_name) = profiles::find(engine, &session.profile_id)?;
            event.operation = "transfer_finalize".into();
            event.profile_id = Some(session.profile_id.clone());
            event.profile_name = Some(profile_name);
            event.target = Some(session.id.clone());

            self.run_job_with_failure(event, policy, precreated_job, request_recorded, |event| {
                let stage = StagingFile::resume(&session)?;
                let staging_path = &stage.path;
                let meta = fs::symlink_metadata(staging_path)
                    .map_err(|why| error(ErrorCode::OperationRefused, format!("Staged file is missing: {why}")))?;
                if !meta.is_file() || meta.file_type().is_symlink() || crate::paths::is_reparse(&meta) {
                    return Err(error(ErrorCode::OperationRefused, "Staged transfer path is not a regular file").into());
                }

                // Bytes that fail verification can never pass it, so they are deleted and the transfer closed.
                let reject = |session: &mut TransferSession, why: super::HostError| -> ApiFailure {
                    remove_staging_file(session);
                    session.state = TransferState::Rejected;
                    let _ = self.save_transfer(session);
                    why.into()
                };
                // 1. Verify exact declared length AND SHA-256 digest before touching destination.
                let (actual_len, actual_sha) =
                    sha256_file(&stage).map_err(|why| error(ErrorCode::OperationRefused, format!("Could not hash staged file: {why}")))?;
                if actual_len != session.declared_length {
                    let why = error(
                        ErrorCode::OperationRefused,
                        format!(
                            "Transfer length mismatch: expected {} bytes, received {actual_len} bytes",
                            session.declared_length
                        ),
                    );
                    return Err(reject(&mut session, why));
                }
                if actual_sha != session.declared_sha256 {
                    let why = error(
                        ErrorCode::OperationRefused,
                        "Transfer SHA-256 digest does not match declared sha256",
                    )
                    .with_fields(["sha256"]);
                    return Err(reject(&mut session, why));
                }

                // 2. Publish according to purpose.
                let (server, _, _) = profiles::snapshot(engine, &session.profile_id)?;
                let expected = session
                    .purpose
                    .staging_root(&server, &lock(&self.state).dir)?
                    .join(STAGING_DIR_NAME)
                    .join(format!("transfer-{}.part", session.id));
                if expected != Path::new(&session.staging_path) {
                    return Err(error(
                        ErrorCode::OperationRefused,
                        "The transfer destination changed; start a new transfer",
                    )
                    .into());
                }
                let published_name = match session.purpose {
                    TransferPurpose::IniGame | TransferPurpose::IniGus => {
                        let file_name = session.purpose.ini_name().expect("ini purpose has name");
                        let mut raw = Vec::new();
                        stage
                            .reader()
                            .and_then(|file| file.take(settings_file::MAX_INI_BYTES + 1).read_to_end(&mut raw))
                            .map_err(|why| error(ErrorCode::OperationRefused, format!("Could not read staged INI: {why}")))?;
                        if raw.len() as u64 != actual_len || super::super::sha256_hex(&raw) != actual_sha {
                            return Err(reject(
                                &mut session,
                                error(ErrorCode::OperationRefused, "Staged INI changed during verification"),
                            ));
                        }
                        let text = match ini::decode_checked(&raw) {
                            Ok(text) => text,
                            Err(why) => return Err(reject(&mut session, invalid_field("data", &why.to_string()))),
                        };
                        if text.contains('\0') {
                            return Err(reject(&mut session, invalid_field("data", "INI text must not contain NUL bytes")));
                        }
                        let base = session.base_revision.clone().unwrap_or_default();
                        match self.write_ini(
                            engine,
                            &session.profile_id,
                            file_name,
                            &base,
                            None,
                            ParsedIniBody::WholeFile(text),
                            force,
                            caller,
                            event,
                        ) {
                            Ok(_) => {}
                            Err(ApiFailure::Conflict(body)) => {
                                // The refused upload is not kept once its edit is refused.
                                remove_staging_file(&session);
                                session.state = TransferState::Cancelled;
                                let _ = self.save_transfer(&session);
                                return Err(ApiFailure::Conflict(body));
                            }
                            Err(ApiFailure::Error(why)) if why.code == ErrorCode::PermissionRequired => {
                                return Err(reject(&mut session, why))
                            }
                            Err(failure) => return Err(failure),
                        }
                        remove_staging_file(&session);
                        file_name.to_owned()
                    }
                    TransferPurpose::BackupArchive => {
                        // Every entry is checked, and decompressed against the limits, before the archive is published.
                        if let Err(why) = validate_zip_safety(&stage, &ZipSafetyLimits::default()) {
                            return Err(reject(&mut session, why));
                        }
                        let dest_root = server.backups_dir();
                        let now_ms = self.clock.now_ms();
                        let mut published = None;
                        for attempt in 0u32..1000 {
                            let host_name = upload_backup_name(now_ms, (attempt > 0).then_some(attempt + 1));
                            let dest_path = dest_root.join(&host_name);
                            crate::paths::ensure_inside(&dest_path, &dest_root)
                                .map_err(|why| error(ErrorCode::OperationRefused, format!("Invalid backup destination: {why}")))?;
                            match crate::paths::host::within_backup_root(&dest_root, true, || {
                                crate::paths::rename_new(staging_path, &dest_path)
                            }) {
                                Ok(()) => {
                                    published = Some(host_name);
                                    break;
                                }
                                Err(why) if why.kind() == std::io::ErrorKind::AlreadyExists => continue,
                                Err(why) => {
                                    return Err(
                                        error(ErrorCode::OperationRefused, format!("Could not publish backup archive: {why}")).into(),
                                    );
                                }
                            }
                        }
                        published.ok_or_else(|| {
                            error(
                                ErrorCode::OperationRefused,
                                "Could not publish backup archive: too many uploads within the same second",
                            )
                        })?
                    }
                };

                session.state = TransferState::Committed;
                session.received_bytes = actual_len;
                session.published_name = Some(published_name.clone());
                self.save_transfer(&session)?;
                // INI uploads may include newly supplied secrets. Their transport digests are private
                // to the uploading caller. The audit event already has the protected file revision.
                if !session.purpose.is_ini() {
                    event.revisions.insert("sha256".into(), actual_sha.clone());
                }

                Ok(json!({
                    "transfer": session.view(),
                    "publishedName": published_name,
                    "sha256": actual_sha,
                    "length": actual_len,
                }))
            })
        })
    }

    pub(super) fn transfer_cancel(&self, engine: &Engine, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId"], &[])?;
        let id = crate::web::decoded(id);
        validate_transfer_id(&id)?;
        let policy = MutationPolicy::Privileged;

        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, request_recorded| {
            let _io_guard = lock(&self.transfer_io);
            let mut session = self.load_transfer(&id)?;
            if session.caller != caller.id || session.host_id != self.host_id {
                return Err(error(ErrorCode::PlanNotYours, "Transfer belongs to another caller or host").into());
            }
            if session.state == TransferState::Committed {
                return Err(error(ErrorCode::OperationRefused, "Cannot cancel a finalized transfer").into());
            }
            event.operation = "transfer_cancel".into();
            event.profile_id = Some(session.profile_id.clone());
            event.target = Some(session.id.clone());

            self.run_job(event, policy, precreated_job, request_recorded, || {
                remove_staging_file(&session);
                if session.state != TransferState::Cancelled {
                    session.state = TransferState::Cancelled;
                    self.save_transfer(&session)?;
                }
                Ok(json!({"transfer": session.view()}))
            })
            .map_err(ApiFailure::from)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        io::Write as _,
        path::{Path, PathBuf},
        sync::Arc,
        time::Duration,
    };

    use serde_json::{json, Value};
    use zip::write::SimpleFileOptions;

    use crate::{
        backup,
        config::{Config, Server},
        engine::{lock, Engine},
        host::{
            api::{HostApi, Reply},
            sha256_hex, TestClock, TestRandom,
        },
        paths::own_dir,
    };

    const AUTH: &str = "Bearer synthetic-test-one";
    const OTHER: &str = "Bearer synthetic-test-two";
    const HOST_ID: &str = "fixture-host";
    const BASE: &str = "/api/host/1";

    struct Fixture {
        _dir: crate::paths::OwnDir,
        root: PathBuf,
        state_dir: PathBuf,
        clock: Arc<TestClock>,
        random: TestRandom,
        engine: Arc<Engine>,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let dir = own_dir(tag);
            let root = dir.to_path_buf();
            let state_dir = root.join("state");
            fs::create_dir_all(&state_dir).unwrap();
            let server = Server {
                name: "Island".into(),
                endpoint: "alpha".into(),
                map: "TheIsland_WP".into(),
                folder: root.join("alpha").to_string_lossy().into_owned(),
                ..Server::default()
            };
            fs::create_dir_all(server.ini_dir()).unwrap();
            fs::create_dir_all(server.backups_dir()).unwrap();
            fs::write(server.ini_dir().join("GameUserSettings.ini"), "[ServerSettings]\nRate=1\n").unwrap();
            let engine = Engine::new(
                Config {
                    servers: vec![server],
                    ..Config::default()
                },
                false,
            );
            engine.use_test_settings_target(&root.join("app").join("config.json"));
            Self {
                _dir: dir,
                root,
                state_dir,
                clock: Arc::new(TestClock::new(1_700_000_000_000)),
                random: TestRandom::new(97),
                engine,
            }
        }

        /// A host API over the same state folder, as after a daemon restart.
        fn api(&self) -> HostApi<'_> {
            HostApi::open_with_key(&self.state_dir, HOST_ID.into(), b"transfer-fixture", &self.clock, &self.random, 8).unwrap()
        }

        fn backups(&self) -> PathBuf {
            self.engine.config().servers[0].backups_dir()
        }

        fn ini(&self) -> PathBuf {
            self.engine.config().servers[0].ini_dir().join("GameUserSettings.ini")
        }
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
        body
    }

    fn base64(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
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

    fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, data) in entries {
            zip.start_file(*name, SimpleFileOptions::default()).unwrap();
            zip.write_all(data).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    fn start(api: &HostApi<'_>, engine: &Arc<Engine>, id: &str, purpose: &str, bytes: &[u8], extra: Value) -> Value {
        let mut body = json!({
            "hostId": HOST_ID,
            "requestId": id,
            "purpose": purpose,
            "profileId": "alpha",
            "length": bytes.len(),
            "sha256": sha256_hex(bytes),
        });
        if let Value::Object(extra) = extra {
            body.as_object_mut().unwrap().extend(extra);
        }
        expect(request(api, engine, "/transfers", body, AUTH), "202 Accepted")["transfer"].clone()
    }

    fn chunk(api: &HostApi<'_>, engine: &Arc<Engine>, id: &str, offset: usize, data: &[u8]) -> Reply {
        request(
            api,
            engine,
            &format!("/transfers/{id}/chunk"),
            json!({"hostId": HOST_ID, "offset": offset, "data": base64(data)}),
            AUTH,
        )
    }

    fn upload(api: &HostApi<'_>, engine: &Arc<Engine>, id: &str, bytes: &[u8]) {
        expect(chunk(api, engine, id, 0, bytes), "200 OK");
    }

    fn finalize(api: &HostApi<'_>, engine: &Arc<Engine>, id: &str, request_id: &str) -> Reply {
        request(
            api,
            engine,
            &format!("/transfers/{id}/finalize"),
            json!({"hostId": HOST_ID, "requestId": request_id}),
            AUTH,
        )
    }

    fn zips_in(dir: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "zip"))
            .collect()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn host_transfers_refuse_redirected_staging_on_creation_and_resume() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let fixture = Fixture::new("transfers-links");
        let engine = &fixture.engine;
        let api = fixture.api();
        let root = fixture.backups();
        fs::create_dir_all(&root).unwrap();
        let stage = root.join(super::STAGING_DIR_NAME);
        let elsewhere = root.join("unrelated");
        fs::create_dir(&elsewhere).unwrap();
        fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o755)).unwrap();
        symlink(&elsewhere, &stage).unwrap();
        let data = b"data";
        let body = json!({"hostId":HOST_ID,"requestId":"blocked-stage","purpose":"backup_archive","profileId":"alpha",
                          "length":data.len(),"sha256":sha256_hex(data)});
        expect_error(request(&api, engine, "/transfers", body, AUTH), "409 Conflict", "operation_refused");
        assert_eq!(fs::metadata(&elsewhere).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
        fs::remove_file(&stage).unwrap();
        let transfer = start(&api, engine, "normal-stage", "backup_archive", data, json!({}));
        let id = transfer["id"].as_str().unwrap();
        fs::rename(&stage, root.join("original")).unwrap();
        symlink(&elsewhere, &stage).unwrap();
        let other = elsewhere.join(format!("transfer-{id}.part"));
        fs::write(&other, b"").unwrap();
        expect_error(chunk(&api, engine, id, 0, data), "409 Conflict", "operation_refused");
        assert_eq!(fs::read(&other).unwrap(), b"");
        fs::remove_file(&stage).unwrap();
        fs::rename(root.join("original"), &stage).unwrap();
        let partial = stage.join(format!("transfer-{id}.part"));
        fs::rename(&partial, stage.join("previous")).unwrap();
        fs::write(&partial, b"").unwrap();
        expect_error(chunk(&api, engine, id, 0, data), "409 Conflict", "operation_refused");
        assert_eq!(fs::read(&partial).unwrap(), b"");
    }

    #[test]
    fn host_transfers_resume_after_a_restart_and_publish_a_listed_backup_once() {
        let fixture = Fixture::new("transfers-resume");
        let engine = &fixture.engine;
        let archive = zip_bytes(&[("TheIsland_WP.ark", b"uploaded-world"), ("Players/0002abc.arkprofile", b"rex")]);
        let half = archive.len() / 2;
        let id = {
            let api = fixture.api();
            let transfer = start(&api, engine, "start-resume", "backup_archive", &archive, json!({}));
            let id = transfer["id"].as_str().unwrap().to_owned();
            assert_eq!(transfer["nextOffset"], 0);
            expect(chunk(&api, engine, &id, 0, &archive[..half]), "200 OK");
            id
        };
        // The daemon restarts and the client reconnects.
        let api = fixture.api();
        let status = expect(request(&api, engine, &format!("/transfers/{id}"), Value::Null, AUTH), "200 OK");
        assert_eq!(status["transfer"]["nextOffset"], half);
        assert_eq!(status["transfer"]["state"], "open");
        expect_error(
            chunk(&api, engine, &id, half + 1, &archive[half + 1..]),
            "409 Conflict",
            "operation_refused",
        );
        let mut past_end = archive[half..].to_vec();
        past_end.push(0);
        expect_error(chunk(&api, engine, &id, half, &past_end), "400 Bad Request", "invalid_request");
        let resent = expect(chunk(&api, engine, &id, 0, &archive[..half]), "200 OK");
        assert_eq!(resent["duplicate"], true);
        expect(chunk(&api, engine, &id, half, &archive[half..]), "200 OK");
        assert!(zips_in(&fixture.backups()).is_empty(), "nothing is published before finalize");

        let done = expect(finalize(&api, engine, &id, "finalize-resume"), "202 Accepted");
        let name = done["publishedName"].as_str().unwrap();
        let published = fixture.backups().join(name);
        assert_eq!(fs::read(&published).unwrap(), archive);
        assert!(
            backup::list(&fixture.backups()).iter().any(|(path, _)| *path == published),
            "listed as a backup"
        );
        assert_eq!(
            expect(finalize(&api, engine, &id, "finalize-resume"), "202 Accepted"),
            done,
            "replayed"
        );
        assert_eq!(zips_in(&fixture.backups()).len(), 1, "one effect");
        let status = expect(request(&api, engine, &format!("/transfers/{id}"), Value::Null, AUTH), "200 OK");
        assert_eq!(status["transfer"]["state"], "committed");
        // Another caller can neither see nor finish it.
        expect_error(
            request(&api, engine, &format!("/transfers/{id}"), Value::Null, OTHER),
            "403 Forbidden",
            "plan_not_yours",
        );
        let others = expect(request(&api, engine, "/transfers", Value::Null, OTHER), "200 OK");
        assert_eq!(others["transfers"], json!([]));
    }

    #[test]
    fn host_transfers_refuse_a_wrong_digest_or_length_before_publishing() {
        let fixture = Fixture::new("transfers-digest");
        let engine = &fixture.engine;
        let api = fixture.api();
        let archive = zip_bytes(&[("TheIsland_WP.ark", b"world")]);

        let mut body = json!({
            "hostId": HOST_ID,
            "requestId": "start-digest",
            "purpose": "backup_archive",
            "profileId": "alpha",
            "length": archive.len(),
            "sha256": sha256_hex(b"something else"),
        });
        let id = expect(request(&api, engine, "/transfers", body.clone(), AUTH), "202 Accepted")["transfer"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        upload(&api, engine, &id, &archive);
        let refused = expect_error(finalize(&api, engine, &id, "finalize-digest"), "409 Conflict", "operation_refused");
        assert_eq!(refused["fields"], json!(["sha256"]));

        body["requestId"] = json!("start-short");
        body["sha256"] = json!(sha256_hex(&archive));
        body["length"] = json!(archive.len() + 1);
        let id = expect(request(&api, engine, "/transfers", body, AUTH), "202 Accepted")["transfer"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        upload(&api, engine, &id, &archive);
        let refused = expect_error(finalize(&api, engine, &id, "finalize-short"), "409 Conflict", "operation_refused");
        assert!(refused["message"].as_str().unwrap().contains("length"), "{refused}");
        assert!(zips_in(&fixture.backups()).is_empty());

        for (purpose, length) in [
            ("mod_package", 1),
            ("backup_archive", 0),
            ("backup_archive", super::MAX_ARCHIVE_BYTES + 1),
        ] {
            expect_error(
                request(
                    &api,
                    engine,
                    "/transfers",
                    json!({"hostId": HOST_ID, "requestId": "bad", "purpose": purpose, "profileId": "alpha", "length": length, "sha256": "0".repeat(64)}),
                    AUTH,
                ),
                "400 Bad Request",
                "invalid_request",
            );
        }
    }

    #[test]
    fn host_transfers_refuse_unsafe_archives_before_the_first_write() {
        let fixture = Fixture::new("transfers-zip-safety");
        let engine = &fixture.engine;
        let api = fixture.api();
        let bomb = vec![0u8; 4 * 1024 * 1024];
        let mut symlink = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        symlink
            .add_symlink("link.ark", "/etc/passwd", SimpleFileOptions::default())
            .unwrap();
        let symlink = symlink.finish().unwrap().into_inner();
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("traversal", zip_bytes(&[("../escaped.ark", b"x")])),
            ("nested traversal", zip_bytes(&[("Saved/../../escaped.ark", b"x")])),
            ("absolute", zip_bytes(&[("/escaped.ark", b"x")])),
            ("backslash", zip_bytes(&[("Saved\\escaped.ark", b"x")])),
            ("colon", zip_bytes(&[("C:escaped.ark", b"x")])),
            ("device", zip_bytes(&[("Saved/NUL.ark", b"x")])),
            ("ambiguous folder", zip_bytes(&[("Saved./World.ark", b"x")])),
            ("trailing space", zip_bytes(&[("World.ark ", b"x")])),
            ("case duplicate", zip_bytes(&[("World.ark", b"x"), ("world.ARK", b"y")])),
            ("unicode case duplicate", zip_bytes(&[("É.ini", b"x"), ("é.ini", b"y")])),
            ("symlink", symlink),
            ("bomb", zip_bytes(&[("TheIsland_WP.ark", &bomb)])),
        ];
        for (n, (label, archive)) in cases.iter().enumerate() {
            let transfer = start(&api, engine, &format!("start-{n}"), "backup_archive", archive, json!({}));
            let id = transfer["id"].as_str().unwrap();
            upload(&api, engine, id, archive);
            let refused = expect_error(
                finalize(&api, engine, id, &format!("finalize-{n}")),
                "400 Bad Request",
                "invalid_request",
            );
            assert_eq!(refused["fields"], json!(["archive"]), "{label}: {refused}");
            let status = expect(request(&api, engine, &format!("/transfers/{id}"), Value::Null, AUTH), "200 OK");
            assert_eq!(status["transfer"]["state"], "rejected", "{label}");
            let partial = fixture.backups().join(super::STAGING_DIR_NAME).join(format!("transfer-{id}.part"));
            assert!(!partial.exists(), "{label}: the refused bytes are deleted");
        }
        assert!(zips_in(&fixture.backups()).is_empty(), "no unsafe archive reached the backups");
        assert!(!fixture.root.join("escaped.ark").exists());
        assert!(!fixture.backups().join("escaped.ark").exists());
    }

    #[test]
    fn host_transfers_replace_an_ini_and_drop_a_conflicting_upload() {
        let fixture = Fixture::new("transfers-ini");
        let engine = &fixture.engine;
        let api = fixture.api();
        let current = sha256_hex(&fs::read(fixture.ini()).unwrap());
        let text = b"[ServerSettings]\nRate=3\n";
        let transfer = start(&api, engine, "start-ini", "ini_gus", text, json!({"baseRevision": current}));
        let id = transfer["id"].as_str().unwrap().to_owned();
        upload(&api, engine, &id, text);
        let done = expect(finalize(&api, engine, &id, "finalize-ini"), "202 Accepted");
        assert_eq!(done["publishedName"], "GameUserSettings.ini");
        assert_eq!(fs::read(fixture.ini()).unwrap(), text);

        let marker = b"[ServerSettings]\nRefusedUpload9137=1\n";
        let transfer = start(&api, engine, "start-ini-late", "ini_gus", marker, json!({"baseRevision": current}));
        let id = transfer["id"].as_str().unwrap().to_owned();
        upload(&api, engine, &id, marker);
        let refused = expect_error(
            finalize(&api, engine, &id, "finalize-ini-late"),
            "409 Conflict",
            "revision_conflict",
        );
        assert!(refused["iniFiles"][0]["content"].as_str().unwrap().contains("Rate=3"), "{refused}");
        assert_eq!(fs::read(fixture.ini()).unwrap(), text);
        let status = expect(request(&api, engine, &format!("/transfers/{id}"), Value::Null, AUTH), "200 OK");
        assert_eq!(status["transfer"]["state"], "cancelled");
        let mut stack = vec![fixture.root.clone()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    let bytes = fs::read(&path).unwrap();
                    assert!(!bytes.windows(17).any(|w| w == b"RefusedUpload9137"), "kept in {}", path.display());
                }
            }
        }
        expect_error(
            request(
                &api,
                engine,
                "/transfers",
                json!({"hostId": HOST_ID, "requestId": "no-base", "purpose": "ini_game", "profileId": "alpha", "length": 4, "sha256": "0".repeat(64)}),
                AUTH,
            ),
            "400 Bad Request",
            "invalid_request",
        );
    }

    #[test]
    fn an_uploaded_ini_keeps_the_running_lock_unless_told_to_pass_it() {
        let fixture = Fixture::new("transfers-ini-lock");
        let engine = &fixture.engine;
        let api = fixture.api();
        let before = fs::read(fixture.ini()).unwrap();
        let current = sha256_hex(&before);
        let text = b"[ServerSettings]\nRate=3\n";
        engine.config().lock_while_running = true;
        engine.live()[0].state = crate::engine::State::Running;
        for (force, status) in [(json!(false), "409 Conflict"), (json!(true), "202 Accepted")] {
            let transfer = start(
                &api,
                engine,
                &format!("start-{force}"),
                "ini_gus",
                text,
                json!({"baseRevision": current}),
            );
            let id = transfer["id"].as_str().unwrap().to_owned();
            upload(&api, engine, &id, text);
            let reply = expect(
                request(
                    &api,
                    engine,
                    &format!("/transfers/{id}/finalize"),
                    json!({"hostId": HOST_ID, "requestId": format!("end-{force}"), "force": force}),
                    AUTH,
                ),
                status,
            );
            if force == false {
                assert_eq!(reply["message"], crate::settings_file::RUNNING_LOCK);
            }
            // The game writes the file again as it exits, so what is saved also waits for the next start.
            assert_eq!(fs::read(fixture.ini()).unwrap() == before, force == false);
            assert_eq!(engine.config().servers[0].pending_files.is_empty(), force == false);
        }
    }

    #[test]
    fn host_transfers_expire_without_progress_and_remove_the_partial() {
        let fixture = Fixture::new("transfers-expiry");
        let engine = &fixture.engine;
        let api = fixture.api();
        let archive = zip_bytes(&[("TheIsland_WP.ark", b"world")]);
        let transfer = start(&api, engine, "start-expiry", "backup_archive", &archive, json!({}));
        let id = transfer["id"].as_str().unwrap().to_owned();
        expect(chunk(&api, engine, &id, 0, &archive[..4]), "200 OK");
        let partial = fixture.backups().join(super::STAGING_DIR_NAME).join(format!("transfer-{id}.part"));
        assert!(partial.is_file());
        fixture.clock.advance(super::TRANSFER_IDLE_TIMEOUT_MS + 1);
        expect_error(chunk(&api, engine, &id, 4, &archive[4..]), "410 Gone", "plan_expired");
        let listed = expect(request(&api, engine, "/transfers", Value::Null, AUTH), "200 OK");
        assert_eq!(listed["transfers"][0]["state"], "expired", "abandoned partials stay visible");
        assert!(!partial.exists());
    }

    #[test]
    fn host_transfers_expiry_sweep_waits_for_a_finalize_using_the_file() {
        let fixture = Fixture::new("transfers-sweep-io");
        let engine = &fixture.engine;
        let api = fixture.api();
        let archive = zip_bytes(&[("TheIsland_WP.ark", b"world")]);
        let transfer = start(&api, engine, "start-sweep", "backup_archive", &archive, json!({}));
        let id = transfer["id"].as_str().unwrap().to_owned();
        expect(chunk(&api, engine, &id, 0, &archive[..4]), "200 OK");
        let partial = fixture.backups().join(super::STAGING_DIR_NAME).join(format!("transfer-{id}.part"));
        fixture.clock.advance(super::TRANSFER_IDLE_TIMEOUT_MS + 1);
        // Held as a finalize holds it while it hashes and renames the staged file.
        let held = lock(&api.transfer_io);
        std::thread::scope(|scope| {
            let listing = scope.spawn(|| expect(request(&api, engine, "/transfers", Value::Null, AUTH), "200 OK"));
            let status = scope.spawn(|| expect(request(&api, engine, &format!("/transfers/{id}"), Value::Null, AUTH), "200 OK"));
            std::thread::sleep(Duration::from_millis(300));
            assert!(partial.is_file(), "the sweep waits while the file is in use");
            drop(held);
            assert_eq!(listing.join().unwrap()["transfers"][0]["state"], "expired");
            assert_eq!(status.join().unwrap()["transfer"]["state"], "expired");
        });
        assert!(!partial.exists());
    }

    #[test]
    fn ini_transfer_rejects_nul_bytes_and_cleans_staging() {
        let fixture = Fixture::new("transfers-ini-nul");
        let engine = &fixture.engine;
        let api = fixture.api();
        let initial = b"[ServerSettings]\nRate=1\n";
        fs::write(fixture.ini(), initial).unwrap();
        let read = expect(request(&api, engine, "/profiles/alpha/ini", Value::Null, AUTH), "200 OK");
        let rev = read["files"]["Game.ini"]["revision"].as_str().unwrap().to_owned();
        let bad = b"[ServerSettings]\nRate=2\0\n";
        let transfer = start(&api, engine, "start-nul", "ini_game", bad, json!({"baseRevision": rev}));
        let id = transfer["id"].as_str().unwrap().to_owned();
        expect(chunk(&api, engine, &id, 0, bad), "200 OK");
        let partial = fixture.state_dir.join(super::STAGING_DIR_NAME).join(format!("transfer-{id}.part"));
        assert!(partial.exists());
        expect_error(
            request(
                &api,
                engine,
                &format!("/transfers/{id}/finalize"),
                json!({"hostId": HOST_ID, "requestId": "fin-nul"}),
                AUTH,
            ),
            "400 Bad Request",
            "invalid_request",
        );
        assert_eq!(fs::read(fixture.ini()).unwrap(), initial);
        assert!(!partial.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ini_transfer_requires_configure_permission_on_linux() {
        use super::super::operators::{self, Set};
        let fixture = Fixture::new("transfers-ini-perm");
        let engine = &fixture.engine;
        let api = fixture.api();
        let now = chrono::Utc::now();
        let (_, token) = operators::mint(&fixture.state_dir, "files-only".into(), vec![Set::Files], 7, "Files".into(), now).unwrap();
        let key = operators::authenticate(&fixture.state_dir, Some(&format!("Bearer {token}")), now).unwrap();
        let body = json!({
            "hostId": HOST_ID,
            "requestId": "ini-perm-1",
            "purpose": "ini_game",
            "profileId": "alpha",
            "length": 4,
            "sha256": super::super::super::sha256_hex(b"test"),
            "baseRevision": "rev1",
        });
        let denied = api.dispatch_authenticated(
            engine,
            "POST",
            &format!("{BASE}/transfers"),
            &body.to_string(),
            super::super::Authentication::Operator(&key),
            None,
        );
        expect_error(denied, "403 Forbidden", "permission_required");
    }

    #[test]
    fn backup_uploads_within_the_same_second_disambiguate_without_colliding() {
        let fixture = Fixture::new("transfers-same-second");
        let engine = &fixture.engine;
        let api = fixture.api();
        let archive_a = zip_bytes(&[("world.ark", b"first-backup")]);
        let archive_b = zip_bytes(&[("world.ark", b"second-backup")]);

        let mut names = Vec::new();
        for (idx, bytes) in [archive_a, archive_b].iter().enumerate() {
            let transfer = start(&api, engine, &format!("same-sec-start-{idx}"), "backup_archive", bytes, json!({}));
            let id = transfer["id"].as_str().unwrap().to_owned();
            expect(chunk(&api, engine, &id, 0, bytes), "200 OK");
            let finalized = expect(
                request(
                    &api,
                    engine,
                    &format!("/transfers/{id}/finalize"),
                    json!({"hostId": HOST_ID, "requestId": format!("same-sec-fin-{idx}")}),
                    AUTH,
                ),
                "202 Accepted",
            );
            names.push(finalized["publishedName"].as_str().unwrap().to_owned());
        }

        assert_ne!(names[0], names[1], "same-second uploads must get distinct filenames");
        let backups_dir = fixture.engine.config().servers[0].backups_dir();
        for name in &names {
            let path = backups_dir.join(name);
            assert!(path.is_file(), "published backup missing: {}", path.display());
            assert!(
                crate::backup::stamp_of(&path).is_some(),
                "disambiguated backup name must still parse with backup::stamp_of: {name}"
            );
        }
        assert_eq!(zips_in(&backups_dir).len(), 2);
    }
}
