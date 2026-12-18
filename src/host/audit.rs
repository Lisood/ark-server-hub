//! Durable, hash-chained host audit records.

use std::{
    collections::{BTreeMap, VecDeque},
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
};

use chrono::{DateTime, SecondsFormat};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    canonical_digest,
    error::{ErrorCode, HostError},
    sha256_hex,
    state::{remove_if_present, sync_directory, HostState},
    Clock,
};

const ACTIVE: &str = "host-audit.jsonl";
const RESERVE: &str = "host-audit.reserve";
const DENIED_LOG: &str = "host-denied.log";
const DENIED_LOG_PREV: &str = "host-denied.log.1";
const DENIED_ROTATE_BYTES: u64 = 1024 * 1024;
const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

#[derive(Clone, Copy)]
pub struct AuditLimits {
    pub rotate_bytes: u64,
    pub keep_files: usize,
    pub reserve_bytes: u64,
    pub max_record_bytes: usize,
}

impl Default for AuditLimits {
    fn default() -> Self {
        Self {
            rotate_bytes: 10 * 1024 * 1024,
            keep_files: 10,
            reserve_bytes: 1024 * 1024,
            max_record_bytes: 64 * 1024,
        }
    }
}

/// Audit metadata only. Callers supply public identifiers, revision hashes and field names.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEvent {
    pub request_id: Option<String>,
    pub caller_kind: String,
    pub caller_id: String,
    pub client_address: Option<String>,
    pub operation: String,
    pub host_id: String,
    pub profile_id: Option<String>,
    pub profile_name: Option<String>,
    pub target: Option<String>,
    pub revisions: BTreeMap<String, String>,
    pub job_id: Option<String>,
    pub changed_fields: Vec<String>,
    pub cause: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SafetyAction {
    Stop,
    ForceStop,
    CancelCountdown,
    SaveWorld,
    Kick,
    Ban,
    DeleteCache,
    DeleteOldBackups,
    SupervisorSafety,
}

