//! Host-bound jobs and their legal transitions.

use rusqlite::{
    params,
    types::{FromSql, FromSqlError, FromSqlResult, ValueRef},
    Connection, OptionalExtension, Transaction, TransactionBehavior,
};
use serde::Serialize;

use super::{
    error::{ErrorCode, HostError},
    new_id,
    requests::RequestRetention,
    state::{state_sql, HostState},
    Clock, Random,
};

const FINAL: &str = "'succeeded', 'failed', 'cancelled', 'unknown'";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Accepted,
    Running,
    WaitingForDecision,
    Succeeded,
    Failed,
    Cancelled,
    Unknown,
}

impl JobState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Running => "running",
            Self::WaitingForDecision => "waiting_for_decision",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Unknown => "unknown",
        }
    }

    fn is_final(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled | Self::Unknown)
    }

    fn may_transition_to(self, next: Self) -> bool {
        use JobState::*;
        matches!(
            (self, next),
            (Accepted | WaitingForDecision, Running)
                | (Accepted | Running, WaitingForDecision)
                | (Running, Succeeded)
                | (Accepted | Running | WaitingForDecision, Failed | Unknown)
        )
    }
}

impl FromSql for JobState {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        match value.as_str()? {
            "accepted" => Ok(Self::Accepted),
            "running" => Ok(Self::Running),
            "waiting_for_decision" => Ok(Self::WaitingForDecision),
            "succeeded" => Ok(Self::Succeeded),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            "unknown" => Ok(Self::Unknown),
            other => Err(FromSqlError::Other(format!("Invalid job state: {other}").into())),
        }
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub id: String,
    pub host_id: String,
    pub state: JobState,
    pub cancellable_now: bool,
    pub created_ms: i64,
    pub updated_ms: i64,
    /// Why it failed and what to do next, where the work says so.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

const COLUMNS: &str = "id, host_id, state, cancellable, created_ms, updated_ms, (SELECT message FROM job_messages WHERE job = jobs.id)";

impl HostState {
    pub fn create_job(&mut self, host_id: &str, clock: &dyn Clock, random: &dyn Random) -> Result<Job, HostError> {
        self.create_job_with(RequestRetention::default(), host_id, clock, random)
    }

    /// Finished jobs follow the request record limits, so the table cannot grow without bound.
    fn create_job_with(
        &mut self,
        retention: RequestRetention,
        host_id: &str,
        clock: &dyn Clock,
        random: &dyn Random,
    ) -> Result<Job, HostError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(state_sql)?;
        let job = create_job_in_tx(&tx, retention, host_id, clock, random, false)?;
        tx.commit().map_err(state_sql)?;
        Ok(job)
    }

    pub fn job(&self, id: &str) -> Result<Job, HostError> {
        load_job(&self.db, id)
    }

    pub(super) fn recent_jobs(&self, host_id: &str, limit: u32) -> Result<Vec<Job>, HostError> {
        let mut statement = self
            .db
            .prepare(&format!("SELECT {COLUMNS} FROM jobs WHERE host_id=?1 ORDER BY rowid DESC LIMIT ?2"))
            .map_err(state_sql)?;
        let rows = statement.query_map(params![host_id, limit], job_row).map_err(state_sql)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(state_sql)
    }

    pub fn transition_job(&mut self, id: &str, next: JobState, clock: &dyn Clock) -> Result<Job, HostError> {
        if next == JobState::Cancelled {
            return self.cancel_job(id, clock);
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(state_sql)?;
        let mut job = load_job(&tx, id)?;
        if !job.state.may_transition_to(next) {
            return Err(HostError::new(
                ErrorCode::InvalidJobTransition,
                format!("Cannot move a job from {} to {}", job.state.as_str(), next.as_str()),
            )
            .with_fields(["state"]));
        }
        job.state = next;
        job.cancellable_now &= !next.is_final();
        save_job(&tx, &mut job, clock)?;
        tx.commit().map_err(state_sql)?;
        Ok(job)
    }

    /// Keeps why job `id` failed, for whoever asks how it ended.
    pub fn explain_job(&mut self, id: &str, message: &str) -> Result<(), HostError> {
        self.db
            .execute(
                "INSERT INTO job_messages (job, message) SELECT id, ?2 FROM jobs WHERE id=?1
             ON CONFLICT(job) DO UPDATE SET message=excluded.message",
                params![id, message],
            )
            .map_err(state_sql)?;
        Ok(())
    }

    /// Persist this before crossing the point where cancellation could leave partial data.
    pub fn mark_job_not_cancellable(&mut self, id: &str, clock: &dyn Clock) -> Result<Job, HostError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(state_sql)?;
        let mut job = load_job(&tx, id)?;
        if job.cancellable_now {
            job.cancellable_now = false;
            save_job(&tx, &mut job, clock)?;
            tx.commit().map_err(state_sql)?;
        }
        Ok(job)
    }

