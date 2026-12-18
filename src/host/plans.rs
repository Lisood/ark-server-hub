//! Destructive previews and single-use execution (host interface contract).

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::Value;

use super::{
    error::{ErrorCode, HostError},
    new_id, Clock, Random,
};

const PLAN_LIFETIME_MS: i64 = 10 * 60 * 1_000;
const MAX_PLANS: usize = 512;

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DestructivePlan {
    pub id: String,
    pub caller: String,
    pub host: String,
    /// The destructive operation previewed; the plan executes only that operation.
    pub operation: String,
    pub targets: Value,
    pub revisions: BTreeMap<String, String>,
    pub warnings: Vec<String>,
    pub expires_at_ms: i64,
}

pub struct Plans<'a> {
    clock: &'a dyn Clock,
    random: &'a dyn Random,
    entries: BTreeMap<String, (DestructivePlan, bool)>,
}

impl<'a> Plans<'a> {
    pub fn new(clock: &'a dyn Clock, random: &'a dyn Random) -> Self {
        Self {
            clock,
            random,
            entries: BTreeMap::new(),
        }
    }

    pub fn preview(
        &mut self,
        caller: &str,
        host: &str,
        operation: &str,
        targets: Value,
        revisions: BTreeMap<String, String>,
        warnings: Vec<String>,
    ) -> DestructivePlan {
        // Keep answering PlanExpired for one more lifetime, then forget, so the map stays bounded.
        let now = self.clock.now_ms();
        self.entries
            .retain(|_, (plan, _)| plan.expires_at_ms.saturating_add(PLAN_LIFETIME_MS) > now);
        while self.entries.len() >= MAX_PLANS {
            // Prefer evicting already-expired or already-used entries before active plans.
            let victim = self
                .entries
                .iter()
                .min_by_key(|(_, (plan, used))| {
                    let inactive = *used || now >= plan.expires_at_ms;
                    (!inactive, plan.expires_at_ms)
                })
                .map(|(id, _)| id.clone());
            match victim {
                Some(id) => {
                    self.entries.remove(&id);
                }
                None => break,
            }
        }
        let id = loop {
            let id = new_id(self.random);
            if !self.entries.contains_key(&id) {
                break id;
            }
        };
        let plan = DestructivePlan {
            id,
            caller: caller.into(),
            host: host.into(),
            operation: operation.into(),
            targets,
            revisions,
            warnings,
            expires_at_ms: now.saturating_add(PLAN_LIFETIME_MS),
        };
        self.entries.insert(plan.id.clone(), (plan.clone(), false));
        plan
    }

    /// Validate caller, host, operation, expiry, and single-use status, then consume the plan
    /// and return a clone so expensive revalidation (filesystem/ZIP/engine locks) can run without
    /// holding the plans mutex.
    pub fn claim(&mut self, id: &str, caller: &str, host: &str, operation: &str) -> Result<DestructivePlan, HostError> {
        let (plan, used) = self
            .entries
            .get_mut(id)
            .ok_or_else(|| HostError::new(ErrorCode::PlanNotFound, "Plan not found"))?;
        if plan.caller != caller || plan.host != host || plan.operation != operation {
            return Err(HostError::new(
                ErrorCode::PlanNotYours,
                "Plan belongs to another caller, host or operation",
            ));
        }
        if self.clock.now_ms() >= plan.expires_at_ms {
            return Err(HostError::new(ErrorCode::PlanExpired, "Plan has expired"));
        }
        if *used {
            return Err(HostError::new(ErrorCode::PlanUsed, "Plan has already been used"));
        }
        *used = true;
        Ok(plan.clone())
    }

