//! Host API lifecycle operations: single-profile start/update/check-fix and two-step bulk workflows.

use std::{
    collections::BTreeMap,
    sync::{
        mpsc::{self, TryRecvError},
        Arc, Mutex,
    },
};

use chrono::{DateTime, Local};
use serde_json::{json, Value};

use crate::{
    checks::{self, Fix},
    engine::{
        After, CheckConfirmation as Confirmation, CheckFixAccess as FixAccess, CheckFixError as FixError, CheckFixResult as FixResult,
        Engine, Outcome, RestartAuth, State, BULK_RESTART_REASON,
    },
};

use super::{
    super::{
        audit::{AuditEvent, AuditOutcome, MutationPolicy, SafetyAction},
        canonical_digest,
        error::ErrorCode,
        jobs::JobState,
        Clock,
    },
    error, invalid_field, job_reply, lock, profiles, safety_state_failure, stops, Access, ApiFailure, Caller, HostApi, Input, Result,
    MAX_MINUTES, OK,
};

#[cfg(target_os = "linux")]
use super::operators;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BulkOp {
    Stop,
    Restart,
    Update,
}

impl BulkOp {
    pub(super) fn plan_name(self) -> &'static str {
        match self {
            Self::Stop => "bulk_stop_all",
            Self::Restart => "bulk_restart_all",
            Self::Update => "bulk_update_all",
        }
    }

    pub(super) fn policy(self) -> MutationPolicy {
        match self {
            Self::Stop => MutationPolicy::Safety(SafetyAction::Stop),
            Self::Restart | Self::Update => MutationPolicy::Privileged,
        }
    }
}

pub(super) enum TrackedLifecycle {
    Start(TrackedStart),
    Update(TrackedUpdate),
    Bulk(TrackedBulk),
}

pub(super) struct TrackedStart {
    profile: String,
    initial_generation: u64,
    last_failure: Option<DateTime<Local>>,
    auth: Option<RestartAuth>,
    denied: Option<Arc<Mutex<Option<String>>>>,
    event: AuditEvent,
    outcome: Option<JobState>,
}

pub(super) struct TrackedUpdate {
    done: mpsc::Receiver<bool>,
    event: AuditEvent,
    outcome: Option<JobState>,
}

pub(super) struct TrackedBulk {
    stops: Vec<(stops::Run, Option<JobState>)>,
    updates: Vec<(mpsc::Receiver<bool>, Option<bool>)>,
    queued_restarts: Vec<QueuedRestartTarget>,
    auth: Option<RestartAuth>,
    denied: Option<Arc<Mutex<Option<String>>>>,
    event: AuditEvent,
    outcome: Option<JobState>,
    unknown_since_ms: Option<i64>,
}

struct QueuedRestartTarget {
    profile: String,
    initial_generation: u64,
    last_failure: Option<DateTime<Local>>,
    outcome: Option<JobState>,
}

impl TrackedLifecycle {
    pub(super) fn job_id(&self) -> Option<&str> {
        self.event().job_id.as_deref()
    }

    pub(super) fn event(&self) -> &AuditEvent {
        match self {
            Self::Start(item) => &item.event,
            Self::Update(item) => &item.event,
            Self::Bulk(item) => &item.event,
        }
    }

    pub(super) fn cancellable(&self, engine: &Engine) -> bool {
        match self {
            Self::Bulk(bulk) => {
                bulk.stops.iter().any(|(run, done)| done.is_none() && run.cancellable(engine))
                    || bulk.queued_restarts.iter().any(|target| {
                        target.outcome.is_none()
                            && engine.queued_restart_control(&target.profile, target.initial_generation, bulk.auth.as_ref(), false)
                    })
            }
            Self::Start(_) | Self::Update(_) => false,
        }
    }

    pub(super) fn cancel(&self, engine: &Engine) -> bool {
        let Self::Bulk(bulk) = self else {
            return false;
        };
        let mut any = false;
        for (run, done) in &bulk.stops {
            if done.is_none() {
                // The run owns a countdown token. A later job can use the same endpoint.
                any |= run.cancel(engine);
            }
        }
        for target in &bulk.queued_restarts {
            if target.outcome.is_none() {
                any |= engine.queued_restart_control(&target.profile, target.initial_generation, bulk.auth.as_ref(), true);
            }
        }
        any
    }

    pub(super) fn set_outcome(&mut self, outcome: JobState) {
        match self {
            Self::Start(item) => item.outcome = Some(outcome),
            Self::Update(item) => item.outcome = Some(outcome),
            Self::Bulk(item) => item.outcome = Some(outcome),
        }
    }

    fn outcome(&self) -> Option<JobState> {
        match self {
            Self::Start(item) => item.outcome,
            Self::Update(item) => item.outcome,
            Self::Bulk(item) => item.outcome,
        }
    }
}

impl super::ApiState {
    pub(super) fn refresh_lifecycle(&mut self, engine: &Engine, clock: &dyn Clock) -> Result<()> {
        let mut result = Ok(());
        let mut index = 0;
        while index < self.lifecycle.len() {
            match self.refresh_lifecycle_item(index, engine, clock) {
                Ok(true) => {
                    let item = self.lifecycle.swap_remove(index);
                    if let Some(outcome) = item.outcome() {
                        self.audit_result(clock, item.event(), stops::audit_outcome(outcome));
                    }
                }
                Ok(false) => index += 1,
                Err(why) => {
                    result = Err(why);
                    index += 1;
                }
            }
        }
        result
    }

    fn refresh_lifecycle_item(&mut self, index: usize, engine: &Engine, clock: &dyn Clock) -> Result<bool> {
        let (observed, cancellable) = match &mut self.lifecycle[index] {
            TrackedLifecycle::Start(item) => (item.observe(engine), false),
            TrackedLifecycle::Update(item) => (item.observe(), false),
            TrackedLifecycle::Bulk(bulk) => bulk.observe(engine, clock),
        };
        if let Some(outcome) = observed {
            self.lifecycle[index].set_outcome(outcome);
        }
        let outcome = self.lifecycle[index].outcome();
        let Some(id) = self.lifecycle[index].job_id().map(str::to_owned) else {
            return Ok(outcome.is_some());
        };
        if let Some(outcome) = outcome {
            let outcome = if outcome == JobState::Cancelled && !self.db().job(&id)?.cancellable_now {
                JobState::Unknown
            } else {
                outcome
            };
            self.lifecycle[index].set_outcome(outcome);
            self.finish_job(&id, outcome, clock)?;
            return Ok(true);
        }
        if !cancellable && self.db().job(&id)?.cancellable_now {
            let job = self.db_mut().mark_job_not_cancellable(&id, clock)?;
            self.publish(&job);
        }
        Ok(false)
    }
}

impl TrackedStart {
    fn observe(&mut self, engine: &Engine) -> Option<JobState> {
        if self.outcome.is_some() {
            return self.outcome;
        }
        if let Some(reason) = self.denied.as_ref().and_then(|denied| lock(denied).clone()) {
            // The worker already retired the denied token. Another request may now own the profile.
            self.event.cause = Some(reason);
            return Some(JobState::Failed);
        }
        let snapshot = profile_live_snapshot(engine, &self.profile);
        let Some((_, state, run_generation, last_failure, start_waiting, start_retry, _)) = snapshot else {
            return Some(JobState::Unknown);
        };
        if let Some(auth) = &self.auth {
            if start_waiting && run_generation == self.initial_generation {
                if let Err(reason) = auth.check() {
                    engine.cancel_guarded_start(&self.profile, auth);
                    self.event.cause = Some(reason);
                    return Some(JobState::Failed);
                }
            }
        }
        if run_generation > self.initial_generation && state == State::Running {
            return Some(JobState::Succeeded);
        }
        let new_failure = last_failure.is_some_and(|at| Some(at) != self.last_failure);
        if new_failure || start_retry.is_some_and(|(_, waiting)| waiting) {
            return Some(JobState::Failed);
        }
        if (run_generation > self.initial_generation && state == State::Starting)
            || start_waiting
            || start_retry.is_some()
            || state.is_steam_job()
        {
            return None;
        }
        if state == State::Stopped {
            return Some(JobState::Failed);
        }
        None
    }
}

impl TrackedUpdate {
    fn observe(&mut self) -> Option<JobState> {
        if self.outcome.is_some() {
            return self.outcome;
        }
        match self.done.try_recv() {
            Ok(true) => Some(JobState::Succeeded),
            Ok(false) | Err(TryRecvError::Disconnected) => Some(JobState::Failed),
            Err(TryRecvError::Empty) => None,
        }
    }
}

impl TrackedBulk {
    fn observe(&mut self, engine: &Engine, clock: &dyn Clock) -> (Option<JobState>, bool) {
        if self.outcome.is_some() {
            return (self.outcome, false);
        }
        if let Some(reason) = self.denied.as_ref().and_then(|denied| lock(denied).clone()) {
            self.cancel_pending(engine);
            self.event.cause = Some(reason);
            return (Some(JobState::Failed), false);
        }
        if let Some(auth) = &self.auth {
            let any_pending_restart = self.stops.iter().any(|(run, done)| done.is_none() && !run.has_restarted(engine))
                || self.queued_restarts.iter().any(|target| {
                    target.outcome.is_none()
                        && profile_live_snapshot(engine, &target.profile).is_some_and(|(_, _, gen, ..)| gen <= target.initial_generation)
                });
            if any_pending_restart {
                if let Err(reason) = auth.check() {
                    self.cancel_pending(engine);
                    self.event.cause = Some(reason);
                    return (Some(JobState::Failed), false);
                }
            }
        }

        let mut any_running = false;
        let mut any_cancellable = false;
        let mut any_failed = false;
        let mut any_unknown = false;
        let mut all_cancelled = true;
        let mut total = 0usize;

        for (run, done) in &mut self.stops {
            total += 1;
            if done.is_none() {
                let (observed, cancellable) = run.observe(engine);
                any_cancellable |= cancellable;
                if let Some(state) = observed {
                    if state != JobState::Unknown {
                        *done = Some(state);
                    } else {
                        any_unknown = true;
                    }
                } else {
                    any_running = true;
                }
            }
            match *done {
                Some(JobState::Failed) => {
                    any_failed = true;
                    all_cancelled = false;
                }
                Some(JobState::Unknown) => {
                    any_unknown = true;
                    all_cancelled = false;
                }
                Some(JobState::Cancelled) => {}
                Some(_) => all_cancelled = false,
                None => all_cancelled = false,
            }
        }

        for (rx, done) in &mut self.updates {
            total += 1;
            all_cancelled = false;
            if done.is_none() {
                match rx.try_recv() {
                    Ok(ok) => *done = Some(ok),
                    Err(TryRecvError::Disconnected) => *done = Some(false),
                    Err(TryRecvError::Empty) => any_running = true,
                }
            }
            if *done == Some(false) {
                any_failed = true;
            }
        }

        for target in &mut self.queued_restarts {
            total += 1;
            if target.outcome.is_none() {
                any_cancellable |= engine.queued_restart_control(&target.profile, target.initial_generation, self.auth.as_ref(), false);
                match observe_queued_restart(engine, target) {
                    Some(JobState::Unknown) => any_unknown = true,
                    Some(state) => target.outcome = Some(state),
                    None => any_running = true,
                }
            }
            all_cancelled &= target.outcome == Some(JobState::Cancelled);
            match target.outcome {
                Some(JobState::Failed) => any_failed = true,
                Some(JobState::Unknown) => any_unknown = true,
                _ => {}
            }
        }

        if any_running {
            self.unknown_since_ms = None;
            return (None, any_cancellable);
        }
        if any_unknown {
            let now = clock.now_ms();
            let since = *self.unknown_since_ms.get_or_insert(now);
            if now.saturating_sub(since) < stops::UNKNOWN_GRACE_MS {
                return (None, any_cancellable);
            }
        } else {
            self.unknown_since_ms = None;
        }
        let final_state = if total == 0 {
            JobState::Succeeded
        } else if any_failed {
            JobState::Failed
        } else if any_unknown {
            JobState::Unknown
        } else if all_cancelled {
            JobState::Cancelled
        } else {
            JobState::Succeeded
        };
        (Some(final_state), false)
    }