    pub fn cancel_job(&mut self, id: &str, clock: &dyn Clock) -> Result<Job, HostError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(state_sql)?;
        let mut job = load_job(&tx, id)?;
        if job.state == JobState::Cancelled {
            return Ok(job);
        }
        if !job.cancellable_now {
            return Err(HostError::new(ErrorCode::NotCancellable, "This job cannot be cancelled now"));
        }
        job.state = JobState::Cancelled;
        job.cancellable_now = false;
        save_job(&tx, &mut job, clock)?;
        tx.commit().map_err(state_sql)?;
        Ok(job)
    }

    pub fn mark_unfinished_unknown(&mut self, clock: &dyn Clock) -> Result<usize, HostError> {
        self.db
            .execute(
                "UPDATE jobs SET state='unknown', cancellable=0, updated_ms=?1
             WHERE state IN ('accepted', 'running', 'waiting_for_decision')",
                [clock.now_ms()],
            )
            .map_err(state_sql)
    }
}

pub(super) fn create_job_in_tx(
    tx: &Transaction<'_>,
    retention: RequestRetention,
    host_id: &str,
    clock: &dyn Clock,
    random: &dyn Random,
    exempt_cap: bool,
) -> Result<Job, HostError> {
    let id = new_id(random);
    let now = clock.now_ms();
    tx.execute(
        &format!(
            "DELETE FROM jobs WHERE state IN ({FINAL}) AND updated_ms < ?1 AND rowid <=
                (SELECT rowid FROM jobs ORDER BY rowid DESC LIMIT 1 OFFSET ?2)"
        ),
        params![now.saturating_sub(retention.max_age_ms), retention.keep_newest.saturating_sub(1)],
    )
    .map_err(state_sql)?;
    let count: u32 = tx.query_row("SELECT count(*) FROM jobs", [], |row| row.get(0)).map_err(state_sql)?;
    let excess = count.saturating_add(1).saturating_sub(retention.max_records);
    if excess > 0 {
        let removed = tx
            .execute(
                &format!(
                    "DELETE FROM jobs WHERE rowid IN (
                        SELECT rowid FROM jobs WHERE state IN ({FINAL}) ORDER BY updated_ms, rowid LIMIT ?1)"
                ),
                [excess],
            )
            .map_err(state_sql)?;
        if removed < excess as usize && !exempt_cap {
            return Err(HostError::new(
                ErrorCode::StateFull,
                "Job store has reached its unfinished-job limit",
            ));
        }
    }
    tx.execute(
        "INSERT INTO jobs (id, host_id, state, cancellable, created_ms, updated_ms)
         VALUES (?1, ?2, 'accepted', 1, ?3, ?3)",
        params![id, host_id, now],
    )
    .map_err(state_sql)?;
    Ok(Job {
        id,
        host_id: host_id.into(),
        state: JobState::Accepted,
        cancellable_now: true,
        created_ms: now,
        updated_ms: now,
        message: None,
    })
}

fn load_job(db: &Connection, id: &str) -> Result<Job, HostError> {
    db.query_row(&format!("SELECT {COLUMNS} FROM jobs WHERE id=?1"), [id], job_row)
        .optional()
        .map_err(state_sql)?
        .ok_or_else(|| HostError::new(ErrorCode::JobNotFound, "No job has that id").with_fields(["job_id"]))
}

fn job_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Job> {
    Ok(Job {
        id: row.get(0)?,
        host_id: row.get(1)?,
        state: row.get(2)?,
        cancellable_now: row.get(3)?,
        created_ms: row.get(4)?,
        updated_ms: row.get(5)?,
        message: row.get(6)?,
    })
}

