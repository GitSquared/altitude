use std::error::Error;

use serde_json::{Value, json};

use crate::{config::Config, remote::operator_proof::Reply, task::TaskState};

use super::{
    operator::refused,
    settings::ServeSettings,
    state::{self, ReplyRefusal},
};

pub(super) async fn execute(
    config: &Config,
    settings: &ServeSettings,
    owner: &str,
    reply: &Reply,
) -> Result<(Value, bool), Box<dyn Error>> {
    let state = TaskState::open(config, settings.store.as_ref()).await?;
    if state
        .operator_status(&reply.task_id, owner)
        .await?
        .is_none()
    {
        return Ok((json!({"status": "not_found"}), true));
    }
    match state::record_reply(
        &state,
        owner,
        &reply.task_id,
        &reply.thread_id,
        &reply.body,
        &reply.reply_id,
    )
    .await
    {
        Ok(replied) => Ok((
            json!({
                "status": "task_replied",
                "reply_id": replied.reply_id,
                "continuation": replied.continuation,
            }),
            true,
        )),
        // The task is the operator's, so this is a thread that is not on it or a reply id
        // that already names different words: not this route's to explain.
        Err(ReplyRefusal::Forbidden(_)) => Ok(refused("forbidden")),
        // The task went away between the read and the write; the same answer as absent.
        Err(ReplyRefusal::Missing(_)) => Ok((json!({"status": "not_found"}), true)),
        // The append position moved under every attempt; the id is still the caller's,
        // so a retry under the same id is safe.
        Err(ReplyRefusal::Conflict(_)) => Ok(refused("conflict")),
        Err(ReplyRefusal::Unavailable(_)) => Ok((json!({"status": "unavailable"}), false)),
    }
}