impl SafetyAction {
    fn operation(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::ForceStop => "force_stop",
            Self::CancelCountdown => "cancel_countdown",
            Self::SaveWorld => "save_world",
            Self::Kick => "kick",
            Self::Ban => "ban",
            Self::DeleteCache => "delete_cache",
            Self::DeleteOldBackups => "delete_old_backups",
            Self::SupervisorSafety => "supervisor_safety",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MutationPolicy {
    Privileged,
    Safety(SafetyAction),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartAudit {
    Recorded,
    /// The caller should show the operator that the safety action ran without a durable start.
    Unrecorded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditOutcome {
    Started,
    Succeeded,
    Failed,
    Cancelled,
    Unknown,
    Truncated,
    Unrecorded,
}

#[derive(Debug, Serialize, Deserialize)]
struct AuditRecord {
    utc: String,
    sequence: i64,
    #[serde(flatten)]
    event: AuditEvent,
    outcome: AuditOutcome,
    prev_hash: String,
    hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fragment_sha256: Option<String>,
}

pub(super) struct Pending {
    pub(super) ordinal: Option<i64>,
    pub(super) at_ms: i64,
    pub(super) event: AuditEvent,
    pub(super) outcome: AuditOutcome,
}

impl Pending {
    pub(super) fn unrecorded(at_ms: i64, mut event: AuditEvent, action: SafetyAction) -> Self {
        event.operation = action.operation().into();
        Self {
            ordinal: None,
            at_ms,
            event,
            outcome: AuditOutcome::Unrecorded,
        }
    }
}

/// Counts denied requests per client address and UTC minute in a separate non-fsynced file.
pub struct DeniedCounter {
    dir: PathBuf,
    current_minute: i64,
    counts: BTreeMap<String, u64>,
    rotate_bytes: u64,
}

impl DeniedCounter {
    pub fn new(dir: &Path) -> Self {
        Self::with_rotate_bytes(dir, DENIED_ROTATE_BYTES)
    }

    pub fn with_rotate_bytes(dir: &Path, rotate_bytes: u64) -> Self {
        Self {
            dir: dir.to_path_buf(),
            current_minute: i64::MIN,
            counts: BTreeMap::new(),
            rotate_bytes: rotate_bytes.max(1),
        }
    }

    pub fn record(&mut self, address: &str, clock: &dyn Clock) -> io::Result<u64> {
        let now_ms = clock.now_ms();
        let minute = now_ms.div_euclid(60_000);
        if minute != self.current_minute {
            self.counts.clear();
            self.current_minute = minute;
        }
        let count = self.counts.entry(address.to_owned()).or_insert(0);
        *count = count.saturating_add(1);
        let current = *count;
        let utc_minute = DateTime::from_timestamp_millis(minute.saturating_mul(60_000))
            .map(|dt| dt.format("%Y-%m-%dT%H:%MZ").to_string())
            .unwrap_or_else(|| minute.to_string());
        let line = serde_json::json!({
            "minute": utc_minute,
            "address": address,
            "count": current,
        })
        .to_string();
        let path = self.dir.join(DENIED_LOG);
        if let Ok(meta) = fs::metadata(&path) {
            if meta.len().saturating_add(line.len() as u64 + 1) > self.rotate_bytes {
                let _ = fs::rename(&path, self.dir.join(DENIED_LOG_PREV));
            }
        }
        // Intentionally written without fsync (plan: "separate file without fsync").
        let mut file = private_file(&path, OpenOptions::new().create(true).append(true))?;
        file.write_all(line.as_bytes())?;
        file.write_all(b"\n")?;
        Ok(current)
    }

    pub fn count(&self, address: &str, clock: &dyn Clock) -> u64 {
        let minute = clock.now_ms().div_euclid(60_000);
        if minute != self.current_minute {
            return 0;
        }
        self.counts.get(address).copied().unwrap_or(0)
    }
}

type Tail = (i64, String);

/// Keep one writer per host. A synced line is authoritative if the SQLite checkpoint lags it.
pub struct AuditLog {
    dir: PathBuf,
    limits: AuditLimits,
    archives: VecDeque<(i64, PathBuf)>,
    active_len: u64,
    tail: Option<Tail>,
    checkpoint_dirty: bool,
    pending: VecDeque<Pending>,
    undo_partial_write: bool,
    truncated_report: bool,
    #[cfg(test)]
    write_failure: Option<io::ErrorKind>,
}

impl AuditLog {
    pub fn open(dir: &Path, state: &HostState, clock: &dyn Clock, limits: AuditLimits) -> Result<Self, HostError> {
        if limits.keep_files == 0 || limits.rotate_bytes == 0 || limits.max_record_bytes == 0 {
            return Err(audit_unavailable("Invalid audit rotation limits"));
        }
        let active = dir.join(ACTIVE);
        let archives = list_archives(dir).map_err(audit_unavailable)?;
        let checkpoint = state.audit_tail().map_err(audit_unavailable)?;
        let mut tail = None;
        for (sequence, path) in &archives {
            let previous = tail.as_ref().map(|(seq, _)| *seq);
            scan(path, false, &mut tail, checkpoint.as_ref()).map_err(audit_unavailable)?;
            if previous == Some(*sequence) || tail.as_ref().map(|(seq, _)| seq) != Some(sequence) {
                return Err(audit_unavailable("Audit archive name does not match its last record"));
            }
        }
        let (active_len, torn) = if active.try_exists().map_err(audit_unavailable)? {
            scan(&active, true, &mut tail, checkpoint.as_ref()).map_err(audit_unavailable)?
        } else {
            (0, None)
        };
        if checkpoint
            .as_ref()
            .is_some_and(|(seq, _)| tail.as_ref().is_none_or(|(last, _)| seq > last))
        {
            return Err(audit_unavailable("Audit log is behind its SQLite checkpoint"));
        }

        let mut pending = VecDeque::new();
        for (ordinal, at_ms, outcome_str, event_json) in state.load_pending_audit().map_err(audit_unavailable)? {
            let outcome: AuditOutcome = serde_json::from_str(&format!("\"{outcome_str}\""))
                .map_err(|error| audit_unavailable(format!("Invalid persisted pending audit outcome: {error}")))?;
            let event: AuditEvent = serde_json::from_str(&event_json)
                .map_err(|error| audit_unavailable(format!("Invalid persisted pending audit event: {error}")))?;
            pending.push_back(Pending {
                ordinal: Some(ordinal),
                at_ms,
                event,
                outcome,
            });
        }

        let mut log = Self {
            dir: dir.to_path_buf(),
            limits,
            archives,
            active_len,
            checkpoint_dirty: tail != checkpoint,
            tail,
            pending,
            undo_partial_write: false,
            truncated_report: false,
            #[cfg(test)]
            write_failure: None,
        };
        if let Some(fragment) = torn {
            let event = AuditEvent {
                caller_kind: "system".into(),
                operation: "audit.recover".into(),
                ..AuditEvent::default()
            };
            let marker = Pending {
                ordinal: None,
                at_ms: clock.now_ms(),
                event,
                outcome: AuditOutcome::Truncated,
            };
            log.append_with_reserve(&marker, Some(&fragment)).map_err(audit_unavailable)?;
            log.truncated_report = true;
        }
        if !log.pending.is_empty() {
            if let Err(error) = log.flush_pending(Some(state)) {
                log::error!("Host pending audit replay deferred: {error}");
            }
        }
        if let Err(error) = log.persist_checkpoint(state) {
            log::error!("Host audit checkpoint unavailable: {error}");
        }
        log.prune_archives().map_err(audit_unavailable)?;
        log.refill_reserve();
        Ok(log)
    }

    pub fn take_truncated_report(&mut self) -> bool {
        std::mem::take(&mut self.truncated_report)
    }

    /// The caller can start a privileged mutation only after a durable start record.
    pub fn begin_mutation(
        &mut self,
        state: &HostState,
        clock: &dyn Clock,
        mut event: AuditEvent,
        policy: MutationPolicy,
    ) -> Result<StartAudit, HostError> {
        if let MutationPolicy::Safety(action) = policy {
            event.operation = action.operation().into();
        }
        let mut start = Pending {
            ordinal: None,
            at_ms: clock.now_ms(),
            event,
            outcome: AuditOutcome::Started,
        };
        let write = self.flush_pending(Some(state)).and_then(|()| match policy {
            MutationPolicy::Privileged => self.append(&start, None),
            MutationPolicy::Safety(_) => self.append_with_reserve(&start, None),
        });
        if let Err(error) = write {
            if policy == MutationPolicy::Privileged {
                return Err(audit_unavailable(error));
            }
            log::error!("Host audit start unavailable for {}: {error}", start.event.operation);
            start.outcome = AuditOutcome::Unrecorded;
            if error.kind() == io::ErrorKind::InvalidInput {
                start.event.changed_fields.clear();
                start.event.revisions.clear();
                start.event.target = None;
                start.event.cause = None;
            }
            persist_pending_record(state, &mut start);
            self.pending.push_back(start);
            return Ok(StartAudit::Unrecorded);
        }
        let checkpoint = self.persist_checkpoint(state);
        if let Err(error) = checkpoint {
            if policy == MutationPolicy::Privileged {
                return Err(error);
            }
            log::error!("Host audit checkpoint unavailable: {error}");
        }
        self.maintain_files();
        Ok(StartAudit::Recorded)
    }

    pub fn record_result(
        &mut self,
        state: &HostState,
        clock: &dyn Clock,
        event: AuditEvent,
        outcome: AuditOutcome,
    ) -> Result<(), HostError> {
        if matches!(outcome, AuditOutcome::Started | AuditOutcome::Truncated | AuditOutcome::Unrecorded) {
            return Err(audit_unavailable("Audit result requires a final outcome"));
        }
        let record = Pending {
            ordinal: None,
            at_ms: clock.now_ms(),
            event,
            outcome,
        };
        self.enqueue(record);
        self.flush(state)
    }

    pub(super) fn enqueue(&mut self, record: Pending) {
        if let Some(ordinal) = record.ordinal {
            if self.pending.iter().any(|existing| existing.ordinal == Some(ordinal)) {
                return;
            }
        }
        self.pending.push_back(record);
    }

    pub(super) fn enqueue_persisted(&mut self, state: &HostState, mut record: Pending) {
        if record.ordinal.is_none() && record.outcome == AuditOutcome::Unrecorded {
            persist_pending_record(state, &mut record);
        }
        self.enqueue(record);
    }

    pub(super) fn has_pending(&self) -> bool {
        !self.pending.is_empty() || self.checkpoint_dirty
    }

    /// Retry deferred audit records and any SQLite checkpoint that could not be saved.
    pub fn flush(&mut self, state: &HostState) -> Result<(), HostError> {
        self.flush_pending(Some(state)).map_err(audit_unavailable)?;
        self.persist_checkpoint(state)?;
        self.maintain_files();
        Ok(())
    }

    fn flush_pending(&mut self, state: Option<&HostState>) -> io::Result<()> {
        while let Some(mut record) = self.pending.pop_front() {
            let write = if record.outcome == AuditOutcome::Unrecorded {
                self.append_with_reserve(&record, None)
            } else {
                self.append(&record, None)
            };
            let write = match write {
                Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                    // Never wedge the pending queue permanently on an oversized record:
                    // emit a bounded summary preserving request/job identity instead.
                    record.event.profile_name = None;
                    record.event.target = None;
                    record.event.revisions.clear();
                    record.event.changed_fields.clear();
                    record.event.cause = Some("audit_record_truncated".into());
                    if record.outcome == AuditOutcome::Unrecorded {
                        self.append_with_reserve(&record, None)
                    } else {
                        self.append(&record, None)
                    }
                }
                other => other,
            };
            if let Err(error) = write {
                self.pending.push_front(record);
                return Err(error);
            }
            if let (Some(ordinal), Some(state)) = (record.ordinal, state) {
                if let Err(error) = state.delete_pending_audit(ordinal) {
                    log::error!("Could not clear replayed pending audit marker {ordinal}: {error}");
                }
            }
        }
        Ok(())
    }

    fn persist_checkpoint(&mut self, state: &HostState) -> Result<(), HostError> {
        if !self.checkpoint_dirty {
            return Ok(());
        }
        if let Some((sequence, hash)) = &self.tail {
            state.set_audit_tail(*sequence, hash).map_err(audit_unavailable)?;
        }
        self.checkpoint_dirty = false;
        Ok(())
    }

    fn append(&mut self, pending: &Pending, fragment: Option<&[u8]>) -> io::Result<()> {
        let (previous, hash) = self
            .tail
            .as_ref()
            .map_or((0, GENESIS), |(sequence, hash)| (*sequence, hash.as_str()));
        let sequence = previous.checked_add(1).ok_or_else(|| invalid_audit("Audit sequence exhausted"))?;
        let utc = DateTime::from_timestamp_millis(pending.at_ms)
            .ok_or_else(|| invalid_audit("Invalid audit time"))?
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        let record = AuditRecord {
            utc,
            sequence,
            event: pending.event.clone(),
            outcome: pending.outcome,
            prev_hash: hash.to_owned(),
            hash: String::new(),
            fragment_sha256: fragment.map(|bytes| sha256_hex(without_newline(bytes))),
        };
        let mut document = serde_json::to_value(record)?;
        let hash = document_hash(&mut document);
        document["hash"] = Value::String(hash.clone());
        let mut line = Vec::new();
        if fragment.is_some_and(|bytes| !bytes.ends_with(b"\n")) {
            line.push(b'\n');
        }
        serde_json::to_writer(&mut line, &document)?;
        line.push(b'\n');
        if line.len() > self.limits.max_record_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Audit record exceeds {} byte limit", self.limits.max_record_bytes),
            ));
        }

        let path = self.dir.join(ACTIVE);
        if self.undo_partial_write {
            let file = OpenOptions::new().write(true).open(&path)?;
            file.set_len(self.active_len)?;
            file.sync_all()?;
            self.undo_partial_write = false;
        }
        if fragment.is_none() && self.active_len > 0 && self.active_len.saturating_add(line.len() as u64) > self.limits.rotate_bytes {
            let archive = self.dir.join(format!("host-audit.{previous:020}.jsonl"));
            fs::rename(&path, &archive)?;
            self.archives.push_back((previous, archive));
            self.active_len = 0;
        }
        #[cfg(test)]
        if let Some(kind) = self.write_failure {
            return Err(io::Error::from(kind));
        }

        let mut file = private_file(&path, OpenOptions::new().create(true).append(true))?;
        if file.metadata()?.len() != self.active_len {
            return Err(invalid_audit("Active audit file changed while open"));
        }
        self.undo_partial_write = true;
        file.write_all(&line)?;
        file.sync_all()?;
        if self.active_len == 0 {
            sync_directory(&self.dir)?;
        }
        self.undo_partial_write = false;
        self.active_len += line.len() as u64;
        self.tail = Some((sequence, hash));
        self.checkpoint_dirty = true;
        Ok(())
    }

