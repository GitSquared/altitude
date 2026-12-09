// A delivery is one intake with a durable identity. The caller keeps the id across
// retries, so a commit whose acknowledgment was lost can be replayed; the store keeps
// the one task it committed, so the replay answers the same task instead of founding a
// second. Both stores write the record in the same transaction as the task, so a failed
// intake leaves no record and a committed one is the database's to enforce.

use super::TaskDraft;
use crate::task::TaskError;

// The identity a caller holds for one delivery. The store scopes it to the operator, so
// two operators may use the same id; a caller with more than one event source
// namespaces its own ids so they do not collide under it.
#[derive(Clone, Debug)]
pub struct Delivery {
    pub id: String,
}

// What an intake committed. `created` is false when this call found the id already
// committed: the same task, nothing written, and no second wake.
pub struct IntakeReceipt {
    pub task_id: String,
    pub created: bool,
}

// The delivery record a replay reads before it does anything mutable: which task the
// id committed and the request it names. A caller can answer a replay from this alone,
// without reading the tracker again.
pub struct IntakeCommit {
    pub task_id: String,
    pub request: String,
}

// The request a delivery id is committed to: the intent, the project and the agent. A
// replay must name the same one, so a reused id cannot quietly point at different work.
// The operator label and the agent conversation are the store's to fill when the task is
// founded and are not part of the request a caller replays.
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
