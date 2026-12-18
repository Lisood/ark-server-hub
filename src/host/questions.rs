//! Host-owned decisions (host interface contract).

use std::collections::BTreeMap;

use rusqlite::{params, TransactionBehavior};
use serde::Serialize;

use super::{
    error::{ErrorCode, HostError},
    new_id,
    state::{state_sql, HostState},
    Clock, Random,
};

pub const MAX_RESOLVED_QUESTIONS: usize = 2_048;
pub const MAX_QUESTION_NOTICES: usize = 2_048;
pub const QUESTION_RETENTION_MS: i64 = 7 * 24 * 60 * 60 * 1000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuestionSpec {
    pub server: String,
    pub choices: Vec<String>,
    pub timeout_default: String,
    pub deadline_ms: i64,
    pub started_by: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Question {
    pub id: String,
    #[serde(flatten)]
    pub spec: QuestionSpec,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Answer {
    pub choice: String,
    /// Absent when the host applied the timeout default.
    pub operator: Option<String>,
    pub answered_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TimeoutNotice {
    pub question_id: String,
    pub server: String,
    pub answer: Answer,
}

pub struct Questions<'a> {
    clock: &'a dyn Clock,
    random: &'a dyn Random,
    pending: BTreeMap<String, Question>,
    resolved: BTreeMap<String, Answer>,
    notices: Vec<TimeoutNotice>,
}

impl<'a> Questions<'a> {
    pub fn new(clock: &'a dyn Clock, random: &'a dyn Random) -> Self {
        Self {
            clock,
            random,
            pending: BTreeMap::new(),
            resolved: BTreeMap::new(),
            notices: Vec::new(),
        }
    }

    pub fn raise(&mut self, spec: QuestionSpec) -> Result<Question, HostError> {
        if !spec.choices.contains(&spec.timeout_default) {
            return Err(HostError::new(ErrorCode::BadChoice, "Timeout default must be a choice").with_fields(["timeout_default"]));
        }
        let id = loop {
            let id = new_id(self.random);
            if !self.pending.contains_key(&id) && !self.resolved.contains_key(&id) {
                break id;
            }
        };
        let question = Question { id, spec };
        self.pending.insert(question.id.clone(), question.clone());
        Ok(question)
    }

    pub fn pending(&mut self) -> impl Iterator<Item = &Question> {
        self.expire_due();
        self.pending.values()
    }

    pub fn answer(&mut self, id: &str, operator: &str, choice: &str) -> Result<Answer, HostError> {
        let now = self.clock.now_ms();
        if self.pending.get(id).is_some_and(|question| question.spec.deadline_ms <= now) {
            self.finish_timeout(id, now);
        }
        if let Some(answer) = self.resolved.get(id) {
            let message = match &answer.operator {
                Some(operator) => format!("Question was already answered by {operator}"),
                None => "Question was already answered by its timeout default".into(),
            };
            return Err(HostError::new(ErrorCode::QuestionAnswered, message));
        }
        let question = self
            .pending
            .get(id)
            .ok_or_else(|| HostError::new(ErrorCode::QuestionNotFound, "Question not found"))?;
        if !question.spec.choices.iter().any(|candidate| candidate == choice) {
            return Err(HostError::new(ErrorCode::BadChoice, "Answer must be one of the question's choices").with_fields(["choice"]));
        }
        let answer = Answer {
            choice: choice.into(),
            operator: Some(operator.into()),
            answered_at_ms: now,
        };
        self.pending.remove(id);
        self.resolved.insert(id.into(), answer.clone());
        self.prune_memory(now);
        Ok(answer)
    }

    /// Called by the host even when no client is connected.
    pub fn expire_due(&mut self) {
        let now = self.clock.now_ms();
        let expired: Vec<_> = self
            .pending
            .values()
            .filter(|question| question.spec.deadline_ms <= now)
            .map(|question| question.id.clone())
            .collect();
        for id in expired {
            self.finish_timeout(&id, now);
        }
    }

    pub fn resolution(&self, id: &str) -> Option<&Answer> {
        self.resolved.get(id)
    }

    pub fn notices(&self) -> &[TimeoutNotice] {
        &self.notices
    }

    pub fn load(state: &HostState, clock: &'a dyn Clock, random: &'a dyn Random) -> Result<Self, HostError> {
        let mut questions = Self::new(clock, random);
        questions.sync_from(state)?;
        Ok(questions)
    }

    pub fn sync_from(&mut self, state: &HostState) -> Result<(), HostError> {
        let mut pending = BTreeMap::new();
        let mut resolved = BTreeMap::new();
        {
            let mut stmt = state
                .db
                .prepare(
                    "SELECT id, server, choices, timeout_default, deadline_ms, started_by,
                            answer_choice, answer_operator, answered_at_ms
                     FROM questions",
                )
                .map_err(state_sql)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, Option<String>>(7)?,
                        row.get::<_, Option<i64>>(8)?,
                    ))
                })
                .map_err(state_sql)?;
            for row in rows {
                let (id, server, choices_json, timeout_default, deadline_ms, started_by, answer_choice, answer_operator, answered_at_ms) =
                    row.map_err(state_sql)?;
                let choices: Vec<String> = serde_json::from_str(&choices_json)
                    .map_err(|error| HostError::new(ErrorCode::StateDamaged, format!("Stored question choices: {error}")))?;
                match (answer_choice, answered_at_ms) {
                    (Some(choice), Some(answered_at_ms)) => {
                        resolved.insert(
                            id,
                            Answer {
                                choice,
                                operator: answer_operator,
                                answered_at_ms,
                            },
                        );
                    }
                    (None, None) => {
                        let question = Question {
                            id: id.clone(),
                            spec: QuestionSpec {
                                server,
                                choices,
                                timeout_default,
                                deadline_ms,
                                started_by,
                            },
                        };
                        pending.insert(id, question);
                    }
                    _ => {
                        return Err(HostError::new(
                            ErrorCode::StateDamaged,
                            "Stored question has incomplete resolution fields",
                        ));
                    }
                }
            }
        }
        let mut notices = Vec::new();
        {
            let mut stmt = state
                .db
                .prepare(
                    "SELECT question_id, server, choice, operator, answered_at_ms
                     FROM question_notices ORDER BY ordinal ASC",
                )
                .map_err(state_sql)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok(TimeoutNotice {
                        question_id: row.get(0)?,
                        server: row.get(1)?,
                        answer: Answer {
                            choice: row.get(2)?,
                            operator: row.get(3)?,
                            answered_at_ms: row.get(4)?,
                        },
                    })
                })
                .map_err(state_sql)?;
            for row in rows {
                notices.push(row.map_err(state_sql)?);
            }
        }
        self.pending = pending;
        self.resolved = resolved;
        self.notices = notices;
        self.prune_memory(self.clock.now_ms());
        Ok(())
    }

    pub fn raise_persisted(&mut self, state: &mut HostState, spec: QuestionSpec) -> Result<Question, HostError> {
        if !spec.choices.contains(&spec.timeout_default) {
            return Err(HostError::new(ErrorCode::BadChoice, "Timeout default must be a choice").with_fields(["timeout_default"]));
        }
        let choices = serde_json::to_string(&spec.choices)
            .map_err(|error| HostError::new(ErrorCode::StateUnavailable, format!("Question choices: {error}")))?;
        let id = loop {
            let id = new_id(self.random);
            if !self.pending.contains_key(&id) && !self.resolved.contains_key(&id) {
                break id;
            }
        };
        let tx = state
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(state_sql)?;
        tx.execute(
            "INSERT INTO questions (id, server, choices, timeout_default, deadline_ms, started_by)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, spec.server, choices, spec.timeout_default, spec.deadline_ms, spec.started_by],
        )
        .map_err(state_sql)?;
        tx.commit().map_err(state_sql)?;
        let question = Question { id, spec };
        self.pending.insert(question.id.clone(), question.clone());
        Ok(question)
    }

    pub fn answer_persisted(&mut self, state: &mut HostState, id: &str, operator: &str, choice: &str) -> Result<Answer, HostError> {
        let now = self.clock.now_ms();
        if self.pending.get(id).is_some_and(|question| question.spec.deadline_ms <= now) {
            self.finish_timeout_persisted(state, id, now)?;
        }
        if let Some(answer) = self.resolved.get(id) {
            let message = match &answer.operator {
                Some(operator) => format!("Question was already answered by {operator}"),
                None => "Question was already answered by its timeout default".into(),
            };
            return Err(HostError::new(ErrorCode::QuestionAnswered, message));
        }
        let question = self
            .pending
            .get(id)
            .ok_or_else(|| HostError::new(ErrorCode::QuestionNotFound, "Question not found"))?
            .clone();
        if !question.spec.choices.iter().any(|candidate| candidate == choice) {
            return Err(HostError::new(ErrorCode::BadChoice, "Answer must be one of the question's choices").with_fields(["choice"]));
        }
        let choices = serde_json::to_string(&question.spec.choices)
            .map_err(|error| HostError::new(ErrorCode::StateUnavailable, format!("Question choices: {error}")))?;
        let answer = Answer {
            choice: choice.into(),
            operator: Some(operator.into()),
            answered_at_ms: now,
        };
        let tx = state
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(state_sql)?;
        tx.execute(
            "INSERT INTO questions (id, server, choices, timeout_default, deadline_ms, started_by,
                                    answer_choice, answer_operator, answered_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(id) DO UPDATE SET
                answer_choice=excluded.answer_choice,
                answer_operator=excluded.answer_operator,
                answered_at_ms=excluded.answered_at_ms",
            params![
                question.id,
                question.spec.server,
                choices,
                question.spec.timeout_default,
                question.spec.deadline_ms,
                question.spec.started_by,
                answer.choice,
                answer.operator,
                answer.answered_at_ms
            ],
        )
        .map_err(state_sql)?;
        tx.commit().map_err(state_sql)?;
        self.pending.remove(id);
        self.resolved.insert(id.into(), answer.clone());
        self.prune_persisted(state, now)?;
        Ok(answer)
    }

    pub fn expire_due_persisted(&mut self, state: &mut HostState) -> Result<Vec<TimeoutNotice>, HostError> {
        let now = self.clock.now_ms();
        let expired: Vec<_> = self
            .pending
            .values()
            .filter(|question| question.spec.deadline_ms <= now)
            .map(|question| question.id.clone())
            .collect();
        let mut added = Vec::with_capacity(expired.len());
        for id in expired {
            added.push(self.finish_timeout_persisted(state, &id, now)?);
        }
        Ok(added)
    }

    pub fn pending_persisted(&mut self, state: &mut HostState) -> Result<Vec<Question>, HostError> {
        self.expire_due_persisted(state)?;
        Ok(self.pending.values().cloned().collect())
    }

    fn finish_timeout_persisted(&mut self, state: &mut HostState, id: &str, now: i64) -> Result<TimeoutNotice, HostError> {
        let question = self.pending.get(id).expect("question was pending").clone();
        let choices = serde_json::to_string(&question.spec.choices)
            .map_err(|error| HostError::new(ErrorCode::StateUnavailable, format!("Question choices: {error}")))?;
        let answer = Answer {
            choice: question.spec.timeout_default.clone(),
            operator: None,
            answered_at_ms: now,
        };
        let tx = state
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(state_sql)?;
        tx.execute(
            "INSERT INTO questions (id, server, choices, timeout_default, deadline_ms, started_by,
                                    answer_choice, answer_operator, answered_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8)
             ON CONFLICT(id) DO UPDATE SET
                answer_choice=excluded.answer_choice,
                answer_operator=NULL,
                answered_at_ms=excluded.answered_at_ms",
            params![
                question.id,
                question.spec.server,
                choices,
                question.spec.timeout_default,
                question.spec.deadline_ms,
                question.spec.started_by,
                answer.choice,
                answer.answered_at_ms
            ],
        )
        .map_err(state_sql)?;
        tx.execute(
            "INSERT OR IGNORE INTO question_notices (question_id, server, choice, operator, answered_at_ms)
             VALUES (?1, ?2, ?3, NULL, ?4)",
            params![question.id, question.spec.server, answer.choice, answer.answered_at_ms],
        )
        .map_err(state_sql)?;
        tx.commit().map_err(state_sql)?;
        self.pending.remove(id);
        self.resolved.insert(question.id.clone(), answer.clone());
        let notice = TimeoutNotice {
            question_id: question.id,
            server: question.spec.server,
            answer,
        };
        self.notices.push(notice.clone());
        self.prune_persisted(state, now)?;
        Ok(notice)
    }

    fn finish_timeout(&mut self, id: &str, now: i64) {
        let question = self.pending.remove(id).expect("question was pending");
        let answer = Answer {
            choice: question.spec.timeout_default,
            operator: None,
            answered_at_ms: now,
        };
        self.resolved.insert(question.id.clone(), answer.clone());
        self.notices.push(TimeoutNotice {
            question_id: question.id,
            server: question.spec.server,
            answer,
        });
        self.prune_memory(now);
    }

    fn prune_memory(&mut self, now: i64) {
        let cutoff = now.saturating_sub(QUESTION_RETENTION_MS);
        self.resolved.retain(|_, answer| answer.answered_at_ms >= cutoff);
        if self.resolved.len() > MAX_RESOLVED_QUESTIONS {
            let excess = self.resolved.len() - MAX_RESOLVED_QUESTIONS;
            let mut by_age: Vec<(i64, String)> = self
                .resolved
                .iter()
                .map(|(id, answer)| (answer.answered_at_ms, id.clone()))
                .collect();
            by_age.sort();
            for (_, id) in by_age.into_iter().take(excess) {
                self.resolved.remove(&id);
            }
        }
        self.notices.retain(|notice| notice.answer.answered_at_ms >= cutoff);
        if self.notices.len() > MAX_QUESTION_NOTICES {
            let drop_count = self.notices.len() - MAX_QUESTION_NOTICES;
            self.notices.drain(..drop_count);
        }
    }

    fn prune_persisted(&mut self, state: &mut HostState, now: i64) -> Result<(), HostError> {
        let cutoff = now.saturating_sub(QUESTION_RETENTION_MS);
        let tx = state
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(state_sql)?;
        tx.execute(
            "DELETE FROM questions WHERE answered_at_ms IS NOT NULL AND answered_at_ms < ?1",
            params![cutoff],
        )
        .map_err(state_sql)?;
        tx.execute(
            "DELETE FROM questions WHERE id IN (
                SELECT id FROM questions WHERE answered_at_ms IS NOT NULL
                ORDER BY answered_at_ms DESC, id DESC LIMIT -1 OFFSET ?1
            )",
            params![MAX_RESOLVED_QUESTIONS as i64],
        )
        .map_err(state_sql)?;
        tx.execute("DELETE FROM question_notices WHERE answered_at_ms < ?1", params![cutoff])
            .map_err(state_sql)?;
        tx.execute(
            "DELETE FROM question_notices WHERE ordinal IN (
                SELECT ordinal FROM question_notices ORDER BY ordinal DESC LIMIT -1 OFFSET ?1
            )",
            params![MAX_QUESTION_NOTICES as i64],
        )
        .map_err(state_sql)?;
        tx.commit().map_err(state_sql)?;
        self.prune_memory(now);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{error::ErrorCode, TestClock, TestRandom};

    fn spec() -> QuestionSpec {
        QuestionSpec {
            server: "server-1".into(),
            choices: vec!["keep_running".into(), "force_stop".into()],
            timeout_default: "keep_running".into(),
            deadline_ms: 150,
            started_by: "alice".into(),
        }
    }

    #[test]
    fn pending_questions_are_the_same_for_every_client() {
        let (clock, random) = (TestClock::new(100), TestRandom::new(5));
        let mut questions = Questions::new(&clock, &random);
        let question = questions.raise(spec()).unwrap();
        assert_eq!(question.spec, spec());
        assert_eq!(question.id.len(), 32);
        assert_eq!(questions.pending().collect::<Vec<_>>(), vec![&question]);
        assert_eq!(questions.pending().collect::<Vec<_>>(), vec![&question]);
    }

    #[test]
    fn first_answer_wins_and_later_answers_name_its_operator() {
        let (clock, random) = (TestClock::new(100), TestRandom::new(5));
        let mut questions = Questions::new(&clock, &random);
        let question = questions.raise(spec()).unwrap();
        let answer = questions.answer(&question.id, "bob", "force_stop").unwrap();
        assert_eq!(answer.choice, "force_stop");
        assert_eq!(answer.operator.as_deref(), Some("bob"));
        assert_eq!(answer.answered_at_ms, 100);
        let error = questions.answer(&question.id, "carol", "keep_running").unwrap_err();
        assert_eq!(error.code, ErrorCode::QuestionAnswered);
        assert!(error.message.contains("bob"));
        assert_eq!(questions.resolution(&question.id), Some(&answer));
        assert_eq!(questions.pending().count(), 0);
    }

    #[test]
    fn bad_choice_leaves_question_pending_and_default_must_be_a_choice() {
        let (clock, random) = (TestClock::new(100), TestRandom::new(5));
        let mut questions = Questions::new(&clock, &random);
        let mut invalid = spec();
        invalid.timeout_default = "restart".into();
        let error = questions.raise(invalid).unwrap_err();
        assert_eq!(error.code, ErrorCode::BadChoice);
        assert_eq!(error.fields, ["timeout_default"]);
        let question = questions.raise(spec()).unwrap();
        let error = questions.answer(&question.id, "bob", "restart").unwrap_err();
        assert_eq!(error.code, ErrorCode::BadChoice);
        assert_eq!(error.fields, ["choice"]);
        assert_eq!(questions.pending().collect::<Vec<_>>(), vec![&question]);
    }

    #[test]
    fn expiry_applies_timeout_default_and_records_one_notice() {
        let (clock, random) = (TestClock::new(100), TestRandom::new(5));
        let mut questions = Questions::new(&clock, &random);
        let question = questions.raise(spec()).unwrap();
        clock.set(149);
        questions.expire_due();
        assert_eq!(questions.pending().count(), 1);
        assert!(questions.notices().is_empty());
        clock.set(150);
        let error = questions.answer(&question.id, "bob", "force_stop").unwrap_err();
        assert_eq!(error.code, ErrorCode::QuestionAnswered);
        assert!(error.message.contains("timeout"));
        let answer = Answer {
            choice: "keep_running".into(),
            operator: None,
            answered_at_ms: 150,
        };
        questions.expire_due();
        assert_eq!(questions.pending().count(), 0);
        assert_eq!(questions.resolution(&question.id), Some(&answer));
        assert_eq!(
            questions.notices(),
            &[TimeoutNotice {
                question_id: question.id,
                server: "server-1".into(),
                answer
            }]
        );
    }

    #[test]
    fn host_expires_questions_with_no_client() {
        let (clock, random) = (TestClock::new(100), TestRandom::new(5));
        let mut questions = Questions::new(&clock, &random);
        let question = questions.raise(spec()).unwrap();
        clock.set(151);
        questions.expire_due();
        assert_eq!(questions.resolution(&question.id).unwrap().choice, "keep_running");
        assert_eq!(questions.notices().len(), 1);
    }

    #[test]
    fn unknown_question_returns_question_not_found() {
        let (clock, random) = (TestClock::new(100), TestRandom::new(5));
        let mut questions = Questions::new(&clock, &random);
        assert_eq!(
            questions.answer("missing", "bob", "force_stop").unwrap_err().code,
            ErrorCode::QuestionNotFound
        );
    }

    #[test]
    fn persisted_questions_answers_and_timeout_notices_survive_reopen() {
        use crate::paths::own_dir;

        let dir = own_dir("host-questions-persist");
        let (clock, random) = (TestClock::new(100), TestRandom::new(11));
        let (mut state, _) = HostState::open(&dir, &clock).unwrap();
        let mut questions = Questions::load(&state, &clock, &random).unwrap();

        let pending = questions
            .raise_persisted(
                &mut state,
                QuestionSpec {
                    deadline_ms: 500,
                    ..spec()
                },
            )
            .unwrap();
        let answered = questions
            .raise_persisted(
                &mut state,
                QuestionSpec {
                    deadline_ms: 500,
                    ..spec()
                },
            )
            .unwrap();
        let timed_out = questions
            .raise_persisted(
                &mut state,
                QuestionSpec {
                    deadline_ms: 150,
                    ..spec()
                },
            )
            .unwrap();

        let op_answer = questions.answer_persisted(&mut state, &answered.id, "bob", "force_stop").unwrap();
        clock.set(160);
        let expired = questions.expire_due_persisted(&mut state).unwrap();
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].question_id, timed_out.id);
        drop((questions, state));

        let (mut state, _) = HostState::open(&dir, &clock).unwrap();
        let mut reloaded = Questions::load(&state, &clock, &random).unwrap();
        assert_eq!(reloaded.pending_persisted(&mut state).unwrap(), vec![pending.clone()]);
        assert_eq!(reloaded.resolution(&answered.id), Some(&op_answer));
        assert_eq!(
            reloaded.resolution(&timed_out.id),
            Some(&Answer {
                choice: "keep_running".into(),
                operator: None,
                answered_at_ms: 160,
            })
        );
        assert_eq!(reloaded.notices(), expired.as_slice());
        // Answering an already-resolved question after restart still names the original operator.
        let err = reloaded
            .answer_persisted(&mut state, &answered.id, "carol", "keep_running")
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::QuestionAnswered);
        assert!(err.message.contains("bob"));
    }

    #[test]
    fn resolved_questions_and_notices_evict_by_retention_and_capacity() {
        use crate::paths::own_dir;

        let dir = own_dir("host-questions-evict");
        let (clock, random) = (TestClock::new(1_000), TestRandom::new(29));
        let (mut state, _) = HostState::open(&dir, &clock).unwrap();
        let mut questions = Questions::load(&state, &clock, &random).unwrap();

        let old = questions
            .raise_persisted(
                &mut state,
                QuestionSpec {
                    deadline_ms: 1_500,
                    ..spec()
                },
            )
            .unwrap();
        clock.set(1_500);
        questions.expire_due_persisted(&mut state).unwrap();
        assert_eq!(questions.notices().len(), 1);
        assert!(questions.resolution(&old.id).is_some());

        // Advance past retention window and resolve a fresh question: old entry and notice are swept in memory and SQLite.
        let later = 1_500 + QUESTION_RETENTION_MS + 1;
        clock.set(later);
        let fresh = questions
            .raise_persisted(
                &mut state,
                QuestionSpec {
                    deadline_ms: later + 500,
                    ..spec()
                },
            )
            .unwrap();
        questions.answer_persisted(&mut state, &fresh.id, "alice", "force_stop").unwrap();
        assert!(questions.resolution(&old.id).is_none());
        assert!(questions.notices().is_empty());
        assert!(questions.resolution(&fresh.id).is_some());

        let reloaded = Questions::load(&state, &clock, &random).unwrap();
        assert!(reloaded.resolution(&old.id).is_none());
        assert!(reloaded.notices().is_empty());
        assert!(reloaded.resolution(&fresh.id).is_some());

        // Memory capacity bound evicts oldest resolved entries and notices.
        let mut mem = Questions::new(&clock, &random);
        let total = MAX_RESOLVED_QUESTIONS + 5;
        for step in 0..total {
            clock.set(later + step as i64);
            let q = mem
                .raise(QuestionSpec {
                    deadline_ms: later + step as i64,
                    ..spec()
                })
                .unwrap();
            mem.expire_due();
            let _ = q;
        }
        assert_eq!(mem.resolved.len(), MAX_RESOLVED_QUESTIONS);
        assert_eq!(mem.notices.len(), MAX_QUESTION_NOTICES);
    }
}