    fn prune_archives(&mut self) -> io::Result<()> {
        // Keep the last persisted checkpoint in the chain until SQLite records the new tail.
        if self.checkpoint_dirty {
            return Ok(());
        }
        // With an empty active file keep at least the newest archive until a line replaces it.
        let max = if self.active_len == 0 {
            self.limits.keep_files.max(2) - 1
        } else {
            self.limits.keep_files - 1
        };
        while self.archives.len() > max {
            remove_if_present(&self.archives[0].1)?;
            self.archives.pop_front();
        }
        Ok(())
    }

    fn maintain_files(&mut self) {
        if let Err(error) = self.prune_archives() {
            log::error!("Host audit archive cleanup unavailable: {error}");
        }
        self.refill_reserve();
    }

    fn append_with_reserve(&mut self, record: &Pending, fragment: Option<&[u8]>) -> io::Result<()> {
        match self.append(record, fragment) {
            Err(error) if error.kind() == io::ErrorKind::StorageFull => {
                remove_if_present(&self.dir.join(RESERVE))?;
                self.append(record, fragment)
            }
            result => result,
        }
    }

    fn refill_reserve(&self) {
        if let Err(error) = self.allocate_reserve() {
            log::error!("Host audit reserve unavailable: {error}");
        }
    }

    fn allocate_reserve(&self) -> io::Result<()> {
        let path = self.dir.join(RESERVE);
        if path.try_exists()? {
            let reserve = private_file(&path, OpenOptions::new().read(true))?;
            if reserve.metadata()?.len() == self.limits.reserve_bytes {
                return Ok(());
            }
        }
        let result = (|| {
            let mut file = private_file(&path, OpenOptions::new().write(true).create(true).truncate(true))?;
            // Write physical blocks instead of extending the file with a sparse hole.
            io::copy(&mut io::repeat(0).take(self.limits.reserve_bytes), &mut file)?;
            file.sync_all()?;
            sync_directory(&self.dir)
        })();
        if result.is_err() {
            let _ = remove_if_present(&path);
        }
        result
    }
}

