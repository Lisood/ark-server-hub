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
    engine::{lock, restore::RecoveryAccess, BackupKind, Engine, Live, State},
};

use super::{
    super::{
        audit::{AuditEvent, AuditOutcome, MutationPolicy, SafetyAction},
        canonical_digest,
        error::{ErrorCode, HostError},
        jobs::JobState,
    },
    error, identity, invalid_field, job_reply, profiles, stops, validate_host_path_arg, Access, ApiFailure, ApiState, Caller, HostApi,
    Input, Result, Route, ACCEPTED, OK,
};

mod download;

const MAX_SEARCH_QUERY_BYTES: usize = 128;
const MAX_SEARCH_RESULTS: usize = 500;
const SEARCH_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BACKUP_NAME_BYTES: usize = 255;
const MAX_TARGET_FILE_BYTES: usize = 512;

fn visible_profile(engine: &Engine, id: &str, caller: &Caller) -> Result<Server> {
    let (server, _, _) = profiles::snapshot(engine, id)?;
    caller.access(&server, Access::Visible)?;
    Ok(server)
}

fn controlled_profile(engine: &Engine, id: &str, caller: &Caller, action: Route<'_>) -> Result<Server> {
    let server = visible_profile(engine, id, caller)?;
    caller.access(&server, Access::Control)?;
    if !caller.allows_backup_route(action) {
        return Err(error(
            ErrorCode::PermissionRequired,
            "Control access is required for this backup or recovery action",
        ));
    }
    Ok(server)
}

fn recovery_access(engine: &Engine, id: &str, caller: &Caller, action: Route<'_>) -> Result<RecoveryAccess> {
    if caller.tool_controls {
        // The specific action is checked in the snapshot. This is the additional legacy control gate.
        controlled_profile(engine, id, caller, action)?;
        caller.require_access(engine, id, Access::Risky)?;
    }
    Ok(RecoveryAccess::host(caller.tool_controls))
}

pub(super) fn stale_or_denied(why: HostError) -> HostError {
    if why.code == ErrorCode::PermissionRequired {
        why
    } else {
        error(ErrorCode::PlanStale, why.message)
    }
}

/// The servers a limited caller may see, by endpoint. A backup one of the others made is hidden from that caller.
fn visible_endpoints(engine: &Engine) -> HashSet<String> {
    let config = engine.config();
    let visible = config.servers.iter().filter(|s| crate::ipc::visible(s));
    visible.map(|s| s.endpoint.clone()).collect()
}

fn no_archive() -> super::super::error::HostError {
    error(ErrorCode::BackupNotFound, "Backup archive not found").with_fields(["backupFileName"])
}

fn recheck_location(before: &Server, after: &Server) -> Result<()> {
    if after.map != before.map || after.folder != before.folder || after.backup_dir != before.backup_dir {
        return Err(error(ErrorCode::OperationRefused, "Server changed. Refresh the backup list."));
    }
    Ok(())
}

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
    /// As `Reported`, for work that says why it failed.
    Explained {
        done: mpsc::Receiver<std::result::Result<(), String>>,
    },
    Restore {
        handle: crate::engine::restore::RestoreHandle,
    },
}

impl From<mpsc::Receiver<bool>> for TrackedWork {
    fn from(done: mpsc::Receiver<bool>) -> Self {
        Self::Reported { done }
    }
}

impl From<mpsc::Receiver<std::result::Result<(), String>>> for TrackedWork {
    fn from(done: mpsc::Receiver<std::result::Result<(), String>>) -> Self {
        Self::Explained { done }
    }
}

pub(super) struct TrackedJob {
    work: TrackedWork,
    event: AuditEvent,
    outcome: Option<JobState>,
}

impl TrackedJob {
    /// A job for `event` that ends with what is sent on `done`.
    pub(super) fn reported(done: impl Into<TrackedWork>, event: AuditEvent) -> Self {
        Self {
            work: done.into(),
            event,
            outcome: None,
        }
    }

    /// How it ended, once it has, and why it failed if the work says so.
    fn observe(&self) -> Option<(JobState, Option<String>)> {
        let ended = match &self.work {
            TrackedWork::Explained { done } => match done.try_recv() {
                Ok(Err(why)) => return Some((JobState::Failed, Some(why))),
                Ok(Ok(())) => Some(JobState::Succeeded),
                Err(mpsc::TryRecvError::Disconnected) => Some(JobState::Failed),
                Err(mpsc::TryRecvError::Empty) => None,
            },
            TrackedWork::Reported { done } => match done.try_recv() {
                Ok(true) => Some(JobState::Succeeded),
                Ok(false) | Err(mpsc::TryRecvError::Disconnected) => Some(JobState::Failed),
                Err(mpsc::TryRecvError::Empty) => None,
            },
            TrackedWork::Restore { handle } => handle
                .try_result()
                .map(|res| if res.is_ok() { JobState::Succeeded } else { JobState::Failed }),
        };
        ended.map(|state| (state, None))
    }
}