    fn cancel_pending(&self, engine: &Engine) {
        let Some(auth) = &self.auth else { return };
        for (run, done) in &self.stops {
            if done.is_none() {
                run.cancel(engine);
                engine.cancel_guarded_start(run.profile(), auth);
            }
        }
        for target in &self.queued_restarts {
            if target.outcome.is_none() {
                engine.queued_restart_control(&target.profile, target.initial_generation, Some(auth), true);
                engine.cancel_guarded_start(&target.profile, auth);
            }
        }
    }
}

fn observe_queued_restart(engine: &Engine, target: &QueuedRestartTarget) -> Option<JobState> {
    let snapshot = profile_live_snapshot(engine, &target.profile)?;
    let (index, state, run_generation, last_failure, start_waiting, start_retry, start_hold) = snapshot;
    let newer_run = run_generation > target.initial_generation;
    if newer_run && state == State::Running {
        return Some(JobState::Succeeded);
    }
    let new_failure = last_failure.is_some_and(|at| Some(at) != target.last_failure);
    if new_failure || start_retry.is_some_and(|(_, waiting)| waiting) {
        return Some(JobState::Failed);
    }
    // start_waiting already includes the queue. Never lock it after pending_restarts.
    let pending = lock(&engine.pending_restarts).contains(&index);
    let live_busy = {
        let config = engine.config();
        let live = engine.live();
        config
            .servers
            .get(index)
            .filter(|s| s.endpoint == target.profile)
            .and_then(|_| live.get(index))
            .is_some_and(|entry| {
                entry.bulk_restart.is_some()
                    || entry.after_stop
                    || entry.stop_after.is_some()
                    || entry.state == State::Stopping
                    || entry.state.is_steam_job()
            })
    };
    if (newer_run && state == State::Starting) || pending || live_busy || start_waiting || start_retry.is_some() {
        return None;
    }
    if state == State::Stopped && start_hold.is_some() {
        return Some(JobState::Failed);
    }
    Some(JobState::Unknown)
}

#[allow(clippy::type_complexity)]
fn profile_live_snapshot(
    engine: &Engine,
    id: &str,
) -> Option<(
    usize,
    State,
    u64,
    Option<DateTime<Local>>,
    bool,
    Option<(u64, bool)>,
    Option<String>,
)> {
    let config = engine.config();
    let live = engine.live();
    let (index, server) = config
        .servers
        .iter()
        .enumerate()
        .find(|(_, server)| !id.is_empty() && server.endpoint == id)?;
    let entry = live.get(index)?;
    Some((
        index,
        entry.state,
        entry.run_generation,
        entry.last_failure.as_ref().map(|(at, _)| *at),
        // Inspect both sides of the handoff together. The worker claims the retry token
        // and removes the queue entry while holding these same locks.
        entry.start_waiting || lock(&engine.queue).iter().any(|job| job.index() == index && job.starts_server()),
        entry.start_retry,
        engine.launch_hold(server),
    ))
}

fn state_label(state: State) -> String {
    state.label().to_ascii_lowercase()
}

fn outcome_label(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Started => "started",
        Outcome::Queued => "queued",
        Outcome::Completed(_) => "completed",
    }
}