pub(super) fn persist_pending_record(state: &HostState, record: &mut Pending) {
    if record.ordinal.is_some() {
        return;
    }
    let outcome = match record.outcome {
        AuditOutcome::Started => "started",
        AuditOutcome::Succeeded => "succeeded",
        AuditOutcome::Failed => "failed",
        AuditOutcome::Cancelled => "cancelled",
        AuditOutcome::Unknown => "unknown",
        AuditOutcome::Truncated => "truncated",
        AuditOutcome::Unrecorded => "unrecorded",
    };
    let Ok(event_json) = serde_json::to_string(&record.event) else {
        return;
    };
    match state.push_pending_audit(record.at_ms, outcome, &event_json) {
        Ok(ordinal) => record.ordinal = Some(ordinal),
        Err(error) => log::error!("Could not persist pending audit marker for {}: {error}", record.event.operation),
    }
}

fn list_archives(dir: &Path) -> io::Result<VecDeque<(i64, PathBuf)>> {
    let mut archives = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(sequence) = name
            .to_str()
            .and_then(|n| n.strip_prefix("host-audit."))
            .and_then(|n| n.strip_suffix(".jsonl"))
            .filter(|n| n.len() == 20 && n.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|n| n.parse::<i64>().ok())
        {
            archives.push((sequence, entry.path()));
        }
    }
    archives.sort_by_key(|(sequence, _)| *sequence);
    Ok(archives.into())
}

fn scan(path: &Path, active: bool, tail: &mut Option<Tail>, checkpoint: Option<&Tail>) -> io::Result<(u64, Option<Vec<u8>>)> {
    let file = private_file(path, OpenOptions::new().read(true))?;
    let len = file.metadata()?.len();
    let mut reader = BufReader::new(file);
    let mut raw = Vec::new();
    let mut candidate = None;
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line)? != 0 {
        let document = if line.ends_with(b"\n") {
            serde_json::from_slice::<Value>(&line).ok()
        } else {
            None
        };
        if let Some((offset, previous)) = candidate.take() {
            // A complete JSON record may itself have been torn just before its newline.
            if !document.as_ref().is_some_and(|marker| closes_fragment(marker, &raw)) {
                accept_record(previous, &raw[..offset], tail, checkpoint)?;
                raw.clear();
            }
        }
        candidate = document.map(|document| (raw.len(), document));
        raw.extend_from_slice(&line);
        line.clear();
    }
    if let Some((offset, document)) = candidate {
        accept_record(document, &raw[..offset], tail, checkpoint)?;
    } else if !raw.is_empty() {
        if active {
            return Ok((len, Some(raw)));
        }
        return Err(invalid_audit("Malformed line in an audit archive"));
    }
    Ok((len, None))
}

