//! Host API backup, restore, undo-restore, wipe, and player search routes.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{mpsc, Arc},
    time::{Duration, UNIX_EPOCH},
};

use chrono::{DateTime, Local, SecondsFormat, TimeZone, Timelike, Utc};
use serde_json::{json, Value};

use crate::{
    backup::{self, Pick, Retention},
    config::Server,
    engine::{lock, BackupKind, Engine, Live, State},
};

use super::{
    super::{
        audit::{AuditEvent, AuditOutcome, MutationPolicy, SafetyAction},
        canonical_digest,
        error::ErrorCode,
        jobs::JobState,
    },
    error, identity, invalid_field, job_reply, profiles, stops, validate_host_path_arg, ApiFailure, ApiState, Caller, HostApi, Input,
    Result, ACCEPTED, OK,
};

const MAX_SEARCH_QUERY_BYTES: usize = 128;
const MAX_SEARCH_RESULTS: usize = 500;
const SEARCH_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BACKUP_NAME_BYTES: usize = 255;
const MAX_TARGET_FILE_BYTES: usize = 512;

#[cfg(test)]
type RestoreHook = Box<dyn FnOnce() + Send + 'static>;

#[cfg(test)]
static RESTORE_TEST_HOOK: std::sync::Mutex<Option<RestoreHook>> = std::sync::Mutex::new(None);

pub(super) enum TrackedWork {
    /// Work that sends `true` on `done` when it succeeds and `false` when it fails, or drops the sender: a
    /// backup, or a background copy, move or install deletion.
    Reported {
        done: mpsc::Receiver<bool>,
    },
    Restore {
        handle: crate::engine::restore::RestoreHandle,
    },
}

pub(super) struct TrackedJob {
    work: TrackedWork,
    event: AuditEvent,
    outcome: Option<JobState>,
}

impl TrackedJob {
    /// A job for `event` that ends with what is sent on `done`.
    pub(super) fn reported(done: mpsc::Receiver<bool>, event: AuditEvent) -> Self {
        Self {
            work: TrackedWork::Reported { done },
            event,
            outcome: None,
        }
    }

    fn observe(&self, _engine: &Engine) -> Option<JobState> {
        match &self.work {
            TrackedWork::Reported { done } => match done.try_recv() {
                Ok(true) => Some(JobState::Succeeded),
                Ok(false) | Err(mpsc::TryRecvError::Disconnected) => Some(JobState::Failed),
                Err(mpsc::TryRecvError::Empty) => None,
            },
            TrackedWork::Restore { handle } => handle
                .try_result()
                .map(|res| if res.is_ok() { JobState::Succeeded } else { JobState::Failed }),
        }
    }
}

impl ApiState {
    pub(super) fn refresh_backup_jobs(&mut self, engine: &Engine, clock: &dyn super::super::Clock) -> Result<()> {
        let mut result = Ok(());
        let mut index = 0;
        while index < self.backup_jobs.len() {
            let observed = self.backup_jobs[index].outcome.or_else(|| self.backup_jobs[index].observe(engine));
            self.backup_jobs[index].outcome = observed;
            let Some(outcome) = observed else {
                index += 1;
                continue;
            };
            let job_id = self.backup_jobs[index].event.job_id.clone();
            let transitioned = match job_id.as_deref() {
                Some(id) => self.finish_job(id, outcome, clock),
                None => Ok(()),
            };
            match transitioned {
                Ok(()) => {
                    let finished = self.backup_jobs.swap_remove(index);
                    self.audit_result(clock, &finished.event, stops::audit_outcome(outcome));
                }
                Err(why) => {
                    result = Err(why);
                    index += 1;
                }
            }
        }
        result
    }
}

