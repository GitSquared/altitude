use std::error::Error;

use serde_json::{Value, json};

use crate::{
    config::Config,
    remote::operator_proof::Accept,
    task::{TaskState, store::AcceptOutcome},
};

use super::{operator::refused, settings::ServeSettings};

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
        AcceptOutcome::Refused => Ok(refused("forbidden")),
        AcceptOutcome::Contended => Ok(refused("conflict")),
    }
}
