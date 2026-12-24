use std::error::Error;

use serde_json::{Value, json};

use crate::{
    config::Config,
    remote::operator_proof::Accept,
    task::{TaskState, store::AcceptOutcome},
};

use super::{operator::refused, settings::ServeSettings};

// Accept one of the authenticated operator's own review threads: the terminal control
// operation. It goes through the shared guarded acceptance, which checks the owner, the
// paused task and the review thread under the same read-and-guard shape the reply uses,
// and completes the review and the task in one write.
//
// A task that is absent and one that belongs to another operator answer the same way, so
// the route does not become a way to enumerate other operators' tasks.
pub(super) async fn execute(
    config: &Config,
    settings: &ServeSettings,
    owner: &str,
    accept: &Accept,
) -> Result<(Value, bool), Box<dyn Error>> {
    let state = TaskState::open(config, settings.store.as_ref()).await?;
    match state
        .accept_review_as(owner, &accept.task_id, &accept.thread_id)
        .await?
    {
        AcceptOutcome::Accepted => Ok((
            json!({"status": "task_accepted", "task_id": accept.task_id, "created": true}),
            true,
        )),
        // The review is already accepted; the retry writes nothing.
        AcceptOutcome::AlreadyAccepted => Ok((
            json!({"status": "task_accepted", "task_id": accept.task_id, "created": false}),
            true,
        )),
        AcceptOutcome::Foreign | AcceptOutcome::Missing => {
            Ok((json!({"status": "not_found"}), true))
        }
        // The task is the operator's but the thread is not acceptable: not this route's
        // to explain, and it names nothing of another operator's.
        AcceptOutcome::Refused(_) => Ok(refused("forbidden")),
        AcceptOutcome::Contended => Ok(refused("conflict")),
    }
}