impl HostApi<'_> {
    fn host_time_info(&self) -> Result<(String, i32, String)> {
        let now_ms = self.clock.now_ms();
        let local = Local
            .timestamp_millis_opt(now_ms)
            .single()
            .ok_or_else(|| error(ErrorCode::StateUnavailable, "Host time cannot be represented"))?;
        let utc = DateTime::from_timestamp_millis(now_ms)
            .ok_or_else(|| error(ErrorCode::StateUnavailable, "Host time cannot be represented"))?
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        let zone = identity::zone()?;
        Ok((zone, local.offset().local_minus_utc(), utc))
    }

    pub(super) fn list_backups(&self, engine: &Engine, id: &str) -> Result<(u16, Value)> {
        let id = crate::web::decoded(id);
        let (index, _) = profiles::find(engine, &id)?;
        let server = engine
            .backup_profile(index, &id)
            .map_err(|why| error(ErrorCode::OperationRefused, why))?;
        let (zone, offset, host_time_utc) = self.host_time_info()?;
        let targets = engine.restore_targets(&server);
        let can_undo = backup::can_undo(&targets);
        let base = backup::listing_base(&server);
        let mut complete = !base.as_os_str().is_empty();
        let archives = if complete {
            backup::list_sized_reporting(&server.backups_dir(), base, |_| complete = false)
        } else {
            Vec::new()
        };
        let backups: Vec<Value> = archives
            .into_iter()
            .map(|(path, when, size)| {
                let file_name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
                let manual = backup::is_manual(&path);
                let incomplete = backup::is_incomplete(&path, &server.map);
                let map = archive_map_name(&file_name);
                let (verified, owner, owner_endpoint) = match backup::archive_owner(&path) {
                    Ok(Some(endpoint)) => (
                        !incomplete,
                        if endpoint == server.endpoint {
                            "this_server"
                        } else {
                            "different_server"
                        },
                        Some(endpoint),
                    ),
                    Ok(None) => (!incomplete, "unknown", None),
                    Err(_) => (false, "unreadable", None),
                };
                json!({
                    "fileName": file_name,
                    "utc": when.with_timezone(&Utc).to_rfc3339_opts(SecondsFormat::Secs, true),
                    "sizeBytes": size,
                    "map": map,
                    "kind": if manual { "manual" } else { "timed" },
                    "full": manual,
                    "incomplete": incomplete,
                    "verified": verified,
                    "owner": owner,
                    "ownerEndpoint": owner_endpoint,
                })
            })
            .collect();
        let backing_up = engine.live().get(index).is_none_or(|live| live.backing_up);
        Ok((
            OK,
            json!({
                "profileId": id,
                "listingComplete": complete,
                "backupBusy": backing_up || engine.restore_running(Some(&id)),
                "zoneName": zone,
                "utcOffsetSeconds": offset,
                "hostTimeUtc": host_time_utc,
                "canUndoRestore": can_undo,
                "backups": backups,
            }),
        ))
    }

    pub(super) fn create_backup(&self, engine: &Arc<Engine>, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "kind"], &[])?;
        let kind_str = input.text("kind")?;
        let kind = match kind_str {
            "manual" => BackupKind::Manual,
            "full" => BackupKind::Full,
            _ => return Err(invalid_field("kind", "Kind must be \"manual\" or \"full\"")),
        };
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, request_recorded| {
            let (index, name) = profiles::find(engine, &id)?;
            let _server = engine
                .backup_profile(index, &id)
                .map_err(|why| error(ErrorCode::OperationRefused, why))?;

            event.operation = "backup_create".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(name);
            event.target = Some(kind_str.into());

            let (job_id, unrecorded) = {
                let mut state = lock(&self.state);
                self.start_job(&mut state, event, policy, precreated_job, request_recorded, false)?
            };
            let requested = Local::now();
            let (done_tx, done_rx) = mpsc::channel();
            if let Err(why) = engine.backup_as_at(index, Some(&id), kind, requested, Some(done_tx)) {
                let mut state = lock(&self.state);
                let clock = self.clock.as_ref();
                if let Some(ref jid) = event.job_id {
                    let _ = state.transition(jid, JobState::Failed, clock);
                }
                state.audit_result(clock, event, AuditOutcome::Failed);
                return Err(ApiFailure::from(error(ErrorCode::OperationRefused, why)));
            }
            lock(&self.state).backup_jobs.push(TrackedJob::reported(done_rx, event.clone()));
            Ok(job_reply(json!({"kind": kind_str}), job_id.as_deref(), unrecorded))
        })
    }

    pub(super) fn search_backups(&self, engine: &Arc<Engine>, id: &str, body: &str) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "query"], &["limit"])?;
        self.check_host(&input)?;
        let raw_query = input.text("query")?;
        if raw_query.contains('\0') {
            return Err(invalid_field("query", "Query must not contain NUL bytes"));
        }
        let query = raw_query.trim();
        if query.is_empty() || query.len() > MAX_SEARCH_QUERY_BYTES {
            return Err(invalid_field("query", "Query must be between 1 and 128 non-whitespace bytes"));
        }
        let limit = match input.0.get("limit") {
            Some(value) => value
                .as_u64()
                .filter(|&n| (1..=MAX_SEARCH_RESULTS as u64).contains(&n))
                .ok_or_else(|| invalid_field("limit", "Limit must be a whole number from 1 to 500"))? as usize,
            None => MAX_SEARCH_RESULTS,
        };
        let id = crate::web::decoded(id);
        let _ = profiles::find(engine, &id)?;
        let (zone, offset, host_time_utc) = self.host_time_info()?;
        let search = engine
            .search_backups(&id, query)
            .map_err(|why| error(ErrorCode::OperationRefused, why))?;
        let found = match search.recv_timeout(SEARCH_TIMEOUT) {
            Ok(found) => found,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                search.cancel();
                return Err(error(
                    ErrorCode::OperationRefused,
                    "Backup player search timed out before completing",
                ));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(error(ErrorCode::OperationRefused, "Backup player search stopped unexpectedly"));
            }
        };
        let truncated = found.cut_short || found.found.len() > limit;
        let results: Vec<Value> = found
            .found
            .into_iter()
            .take(limit)
            .map(|item| {
                let backup_file_name = item
                    .backup
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                json!({
                    "backupFileName": backup_file_name,
                    "utc": item.when.with_timezone(&Utc).to_rfc3339_opts(SecondsFormat::Secs, true),
                    "file": item.file,
                    "sizeBytes": item.size,
                    "who": item.who,
                })
            })
            .collect();
        Ok((
            OK,
            json!({
                "profileId": id,
                "query": query,
                "zoneName": zone,
                "utcOffsetSeconds": offset,
                "hostTimeUtc": host_time_utc,
                "results": results,
                "unreadableArchives": found.unreadable,
                "truncated": truncated,
            }),
        ))
    }

    pub(super) fn preview_restore(&self, engine: &Engine, id: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "backupFileName", "scope"], &["file", "allowOtherOwner"])?;
        self.check_host(&input)?;
        let backup_file_name = validate_backup_filename(input.text("backupFileName")?)?;
        let scope = input.text("scope")?;
        let file = input.0.get("file").map(|_| input.text("file")).transpose()?;
        let allow_other = optional_bool(&input, "allowOtherOwner")?;
        #[cfg(target_os = "linux")]
        check_restore_permissions(caller, &parse_restore_pick(scope, file)?, allow_other)?;
        let id = crate::web::decoded(id);
        let snap = self.restore_snapshot(engine, &id, backup_file_name, scope, file, allow_other)?;
        let plan = lock(&self.plans).preview(
            &caller.id,
            &self.host_id,
            "backup_restore",
            snap.targets,
            snap.revisions,
            snap.warnings,
        );
        Ok((OK, json!({"plan": plan})))
    }

    pub(super) fn execute_restore(&self, engine: &Arc<Engine>, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "planId"], &[])?;
        let plan_id = input.text("planId")?;
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, request_recorded| {
            let preview = lock(&self.plans).claim(plan_id, &caller.id, &self.host_id, "backup_restore")?;
            if preview.targets["profileId"].as_str() != Some(id.as_str()) {
                return Err(error(ErrorCode::PlanStale, "Plan targets a different profile").into());
            }
            let backup_file_name = preview.targets["backupFileName"]
                .as_str()
                .ok_or_else(|| error(ErrorCode::PlanStale, "Plan is missing backupFileName"))?
                .to_owned();
            let scope = preview.targets["scope"]
                .as_str()
                .ok_or_else(|| error(ErrorCode::PlanStale, "Plan is missing scope"))?
                .to_owned();
            let file = preview.targets["file"].as_str().map(str::to_owned);
            let allow_other = preview.targets["allowOtherOwner"].as_bool().unwrap_or(false);
            #[cfg(target_os = "linux")]
            check_restore_permissions(caller, &parse_restore_pick(&scope, file.as_deref())?, allow_other)?;
            let snap = self
                .restore_snapshot(engine, &id, &backup_file_name, &scope, file.as_deref(), allow_other)
                .map_err(|why| error(ErrorCode::PlanStale, why.message))?;
            if snap.targets != preview.targets || snap.revisions != preview.revisions {
                return Err(error(
                    ErrorCode::PlanStale,
                    "The backup, profile settings, or running state changed since preview",
                )
                .into());
            }
            let (archive_path, pick, revisions) = (snap.archive_path, snap.pick, preview.revisions);
            let (_, name) = profiles::find(engine, &id)?;
            event.operation = "backup_restore".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(name);
            event.target = Some(backup_file_name.clone());
            event.revisions = revisions;

            let (job_id, unrecorded) = {
                let mut state = lock(&self.state);
                self.start_job(&mut state, event, policy, precreated_job, request_recorded, false)?
            };
            let started = start_restore_job(engine, &id, archive_path, pick, allow_other);
            let handle = match started {
                Ok(handle) => handle,
                Err(why) => {
                    let mut state = lock(&self.state);
                    let clock = self.clock.as_ref();
                    if let Some(ref jid) = event.job_id {
                        let _ = state.transition(jid, JobState::Failed, clock);
                    }
                    state.audit_result(clock, event, AuditOutcome::Failed);
                    return Err(ApiFailure::from(error(ErrorCode::OperationRefused, why)));
                }
            };
            lock(&self.state).backup_jobs.push(TrackedJob {
                work: TrackedWork::Restore { handle },
                event: event.clone(),
                outcome: None,
            });
            Ok(job_reply(
                json!({"backupFileName": backup_file_name, "scope": scope}),
                job_id.as_deref(),
                unrecorded,
            ))
        })
    }

    pub(super) fn preview_undo_restore(&self, engine: &Engine, id: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId"], &[])?;
        self.check_host(&input)?;
        let id = crate::web::decoded(id);
        let (targets, revisions, warnings) = self.undo_snapshot(engine, &id, caller)?;
        let plan = lock(&self.plans).preview(&caller.id, &self.host_id, "backup_undo_restore", targets, revisions, warnings);
        Ok((OK, json!({"plan": plan})))
    }

    pub(super) fn execute_undo_restore(
        &self,
        engine: &Arc<Engine>,
        id: &str,
        path: &str,
        body: &str,
        caller: &Caller,
    ) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "planId"], &[])?;
        let plan_id = input.text("planId")?;
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, request_recorded| {
            let preview = lock(&self.plans).claim(plan_id, &caller.id, &self.host_id, "backup_undo_restore")?;
            if preview.targets["profileId"].as_str() != Some(id.as_str()) {
                return Err(error(ErrorCode::PlanStale, "Plan targets a different profile").into());
            }
            let (targets, current_revisions, _) = self.undo_snapshot(engine, &id, caller).map_err(|why| {
                if why.code == ErrorCode::PermissionRequired {
                    why
                } else {
                    error(ErrorCode::PlanStale, why.message)
                }
            })?;
            if targets != preview.targets || current_revisions != preview.revisions {
                return Err(error(
                    ErrorCode::PlanStale,
                    "The undo archive, profile settings, or running state changed since preview",
                )
                .into());
            }
            let revisions = preview.revisions;
            let (_, name) = profiles::find(engine, &id)?;
            event.operation = "backup_undo_restore".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(name);
            event.target = Some(plan_id.into());
            event.revisions = revisions;

            let (job_id, unrecorded) = {
                let mut state = lock(&self.state);
                self.start_job(&mut state, event, policy, precreated_job, request_recorded, false)?
            };
            let handle = match engine.start_undo_restore(&id) {
                Ok(handle) => handle,
                Err(why) => {
                    let mut state = lock(&self.state);
                    let clock = self.clock.as_ref();
                    if let Some(ref jid) = event.job_id {
                        let _ = state.transition(jid, JobState::Failed, clock);
                    }
                    state.audit_result(clock, event, AuditOutcome::Failed);
                    return Err(ApiFailure::from(error(ErrorCode::OperationRefused, why)));
                }
            };
            lock(&self.state).backup_jobs.push(TrackedJob {
                work: TrackedWork::Restore { handle },
                event: event.clone(),
                outcome: None,
            });
            Ok(job_reply(json!({}), job_id.as_deref(), unrecorded))
        })
    }

    pub(super) fn preview_wipe(&self, engine: &Engine, id: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId"], &[])?;
        self.check_host(&input)?;
        let id = crate::web::decoded(id);
        let snap = self.wipe_snapshot(engine, &id)?;
        let plan = lock(&self.plans).preview(&caller.id, &self.host_id, "wipe", snap.targets, snap.revisions, snap.warnings);
        Ok((OK, json!({"plan": plan})))
    }

    pub(super) fn execute_wipe(&self, engine: &Engine, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "planId"], &[])?;
        let plan_id = input.text("planId")?;
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, request_recorded| {
            let preview = lock(&self.plans).claim(plan_id, &caller.id, &self.host_id, "wipe")?;
            if preview.targets["profileId"].as_str() != Some(id.as_str()) {
                return Err(error(ErrorCode::PlanStale, "Plan targets a different profile").into());
            }
            let snap = self
                .wipe_snapshot(engine, &id)
                .map_err(|why| error(ErrorCode::PlanStale, why.message))?;
            if snap.targets != preview.targets || snap.revisions != preview.revisions {
                return Err(error(
                    ErrorCode::PlanStale,
                    "The saves, profile settings, or running state changed since preview",
                )
                .into());
            }
            let (index, expected, revisions) = (snap.index, snap.server, preview.revisions);
            event.operation = "wipe".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(expected.name.clone());
            event.target = Some(plan_id.into());
            event.revisions = revisions;
            self.run_job(event, policy, precreated_job, request_recorded, || {
                engine
                    .wipe_as(index, &expected, false)
                    .map_err(|why| error(ErrorCode::OperationRefused, why))?;
                Ok(json!({"result": "wiped", "backupKept": true}))
            })
            .map_err(ApiFailure::from)
        })
    }

    pub(super) fn preview_prune(&self, engine: &Engine, id: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId"], &[])?;
        self.check_host(&input)?;
        let id = crate::web::decoded(id);
        let snap = self.prune_snapshot(engine, &id)?;
        let plan = lock(&self.plans).preview(
            &caller.id,
            &self.host_id,
            "backup_prune",
            snap.targets,
            snap.revisions,
            snap.warnings,
        );
        Ok((OK, json!({"plan": plan})))
    }

    pub(super) fn execute_prune(
        &self,
        engine: &Engine,
        id: &str,
        path: &str,
        body: &str,
        caller: &Caller,
        unavailable: Option<&super::super::error::HostError>,
    ) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "planId"], &[])?;
        let plan_id = input.text("planId")?;
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Safety(SafetyAction::DeleteOldBackups);
        let work = |event: &mut AuditEvent, precreated_job: Option<String>, request_recorded: bool| {
            let preview = lock(&self.plans).claim(plan_id, &caller.id, &self.host_id, "backup_prune")?;
            if preview.targets["profileId"].as_str() != Some(id.as_str()) {
                return Err(error(ErrorCode::PlanStale, "Plan targets a different profile").into());
            }
            let snap = self
                .prune_snapshot(engine, &id)
                .map_err(|why| error(ErrorCode::PlanStale, why.message))?;
            if snap.targets != preview.targets || snap.revisions != preview.revisions {
                return Err(error(
                    ErrorCode::PlanStale,
                    "The backup folder, retention settings, or running state changed since preview",
                )
                .into());
            }
            let revisions = preview.revisions;
            event.operation = "delete_old_backups".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(snap.server.name.clone());
            event.target = Some(plan_id.into());
            event.revisions = revisions;
            self.run_job(event, policy, precreated_job, request_recorded, || {
                if snap.delete_files.is_empty() {
                    return Ok(json!({"deletedCount": 0, "freedBytes": 0, "deletedFiles": []}));
                }
                let Some(newest) = snap.newest_whole.as_deref() else {
                    return Ok(json!({"deletedCount": 0, "freedBytes": 0, "deletedFiles": []}));
                };
                let folder = snap.server.backups_dir();
                let mut deleted_names = Vec::new();
                let mut freed_bytes = 0u64;
                for (name, size) in &snap.delete_files {
                    let target = folder.join(name);
                    if target == newest || backup::is_manual(&target) {
                        continue;
                    }
                    if crate::paths::ensure_inside(&target, &folder).is_err() {
                        continue;
                    }
                    let Ok(meta) = fs::symlink_metadata(&target) else {
                        continue;
                    };
                    if meta.file_type().is_symlink() || crate::paths::is_reparse(&meta) || !meta.is_file() {
                        continue;
                    }
                    if backup::archive_owner(&target).ok().flatten().as_deref() != Some(snap.server.endpoint.as_str()) {
                        continue;
                    }
                    if let Err(why) = fs::remove_file(&target) {
                        return Err(error(ErrorCode::OperationRefused, format!("Could not delete backup {name}: {why}")));
                    }
                    deleted_names.push(name.as_str());
                    freed_bytes = freed_bytes.saturating_add(*size);
                }
                Ok(json!({
                    "deletedCount": deleted_names.len(),
                    "freedBytes": freed_bytes,
                    "deletedFiles": deleted_names,
                }))
            })
            .map_err(ApiFailure::from)
        };
        if let Some(why) = unavailable {
            self.check_host(&input)?;
            let mut event = self.request_event(input.request_id()?, caller);
            log::error!("Host state unavailable for backup prune: {why}");
            return match work(&mut event, None, false) {
                Ok(value) => Ok((ACCEPTED, value)),
                Err(failure) => Ok(failure.into_reply()),
            };
        }
        self.mutate_with_job(engine, &input, caller, path, policy, work)
    }

    fn restore_snapshot(
        &self,
        engine: &Engine,
        id: &str,
        backup_file_name: &str,
        scope: &str,
        file: Option<&str>,
        allow_other: bool,
    ) -> Result<RestoreSnapshot> {
        let pick = parse_restore_pick(scope, file)?;
        let allow_running = matches!(&pick, Pick::One(target) if crate::engine::restore::safe_while_running(target));
        let (index, server, state, players, run_digest, backing_up) = profile_live_snapshot(engine, id)?;
        if state != State::Stopped && !allow_running {
            return Err(error(ErrorCode::OperationRefused, "Stop the server before restoring"));
        }
        if backing_up || engine.restore_running(Some(id)) {
            return Err(error(
                ErrorCode::OperationRefused,
                "Wait for the current backup or restore task to finish",
            ));
        }
        let active_profile = engine
            .backup_profile(index, id)
            .map_err(|why| error(ErrorCode::OperationRefused, why))?;
        let backups_dir = active_profile.backups_dir();
        let archive_path = resolve_archive_in_dir(&backups_dir, backup_file_name)?;
        let meta = fs::symlink_metadata(&archive_path)
            .map_err(|why| error(ErrorCode::OperationRefused, format!("Backup archive is unavailable: {why}")))?;
        if !meta.is_file() || meta.is_symlink() || crate::paths::is_reparse(&meta) {
            return Err(error(ErrorCode::OperationRefused, "Backup archive is not a regular file"));
        }
        let owner = backup::archive_owner(&archive_path)
            .map_err(|why| error(ErrorCode::OperationRefused, format!("Backup archive could not be read: {why}")))?;
        if owner.as_deref() != Some(id) && !allow_other {
            return Err(error(
                ErrorCode::OperationRefused,
                "This backup was made by another server or has no recorded owner. Set allowOtherOwner to true to confirm.",
            )
            .with_fields(["allowOtherOwner"]));
        }
        let entries = backup::entries(&archive_path).map_err(|why| {
            error(
                ErrorCode::OperationRefused,
                format!("Backup archive entries could not be read: {why}"),
            )
        })?;
        let mut components = backup::components(entries.iter().map(String::as_str));
        if entries.iter().any(|name| name == backup::SETTINGS_FILE) {
            components.insert("server setup");
        }
        let mut matched: Vec<String> = entries.into_iter().filter(|name| backup::would_restore(name, &pick)).collect();
        matched.sort();
        let has_mods = matches!(pick, Pick::ModData)
            && backup::mod_list(&archive_path)
                .map_err(|why| error(ErrorCode::OperationRefused, format!("Saved mod list could not be read: {why}")))?
                .is_some();
        if matched.is_empty() && !has_mods {
            return Err(error(
                ErrorCode::OperationRefused,
                "Nothing in the backup matched the selected restore",
            ));
        }
        let size = meta.len();
        let modified_nanos = modified_nanos(&meta);
        let targets = json!({
            "profileId": id,
            "name": server.name,
            "state": state.label().to_ascii_lowercase(),
            "playersOnline": players,
            "backupFileName": backup_file_name,
            "scope": scope,
            "file": file,
            "allowOtherOwner": allow_other,
            "ownerEndpoint": owner,
            "matchedFiles": matched,
            "optionalComponents": components,
            "sizeBytes": size,
            "backup": "last-restore-undo",
        });
        let mut revisions = profiles::revisions(&self.revision_key, &server);
        revisions.insert("run".into(), run_digest);
        revisions.insert(
            "archive".into(),
            canonical_digest(&json!([archive_path.to_string_lossy(), size, modified_nanos, owner, matched,])),
        );
        let mut warnings = vec!["Files replaced by this restore are saved to the profile undo snapshot before overwriting".into()];
        if backup::is_incomplete(&archive_path, &server.map) {
            warnings.push("This backup is incomplete. Some files were unavailable when it was made.".into());
        }
        if matched.iter().any(|name| backup::is_user_settings(name)) {
            warnings.push("Settings restore keeps this server's passwords, including when restoring an older ZIP.".into());
        }
        if allow_other && owner.as_deref() != Some(id) {
            warnings.push("Cross-owner backup restore explicitly confirmed with allowOtherOwner".into());
        }
        if matches!(pick, Pick::ModData) {
            warnings.push("Undo cannot revert changes to the profile's mod list".into());
        }
        if players > 0 {
            warnings.push("Players are currently online".into());
        }
        Ok(RestoreSnapshot {
            archive_path,
            pick,
            targets,
            revisions,
            warnings,
        })
    }

    fn undo_snapshot(&self, engine: &Engine, id: &str, _caller: &Caller) -> Result<(Value, BTreeMap<String, String>, Vec<String>)> {
        let (_, server, state, players, run_digest, backing_up) = profile_live_snapshot(engine, id)?;
        if state != State::Stopped {
            return Err(error(ErrorCode::OperationRefused, "Stop the server before undoing a restore"));
        }
        if backing_up || engine.restore_running(Some(id)) {
            return Err(error(
                ErrorCode::OperationRefused,
                "Wait for the current backup or restore task to finish",
            ));
        }
        let restore_targets = engine.restore_targets(&server);
        let Some(undo_path) = restore_targets.found_undo() else {
            return Err(error(ErrorCode::OperationRefused, "There is no restore to undo for this profile"));
        };
        let undo_identity = restore_targets
            .undo_identity()
            .map_err(|why| error(ErrorCode::OperationRefused, format!("Undo archive could not be read: {why}")))?;
        let meta = fs::symlink_metadata(&undo_path)
            .map_err(|why| error(ErrorCode::OperationRefused, format!("Undo archive could not be inspected: {why}")))?;
        if meta.file_type().is_symlink() || crate::paths::is_reparse(&meta) || !meta.is_file() {
            return Err(error(ErrorCode::OperationRefused, "Undo archive must be a regular file"));
        }
        let undo_file = undo_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let size = meta.len();
        let has_note = restore_targets.queue_note().is_file();
        #[cfg(target_os = "linux")]
        {
            use super::operators::Set;
            if !(_caller.allows(Set::Host) && _caller.allows(Set::Configure) && _caller.allows(Set::Credentials))
                && backup::undo_touches_tree(&restore_targets, &restore_targets.staged_settings())
            {
                check_restore_permissions(_caller, &Pick::ServerSetup, false)?;
            }
            if !(_caller.allows(Set::Configure) && _caller.allows(Set::Credentials))
                && (has_note || backup::undo_touches_tree(&restore_targets, &server.ini_dir()))
            {
                check_restore_permissions(_caller, &Pick::Settings, false)?;
            }
            if !_caller.allows(Set::Configure) && backup::undo_touches_tree(&restore_targets, &server.save_games_dir()) {
                check_restore_permissions(_caller, &Pick::ModData, false)?;
            }
        }
        let targets = json!({
            "profileId": id,
            "name": server.name,
            "state": state.label().to_ascii_lowercase(),
            "playersOnline": players,
            "undoFile": undo_file,
            "sizeBytes": size,
            "hasQueuedEditsNote": has_note,
            "backup": null,
        });
        let mut revisions = profiles::revisions(&self.revision_key, &server);
        revisions.insert("run".into(), run_digest);
        revisions.insert(
            "undo".into(),
            canonical_digest(&json!([
                undo_path.to_string_lossy(),
                undo_identity,
                size,
                modified_nanos(&meta),
                has_note,
            ])),
        );
        let warnings = vec![
            "Undoing the last restore overwrites the restored files with the snapshot captured before that restore".into(),
            "This undo snapshot can only be used once".into(),
        ];
        Ok((targets, revisions, warnings))
    }

    fn wipe_snapshot(&self, engine: &Engine, id: &str) -> Result<WipeSnapshot> {
        let (index, server, state, players, run_digest, backing_up) = profile_live_snapshot(engine, id)?;
        if state != State::Stopped {
            return Err(error(ErrorCode::OperationRefused, "Stop the server before wiping"));
        }
        if backing_up || engine.restore_running(Some(id)) {
            return Err(error(
                ErrorCode::OperationRefused,
                "Wait for the current backup or restore task to finish before wiping",
            ));
        }
        if !Path::new(&server.folder).is_absolute() || !server.safe_map_name() {
            return Err(error(
                ErrorCode::OperationRefused,
                "Choose a valid install folder and map before wiping the server",
            ));
        }
        let saves = server.saves_dir();
        let backups_dir = server.backups_dir();
        let (wipeable_files, size_bytes, world_exists, saves_digest) = inspect_wipe_saves(&saves, &backups_dir, &server.map)
            .map_err(|why| error(ErrorCode::OperationRefused, format!("Could not inspect saves folder: {why}")))?;
        let world_file = format!("{}.ark", server.map);
        let targets = json!({
            "profileId": id,
            "name": server.name,
            "map": server.map,
            "state": state.label().to_ascii_lowercase(),
            "playersOnline": players,
            "savesDir": saves.to_string_lossy(),
            "worldFile": world_file,
            "wipeableFiles": wipeable_files,
            "sizeBytes": size_bytes,
            "backup": {
                "required": wipeable_files > 0,
                "destination": backups_dir.to_string_lossy(),
                "map": server.map,
                "kind": "full_pre_wipe",
            },
        });
        let mut revisions = profiles::revisions(&self.revision_key, &server);
        revisions.insert("run".into(), run_digest);
        revisions.insert("saves".into(), saves_digest);
        let mut warnings =
            vec!["Wiping deletes the server's world and save files after creating and verifying a full pre-wipe backup".into()];
        if wipeable_files > 0 && !world_exists {
            warnings.push("Saved files exist without a world .ark file; wipe will refuse until a world is present".into());
        }
        if players > 0 {
            warnings.push("Players are currently online".into());
        }
        Ok(WipeSnapshot {
            index,
            server,
            targets,
            revisions,
            warnings,
        })
    }

    fn prune_snapshot(&self, engine: &Engine, id: &str) -> Result<PruneSnapshot> {
        let (index, server, state, players, run_digest, _) = profile_live_snapshot(engine, id)?;
        let active_profile = engine
            .backup_profile(index, id)
            .map_err(|why| error(ErrorCode::OperationRefused, why))?;
        let shared = engine.shares_backups(index, &active_profile);
        let folder = active_profile.backups_dir();
        let policy_name = if active_profile.tiered_backups { "tiered" } else { "simple" };

        let mut delete_entries = Vec::new();
        let mut delete_files = Vec::new();
        let mut newest_whole = None;
        let mut kept_count = 0usize;
        let mut warnings = vec!["Manual backups and the newest verified automatic backup are never deleted by prune".into()];

        if let Some(other) = shared {
            warnings.push(format!(
                "Backup folder is shared with {other}; automatic pruning is skipped to protect shared archives"
            ));
        } else {
            let latest = Local::now() + chrono::Duration::minutes(1);
            let candidates: Vec<(PathBuf, DateTime<Local>, u64)> = backup::list_sized(&folder)
                .into_iter()
                .filter(|(path, at, _)| {
                    !backup::is_manual(path)
                        && *at <= latest
                        && path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .and_then(|n| backup::own_file(n, &active_profile.map))
                            .is_some_and(|(_, zip)| zip)
                        && backup::archive_owner(path).ok().flatten().as_deref() == Some(active_profile.endpoint.as_str())
                })
                .collect();
            newest_whole = candidates.first().map(|(path, _, _)| path.clone());
            let delete_set: HashSet<PathBuf> = if active_profile.tiered_backups {
                let retention = Retention {
                    keep_all_hours: active_profile.keep_all_hours,
                    per_day_days: active_profile.per_day_days,
                    per_day: active_profile.per_day,
                    daily_days: active_profile.daily_days,
                };
                let items: Vec<(PathBuf, DateTime<Local>)> = candidates.iter().map(|(p, at, _)| (p.clone(), *at)).collect();
                let mut set = tiered_delete_set(&items, Local::now(), &retention, active_profile.backup_period());
                if let Some(ref newest) = newest_whole {
                    set.remove(newest);
                }
                set
            } else {
                let keep = (active_profile.max_backups as usize).max(1);
                candidates.iter().skip(keep).map(|(p, _, _)| p.clone()).collect()
            };
            kept_count = candidates.len().saturating_sub(delete_set.len());
            for (path, at, size) in candidates {
                if delete_set.contains(&path) {
                    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    delete_files.push((name.clone(), size));
                    delete_entries.push(json!({
                        "fileName": name,
                        "utc": at.with_timezone(&Utc).to_rfc3339_opts(SecondsFormat::Secs, true),
                        "sizeBytes": size,
                    }));
                }
            }
        }
        let size_bytes: u64 = delete_files.iter().map(|(_, size)| *size).sum();
        let targets = json!({
            "profileId": id,
            "name": server.name,
            "state": state.label().to_ascii_lowercase(),
            "playersOnline": players,
            "policy": policy_name,
            "deleteFiles": delete_entries,
            "keptCount": kept_count,
            "sizeBytes": size_bytes,
            "backup": null,
        });
        let mut revisions = profiles::revisions(&self.revision_key, &server);
        revisions.insert("run".into(), run_digest);
        revisions.insert(
            "prune".into(),
            canonical_digest(&json!([
                folder.to_string_lossy(),
                newest_whole.as_ref().map(|p| p.to_string_lossy().into_owned()),
                delete_files,
                kept_count,
            ])),
        );
        Ok(PruneSnapshot {
            server: active_profile,
            newest_whole,
            delete_files,
            targets,
            revisions,
            warnings,
        })
    }
}

