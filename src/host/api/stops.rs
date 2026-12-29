use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

use chrono::{DateTime, Local};

use crate::{
    config::Server,
    engine::{After, Live, RestartAuth, State},
    logwatch::Event,
};

use super::{lock, ApiState, AuditEvent, AuditOutcome, Clock, Engine, JobState, Result};

// A restart queue worker can claim the entry before it publishes its start state.
pub(super) const UNKNOWN_GRACE_MS: i64 = 30_000;

pub(super) struct Run {
    profile: String,
    generation: u64,
    after: After,
    cancel: Arc<AtomicBool>,
    last_failure: Option<DateTime<Local>>,
    shutdown_events: Option<u64>,
}

impl Run {
    pub(super) fn reserve(
        engine: &Arc<Engine>,
        index: usize,
        profile: &str,
        minutes: u32,
        reason: &str,
        after: After,
        auth: Option<&RestartAuth>,
    ) -> Option<Self> {
        let list_pending_restart = matches!(after, After::QueueRestart | After::QueueUpdateRestart);
        let mut run = None;
        // The host request already supplied its countdown; the desktop preference applies to stop_as.
        let accepted = engine.stop_reserved(
            index,
            Some(profile),
            (Some(minutes), None),
            reason,
            after,
            |live, server, token, _| {
                let can_restart = server.is_some_and(|s| engine.launch_hold(s).is_none());
                if list_pending_restart && can_restart {
                    let mut pending = lock(&engine.pending_restarts);
                    if !pending.contains(&index) {
                        pending.push(index);
                    }
                }
                run = Some(Self {
                    profile: profile.into(),
                    generation: live.run_generation,
                    after,
                    cancel: token.clone(),
                    last_failure: live.last_failure.as_ref().map(|(at, _)| *at),
                    shutdown_events: shutdown_events(live),
                });
                true
            },
            auth.cloned(),
        );
        run.filter(|_| accepted)
    }

    pub(super) fn profile(&self) -> &str {
        &self.profile
    }

    pub(super) fn has_restarted(&self, engine: &Engine) -> bool {
        with_profile(engine, &self.profile, |_, _, live| live.run_generation > self.generation).unwrap_or(false)
    }

    fn owns_countdown(&self, live: &Live) -> bool {
        self.owns_stop(live) && live.state == State::Stopping && (live.in_countdown || live.countdown.is_some())
    }

    fn owns_stop(&self, live: &Live) -> bool {
        live.run_generation == self.generation && Arc::ptr_eq(&self.cancel, &live.cancel)
    }

    pub(super) fn cancellable(&self, engine: &Engine) -> bool {
        with_profile(engine, &self.profile, |_, _, live| self.owns_countdown(live)).unwrap_or(false)
    }

    pub(super) fn cancel(&self, engine: &Engine) -> bool {
        with_profile(engine, &self.profile, |index, _, _| index)
            .is_some_and(|index| engine.cancel_countdown_as_if(index, &self.profile, |live| self.owns_stop(live)))
    }

    pub(super) fn observe(&self, engine: &Engine) -> (Option<JobState>, bool) {
        with_profile(engine, &self.profile, |index, server, live| {
            let restart = is_restart(self.after);
            let queued = restart
                && self.owns_stop(live)
                && (lock(&engine.queue).iter().any(|job| {
                    // A shared update can finish before the restart gets its turn and
                    // convert UpdateStart to StartOnly. Its wait can outlast UNKNOWN_GRACE_MS.
                    job.index() == index && job.starts_server() && !live.start_is_independent
                }) || lock(&engine.pending_restarts).contains(&index));
            let held = restart && live.state == State::Stopped && engine.launch_hold(server).is_some();
            (self.outcome(held, live, queued), self.owns_countdown(live))
        })
        .unwrap_or((Some(JobState::Unknown), false))
    }