fn closes_fragment(document: &Value, fragment: &[u8]) -> bool {
    document["outcome"] == "truncated" && document["fragment_sha256"] == sha256_hex(without_newline(fragment))
}

fn accept_record(mut document: Value, fragment: &[u8], tail: &mut Option<Tail>, checkpoint: Option<&Tail>) -> io::Result<()> {
    let has_fragment = !fragment.is_empty();
    if has_fragment && !closes_fragment(&document, fragment) {
        return Err(invalid_audit("Malformed line inside the audit chain"));
    }
    let record: AuditRecord = serde_json::from_value(document.clone())?;
    let valid_link = match tail {
        Some((sequence, hash)) => Some(record.sequence) == sequence.checked_add(1) && record.prev_hash == *hash,
        None => record.sequence > 0 && (record.sequence != 1 || record.prev_hash == GENESIS),
    };
    let at_checkpoint = checkpoint.is_some_and(|(seq, hash)| *seq == record.sequence && *hash != record.hash);
    let starts_after_checkpoint = tail.is_none() && checkpoint.is_some_and(|(seq, _)| *seq < record.sequence);
    if !valid_link
        || at_checkpoint
        || starts_after_checkpoint
        || record.hash != document_hash(&mut document)
        || !valid_hash(&record.prev_hash)
        || has_fragment != (record.outcome == AuditOutcome::Truncated)
        || has_fragment != record.fragment_sha256.is_some()
    {
        return Err(invalid_audit("Audit hash chain or SQLite checkpoint does not match"));
    }
    *tail = Some((record.sequence, record.hash));
    Ok(())
}

fn document_hash(document: &mut Value) -> String {
    if let Some(fields) = document.as_object_mut() {
        fields.remove("hash");
    }
    canonical_digest(document)
}

fn valid_hash(hash: &str) -> bool {
    hash.len() == GENESIS.len() && hash.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn without_newline(bytes: &[u8]) -> &[u8] {
    bytes.strip_suffix(b"\n").unwrap_or(bytes)
}

fn private_file(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        let file = options.mode(0o600).open(path)?;
        if file.metadata()?.permissions().mode() & 0o777 != 0o600 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        // Windows ACL hardening lands with PR 3b.
        options.open(path)
    }
}

fn audit_unavailable(error: impl std::fmt::Display) -> HostError {
    HostError::new(ErrorCode::AuditUnavailable, format!("Host audit: {error}"))
}

