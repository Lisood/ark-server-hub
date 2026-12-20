//! Durable mutation request ids and replay results.

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::Value;

use super::{
    canonical_digest,
    error::{ErrorCode, HostError},
    jobs::{create_job_in_tx, Job},
    state::{state_sql, HostState},
    Clock, Random,
};

const SEVEN_DAYS_MS: i64 = 7 * 24 * 60 * 60 * 1000;

#[derive(Clone, Copy)]
pub struct RequestRetention {
    pub max_age_ms: i64,
    pub keep_newest: u32,
    pub max_records: u32,
}

impl Default for RequestRetention {
    fn default() -> Self {
        Self {
            max_age_ms: SEVEN_DAYS_MS,
            keep_newest: 10_000,
            max_records: 50_000,
        }
    }
}

#[derive(Clone, Copy)]
pub struct Request<'a> {
    pub id: &'a str,
    /// A stable, namespaced caller identifier such as "uid:1000" or "key:123".
    pub caller: &'a str,
    pub host: &'a str,
    pub operation: &'a str,
    pub body: &'a Value,
}

#[derive(Debug, PartialEq, Eq)]
pub enum BeginRequest {
    Recorded,
    Running,
    Finished(Value),
}

#[derive(Debug, PartialEq, Eq)]
pub enum BeginRequestJob {
    Recorded(Job),
    Running,
    Finished(Value),
}

impl HostState {
    /// Only Recorded authorizes the caller to start work. The transaction commits before returning.
    pub fn begin_request(
        &mut self,
        request: Request<'_>,
        retention: RequestRetention,
        clock: &dyn Clock,
    ) -> Result<BeginRequest, HostError> {
        self.begin_request_for_policy(request, retention, clock, false)
    }

    pub fn begin_request_for_policy(
        &mut self,
        request: Request<'_>,
        retention: RequestRetention,
        clock: &dyn Clock,
        exempt_cap: bool,
    ) -> Result<BeginRequest, HostError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(state_sql)?;
        let outcome = begin_request_in_tx(&tx, request, retention, clock, exempt_cap)?;
        if outcome == BeginRequest::Recorded {
            tx.commit().map_err(state_sql)?;
        }
        Ok(outcome)
    }

    /// Atomically record a request and create its job inside a single SQLite IMMEDIATE transaction.
    pub fn begin_request_with_job(
        &mut self,
        request: Request<'_>,
        retention: RequestRetention,
        clock: &dyn Clock,
        random: &dyn Random,
    ) -> Result<BeginRequestJob, HostError> {
        self.begin_request_with_job_for_policy(request, retention, clock, random, false)
    }

    pub fn begin_request_with_job_for_policy(
        &mut self,
        request: Request<'_>,
        retention: RequestRetention,
        clock: &dyn Clock,
        random: &dyn Random,
        exempt_cap: bool,
    ) -> Result<BeginRequestJob, HostError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(state_sql)?;
        match begin_request_in_tx(&tx, request, retention, clock, exempt_cap)? {
            BeginRequest::Finished(value) => Ok(BeginRequestJob::Finished(value)),
            BeginRequest::Running => Ok(BeginRequestJob::Running),
            BeginRequest::Recorded => {
                let job = create_job_in_tx(&tx, retention, request.host, clock, random, exempt_cap)?;
                // The request may expire before its job. Keep only the caller and
                // route, atomically with the job, and prune them with the job.
                #[cfg(target_os = "linux")]
                if request.operation.ends_with("/execute") {
                    tx.execute(
                        "INSERT INTO job_origins(job,caller,operation) VALUES (?1,?2,?3)",
                        params![job.id, request.caller, request.operation],
                    )
                    .map_err(state_sql)?;
                }
                tx.commit().map_err(state_sql)?;
                Ok(BeginRequestJob::Recorded(job))
            }
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn own_job_operation(&self, job: &str, caller: &str) -> Result<Option<String>, HostError> {
        self.db
            .query_row(
                "SELECT operation FROM job_origins WHERE job=?1 AND caller=?2",
                params![job, caller],
                |row| row.get(0),
            )
            .optional()
            .map_err(state_sql)
    }

    /// Store the first result. A repeated finish returns that original result.
    pub fn finish_request(&mut self, id: &str, result: &Value, clock: &dyn Clock) -> Result<Value, HostError> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(state_sql)?;
        let updated = tx
            .execute(
                "UPDATE requests SET finished_ms=?1, result=?2 WHERE id=?3 AND result IS NULL",
                params![clock.now_ms(), result.to_string(), id],
            )
            .map_err(state_sql)?;
        if updated == 1 {
            tx.commit().map_err(state_sql)?;
            return Ok(result.clone());
        }
        let stored: Option<String> = tx
            .query_row("SELECT result FROM requests WHERE id=?1", [id], |row| row.get(0))
            .optional()
            .map_err(state_sql)?;
        stored
            .as_deref()
            .map(read_result)
            .transpose()?
            .ok_or_else(|| HostError::new(ErrorCode::RequestNotFound, "No request has that id").with_fields(["request_id"]))
    }
}