impl HostApi<'_> {
    /// Builds a caller attribution & recheck guard for queued restarts when the caller is an operator key.
    #[cfg(target_os = "linux")]
    pub(super) fn restart_auth(
        &self,
        caller: &Caller,
        required_sets: &[operators::Set],
        engine: &Arc<Engine>,
    ) -> Option<(RestartAuth, Arc<Mutex<Option<String>>>)> {
        use chrono::TimeZone;
        let operator = caller.operator.clone()?;
        let dir = lock(&self.state).dir.clone();
        let clock = self.clock.clone();
        let required = required_sets.to_vec();
        let required_names: Vec<&'static str> = required_sets
            .iter()
            .map(|set| match set {
                operators::Set::Read => "read",
                operators::Set::Operate => "operate",
                operators::Set::BackupList => "backuplist",
                operators::Set::BackupDownload => "backupdownload",
                operators::Set::BackupVerify => "backupverify",
                operators::Set::BackupRestore => "backuprestore",
                operators::Set::BackupPrune => "backupprune",
                operators::Set::BackupWipe => "backupwipe",
                operators::Set::Configure => "configure",
                operators::Set::Files => "files",
                operators::Set::Credentials => "credentials",
                operators::Set::Host => "host",
            })
            .collect();
        let denied = Arc::new(Mutex::new(None));
        let denied_flag = denied.clone();
        let shared_state = Arc::downgrade(&self.state);
        let shared_engine = Arc::downgrade(engine);
        let notify_clock = self.clock.clone();
        let on_denied: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |reason: &str| {
            {
                let mut slot = lock(&denied_flag);
                if slot.is_none() {
                    *slot = Some(reason.to_string());
                }
            }
            if let (Some(api_state), Some(engine)) = (shared_state.upgrade(), shared_engine.upgrade()) {
                if let Ok(mut state) = api_state.try_lock() {
                    let _ = state.refresh_stops(&engine, notify_clock.as_ref());
                }
            }
        });
        let auth = RestartAuth::new(
            caller.kind,
            caller.id.clone(),
            required_names,
            move || {
                let Some(now) = chrono::Utc.timestamp_millis_opt(clock.now_ms()).single() else {
                    return Err("Host time cannot be represented".into());
                };
                if operator.verify(&dir, &required, now) {
                    Ok(())
                } else {
                    Err("The access key expired, was revoked or replaced, or lacks the required permission".into())
                }
            },
            Some(on_denied),
        );
        Some((auth, denied))
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn restart_auth(&self, _caller: &Caller, _engine: &Arc<Engine>) -> Option<(RestartAuth, Arc<Mutex<Option<String>>>)> {
        None
    }

    pub(super) fn restart_auth_operate(&self, caller: &Caller, engine: &Arc<Engine>) -> Option<(RestartAuth, Arc<Mutex<Option<String>>>)> {
        #[cfg(target_os = "linux")]
        {
            self.restart_auth(caller, &[operators::Set::Operate], engine)
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.restart_auth(caller, engine)
        }
    }

    pub(super) fn start_profile(&self, engine: &Arc<Engine>, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId"], &["emptyStartRevision"])?;
        let approval = input
            .0
            .get("emptyStartRevision")
            .map(|value| {
                value
                    .as_str()
                    .filter(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                    .ok_or_else(|| invalid_field("emptyStartRevision", "Review the empty mod list again"))
            })
            .transpose()?;
        let id = crate::web::decoded(id);
        if approval.is_some()
            && (!caller.allows_check_permission(crate::checks::Permission::Configure)
                || caller.access(&profiles::snapshot(engine, &id)?.0, Access::Control).is_err())
        {
            return Err(error(
                ErrorCode::PermissionRequired,
                "Starting once without mods requires configuration and start permissions",
            ));
        }
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, request_recorded| {
            let (index, name) = profiles::find(engine, &id)?;
            let (_, _, initial_generation, last_failure, ..) = profile_live_snapshot(engine, &id).ok_or_else(profiles::no_server)?;
            event.operation = if approval.is_some() { "start_empty_once" } else { "start" }.into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(name);
            let (job_id, unrecorded) = {
                let mut state = lock(&self.state);
                self.start_job(&mut state, event, policy, precreated_job, request_recorded, false)?
            };
            let auth_pair = self.restart_auth_operate(caller, engine);
            let mut inserted = false;
            let start = if let Some(revision) = approval {
                engine.start_empty_once(index, &id, revision)
            } else {
                engine.start_outcome_guarded(index, Some(&id), None, None, || {
                    inserted = true;
                    if let Some((auth, _)) = &auth_pair {
                        engine.register_restart_auth(&id, auth.clone());
                    }
                })
            };
            match start {
                Ok(outcome) => {
                    engine.end_auto_start_pause_as(&id);
                    let (auth, denied) = match auth_pair.filter(|_| inserted) {
                        Some((auth, denied)) => (Some(auth), Some(denied)),
                        None => (None, None),
                    };
                    let mut state = lock(&self.state);
                    state.lifecycle.push(TrackedLifecycle::Start(TrackedStart {
                        profile: id.clone(),
                        initial_generation,
                        last_failure,
                        auth,
                        denied,
                        event: event.clone(),
                        outcome: None,
                    }));
                    Ok(job_reply(
                        json!({"result": outcome_label(outcome), "profileId": id}),
                        job_id.as_deref(),
                        unrecorded,
                    ))
                }
                Err(why) => {
                    let mut state = lock(&self.state);
                    let clock = self.clock.as_ref();
                    if let Some(job_id) = &event.job_id {
                        let _ = state.finish_job(job_id, JobState::Failed, clock);
                    }
                    state.audit_result(clock, event, AuditOutcome::Failed);
                    Err(ApiFailure::from(error(ErrorCode::OperationRefused, why)))
                }
            }
        })
    }

    pub(super) fn update_profile(&self, engine: &Arc<Engine>, id: &str, path: &str, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId"], &["validate"])?;
        let validate = match input.0.get("validate") {
            Some(value) => value.as_bool().ok_or_else(|| invalid_field("validate", "Expected a boolean"))?,
            None => false,
        };
        let id = crate::web::decoded(id);
        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, request_recorded| {
            let (index, name) = profiles::find(engine, &id)?;
            event.operation = "update".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(name);
            let (job_id, unrecorded) = {
                let mut state = lock(&self.state);
                self.start_job(&mut state, event, policy, precreated_job, request_recorded, false)?
            };
            let (tx, rx) = mpsc::channel();
            // A running server is warned, saved, stopped, updated and started again; a file check needs it stopped.
            let auth = self.restart_auth_operate(caller, engine).map(|(auth, _)| auth);
            let begun = match (engine.state_of(index), validate) {
                (Some(State::Stopped), _) => engine
                    .update_as_authorized(index, Some(&id), validate, Some(tx), auth)
                    .map(|outcome| (outcome, None)),
                (Some(State::Running), true) => Err("Stop the server before checking its files".to_string()),
                // As for stop and restart on this route, the per-server tool access is not asked of a host caller.
                (Some(State::Running), false) => engine
                    .update_running_as_authorized(index, &id, None, false, Some(tx), auth)
                    .map(|restart| (Outcome::Started, Some(restart))),
                (state, _) => Err(crate::web::busy_for_update(state)),
            };
            match begun {
                Ok((outcome, restart)) => {
                    let mut state = lock(&self.state);
                    state.lifecycle.push(TrackedLifecycle::Update(TrackedUpdate {
                        done: rx,
                        event: event.clone(),
                        outcome: None,
                    }));
                    let mut reply = json!({"result": outcome_label(outcome), "profileId": id, "validate": validate});
                    if let Some((minutes, also)) = restart {
                        reply["minutes"] = json!(minutes);
                        reply["restart"] = json!(true);
                        reply["alsoRestarting"] = json!(also);
                    }
                    Ok(job_reply(reply, job_id.as_deref(), unrecorded))
                }
                Err(why) => {
                    let mut state = lock(&self.state);
                    let clock = self.clock.as_ref();
                    if let Some(job_id) = &event.job_id {
                        let _ = state.finish_job(job_id, JobState::Failed, clock);
                    }
                    state.audit_result(clock, event, AuditOutcome::Failed);
                    Err(ApiFailure::from(error(ErrorCode::OperationRefused, why)))
                }
            }
        })
    }

    pub(super) fn apply_check_fix(
        &self,
        engine: &Arc<Engine>,
        id: &str,
        check_id: &str,
        path: &str,
        body: &str,
        caller: &Caller,
    ) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId"], &["minutes", "reason", "confirm", "confirmGroup"])?;
        self.check_host(&input)?;
        let _ = input.request_id()?;
        let minutes = match input.0.get("minutes") {
            Some(value) => Some(
                value
                    .as_u64()
                    .filter(|&m| m <= MAX_MINUTES)
                    .ok_or_else(|| invalid_field("minutes", "Minutes must be a whole number from 0 to 120"))? as u32,
            ),
            None => None,
        };
        let reason = input.0.get("reason").map(|_| input.text("reason")).transpose()?.unwrap_or_default();
        let confirm = input.0.get("confirm").map(|_| input.text("confirm")).transpose()?;
        let confirm_group = match input.0.get("confirmGroup") {
            Some(value) => Some(value.as_bool().ok_or_else(|| invalid_field("confirmGroup", "Expected a boolean"))?),
            None => None,
        };
        let id = crate::web::decoded(id);
        let check_id = crate::web::decoded(check_id);

        // A caller under the tool controls never learns of a hidden server's checks.
        let (server_name, server_state, server_visible, server_controls) = {
            let config = engine.config();
            let live = engine.live();
            let (index, server) = config
                .servers
                .iter()
                .enumerate()
                .find(|(_, s)| !id.is_empty() && s.endpoint == id)
                .ok_or_else(profiles::no_server)?;
            let state = live.get(index).map_or(State::Stopped, |entry| entry.state);
            (
                server.name.clone(),
                state,
                crate::ipc::visible(server),
                crate::ipc::controls(server),
            )
        };
        if caller.tool_controls && !server_visible {
            return Err(profiles::hidden_server());
        }

        let fix = find_check_fix(engine, &id, &check_id, caller.tool_controls)
            .ok_or_else(|| error(ErrorCode::OperationRefused, "No fixable check has that id for this profile").with_fields(["checkId"]))?;

        if fix.permission().is_some_and(|perm| !caller.allows_check_permission(perm)) {
            return Ok(forbidden(
                "permission_required",
                "The access key lacks the required permission",
                &[],
            ));
        }

        if matches!(fix, Fix::GetRuntime) {
            return Ok((OK, json!({"link": checks::RUNTIME_LINK, "checkId": check_id, "profileId": id})));
        }
        if fix.opens() {
            return Err(error(ErrorCode::OperationRefused, checks::OPENS_A_PAGE).with_fields(["checkId"]));
        }
        let warning = matches!(fix, Fix::UpdateAnyway(_)).then_some(checks::PLUGINS_MAY_NOT_LOAD);
        let fix = fix.plain();

        if caller.tool_controls && !server_controls {
            return Ok(forbidden("watch_only", "This server is set to Watch only.", &[]));
        }

        let confirmation = match &fix {
            Fix::Restart(_) | Fix::Update(_) => match minutes {
                Some(minutes) => Confirmation::Restart {
                    minutes,
                    reason,
                    after: if matches!(fix, Fix::Update(_)) {
                        After::UpdateRestart
                    } else {
                        After::Restart
                    },
                },
                None => Confirmation::None,
            },
            Fix::RestartNeeded(_) | Fix::UpdateAnyway(_) if confirm_group == Some(true) => Confirmation::Group,
            _ => Confirmation::None,
        };

        // A web password or legacy key gets the per-server tool controls and the risky-action switch, checked before
        // a job is recorded. Operator keys and socket administrators were checked against their permission sets
        // above; a zero-minute restart still names its server.
        if caller.tool_controls {
            if let Err(refusal) = engine.enforce_fix_access(&fix, &confirmation, confirm) {
                return map_fix_error(refusal);
            }
        } else if let (Fix::Restart(endpoint) | Fix::Update(endpoint), Confirmation::Restart { minutes: 0, .. }) = (&fix, &confirmation) {
            if confirm != Some(endpoint.as_str()) {
                return Err(invalid_field("confirm", "Set confirm to the server id for a zero-minute restart."));
            }
        }
        match &fix {
            Fix::Restart(_) if minutes.is_none() => {
                return Ok((
                    OK,
                    json!({"confirmationRequired": "restart", "profileId": id, "update": false, "checkId": check_id}),
                ));
            }
            Fix::Update(_) if minutes.is_none() && server_state == State::Running => {
                return Ok((
                    OK,
                    json!({"confirmationRequired": "restart", "profileId": id, "update": true, "warning": warning, "checkId": check_id}),
                ));
            }
            Fix::RestartNeeded(endpoints) | Fix::UpdateAnyway(endpoints) if confirm_group != Some(true) => {
                return Ok((
                    OK,
                    json!({"confirmationRequired": "group", "profiles": endpoints, "update": matches!(fix, Fix::UpdateAnyway(_)),
                        "warning": warning, "checkId": check_id}),
                ));
            }
            _ => {}
        }

        let policy = MutationPolicy::Privileged;
        self.mutate_with_job(engine, &input, caller, path, policy, |event, precreated_job, request_recorded| {
            event.operation = "apply_check_fix".into();
            event.profile_id = Some(id.clone());
            event.profile_name = Some(server_name.clone());
            event.target = Some(check_id.clone());
            let restart_auth = self.restart_auth_operate(caller, engine).map(|(auth, _)| auth);
            self.run_job(event, policy, precreated_job, request_recorded, || {
                let access = FixAccess {
                    enforce_tool_access: caller.tool_controls,
                    confirm,
                    restart_auth,
                };
                match engine.apply_check_fix_with_access(&fix, |perm| caller.allows_check_permission(perm), confirmation, access) {
                    Ok(FixResult::Applied) => Ok(json!({"result": "applied", "checkId": check_id, "profileId": id})),
                    Ok(FixResult::Link(url)) => Ok(json!({"link": url, "checkId": check_id, "profileId": id})),
                    Ok(FixResult::ConfirmRestart { update, .. }) => {
                        Ok(json!({"confirmationRequired": "restart", "profileId": id, "update": update, "checkId": check_id}))
                    }
                    Ok(FixResult::ConfirmGroup(profiles)) => {
                        Ok(json!({"confirmationRequired": "group", "profiles": profiles, "checkId": check_id}))
                    }
                    Err(FixError::NotFound(message)) => Err(error(ErrorCode::ServerNotFound, message)),
                    Err(FixError::ConfirmationRequired { field, message }) => Err(invalid_field(field, &message)),
                    Err(other) => Err(error(ErrorCode::OperationRefused, other.into_message())),
                }
            })
            .map_err(ApiFailure::from)
        })
    }

    pub(super) fn preview_bulk(&self, engine: &Arc<Engine>, op: BulkOp, body: &str, caller: &Caller) -> Result<(u16, Value)> {
        let optional: &[&str] = match op {
            BulkOp::Restart => &["cluster", "minutes", "reason", "update"],
            BulkOp::Update => &["cluster", "minutes", "reason", "oneFirst"],
            BulkOp::Stop => &["cluster", "minutes", "reason"],
        };
        let input = Input::read(body, &["hostId"], optional)?;
        self.check_host(&input)?;
        let cluster = match input.0.get("cluster") {
            Some(_) => {
                let value = input.text("cluster")?;
                if value.is_empty() {
                    return Err(invalid_field("cluster", "Cluster id cannot be empty"));
                }
                Some(value)
            }
            None => None,
        };
        let minutes = match input.0.get("minutes") {
            Some(value) => Some(
                value
                    .as_u64()
                    .filter(|&m| m <= MAX_MINUTES)
                    .ok_or_else(|| invalid_field("minutes", "Minutes must be a whole number from 0 to 120"))? as u32,
            ),
            None => None,
        };
        let reason = input.0.get("reason").map(|_| input.text("reason")).transpose()?.unwrap_or_default();
        let update = match input.0.get("update") {
            Some(value) => value.as_bool().ok_or_else(|| invalid_field("update", "Expected a boolean"))?,
            None => false,
        };
        let one_first = match input.0.get("oneFirst") {
            Some(value) => value.as_bool().ok_or_else(|| invalid_field("oneFirst", "Expected a boolean"))?,
            None => true,
        };

        let mut snapshot = bulk_snapshot(engine, &self.revision_key, op, cluster, minutes, reason, update)?;
        if let Some(offered) = snapshot.targets_value.get_mut("oneFirst") {
            *offered = json!(one_first);
        }
        let plan = lock(&self.plans).preview(
            &caller.id,
            &self.host_id,
            op.plan_name(),
            snapshot.targets_value,
            snapshot.revisions,
            snapshot.warnings,
        );
        Ok((OK, json!({"plan": plan})))
    }

    pub(super) fn execute_bulk(
        &self,
        engine: &Arc<Engine>,
        op: BulkOp,
        path: &str,
        body: &str,
        caller: &Caller,
        unavailable: Option<&super::super::error::HostError>,
    ) -> Result<(u16, Value)> {
        let input = Input::read(body, &["hostId", "requestId", "planId"], &[])?;
        let plan_id = input.text("planId")?;
        let policy = op.policy();
        let work = |event: &mut AuditEvent, precreated_job: Option<String>, request_recorded: bool| {
            let preview = lock(&self.plans).claim(plan_id, &caller.id, &self.host_id, op.plan_name())?;
            let cluster = preview.targets["cluster"].as_str();
            let minutes = preview.targets["minutes"].as_u64().map(|m| m as u32);
            let reason = preview.targets["reason"].as_str().unwrap_or_default();
            let update = preview.targets["update"].as_bool().unwrap_or(false);
            let one_first = preview.targets["oneFirst"].as_bool();
            let mut current = bulk_snapshot(engine, &self.revision_key, op, cluster, minutes, reason, update)
                .map_err(|why| error(ErrorCode::PlanStale, why.message))?;
            if let (Some(offered), Some(chosen)) = (current.targets_value.get_mut("oneFirst"), one_first) {
                *offered = json!(chosen);
            }
            if preview.targets != current.targets_value || preview.revisions != current.revisions {
                return Err(error(
                    ErrorCode::PlanStale,
                    "One or more target profiles, states, or revisions changed since preview",
                )
                .into());
            }
            let (plan_targets, plan_revisions) = (preview.targets, preview.revisions);
            let cluster = plan_targets["cluster"].as_str();
            let minutes = plan_targets["minutes"].as_u64().map(|m| m as u32);
            let reason = plan_targets["reason"].as_str().unwrap_or_default();
            let update = plan_targets["update"].as_bool().unwrap_or(false);
            let targets: Vec<(String, String)> = plan_targets["targets"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|item| Some((item["profileId"].as_str()?.to_string(), item["action"].as_str()?.to_string())))
                .collect();

            event.operation = op.plan_name().into();
            event.target = Some(plan_id.into());
            event.revisions = plan_revisions;
            if targets.is_empty() {
                return self
                    .run_job(event, policy, precreated_job, request_recorded, || {
                        Ok(json!({"targets": [], "cluster": cluster}))
                    })
                    .map_err(ApiFailure::from);
            }

            let resolved: Vec<(usize, String, String)> = {
                let config = engine.config();
                let mut out = Vec::with_capacity(targets.len());
                for (profile_id, action) in &targets {
                    let index = config
                        .servers
                        .iter()
                        .position(|s| s.endpoint == *profile_id)
                        .ok_or_else(|| error(ErrorCode::PlanStale, "A target profile was removed since preview"))?;
                    out.push((index, profile_id.clone(), action.clone()));
                }
                out
            };

            let cancellable = matches!(op, BulkOp::Stop | BulkOp::Restart);
            let (job_id, unrecorded) = {
                let mut state = lock(&self.state);
                self.start_job(&mut state, event, policy, precreated_job, request_recorded, cancellable)?
            };

            let all_pairs: Vec<(usize, String)> = resolved.iter().map(|(i, id, _)| (*i, id.clone())).collect();
            let mut tracked_stops = Vec::new();
            let mut tracked_updates = Vec::new();
            let mut tracked_restarts = Vec::new();
            let auth_pair = self.restart_auth_operate(caller, engine);
            let (auth, denied) = match auth_pair {
                Some((auth, denied)) => (Some(auth), Some(denied)),
                // A trusted host job also needs a unique identity for cancellation.
                // Otherwise two jobs in the same server generation both look unguarded.
                None if op != BulkOp::Stop => (
                    Some(RestartAuth::new(caller.kind, caller.id.clone(), vec![], || Ok(()), None)),
                    None,
                ),
                None => (None, None),
            };

            match op {
                BulkOp::Stop => {
                    let minutes = minutes.unwrap_or(0);
                    engine.clear_queued_for_targets(&all_pairs);
                    for (index, id, _) in &resolved {
                        if let Some(run) = stops::Run::reserve(engine, *index, id, minutes, reason, After::Nothing, auth.as_ref()) {
                            tracked_stops.push((run, None));
                        }
                    }
                }
                BulkOp::Restart => {
                    let minutes = minutes.unwrap_or(0);
                    let reason = if reason.is_empty() { BULK_RESTART_REASON } else { reason };
                    let running: Vec<(usize, String)> = resolved
                        .iter()
                        .filter(|(_, _, action)| matches!(action.as_str(), "restart" | "update_restart"))
                        .map(|(i, id, _)| (*i, id.clone()))
                        .collect();
                    let stopped: Vec<(usize, String)> = resolved
                        .iter()
                        .filter(|(_, _, action)| action == "update")
                        .map(|(i, id, _)| (*i, id.clone()))
                        .collect();
                    engine.clear_queued_for_targets(&running);
                    let one_at_a_time = engine.config().one_restart_at_a_time;
                    if one_at_a_time || (running.len() > 1 && engine.config().one_start_at_a_time) {
                        let initial: Vec<(String, u64, Option<DateTime<Local>>)> = running
                            .iter()
                            .filter_map(|(_, id)| {
                                let (_, _, gen, fail, ..) = profile_live_snapshot(engine, id)?;
                                Some((id.clone(), gen, fail))
                            })
                            .collect();
                        let scheduled = if one_at_a_time {
                            engine.queue_bulk_restarts_one_at_a_time(&running, update, minutes, reason, auth.clone())
                        } else {
                            engine.queue_rolling_restarts(&running, update, Some(minutes), reason, auth.clone())
                        };
                        for (id, initial_generation, last_failure) in initial {
                            if scheduled.contains(&id) {
                                tracked_restarts.push(QueuedRestartTarget {
                                    profile: id,
                                    initial_generation,
                                    last_failure,
                                    outcome: None,
                                });
                            }
                        }
                    } else {
                        let after = if update { After::QueueUpdateRestart } else { After::QueueRestart };
                        for (index, id) in &running {
                            if let Some(run) = stops::Run::reserve(engine, *index, id, minutes, reason, after, auth.as_ref()) {
                                tracked_stops.push((run, None));
                            }
                        }
                    }
                    engine.mark_in_line(stopped.iter().map(|(index, _)| *index));
                    for (index, id) in &stopped {
                        let (tx, rx) = mpsc::channel();
                        if engine.update_as_authorized(*index, Some(id), false, Some(tx), auth.clone()).is_ok() {
                            tracked_updates.push((rx, None));
                        }
                    }
                }
                BulkOp::Update => {
                    let minutes = minutes.unwrap_or_else(|| engine.restart_countdown());
                    let stopped: Vec<(usize, String)> = resolved
                        .iter()
                        .filter(|(_, _, action)| action == "update")
                        .map(|(i, id, _)| (*i, id.clone()))
                        .collect();
                    let running: Vec<(usize, String)> = resolved
                        .iter()
                        .filter(|(_, _, action)| action == "update_restart")
                        .map(|(i, id, _)| (*i, id.clone()))
                        .collect();
                    // The running ones first, so the stopped ones are known to wait before their updates begin.
                    if !running.is_empty() {
                        let initial: Vec<(String, u64, Option<DateTime<Local>>)> = running
                            .iter()
                            .filter_map(|(_, id)| {
                                let (_, _, gen, fail, ..) = profile_live_snapshot(engine, id)?;
                                Some((id.clone(), gen, fail))
                            })
                            .collect();
                        let first = (one_first == Some(true)).then_some(stopped.as_slice());
                        let queued_ids = engine.queue_update_line_host(&running, minutes, auth.clone(), first);
                        for (id, initial_generation, last_failure) in initial {
                            if queued_ids.contains(&id) {
                                tracked_restarts.push(QueuedRestartTarget {
                                    profile: id,
                                    initial_generation,
                                    last_failure,
                                    outcome: None,
                                });
                            }
                        }
                    }
                    engine.mark_in_line(stopped.iter().map(|(index, _)| *index));
                    for (index, id) in &stopped {
                        let (tx, rx) = mpsc::channel();
                        if engine.update_as_authorized(*index, Some(id), false, Some(tx), auth.clone()).is_ok() {
                            tracked_updates.push((rx, None));
                        }
                    }
                }
            }

            let target_ids: Vec<String> = resolved.into_iter().map(|(_, id, _)| id).collect();
            let mut state = lock(&self.state);
            let nothing_reserved = tracked_stops.is_empty() && tracked_updates.is_empty() && tracked_restarts.is_empty();
            if nothing_reserved {
                let clock = self.clock.as_ref();
                if let Some(id) = &event.job_id {
                    let failed = state.finish_job(id, JobState::Failed, clock);
                    if let Err(why) = failed {
                        if !safety_state_failure(policy, &event.operation, &why) {
                            return Err(ApiFailure::from(why));
                        }
                    }
                }
                state.audit_result(clock, event, AuditOutcome::Failed);
                return Err(ApiFailure::from(error(
                    ErrorCode::OperationRefused,
                    "The host could not reserve any target server for this bulk operation",
                )));
            }
            state.lifecycle.push(TrackedLifecycle::Bulk(TrackedBulk {
                stops: tracked_stops,
                updates: tracked_updates,
                queued_restarts: tracked_restarts,
                auth,
                denied,
                event: event.clone(),
                outcome: None,
                unknown_since_ms: None,
            }));
            Ok(job_reply(
                json!({"targets": target_ids, "cluster": cluster}),
                job_id.as_deref(),
                unrecorded,
            ))
        };
        if let Some(why) = unavailable {
            self.check_host(&input)?;
            let mut event = self.request_event(input.request_id()?, caller);
            log::error!("Host state unavailable for {}: {why}", op.plan_name());
            return match work(&mut event, None, false) {
                Ok(value) => Ok((super::ACCEPTED, value)),
                Err(failure) => Ok(failure.into_reply()),
            };
        }
        self.mutate_with_job(engine, &input, caller, path, policy, work)
    }
}