struct RestoreSnapshot {
    archive_path: PathBuf,
    pick: Pick,
    targets: Value,
    revisions: BTreeMap<String, String>,
    warnings: Vec<String>,
}

struct WipeSnapshot {
    index: usize,
    server: Server,
    targets: Value,
    revisions: BTreeMap<String, String>,
    warnings: Vec<String>,
}

struct PruneSnapshot {
    server: Server,
    newest_whole: Option<PathBuf>,
    delete_files: Vec<(String, u64)>,
    targets: Value,
    revisions: BTreeMap<String, String>,
    warnings: Vec<String>,
}

fn start_restore_job(
    engine: &Arc<Engine>,
    endpoint: &str,
    archive_path: PathBuf,
    pick: Pick,
    allow_other: bool,
) -> std::result::Result<crate::engine::restore::RestoreHandle, String> {
    #[cfg(test)]
    if let Some(hook) = lock(&RESTORE_TEST_HOOK).take() {
        let endpoint = endpoint.to_owned();
        return engine.start_restore_task(&endpoint, move |engine, server| {
            hook();
            let allow_running = matches!(&pick, Pick::One(file) if crate::engine::restore::safe_while_running(file));
            let held = engine.reserve_restore(&server.endpoint, Some(&pick), allow_running)?;
            backup::restore_owned(&archive_path, &held.targets, &pick, allow_other)
                .map(|count| crate::engine::restore::restored_message(count, false))
                .map_err(|why| format!("Restore failed: {why}"))
        });
    }
    engine.start_restore(endpoint, archive_path, pick, allow_other)
}