impl ApiState {
    pub(super) fn refresh_backup_jobs(&mut self, clock: &dyn super::super::Clock) -> Result<()> {
        let mut result = Ok(());
        let mut index = 0;
        while index < self.backup_jobs.len() {
            let job_id = self.backup_jobs[index].event.job_id.clone();
            if self.backup_jobs[index].outcome.is_none() {
                if let Some((state, why)) = self.backup_jobs[index].observe() {
                    self.backup_jobs[index].outcome = Some(state);
                    if let (Some(id), Some(why)) = (&job_id, why) {
                        // The job still ends as failed when its reason can't be kept.
                        if let Err(error) = self.db_mut().explain_job(id, &why) {
                            log::warn!("Could not keep why job {id} failed: {error}");
                        }
                    }
                }
            }
            let Some(outcome) = self.backup_jobs[index].outcome else {
                index += 1;
                continue;
            };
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

    // Re-read the key after filesystem work, before exposing results or using a
    // plan. Verify the full snapshot since scope-specific decisions may have
    // relied on extra permissions such as Configure or Credentials.
    pub(super) fn recheck_backup_operator(&self, caller: &Caller) -> Result<()> {
        #[cfg(target_os = "linux")]
        if let Some(binding) = &caller.operator {
            let dir = lock(&self.state).dir.clone();
            if !Utc
                .timestamp_millis_opt(self.clock.now_ms())
                .single()
                .is_some_and(|now| caller.sets.as_ref().is_some_and(|sets| binding.verify(&dir, sets, now)))
            {
                return Err(error(
                    ErrorCode::PermissionRequired,
                    "The access key changed or expired. Sign in again.",
                ));
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = caller;
        Ok(())
    }

    pub(super) fn test_backup(&self, engine: &Arc<Engine>, id: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "fileName"], &["jobId", "cancel"])?;
        self.check_host(&input)?;
        let file = input.text("fileName")?;
        let query = match (input.0.get("jobId"), input.0.get("cancel")) {
            (None, None) => String::new(),
            (Some(_), None) => format!("job={}", input.text("jobId")?),
            (Some(_), Some(Value::Bool(true))) => format!("cancel={}", input.text("jobId")?),
            _ => return Err(invalid_field("cancel", "Cancellation requires a jobId and cancel set to true")),
        };
        let id = crate::web::decoded(id);
        let authorized = || {
            self.recheck_backup_operator(caller)?;
            controlled_profile(engine, &id, caller, Route::TestBackup(&id))
        };
        let server = authorized()?;
        let (index, _) = profiles::find(engine, &id)?;
        let result = crate::web::host_backup_test(engine, index, &server, file, &query);
        if let Err(why) = authorized().and_then(|current| recheck_location(&server, &current)) {
            if query.is_empty() {
                if let Some(job) = result.as_ref().ok().and_then(|reply| reply["jobId"].as_str()) {
                    crate::web::abandon_backup_test(engine, job);
                }
            }
            return Err(why);
        }
        let mut reply = result.map_err(|(code, why)| {
            let code = match code.as_str() {
                "invalid_backup" | "invalid_job" => ErrorCode::InvalidRequest,
                "unknown_job" => ErrorCode::JobNotFound,
                "worker_unavailable" => ErrorCode::StateUnavailable,
                "server_changed" => ErrorCode::RevisionConflict,
                _ => ErrorCode::OperationRefused,
            };
            error(code, why)
        })?;
        reply["profileId"] = json!(id);
        reply["fileName"] = json!(file);
        Ok((OK, reply))
    }

    pub(super) fn list_backups(&self, engine: &Engine, id: &str, caller: &Caller) -> Result<(u16, Value)> {
        let id = crate::web::decoded(id);
        let before = visible_profile(engine, &id, caller)?;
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
        let download = !caller.tool_controls && caller.allows_backup_route(Route::DownloadBackup(&id));
        // Going by part of the backups could give a wrong reason, and a drive that didn't answer isn't asked again.
        let automatic = if complete && !archives.is_empty() {
            let (mark, seen) = (engine.world_mark(&server), engine.seen_worlds(&server));
            let known = backup::Known { mark, seen: &seen };
            backup::counts(&server.backups_dir(), &server.map, &server.endpoint, known)
        } else {
            backup::Counts::default()
        };
        let mut backups: Vec<Value> = archives
            .into_iter()
            .map(|(path, when, size)| {
                let file_name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
                let manual = backup::is_manual(&path);
                let incomplete = backup::is_incomplete(&path, &server.map);
                let map = archive_map_name(&file_name);
                let listing = if download && !incomplete {
                    self.download_listing(caller, &server, &path, size)
                } else {
                    backup::archive_owner(&path).map(|owner| (owner, None))
                };
                let (ownership, ticket) = match listing {
                    Ok((owner, ticket)) => (Ok(owner), ticket),
                    Err(err) => (Err(err), None),
                };
                let (verified, owner, owner_endpoint) = match ownership {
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
                let mut row = json!({
                    "downloadTicket": ticket,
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
                });
                // Why the limits leave it alone. Left out when they don't, as by a Hub that doesn't say.
                if let Some(kept) = automatic.kept_for(&path) {
                    row["keptFor"] = json!(match kept {
                        backup::KeptFor::BeforeLoss => "world_shrank",
                        backup::KeptFor::AfterLoss => "after_world_shrank",
                        backup::KeptFor::BeforeUpdate => "before_update",
                    });
                }
                row
            })
            .collect();
        let current = visible_profile(engine, &id, caller)?;
        recheck_location(&before, &current)?;
        self.recheck_backup_operator(caller)?;
        let control = !caller.tool_controls || crate::ipc::controls(&current);
        let risky = control && (!caller.tool_controls || engine.config().cli_allow_risky);
        let restore = risky && caller.allows_backup_route(Route::PreviewRestore(&id));
        let can_undo = can_undo && restore;
        if caller.tool_controls {
            let visible = visible_endpoints(engine);
            backups.retain(|row| row["ownerEndpoint"].as_str().is_none_or(|owner| visible.contains(owner)));
        }
        let (backing_up, waiting) = engine
            .live()
            .get(index)
            .map_or((true, false), |live| (live.backing_up, live.backup_waiting.is_some()));
        Ok((
            OK,
            json!({
                "profileId": id,
                "listingComplete": complete,
                "backupBusy": backing_up || engine.restore_running(Some(&id)),
                "backupWaiting": waiting,
                "zoneName": zone,
                "utcOffsetSeconds": offset,
                "hostTimeUtc": host_time_utc,
                "canUndoRestore": can_undo,
                "backupGrants": {
                    "list": true,
                    "download": download,
                    "manageRemoteCopies": false,
                    "verify": control && caller.allows_backup_route(Route::TestBackup(&id)),
                    "restore": restore,
                    "wipe": risky && caller.allows_backup_route(Route::PreviewWipe(&id)),
                    "prune": control && caller.allows_backup_route(Route::PreviewPrune(&id)),
                    "create": control && caller.allows_backup_route(Route::CreateBackup(&id)),
                },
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
        let before = controlled_profile(engine, &id, caller, Route::CreateBackup(&id))?;
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, request_recorded| {
            let (index, name) = profiles::find(engine, &id)?;
            let _server = engine
                .backup_profile(index, &id)
                .map_err(|why| error(ErrorCode::OperationRefused, why))?;
            recheck_location(&before, &controlled_profile(engine, &id, caller, Route::CreateBackup(&id))?)?;
            self.recheck_backup_operator(caller)?;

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

    pub(super) fn search_backups(&self, engine: &Arc<Engine>, id: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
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
        let before = visible_profile(engine, &id, caller)?;
        let (zone, offset, host_time_utc) = self.host_time_info()?;
        let permitted = caller.tool_controls.then(|| visible_endpoints(engine));
        // Both routes register the worker with the engine. Dropping its handle cancels it.
        let search = if let Some(visible) = &permitted {
            engine.search_backups_among(&id, query, Some(visible.clone()))
        } else {
            engine.search_backups(&id, query)
        }
        .map_err(|why| error(ErrorCode::OperationRefused, why))?;
        let found = match search.recv_timeout(SEARCH_TIMEOUT) {
            Ok(found) => found,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                return Err(error(
                    ErrorCode::OperationRefused,
                    "Backup player search timed out before completing",
                ));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(error(ErrorCode::OperationRefused, "Backup player search stopped unexpectedly"));
            }
        };
        recheck_location(&before, &visible_profile(engine, &id, caller)?)?;
        self.recheck_backup_operator(caller)?;
        // Counts and truncation can also include archives that became hidden during the read.
        if permitted.is_some_and(|initial| initial != visible_endpoints(engine)) {
            return Err(error(ErrorCode::RevisionConflict, "Server access changed. Run the search again."));
        }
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
                "folder": looked_at(found.looked),
                "unreadableArchives": found.unreadable,
                "truncated": truncated,
            }),
        ))
    }

    pub(super) fn preview_restore(&self, engine: &Engine, id: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(
            body,
            &["hostId", "backupFileName", "scope"],
            &["file", "allowOtherOwner", "recoveryRevision"],
        )?;
        self.check_host(&input)?;
        let backup_file_name = validate_backup_filename(input.text("backupFileName")?)?;
        let scope = input.text("scope")?;
        let file = input.0.get("file").map(|_| input.text("file")).transpose()?;
        let allow_other = optional_bool(&input, "allowOtherOwner")?;
        #[cfg(target_os = "linux")]
        check_restore_permissions(caller, &parse_restore_pick(scope, file)?, allow_other)?;
        let id = crate::web::decoded(id);
        let snap = self.restore_snapshot(engine, &id, backup_file_name, (scope, file), allow_other, caller)?;
        if let Some(review) = &snap.survivor {
            if input.text("recoveryRevision")? != review.revision {
                return Err(error(
                    ErrorCode::PlanStale,
                    "Something changed since the check. Check all servers again.",
                ));
            }
        } else if input.0.get("recoveryRevision").is_some() {
            return Err(invalid_field("recoveryRevision", "Use survivor scope for a guided recovery."));
        }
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
        let access = recovery_access(engine, &id, caller, Route::ExecuteRestore(&id))?;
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
                .restore_snapshot(engine, &id, &backup_file_name, (&scope, file.as_deref()), allow_other, caller)
                .map_err(stale_or_denied)?;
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
            let started = if let Some(review) = snap.survivor {
                engine.start_restore_task(&id, move |engine, _| review.execute(engine, access))
            } else {
                start_restore_job(engine, &id, archive_path, pick, allow_other, access)
            };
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
        let access = recovery_access(engine, &id, caller, Route::ExecuteUndoRestore(&id))?;
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, request_recorded| {
            let preview = lock(&self.plans).claim(plan_id, &caller.id, &self.host_id, "backup_undo_restore")?;
            if preview.targets["profileId"].as_str() != Some(id.as_str()) {
                return Err(error(ErrorCode::PlanStale, "Plan targets a different profile").into());
            }
            let (targets, current_revisions, _) = self.undo_snapshot(engine, &id, caller).map_err(stale_or_denied)?;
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
            let handle = match engine.start_undo_restore_as(&id, access) {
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
        let snap = self.wipe_snapshot(engine, &id, caller)?;
        let plan = lock(&self.plans).preview(&caller.id, &self.host_id, "wipe", snap.targets, snap.revisions, snap.warnings);
        Ok((OK, json!({"plan": plan})))
    }

    /// Answers once every check that can refuse the wipe has passed, with the job that says how it ended: the backup before it can
    /// take minutes, and a client gives up long before that.
    pub(super) fn execute_wipe(&self, engine: &Arc<Engine>, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "planId"], &[])?;
        let plan_id = input.text("planId")?;
        let id = crate::web::decoded(id);
        let access = recovery_access(engine, &id, caller, Route::ExecuteWipe(&id))?;
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, request_recorded| {
            let preview = lock(&self.plans).claim(plan_id, &caller.id, &self.host_id, "wipe")?;
            if preview.targets["profileId"].as_str() != Some(id.as_str()) {
                return Err(error(ErrorCode::PlanStale, "Plan targets a different profile").into());
            }
            let snap = self.wipe_snapshot(engine, &id, caller).map_err(stale_or_denied)?;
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
            self.run_reported_job(event, policy, precreated_job, request_recorded, |done| {
                engine
                    .start_wipe(index, expected, access, done)
                    .map_err(|why| error(ErrorCode::OperationRefused, why))?;
                Ok(json!({"result": "started"}))
            })
            .map_err(ApiFailure::from)
        })
    }

    pub(super) fn preview_prune(&self, engine: &Engine, id: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId"], &[])?;
        self.check_host(&input)?;
        let id = crate::web::decoded(id);
        let snap = self.prune_snapshot(engine, &id, caller)?;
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
        if caller.tool_controls {
            controlled_profile(engine, &id, caller, Route::ExecutePrune(&id))?;
        }
        let policy = MutationPolicy::Safety(SafetyAction::DeleteOldBackups);
        let work = |event: &mut AuditEvent, precreated_job: Option<String>, request_recorded: bool| {
            let preview = lock(&self.plans).claim(plan_id, &caller.id, &self.host_id, "backup_prune")?;
            if preview.targets["profileId"].as_str() != Some(id.as_str()) {
                return Err(error(ErrorCode::PlanStale, "Plan targets a different profile").into());
            }
            let snap = self.prune_snapshot(engine, &id, caller).map_err(stale_or_denied)?;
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

    /// Contract: `POST /api/host/1/profiles/{id}/backups/cancel` `{hostId, requestId}`, operation `backupCancel`,
    /// operate set. Takes the server's backup out of the line while it waits for its turn, whoever asked for it:
    /// `202 {result: "cancelled", profileId, jobId}`. Refused, saying which, once it has started or when none waits.
    pub(super) fn cancel_backup(&self, engine: &Arc<Engine>, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId"], &[])?;
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, request_recorded| {
            let server = controlled_profile(engine, &id, caller, Route::CancelBackup(&id))?;
            self.recheck_backup_operator(caller)?;
            event.operation = "backup_cancel".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(server.name);
            self.run_job(event, policy, precreated_job, request_recorded, || {
                engine
                    .cancel_backup_of(&id)
                    .map_err(|why| error(ErrorCode::OperationRefused, why))?;
                Ok(json!({"profileId": id, "result": "cancelled"}))
            })
            .map_err(ApiFailure::from)
        })
    }

    /// Contract: `POST /api/host/1/profiles/{id}/backups/keep-world/preview` `{hostId}` gives `200 {plan}` with the loss
    /// the owner is asked about in `targets.lost`, and `.../execute` `{hostId, requestId, planId}` settles that one:
    /// `202 {result: "kept", jobId}`. Operation `backupKeepWorld`, operate or backup prune set. Deletes nothing itself,
    /// but the next backup may, so it is refused when that loss is no longer the one the notice tells of.
    pub(super) fn preview_keep_world(&self, engine: &Engine, id: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId"], &[])?;
        self.check_host(&input)?;
        let id = crate::web::decoded(id);
        let (targets, lost) = self.lost_world(engine, &id, caller)?;
        let warnings = crate::checks::keep_world_question(targets["name"].as_str().unwrap_or_default(), &lost).to_vec();
        let revisions = BTreeMap::new();
        let plan = lock(&self.plans).preview(&caller.id, &self.host_id, "backup_keep_world", targets, revisions, warnings);
        Ok((OK, json!({"plan": plan})))
    }

    pub(super) fn execute_keep_world(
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
            let preview = lock(&self.plans).claim(plan_id, &caller.id, &self.host_id, "backup_keep_world")?;
            if preview.targets["profileId"].as_str() != Some(id.as_str()) {
                return Err(error(ErrorCode::PlanStale, "Plan targets a different profile").into());
            }
            let (targets, told) = self.lost_world(engine, &id, caller).map_err(stale_or_denied)?;
            // Not the rest: its players and state change by themselves and mean nothing here.
            if targets["lost"] != preview.targets["lost"] {
                return Err(error(
                    ErrorCode::PlanStale,
                    "The world shrank again after you were asked, so nothing was changed. Look at its checks again.",
                )
                .into());
            }
            event.operation = "backup_keep_world".into();
            event.profile_id = Some(id.clone());
            event.profile_name = targets["name"].as_str().map(str::to_owned);
            event.target = Some(plan_id.into());
            self.run_job(event, policy, precreated_job, request_recorded, || {
                engine.keep_world_told(&id, &told).map_err(|why| error(ErrorCode::PlanStale, why))?;
                Ok(json!({"profileId": id, "result": "kept"}))
            })
            .map_err(ApiFailure::from)
        })
    }

    /// The loss the owner of the server `id` is still asked about, as a plan's targets and as the engine knows it.
    fn lost_world(&self, engine: &Engine, id: &str, caller: &Caller) -> Result<(Value, backup::Shrank)> {
        controlled_profile(engine, id, caller, Route::PreviewKeepWorld(id))?;
        caller.require_access(engine, id, Access::Risky)?;
        self.recheck_backup_operator(caller)?;
        let (_, server, state, players, ..) = profile_live_snapshot(engine, id)?;
        let lost = engine.world_lost(id).ok_or_else(|| {
            let why = format!(
                "Nothing was changed, because {}'s checks no longer say that its world shrank.",
                server.name
            );
            error(ErrorCode::OperationRefused, why)
        })?;
        let targets = json!({
            "profileId": id,
            "name": server.name,
            "state": state.label().to_ascii_lowercase(),
            "playersOnline": players,
            "sizeBytes": lost.kept,
            "lost": {
                "was": lost.was,
                "now": lost.now,
                "since": lost.since.with_timezone(&Utc).to_rfc3339(),
                "shown": lost.since.format("%a %d %b %H:%M").to_string(),
            },
        });
        Ok((targets, lost))
    }

    #[allow(clippy::too_many_arguments)]
    fn restore_snapshot(
        &self,
        engine: &Engine,
        id: &str,
        backup_file_name: &str,
        selection: (&str, Option<&str>),
        allow_other: bool,
        caller: &Caller,
    ) -> Result<RestoreSnapshot> {
        let before = controlled_profile(engine, id, caller, Route::PreviewRestore(id))?;
        let (scope, file) = selection;
        let pick = parse_restore_pick(scope, file)?;
        if scope == "survivor" && allow_other {
            return Err(invalid_field("allowOtherOwner", "Guided recovery requires the exact backup owner."));
        }
        let allow_running = matches!(&pick, Pick::One(target) if crate::engine::restore::safe_while_running(target));
        let (index, server, state, players, run_digest, backing_up) = profile_live_snapshot(engine, id)?;
        if state != State::Stopped && !allow_running {
            return Err(error(ErrorCode::OperationRefused, "Stop the server before restoring"));
        }
        if state != State::Stopped && matches!(&pick, Pick::One(target) if engine.player_online(index, target)) {
            return Err(error(ErrorCode::OperationRefused, crate::engine::restore::PLAYER_ONLINE));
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
        // Before the owner refusal below, which would confirm that a hidden server's backup is there.
        if caller.tool_controls && owner.as_deref().is_some_and(|owner| !visible_endpoints(engine).contains(owner)) {
            return Err(no_archive());
        }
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
        let survivor = if scope == "survivor" {
            matched.retain(|name| Some(name.as_str()) == file);
            Some(
                super::player_ops::recovery::Reviewed::capture(
                    engine,
                    id,
                    backup_file_name,
                    file.unwrap_or_default(),
                    caller.tool_controls,
                    false,
                )
                .map_err(|why| error(ErrorCode::OperationRefused, why))?,
            )
        } else {
            None
        };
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
        let mut targets = json!({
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
        let mut warnings = vec!["The files this restore replaces are kept first, so it can be undone".into()];
        if let Some(review) = &survivor {
            targets["recoveryRevision"] = json!(review.revision);
            targets["replacesProfile"] = json!(review.replaces);
            targets["map"] = json!(server.map);
            targets["profileCrc32"] = json!(format!("{:08x}", review.crc));
            revisions.insert("survivor".into(), review.revision.clone());
            let action = if review.replaces { "Replace" } else { "Create" };
            warnings.push(format!("{action} only {} on {}. Keep all {} servers stopped. The spare and transfer files stay unchanged. Check again here and in game after the restore.",file.unwrap_or_default(),server.map,review.endpoints.len()));
        }
        if backup::is_incomplete(&archive_path, &server.map) {
            warnings.push("This backup is incomplete. Some files were unavailable when it was made.".into());
        }
        if matched.iter().any(|name| backup::is_user_settings(name)) {
            warnings.push("This server keeps the passwords it has now.".into());
        }
        if allow_other && owner.as_deref() != Some(id) {
            warnings.push("This backup isn't marked as this server's own. Check that it is the one you want.".into());
        }
        if matches!(pick, Pick::ModData) {
            warnings.push("Undoing this restore later doesn't change the server's mod list back".into());
        }
        if players > 0 {
            warnings.push("Players are currently online".into());
        }
        recheck_location(&before, &controlled_profile(engine, id, caller, Route::PreviewRestore(id))?)?;
        self.recheck_backup_operator(caller)?;
        if caller.tool_controls && owner.as_deref().is_some_and(|owner| !visible_endpoints(engine).contains(owner)) {
            return Err(no_archive());
        }
        Ok(RestoreSnapshot {
            survivor,
            archive_path,
            pick,
            targets,
            revisions,
            warnings,
        })
    }

    fn undo_snapshot(&self, engine: &Engine, id: &str, caller: &Caller) -> Result<(Value, BTreeMap<String, String>, Vec<String>)> {
        let before = controlled_profile(engine, id, caller, Route::PreviewUndoRestore(id))?;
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
            if !(caller.allows(Set::Host) && caller.allows(Set::Configure) && caller.allows(Set::Credentials))
                && backup::undo_touches_tree(&restore_targets, &restore_targets.staged_settings())
            {
                check_restore_permissions(caller, &Pick::ServerSetup, false)?;
            }
            if !(caller.allows(Set::Configure) && caller.allows(Set::Credentials))
                && (has_note || backup::undo_touches_tree(&restore_targets, &server.ini_dir()))
            {
                check_restore_permissions(caller, &Pick::Settings, false)?;
            }
            if !caller.allows(Set::Configure) && backup::undo_touches_tree(&restore_targets, &server.save_games_dir()) {
                check_restore_permissions(caller, &Pick::ModData, false)?;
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
            "This puts back the files as they were before the last restore, over what is there now".into(),
            "A restore can be undone only once".into(),
        ];
        recheck_location(&before, &controlled_profile(engine, id, caller, Route::PreviewUndoRestore(id))?)?;
        self.recheck_backup_operator(caller)?;
        Ok((targets, revisions, warnings))
    }

    fn wipe_snapshot(&self, engine: &Engine, id: &str, caller: &Caller) -> Result<WipeSnapshot> {
        let before = controlled_profile(engine, id, caller, Route::PreviewWipe(id))?;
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
            vec!["A full backup is made and checked first, then the world and all player data are deleted. If the backup fails, nothing is deleted.".into()];
        if wipeable_files > 0 && !world_exists {
            warnings.push("There are saved files but no world to back them up with, so this wipe will be refused".into());
        }
        if players > 0 {
            warnings.push("Players are currently online".into());
        }
        recheck_location(&before, &controlled_profile(engine, id, caller, Route::PreviewWipe(id))?)?;
        self.recheck_backup_operator(caller)?;
        Ok(WipeSnapshot {
            index,
            server,
            targets,
            revisions,
            warnings,
        })
    }

    fn prune_snapshot(&self, engine: &Engine, id: &str, caller: &Caller) -> Result<PruneSnapshot> {
        let before = controlled_profile(engine, id, caller, Route::PreviewPrune(id))?;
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
        let mut warnings = vec!["Backups made by hand and the newest checked automatic backup are always kept".into()];

        if let Some(other) = shared {
            // shares_backups can include profiles this caller cannot see.
            let sibling = if caller.tool_controls { "another server" } else { &other };
            warnings.push(format!(
                "This backup folder is shared with {sibling}, so nothing is deleted from it."
            ));
        } else {
            // As after a backup: what is kept from before an update or a world that shrank takes no place in the limits.
            let seen = engine.seen_worlds(&active_profile);
            let known = backup::Known {
                mark: engine.world_mark(&active_profile),
                seen: &seen,
            };
            let base = backup::listing_base(&active_profile);
            let (mut candidates, apart) =
                backup::prunable(&folder, base, &active_profile.map, &active_profile.endpoint, known).map_err(|why| {
                    log::warn!("Couldn't read the backup folder of {id} to delete old backups: {why}");
                    error(
                        ErrorCode::OperationRefused,
                        "The backup folder couldn't be read, so nothing was deleted. Check that its drive or share is there, then try again.",
                    )
                })?;
            // As the deletion asks it. One that doesn't open now, or names its server only in its settings, takes no place.
            candidates.retain(|(path, ..)| backup::archive_owner(path).ok().flatten().as_deref() == Some(active_profile.endpoint.as_str()));
            newest_whole = candidates.first().map(|(path, _, _)| path.clone());
            let (apart, candidates): (Vec<_>, Vec<_>) = candidates.into_iter().partition(|(path, ..)| apart.contains(path));
            if !apart.is_empty() {
                warnings.push(format!(
                    "Kept outside the limits, from before a game update or since before the world shrank: {}",
                    apart.len()
                ));
            }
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
            kept_count = apart.len() + candidates.len().saturating_sub(delete_set.len());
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
        recheck_location(&before, &controlled_profile(engine, id, caller, Route::PreviewPrune(id))?)?;
        self.recheck_backup_operator(caller)?;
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
    survivor: Option<super::player_ops::recovery::Reviewed>,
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
    access: RecoveryAccess,
) -> std::result::Result<crate::engine::restore::RestoreHandle, String> {
    #[cfg(test)]
    if let Some(hook) = lock(&RESTORE_TEST_HOOK).take() {
        let endpoint = endpoint.to_owned();
        return engine.start_restore_task(&endpoint, move |engine, server| {
            hook();
            let allow_running = matches!(&pick, Pick::One(file) if crate::engine::restore::safe_while_running(file));
            let held = engine.reserve_restore_as(&server.endpoint, Some(&pick), allow_running, access)?;
            backup::restore_owned(&archive_path, &held.targets, &pick, allow_other)
                .map(|count| crate::engine::restore::restored_message(count, false))
                .map_err(|why| format!("Restore failed: {why}"))
        });
    }
    engine.start_restore_as(endpoint, archive_path, pick, allow_other, access)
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
        return Err(error(ErrorCode::PermissionRequired, "The access key isn't allowed to restore this"));
    }
    Ok(())
}

fn parse_restore_pick(scope: &str, file: Option<&str>) -> Result<Pick> {
    if matches!(scope, "one" | "survivor") {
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

/// How much of the backup folder a search looked at, as clients are told it.
fn looked_at(looked: backup::Looked) -> &'static str {
    match looked {
        backup::Looked::Whole => "whole",
        backup::Looked::Partly => "partly",
        backup::Looked::Closed => "closed",
        backup::Looked::NoFolder => "none",
    }
}

fn resolve_archive_in_dir(folder: &Path, file_name: &str) -> Result<PathBuf> {
    let found = backup::list_sized(folder)
        .into_iter()
        .map(|(path, _, _)| path)
        .find(|path| path.file_name().is_some_and(|name| name == file_name))
        .ok_or_else(no_archive)?;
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
        let deadline = Instant::now() + Duration::from_secs(60);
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
                "backupTest",
                "backupRestore",
                "backupUndoRestore",
                "wipe",
                "backupPrune",
                "backupCancel",
                "backupKeepWorld",
            ] {
                assert_eq!(caps["operations"][op], 1, "missing capability {op}: {caps}");
            }
            assert!(caps["operations"].get("restore").is_none());
        });
    }

    #[test]
    fn guided_survivor_rechecks_evidence_and_restores_only_the_reviewed_entry() {
        let _guard = lock(&crate::web::BACKUP_TEST_LOCK);
        with_fixture("guided-host", |api, engine, _, root| {
            let mut profile = engine.config().servers[0].clone();
            profile.cluster_id = "South".into();
            let sibling = |id: &str, cluster: &str| {
                let s = Server {
                    endpoint: id.into(),
                    folder: root.join(id).to_string_lossy().into_owned(),
                    cluster_id: cluster.into(),
                    map: "Aberration_WP".into(),
                    ..Server::default()
                };
                fs::create_dir_all(s.saves_dir()).unwrap();
                fs::create_dir_all(s.backups_dir()).unwrap();
                s
            };
            let engine = &Engine::new(
                Config {
                    servers: vec![profile.clone(), sibling("beta", "south"), sibling("other", "North")],
                    no_save: true,
                    ..Config::default()
                },
                false,
            );
            engine.live()[2].state = State::Updating;
            let saves = profile.saves_dir();
            let eos = "1234567890abcdef1234567890abcdef";
            let entry = format!("{eos}.arkprofile");
            let spare = format!("{eos}.profilebak");
            let name = "TheIsland_WP_01.01.2026_12.00.00_Manual.zip";
            make_zip(
                &profile.backups_dir(),
                name,
                Some("alpha"),
                &[("TheIsland_WP.ark", b"world"), (&entry, b"rescued"), (&spare, b"not reviewed")],
            );
            fs::write(saves.join(&entry), b"initial").unwrap();
            fs::write(saves.join(&spare), b"untouched").unwrap();
            let investigate = || {
                expect(
                    call(
                        api,
                        engine,
                        "/players/investigate",
                        json!({"hostId":HOST_ID,"scope":"cluster","anchorProfileId":"alpha","eosId":eos}),
                    ),
                    "200 OK",
                )
            };
            let scan = investigate();
            assert!(scan["candidates"][0]["recoveryRevision"].is_null(), "{scan}");
            let test = "/profiles/alpha/backups/test";
            let start = expect(call(api, engine, test, json!({"hostId":HOST_ID,"fileName":name})), "200 OK");
            wait_until(|| {
                expect(
                    call(api, engine, test, json!({"hostId":HOST_ID,"fileName":name,"jobId":start["jobId"]})),
                    "200 OK",
                )["verified"]
                    == true
            });
            let (cluster, base) = crate::launch::cluster_place(&profile);
            let transfers = base.join("clusters").join(cluster);
            fs::create_dir_all(&transfers).unwrap();
            fs::write(transfers.join(eos), b"upload").unwrap();
            assert!(investigate()["candidates"][0]["recoveryRevision"].is_null());
            fs::remove_file(transfers.join(eos)).unwrap();
            let scan = investigate();
            let token = &scan["candidates"][0]["recoveryRevision"];
            assert!(token.is_string(), "{scan}");
            let preview = |token: &Value| {
                call(
                    api,
                    engine,
                    "/profiles/alpha/backups/restore/preview",
                    json!({"hostId":HOST_ID,"scope":"survivor","file":entry,"backupFileName":name,"recoveryRevision":token}),
                )
            };
            let plan = expect(preview(token), "200 OK");
            assert_eq!(plan["plan"]["targets"]["matchedFiles"], json!([entry]));
            let execute = |plan: &Value, request: &str| {
                call(
                    api,
                    engine,
                    "/profiles/alpha/backups/restore/execute",
                    json!({"hostId":HOST_ID,"planId":plan["plan"]["id"],"requestId":request}),
                )
            };
            fs::write(saves.join(&entry), b"changed").unwrap();
            assert_eq!(execute(&plan, "guided-stale").0, "409 Conflict");
            assert_eq!(preview(token).0, "409 Conflict");
            let scan = investigate();
            let plan = expect(preview(&scan["candidates"][0]["recoveryRevision"]), "200 OK");
            let job = expect(execute(&plan, "guided-confirm"), "202 Accepted");
            let wait_job = |job: &Value| {
                let path = format!("/jobs/{}", job["jobId"].as_str().unwrap());
                wait_until(|| {
                    let reply = expect(call(api, engine, &path, Value::Null), "200 OK");
                    assert_ne!(reply["job"]["state"], "failed", "{reply}");
                    reply["job"]["state"] == "succeeded"
                });
            };
            wait_job(&job);
            assert_eq!(engine.live()[2].state, State::Updating);
            engine.live()[2].state = State::Stopped;
            assert_eq!(fs::read(saves.join(&entry)).unwrap(), b"rescued");
            assert_eq!(fs::read(saves.join(&spare)).unwrap(), b"untouched");
            let undo = expect(
                call(
                    api,
                    engine,
                    "/profiles/alpha/backups/undo-restore/preview",
                    json!({"hostId":HOST_ID}),
                ),
                "200 OK",
            );
            wait_job(&expect(
                call(
                    api,
                    engine,
                    "/profiles/alpha/backups/undo-restore/execute",
                    json!({"hostId":HOST_ID,"planId":undo["plan"]["id"],"requestId":"guided-undo"}),
                ),
                "202 Accepted",
            ));
            assert_eq!(fs::read(saves.join(&entry)).unwrap(), b"changed");
            assert_eq!(fs::read(saves.join(&spare)).unwrap(), b"untouched");
            fs::remove_file(saves.join(&entry)).unwrap();
            let scan = investigate();
            let plan = expect(preview(&scan["candidates"][0]["recoveryRevision"]), "200 OK");
            wait_job(&expect(execute(&plan, "guided-create"), "202 Accepted"));
            assert_eq!(fs::read(saves.join(&entry)).unwrap(), b"rescued");
            let undo = expect(
                call(
                    api,
                    engine,
                    "/profiles/alpha/backups/undo-restore/preview",
                    json!({"hostId":HOST_ID}),
                ),
                "200 OK",
            );
            wait_job(&expect(
                call(
                    api,
                    engine,
                    "/profiles/alpha/backups/undo-restore/execute",
                    json!({"hostId":HOST_ID,"planId":undo["plan"]["id"],"requestId":"guided-undo-create"}),
                ),
                "202 Accepted",
            ));
            assert!(!saves.join(&entry).exists());
            assert_eq!(fs::read(saves.join(&spare)).unwrap(), b"untouched");
        });
    }

    #[test]
    fn archive_test_scopes_the_job_and_rechecks_access_and_identity() {
        let _guard = lock(&crate::web::BACKUP_TEST_LOCK);
        with_fixture("archive-test", |api, engine, _, _| {
            let name = "TheIsland_WP_01.01.2026_12.00.00_Manual.zip";
            let dir = engine.config().servers[0].backups_dir();
            let path = make_zip(&dir, name, Some("alpha"), &[("TheIsland_WP.ark", b"world")]);
            let post = |body: Value| {
                api.dispatch_authenticated(
                    engine,
                    "POST",
                    &format!("{BASE}/profiles/alpha/backups/test"),
                    &body.to_string(),
                    super::super::Authentication::Legacy(AUTH),
                    None,
                )
            };
            engine.config().servers[0].tool_access = crate::config::CONTROL;
            let start = json!({"hostId": HOST_ID, "fileName": name});
            for (field, value) in [
                ("hostId", json!("wrong")),
                ("fileName", json!("../save.zip")),
                ("passphrase", json!("forbidden")),
                ("cancel", json!(true)),
                ("jobId", json!("")),
            ] {
                let mut bad = start.clone();
                bad[field] = value;
                assert_ne!(post(bad).0, "200 OK", "{field}");
            }
            let mut unknown = start.clone();
            unknown["jobId"] = json!("abcdef0123456789");
            expect(post(unknown), "404 Not Found");
            let started = expect(post(start.clone()), "200 OK");
            assert_eq!(started["status"], "started");
            let mut poll = start;
            poll["jobId"] = started["jobId"].clone();
            wait_until(|| {
                let reply = expect(post(poll.clone()), "200 OK");
                if reply["status"] == "running" {
                    return false;
                }
                assert_eq!(reply["hostId"], HOST_ID);
                assert_eq!(reply["profileId"], "alpha");
                assert_eq!(reply["fileName"], name);
                assert_eq!(reply["verified"], true, "{reply}");
                true
            });
            engine.config().servers[0].tool_access = crate::config::WATCH_ONLY;
            expect(post(poll.clone()), "403 Forbidden");
            engine.config().servers[0].tool_access = 0;
            expect(post(poll.clone()), "404 Not Found");
            engine.config().servers[0].tool_access = crate::config::CONTROL;
            fs::write(path, b"replacement").unwrap();
            assert_eq!(expect(post(poll), "200 OK")["verified"], false);
        });
    }

    #[test]
    fn restricted_backup_reads_omit_hidden_profiles_and_their_player_matches() {
        with_fixture("hidden-backup", |api, engine, _, _| {
            let dir = engine.config().servers[0].backups_dir();
            let name = "TheIsland_WP_01.01.2026_12.00.00_Manual.zip";
            make_zip(&dir, name, Some("alpha"), &[("0002abc.arkprofile", b"player")]);
            make_zip(
                &dir,
                &name.replace("12.00", "11.00"),
                Some("hidden"),
                &[("0002abc.arkprofile", b"private")],
            );
            let read = |search: bool| {
                let (method, route, body) = if search {
                    (
                        "POST",
                        "backups/player-search",
                        json!({"hostId": HOST_ID, "query": "0002abc"}).to_string(),
                    )
                } else {
                    ("GET", "backups", String::new())
                };
                api.dispatch_authenticated(
                    engine,
                    method,
                    &format!("{BASE}/profiles/alpha/{route}"),
                    &body,
                    super::super::Authentication::Legacy(AUTH),
                    None,
                )
            };
            engine.config().servers[0].tool_access = crate::config::WATCH_ONLY;
            for (search, key) in [(false, "backups"), (true, "results")] {
                let body = expect(read(search), "200 OK");
                assert_eq!(body[key].as_array().unwrap().len(), 1, "{body}");
                assert!(body.to_string().contains(name));
            }
            engine.config().servers[0].tool_access = 0;
            for search in [false, true] {
                expect(read(search), "404 Not Found");
            }
        });
    }

    #[test]
    fn legacy_control_is_required_for_backup_changes_even_after_a_successful_preview() {
        with_fixture("backup-control", |api, engine, _, _| {
            let server = engine.config().servers[0].clone();
            let name = "TheIsland_WP_01.01.2026_10.00.00_Manual.zip";
            let archive = make_zip(&server.backups_dir(), name, Some("alpha"), &[("TheIsland_WP.ark", b"archived")]);
            let post = |route: &str, body: Value| {
                api.dispatch_authenticated(
                    engine,
                    "POST",
                    &format!("{BASE}/profiles/alpha/{route}"),
                    &body.to_string(),
                    super::super::Authentication::Legacy(AUTH),
                    None,
                )
            };
            let preview = json!({"hostId": HOST_ID, "backupFileName": name, "scope": "world"});
            engine.config().servers[0].tool_access = crate::config::CONTROL;
            let plan = expect(post("backups/restore/preview", preview.clone()), "200 OK");
            let execute = json!({"hostId": HOST_ID, "requestId": "revoked-restore", "planId": plan["plan"]["id"]});
            let entries = || {
                fs::read_dir(server.backups_dir())
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name())
                    .collect::<std::collections::BTreeSet<_>>()
            };
            let before = entries();
            engine.config().cli_allow_risky = false;
            expect(post("backups/restore/execute", execute.clone()), "403 Forbidden");
            engine.config().cli_allow_risky = true;
            for (access, status) in [(crate::config::WATCH_ONLY, "403 Forbidden"), (0, "404 Not Found")] {
                engine.config().servers[0].tool_access = access;
                expect(
                    post(
                        "backups/create",
                        json!({"hostId": HOST_ID, "requestId": "restricted-create", "kind": "manual"}),
                    ),
                    status,
                );
                expect(post("backups/restore/preview", preview.clone()), status);
                expect(post("backups/restore/execute", execute.clone()), status);
                for action in ["backups/undo-restore", "wipe", "backups/prune"] {
                    expect(post(&format!("{action}/preview"), json!({"hostId": HOST_ID})), status);
                    expect(post(&format!("{action}/execute"), execute.clone()), status);
                }
            }
            assert_eq!(fs::read(server.saves_dir().join("TheIsland_WP.ark")).unwrap(), b"live-world-data");
            assert!(archive.exists());
            assert_eq!(entries(), before);
        });
    }

    #[test]
    fn restricted_search_and_previews_hide_a_configured_hidden_sibling_but_not_a_visible_one() {
        with_fixture("hidden-sibling", |api, engine, _, root| {
            let alpha = engine.config().servers[0].clone();
            let dir = alpha.backups_dir();
            let beta = Server {
                name: "Private sibling".into(),
                backup_dir: dir.parent().unwrap().to_string_lossy().into_owned(),
                endpoint: "beta".into(),
                map: alpha.map.clone(),
                folder: root.join("beta").to_string_lossy().into_owned(),
                ..Server::default()
            };
            let engine = &Engine::new(
                Config {
                    servers: vec![alpha, beta],
                    no_save: true,
                    ..Config::default()
                },
                false,
            );
            let theirs = "TheIsland_WP_01.01.2026_12.00.00_Manual.zip";
            let ours = "TheIsland_WP_01.01.2026_11.00.00_Manual.zip";
            // The newer backup alone fills the result limit.
            let names: Vec<String> = (0..super::MAX_SEARCH_RESULTS).map(|n| format!("{n}abc.arkprofile")).collect();
            let mut files: Vec<(&str, &[u8])> = names.iter().map(|name| (name.as_str(), b"private".as_slice())).collect();
            files.push(("TheIsland_WP.ark", b"world".as_slice()));
            make_zip(&dir, theirs, Some("beta"), &files);
            make_zip(&dir, ours, Some("alpha"), &[("0002abc.arkprofile", b"player")]);
            let post = |route: &str, body: Value| {
                api.dispatch_authenticated(
                    engine,
                    "POST",
                    &format!("{BASE}/profiles/alpha/{route}"),
                    &body.to_string(),
                    super::super::Authentication::Legacy(AUTH),
                    None,
                )
            };
            let search = || expect(post("backups/player-search", json!({"hostId": HOST_ID, "query": "abc"})), "200 OK");
            let restore = |name: &str| {
                post(
                    "backups/restore/preview",
                    json!({"hostId": HOST_ID, "backupFileName": name, "scope": "world"}),
                )
            };
            engine.config().servers[0].tool_access = crate::config::CONTROL;

            engine.config().servers[1].tool_access = 0;
            let prune = expect(post("backups/prune/preview", json!({"hostId": HOST_ID})), "200 OK");
            assert_eq!(prune["plan"]["targets"]["deleteFiles"], json!([]));
            assert!(prune.to_string().contains("shared with another server"), "{prune}");
            assert!(!prune.to_string().contains("Private sibling"), "{prune}");
            let body = search();
            assert_eq!(body["results"].as_array().unwrap().len(), 1, "{body}");
            assert_eq!(body["results"][0]["backupFileName"], ours);
            assert_eq!(body["truncated"], false, "hidden matches must not fill the limit");
            let missing = restore("TheIsland_WP_01.01.2026_10.00.00_Manual.zip");
            let hidden = restore(theirs);
            assert!(missing.1["error"].is_string(), "{}", missing.1);
            assert_eq!(hidden.0, missing.0, "{}", hidden.1);
            assert_eq!(hidden.1["error"], missing.1["error"]);
            assert_eq!(hidden.1["message"], missing.1["message"]);
            assert_eq!(hidden.1["fields"], missing.1["fields"]);

            engine.config().servers[1].tool_access = crate::config::WATCH_ONLY;
            let body = search();
            assert_eq!(body["results"].as_array().unwrap().len(), super::MAX_SEARCH_RESULTS, "{body}");
            assert_eq!(body["truncated"], true);
            let refused = expect_error(restore(theirs), "409 Conflict", "operation_refused");
            assert_eq!(refused["fields"], json!(["allowOtherOwner"]));

            let previews = ["backups/undo-restore/preview", "wipe/preview", "backups/prune/preview"];
            for route in previews {
                assert_ne!(post(route, json!({"hostId": HOST_ID})).0, "404 Not Found", "{route}");
            }
            engine.config().servers[0].tool_access = 0;
            expect(restore(ours), "404 Not Found");
            for route in previews {
                expect(post(route, json!({"hostId": HOST_ID})), "404 Not Found");
            }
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
    fn download_requires_same_caller_archive_revision_and_ordered_receipts() {
        with_fixture("download-revision", |api, engine, clock, root| {
            let dir = engine.config().servers[0].backups_dir();
            let name = "TheIsland_WP_01.01.2026_12.00.00.zip";
            let data = crate::secure::random_bytes(500_000);
            let zip = make_zip(&dir, name, Some("alpha"), &[("TheIsland_WP.ark", &data)]);
            make_zip(
                &dir,
                "TheIsland_WP_01.01.2026_11.00.00.zip",
                Some("beta"),
                &[("TheIsland_WP.ark", b"w")],
            );
            let list = || expect(call(api, engine, "/profiles/alpha/backups", Value::Null), "200 OK");
            let listing = list();
            let row = &listing["backups"][0];
            assert!(listing["backups"][1]["downloadTicket"].is_null());
            let path = "/profiles/alpha/backups/download";
            let dest = root.join("recovered.zip");
            let start = |row: &Value| crate::host_client::download::Download::new(HOST_ID, "alpha", row, &dest).unwrap();
            let mut download = start(row);
            let first = download.request();
            expect_error(
                request(api, engine, path, first.clone(), OTHER),
                "409 Conflict",
                "revision_conflict",
            );
            let mut wrong = first.clone();
            wrong["offset"] = json!(1);
            expect_error(call(api, engine, path, wrong), "409 Conflict", "revision_conflict");
            let chunk = expect(call(api, engine, path, first.clone()), "200 OK");
            assert!(!download.receive(&chunk).unwrap());
            assert!(!dest.exists());
            assert!(download.receive(&chunk).is_err());
            let last = expect(call(api, engine, path, download.request()), "200 OK");
            assert!(download.receive(&last).unwrap());
            assert!(fs::read(&dest).unwrap() == fs::read(&zip).unwrap());
            assert!(crate::host_client::download::Download::new(HOST_ID, "alpha", row, &dest).is_err());
            fs::remove_file(&dest).unwrap();
            let mut interrupted = start(row);
            assert!(!interrupted.receive(&chunk).unwrap());
            fs::remove_file(&zip).unwrap();
            make_zip(&dir, name, Some("alpha"), &[("TheIsland_WP.ark", &data)]);
            expect_error(call(api, engine, path, interrupted.request()), "409 Conflict", "revision_conflict");
            drop(interrupted);
            assert!(!dest.exists());
            assert!(!fs::read_dir(root)
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().ends_with(".part")));
            let fresh = start(&list()["backups"][0]);
            clock.advance(600_001);
            expect_error(call(api, engine, path, fresh.request()), "409 Conflict", "revision_conflict");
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
    fn a_player_search_says_how_much_of_the_folder_it_looked_at() {
        with_fixture("player-search-folder", |api, engine, _, root| {
            let dir = engine.config().servers[0].backups_dir();
            make_zip(
                &dir,
                "TheIsland_WP_01.01.2026_12.00.00.zip",
                Some("alpha"),
                &[("0002abc.arkprofile", b"profile")],
            );
            let search = || {
                let body = json!({"hostId": HOST_ID, "query": "0002abc"});
                let found = expect(call(api, engine, "/profiles/alpha/backups/player-search", body), "200 OK");
                let place = root.file_name().unwrap().to_string_lossy().into_owned();
                assert!(!found.to_string().contains(&place), "no path: {found}");
                (found["folder"].clone(), found["results"].as_array().unwrap().len())
            };
            assert_eq!(search(), (json!("whole"), 1));
            fs::remove_dir_all(&dir).unwrap();
            assert_eq!(search(), (json!("none"), 0));
            // A file in its place can't be opened as a folder, like one on a share that is away or refuses.
            fs::write(&dir, "").unwrap();
            assert_eq!(search(), (json!("closed"), 0));
        });
        // A listing that fails halfway can't be made here.
        assert_eq!(super::looked_at(backup::Looked::Partly), "partly");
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
            wait_until(|| job(api, engine, &exec)["state"] != "running");
            assert_eq!(job(api, engine, &exec)["state"], "succeeded");
        });
    }

    /// Runs `work` in the next wipe started for another PC on `engine`, once that has been answered.
    fn once_wipe_answered(engine: &Engine, work: impl FnOnce() + Send + 'static) {
        let folder = engine.config().servers[0].folder.clone();
        lock(&crate::engine::backups::STARTED_WIPES).push((folder, Box::new(work)));
    }

    fn wipe(api: &HostApi<'_>, engine: &Arc<Engine>, request: &str) -> Reply {
        let preview = call(api, engine, "/profiles/alpha/wipe/preview", json!({"hostId": HOST_ID}));
        let plan = expect(preview, "200 OK")["plan"]["id"].clone();
        let body = json!({"hostId": HOST_ID, "requestId": request, "planId": plan});
        call(api, engine, "/profiles/alpha/wipe/execute", body)
    }

    fn job(api: &HostApi<'_>, engine: &Arc<Engine>, reply: &Value) -> Value {
        let path = format!("/jobs/{}", reply["jobId"].as_str().unwrap());
        expect(call(api, engine, &path, Value::Null), "200 OK")["job"].take()
    }

    #[test]
    fn a_wipe_is_answered_before_its_backup_and_the_same_request_never_wipes_twice() {
        with_fixture("wipe-job", |api, engine, _, _| {
            let server = engine.config().servers[0].clone();
            let world = server.saves_dir().join("TheIsland_WP.ark");
            let archives = || backup::list(&server.backups_dir()).len();
            let (release, held) = mpsc::channel::<()>();
            once_wipe_answered(engine, move || {
                let _ = held.recv_timeout(Duration::from_secs(60));
            });

            let preview = call(api, engine, "/profiles/alpha/wipe/preview", json!({"hostId": HOST_ID}));
            let plan = expect(preview, "200 OK")["plan"]["id"].clone();
            let body = json!({"hostId": HOST_ID, "requestId": "wipe-once", "planId": plan});
            let again = || call(api, engine, "/profiles/alpha/wipe/execute", body.clone());
            let taken = expect(again(), "202 Accepted");
            assert_ne!(taken["result"], "wiped", "an older client must not be told it is over");
            assert_eq!(job(api, engine, &taken)["state"], "running");
            assert!(world.exists() && archives() == 0, "the backup comes after the answer");
            assert_eq!(
                expect(again(), "202 Accepted"),
                taken,
                "the same request finds the wipe that is going on"
            );
            // Nor can another start beside it.
            let other = call(api, engine, "/profiles/alpha/wipe/preview", json!({"hostId": HOST_ID}));
            expect_error(other, "409 Conflict", "operation_refused");

            drop(release);
            wait_until(|| job(api, engine, &taken)["state"] != "running");
            assert_eq!(job(api, engine, &taken)["state"], "succeeded");
            assert!(!world.exists() && archives() == 1);
            assert_eq!(engine.state_of(0), Some(State::Stopped), "given back before the job ends");

            fs::write(&world, b"the new world").unwrap();
            assert_eq!(expect(again(), "202 Accepted"), taken);
            assert_eq!(engine.state_of(0), Some(State::Stopped));
            assert!(world.exists() && archives() == 1, "the world made since is left alone");
            assert!(lock(&engine.notices).list().is_empty());
        });
    }

    #[test]
    fn a_wipe_refused_by_a_check_is_answered_so_and_one_that_fails_later_says_why_in_its_job() {
        with_fixture("wipe-fails", |api, engine, _, root| {
            // Apart from the saves, so that the backups can be taken away alone.
            engine.config().servers[0].backup_dir = root.join("backups").to_string_lossy().into_owned();
            fs::create_dir_all(engine.config().servers[0].backups_dir()).unwrap();
            let server = engine.config().servers[0].clone();
            let world = server.saves_dir().join("TheIsland_WP.ark");
            let kept = fs::read(&world).unwrap();
            // Checked by the wipe itself, not the plan: files with no world to back them up with.
            fs::remove_file(&world).unwrap();
            let why = expect_error(wipe(api, engine, "no-world"), "409 Conflict", "operation_refused");
            assert!(why["message"].as_str().unwrap().contains("no world to back them up with"), "{why}");
            assert!(lock(&engine.notices).list().is_empty(), "whoever asked was told");
            fs::write(&world, &kept).unwrap();

            let backups = server.backups_dir();
            once_wipe_answered(engine, move || {
                fs::remove_dir_all(&backups).unwrap();
                fs::write(&backups, b"no folder").unwrap();
            });
            let mut failures = vec![(
                expect(wipe(api, engine, "no-backup"), "202 Accepted"),
                "couldn't be backed up first, so nothing was wiped. The server's console on the PC it runs on says why",
            )];
            wait_until(|| job(api, engine, &failures[0].0)["state"] != "running");
            fs::remove_file(server.backups_dir()).unwrap();
            fs::create_dir_all(server.backups_dir()).unwrap();

            once_wipe_answered(engine, || panic!("a wipe that panics"));
            failures.push((expect(wipe(api, engine, "panics"), "202 Accepted"), "stopped unexpectedly"));
            wait_until(|| job(api, engine, &failures[1].0)["state"] != "running");
            for (reply, said) in &failures {
                let job = job(api, engine, reply);
                assert_eq!(job["state"], "failed");
                assert!(job["message"].as_str().unwrap().contains(said), "{job}");
                let told = lock(&engine.notices)
                    .list()
                    .iter()
                    .filter(|notice| notice.text.contains(said))
                    .count();
                assert_eq!(told, 1, "the server's own PC is told too");
            }
            assert_eq!(fs::read(&world).unwrap(), kept);
            assert_eq!(engine.state_of(0), Some(State::Stopped));
        });
    }

    #[test]
    fn a_wipe_whose_permission_is_withdrawn_after_the_answer_deletes_nothing() {
        type Withdraw = fn(&Engine);
        let denied = "Control access and permission for risky actions are required";
        let moved = "couldn't be backed up first";
        let ways: [(&str, &str, Withdraw); 3] = [
            ("risky", denied, |engine| engine.config().cli_allow_risky = false),
            ("control", denied, |engine| {
                engine.config().servers[0].tool_access = crate::config::WATCH_ONLY
            }),
            ("moved", moved, |engine| engine.config().servers[0].endpoint = "another".into()),
        ];
        for (tag, why, withdraw) in ways {
            with_fixture(&format!("wipe-withdrawn-{tag}"), |api, engine, _, _| {
                {
                    let mut config = engine.config();
                    config.cli_allow_risky = true;
                    config.servers[0].tool_access = crate::config::CONTROL;
                }
                let server = engine.config().servers[0].clone();
                let world = server.saves_dir().join("TheIsland_WP.ark");
                let post = |route: &str, body: Value| {
                    api.dispatch_authenticated(
                        engine,
                        "POST",
                        &format!("{BASE}/profiles/alpha/wipe/{route}"),
                        &body.to_string(),
                        super::super::Authentication::Legacy(AUTH),
                        None,
                    )
                };
                let plan = expect(post("preview", json!({"hostId": HOST_ID})), "200 OK");
                let held = engine.clone();
                once_wipe_answered(engine, move || withdraw(&held));
                let body = json!({"hostId": HOST_ID, "requestId": tag, "planId": plan["plan"]["id"]});
                let taken = expect(post("execute", body), "202 Accepted");
                wait_until(|| job(api, engine, &taken)["state"] != "running");
                let job = job(api, engine, &taken);
                assert_eq!(job["state"], "failed", "{tag}");
                assert!(job["message"].as_str().unwrap().contains(why), "{tag}: {job}");
                assert_eq!(backup::list(&server.backups_dir()).len(), 1, "{tag}: refused after the backup");
                assert_eq!(fs::read(&world).unwrap(), b"live-world-data", "{tag}");
                assert_eq!(engine.state_of(0), Some(State::Stopped), "{tag}");
                let told = lock(&engine.notices)
                    .list()
                    .iter()
                    .filter(|notice| notice.text.contains("Server wipe: not done"))
                    .count();
                assert_eq!(told, 1, "{tag}");
            });
        }
    }

    #[test]
    fn nothing_else_gets_in_between_the_answer_and_the_wipe() {
        with_fixture("wipe-alone", |api, engine, _, _| {
            let server = engine.config().servers[0].clone();
            let world = server.saves_dir().join("TheIsland_WP.ark");
            let plan = || {
                let preview = call(api, engine, "/profiles/alpha/wipe/preview", json!({"hostId": HOST_ID}));
                expect(preview, "200 OK")["plan"]["id"].clone()
            };
            let execute = |request: &str, plan: &Value| {
                let body = json!({"hostId": HOST_ID, "requestId": request, "planId": plan});
                call(api, engine, "/profiles/alpha/wipe/execute", body)
            };
            let (first, second) = (plan(), plan());
            let (release, held) = mpsc::channel::<()>();
            once_wipe_answered(engine, move || {
                let _ = held.recv_timeout(Duration::from_secs(60));
            });
            let taken = expect(execute("first", &first), "202 Accepted");

            // Asked for before the first began, by a plan of its own.
            assert_eq!(execute("second", &second).0, "409 Conflict");
            assert_eq!(execute("first-plan-again", &first).0, "409 Conflict");
            // Each refused for the hold, not for something this server lacks.
            let backup = engine.backup_as(0, Some("alpha"), crate::engine::BackupKind::Manual);
            let restore = engine.reserve_restore("alpha", Some(&backup::Pick::World), false);
            for (refusal, said) in [
                (engine.start(0, Some("alpha")).err(), "Try again once that's done"),
                (backup.err(), "another task is already running"),
                (restore.err(), "current task to finish before restoring"),
                (engine.wipe_as(0, &server, false).err(), "wait for its other work to finish"),
            ] {
                assert!(refusal.as_ref().is_some_and(|why| why.contains(said)), "{said}: {refusal:?}");
            }
            assert!(engine.file_work_running(), "closing the Hub waits for it");
            assert_eq!(fs::read(&world).unwrap(), b"live-world-data");

            drop(release);
            wait_until(|| job(api, engine, &taken)["state"] != "running");
            assert_eq!(job(api, engine, &taken)["state"], "succeeded");
            assert!(!world.exists() && backup::list(&server.backups_dir()).len() == 1);
            assert!(!engine.file_work_running());
        });
    }

    #[test]
    fn a_wipe_the_hub_closed_on_is_never_called_done() {
        let root = own_dir("wipe-closed");
        let state_dir = root.join("state");
        fs::create_dir_all(&state_dir).unwrap();
        let clock = Arc::new(TestClock::new(1_700_000_000_000));
        let random = TestRandom::new(72);
        let open = || HostApi::open_with_key(&state_dir, HOST_ID.into(), b"backup-fixture", &clock, &random, 8).unwrap();
        let engine = backup_engine(&root);
        let (release, held) = mpsc::channel::<()>();
        once_wipe_answered(&engine, move || {
            let _ = held.recv_timeout(Duration::from_secs(60));
        });
        let api = open();
        let taken = expect(wipe(&api, &engine, "closed-on"), "202 Accepted");
        drop(api);
        let api = open();
        assert_eq!(job(&api, &engine, &taken)["state"], "unknown");
        drop(release);
        wait_until(|| engine.state_of(0) == Some(State::Stopped));
        assert_eq!(job(&api, &engine, &taken)["state"], "unknown");
    }

    #[test]
    fn the_list_says_why_a_backup_is_kept_and_says_nothing_for_the_rest() {
        with_fixture("list-kept", |api, engine, _, _| {
            let dir = engine.config().servers[0].backups_dir();
            let day = |days: i64| (chrono::Local::now() - chrono::TimeDelta::days(days)).format("%d.%m.%Y_%H.%M.%S");
            for (days, size) in [(5, 4 << 20), (4, 4 << 20), (3, 1 << 20), (2, 1 << 20), (1, 1 << 20)] {
                let name = format!("TheIsland_WP_{}.zip", day(days));
                make_zip(&dir, &name, Some("alpha"), &[("TheIsland_WP.ark", &vec![0; size])]);
            }
            let kept = || -> Vec<Value> {
                let list = expect(call(api, engine, "/profiles/alpha/backups", Value::Null), "200 OK");
                let mut rows = list["backups"].as_array().unwrap().clone();
                rows.sort_by_key(|row| row["utc"].as_str().unwrap().to_owned());
                rows.iter().map(|row| row.get("keptFor").cloned().unwrap_or_default()).collect()
            };
            let shrank = json!("world_shrank");
            assert_eq!(
                kept(),
                [shrank.clone(), shrank, json!("after_world_shrank"), Value::Null, Value::Null]
            );
            let server = engine.config().servers[0].clone();
            engine.accept_world(&server);
            let after = kept();
            assert!(after[3..].iter().all(Value::is_null), "{after:?}");
        });
    }

    #[test]
    fn a_prune_leaves_the_backups_from_before_a_world_shrank() {
        with_fixture("prune-shrank", |api, engine, _, _| {
            let dir = engine.config().servers[0].backups_dir();
            let day = |days: i64| (chrono::Local::now() - chrono::TimeDelta::days(days)).format("%d.%m.%Y_%H.%M.%S");
            let make = |days: i64, size: usize| {
                let world = vec![0; size];
                make_zip(
                    &dir,
                    &format!("TheIsland_WP_{}.zip", day(days)),
                    Some("alpha"),
                    &[("TheIsland_WP.ark", &world)],
                )
            };
            for (days, size) in [(5, 4 << 20), (4, 4 << 20), (3, 1 << 20), (2, 1 << 20), (1, 1 << 20)] {
                make(days, size);
            }
            let preview = || {
                expect(
                    call(api, engine, "/profiles/alpha/backups/prune/preview", json!({"hostId": HOST_ID})),
                    "200 OK",
                )
            };
            let plan = preview();
            assert_eq!(plan["plan"]["targets"]["deleteFiles"], json!([]), "{plan}");
            assert_eq!(plan["plan"]["targets"]["keptCount"], 5);
            assert!(plan.to_string().contains("before the world shrank: 3"), "{plan}");
            // Once its owner says the new world is the one they want, the ordinary limit of two is back.
            let server = engine.config().servers[0].clone();
            engine.accept_world(&server);
            assert_eq!(preview()["plan"]["targets"]["deleteFiles"].as_array().unwrap().len(), 3);
        });
    }

    /// Automatic backups of alpha, one for each world size, a day apart with the last made a day ago.
    fn daily(engine: &Engine, sizes: &[usize]) -> Vec<PathBuf> {
        let dir = engine.config().servers[0].backups_dir();
        let made = |(back, size): (usize, &usize)| {
            let at = chrono::Local::now() - chrono::TimeDelta::days((sizes.len() - back) as i64);
            let name = format!("TheIsland_WP_{}.zip", at.format("%d.%m.%Y_%H.%M.%S"));
            make_zip(&dir, &name, Some("alpha"), &[("TheIsland_WP.ark", &vec![0; *size])])
        };
        sizes.iter().enumerate().map(made).collect()
    }

    fn name_of(path: &Path) -> String {
        path.file_name().unwrap().to_string_lossy().into_owned()
    }

    const NOT_READ: &str =
        "The backup folder couldn't be read, so nothing was deleted. Check that its drive or share is there, then try again.";

    #[test]
    fn a_prune_is_refused_when_the_folder_cannot_be_listed() {
        with_fixture("prune-unlisted", |api, engine, _, _| {
            let host = json!({"hostId": HOST_ID});
            let preview = || call(api, engine, "/profiles/alpha/backups/prune/preview", host.clone());
            expect(preview(), "200 OK");
            let all = daily(engine, &[4 << 20, 4 << 20, 4 << 20, 4 << 20, 1 << 20]);
            // The small world is all that shows the loss, so without it those from before it look like any other.
            let plan = expect(preview(), "200 OK");
            assert_eq!(plan["plan"]["targets"]["deleteFiles"], json!([]), "{plan}");
            backup::UNLISTED.set(Some(name_of(&all[4])));
            let partly = preview();
            let run = json!({"hostId": HOST_ID, "requestId": "prune-partly", "planId": plan["plan"]["id"]});
            let ran = call(api, engine, "/profiles/alpha/backups/prune/execute", run);
            backup::UNLISTED.take();
            assert_eq!(expect_error(ran, "409 Conflict", "plan_stale")["message"], NOT_READ);
            assert_eq!(expect_error(partly, "409 Conflict", "operation_refused")["message"], NOT_READ);
            assert!(all.iter().all(|path| path.exists()));
        });
    }

    #[cfg(windows)]
    #[test]
    fn a_prune_is_refused_when_the_folder_is_a_link_that_leads_nowhere() {
        with_fixture("prune-link-away", |api, engine, _, root| {
            let (dir, gone) = (engine.config().servers[0].backups_dir(), root.join("gone"));
            fs::remove_dir_all(&dir).unwrap();
            fs::create_dir(&gone).unwrap();
            assert!(crate::paths::junction(&dir, &gone));
            fs::remove_dir(&gone).unwrap();
            let host = json!({"hostId": HOST_ID});
            let reply = call(api, engine, "/profiles/alpha/backups/prune/preview", host);
            assert_eq!(expect_error(reply, "409 Conflict", "operation_refused")["message"], NOT_READ);
        });
    }

    #[test]
    fn a_prune_leaves_a_backup_alone_that_the_limits_cannot_read() {
        with_fixture("prune-unread", |api, engine, _, _| {
            let all = daily(engine, &[1 << 20; 4]);
            let dir = engine.config().servers[0].backups_dir();
            // It opens when asked whose it is, but not when asked what it holds.
            backup::UNREAD.set(Some(name_of(&all[0])));
            assert_eq!(backup::archive_owner(&all[0]).unwrap().as_deref(), Some("alpha"));
            assert_eq!(backup::counts(&dir, "TheIsland_WP", "alpha", None).unmanaged, 1);

            let host = json!({"hostId": HOST_ID});
            let plan = expect(call(api, engine, "/profiles/alpha/backups/prune/preview", host), "200 OK");
            let files = plan["plan"]["targets"]["deleteFiles"].as_array().unwrap();
            let files: Vec<&str> = files.iter().map(|file| file["fileName"].as_str().unwrap()).collect();
            assert_eq!(files, [name_of(&all[1])]);
            let run = json!({"hostId": HOST_ID, "requestId": "prune-unread", "planId": plan["plan"]["id"]});
            expect(call(api, engine, "/profiles/alpha/backups/prune/execute", run), "202 Accepted");
            backup::UNREAD.take();
            assert_eq!(all.iter().map(|path| path.exists()).collect::<Vec<_>>(), [true, false, true, true]);
        });
    }

    #[test]
    fn a_backup_that_names_its_server_only_in_its_settings_is_neither_pruned_nor_counted() {
        // The limit is two. First the oldest one is unmarked, then the newest.
        for unmarked in [0, 2] {
            with_fixture("prune-unmarked", |api, engine, _, _| {
                let all = daily(engine, &[1 << 20; 3]);
                let settings = json!({"endpoint": "alpha"}).to_string();
                let entries = [
                    ("TheIsland_WP.ark", vec![0; 1 << 20]),
                    (backup::SETTINGS_FILE, settings.into_bytes()),
                ];
                let entries = entries.each_ref().map(|(name, bytes)| (*name, bytes.as_slice()));
                let dir = all[unmarked].parent().unwrap();
                fs::remove_file(&all[unmarked]).unwrap();
                make_zip(dir, &name_of(&all[unmarked]), None, &entries);
                assert_eq!(
                    backup::counts(dir, "TheIsland_WP", "alpha", None).unmanaged,
                    0,
                    "it is known as alpha's"
                );
                let plan = expect(
                    call(api, engine, "/profiles/alpha/backups/prune/preview", json!({"hostId": HOST_ID})),
                    "200 OK",
                );
                assert_eq!(plan["plan"]["targets"]["deleteFiles"], json!([]), "{unmarked}: {plan}");
            });
        }
    }

    /// A world of 4 MB that came back at 1 MB, as the server's checks know it.
    fn lose_world(engine: &Engine) {
        engine.live()[0].shrank = Some(backup::Shrank {
            was: 4 << 20,
            now: 1 << 20,
            since: chrono::Local::now(),
            kept: 9 << 20,
            trimmed: false,
            at_start: false,
            dinos: false,
        });
    }

    #[test]
    fn a_new_world_is_kept_only_for_the_loss_the_plan_told_of() {
        with_fixture("keep-world", |api, engine, _, _| {
            let post = |verb: &str, body: Value| call(api, engine, &format!("/profiles/alpha/backups/keep-world/{verb}"), body);
            let preview = || post("preview", json!({"hostId": HOST_ID}));
            let execute = |request: &str, plan: &Value| {
                post(
                    "execute",
                    json!({"hostId": HOST_ID, "requestId": request, "planId": plan["plan"]["id"]}),
                )
            };
            let none = expect_error(preview(), "409 Conflict", "operation_refused");
            assert!(none["message"].as_str().unwrap().contains("Nothing was changed"), "{none}");

            lose_world(engine);
            let plan = expect(preview(), "200 OK");
            let warnings = plan["plan"]["warnings"].to_string();
            assert!(warnings.contains("shrank from 4.0 MB to 1.0 MB"), "{warnings}");
            assert!(warnings.contains("This uses the normal backup limits again"), "{warnings}");
            engine.live()[0].shrank.as_mut().unwrap().now = 0;
            let gone = expect(preview(), "200 OK")["plan"]["warnings"].to_string();
            assert!(gone.contains("world of 4.0 MB was gone when it started."), "{gone}");
            engine.live()[0].shrank.as_mut().unwrap().now = 1 << 20;
            // Another backup of the same world, and its server starting, change nothing about the question.
            {
                let mut live = engine.live();
                live[0].shrank.as_mut().unwrap().kept += 1 << 20;
                live[0].state = crate::engine::State::Running;
            }
            // Lost once more before the click arrives.
            let told = engine.live()[0].shrank.clone();
            engine.live()[0].shrank.as_mut().unwrap().now = 1 << 10;
            let stale = expect_error(execute("keep-stale", &plan), "409 Conflict", "plan_stale");
            assert!(stale["message"].as_str().unwrap().contains("shrank again"), "{stale}");
            assert!(engine.live()[0].shrank.is_some() && engine.config().world_marks.is_empty());

            engine.live()[0].shrank = told;
            let plan = expect(preview(), "200 OK");
            engine.live()[0].shrank.as_mut().unwrap().kept += 1 << 20;
            let done = expect(execute("keep-1", &plan), "202 Accepted");
            assert_eq!((&done["result"], &done["profileId"]), (&json!("kept"), &json!("alpha")));
            assert!(engine.live()[0].shrank.is_none() && !engine.config().world_marks.is_empty());
            expect(execute("keep-1", &plan), "202 Accepted");
            expect_error(execute("keep-2", &plan), "409 Conflict", "plan_used");

            let log = fs::read_to_string(lock(&api.state).dir.join("host-audit.jsonl")).unwrap();
            let kept: Vec<_> = log.lines().filter(|line| line.contains("backup_keep_world")).collect();
            assert!(!kept.is_empty() && kept.iter().all(|line| line.contains("alpha")), "{log}");
        });
    }

    #[test]
    fn keeping_a_new_world_needs_control_and_risky_actions() {
        with_fixture("keep-world-access", |api, engine, _, _| {
            lose_world(engine);
            let post = |route: &str, body: Value| {
                api.dispatch_authenticated(
                    engine,
                    "POST",
                    &format!("{BASE}/profiles/alpha/backups/{route}"),
                    &body.to_string(),
                    super::super::Authentication::Legacy(AUTH),
                    None,
                )
            };
            engine.config().cli_allow_risky = true;
            engine.config().servers[0].tool_access = crate::config::CONTROL;
            let plan = expect(post("keep-world/preview", json!({"hostId": HOST_ID})), "200 OK");
            let execute = json!({"hostId": HOST_ID, "requestId": "keep-refused", "planId": plan["plan"]["id"]});
            let refused = |status: &str| {
                expect(post("keep-world/preview", json!({"hostId": HOST_ID})), status);
                expect(post("keep-world/execute", execute.clone()), status);
            };
            engine.config().cli_allow_risky = false;
            refused("403 Forbidden");
            engine.config().cli_allow_risky = true;
            for (access, status) in [(crate::config::WATCH_ONLY, "403 Forbidden"), (0, "404 Not Found")] {
                engine.config().servers[0].tool_access = access;
                refused(status);
                expect(post("cancel", json!({"hostId": HOST_ID, "requestId": "cancel-refused"})), status);
            }
            assert!(engine.live()[0].shrank.is_some(), "the notice still asks");
        });
    }

    #[test]
    fn only_a_backup_that_still_waits_is_cancelled() {
        with_fixture("cancel-backup", |api, engine, _, _| {
            let cancel = |request: &str| {
                call(
                    api,
                    engine,
                    "/profiles/alpha/backups/cancel",
                    json!({"hostId": HOST_ID, "requestId": request}),
                )
            };
            let refused = |request: &str, why: &str| {
                let body = expect_error(cancel(request), "409 Conflict", "operation_refused");
                assert!(body["message"].as_str().unwrap().contains(why), "{body}");
            };
            refused("cancel-none", "nothing to cancel");
            let turns = ["x", "y"].map(|other| engine.backup_line.try_enter(false, other).unwrap());
            expect(
                call(
                    api,
                    engine,
                    "/profiles/alpha/backups/create",
                    json!({"hostId": HOST_ID, "requestId": "create-1", "kind": "manual"}),
                ),
                "202 Accepted",
            );
            wait_until(|| engine.live()[0].backup_waiting.is_some());
            let done = expect(cancel("cancel-1"), "202 Accepted");
            assert_eq!(done["result"], "cancelled", "{done}");
            wait_until(|| engine.live()[0].backup_waiting.is_none());
            assert!(backup::list(&engine.config().servers[0].backups_dir()).is_empty());
            // One that began is left alone.
            engine.live()[0].backing_up = true;
            refused("cancel-late", "has already started");
            assert!(engine.live()[0].backing_up);
            drop(turns);

            let log = fs::read_to_string(lock(&api.state).dir.join("host-audit.jsonl")).unwrap();
            assert!(
                log.lines().any(|line| line.contains("backup_cancel") && line.contains("alpha")),
                "{log}"
            );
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
        // dispatch_at uses legacy tool access even while the state database is unavailable.
        engine.config().servers[0].tool_access = 0;
        expect(post("backups/prune/preview", json!({"hostId": identity.id})), "404 Not Found");
        engine.config().servers[0].tool_access = crate::config::CONTROL;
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
    fn scoped_restore_jobs_require_the_issuing_key_and_a_current_grant() {
        use crate::host::{
            api::{operators, Authentication},
            requests::{BeginRequestJob, Request, RequestRetention},
        };
        with_fixture("scoped-job", |api, engine, clock, root| {
            let dir = root.join("state");
            let now = chrono::Utc::now();
            let mint = |id: &str, set| {
                let (_, token) = operators::mint(&dir, id.into(), vec![set], 1, id.into(), now).unwrap();
                operators::authenticate(&dir, Some(&format!("Bearer {token}")), now).unwrap()
            };
            let owner = mint("restore-owner", operators::Set::BackupRestore);
            let other = mint("other-key", operators::Set::BackupRestore);
            let start = |id: &str, op: &str| {
                let request = Request {
                    id,
                    caller: &owner.id,
                    host: HOST_ID,
                    operation: op,
                    body: &json!({"hostId": HOST_ID}),
                };
                let BeginRequestJob::Recorded(job) = lock(&api.state)
                    .db_mut()
                    .begin_request_with_job(request, RequestRetention::default(), clock, api.random)
                    .unwrap()
                else {
                    panic!("expected a new job")
                };
                job.id
            };
            let poll = |id: &str, key: &operators::Key| {
                api.dispatch_authenticated(
                    engine,
                    "GET",
                    &format!("/api/host/1/jobs/{id}"),
                    "",
                    Authentication::Operator(key),
                    None,
                )
            };
            let restore = start("restore-1", "/api/host/1/profiles/alpha/backups/restore/execute");
            let wipe = start("wipe-1", "/api/host/1/profiles/alpha/wipe/execute");
            expect(poll(&restore, &owner), "200 OK");
            expect(poll(&restore, &other), "404 Not Found");
            expect(poll(&wipe, &owner), "404 Not Found");
            operators::revoke(&dir, &owner.id).unwrap();
            expect_error(poll(&restore, &owner), "403 Forbidden", "permission_required");
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn backup_download_requires_explicit_access_and_stops_after_revocation() {
        use crate::host::api::{
            operators::{self, Set},
            Authentication,
        };
        with_fixture("backup-download-access", |api, engine, _, root| {
            let dir = root.join("state");
            let now = chrono::Utc::now();
            let mint = |id: &str, sets| {
                let (_, token) = operators::mint(&dir, id.into(), sets, 1, id.into(), now).unwrap();
                operators::authenticate(&dir, Some(&format!("Bearer {token}")), now).unwrap()
            };
            let limited = mint("zip", vec![Set::BackupList, Set::BackupDownload]);
            let broad = mint("operator", vec![Set::Read, Set::Operate, Set::BackupVerify]);
            let name = "TheIsland_WP_01.01.2026_12.00.00.zip";
            make_zip(
                &engine.config().servers[0].backups_dir(),
                name,
                Some("alpha"),
                &[("TheIsland_WP.ark", &crate::secure::random_bytes(500_000))],
            );
            let list = |key: &operators::Key| {
                expect(
                    api.dispatch_authenticated(
                        engine,
                        "GET",
                        "/api/host/1/profiles/alpha/backups",
                        "",
                        Authentication::Operator(key),
                        None,
                    ),
                    "200 OK",
                )
            };
            let read = |key: &operators::Key, request: Value| {
                api.dispatch_authenticated(
                    engine,
                    "POST",
                    "/api/host/1/profiles/alpha/backups/download",
                    &request.to_string(),
                    Authentication::Operator(key),
                    None,
                )
            };
            let denied = list(&broad);
            assert_eq!(denied["backupGrants"]["download"], false);
            assert!(denied["backups"][0]["downloadTicket"].is_null());
            let allowed = list(&limited);
            assert_eq!(allowed["backupGrants"]["download"], true);
            let mut receiver =
                crate::host_client::download::Download::new(HOST_ID, "alpha", &allowed["backups"][0], &root.join("file.zip")).unwrap();
            expect_error(read(&broad, receiver.request()), "403 Forbidden", "permission_required");
            assert!(!receiver.receive(&expect(read(&limited, receiver.request()), "200 OK")).unwrap());
            let (_, token) = operators::rotate(&dir, &limited.id, None, None, None, now).unwrap();
            let rotated = operators::authenticate(&dir, Some(&format!("Bearer {token}")), now).unwrap();
            expect_error(read(&rotated, receiver.request()), "409 Conflict", "revision_conflict");
            let refreshed = list(&rotated);
            let mut fresh =
                crate::host_client::download::Download::new(HOST_ID, "alpha", &refreshed["backups"][0], &root.join("fresh.zip")).unwrap();
            assert!(!fresh.receive(&expect(read(&rotated, fresh.request()), "200 OK")).unwrap());
            operators::revoke(&dir, &rotated.id).unwrap();
            expect_error(read(&rotated, fresh.request()), "403 Forbidden", "permission_required");
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn backup_routes_enforce_read_and_operate_permission_sets() {
        use crate::host::api::{operators, Authentication};
        with_fixture("backup-permissions", |api, engine, _, root| {
            let dir = root.join("state");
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

            // Each narrow grant is independent. Invalid requests are still useful here:
            // only the authorized route should reach request validation.
            for (i, (grant, granted)) in [
                (operators::Set::BackupList, "list"),
                (operators::Set::BackupDownload, "download"),
                (operators::Set::BackupVerify, "verify"),
                (operators::Set::BackupRestore, "restore"),
                (operators::Set::BackupWipe, "wipe"),
                (operators::Set::BackupPrune, "prune"),
            ]
            .into_iter()
            .enumerate()
            {
                let (_, token) = operators::mint(&dir, format!("narrow-{i}"), vec![grant], 1, "limited".into(), now).unwrap();
                let key = operators::authenticate(&dir, Some(&format!("Bearer {token}")), now).unwrap();
                assert!(!key.reads() && !key.operates());
                let call = |method: &str, tail: &str, body: &str| {
                    api.dispatch_authenticated(
                        engine,
                        method,
                        &format!("/api/host/1/profiles/alpha/{tail}"),
                        body,
                        Authentication::Operator(&key),
                        None,
                    )
                };
                let listing = call("GET", "backups", "");
                if granted == "list" {
                    let body = expect(listing, "200 OK");
                    assert_eq!(
                        body["backupGrants"],
                        json!({
                            "list":true, "verify":false, "restore":false, "wipe":false, "prune":false, "create":false,
                            "download":false, "manageRemoteCopies":false
                        })
                    );
                } else {
                    expect_error(listing, "403 Forbidden", "permission_required");
                }
                for (action, route) in [
                    ("list", "backups/player-search"),
                    ("download", "backups/download"),
                    ("verify", "backups/test"),
                    ("restore", "backups/restore/preview"),
                    ("restore", "backups/undo-restore/preview"),
                    ("wipe", "wipe/preview"),
                    ("prune", "backups/prune/preview"),
                    ("create", "backups/create"),
                    ("start", "start"),
                ] {
                    let reply = call("POST", route, "{}");
                    if granted == action {
                        assert_ne!(reply.0, "403 Forbidden", "{granted} {route}");
                    } else {
                        expect_error(reply, "403 Forbidden", "permission_required");
                    }
                }
                if granted == "restore" {
                    expect(
                        call(
                            "POST",
                            "backups/restore/preview",
                            &json!({"hostId": HOST_ID, "backupFileName": zip_name, "scope":"world"}).to_string(),
                        ),
                        "200 OK",
                    );
                }
            }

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