struct BulkSnapshot {
    targets_value: Value,
    revisions: BTreeMap<String, String>,
    warnings: Vec<String>,
}

fn bulk_snapshot(
    engine: &Engine,
    revision_key: &ring::hmac::Key,
    op: BulkOp,
    cluster: Option<&str>,
    minutes: Option<u32>,
    reason: &str,
    update: bool,
) -> Result<BulkSnapshot> {
    struct Entry {
        server: crate::config::Server,
        state: State,
        players: usize,
        run_generation: u64,
        process: Option<(u32, Option<u64>)>,
    }

    // Snapshot under config -> live, then release both locks before reading the disk (`installed`, `up_to_date`).
    let entries: Vec<Entry> = {
        let config = engine.config();
        let live = engine.live();
        config
            .tab_order()
            .into_iter()
            .filter_map(|index| {
                let server = config.servers.get(index)?;
                if server.endpoint.is_empty() {
                    return None;
                }
                if cluster.is_some_and(|c| server.cluster_id != c) {
                    return None;
                }
                let entry = live.get(index)?;
                let process = entry.process.as_ref().map(|p| (p.pid(), p.created()));
                Some(Entry {
                    server: server.clone(),
                    state: entry.state,
                    players: entry.players.len(),
                    run_generation: entry.run_generation,
                    process,
                })
            })
            .collect()
    };

    let mut targets = Vec::new();
    let mut skipped = Vec::new();
    let mut revisions = BTreeMap::new();
    let mut scope_summary = Vec::new();
    let mut running_targets = 0usize;
    let mut total_players = 0usize;
    let mut any_held = false;
    let mut build_unknown = false;
    let mut update_folders = Vec::new();

    for entry in &entries {
        let id = &entry.server.endpoint;
        let state = state_label(entry.state);
        let hold = engine.launch_hold(&entry.server);
        let installed = entry.server.installed();
        scope_summary.push(json!([id, &state, entry.server.skip_multi, hold.is_some(), installed]));

        if entry.server.skip_multi {
            skipped.push(json!({
                "profileId": id, "name": entry.server.name, "state": state, "reason": "skip_multi", "held": hold,
            }));
            continue;
        }

        let action: Option<&'static str> = match op {
            BulkOp::Stop => {
                if matches!(entry.state, State::Running | State::Starting) {
                    Some("stop")
                } else {
                    skipped.push(json!({
                        "profileId": id, "name": entry.server.name, "state": state, "reason": "not_running", "held": hold,
                    }));
                    None
                }
            }
            BulkOp::Restart => {
                if matches!(entry.state, State::Running | State::Starting) {
                    if hold.is_some() {
                        any_held = true;
                        skipped.push(json!({
                            "profileId": id, "name": entry.server.name, "state": state, "reason": "start_hold", "held": hold,
                        }));
                        None
                    } else {
                        Some(if update { "update_restart" } else { "restart" })
                    }
                } else if update && entry.state == State::Stopped && installed {
                    Some("update")
                } else {
                    let why = if update && entry.state == State::Stopped {
                        "not_installed"
                    } else {
                        "not_running"
                    };
                    skipped.push(json!({
                        "profileId": id, "name": entry.server.name, "state": state, "reason": why, "held": hold,
                    }));
                    None
                }
            }
            BulkOp::Update => {
                if !installed {
                    skipped.push(json!({
                        "profileId": id, "name": entry.server.name, "state": state, "reason": "not_installed", "held": hold,
                    }));
                    None
                } else if entry.state == State::Running && hold.is_some() {
                    any_held = true;
                    skipped.push(json!({
                        "profileId": id, "name": entry.server.name, "state": state, "reason": "start_hold", "held": hold,
                    }));
                    None
                } else if !matches!(entry.state, State::Stopped | State::Running) {
                    skipped.push(json!({
                        "profileId": id, "name": entry.server.name, "state": state, "reason": "busy", "held": hold,
                    }));
                    None
                } else {
                    match engine.up_to_date_server(&entry.server) {
                        Some(true) => {
                            skipped.push(json!({
                                "profileId": id, "name": entry.server.name, "state": state, "reason": "up_to_date", "held": hold,
                            }));
                            None
                        }
                        other => {
                            if other.is_none() {
                                build_unknown = true;
                            }
                            Some(if entry.state == State::Running {
                                "update_restart"
                            } else {
                                "update"
                            })
                        }
                    }
                }
            }
        };

        if let Some(action) = action {
            if op == BulkOp::Update {
                update_folders.push(entry.server.folder.clone());
            }
            if matches!(entry.state, State::Running | State::Starting) {
                running_targets += 1;
            }
            total_players += entry.players;
            let profile_revs = profiles::revisions(revision_key, &entry.server);
            revisions.insert(format!("{id}:profile"), canonical_digest(&json!(profile_revs)));
            revisions.insert(
                format!("{id}:run"),
                canonical_digest(&json!([&state, entry.run_generation, entry.process, &hold, installed])),
            );
            targets.push(json!({
                "profileId": id,
                "name": entry.server.name,
                "state": state,
                "playersOnline": entry.players,
                "revisions": profile_revs,
                "held": hold,
                "action": action,
            }));
        }
    }

    if matches!(op, BulkOp::Stop | BulkOp::Restart) && running_targets > 0 && minutes.is_none() {
        return Err(invalid_field(
            "minutes",
            "Supply explicit minutes between 0 and 120 when stopping running servers",
        ));
    }

    revisions.insert("scope".into(), canonical_digest(&json!(scope_summary)));

    let mut warnings = Vec::new();
    if matches!(op, BulkOp::Restart | BulkOp::Update) {
        let minutes = minutes.unwrap_or_else(|| engine.restart_countdown());
        if let Some(estimate) = engine.config().rolling_warning(running_targets, minutes) {
            warnings.push(estimate);
        }
    }
    if minutes == Some(0) && running_targets > 0 {
        warnings.push("With 0 minutes, the servers stop without warning the players.".into());
    }
    if total_players > 0 {
        let are = if total_players == 1 { "player is" } else { "players are" };
        warnings.push(format!("{total_players} {are} online on these servers."));
    }
    if any_held {
        warnings.push("Servers that need something from you before they can start are left as they are.".into());
    }
    if build_unknown {
        warnings.push("The newest game version isn't known yet. It is checked before any server stops.".into());
    }
    if targets.is_empty() {
        warnings.push("There is no server to do this on right now.".into());
    }

    let mut targets_value = json!({
        "cluster": cluster,
        "minutes": minutes,
        "reason": reason,
        "update": update,
        "targets": targets,
        "skipped": skipped,
    });
    // Only there when it is a choice: a stopped server that is updated doesn't come up to show it works.
    if running_targets > 0 && crate::engine::several_installs(&update_folders) {
        targets_value["oneFirst"] = json!(true);
    }

    Ok(BulkSnapshot {
        targets_value,
        revisions,
        warnings,
    })
}