fn profile_live_snapshot(engine: &Engine, id: &str) -> Result<(usize, Server, State, usize, String, bool)> {
    let config = engine.config();
    let live = engine.live();
    let (index, (server, entry)) = config
        .servers
        .iter()
        .zip(live.iter())
        .enumerate()
        .find(|(_, (server, _))| !id.is_empty() && server.endpoint == id)
        .ok_or_else(profiles::no_server)?;
    let run = run_digest(entry);
    Ok((index, server.clone(), entry.state, entry.players.len(), run, entry.backing_up))
}

fn run_digest(live: &Live) -> String {
    let process = live.process.as_ref().map(|process| (process.pid(), process.created()));
    canonical_digest(&json!([
        live.state.label(),
        live.run_generation,
        process,
        live.on_loader,
        live.exit_asked,
        live.backing_up,
    ]))
}

fn optional_bool(input: &Input, field: &str) -> Result<bool> {
    match input.0.get(field) {
        None => Ok(false),
        Some(value) => value.as_bool().ok_or_else(|| invalid_field(field, "Expected a boolean")),
    }
}

fn validate_backup_filename(name: &str) -> Result<&str> {
    validate_host_path_arg("backupFileName", name)?;
    if name.is_empty()
        || name.len() > MAX_BACKUP_NAME_BYTES
        || name.contains('\0')
        || name.contains('/')
        || name.contains('\\')
        || name.contains(':')
        || name.contains("..")
        || name == "."
        || !crate::config::single_folder(name)
    {
        return Err(invalid_field(
            "backupFileName",
            "Backup file name must be a single safe archive name without path separators, traversal, or NUL bytes",
        ));
    }
    Ok(name)
}

fn validate_restore_target_file(file: &str) -> Result<&str> {
    validate_host_path_arg("file", file)?;
    if file.is_empty()
        || file.len() > MAX_TARGET_FILE_BYTES
        || file.contains('\0')
        || file.contains('\\')
        || file.contains(':')
        || file.starts_with('/')
        || file.contains("..")
        || file
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return Err(invalid_field(
            "file",
            "Restore file target must be a clean relative archive path without traversal, backslashes, or NUL bytes",
        ));
    }
    Ok(file)
}

// Direct file selection must require the same privileges as the matching restore scope.
// Check again at execution because the operator's permissions can change after a preview.
#[cfg(target_os = "linux")]
fn check_restore_permissions(caller: &Caller, pick: &Pick, allow_other: bool) -> Result<()> {
    use super::operators::Set;
    let includes = |scope: Pick| pick == &scope || matches!(pick, Pick::One(file) if backup::would_restore(file, &scope));
    let setup = includes(Pick::ServerSetup);
    let settings = includes(Pick::Settings) || matches!(pick, Pick::Everything);
    let mods = includes(Pick::ModData) || matches!(pick, Pick::One(file) if file.to_ascii_lowercase().ends_with(".mods"));
    if (setup || settings || mods || allow_other) && !caller.allows(Set::Configure)
        || (setup || allow_other) && !caller.allows(Set::Host)
        || (setup || settings) && !caller.allows(Set::Credentials)
    {
        return Err(error(
            ErrorCode::PermissionRequired,
            "The operator key lacks permission for this restore scope",
        ));
    }
    Ok(())
}

fn parse_restore_pick(scope: &str, file: Option<&str>) -> Result<Pick> {
    if scope == "one" {
        let target = file.ok_or_else(|| invalid_field("file", "Scope \"one\" requires a file target"))?;
        let target = validate_restore_target_file(target)?;
        return Ok(Pick::One(target.to_owned()));
    }
    if file.is_some() {
        return Err(invalid_field("file", "Field \"file\" is only allowed when scope is \"one\""));
    }
    match scope {
        "everything" => Ok(Pick::Everything),
        "world" => Ok(Pick::World),
        "players" => Ok(Pick::Players),
        "profiles" => Ok(Pick::Profiles),
        "tribes" => Ok(Pick::Tribes),
        "tributes" => Ok(Pick::Tributes),
        "settings" => Ok(Pick::Settings),
        "cluster" => Ok(Pick::Cluster),
        "mod_data" => Ok(Pick::ModData),
        "server_setup" => Ok(Pick::ServerSetup),
        _ => Err(invalid_field(
            "scope",
            "Scope must be one of everything, world, players, profiles, tribes, tributes, one, settings, cluster, mod_data, or server_setup",
        )),
    }
}

