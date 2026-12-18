//! Stable error codes: every host error has a code, a message and the fields concerned
//! (spec, "Requests and jobs"). Codes are wire contract: never rename one, only add.

use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The host does not offer this operation.
    Unsupported,
    /// The request carries a field or enum value this writer does not know.
    UnknownField,
    /// A request id was reused with a different body, caller, host or operation.
    RequestIdReused,
    /// A file belongs to a newer Hub; nothing was written.
    SchemaTooNew,
    /// `host-state.sqlite3` failed its check and no good backup could replace it.
    StateDamaged,
    /// The audit record could not be written, so the privileged mutation was refused.
    AuditUnavailable,
    /// No job has that id.
    JobNotFound,
    /// The job is past the point where stopping would leave partial data.
    NotCancellable,
    /// The fields being committed changed since editing began.
    RevisionConflict,
    /// No plan has that id.
    PlanNotFound,
    /// The plan is older than its 10 minute expiry.
    PlanExpired,
    /// The plan was already executed.
    PlanUsed,
    /// The plan belongs to another caller or host.
    PlanNotYours,
    PermissionRequired,
    /// Revalidation found targets, revisions or running state changed since the preview.
    PlanStale,
    /// No question has that id.
    QuestionNotFound,
    /// Another client answered the question first.
    QuestionAnswered,
    /// The answer is not one of the question's choices.
    BadChoice,
    /// `host-state.sqlite3` could not be opened, read or written.
    StateUnavailable,
    /// The host state store reached its size or record limit.
    StateFull,
    /// No request record has that id.
    RequestNotFound,
    /// The job cannot move from its current state to the requested one.
    InvalidJobTransition,
    InvalidRequest,
    HostMismatch,
    OperationRefused,
    RequestInProgress,
    ServerNotFound,
    BackupNotFound,
    PlayerNotFound,
}

/// A refused request: stable `code`, a human `message`, and the request `fields` concerned.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HostError {
    pub code: ErrorCode,
    pub message: String,
    pub fields: Vec<String>,
}

impl HostError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            fields: Vec::new(),
        }
    }

    pub fn with_fields(mut self, fields: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.fields = fields.into_iter().map(Into::into).collect();
        self
    }
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for HostError {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, to_value};

    #[test]
    fn every_error_code_keeps_its_wire_string() {
        use ErrorCode::*;

        // No wildcard arm: a new variant fails to compile until its wire string is pinned here.
        fn wire(code: ErrorCode) -> &'static str {
            match code {
                Unsupported => "unsupported",
                UnknownField => "unknown_field",
                RequestIdReused => "request_id_reused",
                SchemaTooNew => "schema_too_new",
                StateDamaged => "state_damaged",
                AuditUnavailable => "audit_unavailable",
                JobNotFound => "job_not_found",
                NotCancellable => "not_cancellable",
                RevisionConflict => "revision_conflict",
                PlanNotFound => "plan_not_found",
                PlanExpired => "plan_expired",
                PlanUsed => "plan_used",
                PlanNotYours => "plan_not_yours",
                PermissionRequired => "permission_required",
                PlanStale => "plan_stale",
                QuestionNotFound => "question_not_found",
                QuestionAnswered => "question_answered",
                BadChoice => "bad_choice",
                StateUnavailable => "state_unavailable",
                StateFull => "state_full",
                RequestNotFound => "request_not_found",
                InvalidJobTransition => "invalid_job_transition",
                InvalidRequest => "invalid_request",
                HostMismatch => "host_mismatch",
                OperationRefused => "operation_refused",
                RequestInProgress => "request_in_progress",
                ServerNotFound => "server_not_found",
                BackupNotFound => "backup_not_found",
                PlayerNotFound => "player_not_found",
            }
        }
        let all = [
            Unsupported,
            UnknownField,
            RequestIdReused,
            SchemaTooNew,
            StateDamaged,
            AuditUnavailable,
            JobNotFound,
            NotCancellable,
            RevisionConflict,
            PlanNotFound,
            PlanExpired,
            PlanUsed,
            PlanNotYours,
            PermissionRequired,
            PlanStale,
            QuestionNotFound,
            QuestionAnswered,
            BadChoice,
            StateUnavailable,
            StateFull,
            RequestNotFound,
            InvalidJobTransition,
            InvalidRequest,
            HostMismatch,
            OperationRefused,
            RequestInProgress,
            ServerNotFound,
            BackupNotFound,
            PlayerNotFound,
        ];
        for code in all {
            assert_eq!(to_value(code).unwrap(), wire(code));
        }
    }

    #[test]
    fn host_error_json_always_has_code_message_and_fields() {
        let error = HostError::new(ErrorCode::UnknownField, "Unknown configuration field");
        assert_eq!(
            to_value(&error).unwrap(),
            json!({"code":"unknown_field","message":"Unknown configuration field","fields":[]})
        );
        assert_eq!(
            to_value(error.with_fields(["port"])).unwrap(),
            json!({"code":"unknown_field","message":"Unknown configuration field","fields":["port"]})
        );
    }
}