fn find_check_fix(engine: &Engine, profile_id: &str, check_id: &str, tools: bool) -> Option<Fix> {
    let matches_profile = |fix: &Fix| match fix {
        Fix::GetRuntime | Fix::SetupSteamCmd => true,
        other => other.group().iter().any(|ep| ep == profile_id) || other.endpoint() == Some(profile_id),
    };
    let find = |issues: &[checks::Issue]| {
        checks::heard_by(&engine.config(), issues, tools)
            .iter()
            .find(|issue| issue.id == check_id)
            .and_then(|issue| issue.fix.as_ref())
            .filter(|fix| matches_profile(fix))
            .cloned()
    };
    find(&engine.check_issues()).or_else(|| find(&engine.refresh_check_issues()))
}

fn forbidden(code: &str, message: &str, fields: &[&str]) -> (u16, Value) {
    (403, json!({"error": code, "message": message, "fields": fields}))
}

fn map_fix_error(err: FixError) -> Result<(u16, Value)> {
    match err {
        FixError::NotFound(_) => Err(profiles::no_server()),
        FixError::PermissionDenied(message) => Ok(forbidden("permission_required", &message, &[])),
        FixError::WatchOnly(message) => Ok(forbidden("watch_only", &message, &[])),
        FixError::AffectsHiddenServer(message) => Ok(forbidden("affects_hidden_server", &message, &[])),
        FixError::RiskyDisabled(message) => Ok(forbidden("risky_disabled", &message, &[])),
        FixError::ConfirmationRequired { field, message } => Err(invalid_field(field, &message)),
        FixError::Failed(message) => Err(error(ErrorCode::OperationRefused, message)),
    }
}

#[cfg(test)]
mod tests {
    use super::super::{HostApi, Reply};
    use super::*;
    use crate::{
        config::{Config, Server},
        engine::{Engine, Queued, State},
        host::{TestClock, TestRandom},
        paths::own_dir,
    };
    use serde_json::json;

    const AUTH: &str = "Bearer synthetic-lifecycle-one";
    const OTHER: &str = "Bearer synthetic-lifecycle-two";
    const HOST_ID: &str = "fixture-host";
    const BASE: &str = "/api/host/1";