fn resolve_archive_in_dir(folder: &Path, file_name: &str) -> Result<PathBuf> {
    let found = backup::list_sized(folder)
        .into_iter()
        .map(|(path, _, _)| path)
        .find(|path| path.file_name().is_some_and(|name| name == file_name))
        .ok_or_else(|| error(ErrorCode::BackupNotFound, "Backup archive not found").with_fields(["backupFileName"]))?;
    crate::paths::ensure_inside(&found, folder)
        .map_err(|_| error(ErrorCode::OperationRefused, "Backup archive is outside the backup folder").with_fields(["backupFileName"]))?;
    Ok(found)
}

fn modified_nanos(meta: &fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos())
}

fn archive_map_name(file_name: &str) -> String {
    let stem = file_name
        .strip_suffix("_Manual.zip")
        .or_else(|| file_name.strip_suffix(".zip"))
        .unwrap_or(file_name);
    if stem.len() > 20 {
        let split = stem.len() - 19;
        if stem.as_bytes().get(split - 1) == Some(&b'_') {
            let prefix = &stem[..split - 1];
            return prefix.strip_suffix("_Incomplete").unwrap_or(prefix).to_owned();
        }
    }
    stem.to_owned()
}

fn inspect_wipe_saves(saves: &Path, backups_dir: &Path, map: &str) -> io::Result<(usize, u64, bool, String)> {
    let mut entries = Vec::new();
    let kept_in_saves = backups_dir == saves;
    let dir = match fs::read_dir(saves) {
        Ok(dir) => dir,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok((0, 0, false, canonical_digest(&json!([saves.to_string_lossy(), []]))));
        }
        Err(err) => return Err(err),
    };
    let mut world_exists = false;
    let world_name = format!("{map}.ark");
    for entry in dir {
        let entry = entry?;
        let path = entry.path();
        if kept_in_saves
            && path.file_name().is_some_and(|name| {
                [backup::SETTINGS_FOLDER, backup::PLAYER_FOLDER]
                    .iter()
                    .any(|f| name.eq_ignore_ascii_case(f))
            })
        {
            continue;
        }
        if path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case(&world_name))
        {
            world_exists = true;
        }
        collect_wipeable(saves, &path, &mut entries)?;
    }
    entries.sort();
    let count = entries.len();
    let size_bytes: u64 = entries.iter().map(|(_, size, _)| *size).sum();
    let digest = canonical_digest(&json!([saves.to_string_lossy(), entries]));
    Ok((count, size_bytes, world_exists, digest))
}

fn collect_wipeable(root: &Path, path: &Path, out: &mut Vec<(String, u64, u128)>) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || crate::paths::is_reparse(&meta) {
        return Ok(());
    }
    if meta.is_dir() {
        for entry in fs::read_dir(path)? {
            collect_wipeable(root, &entry?.path(), out)?;
        }
    } else if !backup::is_archive(path) {
        let rel = path.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('\\', "/");
        out.push((rel, meta.len(), modified_nanos(&meta)));
    }
    Ok(())
}

fn tiered_slot(at: DateTime<Local>, per_day: u32) -> u32 {
    let length = 1440.0 / f64::from(per_day.clamp(1, 1440));
    let minutes = f64::from(at.hour() * 60 + at.minute()) + f64::from(at.second()) / 60.0;
    (minutes / length).floor() as u32
}