fn invalid_audit(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{error::ErrorCode, TestClock};
    use crate::paths::own_dir;
    use std::{
        fs,
        io::{self, Write},
    };

    fn event(id: &str) -> AuditEvent {
        AuditEvent {
            request_id: Some(id.into()),
            caller_kind: "uid".into(),
            caller_id: "1000".into(),
            client_address: Some("127.0.0.1".into()),
            operation: "profile.edit".into(),
            host_id: "host".into(),
            profile_id: Some("profile".into()),
            profile_name: Some("Island".into()),
            target: Some("settings".into()),
            revisions: [("config".into(), "revision-hash".into())].into(),
            job_id: Some("job".into()),
            changed_fields: vec!["admin_password".into()],
            cause: Some("operator".into()),
        }
    }

    fn active_records(dir: &Path) -> Vec<AuditRecord> {
        fs::read_to_string(dir.join(ACTIVE))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn audit_start_is_durable_with_contract_fields_chain_and_sqlite_checkpoint() {
        let dir = own_dir("host-audit-durable");
        let clock = TestClock::new(123);
        let (state, _) = HostState::open(&dir, &clock).unwrap();
        let mut log = AuditLog::open(&dir, &state, &clock, AuditLimits::default()).unwrap();
        let start = event("one");
        assert_eq!(
            log.begin_mutation(&state, &clock, start.clone(), MutationPolicy::Privileged)
                .unwrap(),
            StartAudit::Recorded
        );
        let records = active_records(&dir);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].event, start);
        assert_eq!(records[0].utc, "1970-01-01T00:00:00.123Z");
        assert_eq!(records[0].outcome, AuditOutcome::Started);
        assert_eq!(state.audit_tail().unwrap(), Some((1, records[0].hash.clone())));
        clock.advance(1);
        log.record_result(&state, &clock, start, AuditOutcome::Succeeded).unwrap();
        let records = active_records(&dir);
        assert_eq!(records[1].prev_hash, records[0].hash);
        assert_eq!(records[1].outcome, AuditOutcome::Succeeded);
        assert_eq!(state.audit_tail().unwrap(), Some((2, records[1].hash.clone())));
        drop((log, state));

        let (state, _) = HostState::open(&dir, &clock).unwrap();
        let _log = AuditLog::open(&dir, &state, &clock, AuditLimits::default()).unwrap();
        assert_eq!(state.audit_tail().unwrap(), Some((2, records[1].hash.clone())));
    }

    #[test]
    fn audit_rotates_by_bytes_and_keeps_the_chain_across_ten_files() {
        let dir = own_dir("host-audit-rotation");
        let clock = TestClock::new(123);
        let (state, _) = HostState::open(&dir, &clock).unwrap();
        let defaults = AuditLimits::default();
        assert_eq!(
            (defaults.rotate_bytes, defaults.keep_files, defaults.reserve_bytes),
            (10 * 1024 * 1024, 10, 1024 * 1024)
        );
        let limits = AuditLimits {
            rotate_bytes: 800,
            reserve_bytes: 64,
            ..defaults
        };
        let mut log = AuditLog::open(&dir, &state, &clock, limits).unwrap();
        for id in 1..=12 {
            log.begin_mutation(&state, &clock, event(&id.to_string()), MutationPolicy::Privileged)
                .unwrap();
        }
        drop(log);
        let mut files: Vec<_> = fs::read_dir(&*dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "jsonl") && p.file_name().unwrap() != ACTIVE)
            .collect();
        files.sort();
        files.push(dir.join(ACTIVE));
        assert_eq!(files.len(), 10);
        let mut prev = None;
        for (sequence, path) in (3..=12).zip(files) {
            let line = fs::read_to_string(path).unwrap();
            assert!(line.len() as u64 <= limits.rotate_bytes);
            let record: AuditRecord = serde_json::from_str(line.trim_end()).unwrap();
            assert_eq!(record.sequence, sequence);
            if let Some(hash) = prev {
                assert_eq!(record.prev_hash, hash);
            }
            prev = Some(record.hash);
        }
        let mut log = AuditLog::open(&dir, &state, &clock, limits).unwrap();
        assert!(!log.take_truncated_report());
    }

    #[test]
    fn audit_rejects_edits_and_reconciles_a_lagging_sqlite_checkpoint() {
        let dir = own_dir("host-audit-checkpoint");
        let clock = TestClock::new(123);
        let (state, _) = HostState::open(&dir, &clock).unwrap();
        let limits = AuditLimits::default();
        let mut log = AuditLog::open(&dir, &state, &clock, limits).unwrap();
        log.begin_mutation(&state, &clock, event("one"), MutationPolicy::Privileged)
            .unwrap();
        let first = state.audit_tail().unwrap().unwrap();
        log.begin_mutation(&state, &clock, event("two"), MutationPolicy::Privileged)
            .unwrap();
        let second = state.audit_tail().unwrap().unwrap();
        drop(log);
        state.set_audit_tail(first.0, &first.1).unwrap();
        drop(AuditLog::open(&dir, &state, &clock, limits).unwrap());
        assert_eq!(state.audit_tail().unwrap(), Some(second));
        let file = dir.join(ACTIVE);
        let data = fs::read_to_string(&file).unwrap();
        fs::write(&file, data.replacen("Island", "Other!", 1)).unwrap();
        let Err(error) = AuditLog::open(&dir, &state, &clock, limits) else {
            panic!("the edit was accepted");
        };
        assert_eq!(error.code, ErrorCode::AuditUnavailable);
    }

    #[test]
    fn audit_refuses_when_surviving_records_start_after_sqlite_checkpoint() {
        let dir = own_dir("host-audit-checkpoint-missing");
        let clock = TestClock::new(123);
        let (state, _) = HostState::open(&dir, &clock).unwrap();
        let limits = AuditLimits::default();
        let mut log = AuditLog::open(&dir, &state, &clock, limits).unwrap();
        log.begin_mutation(&state, &clock, event("one"), MutationPolicy::Privileged)
            .unwrap();
        let checkpoint = state.audit_tail().unwrap().unwrap();
        for id in ["two", "three"] {
            log.begin_mutation(&state, &clock, event(id), MutationPolicy::Privileged).unwrap();
        }
        drop(log);
        state.set_audit_tail(checkpoint.0, &checkpoint.1).unwrap();
        let path = dir.join(ACTIVE);
        let data = fs::read_to_string(&path).unwrap();
        fs::write(path, format!("{}\n", data.lines().last().unwrap())).unwrap();

        let Err(error) = AuditLog::open(&dir, &state, &clock, limits) else {
            panic!("audit accepted a chain with no record at its checkpoint");
        };
        assert_eq!(error.code, ErrorCode::AuditUnavailable);
        assert_eq!(state.audit_tail().unwrap(), Some(checkpoint));
    }

    #[test]
    fn torn_audit_line_is_kept_closed_and_reported_once() {
        let dir = own_dir("host-audit-torn");
        let clock = TestClock::new(123);
        let (state, _) = HostState::open(&dir, &clock).unwrap();
        let limits = AuditLimits::default();
        let mut log = AuditLog::open(&dir, &state, &clock, limits).unwrap();
        log.begin_mutation(&state, &clock, event("one"), MutationPolicy::Privileged)
            .unwrap();
        let first = state.audit_tail().unwrap().unwrap();
        drop(log);
        let file = dir.join(ACTIVE);
        fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap()
            .write_all(b"{\"torn")
            .unwrap();
        let mut log = AuditLog::open(&dir, &state, &clock, limits).unwrap();
        assert!(log.take_truncated_report());
        assert!(!log.take_truncated_report());
        let data = fs::read_to_string(file).unwrap();
        let lines: Vec<_> = data.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[1], "{\"torn");
        let repaired: AuditRecord = serde_json::from_str(lines[2]).unwrap();
        assert_eq!(repaired.outcome, AuditOutcome::Truncated);
        assert_eq!(repaired.prev_hash, first.1);
        assert_eq!(state.audit_tail().unwrap(), Some((2, repaired.hash)));
        drop(log);
        let mut log = AuditLog::open(&dir, &state, &clock, limits).unwrap();
        assert!(!log.take_truncated_report());
    }

    #[test]
    fn interrupted_truncation_marker_recovers_the_whole_fragment_once() {
        let dir = own_dir("host-audit-interrupted-marker");
        let clock = TestClock::new(123);
        let (state, _) = HostState::open(&dir, &clock).unwrap();
        let limits = AuditLimits::default();
        let mut log = AuditLog::open(&dir, &state, &clock, limits).unwrap();
        log.begin_mutation(&state, &clock, event("one"), MutationPolicy::Privileged)
            .unwrap();
        drop(log);
        let file = dir.join(ACTIVE);
        let fragment = b"garbage\npartial";
        OpenOptions::new().append(true).open(&file).unwrap().write_all(fragment).unwrap();
        let original = fs::read(&file).unwrap();

        let mut log = AuditLog::open(&dir, &state, &clock, limits).unwrap();
        assert!(log.take_truncated_report());
        assert!(!log.take_truncated_report());
        drop(log);
        let mut log = AuditLog::open(&dir, &state, &clock, limits).unwrap();
        assert!(!log.take_truncated_report());
        let repaired = fs::read(&file).unwrap();
        assert!(repaired.starts_with(&original));
        let marker: AuditRecord = serde_json::from_slice(&repaired[original.len() + 1..]).unwrap();
        assert_eq!(marker.fragment_sha256, Some(sha256_hex(fragment)));
    }

    #[test]
    fn synced_truncation_is_reported_when_its_sqlite_checkpoint_write_fails() {
        let dir = own_dir("host-audit-truncation-checkpoint-failure");
        let clock = TestClock::new(123);
        let (state, _) = HostState::open(&dir, &clock).unwrap();
        let limits = AuditLimits {
            rotate_bytes: 1,
            keep_files: 1,
            ..AuditLimits::default()
        };
        let mut log = AuditLog::open(&dir, &state, &clock, limits).unwrap();
        log.begin_mutation(&state, &clock, event("one"), MutationPolicy::Privileged)
            .unwrap();
        // The checkpoint is in the archive after rotation and a failed active-file write.
        log.write_failure = Some(io::ErrorKind::PermissionDenied);
        assert!(log
            .begin_mutation(&state, &clock, event("failed"), MutationPolicy::Privileged)
            .is_err());
        drop(log);
        let first = state.audit_tail().unwrap().unwrap();
        fs::write(dir.join(ACTIVE), b"torn").unwrap();
        state.db.pragma_update(None, "query_only", true).unwrap();

        let mut log = AuditLog::open(&dir, &state, &clock, limits).unwrap();
        assert!(log.take_truncated_report());
        assert!(!log.take_truncated_report());
        assert!(log.checkpoint_dirty);
        assert_eq!(state.audit_tail().unwrap(), Some(first));
        drop(log);
        let mut log = AuditLog::open(&dir, &state, &clock, limits).unwrap();
        assert!(!log.take_truncated_report());
        assert!(log.checkpoint_dirty);
        state.db.pragma_update(None, "query_only", false).unwrap();
        log.begin_mutation(&state, &clock, event("after-recovery"), MutationPolicy::Privileged)
            .unwrap();
        assert!(!log.checkpoint_dirty);
        assert_eq!(state.audit_tail().unwrap(), log.tail);
        assert!(list_archives(&dir).unwrap().is_empty());
        drop(log);
        let mut log = AuditLog::open(&dir, &state, &clock, limits).unwrap();
        assert!(!log.take_truncated_report());
    }

    #[test]
    fn audit_refuses_privileged_mutations_and_replays_each_unrecorded_safety_action() {
        let dir = own_dir("host-audit-safety");
        let clock = TestClock::new(123);
        let (state, _) = HostState::open(&dir, &clock).unwrap();
        let mut log = AuditLog::open(&dir, &state, &clock, AuditLimits::default()).unwrap();
        log.write_failure = Some(io::ErrorKind::PermissionDenied);
        assert_eq!(
            log.begin_mutation(&state, &clock, event("privileged"), MutationPolicy::Privileged)
                .unwrap_err()
                .code,
            ErrorCode::AuditUnavailable
        );
        let actions = [
            SafetyAction::Stop,
            SafetyAction::ForceStop,
            SafetyAction::CancelCountdown,
            SafetyAction::SaveWorld,
            SafetyAction::Kick,
            SafetyAction::Ban,
            SafetyAction::DeleteCache,
            SafetyAction::DeleteOldBackups,
            SafetyAction::SupervisorSafety,
        ];
        for (index, action) in actions.into_iter().enumerate() {
            assert_eq!(
                log.begin_mutation(&state, &clock, event(&index.to_string()), MutationPolicy::Safety(action))
                    .unwrap(),
                StartAudit::Unrecorded
            );
        }
        assert_eq!(state.audit_tail().unwrap(), None);
        log.write_failure = None;
        log.flush(&state).unwrap();
        log.flush(&state).unwrap();
        let rows = active_records(&dir);
        assert_eq!(rows.len(), actions.len());
        for (index, row) in rows.iter().enumerate() {
            assert_eq!(row.outcome, AuditOutcome::Unrecorded);
            assert_eq!(row.event.request_id, Some(index.to_string()));
            assert_eq!(row.utc, "1970-01-01T00:00:00.123Z");
        }
    }

    #[test]
    fn audit_space_reserve_is_allocated_released_for_safety_and_replenished() {
        let dir = own_dir("host-audit-reserve");
        let clock = TestClock::new(123);
        let (state, _) = HostState::open(&dir, &clock).unwrap();
        let mut log = AuditLog::open(&dir, &state, &clock, AuditLimits::default()).unwrap();
        let reserve = dir.join(RESERVE);
        assert_eq!(fs::metadata(&reserve).unwrap().len(), 1024 * 1024);
        log.write_failure = Some(io::ErrorKind::StorageFull);
        assert!(log
            .begin_mutation(&state, &clock, event("privileged"), MutationPolicy::Privileged)
            .is_err());
        assert!(reserve.exists());
        assert_eq!(
            log.begin_mutation(&state, &clock, event("safety"), MutationPolicy::Safety(SafetyAction::Stop))
                .unwrap(),
            StartAudit::Unrecorded
        );
        assert!(!reserve.exists());
        log.write_failure = None;
        log.flush(&state).unwrap();
        assert_eq!(fs::metadata(reserve).unwrap().len(), 1024 * 1024);
    }

    #[cfg(unix)]
    #[test]
    fn audit_active_archive_and_reserve_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = own_dir("host-audit-modes");
        let clock = TestClock::new(123);
        let (state, _) = HostState::open(&dir, &clock).unwrap();
        let limits = AuditLimits {
            rotate_bytes: 1,
            reserve_bytes: 64,
            ..AuditLimits::default()
        };
        let mut log = AuditLog::open(&dir, &state, &clock, limits).unwrap();
        for id in ["one", "two"] {
            log.begin_mutation(&state, &clock, event(id), MutationPolicy::Privileged).unwrap();
        }
        let mut count = 0;
        for entry in fs::read_dir(&*dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_name().to_string_lossy().starts_with("host-audit") {
                assert_eq!(entry.metadata().unwrap().permissions().mode() & 0o777, 0o600);
                count += 1;
            }
        }
        assert_eq!(count, 3);
    }

    #[test]
    fn audit_enforces_per_record_byte_cap() {
        let dir = own_dir("host-audit-record-cap");
        let clock = TestClock::new(123);
        let (state, _) = HostState::open(&dir, &clock).unwrap();
        assert_eq!(AuditLimits::default().max_record_bytes, 64 * 1024);
        let limits = AuditLimits {
            max_record_bytes: 1024,
            ..AuditLimits::default()
        };
        let mut log = AuditLog::open(&dir, &state, &clock, limits).unwrap();
        let mut huge = event("oversized");
        huge.target = Some("x".repeat(1200));
        let err = log.begin_mutation(&state, &clock, huge, MutationPolicy::Privileged).unwrap_err();
        assert_eq!(err.code, ErrorCode::AuditUnavailable);
        assert!(!dir.join(ACTIVE).exists());
        // A normal record within the cap still succeeds.
        assert_eq!(
            log.begin_mutation(&state, &clock, event("ok"), MutationPolicy::Privileged).unwrap(),
            StartAudit::Recorded
        );
        assert_eq!(active_records(&dir).len(), 1);
    }

    #[test]
    fn pending_unrecorded_safety_markers_survive_restart_and_replay_once() {
        let dir = own_dir("host-audit-pending-restart");
        let clock = TestClock::new(500);
        let (state, _) = HostState::open(&dir, &clock).unwrap();
        let limits = AuditLimits::default();
        let mut log = AuditLog::open(&dir, &state, &clock, limits).unwrap();
        log.write_failure = Some(io::ErrorKind::PermissionDenied);
        assert_eq!(
            log.begin_mutation(&state, &clock, event("safety-stop"), MutationPolicy::Safety(SafetyAction::Stop))
                .unwrap(),
            StartAudit::Unrecorded
        );
        drop((log, state));

        // Restart once the audit file is writable again: the persisted unrecorded marker is recovered and replayed.
        let (state, _) = HostState::open(&dir, &clock).unwrap();
        let mut log = AuditLog::open(&dir, &state, &clock, limits).unwrap();
        log.flush(&state).unwrap();
        let records = active_records(&dir);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].outcome, AuditOutcome::Unrecorded);
        assert_eq!(records[0].event.operation, "stop");
        assert_eq!(records[0].event.request_id.as_deref(), Some("safety-stop"));
        drop((log, state));

        // A second restart must not duplicate the replayed marker.
        let (state, _) = HostState::open(&dir, &clock).unwrap();
        let _log = AuditLog::open(&dir, &state, &clock, limits).unwrap();
        assert_eq!(active_records(&dir).len(), 1);
    }

    #[test]
    fn denied_counter_counts_per_address_and_minute_in_separate_log() {
        let dir = own_dir("host-denied-counter");
        let clock = TestClock::new(60_000);
        let mut counter = DeniedCounter::new(&dir);
        assert_eq!(counter.record("127.0.0.1", &clock).unwrap(), 1);
        assert_eq!(counter.record("127.0.0.1", &clock).unwrap(), 2);
        assert_eq!(counter.record("10.0.0.5", &clock).unwrap(), 1);
        assert_eq!(counter.count("127.0.0.1", &clock), 2);
        assert_eq!(counter.count("10.0.0.5", &clock), 1);

        // Next minute resets per-address counters.
        clock.set(120_000);
        assert_eq!(counter.count("127.0.0.1", &clock), 0);
        assert_eq!(counter.record("127.0.0.1", &clock).unwrap(), 1);

        let text = fs::read_to_string(dir.join(DENIED_LOG)).unwrap();
        let lines: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0]["minute"], "1970-01-01T00:01Z");
        assert_eq!(lines[0]["address"], "127.0.0.1");
        assert_eq!(lines[0]["count"], 1);
        assert_eq!(lines[1]["count"], 2);
        assert_eq!(lines[2]["address"], "10.0.0.5");
        assert_eq!(lines[3]["minute"], "1970-01-01T00:02Z");
        assert_eq!(lines[3]["count"], 1);
        assert!(!dir.join(ACTIVE).exists());
    }
}