    fn installed_server(root: &std::path::Path, id: &str, name: &str, cluster: &str) -> Server {
        let folder = root.join(id);
        let server = Server {
            name: name.into(),
            endpoint: id.into(),
            folder: folder.to_string_lossy().into_owned(),
            cluster_id: cluster.into(),
            rcon_password: "secret".into(),
            tool_access: 2,
            ..Server::default()
        };
        std::fs::create_dir_all(server.win64()).unwrap();
        std::fs::write(server.server_exe(), b"").unwrap();
        server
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

    fn setup_api(servers: Vec<Server>, steamcmd_path: String) -> (crate::paths::OwnDir, Arc<TestClock>, TestRandom, Arc<Engine>) {
        let dir = own_dir("host-lifecycle-api");
        let clock = Arc::new(TestClock::new(1_000));
        let random = TestRandom::new(91);
        let engine = Engine::new(
            Config {
                servers,
                steamcmd_path,
                no_save: true,
                skip_countdown_if_empty: false,
                countdown_broadcast: false,
                countdown_chat: false,
                ..Config::default()
            },
            false,
        );
        (dir, clock, random, engine)
    }

    #[test]
    fn queued_start_job_stays_pending_through_memory_pressure_and_dequeue() {
        let root = own_dir("host-lifecycle-start-pressure");
        let server = installed_server(&root, "alpha", "Alpha", "");
        let (dir, clock, random, engine) = setup_api(vec![server], String::new());
        let api = HostApi::open_with_key(&dir, HOST_ID.into(), b"fixture", &clock, &random, 8).unwrap();
        engine.start_available.store(0, std::sync::atomic::Ordering::Relaxed);
        let started = expect(
            call(
                &api,
                &engine,
                "/profiles/alpha/start",
                json!({"hostId": HOST_ID, "requestId": "pressure"}),
            ),
            "202 Accepted",
        );
        assert_eq!(started["result"], "queued");
        let job = format!("/jobs/{}", started["jobId"].as_str().unwrap());
        let state = || expect(call(&api, &engine, &job, Value::Null), "200 OK")["job"]["state"].clone();
        assert_eq!(state(), "running");
        {
            let mut live = engine.live();
            assert!(matches!(lock(&engine.queue).pop_front(), Some(Queued::StartOnly(0))));
            live[0].start_retry = Some((21, false));
        }
        assert_eq!(state(), "running");
        engine.cancel_waiting_as("alpha");
        assert_eq!(state(), "failed");
    }

    #[test]
    fn lifecycle_capabilities_and_stable_ids_enforce_http_200_vs_202() {
        let root = own_dir("host-lifecycle-caps");
        let steamcmd = root.join("steamcmd.sh");
        std::fs::write(&steamcmd, b"").unwrap();
        let mut s0 = installed_server(&root, "alpha", "Alpha", "");
        s0.auto_update = true;
        let s1 = installed_server(&root, "beta", "Beta", "");
        let (dir, clock, random, engine) = setup_api(vec![s0, s1], steamcmd.to_string_lossy().into_owned());
        let api = HostApi::open_with_key(&dir, HOST_ID.into(), b"fixture", &clock, &random, 8).unwrap();

        let caps = expect(api.dispatch(&engine, "GET", "/api/host/capabilities", "", AUTH, None), "200 OK");
        for op in ["start", "update", "bulkStopAll", "bulkRestartAll", "bulkUpdateAll", "applyCheckFix"] {
            assert_eq!(caps["operations"][op], 1, "missing capability {op}: {caps}");
        }

        // Numeric index is rejected; stable server ID is required.
        expect_error(
            call(
                &api,
                &engine,
                "/profiles/0/start",
                json!({"hostId": HOST_ID, "requestId": "bad-id"}),
            ),
            "404 Not Found",
            "server_not_found",
        );

        // Start queues cleanly (auto_update + update_available), clears auto_start_paused_until, returns 202 with jobId.
        {
            let mut live = engine.live();
            live[0].update_available = true;
            live[0].auto_start_paused_until = Some(std::time::Instant::now() + std::time::Duration::from_secs(60));
        }
        let started = expect(
            call(
                &api,
                &engine,
                "/profiles/alpha/start",
                json!({"hostId": HOST_ID, "requestId": "start-alpha"}),
            ),
            "202 Accepted",
        );
        let start_job = started["jobId"].as_str().unwrap().to_owned();
        assert_eq!(started["result"], "queued");
        assert!(engine.live()[0].auto_start_paused_until.is_none());
        assert_eq!(
            expect(call(&api, &engine, &format!("/jobs/{start_job}"), Value::Null), "200 OK")["job"]["state"],
            "running"
        );
        {
            let mut live = engine.live();
            live[0].run_generation += 1;
            live[0].state = State::Running;
        }
        assert_eq!(
            expect(call(&api, &engine, &format!("/jobs/{start_job}"), Value::Null), "200 OK")["job"]["state"],
            "succeeded"
        );

        // Update rejects non-boolean validate, accepts valid request with 202 + jobId and finishes cleanly.
        expect_error(
            call(
                &api,
                &engine,
                "/profiles/alpha/update",
                json!({"hostId": HOST_ID, "requestId": "bad-validate", "validate": "yes"}),
            ),
            "400 Bad Request",
            "invalid_request",
        );
        engine.live()[0].state = State::Stopped;
        engine.live()[1].state = State::Updating;
        let updated = expect(
            call(
                &api,
                &engine,
                "/profiles/alpha/update",
                json!({"hostId": HOST_ID, "requestId": "upd-alpha", "validate": true}),
            ),
            "202 Accepted",
        );
        let update_job = updated["jobId"].as_str().unwrap().to_owned();
        assert_eq!(updated["result"], "queued");
        assert_eq!(updated["validate"], true);
        let waiters: Vec<_> = lock(&engine.update_waiters).drain(..).collect();
        assert_eq!(waiters.len(), 1);
        let _ = waiters[0].1.send(true);
        assert_eq!(
            expect(call(&api, &engine, &format!("/jobs/{update_job}"), Value::Null), "200 OK")["job"]["state"],
            "succeeded"
        );
    }

    #[test]
    fn reg_f2_the_host_update_of_a_running_server_restarts_it_and_its_job_hears_the_cancel() {
        let root = own_dir("host-lifecycle-f2");
        let steamcmd = root.join("steamcmd.sh");
        std::fs::write(&steamcmd, b"").unwrap();
        let mut alpha = installed_server(&root, "alpha", "Alpha", "");
        alpha.update_warn_minutes = Some(4);
        let (dir, clock, random, engine) = setup_api(vec![alpha], steamcmd.to_string_lossy().into_owned());
        let api = HostApi::open_with_key(&dir, HOST_ID.into(), b"fixture", &clock, &random, 8).unwrap();
        // Neither running nor stopped: told why, and no second update is lined up.
        for (state, words) in [
            (State::Updating, "already being updated"),
            (State::Installing, "already being updated"),
            (State::Stopping, "stopping or restarting"),
            (State::Starting, "is starting"),
        ] {
            engine.live()[0].state = state;
            let body = json!({"hostId": HOST_ID, "requestId": format!("busy-{state:?}")});
            let refused = expect_error(
                call(&api, &engine, "/profiles/alpha/update", body),
                "409 Conflict",
                "operation_refused",
            );
            assert!(refused["message"].as_str().unwrap().contains(words), "{state:?}: {refused}");
            assert!(
                lock(&engine.queue).is_empty() && lock(&engine.update_waiters).is_empty(),
                "{state:?}"
            );
        }
        engine.live()[0].state = State::Running;
        // A file check needs the server stopped.
        expect_error(
            call(
                &api,
                &engine,
                "/profiles/alpha/update",
                json!({"hostId": HOST_ID, "requestId": "check", "validate": true}),
            ),
            "409 Conflict",
            "operation_refused",
        );
        assert_eq!(engine.live()[0].state, State::Running);
        let updated = expect(
            call(
                &api,
                &engine,
                "/profiles/alpha/update",
                json!({"hostId": HOST_ID, "requestId": "upd-running"}),
            ),
            "202 Accepted",
        );
        assert_eq!(
            (&updated["result"], &updated["minutes"], &updated["restart"]),
            (&json!("started"), &json!(4), &json!(true))
        );
        assert!(engine.live()[0].stop_after == Some(crate::engine::After::UpdateRestart));
        let job = updated["jobId"].as_str().unwrap().to_owned();
        assert!(engine.cancel_countdown_as(0, "alpha"));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let state = || expect(call(&api, &engine, &format!("/jobs/{job}"), Value::Null), "200 OK")["job"]["state"].clone();
        while state() == "running" && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(state(), "failed", "the update never ran");
    }

    #[test]
    fn reg_f2_a_legacy_credential_updates_a_running_server_with_cli_access_off() {
        let root = own_dir("host-lifecycle-f2-legacy");
        let steamcmd = root.join("steamcmd.sh");
        std::fs::write(&steamcmd, b"").unwrap();
        let alpha = installed_server(&root, "alpha", "Alpha", "");
        let (dir, clock, random, engine) = setup_api(vec![alpha], steamcmd.to_string_lossy().into_owned());
        engine.config().cli_enabled = false;
        // Hidden from tools, as a new server is: that setting is for CLI and MCP, not for a host caller.
        engine.config().servers[0].tool_access = 0;
        engine.config().restart_countdown = 5;
        let api = HostApi::open_with_key(&dir, HOST_ID.into(), b"fixture", &clock, &random, 8).unwrap();
        engine.live()[0].state = State::Running;
        // A web password or legacy key, with the per-server tool access applied to it, as before.
        let reply = api.dispatch_authenticated(
            &engine,
            "POST",
            &format!("{BASE}/profiles/alpha/update"),
            &json!({"hostId": HOST_ID, "requestId": "legacy-running"}).to_string(),
            super::super::Authentication::Legacy(AUTH),
            None,
        );
        let updated = expect(reply, "202 Accepted");
        assert_eq!((&updated["result"], &updated["restart"]), (&json!("started"), &json!(true)));
        assert!(engine.live()[0].stop_after == Some(crate::engine::After::UpdateRestart));
        assert!(engine.cancel_countdown_as(0, "alpha"));
    }

    #[test]
    fn apply_check_fix_route_enforces_tool_access_risky_gate_and_link_vs_job() {
        // A web password or legacy key: the per-server tool controls and the risky switch apply to it.
        fn legacy(api: &HostApi<'_>, engine: &Arc<Engine>, path: &str, body: Value) -> Reply {
            api.dispatch_authenticated(
                engine,
                "POST",
                &format!("{BASE}{path}"),
                &body.to_string(),
                super::super::Authentication::Legacy(AUTH),
                None,
            )
        }
        let root = own_dir("host-lifecycle-check-fix");
        let mut hidden = installed_server(&root, "hidden", "Hidden", "");
        hidden.tool_access = 0;
        hidden.rcon_password.clear();
        let mut watch = installed_server(&root, "watch", "Watch", "");
        watch.tool_access = 1;
        watch.rcon_password.clear();
        let mut control = installed_server(&root, "control", "Control", "");
        control.tool_access = 2;
        control.rcon_password.clear();
        let mut peer = installed_server(&root, "peer", "Peer", "");
        peer.tool_access = 2;
        let (dir, clock, random, engine) = setup_api(vec![hidden, watch, control, peer], String::new());
        let api = HostApi::open_with_key(&dir, HOST_ID.into(), b"fixture", &clock, &random, 8).unwrap();

        // Hidden server -> 404 server_not_found for a caller under the tool controls.
        expect_error(
            legacy(
                &api,
                &engine,
                "/profiles/hidden/checks/admin-password%3Ahidden/fix",
                json!({"hostId": HOST_ID, "requestId": "fix-hidden"}),
            ),
            "404 Not Found",
            "server_not_found",
        );
        // A caller with permission sets (here every set) is not bound by the tool controls: the hidden server's
        // check is fixed like any other.
        let hidden_fixed = expect(
            call(
                &api,
                &engine,
                "/profiles/hidden/checks/admin-password%3Ahidden/fix",
                json!({"hostId": HOST_ID, "requestId": "fix-hidden-admin"}),
            ),
            "202 Accepted",
        );
        assert_eq!(hidden_fixed["result"], "applied");
        assert!(!engine.config().servers[0].rcon_password.is_empty());

        // Authorized control server -> 202 Accepted with jobId and password created.
        let fixed = expect(
            call(
                &api,
                &engine,
                "/profiles/control/checks/admin-password%3Acontrol/fix",
                json!({"hostId": HOST_ID, "requestId": "fix-control"}),
            ),
            "202 Accepted",
        );
        assert!(fixed["jobId"].is_string());
        assert_eq!(fixed["result"], "applied");
        assert!(!engine.config().servers[2].rcon_password.is_empty());

        // FixResult::Link returns HTTP 200 with link (even on a watch-only server since it is read-only).
        engine.set_check_issues_for_test(vec![
            checks::Issue {
                id: "restart:watch".into(),
                level: checks::Level::Advice,
                text: "Needs restart".into(),
                fix: Some(Fix::Restart("watch".into())),
                servers: vec![1],
                peers: Vec::new(),
            },
            checks::Issue {
                id: "runtime".into(),
                level: checks::Level::Problem,
                text: "Missing runtime".into(),
                fix: Some(Fix::GetRuntime),
                servers: Vec::new(),
                peers: Vec::new(),
            },
            checks::Issue {
                id: "restart:control".into(),
                level: checks::Level::Advice,
                text: "Needs restart".into(),
                fix: Some(Fix::Restart("control".into())),
                servers: vec![2],
                peers: Vec::new(),
            },
            checks::Issue {
                id: "restart-group:control:peer".into(),
                level: checks::Level::Advice,
                text: "2 servers need restart".into(),
                fix: Some(Fix::RestartNeeded(vec!["control".into(), "peer".into()])),
                servers: vec![2, 3],
                peers: Vec::new(),
            },
        ]);

        let link = expect(
            call(
                &api,
                &engine,
                "/profiles/watch/checks/runtime/fix",
                json!({"hostId": HOST_ID, "requestId": "fix-link"}),
            ),
            "200 OK",
        );
        assert_eq!(link["link"], checks::RUNTIME_LINK);
        assert!(link.get("jobId").is_none());

        // Watch only binds a caller under the tool controls, not one with permission sets.
        expect_error(
            legacy(
                &api,
                &engine,
                "/profiles/watch/checks/restart%3Awatch/fix",
                json!({"hostId": HOST_ID, "requestId": "fix-watch"}),
            ),
            "403 Forbidden",
            "watch_only",
        );
        engine.live()[1].state = State::Running;
        let watch_ask = expect(
            call(
                &api,
                &engine,
                "/profiles/watch/checks/restart%3Awatch/fix",
                json!({"hostId": HOST_ID, "requestId": "fix-watch-admin"}),
            ),
            "200 OK",
        );
        assert_eq!(watch_ask["confirmationRequired"], "restart");

        // Restart fix without minutes returns 200 confirmationRequired.
        engine.live()[2].state = State::Running;
        let ask = expect(
            call(
                &api,
                &engine,
                "/profiles/control/checks/restart%3Acontrol/fix",
                json!({"hostId": HOST_ID, "requestId": "fix-restart-ask"}),
            ),
            "200 OK",
        );
        assert_eq!(ask["confirmationRequired"], "restart");

        // Zero-minute restart fix: the risky switch binds a caller under the tool controls, and every caller names
        // the server it restarts at once.
        expect_error(
            legacy(
                &api,
                &engine,
                "/profiles/control/checks/restart%3Acontrol/fix",
                json!({"hostId": HOST_ID, "requestId": "fix-zero-no-risky", "minutes": 0, "confirm": "control"}),
            ),
            "403 Forbidden",
            "risky_disabled",
        );
        engine.config().cli_allow_risky = true;
        let missing_confirm = expect_error(
            legacy(
                &api,
                &engine,
                "/profiles/control/checks/restart%3Acontrol/fix",
                json!({"hostId": HOST_ID, "requestId": "fix-zero-no-confirm", "minutes": 0}),
            ),
            "400 Bad Request",
            "invalid_request",
        );
        assert_eq!(missing_confirm["fields"], json!(["confirm"]));
        engine.config().cli_allow_risky = false;
        let admin_unconfirmed = expect_error(
            call(
                &api,
                &engine,
                "/profiles/control/checks/restart%3Acontrol/fix",
                json!({"hostId": HOST_ID, "requestId": "fix-zero-admin-no-confirm", "minutes": 0}),
            ),
            "400 Bad Request",
            "invalid_request",
        );
        assert_eq!(admin_unconfirmed["fields"], json!(["confirm"]));
        let applied = expect(
            call(
                &api,
                &engine,
                "/profiles/control/checks/restart%3Acontrol/fix",
                json!({"hostId": HOST_ID, "requestId": "fix-zero-ok", "minutes": 0, "confirm": "control"}),
            ),
            "202 Accepted",
        );
        assert!(applied["jobId"].is_string());

        // Group restart requires cli_allow_risky, returns 200 confirmationRequired without confirmGroup, and 202 with it.
        engine.config().cli_allow_risky = false;
        expect_error(
            legacy(
                &api,
                &engine,
                "/profiles/control/checks/restart-group%3Acontrol%3Apeer/fix",
                json!({"hostId": HOST_ID, "requestId": "fix-group-no-risky", "confirmGroup": true}),
            ),
            "403 Forbidden",
            "risky_disabled",
        );
        engine.config().cli_allow_risky = true;
        let ask_group = expect(
            call(
                &api,
                &engine,
                "/profiles/control/checks/restart-group%3Acontrol%3Apeer/fix",
                json!({"hostId": HOST_ID, "requestId": "fix-group-ask"}),
            ),
            "200 OK",
        );
        assert_eq!(ask_group["confirmationRequired"], "group");
        engine.live()[2].state = State::Running;
        engine.live()[3].state = State::Running;
        let ok_group = expect(
            call(
                &api,
                &engine,
                "/profiles/control/checks/restart-group%3Acontrol%3Apeer/fix",
                json!({"hostId": HOST_ID, "requestId": "fix-group-ok", "confirmGroup": true}),
            ),
            "202 Accepted",
        );
        assert!(ok_group["jobId"].is_string());
    }

    #[test]
    fn rolling_restart_remains_cancellable_after_status_refresh_and_spares_exiting_maps() {
        let root = own_dir("host-rolling-cancel");
        let servers = ["a", "b", "c", "d"].map(|id| installed_server(&root, id, id, "pve")).to_vec();
        let (dir, clock, random, engine) = setup_api(servers, String::new());
        let api = HostApi::open_with_key(&dir, HOST_ID.into(), b"fixture", &clock, &random, 8).unwrap();
        for entry in engine.live().iter_mut() {
            entry.state = State::Running;
        }
        // Hold the worker so the test can advance one member past its countdown.
        engine.queue_busy.store(true, std::sync::atomic::Ordering::Relaxed);
        let preview = expect(
            call(&api, &engine, "/bulk/restart-all/preview", json!({"hostId": HOST_ID, "minutes": 5})),
            "200 OK",
        );
        assert!(
            preview["plan"]["warnings"]
                .to_string()
                .contains("all 4 servers can take up to 20 minutes"),
            "{preview}"
        );
        let started = expect(
            call(
                &api,
                &engine,
                "/bulk/restart-all/execute",
                json!({"hostId": HOST_ID, "requestId": "rolling-start", "planId": preview["plan"]["id"]}),
            ),
            "202 Accepted",
        );
        let job = started["jobId"].as_str().unwrap();
        let path = format!("/jobs/{job}");
        expect(call(&api, &engine, &path, Value::Null), "200 OK");
        {
            let mut live = engine.live();
            live[0].state = State::Stopping;
            live[0].stop_after = Some(After::QueueRestart);
            live[1].state = State::Stopping;
            live[1].stop_after = Some(After::QueueRestart);
            live[1].in_countdown = true;
        }
        let cancelled = expect(
            call(
                &api,
                &engine,
                &format!("{path}/cancel"),
                json!({"hostId": HOST_ID, "requestId": "rolling-cancel"}),
            ),
            "202 Accepted",
        );
        assert_eq!(cancelled["job"]["state"], "cancelled");
        assert!(!engine.live()[0].cancel.load(std::sync::atomic::Ordering::Relaxed));
        assert!(engine.live()[1].cancel.load(std::sync::atomic::Ordering::Relaxed));
        assert!(lock(&engine.pending_restarts).contains(&0));
        assert!(engine.waiting_for(2).is_none() && engine.waiting_for(3).is_none());
        engine.cancel_waiting(0);
        engine.cancel_waiting(1);
        engine.queue_busy.store(false, std::sync::atomic::Ordering::Relaxed);
    }

    #[test]
    fn bulk_stop_restart_and_update_all_preview_execute_and_refuse_stale_plans() {
        let root = own_dir("host-lifecycle-bulk");
        let steamcmd = root.join("steamcmd.sh");
        std::fs::write(&steamcmd, b"").unwrap();
        let a = installed_server(&root, "alpha", "Alpha", "pve");
        let mut b = installed_server(&root, "beta", "Beta", "pve");
        b.skip_multi = true;
        let mut c = installed_server(&root, "gamma", "Gamma", "pvp");
        c.missing_secrets.push("rcon_password".into());
        let d = installed_server(&root, "delta", "Delta", "pve");
        let (dir, clock, random, engine) = setup_api(vec![a, b, c, d], steamcmd.to_string_lossy().into_owned());
        let api = HostApi::open_with_key(&dir, HOST_ID.into(), b"fixture", &clock, &random, 8).unwrap();

        {
            let mut live = engine.live();
            live[0].state = State::Running;
            live[1].state = State::Running;
            live[2].state = State::Running;
            live[3].state = State::Stopped;
        }

        // Stop-all requires explicit minutes when stopping running servers.
        let missing = expect_error(
            call(
                &api,
                &engine,
                "/bulk/stop-all/preview",
                json!({"hostId": HOST_ID, "cluster": "pve"}),
            ),
            "400 Bad Request",
            "invalid_request",
        );
        assert_eq!(missing["fields"], json!(["minutes"]));

        // Preview stop-all for cluster pve: alpha targeted, beta skip_multi, delta not_running, gamma excluded by cluster.
        let preview = expect(
            call(
                &api,
                &engine,
                "/bulk/stop-all/preview",
                json!({"hostId": HOST_ID, "cluster": "pve", "minutes": 1}),
            ),
            "200 OK",
        );
        assert_eq!(preview["plan"]["expiresAtMs"], 601_000);
        assert_eq!(preview["plan"]["targets"]["targets"].as_array().unwrap().len(), 1);
        assert_eq!(preview["plan"]["targets"]["targets"][0]["profileId"], "alpha");
        assert_eq!(preview["plan"]["targets"]["skipped"].as_array().unwrap().len(), 2);

        // Wrong caller cannot execute the plan.
        expect_error(
            request(
                &api,
                &engine,
                "/bulk/stop-all/execute",
                json!({"hostId": HOST_ID, "requestId": "wrong-caller", "planId": preview["plan"]["id"]}),
                OTHER,
            ),
            "403 Forbidden",
            "plan_not_yours",
        );

        // State change between preview and execute refuses as plan_stale.
        engine.live()[0].state = State::Stopped;
        expect_error(
            call(
                &api,
                &engine,
                "/bulk/stop-all/execute",
                json!({"hostId": HOST_ID, "requestId": "stale-state", "planId": preview["plan"]["id"]}),
            ),
            "409 Conflict",
            "plan_stale",
        );
        // Consumed stale plan cannot be reused.
        expect_error(
            call(
                &api,
                &engine,
                "/bulk/stop-all/execute",
                json!({"hostId": HOST_ID, "requestId": "stale-reuse", "planId": preview["plan"]["id"]}),
            ),
            "409 Conflict",
            "plan_used",
        );

        // Fresh restart-all preview skips held server gamma, refuses stale revision change, and executes valid plan.
        engine.live()[0].state = State::Running;
        let r_preview = expect(
            call(&api, &engine, "/bulk/restart-all/preview", json!({"hostId": HOST_ID, "minutes": 1})),
            "200 OK",
        );
        let r_targets = r_preview["plan"]["targets"]["targets"].as_array().unwrap();
        assert_eq!(r_targets.len(), 1);
        assert_eq!(r_targets[0]["profileId"], "alpha");
        assert!(r_preview["plan"]["targets"]["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["profileId"] == "gamma" && s["reason"] == "start_hold"));
        // Revision change invalidates plan.
        engine.config().servers[0].name = "Alpha Renamed".into();
        expect_error(
            call(
                &api,
                &engine,
                "/bulk/restart-all/execute",
                json!({"hostId": HOST_ID, "requestId": "stale-rev", "planId": r_preview["plan"]["id"]}),
            ),
            "409 Conflict",
            "plan_stale",
        );
        let r_preview2 = expect(
            call(&api, &engine, "/bulk/restart-all/preview", json!({"hostId": HOST_ID, "minutes": 1})),
            "200 OK",
        );
        let r_exec = expect(
            call(
                &api,
                &engine,
                "/bulk/restart-all/execute",
                json!({"hostId": HOST_ID, "requestId": "exec-restart-all", "planId": r_preview2["plan"]["id"]}),
            ),
            "202 Accepted",
        );
        let r_job = r_exec["jobId"].as_str().unwrap().to_owned();
        assert_eq!(r_exec["targets"], json!(["alpha"]));
        // Cancel the bulk restart countdown cleanly via /jobs/<id>/cancel.
        let cancelled = expect(
            call(
                &api,
                &engine,
                &format!("/jobs/{r_job}/cancel"),
                json!({"hostId": HOST_ID, "requestId": "cancel-bulk-restart"}),
            ),
            "202 Accepted",
        );
        assert_eq!(cancelled["job"]["state"], "cancelled");

        // Bulk update-all preview + execute (beta is Updating so stopped delta queues cleanly without running SteamCMD).
        engine.live()[0].state = State::Stopped;
        engine.live()[1].state = State::Updating;
        let u_preview = expect(
            call(
                &api,
                &engine,
                "/bulk/update-all/preview",
                json!({"hostId": HOST_ID, "cluster": "pve"}),
            ),
            "200 OK",
        );
        let u_targets = u_preview["plan"]["targets"]["targets"].as_array().unwrap();
        assert_eq!(u_targets.len(), 2, "{u_preview}");
        let u_exec = expect(
            call(
                &api,
                &engine,
                "/bulk/update-all/execute",
                json!({"hostId": HOST_ID, "requestId": "exec-update-all", "planId": u_preview["plan"]["id"]}),
            ),
            "202 Accepted",
        );
        let u_job = u_exec["jobId"].as_str().unwrap().to_owned();
        let waiters: Vec<_> = lock(&engine.update_waiters).drain(..).collect();
        assert_eq!(waiters.len(), 2);
        for (_, tx) in waiters {
            let _ = tx.send(true);
        }
        assert_eq!(
            expect(call(&api, &engine, &format!("/jobs/{u_job}"), Value::Null), "200 OK")["job"]["state"],
            "succeeded"
        );
    }

    #[test]
    fn bulk_update_offers_one_installation_first_only_when_there_is_a_choice() {
        let root = own_dir("host-lifecycle-one-first");
        let steamcmd = root.join("steamcmd.sh");
        std::fs::write(&steamcmd, b"").unwrap();
        let servers = vec![
            installed_server(&root, "alpha", "Alpha", "pve"),
            installed_server(&root, "beta", "Beta", "pve"),
            installed_server(&root, "gamma", "Gamma", "pvp"),
        ];
        let (dir, clock, random, engine) = setup_api(servers, steamcmd.to_string_lossy().into_owned());
        let api = HostApi::open_with_key(&dir, HOST_ID.into(), b"fixture", &clock, &random, 8).unwrap();
        engine.live()[0].state = State::Running;
        engine.live()[2].state = State::Running;
        let offered = |body: Value| {
            let reply = expect(call(&api, &engine, "/bulk/update-all/preview", body), "200 OK");
            (reply["plan"]["targets"]["oneFirst"].clone(), reply["plan"]["id"].clone())
        };
        assert_eq!(
            offered(json!({"hostId": HOST_ID, "cluster": "pvp"})).0,
            Value::Null,
            "one installation"
        );
        assert_eq!(
            offered(json!({"hostId": HOST_ID, "cluster": "pve"})).0,
            json!(true),
            "on unless it is said"
        );
        let (off, plan) = offered(json!({"hostId": HOST_ID, "cluster": "pve", "oneFirst": false}));
        assert_eq!(off, json!(false));
        // With an update running elsewhere, everything stays in line.
        engine.live()[2].state = State::Updating;
        expect(
            call(
                &api,
                &engine,
                "/bulk/update-all/execute",
                json!({"hostId": HOST_ID, "requestId": "all-at-once", "planId": plan}),
            ),
            "202 Accepted",
        );
        assert!(!engine.held_for_first("beta"));
        engine.cancel_queue();
        let (_, plan) = offered(json!({"hostId": HOST_ID, "cluster": "pve"}));
        expect(
            call(
                &api,
                &engine,
                "/bulk/update-all/execute",
                json!({"hostId": HOST_ID, "requestId": "one-first", "planId": plan}),
            ),
            "202 Accepted",
        );
        assert!(engine.held_for_first("beta"), "the stopped server waits for the running one");
        engine.cancel_queue();
    }

    #[test]
    fn drop_reply_after_commit_replay_has_exactly_one_effect_for_start_update_and_bulk_stop() {
        let root = own_dir("host-lifecycle-replay");
        let steamcmd = root.join("steamcmd.sh");
        std::fs::write(&steamcmd, b"").unwrap();
        let mut s0 = installed_server(&root, "alpha", "Alpha", "pve");
        s0.auto_update = true;
        let s1 = installed_server(&root, "beta", "Beta", "pve");
        let (dir, clock, random, engine) = setup_api(vec![s0, s1], steamcmd.to_string_lossy().into_owned());
        let api = HostApi::open_with_key(&dir, HOST_ID.into(), b"fixture", &clock, &random, 8).unwrap();

        // 1. Replay start: exactly one Queued::UpdateStart.
        engine.live()[0].update_available = true;
        let start_body = json!({"hostId": HOST_ID, "requestId": "replay-start"});
        let first_start = expect(call(&api, &engine, "/profiles/alpha/start", start_body.clone()), "202 Accepted");
        assert_eq!(
            lock(&engine.queue)
                .iter()
                .filter(|q| matches!(q, Queued::UpdateStart(0, _)))
                .count(),
            1
        );
        lock(&engine.queue).clear();
        let replay_start = expect(call(&api, &engine, "/profiles/alpha/start", start_body), "202 Accepted");
        assert_eq!(first_start, replay_start);
        assert!(lock(&engine.queue).is_empty(), "start replay must not enqueue a second start");

        // 2. Replay update: exactly one Queued::Update.
        engine.live()[1].state = State::Updating;
        let update_body = json!({"hostId": HOST_ID, "requestId": "replay-update", "validate": true});
        let first_upd = expect(call(&api, &engine, "/profiles/alpha/update", update_body.clone()), "202 Accepted");
        assert_eq!(
            lock(&engine.queue).iter().filter(|q| matches!(q, Queued::Update(0, true))).count(),
            1
        );
        lock(&engine.queue).clear();
        lock(&engine.update_waiters).clear();
        let replay_upd = expect(call(&api, &engine, "/profiles/alpha/update", update_body.clone()), "202 Accepted");
        assert_eq!(first_upd, replay_upd);
        assert!(lock(&engine.queue).is_empty(), "update replay must not enqueue a second update");
        let mut altered_upd = update_body;
        altered_upd["validate"] = json!(false);
        expect_error(
            call(&api, &engine, "/profiles/alpha/update", altered_upd),
            "409 Conflict",
            "request_id_reused",
        );

        // 3. Replay bulk/stop-all/execute: exactly one stop effect.
        engine.live()[0].state = State::Starting;
        engine.live()[1].state = State::Starting;
        let preview = expect(
            call(&api, &engine, "/bulk/stop-all/preview", json!({"hostId": HOST_ID, "minutes": 0})),
            "200 OK",
        );
        let exec_body = json!({"hostId": HOST_ID, "requestId": "replay-bulk-stop", "planId": preview["plan"]["id"]});
        let first_bulk = expect(call(&api, &engine, "/bulk/stop-all/execute", exec_body.clone()), "202 Accepted");
        assert_eq!(engine.state_of(0), Some(State::Stopping));
        assert_eq!(engine.state_of(1), Some(State::Stopping));
        engine.live()[0].state = State::Running;
        engine.live()[1].state = State::Running;
        let replay_bulk = expect(call(&api, &engine, "/bulk/stop-all/execute", exec_body.clone()), "202 Accepted");
        assert_eq!(first_bulk, replay_bulk);
        assert_eq!(engine.state_of(0), Some(State::Running), "bulk stop replay must not stop again");
        assert_eq!(engine.state_of(1), Some(State::Running), "bulk stop replay must not stop again");
        let mut altered_bulk = exec_body;
        altered_bulk["planId"] = json!("different-plan");
        expect_error(
            call(&api, &engine, "/bulk/stop-all/execute", altered_bulk),
            "409 Conflict",
            "request_id_reused",
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stopped_bulk_updates_recheck_the_operator_when_the_queue_advances() {
        use super::super::Authentication;
        use chrono::TimeZone;

        for operation in ["update-all", "restart-all"] {
            let root = own_dir("host-lifecycle-bulk-expiry");
            let steamcmd = root.join("steamcmd.sh");
            std::fs::write(&steamcmd, b"").unwrap();
            let alpha = installed_server(&root, "alpha", "Alpha", "pve");
            let busy = installed_server(&root, "busy", "Busy", "pve");
            let (dir, clock, random, engine) = setup_api(vec![alpha, busy], steamcmd.to_string_lossy().into_owned());
            engine.live()[1].state = State::Updating;
            let api = HostApi::open_with_key(&dir, HOST_ID.into(), b"fixture", &clock, &random, 8).unwrap();
            let now = chrono::Utc.timestamp_millis_opt(clock.now_ms()).unwrap();
            let (_, token) = operators::mint(
                &dir,
                "op-key-1".into(),
                vec![operators::Set::Read, operators::Set::Operate],
                1,
                "Temp operator".into(),
                now,
            )
            .unwrap();
            let key = operators::authenticate(&dir, Some(&format!("Bearer {token}")), now).unwrap();
            let post = |step: &str, body: Value| {
                api.dispatch_authenticated(
                    &engine,
                    "POST",
                    &format!("{BASE}/bulk/{operation}/{step}"),
                    &body.to_string(),
                    Authentication::Operator(&key),
                    None,
                )
            };
            let mut options = json!({"hostId": HOST_ID, "minutes": 1});
            if operation == "restart-all" {
                options["update"] = json!(true);
            }
            let preview = expect(post("preview", options), "200 OK");
            let started = expect(
                post(
                    "execute",
                    json!({"hostId": HOST_ID, "requestId": "bulk-expiry", "planId": preview["plan"]["id"]}),
                ),
                "202 Accepted",
            );
            assert_eq!(started["targets"], json!(["alpha"]));
            assert!(lock(&engine.update_auth).contains_key("alpha"), "{operation}");
            clock.advance(86_400_001);
            engine.live()[1].state = State::Stopped;
            engine.pump_queue();
            assert_eq!(engine.live()[0].state, State::Stopped);
            assert!(lock(&engine.queue).is_empty());
            let job = format!("/jobs/{}", started["jobId"].as_str().unwrap());
            assert_eq!(expect(call(&api, &engine, &job, Value::Null), "200 OK")["job"]["state"], "failed");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn queued_restart_fails_job_and_audits_when_operator_key_expires_or_is_revoked() {
        use super::super::Authentication;
        use chrono::TimeZone;

        let root = own_dir("host-lifecycle-op-recheck");
        let mut s0 = installed_server(&root, "alpha", "Alpha", "pve");
        s0.rcon_password.clear();
        let (dir, clock, random, engine) = setup_api(vec![s0], String::new());
        let api = HostApi::open_with_key(&dir, HOST_ID.into(), b"fixture", &clock, &random, 8).unwrap();

        let now = chrono::Utc.timestamp_millis_opt(clock.now_ms()).unwrap();
        let (_, token) = operators::mint(
            &dir,
            "op-key-1".into(),
            vec![operators::Set::Read, operators::Set::Operate],
            1,
            "Temp operator".into(),
            now,
        )
        .unwrap();
        let key = operators::authenticate(&dir, Some(&format!("Bearer {token}")), now).unwrap();

        // Operator key without Configure is refused on a Configure smart-check fix.
        let denied_fix = api.dispatch_authenticated(
            &engine,
            "POST",
            "/api/host/1/profiles/alpha/checks/admin-password%3Aalpha/fix",
            &json!({"hostId": HOST_ID, "requestId": "op-no-config"}).to_string(),
            Authentication::Operator(&key),
            None,
        );
        expect_error(denied_fix, "403 Forbidden", "permission_required");

        // Part A: Single-profile restart fails visibly and audits failure when operator key expires during countdown.
        engine.live()[0].state = State::Running;
        let started = expect(
            api.dispatch_authenticated(
                &engine,
                "POST",
                "/api/host/1/profiles/alpha/restart",
                &json!({"hostId": HOST_ID, "requestId": "op-restart-expire", "minutes": 1}).to_string(),
                Authentication::Operator(&key),
                None,
            ),
            "202 Accepted",
        );
        let job_id = started["jobId"].as_str().unwrap().to_owned();
        let token_cancel = engine.live()[0].cancel.clone();
        // Advance clock past 1-day expiry before restart completes.
        clock.advance(86_400_001);
        let job = expect(call(&api, &engine, &format!("/jobs/{job_id}"), Value::Null), "200 OK");
        assert_eq!(job["job"]["state"], "failed");
        assert!(token_cancel.load(std::sync::atomic::Ordering::Relaxed));
        let audit_text = std::fs::read_to_string(dir.join("host-audit.jsonl")).unwrap();
        assert!(
            audit_text
                .lines()
                .any(|line| line.contains(&job_id) && line.contains("\"outcome\":\"failed\"")),
            "{audit_text}"
        );

        // Part B: Queued bulk restart fails visibly and clears bulk_restart when operator key is revoked before its turn.
        let now2 = chrono::Utc.timestamp_millis_opt(clock.now_ms()).unwrap();
        let (_, token2) = operators::mint(
            &dir,
            "op-key-2".into(),
            vec![operators::Set::Read, operators::Set::Operate],
            7,
            "Revocable operator".into(),
            now2,
        )
        .unwrap();
        let key2 = operators::authenticate(&dir, Some(&format!("Bearer {token2}")), now2).unwrap();
        engine.config().one_restart_at_a_time = true;
        engine.live()[0].state = State::Running;
        let preview = expect(
            api.dispatch_authenticated(
                &engine,
                "POST",
                "/api/host/1/bulk/restart-all/preview",
                &json!({"hostId": HOST_ID, "minutes": 1}).to_string(),
                Authentication::Operator(&key2),
                None,
            ),
            "200 OK",
        );
        let bulk = expect(
            api.dispatch_authenticated(
                &engine,
                "POST",
                "/api/host/1/bulk/restart-all/execute",
                &json!({"hostId": HOST_ID, "requestId": "op-bulk-revoke", "planId": preview["plan"]["id"]}).to_string(),
                Authentication::Operator(&key2),
                None,
            ),
            "202 Accepted",
        );
        let bulk_job = bulk["jobId"].as_str().unwrap().to_owned();
        assert!(engine.live()[0].bulk_restart.is_some());
        assert_eq!(
            engine.live()[0].bulk_restart.as_ref().unwrap().warning,
            Some((1, BULK_RESTART_REASON.into()))
        );

        // Revoke key2 from operators.json before its queued restart runs.
        let op_path = dir.join("operators.json");
        let mut doc: Value = serde_json::from_slice(&std::fs::read(&op_path).unwrap()).unwrap();
        doc["keys"] = Value::Array(Vec::new());
        std::fs::write(&op_path, serde_json::to_vec_pretty(&doc).unwrap()).unwrap();

        let bulk_status = expect(call(&api, &engine, &format!("/jobs/{bulk_job}"), Value::Null), "200 OK");
        assert_eq!(bulk_status["job"]["state"], "failed");
        assert!(
            engine.live()[0].bulk_restart.is_none(),
            "revoked operator key must cancel queued bulk restart"
        );
        let audit_text = std::fs::read_to_string(dir.join("host-audit.jsonl")).unwrap();
        assert!(
            audit_text
                .lines()
                .any(|line| line.contains(&bulk_job) && line.contains("\"outcome\":\"failed\"")),
            "{audit_text}"
        );
    }
}