    fn outcome(&self, held: bool, live: &Live, queued: bool) -> Option<JobState> {
        use JobState::{Cancelled, Failed, Succeeded, Unknown};
        let restart = is_restart(self.after);
        let same_run = live.run_generation == self.generation;
        let same_stop = self.owns_stop(live);
        let newer_run = live.run_generation > self.generation;
        let failure = live.last_failure.as_ref().filter(|(at, _)| Some(*at) != self.last_failure);
        if restart && newer_run && live.state == State::Running {
            return Some(Succeeded);
        }
        if !restart
            && same_stop
            && live.state == State::Stopped
            && live.process.is_none()
            && !self.cancel.load(Ordering::Relaxed)
            && failure.is_none()
            && !live.in_countdown
            // The engine can mark a countdown crash stopped without recording a failure.
            && self.shutdown_events.is_none_or(|seen| live.event_counts[Event::ShuttingDown.slot()] > seen)
        {
            return Some(Succeeded);
        }
        if same_run && live.state == State::Running && self.cancel.load(Ordering::Relaxed) && !live.exit_asked {
            return Some(Cancelled);
        }
        // A stop asked for now took this one's place while it was still counting down.
        if same_run
            && !same_stop
            && live.state == State::Stopping
            && live.stop_after == Some(After::Nothing)
            && self.cancel.load(Ordering::Relaxed)
        {
            return Some(Cancelled);
        }
        if restart && live.start_retry.is_some_and(|(_, waiting)| waiting) {
            return Some(Failed);
        }
        if same_stop && live.state == State::Stopping {
            return failure
                .filter(|(_, message)| message.starts_with("It hasn't stopped"))
                .map(|_| Failed);
        }
        if restart
            && ((newer_run && live.state == State::Starting)
                || queued
                || live.after_stop
                || live.start_waiting
                || live.start_retry.is_some()
                || (same_stop && (live.stop_after.is_some_and(is_restart) || live.state.is_steam_job())))
        {
            return None;
        }
        // A later run may have come and gone between observations. Claim a failure only if
        // the engine reported one or left the profile stopped with a start hold.
        Some(if failure.is_some() || (restart && live.state == State::Stopped && held) {
            Failed
        } else {
            Unknown
        })
    }
}

fn is_restart(after: After) -> bool {
    matches!(
        after,
        After::Restart | After::UpdateRestart | After::QueueRestart | After::QueueUpdateRestart
    )
}

fn shutdown_events(live: &Live) -> Option<u64> {
    (live.state == State::Running).then(|| live.event_counts[Event::ShuttingDown.slot()])
}

fn with_profile<T>(engine: &Engine, id: &str, read: impl FnOnce(usize, &Server, &Live) -> T) -> Option<T> {
    let config = engine.config();
    let (index, server) = config.servers.iter().enumerate().find(|(_, server)| server.endpoint == id)?;
    engine.live().get(index).map(|live| read(index, server, live))
}

pub(super) struct TrackedStop {
    pub(super) run: Run,
    pub(super) event: AuditEvent,
    pub(super) outcome: Option<JobState>,
    unknown_since_ms: Option<i64>,
    auth: Option<RestartAuth>,
    denied: Option<Arc<Mutex<Option<String>>>>,
}

impl TrackedStop {
    pub(super) fn new(run: Run, event: AuditEvent) -> Self {
        Self {
            run,
            event,
            outcome: None,
            unknown_since_ms: None,
            auth: None,
            denied: None,
        }
    }

    pub(super) fn with_auth(mut self, auth: RestartAuth, denied: Arc<Mutex<Option<String>>>) -> Self {
        self.auth = Some(auth);
        self.denied = Some(denied);
        self
    }

    pub(super) fn job_id(&self) -> Option<&str> {
        self.event.job_id.as_deref()
    }
}

impl ApiState {
    pub(super) fn refresh_stops(&mut self, engine: &Engine, clock: &dyn Clock) -> Result<()> {
        // The failure was logged when the record was deferred.
        let _ = self.open_db(clock).and_then(|()| {
            let (audit, db) = self.open_audit(clock)?;
            if audit.has_pending() {
                audit.flush(db)?;
            }
            Ok(())
        });
        let mut result = Ok(());
        let mut index = 0;
        while index < self.stops.len() {
            match self.refresh_stop(index, engine, clock) {
                Ok(true) => {
                    let stop = self.stops.swap_remove(index);
                    // A failed observer can retire before an in-flight stop hands its
                    // authorization to the post-stop worker. Leave that guard for the worker.
                    if let Some(auth) = stop.auth.as_ref().filter(|_| stop.outcome != Some(JobState::Failed)) {
                        engine.clear_matching_restart_auth(stop.run.profile(), auth);
                    }
                    if let Some(outcome) = stop.outcome {
                        self.audit_result(clock, &stop.event, audit_outcome(outcome));
                    }
                }
                Ok(false) => index += 1,
                Err(why) => {
                    result = Err(why);
                    index += 1;
                }
            }
        }
        if let Err(why) = self.refresh_lifecycle(engine, clock) {
            if result.is_ok() {
                result = Err(why);
            }
        }
        if let Err(why) = self.refresh_backup_jobs(clock) {
            if result.is_ok() {
                result = Err(why);
            }
        }
        result
    }