fn save_job(db: &Connection, job: &mut Job, clock: &dyn Clock) -> Result<(), HostError> {
    job.updated_ms = clock.now_ms();
    db.execute(
        "UPDATE jobs SET state=?1, cancellable=?2, updated_ms=?3 WHERE id=?4",
        params![job.state.as_str(), job.cancellable_now, job.updated_ms, job.id],
    )
    .map_err(state_sql)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{error::ErrorCode, TestClock, TestRandom};
    use crate::paths::own_dir;

    #[test]
    fn jobs_persist_host_identity_and_legal_transitions_only() {
        let dir = own_dir("host-jobs-transitions");
        let clock = TestClock::new(1);
        let (mut state, _) = HostState::open(&dir, &clock).unwrap();
        let job = state.create_job("host", &clock, &TestRandom::new(1)).unwrap();
        assert_eq!(job.state, JobState::Accepted);
        assert!(job.cancellable_now);
        let err = state.transition_job(&job.id, JobState::Succeeded, &clock).unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidJobTransition);
        assert_eq!(state.job(&job.id).unwrap(), job);
        for next in [
            JobState::Running,
            JobState::WaitingForDecision,
            JobState::Running,
            JobState::Succeeded,
        ] {
            clock.advance(1);
            assert_eq!(state.transition_job(&job.id, next, &clock).unwrap().state, next);
        }
        assert_eq!(
            state.transition_job(&job.id, JobState::Running, &clock).unwrap_err().code,
            ErrorCode::InvalidJobTransition
        );
        drop(state);
        let (state, _) = HostState::open(&dir, &clock).unwrap();
        let finished = state.job(&job.id).unwrap();
        assert_eq!(
            (finished.host_id.as_str(), finished.state, finished.created_ms, finished.updated_ms),
            ("host", JobState::Succeeded, 1, 5)
        );
        assert!(!finished.cancellable_now);
    }

    #[test]
    fn job_cancel_is_idempotent_and_blocked_past_the_no_partial_data_point() {
        let dir = own_dir("host-jobs-cancel");
        let clock = TestClock::new(1);
        let random = TestRandom::new(1);
        let (mut state, _) = HostState::open(&dir, &clock).unwrap();
        let job = state.create_job("host", &clock, &random).unwrap();
        clock.set(2);
        let cancelled = state.cancel_job(&job.id, &clock).unwrap();
        clock.set(3);
        assert_eq!(cancelled.state, JobState::Cancelled);
        assert!(!cancelled.cancellable_now);
        assert_eq!(state.cancel_job(&job.id, &clock).unwrap(), cancelled);

        let job = state.create_job("host", &clock, &random).unwrap();
        state.transition_job(&job.id, JobState::Running, &clock).unwrap();
        assert!(!state.mark_job_not_cancellable(&job.id, &clock).unwrap().cancellable_now);
        state.transition_job(&job.id, JobState::WaitingForDecision, &clock).unwrap();
        for outcome in [
            state.cancel_job(&job.id, &clock),
            state.transition_job(&job.id, JobState::Cancelled, &clock),
        ] {
            assert_eq!(outcome.unwrap_err().code, ErrorCode::NotCancellable);
        }
        assert_eq!(state.job(&job.id).unwrap().state, JobState::WaitingForDecision);
    }

    #[test]
    fn why_a_job_failed_is_kept_with_it_and_goes_with_it() {
        let dir = own_dir("host-job-message");
        let (clock, random) = (TestClock::new(1_000), TestRandom::new(5));
        let (state, _) = HostState::open(&dir, &clock).unwrap();
        // As an earlier version left it.
        state.db.execute_batch("DROP TABLE job_messages").unwrap();
        drop(state);
        let (mut state, _) = HostState::open(&dir, &clock).unwrap();
        let job = state.create_job("host", &clock, &random).unwrap();
        assert!(!serde_json::to_string(&job).unwrap().contains("message"));
        state.explain_job(&job.id, "first").unwrap();
        state.explain_job(&job.id, "Close the programs").unwrap();
        state.explain_job("no-such-job", "nobody").unwrap();
        let failed = state.transition_job(&job.id, JobState::Failed, &clock).unwrap();
        assert_eq!(failed.message.as_deref(), Some("Close the programs"));
        assert_eq!(state.recent_jobs("host", 5).unwrap(), [failed]);
        state.db.execute("DELETE FROM jobs", []).unwrap();
        let kept: i64 = state
            .db
            .query_row("SELECT count(*) FROM job_messages", [], |row| row.get(0))
            .unwrap();
        assert_eq!(kept, 0);
    }

    #[test]
    fn unknown_job_ids_return_job_not_found() {
        let dir = own_dir("host-jobs-missing");
        let clock = TestClock::new(1);
        let (mut state, _) = HostState::open(&dir, &clock).unwrap();
        for result in [
            state.job("missing"),
            state.transition_job("missing", JobState::Running, &clock),
            state.mark_job_not_cancellable("missing", &clock),
            state.cancel_job("missing", &clock),
        ] {
            assert_eq!(result.unwrap_err().code, ErrorCode::JobNotFound);
        }
    }

    #[test]
    fn mark_unfinished_unknown_preserves_final_jobs_and_clears_cancellability() {
        let dir = own_dir("host-jobs-recovery");
        let clock = TestClock::new(1);
        let random = TestRandom::new(1);
        let (mut state, _) = HostState::open(&dir, &clock).unwrap();
        let mut jobs = Vec::new();
        for wanted in [
            JobState::Accepted,
            JobState::Running,
            JobState::WaitingForDecision,
            JobState::Succeeded,
            JobState::Failed,
            JobState::Cancelled,
            JobState::Unknown,
        ] {
            let job = state.create_job("host", &clock, &random).unwrap();
            if wanted == JobState::Succeeded {
                state.transition_job(&job.id, JobState::Running, &clock).unwrap();
            }
            if wanted != JobState::Accepted {
                state.transition_job(&job.id, wanted, &clock).unwrap();
            }
            jobs.push((job.id, wanted));
        }
        clock.set(2);
        assert_eq!(state.mark_unfinished_unknown(&clock).unwrap(), 3);
        assert_eq!(state.mark_unfinished_unknown(&clock).unwrap(), 0);
        for (id, wanted) in jobs {
            let job = state.job(&id).unwrap();
            let unfinished = matches!(wanted, JobState::Accepted | JobState::Running | JobState::WaitingForDecision);
            assert_eq!(job.state, if unfinished { JobState::Unknown } else { wanted });
            assert_eq!(job.updated_ms, if unfinished { 2 } else { 1 });
            assert!(!job.cancellable_now);
        }
    }

    #[test]
    fn job_retention_keeps_unfinished_new_and_recent_jobs_and_caps_the_total() {
        let dir = own_dir("host-jobs-retention");
        let clock = TestClock::new(0);
        let random = TestRandom::new(1);
        let (mut state, _) = HostState::open(&dir, &clock).unwrap();
        let keep = RequestRetention {
            max_age_ms: 100,
            keep_newest: 2,
            max_records: 4,
        };
        let finished = |state: &mut HostState, clock: &TestClock| {
            let job = state.create_job_with(keep, "host", clock, &random).unwrap();
            state.transition_job(&job.id, JobState::Failed, clock).unwrap();
            job.id
        };
        let running = state.create_job_with(keep, "host", &clock, &random).unwrap().id;
        let old = finished(&mut state, &clock);
        clock.set(150);
        let recent = finished(&mut state, &clock);
        // `old` is over the age limit but still among the newest two.
        assert!(state.job(&old).is_ok());
        state.create_job_with(keep, "host", &clock, &random).unwrap();
        assert_eq!(state.job(&old).unwrap_err().code, ErrorCode::JobNotFound);
        let newer = finished(&mut state, &clock);
        for id in [&running, &recent, &newer] {
            assert!(state.job(id).is_ok());
        }
        // The cap drops the oldest finished jobs, never an unfinished one, and refuses when only those remain.
        finished(&mut state, &clock);
        assert_eq!(state.job(&recent).unwrap_err().code, ErrorCode::JobNotFound);
        assert!(state.job(&running).is_ok());
        let full = RequestRetention { max_records: 1, ..keep };
        assert_eq!(
            state.create_job_with(full, "host", &clock, &random).unwrap_err().code,
            ErrorCode::StateFull
        );
        let defaults = RequestRetention::default();
        assert_eq!(
            (defaults.max_age_ms, defaults.keep_newest, defaults.max_records),
            (7 * 24 * 60 * 60 * 1000, 10_000, 50_000)
        );
    }
}