fn begin_request_in_tx(
    tx: &Transaction<'_>,
    request: Request<'_>,
    retention: RequestRetention,
    clock: &dyn Clock,
    exempt_cap: bool,
) -> Result<BeginRequest, HostError> {
    let digest = canonical_digest(request.body);
    let existing = tx
        .query_row(
            "SELECT caller, host, operation, digest, result FROM requests WHERE id=?1",
            [request.id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()
        .map_err(state_sql)?;
    if let Some((caller, host, operation, body, result)) = existing {
        if (caller.as_str(), host.as_str(), operation.as_str(), body.as_str())
            != (request.caller, request.host, request.operation, digest.as_str())
        {
            return Err(
                HostError::new(ErrorCode::RequestIdReused, "Request id already belongs to a different request").with_fields(["request_id"]),
            );
        }
        return match result {
            Some(result) => read_result(&result).map(BeginRequest::Finished),
            None => Ok(BeginRequest::Running),
        };
    }

    let cutoff = clock.now_ms().saturating_sub(retention.max_age_ms);
    tx.execute(
        "DELETE FROM requests WHERE finished_ms < ?1 AND ordinal <=
            (SELECT ordinal FROM requests ORDER BY ordinal DESC LIMIT 1 OFFSET ?2)",
        params![cutoff, retention.keep_newest.saturating_sub(1)],
    )
    .map_err(state_sql)?;
    let count: u32 = tx
        .query_row("SELECT count(*) FROM requests", [], |row| row.get(0))
        .map_err(state_sql)?;
    let excess = count.saturating_add(1).saturating_sub(retention.max_records);
    if excess > 0 {
        // The 7-day replay window wins over the record cap: only finished records older than max_age_ms may be evicted.
        let removed = tx
            .execute(
                "DELETE FROM requests WHERE ordinal IN (
                    SELECT ordinal FROM requests
                    WHERE finished_ms IS NOT NULL AND finished_ms < ?1
                    ORDER BY finished_ms, ordinal LIMIT ?2
                )",
                params![cutoff, excess],
            )
            .map_err(state_sql)?;
        if removed < excess as usize && !exempt_cap {
            return Err(HostError::new(
                ErrorCode::StateFull,
                "Request store has reached its record limit within the 7-day replay window",
            ));
        }
    }
    tx.execute(
        "INSERT INTO requests (id, caller, host, operation, digest) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![request.id, request.caller, request.host, request.operation, digest],
    )
    .map_err(state_sql)?;
    Ok(BeginRequest::Recorded)
}

fn read_result(result: &str) -> Result<Value, HostError> {
    serde_json::from_str(result).map_err(|error| HostError::new(ErrorCode::StateDamaged, format!("Stored request result: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{error::ErrorCode, TestClock};
    use crate::paths::own_dir;
    use serde_json::json;

    fn request<'a>(id: &'a str, body: &'a Value) -> Request<'a> {
        Request {
            id,
            caller: "local:42",
            host: "host",
            operation: "update",
            body,
        }
    }

    #[test]
    fn request_begin_and_result_are_durable_and_replayed() {
        let dir = own_dir("host-requests-durable");
        let clock = TestClock::new(10);
        let policy = RequestRetention::default();
        let body = serde_json::from_str(r#"{"b":2,"a":1}"#).unwrap();
        let req = request("1", &body);
        let (mut state, _) = HostState::open(&dir, &clock).unwrap();
        assert_eq!(state.begin_request(req, policy, &clock).unwrap(), BeginRequest::Recorded);
        drop(state);
        let (mut state, _) = HostState::open(&dir, &clock).unwrap();
        let reordered = json!({"a": 1, "b": 2});
        let repeat = request("1", &reordered);
        assert_eq!(state.begin_request(repeat, policy, &clock).unwrap(), BeginRequest::Running);
        let result = json!({"job": "some-id"});
        assert_eq!(state.finish_request("1", &result, &clock).unwrap(), result);
        drop(state);
        let (mut state, _) = HostState::open(&dir, &clock).unwrap();
        assert_eq!(state.finish_request("1", &Value::Null, &clock).unwrap(), result);
        assert_eq!(state.begin_request(repeat, policy, &clock).unwrap(), BeginRequest::Finished(result));
    }

    #[test]
    fn request_id_is_bound_to_caller_host_operation_and_canonical_body() {
        let dir = own_dir("host-requests-binding");
        let clock = TestClock::new(10);
        let policy = RequestRetention::default();
        let (mut state, _) = HostState::open(&dir, &clock).unwrap();
        let body = json!({"a": 1});
        let req = request("1", &body);
        state.begin_request(req, policy, &clock).unwrap();
        for changed in [
            Request { caller: "key:42", ..req },
            Request { host: "elsewhere", ..req },
            Request { operation: "stop", ..req },
            Request {
                body: &json!({"a": 2}),
                ..req
            },
        ] {
            assert_eq!(
                state.begin_request(changed, policy, &clock).unwrap_err().code,
                ErrorCode::RequestIdReused
            );
        }
    }

    #[test]
    fn request_retention_requires_both_old_finish_and_exclusion_from_newest() {
        let dir = own_dir("host-requests-age");
        let clock = TestClock::new(10);
        let policy = RequestRetention {
            max_age_ms: 7,
            keep_newest: 2,
            max_records: 8,
        };
        let (mut state, _) = HostState::open(&dir, &clock).unwrap();
        for id in ["old", "running", "recent", "protected"] {
            state.begin_request(request(id, &Value::Null), policy, &clock).unwrap();
        }
        for id in ["old", "protected"] {
            state.finish_request(id, &Value::Null, &clock).unwrap();
        }
        clock.set(17);
        state.finish_request("recent", &Value::Null, &clock).unwrap();
        state.begin_request(request("boundary", &Value::Null), policy, &clock).unwrap();
        assert!(stored(&state, "old"));
        clock.set(18);
        state.begin_request(request("later", &Value::Null), policy, &clock).unwrap();
        assert!(!stored(&state, "old"));
        assert!(!stored(&state, "protected"));
        assert!(stored(&state, "running") && stored(&state, "recent"));
        state.finish_request("later", &Value::Null, &clock).unwrap();
        clock.set(100);
        state.begin_request(request("newest", &Value::Null), policy, &clock).unwrap();
        assert!(stored(&state, "later"));
    }

    #[test]
    fn request_hard_cap_evicts_expired_finished_only_and_preserves_replay_window() {
        let dir = own_dir("host-requests-cap");
        let clock = TestClock::new(10);
        let policy = RequestRetention {
            max_age_ms: 7,
            keep_newest: 3,
            max_records: 3,
        };
        let (mut state, _) = HostState::open(&dir, &clock).unwrap();
        for id in ["running", "old", "new"] {
            state.begin_request(request(id, &Value::Null), policy, &clock).unwrap();
        }
        for id in ["new", "old"] {
            state.finish_request(id, &Value::Null, &clock).unwrap();
        }
        // Still inside the replay window: new privileged mutations are refused with StateFull.
        assert_eq!(
            state
                .begin_request(request("too-soon", &Value::Null), policy, &clock)
                .unwrap_err()
                .code,
            ErrorCode::StateFull
        );
        // Once past max_age_ms, expired finished records can be evicted to make room.
        clock.set(18);
        for id in ["next", "newest"] {
            assert_eq!(
                state.begin_request(request(id, &Value::Null), policy, &clock).unwrap(),
                BeginRequest::Recorded
            );
        }
        assert!(!stored(&state, "old") && !stored(&state, "new"));
        assert_eq!(
            state.begin_request(request("full", &Value::Null), policy, &clock).unwrap_err().code,
            ErrorCode::StateFull
        );
        assert_eq!(
            state.begin_request(request("running", &Value::Null), policy, &clock).unwrap(),
            BeginRequest::Running
        );
        assert_eq!(count(&state), 3);
    }

    #[test]
    fn request_retention_defaults_enforce_seven_day_window_over_fifty_thousand_cap() {
        let dir = own_dir("host-requests-defaults");
        let clock = TestClock::new(SEVEN_DAYS_MS);
        let policy = RequestRetention::default();
        assert_eq!(
            (policy.max_age_ms, policy.keep_newest, policy.max_records),
            (SEVEN_DAYS_MS, 10_000, 50_000)
        );
        let (mut state, _) = HostState::open(&dir, &clock).unwrap();
        state
            .db
            .execute_batch(
                "WITH RECURSIVE ids(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM ids WHERE n<50000)
             INSERT INTO requests(id, caller, host, operation, digest, finished_ms, result)
             SELECT n, 'caller', 'host', 'op', 'digest', CASE WHEN n<=40002 THEN 0 END,
                CASE WHEN n<=40002 THEN 'null' END FROM ids;",
            )
            .unwrap();
        // At exactly 7 days (finished_ms == cutoff == 0), all 50,000 records are inside the 7-day window.
        assert_eq!(
            state
                .begin_request(request("50_001", &Value::Null), policy, &clock)
                .unwrap_err()
                .code,
            ErrorCode::StateFull
        );
        assert_eq!(count(&state), 50_000);
        // Safety/supervisor actions remain exempt from the 50,000 cap without evicting 7-day records.
        assert_eq!(
            state
                .begin_request_for_policy(request("safety-1", &Value::Null), policy, &clock, true)
                .unwrap(),
            BeginRequest::Recorded
        );
        assert!(stored(&state, "1") && stored(&state, "safety-1"));
        assert_eq!(count(&state), 50_001);
        // One millisecond past 7 days, records with finished_ms == 0 are outside the replay window and pruned.
        clock.advance(1);
        state.begin_request(request("50_002", &Value::Null), policy, &clock).unwrap();
        assert!(!stored(&state, "1") && !stored(&state, "40002"));
        assert!(stored(&state, "safety-1") && stored(&state, "50_002"));
        assert_eq!(count(&state), 10_000);
    }

    #[test]
    fn begin_request_with_job_commits_or_rolls_back_atomically() {
        use crate::host::TestRandom;

        let dir = own_dir("host-requests-atomic-job");
        let clock = TestClock::new(50);
        let random = TestRandom::new(7);
        let policy = RequestRetention::default();
        let (mut state, _) = HostState::open(&dir, &clock).unwrap();
        state
            .db
            .execute_batch("CREATE TEMP TRIGGER fail_job BEFORE INSERT ON jobs BEGIN SELECT RAISE(FAIL, 'fixture'); END;")
            .unwrap();
        assert_eq!(
            state
                .begin_request_with_job(request("rolled-back", &Value::Null), policy, &clock, &random)
                .unwrap_err()
                .code,
            ErrorCode::StateUnavailable
        );
        // Rollback must leave neither the request nor a job.
        assert!(!stored(&state, "rolled-back"));
        assert_eq!(count(&state), 0);
        let job_count: u32 = state.db.query_row("SELECT count(*) FROM jobs", [], |r| r.get(0)).unwrap();
        assert_eq!(job_count, 0);

        state.db.execute_batch("DROP TRIGGER fail_job").unwrap();
        let BeginRequestJob::Recorded(job) = state
            .begin_request_with_job(request("committed", &Value::Null), policy, &clock, &random)
            .unwrap()
        else {
            panic!("expected atomic request + job record");
        };
        assert!(stored(&state, "committed"));
        assert_eq!(state.job(&job.id).unwrap(), job);
        // Replay while running returns Running without creating a second job.
        assert_eq!(
            state
                .begin_request_with_job(request("committed", &Value::Null), policy, &clock, &random)
                .unwrap(),
            BeginRequestJob::Running
        );
        let job_count: u32 = state.db.query_row("SELECT count(*) FROM jobs", [], |r| r.get(0)).unwrap();
        assert_eq!(job_count, 1);
    }

    fn stored(state: &HostState, id: &str) -> bool {
        state
            .db
            .query_row("SELECT EXISTS(SELECT 1 FROM requests WHERE id=?)", [id], |r| r.get(0))
            .unwrap()
    }

    fn count(state: &HostState) -> u32 {
        state.db.query_row("SELECT count(*) FROM requests", [], |r| r.get(0)).unwrap()
    }
}
