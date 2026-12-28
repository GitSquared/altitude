// A delivery is one intake with a durable identity. The caller keeps the id across
// retries, so a commit whose acknowledgment was lost can be replayed; the store keeps
// the one task it committed, so the replay answers the same task instead of founding a
// second. Both stores write the record in the same transaction as the task, so a failed
// intake leaves no record and a committed one is the database's to enforce.

use super::TaskDraft;
use crate::task::TaskError;

#[derive(Clone, Debug)]
pub struct Delivery {
    pub id: String,
}

pub struct IntakeReceipt {
    pub task_id: String,
    pub created: bool,
}

pub struct IntakeCommit {
    pub task_id: String,
    pub request: String,
}

pub(super) fn request_of(draft: &TaskDraft) -> Result<String, TaskError> {
    serde_json::to_string(&serde_json::json!({
        "intent": draft.intent,
        "project": draft.project.id,
        "agent": draft.agent_kind,
    }))
    .map_err(TaskError::HistoryData)
}

pub(super) fn request_mismatch() -> TaskError {
    TaskError::OperationRejected(
        "this delivery id already names a task for a different intent, project or agent",
    )
}