fn tiered_delete_set(items: &[(PathBuf, DateTime<Local>)], now: DateTime<Local>, r: &Retention, period_minutes: u32) -> HashSet<PathBuf> {
    const CENTURY_DAYS: i64 = 36_500;
    let keep_all = now - chrono::Duration::hours(r.keep_all_hours.clamp(0, CENTURY_DAYS * 24));
    let per_day = keep_all - chrono::Duration::days(r.per_day_days.clamp(0, CENTURY_DAYS));
    let daily = per_day - chrono::Duration::days(r.daily_days.clamp(0, CENTURY_DAYS));
    let mut newest: HashMap<(chrono::NaiveDate, u32), &PathBuf> = HashMap::new();
    let mut keep: HashSet<&PathBuf> = items.first().map(|(path, _)| path).into_iter().collect();
    for (path, at) in items {
        if *at >= keep_all {
            keep.insert(path);
        } else if *at >= per_day {
            newest.entry((at.date_naive(), tiered_slot(*at, r.per_day))).or_insert(path);
        } else if *at >= daily {
            newest.entry((at.date_naive(), u32::MAX)).or_insert(path);
        }
    }
    keep.extend(newest.into_values());
    let mut delete: HashSet<PathBuf> = items
        .iter()
        .filter(|(path, at)| *at >= daily && !keep.contains(path))
        .map(|(path, _)| path.clone())
        .collect();
    let maximum = backup::policy_maximum(r, period_minutes);
    let mut remaining = items.len().saturating_sub(delete.len());
    for (path, _) in items.iter().rev().filter(|(path, at)| *at < daily && !keep.contains(path)) {
        if remaining <= maximum {
            break;
        }
        delete.insert(path.clone());
        remaining -= 1;
    }
    delete
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::{Path, PathBuf},
        sync::{mpsc, Arc, Mutex},
        time::{Duration, Instant},
    };

    use serde_json::{json, Value};

    use super::RESTORE_TEST_HOOK;
    use crate::{
        backup,
        config::{Config, HistoryEntry, Server},
        engine::{lock, Engine, State},
        host::{
            api::{dispatch_at, identity, HostApi, Reply, PROBE},
            TestClock, TestRandom,
        },
        paths::own_dir,
    };

    const AUTH: &str = "Bearer synthetic-test-one";
    const OTHER: &str = "Bearer synthetic-test-two";
    const HOST_ID: &str = "fixture-host";
    const BASE: &str = "/api/host/1";

    fn backup_engine(root: &Path) -> Arc<Engine> {
        let server = Server {
            name: "Island Prime".into(),
            endpoint: "alpha".into(),
            map: "TheIsland_WP".into(),
            folder: root.join("alpha").to_string_lossy().into_owned(),
            max_backups: 2,
            history: Arc::new(vec![
                HistoryEntry {
                    name: "Rex".into(),
                    profile: "Chomper".into(),
                    id: "0002abc".into(),
                    ..HistoryEntry::default()
                },
                HistoryEntry {
                    name: "Mia".into(),
                    profile: "Sky".into(),
                    id: "0003def".into(),
                    ..HistoryEntry::default()
                },
            ]),
            ..Server::default()
        };
        let saves = server.saves_dir();
        let ini = server.ini_dir();
        fs::create_dir_all(&saves).unwrap();
        fs::create_dir_all(&ini).unwrap();
        fs::create_dir_all(server.backups_dir()).unwrap();
        fs::write(saves.join("TheIsland_WP.ark"), b"live-world-data").unwrap();
        fs::write(saves.join("0002abc.arkprofile"), b"live-player-data").unwrap();
        fs::write(ini.join("Game.ini"), "[S]\nRate=1\n").unwrap();
        Engine::new(
            Config {
                servers: vec![server],
                no_save: true,
                ..Config::default()
            },
            false,
        )
    }

    fn make_zip(dir: &Path, name: &str, owner: Option<&str>, files: &[(&str, &[u8])]) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        let comment = owner.map(|id| format!("ArkServerHub backup v1 owner={id}"));
        backup::zip_of(&path, files.iter().copied(), comment, zip::write::SimpleFileOptions::default());
        path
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

    fn wait_until(mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !ready() {
            assert!(Instant::now() < deadline, "timed out waiting for async backup/restore job");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn with_fixture(tag: &str, test: impl FnOnce(&HostApi<'_>, &Arc<Engine>, &TestClock, &Path)) {
        let root = own_dir(tag);
        let state_dir = root.join("state");
        fs::create_dir_all(&state_dir).unwrap();
        let clock = Arc::new(TestClock::new(1_700_000_000_000));
        let random = TestRandom::new(71);
        let api = HostApi::open_with_key(&state_dir, HOST_ID.into(), b"backup-fixture", &clock, &random, 8).unwrap();
        let engine = backup_engine(&root);
        test(&api, &engine, &clock, &root);
    }

    #[test]
    fn backups_capabilities_advertise_all_backup_and_restore_operations() {
        with_fixture("caps-backups", |api, engine, _, _| {
            let caps = expect(api.dispatch(engine, "GET", PROBE, "", AUTH, None), "200 OK");
            for op in [
                "backups",
                "backupCreate",
                "backupPlayerSearch",
                "backupRestore",
                "backupUndoRestore",
                "wipe",
                "backupPrune",
            ] {
                assert_eq!(caps["operations"][op], 1, "missing capability {op}: {caps}");
            }
            assert!(caps["operations"].get("restore").is_none());
        });
    }

    #[test]
    fn host_backup_listing_distinguishes_empty_busy_and_unavailable() {
        with_fixture("backup-list-state", |api, engine, _, root| {
            let list = || expect(call(api, engine, "/profiles/alpha/backups", Value::Null), "200 OK");
            let empty = list();
            assert_eq!(empty["backups"], json!([]));
            assert_eq!(empty["listingComplete"], true);
            assert_eq!(empty["backupBusy"], false);
            engine.live()[0].backing_up = true;
            assert_eq!(list()["backupBusy"], true);
            engine.live()[0].backing_up = false;
            engine.config().servers[0].backup_dir = root.join("unavailable").display().to_string();
            let missing = list();
            assert_eq!(missing["listingComplete"], false);
            assert_eq!(missing["backups"], json!([]));
        });
    }

    #[test]
    fn backups_list_returns_archive_metadata_and_host_time() {
        with_fixture("list-backups", |api, engine, _, _| {
            let dir = engine.config().servers[0].backups_dir();
            make_zip(
                &dir,
                "TheIsland_WP_01.01.2026_12.00.00_Manual.zip",
                Some("alpha"),
                &[("TheIsland_WP.ark", b"world")],
            );
            make_zip(
                &dir,
                "TheIsland_WP_01.01.2026_11.00.00.zip",
                Some("alpha"),
                &[("TheIsland_WP.ark", b"world")],
            );
            make_zip(
                &dir,
                "TheIsland_WP_Incomplete_01.01.2026_10.00.00.zip",
                Some("beta"),
                &[("TheIsland_WP.ark", b"world")],
            );

            let body = expect(call(api, engine, "/profiles/alpha/backups", Value::Null), "200 OK");
            assert_eq!(body["hostId"], HOST_ID);
            assert_eq!(body["profileId"], "alpha");
            assert!(!body["zoneName"].as_str().unwrap().is_empty());
            assert!(body["utcOffsetSeconds"].is_i64());
            assert!(body["hostTimeUtc"].as_str().unwrap().ends_with('Z'));
            let list = body["backups"].as_array().unwrap();
            assert_eq!(list.len(), 3, "{body}");

            assert_eq!(list[0]["fileName"], "TheIsland_WP_01.01.2026_12.00.00_Manual.zip");
            assert!(list[0]["utc"].as_str().unwrap().ends_with('Z'));
            assert!(list[0]["sizeBytes"].as_u64().unwrap() > 0);
            assert_eq!(list[0]["map"], "TheIsland_WP");
            assert_eq!(list[0]["kind"], "manual");
            assert_eq!(list[0]["full"], true);
            assert_eq!(list[0]["verified"], true);
            assert_eq!(list[0]["ownerEndpoint"], "alpha");

            assert_eq!(list[1]["kind"], "timed");
            assert_eq!(list[1]["full"], false);
            assert_eq!(list[1]["verified"], true);

            assert_eq!(list[2]["verified"], false);
            assert_eq!(list[2]["ownerEndpoint"], "beta");
        });
    }

    #[test]
    fn backup_create_tracks_job_and_replays_once_on_dropped_reply() {
        with_fixture("create-replay", |api, engine, _, _| {
            let path = "/profiles/alpha/backups/create";
            let bad = expect_error(
                call(
                    api,
                    engine,
                    path,
                    json!({"hostId": HOST_ID, "requestId": "bad-kind", "kind": "hourly"}),
                ),
                "400 Bad Request",
                "invalid_request",
            );
            assert_eq!(bad["fields"], json!(["kind"]));

            let body = json!({"hostId": HOST_ID, "requestId": "drop-create-1", "kind": "full"});
            let first = expect(call(api, engine, path, body.clone()), "202 Accepted");
            let job_id = first["jobId"].as_str().unwrap().to_string();

            // Simulated dropped reply: replay exact request -> same reply, no second backup!
            let replay = expect(call(api, engine, path, body), "202 Accepted");
            assert_eq!(replay, first);

            // Different body with same requestId -> 409 request_id_reused.
            expect_error(
                call(
                    api,
                    engine,
                    path,
                    json!({"hostId": HOST_ID, "requestId": "drop-create-1", "kind": "manual"}),
                ),
                "409 Conflict",
                "request_id_reused",
            );

            let job_path = format!("/jobs/{job_id}");
            wait_until(|| expect(call(api, engine, &job_path, Value::Null), "200 OK")["job"]["state"] == "succeeded");
            let dir = engine.config().servers[0].backups_dir();
            assert_eq!(backup::list(&dir).len(), 1, "replay must create exactly one backup");
        });
    }

    #[test]
    fn backup_player_search_returns_bounded_results_and_validates_input() {
        with_fixture("player-search", |api, engine, _, _| {
            let dir = engine.config().servers[0].backups_dir();
            make_zip(
                &dir,
                "TheIsland_WP_01.01.2026_12.00.00.zip",
                Some("alpha"),
                &[
                    ("0002abc.arkprofile", b"profile"),
                    ("0002abc.arktributetribe", b"upload"),
                    ("555.arktribe", b"tribe"),
                ],
            );

            let path = "/profiles/alpha/backups/player-search";
            let res = expect(call(api, engine, path, json!({"hostId": HOST_ID, "query": "rex"})), "200 OK");
            assert_eq!(res["results"].as_array().unwrap().len(), 2);
            assert_eq!(res["truncated"], false);

            let bounded = expect(
                call(api, engine, path, json!({"hostId": HOST_ID, "query": "rex", "limit": 1})),
                "200 OK",
            );
            assert_eq!(bounded["results"].as_array().unwrap().len(), 1);
            assert_eq!(bounded["truncated"], true);

            for invalid in [
                json!({"hostId": HOST_ID, "query": "   "}),
                json!({"hostId": HOST_ID, "query": "bad\0query"}),
                json!({"hostId": HOST_ID, "query": "rex", "limit": 0}),
                json!({"hostId": HOST_ID, "query": "rex", "limit": 501}),
            ] {
                expect_error(call(api, engine, path, invalid), "400 Bad Request", "invalid_request");
            }
        });
    }

    #[test]
    fn restore_refuses_traversal_backslash_and_nul_at_entry() {
        with_fixture("restore-traversal", |api, engine, _, _| {
            let path = "/profiles/alpha/backups/restore/preview";
            for bad_name in ["../secret.zip", "sub\\a.zip", "sub/a.zip", "a\0b.zip", ".."] {
                let err = expect_error(
                    call(
                        api,
                        engine,
                        path,
                        json!({"hostId": HOST_ID, "backupFileName": bad_name, "scope": "world"}),
                    ),
                    "400 Bad Request",
                    "invalid_request",
                );
                assert_eq!(err["fields"], json!(["backupFileName"]), "{bad_name}: {err}");
            }
            for bad_target in ["../evil.arkprofile", "dir\\p.arkprofile", "p\0.arkprofile", "/abs.arkprofile"] {
                let err = expect_error(
                    call(
                        api,
                        engine,
                        path,
                        json!({
                            "hostId": HOST_ID,
                            "backupFileName": "TheIsland_WP_01.01.2026_12.00.00.zip",
                            "scope": "one",
                            "file": bad_target
                        }),
                    ),
                    "400 Bad Request",
                    "invalid_request",
                );
                assert_eq!(err["fields"], json!(["file"]), "{bad_target}: {err}");
            }
        });
    }

    #[test]
    fn restore_and_undo_enforce_owner_consent_and_replay_once_on_dropped_reply() {
        with_fixture("restore-undo-replay", |api, engine, _, _| {
            let dir = engine.config().servers[0].backups_dir();
            let saves = engine.config().servers[0].saves_dir();
            let other_zip = "TheIsland_WP_01.01.2026_12.00.00.zip";
            make_zip(
                &dir,
                other_zip,
                Some("other-server"),
                &[("TheIsland_WP.ark", b"restored-world"), ("0002abc.arkprofile", b"restored-player")],
            );

            let preview_path = "/profiles/alpha/backups/restore/preview";
            let exec_path = "/profiles/alpha/backups/restore/execute";

            // Other owner refused without explicit allowOtherOwner: true
            let refused = expect_error(
                call(
                    api,
                    engine,
                    preview_path,
                    json!({"hostId": HOST_ID, "backupFileName": other_zip, "scope": "world"}),
                ),
                "409 Conflict",
                "operation_refused",
            );
            assert_eq!(refused["fields"], json!(["allowOtherOwner"]));

            // Allowed with explicit allowOtherOwner: true
            let plan = expect(
                call(
                    api,
                    engine,
                    preview_path,
                    json!({"hostId": HOST_ID, "backupFileName": other_zip, "scope": "world", "allowOtherOwner": true}),
                ),
                "200 OK",
            );
            let plan_id = plan["plan"]["id"].as_str().unwrap().to_string();

            let exec_body = json!({"hostId": HOST_ID, "requestId": "drop-restore-1", "planId": plan_id});
            let first = expect(call(api, engine, exec_path, exec_body.clone()), "202 Accepted");
            let job_id = first["jobId"].as_str().unwrap().to_string();

            // Simulated dropped reply -> exact replay with same jobId (NOT plan_used!)
            let replay = expect(call(api, engine, exec_path, exec_body), "202 Accepted");
            assert_eq!(replay, first);

            let job_path = format!("/jobs/{job_id}");
            wait_until(|| expect(call(api, engine, &job_path, Value::Null), "200 OK")["job"]["state"] == "succeeded");
            assert_eq!(fs::read(saves.join("TheIsland_WP.ark")).unwrap(), b"restored-world");

            // Undo restore preview & execute
            let undo_plan = expect(
                call(
                    api,
                    engine,
                    "/profiles/alpha/backups/undo-restore/preview",
                    json!({"hostId": HOST_ID}),
                ),
                "200 OK",
            );
            let undo_exec = expect(
                call(
                    api,
                    engine,
                    "/profiles/alpha/backups/undo-restore/execute",
                    json!({"hostId": HOST_ID, "requestId": "undo-1", "planId": undo_plan["plan"]["id"]}),
                ),
                "202 Accepted",
            );
            let undo_job_path = format!("/jobs/{}", undo_exec["jobId"].as_str().unwrap());
            wait_until(|| expect(call(api, engine, &undo_job_path, Value::Null), "200 OK")["job"]["state"] == "succeeded");
            assert_eq!(fs::read(saves.join("TheIsland_WP.ark")).unwrap(), b"live-world-data");
        });
    }

    #[test]
    fn active_restore_job_observable_via_jobs_route_across_disconnect_and_reconnect() {
        with_fixture("restore-observe-reconnect", |api, engine, _, _| {
            let dir = engine.config().servers[0].backups_dir();
            let saves = engine.config().servers[0].saves_dir();
            let zip_name = "TheIsland_WP_01.01.2026_12.00.00.zip";
            make_zip(&dir, zip_name, Some("alpha"), &[("0002abc.arkprofile", b"reconnected-player")]);

            let plan = expect(
                call(
                    api,
                    engine,
                    "/profiles/alpha/backups/restore/preview",
                    json!({
                        "hostId": HOST_ID,
                        "backupFileName": zip_name,
                        "scope": "one",
                        "file": "0002abc.arkprofile"
                    }),
                ),
                "200 OK",
            );

            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            *lock(&RESTORE_TEST_HOOK) = Some(Box::new(move || {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
            }));

            let accepted = expect(
                call(
                    api,
                    engine,
                    "/profiles/alpha/backups/restore/execute",
                    json!({"hostId": HOST_ID, "requestId": "reconnect-restore", "planId": plan["plan"]["id"]}),
                ),
                "202 Accepted",
            );
            let job_id = accepted["jobId"].as_str().unwrap().to_string();
            drop(accepted);

            // Wait until the background restore worker is actively executing.
            entered_rx.recv_timeout(Duration::from_secs(5)).expect("restore worker entered");

            // Simulate client disconnect and reconnect with a fresh GET /api/host/1/jobs/<id>.
            let job_path = format!("/jobs/{job_id}");
            let active = expect(request(api, engine, &job_path, Value::Null, OTHER), "200 OK");
            assert_eq!(active["job"]["hostId"], HOST_ID);
            assert_eq!(active["job"]["state"], "running");
            assert_eq!(active["job"]["cancellableNow"], false);

            // Release the worker and observe completion on reconnect.
            release_tx.send(()).unwrap();
            wait_until(|| expect(request(api, engine, &job_path, Value::Null, OTHER), "200 OK")["job"]["state"] == "succeeded");
            assert_eq!(fs::read(saves.join("0002abc.arkprofile")).unwrap(), b"reconnected-player");
        });
    }

    #[test]
    fn destructive_backup_plans_enforce_binding_expiry_single_use_and_stale() {
        with_fixture("plan-lifecycle", |api, engine, clock, _| {
            let dir = engine.config().servers[0].backups_dir();
            let zip_name = "TheIsland_WP_01.01.2026_12.00.00.zip";
            let zip_path = make_zip(&dir, zip_name, Some("alpha"), &[("TheIsland_WP.ark", b"backup-world")]);

            let preview_restore = || {
                expect(
                    call(
                        api,
                        engine,
                        "/profiles/alpha/backups/restore/preview",
                        json!({"hostId": HOST_ID, "backupFileName": zip_name, "scope": "world"}),
                    ),
                    "200 OK",
                )
            };

            // Caller binding
            let plan = preview_restore();
            expect_error(
                request(
                    api,
                    engine,
                    "/profiles/alpha/backups/restore/execute",
                    json!({"hostId": HOST_ID, "requestId": "other-caller", "planId": plan["plan"]["id"]}),
                    OTHER,
                ),
                "403 Forbidden",
                "plan_not_yours",
            );

            // Operation binding (restore plan sent to wipe)
            expect_error(
                call(
                    api,
                    engine,
                    "/profiles/alpha/wipe/execute",
                    json!({"hostId": HOST_ID, "requestId": "wrong-op", "planId": plan["plan"]["id"]}),
                ),
                "403 Forbidden",
                "plan_not_yours",
            );

            // 10-min expiry
            clock.advance(600_000);
            expect_error(
                call(
                    api,
                    engine,
                    "/profiles/alpha/backups/restore/execute",
                    json!({"hostId": HOST_ID, "requestId": "expired", "planId": plan["plan"]["id"]}),
                ),
                "410 Gone",
                "plan_expired",
            );

            // Stale when running state changes
            let plan = preview_restore();
            engine.live()[0].state = State::Running;
            expect_error(
                call(
                    api,
                    engine,
                    "/profiles/alpha/backups/restore/execute",
                    json!({"hostId": HOST_ID, "requestId": "stale-running", "planId": plan["plan"]["id"]}),
                ),
                "409 Conflict",
                "plan_stale",
            );
            // Single-use even after stale refusal
            expect_error(
                call(
                    api,
                    engine,
                    "/profiles/alpha/backups/restore/execute",
                    json!({"hostId": HOST_ID, "requestId": "stale-reuse", "planId": plan["plan"]["id"]}),
                ),
                "409 Conflict",
                "plan_used",
            );
            engine.live()[0].state = State::Stopped;

            // Stale when profile settings change
            let plan = preview_restore();
            engine.config().servers[0].name = "Renamed After Preview".into();
            expect_error(
                call(
                    api,
                    engine,
                    "/profiles/alpha/backups/restore/execute",
                    json!({"hostId": HOST_ID, "requestId": "stale-profile", "planId": plan["plan"]["id"]}),
                ),
                "409 Conflict",
                "plan_stale",
            );

            // Stale when backup disappears between preview and execute
            let plan = preview_restore();
            fs::remove_file(&zip_path).unwrap();
            expect_error(
                call(
                    api,
                    engine,
                    "/profiles/alpha/backups/restore/execute",
                    json!({"hostId": HOST_ID, "requestId": "stale-missing", "planId": plan["plan"]["id"]}),
                ),
                "409 Conflict",
                "plan_stale",
            );
        });
    }

    #[test]
    fn wipe_preview_reports_targets_size_players_backup_and_revisions() {
        with_fixture("wipe-preview", |api, engine, _, _| {
            let plan = expect(
                call(api, engine, "/profiles/alpha/wipe/preview", json!({"hostId": HOST_ID})),
                "200 OK",
            );
            let targets = &plan["plan"]["targets"];
            assert_eq!(targets["profileId"], "alpha");
            assert_eq!(targets["name"], "Island Prime");
            assert_eq!(targets["playersOnline"], 0);
            assert!(targets["sizeBytes"].as_u64().unwrap() > 0);
            assert_eq!(targets["backup"]["required"], true);
            assert_eq!(targets["backup"]["map"], "TheIsland_WP");
            assert!(plan["plan"]["revisions"]["identity_and_network"].is_string());
            assert!(!plan["plan"]["warnings"].as_array().unwrap().is_empty());

            // Stale when save contents change before execute
            fs::write(engine.config().servers[0].saves_dir().join("extra.arkprofile"), b"new-player").unwrap();
            expect_error(
                call(
                    api,
                    engine,
                    "/profiles/alpha/wipe/execute",
                    json!({"hostId": HOST_ID, "requestId": "wipe-stale", "planId": plan["plan"]["id"]}),
                ),
                "409 Conflict",
                "plan_stale",
            );

            // Empty saves directory executes cleanly through Engine::wipe_as on both Linux and Windows.
            fs::remove_dir_all(engine.config().servers[0].saves_dir()).unwrap();
            let empty_plan = expect(
                call(api, engine, "/profiles/alpha/wipe/preview", json!({"hostId": HOST_ID})),
                "200 OK",
            );
            assert_eq!(empty_plan["plan"]["targets"]["wipeableFiles"], 0);
            let exec = expect(
                call(
                    api,
                    engine,
                    "/profiles/alpha/wipe/execute",
                    json!({"hostId": HOST_ID, "requestId": "wipe-empty", "planId": empty_plan["plan"]["id"]}),
                ),
                "202 Accepted",
            );
            let job = expect(
                call(api, engine, &format!("/jobs/{}", exec["jobId"].as_str().unwrap()), Value::Null),
                "200 OK",
            );
            assert_eq!(job["job"]["state"], "succeeded");
        });
    }

    #[test]
    fn backups_prune_safety_action_succeeds_under_state_and_audit_unavailability() {
        // 1. Audit unavailable & SQLite job/request write failure
        with_fixture("prune-safety-runtime", |api, engine, clock, _| {
            let dir = engine.config().servers[0].backups_dir();
            let manual = make_zip(
                &dir,
                "TheIsland_WP_01.01.2026_09.00.00_Manual.zip",
                Some("alpha"),
                &[("TheIsland_WP.ark", b"w")],
            );
            let old1 = make_zip(
                &dir,
                "TheIsland_WP_01.01.2026_10.00.00.zip",
                Some("alpha"),
                &[("TheIsland_WP.ark", b"w")],
            );
            let old2 = make_zip(
                &dir,
                "TheIsland_WP_01.01.2026_11.00.00.zip",
                Some("alpha"),
                &[("TheIsland_WP.ark", b"w")],
            );
            let keep1 = make_zip(
                &dir,
                "TheIsland_WP_01.01.2026_12.00.00.zip",
                Some("alpha"),
                &[("TheIsland_WP.ark", b"w")],
            );
            let keep2 = make_zip(
                &dir,
                "TheIsland_WP_01.01.2026_13.00.00.zip",
                Some("alpha"),
                &[("TheIsland_WP.ark", b"w")],
            );

            let plan = expect(
                call(api, engine, "/profiles/alpha/backups/prune/preview", json!({"hostId": HOST_ID})),
                "200 OK",
            );
            assert_eq!(plan["plan"]["targets"]["deleteFiles"].as_array().unwrap().len(), 2);

            // Break both SQLite request writes and audit log
            let audit_path = {
                let state = lock(&api.state);
                state
                    .db()
                    .db
                    .execute_batch("CREATE TEMP TRIGGER fail_prune_req BEFORE INSERT ON requests BEGIN SELECT RAISE(FAIL, 'disk'); END;")
                    .unwrap();
                let audit = state.dir.join("host-audit.jsonl");
                let _ = fs::remove_file(&audit);
                fs::create_dir(&audit).unwrap();
                audit
            };

            let reply = expect(
                call(
                    api,
                    engine,
                    "/profiles/alpha/backups/prune/execute",
                    json!({"hostId": HOST_ID, "requestId": "prune-1", "planId": plan["plan"]["id"]}),
                ),
                "202 Accepted",
            );
            assert!(reply["jobId"].is_null());
            assert!(reply["warning"].is_string());
            assert_eq!(reply["deletedCount"], 2);
            assert!(!old1.exists() && !old2.exists(), "oldest automatic backups must be pruned");
            assert!(
                keep1.exists() && keep2.exists() && manual.exists(),
                "newest and manual backups must remain"
            );

            // Recover audit & check unrecorded marker is replayed
            fs::remove_dir(&audit_path).unwrap();
            lock(&api.state).refresh_stops(engine, clock).unwrap();
            let log = fs::read_to_string(&audit_path).unwrap();
            assert!(
                log.lines()
                    .any(|line| line.contains("delete_old_backups") && line.contains("\"outcome\":\"unrecorded\"")),
                "{log}"
            );
        });

        // 2. Startup DB unavailable via dispatch_at
        let root = own_dir("prune-safety-startup");
        let state_dir = root.join("state");
        fs::create_dir_all(&state_dir).unwrap();
        let blocked = state_dir.join("host-state.automation-held");
        fs::create_dir(&blocked).unwrap();
        let clock = Arc::new(TestClock::new(1_700_000_000_000));
        let random = TestRandom::new(73);
        let identity = identity::Identity::open(&state_dir, &random).unwrap();
        let cache = Mutex::new(None);
        let engine = backup_engine(&root);
        let dir = engine.config().servers[0].backups_dir();
        let old = make_zip(
            &dir,
            "TheIsland_WP_01.01.2026_10.00.00.zip",
            Some("alpha"),
            &[("TheIsland_WP.ark", b"w")],
        );
        let keep1 = make_zip(
            &dir,
            "TheIsland_WP_01.01.2026_11.00.00.zip",
            Some("alpha"),
            &[("TheIsland_WP.ark", b"w")],
        );
        let keep2 = make_zip(
            &dir,
            "TheIsland_WP_01.01.2026_12.00.00.zip",
            Some("alpha"),
            &[("TheIsland_WP.ark", b"w")],
        );

        let post = |route: &str, body: Value| {
            let path = format!("{BASE}/profiles/alpha/{route}");
            dispatch_at(
                &cache,
                &state_dir,
                &clock,
                &random,
                &engine,
                ("POST", &path, &body.to_string(), AUTH, None),
            )
        };
        let plan = expect(post("backups/prune/preview", json!({"hostId": identity.id})), "200 OK");
        let reply = expect(
            post(
                "backups/prune/execute",
                json!({"hostId": identity.id, "requestId": "startup-prune", "planId": plan["plan"]["id"]}),
            ),
            "202 Accepted",
        );
        assert!(reply["jobId"].is_null());
        assert!(reply["warning"].is_string());
        assert!(!old.exists() && keep1.exists() && keep2.exists());
    }

    #[test]
    fn legacy_v1_restore_requires_host_permissions_on_linux_and_owner_confirmation_on_windows() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};

        let root = own_dir("legacy-v1-restore-unchanged");
        let engine = backup_engine(&root);
        let dir = engine.config().servers[0].backups_dir();
        let saves = engine.config().servers[0].saves_dir();
        let zip_name = "TheIsland_WP_01.01.2026_12.00.00.zip";
        make_zip(&dir, zip_name, Some("other"), &[("TheIsland_WP.ark", b"v1-restored")]);

        // Host API never intercepts /api/v1 backup/restore routes.
        assert!(crate::host::api::serve(
            &engine,
            "POST",
            &format!("/api/v1/servers/alpha/backups/{zip_name}/restore"),
            r#"{"allowOtherServer":true}"#,
            Some(AUTH),
            false,
            None,
        )
        .is_none());

        // Exercise the real loopback dashboard, including its platform permission checks.
        let free = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        {
            let mut config = engine.config();
            config.web_enabled = true;
            config.web_lan = false;
            config.web_port = port;
            config.web_user = "user".into();
            config.web_password = "legacy-test-password".into();
        }
        // Wait for this listener's first bind attempt without opening and
        // immediately dropping a competing connection ahead of the real request.
        let (ready, bound) = std::sync::mpsc::channel();
        crate::web::serve_reporting(engine.clone(), Some(ready));
        bound.recv_timeout(Duration::from_secs(5)).expect("loopback listener did not start");

        let http = |method: &str, path: &str, body: &str| -> (u16, Value) {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            // base64("user:legacy-test-password") = "dXNlcjpsZWdhY3ktdGVzdC1wYXNzd29yZA=="
            let req = format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Basic dXNlcjpsZWdhY3ktdGVzdC1wYXNzd29yZA==\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(req.as_bytes()).unwrap();
            let mut raw = String::new();
            stream.read_to_string(&mut raw).unwrap();
            let (head, payload) = raw.split_once("\r\n\r\n").unwrap();
            let status: u16 = head.lines().next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
            (status, serde_json::from_str(payload).unwrap())
        };

        // Status still reports apiVersion "v2"
        let (code, status) = http("GET", "/api/v1/status", "");
        assert_eq!(code, 200, "{status}");
        assert_eq!(status["apiVersion"], "v2");

        // Plain loopback refuses /api/host/1/ with 421.
        let (code, plain_host) = http("GET", "/api/host/1/profiles/alpha/backups", "");
        assert_eq!(code, 421, "{plain_host}");
        assert_eq!(plain_host["error"], "local_transport_required");

        let path = format!("/api/v1/servers/alpha/backups/{zip_name}/restore");
        if cfg!(target_os = "linux") {
            let world = saves.join("TheIsland_WP.ark");
            let before = fs::read(&world).ok();
            for body in ["", r#"{"allowOtherServer":true}"#] {
                let (code, refused) = http("POST", &path, body);
                assert_eq!(code, 403, "{refused}");
                assert_eq!(refused["error"], "permission_required");
                assert_eq!(fs::read(&world).ok(), before);
            }
            return;
        }
        // Empty body refuses other-server backup with existing error code
        let (code, refused) = http("POST", &path, "");
        assert_eq!(code, 409, "{refused}");
        assert_eq!(refused["error"], "backup_owner_confirmation_required");
        assert_eq!(refused["restoreType"], "world_state");

        // Explicit allowOtherServer:true restores with unchanged body shape
        let (code, ok) = http("POST", &path, r#"{"allowOtherServer":true}"#);
        assert_eq!(code, 200, "{ok}");
        assert_eq!(ok["status"], "restored");
        assert_eq!(ok["action"], "restore_backup");
        assert_eq!(ok["backupFileName"], zip_name);
        assert_eq!(ok["restoreType"], "world_state");
        assert_eq!(fs::read(saves.join("TheIsland_WP.ark")).unwrap(), b"v1-restored");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn backup_routes_enforce_read_and_operate_permission_sets() {
        use crate::host::api::{operators, Authentication};
        with_fixture("backup-permissions", |api, engine, _, root| {
            let dir = root.join("keys");
            fs::create_dir_all(&dir).unwrap();
            let now = chrono::Utc::now();
            let (_, read_token) = operators::mint(&dir, "k-read".into(), vec![operators::Set::Read], 1, "r".into(), now).unwrap();
            let (_, op_token) = operators::mint(&dir, "k-op".into(), vec![operators::Set::Operate], 1, "o".into(), now).unwrap();
            let read_key = operators::authenticate(&dir, Some(&format!("Bearer {read_token}")), now).unwrap();
            let op_key = operators::authenticate(&dir, Some(&format!("Bearer {op_token}")), now).unwrap();

            let zip_name = "TheIsland_WP_01.01.2026_12.00.00.zip";
            make_zip(
                &engine.config().servers[0].backups_dir(),
                zip_name,
                Some("alpha"),
                &[("TheIsland_WP.ark", b"w")],
            );

            // Read key allowed on GET /backups and POST /backups/player-search
            expect(
                api.dispatch_authenticated(
                    engine,
                    "GET",
                    "/api/host/1/profiles/alpha/backups",
                    "",
                    Authentication::Operator(&read_key),
                    None,
                ),
                "200 OK",
            );
            expect(
                api.dispatch_authenticated(
                    engine,
                    "POST",
                    "/api/host/1/profiles/alpha/backups/player-search",
                    &json!({"hostId": HOST_ID, "query": "rex"}).to_string(),
                    Authentication::Operator(&read_key),
                    None,
                ),
                "200 OK",
            );

            // Read key refused with 403 permission_required on operate routes
            for (route, payload) in [
                ("backups/create", json!({"hostId": HOST_ID, "requestId": "p1", "kind": "full"})),
                (
                    "backups/restore/preview",
                    json!({"hostId": HOST_ID, "backupFileName": zip_name, "scope": "world"}),
                ),
                ("backups/undo-restore/preview", json!({"hostId": HOST_ID})),
                ("wipe/preview", json!({"hostId": HOST_ID})),
                ("backups/prune/preview", json!({"hostId": HOST_ID})),
            ] {
                expect_error(
                    api.dispatch_authenticated(
                        engine,
                        "POST",
                        &format!("/api/host/1/profiles/alpha/{route}"),
                        &payload.to_string(),
                        Authentication::Operator(&read_key),
                        None,
                    ),
                    "403 Forbidden",
                    "permission_required",
                );
            }

            for mut payload in [
                json!({"scope":"everything"}),
                json!({"scope":"settings"}),
                json!({"scope":"server_setup"}),
                json!({"scope":"mod_data"}),
                json!({"scope":"one","file":"gAmE.ini"}),
                json!({"scope":"one","file":"GameUserSettings.ini"}),
                json!({"scope":"one","file":"SaveGames/example"}),
                json!({"scope":"world","allowOtherOwner":true}),
            ] {
                payload["hostId"] = json!(HOST_ID);
                payload["backupFileName"] = json!(zip_name);
                expect_error(
                    api.dispatch_authenticated(
                        engine,
                        "POST",
                        "/api/host/1/profiles/alpha/backups/restore/preview",
                        &payload.to_string(),
                        Authentication::Operator(&op_key),
                        None,
                    ),
                    "403 Forbidden",
                    "permission_required",
                );
            }

            let plan = crate::engine::lock(&api.plans).preview(
                &op_key.id,
                HOST_ID,
                "backup_restore",
                json!({"profileId":"alpha","backupFileName":zip_name,"scope":"settings"}),
                Default::default(),
                Vec::new(),
            );
            expect_error(
                api.dispatch_authenticated(
                    engine,
                    "POST",
                    "/api/host/1/profiles/alpha/backups/restore/execute",
                    &json!({"hostId":HOST_ID,"requestId":"downgraded-key","planId":plan.id}).to_string(),
                    Authentication::Operator(&op_key),
                    None,
                ),
                "403 Forbidden",
                "permission_required",
            );
            expect(
                api.dispatch_authenticated(
                    engine,
                    "POST",
                    "/api/host/1/profiles/alpha/backups/restore/preview",
                    &json!({"hostId":HOST_ID,"backupFileName":zip_name,"scope":"world"}).to_string(),
                    Authentication::Operator(&op_key),
                    None,
                ),
                "200 OK",
            );

            // Operate key allowed on preview routes
            expect(
                api.dispatch_authenticated(
                    engine,
                    "POST",
                    "/api/host/1/profiles/alpha/wipe/preview",
                    &json!({"hostId": HOST_ID}).to_string(),
                    Authentication::Operator(&op_key),
                    None,
                ),
                "200 OK",
            );
        });
    }
}