    /// Revalidate the stored targets, physical identity, revisions and running state
    /// under the host's reservation. A stale plan is consumed and needs a new preview.
    pub fn execute(
        &mut self,
        id: &str,
        caller: &str,
        host: &str,
        operation: &str,
        revalidate: impl FnOnce(&DestructivePlan) -> Result<(), String>,
    ) -> Result<&DestructivePlan, HostError> {
        let (plan, used) = self
            .entries
            .get_mut(id)
            .ok_or_else(|| HostError::new(ErrorCode::PlanNotFound, "Plan not found"))?;
        if plan.caller != caller || plan.host != host || plan.operation != operation {
            return Err(HostError::new(
                ErrorCode::PlanNotYours,
                "Plan belongs to another caller, host or operation",
            ));
        }
        if self.clock.now_ms() >= plan.expires_at_ms {
            return Err(HostError::new(ErrorCode::PlanExpired, "Plan has expired"));
        }
        if *used {
            return Err(HostError::new(ErrorCode::PlanUsed, "Plan has already been used"));
        }
        *used = true;
        revalidate(plan).map_err(|message| HostError::new(ErrorCode::PlanStale, message))?;
        Ok(plan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{error::ErrorCode, TestClock, TestRandom};
    use serde_json::json;

    fn preview(plans: &mut Plans<'_>) -> DestructivePlan {
        plans.preview(
            "alice",
            "host-a",
            "wipe",
            json!([{"id":"server-1","size":1024,"players":2,"backup":"before-wipe"}]),
            BTreeMap::from([("server-1".into(), "revision-1".into())]),
            vec!["A backup will be taken".into()],
        )
    }

    #[test]
    fn preview_keeps_exact_targets_revisions_warnings_and_binding() {
        let (clock, random) = (TestClock::new(50), TestRandom::new(1));
        let mut plans = Plans::new(&clock, &random);
        let plan = preview(&mut plans);
        assert_eq!(plan.expires_at_ms, 600_050);
        assert_eq!(plan.caller, "alice");
        assert_eq!(plan.host, "host-a");
        assert_eq!(plan.operation, "wipe");
        assert_eq!(
            plan.targets,
            json!([{"id":"server-1","size":1024,"players":2,"backup":"before-wipe"}])
        );
        assert_eq!(plan.revisions["server-1"], "revision-1");
        assert_eq!(plan.warnings, ["A backup will be taken"]);
        assert_ne!(plan.id, preview(&mut plans).id);
        let executed = plans
            .execute(&plan.id, "alice", "host-a", "wipe", |stored| {
                assert_eq!(stored, &plan);
                Ok(())
            })
            .unwrap();
        assert_eq!(executed, &plan);
    }

    #[test]
    fn unknown_plan_returns_plan_not_found() {
        let (clock, random) = (TestClock::new(50), TestRandom::new(1));
        let mut plans = Plans::new(&clock, &random);
        assert_eq!(
            plans
                .execute("missing", "alice", "host-a", "wipe", |_| unreachable!())
                .unwrap_err()
                .code,
            ErrorCode::PlanNotFound
        );
    }

    #[test]
    fn plan_expires_at_ten_minutes() {
        let (clock, random) = (TestClock::new(50), TestRandom::new(1));
        let mut plans = Plans::new(&clock, &random);
        let first = preview(&mut plans);
        let second = preview(&mut plans);
        clock.advance(599_999);
        plans.execute(&first.id, "alice", "host-a", "wipe", |_| Ok(())).unwrap();
        clock.advance(1);
        assert_eq!(
            plans
                .execute(&second.id, "alice", "host-a", "wipe", |_| unreachable!())
                .unwrap_err()
                .code,
            ErrorCode::PlanExpired
        );
    }

    #[test]
    fn plan_is_bound_to_caller_host_and_operation() {
        let (clock, random) = (TestClock::new(0), TestRandom::new(1));
        let mut plans = Plans::new(&clock, &random);
        let plan = preview(&mut plans);
        for (caller, host, operation) in [
            ("bob", "host-a", "wipe"),
            ("alice", "host-b", "wipe"),
            ("alice", "host-a", "restore"),
        ] {
            assert_eq!(
                plans
                    .execute(&plan.id, caller, host, operation, |_| unreachable!())
                    .unwrap_err()
                    .code,
                ErrorCode::PlanNotYours
            );
        }
        plans.execute(&plan.id, "alice", "host-a", "wipe", |_| Ok(())).unwrap();
    }

    #[test]
    fn successful_execution_consumes_plan() {
        let (clock, random) = (TestClock::new(0), TestRandom::new(1));
        let mut plans = Plans::new(&clock, &random);
        let plan = preview(&mut plans);
        plans.execute(&plan.id, "alice", "host-a", "wipe", |_| Ok(())).unwrap();
        assert_eq!(
            plans
                .execute(&plan.id, "alice", "host-a", "wipe", |_| unreachable!())
                .unwrap_err()
                .code,
            ErrorCode::PlanUsed
        );
    }

    #[test]
    fn stale_revalidation_refuses_and_consumes_plan() {
        let (clock, random) = (TestClock::new(0), TestRandom::new(1));
        let mut plans = Plans::new(&clock, &random);
        let plan = preview(&mut plans);
        let error = plans
            .execute(&plan.id, "alice", "host-a", "wipe", |_| Err("Server started".into()))
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::PlanStale);
        assert_eq!(error.message, "Server started");
        assert_eq!(
            plans
                .execute(&plan.id, "alice", "host-a", "wipe", |_| unreachable!())
                .unwrap_err()
                .code,
            ErrorCode::PlanUsed
        );
    }

    #[test]
    fn old_plans_are_forgotten_one_lifetime_after_expiry() {
        let (clock, random) = (TestClock::new(0), TestRandom::new(1));
        let mut plans = Plans::new(&clock, &random);
        let old = preview(&mut plans);
        clock.advance(2 * PLAN_LIFETIME_MS - 1);
        preview(&mut plans);
        assert_eq!(
            plans
                .execute(&old.id, "alice", "host-a", "wipe", |_| unreachable!())
                .unwrap_err()
                .code,
            ErrorCode::PlanExpired
        );
        clock.advance(1);
        preview(&mut plans);
        assert_eq!(plans.entries.len(), 2);
        assert_eq!(
            plans
                .execute(&old.id, "alice", "host-a", "wipe", |_| unreachable!())
                .unwrap_err()
                .code,
            ErrorCode::PlanNotFound
        );
    }

    #[test]
    fn preview_bounds_total_stored_plans() {
        let (clock, random) = (TestClock::new(0), TestRandom::new(1));
        let mut plans = Plans::new(&clock, &random);
        let mut last = None;
        for i in 0..(MAX_PLANS + 25) {
            clock.set(i as i64);
            last = Some(preview(&mut plans));
        }
        assert_eq!(plans.entries.len(), MAX_PLANS);
        let newest = last.unwrap();
        plans.execute(&newest.id, "alice", "host-a", "wipe", |_| Ok(())).unwrap();
    }
}