    fn refresh_stop(&mut self, index: usize, engine: &Engine, clock: &dyn Clock) -> Result<bool> {
        let stop = &mut self.stops[index];
        if stop.outcome.is_none() {
            if let Some(reason) = stop.denied.as_ref().and_then(|denied| lock(denied).clone()) {
                stop.run.cancel(engine);
                stop.outcome = Some(JobState::Failed);
                stop.event.cause = Some(reason);
            } else if let Some(auth) = &stop.auth {
                if !stop.run.has_restarted(engine) {
                    if let Err(reason) = auth.check() {
                        if stop.run.cancel(engine) {
                            engine.clear_matching_restart_auth(stop.run.profile(), auth);
                        } else {
                            engine.cancel_guarded_start(stop.run.profile(), auth);
                        }
                        stop.outcome = Some(JobState::Failed);
                        stop.event.cause = Some(reason);
                    }
                }
            }
        }
        let (observed, cancellable) = if stop.outcome.is_some() {
            (stop.outcome, false)
        } else {
            stop.run.observe(engine)
        };
        let observed = if observed == Some(JobState::Unknown) {
            let now = clock.now_ms();
            let since = *stop.unknown_since_ms.get_or_insert(now);
            (now.saturating_sub(since) >= UNKNOWN_GRACE_MS).then_some(JobState::Unknown)
        } else {
            stop.unknown_since_ms = None;
            observed
        };
        stop.outcome = stop.outcome.or(observed);
        let outcome = stop.outcome;
        let Some(id) = stop.job_id().map(str::to_owned) else {
            return Ok(outcome.is_some());
        };
        if let Some(outcome) = outcome {
            let outcome = if outcome == JobState::Cancelled && !self.db().job(&id)?.cancellable_now {
                JobState::Unknown
            } else {
                outcome
            };
            self.stops[index].outcome = Some(outcome);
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

pub(super) fn audit_outcome(outcome: JobState) -> AuditOutcome {
    match outcome {
        JobState::Succeeded => AuditOutcome::Succeeded,
        JobState::Failed => AuditOutcome::Failed,
        JobState::Cancelled => AuditOutcome::Cancelled,
        _ => AuditOutcome::Unknown,
    }
}

pub(super) fn watch(state: &mut ApiState, shared: &Arc<Mutex<ApiState>>, engine: &Arc<Engine>, clock: &Arc<dyn Clock>) {
    if state.watching_stops {
        return;
    }
    state.watching_stops = true;
    let (shared, engine, clock) = (Arc::downgrade(shared), Arc::downgrade(engine), clock.clone());
    let mut wait = Duration::from_millis(250);
    thread::spawn(move || {
        let mut reported = false;
        loop {
            thread::sleep(wait);
            let Some((shared, engine)) = shared.upgrade().zip(engine.upgrade()) else {
                return;
            };
            let mut state = lock(&shared);
            // Observe under the engine's locks, then release them before persisting and auditing.
            match state.refresh_stops(&engine, clock.as_ref()) {
                Err(why) if !reported => {
                    log::error!("Could not update host stop jobs: {why}");
                    reported = true;
                }
                Ok(()) => reported = false,
                Err(_) => {}
            }
            if !state.needs_watch() {
                state.watching_stops = false;
                return;
            }
            // Only audit replay left: retry storage slowly rather than four opens a second while it stays broken.
            wait = Duration::from_millis(
                if state.stops.is_empty() && state.lifecycle.is_empty() && state.backup_jobs.is_empty() {
                    5_000
                } else {
                    250
                },
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::super::{tests::fixture, HostApi};
    use super::*;
    use crate::host::TestClock;

    fn observed_run(after: After, live: &Live) -> Run {
        Run {
            profile: "test-id".into(),
            generation: live.run_generation,
            after,
            cancel: live.cancel.clone(),
            last_failure: live.last_failure.as_ref().map(|(at, _)| *at),
            shutdown_events: shutdown_events(live),
        }
    }

    fn track(api: &HostApi<'_>, engine: &Engine, clock: &TestClock, after: After) -> String {
        let mut state = lock(&api.state);
        let job = state.db_mut().create_job(&api.host_id, clock, api.random).unwrap();
        state.transition(&job.id, JobState::Running, clock).unwrap();
        let event = AuditEvent {
            job_id: Some(job.id.clone()),
            operation: "stop-fixture".into(),
            ..Default::default()
        };
        state.stops.push(TrackedStop::new(observed_run(after, &engine.live()[0]), event));
        job.id
    }

    #[test]
    fn stop_does_not_claim_a_replaced_token_or_a_new_engine_failure() {
        let mut live = Live {
            state: State::Stopped,
            ..Live::default()
        };
        let run = observed_run(After::Nothing, &live);
        assert_eq!(run.outcome(false, &live, false), Some(JobState::Succeeded));
        live.cancel = Arc::new(AtomicBool::new(true));
        let replaced = run.outcome(false, &live, false);
        live.cancel = run.cancel.clone();
        live.last_failure = Some((
            DateTime::from_timestamp_millis(1_000).unwrap().with_timezone(&Local),
            "Game exited during countdown".into(),
        ));
        let crashed = run.outcome(false, &live, false);
        assert_eq!((replaced, crashed), (Some(JobState::Unknown), Some(JobState::Failed)));
    }

    #[test]
    fn countdown_exit_without_a_shutdown_event_is_unknown() {
        let mut live = Live {
            state: State::Running,
            ..Live::default()
        };
        let run = observed_run(After::Nothing, &live);
        live.state = State::Stopped;
        live.in_countdown = true;
        let interrupted = run.outcome(false, &live, false);
        live.in_countdown = false;
        let after_worker_cleanup = run.outcome(false, &live, false);
        live.event_counts[Event::ShuttingDown.slot()] += 1;
        let confirmed = run.outcome(false, &live, false);
        assert_eq!(
            (interrupted, after_worker_cleanup, confirmed),
            (Some(JobState::Unknown), Some(JobState::Unknown), Some(JobState::Succeeded))
        );
    }

    #[test]
    fn restart_queue_handoff_leaves_job_running_until_the_new_run() {
        use crate::engine::Queued;
        fixture(|api, engine, clock| {
            engine.live()[0].state = State::Stopped;
            let id = track(api, engine, clock, After::Restart);
            let mut state = lock(&api.state);
            lock(&engine.queue).push_back(Queued::UpdateStart(0, 0));
            state.refresh_stops(engine, clock).unwrap();
            lock(&engine.queue)[0] = Queued::StartOnly(0);
            state.refresh_stops(engine, clock).unwrap();
            clock.advance(UNKNOWN_GRACE_MS + 1);
            state.refresh_stops(engine, clock).unwrap();
            assert_eq!(state.db().job(&id).unwrap().state, JobState::Running);
            lock(&engine.queue).clear();
            state.refresh_stops(engine, clock).unwrap();
            assert_eq!(state.db().job(&id).unwrap().state, JobState::Running);
            clock.advance(1_000);
            {
                let mut live = engine.live();
                live[0].run_generation += 1;
                live[0].state = State::Running;
            }
            state.refresh_stops(engine, clock).unwrap();
            assert_eq!(state.db().job(&id).unwrap().state, JobState::Succeeded);
        });
    }

    #[test]
    fn unknown_requires_one_uninterrupted_grace_period() {
        fixture(|api, engine, clock| {
            engine.live()[0].state = State::Stopped;
            let id = track(api, engine, clock, After::Restart);
            let mut state = lock(&api.state);
            state.refresh_stops(engine, clock).unwrap();
            assert_eq!(state.db().job(&id).unwrap().state, JobState::Running);
            clock.advance(15_000);
            engine.live()[0].start_waiting = true;
            state.refresh_stops(engine, clock).unwrap();
            engine.live()[0].start_waiting = false;
            state.refresh_stops(engine, clock).unwrap();
            clock.advance(29_999);
            state.refresh_stops(engine, clock).unwrap();
            assert_eq!(state.db().job(&id).unwrap().state, JobState::Running);
            clock.advance(1);
            state.refresh_stops(engine, clock).unwrap();
            assert_eq!(state.db().job(&id).unwrap().state, JobState::Unknown);
        });
    }

    #[test]
    fn terminal_stop_audit_is_retried_exactly_once_after_an_append_failure() {
        fixture(|api, engine, clock| {
            engine.live()[0].state = State::Stopped;
            let id = track(api, engine, clock, After::Nothing);
            let mut state = lock(&api.state);
            let path = state.dir.join("host-audit.jsonl");
            std::fs::create_dir(&path).unwrap();
            state.refresh_stops(engine, clock).unwrap();
            assert_eq!(state.db().job(&id).unwrap().state, JobState::Succeeded);
            std::fs::remove_dir(&path).unwrap();
            state.refresh_stops(engine, clock).unwrap();
            state.refresh_stops(engine, clock).unwrap();
            let log = std::fs::read_to_string(path).expect("terminal audit result was not replayed");
            assert_eq!(log.matches("\"outcome\":\"succeeded\"").count(), 1, "{log}");
            assert!(log.contains(&id), "{log}");
        });
    }
}
