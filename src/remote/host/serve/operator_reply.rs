use std::error::Error;

use serde_json::{Value, json};

use crate::{config::Config, remote::operator_proof::Reply};

use super::{
    operator::refused,
    settings::ServeSettings,
    state::{self, ReplyRefusal},
};

// Record the authenticated operator's words in one of their own task's threads, through
// the same store reply the hosted `serve reply` caller uses. Ownership is checked by the
// store against the operator the proof named, and the reply id is the durable identity:
// a retry under the same id and body lands once, while the same id with different words
// is refused before anything is written.
pub(super) async fn execute(
    config: &Config,
    settings: &ServeSettings,
    owner: &str,
    reply: &Reply,
) -> Result<(Value, bool), Box<dyn Error>> {
    match state::record_reply(
        config,
        settings,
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
        // A task that is another operator's, a thread that is not on it or a reply id
        // that already names different words are all refused the same way: the route
        // tells an unauthorized caller nothing about another operator's tasks.
        Err(ReplyRefusal::Forbidden(_)) => Ok(refused("forbidden")),
        Err(ReplyRefusal::Missing(_)) => Ok((json!({"status": "not_found"}), true)),
        // The append position moved under every attempt; the id is still the caller's,
        // so a retry under the same id is safe.
        Err(ReplyRefusal::Conflict(_)) => Ok(refused("conflict")),
        Err(ReplyRefusal::Unavailable(_)) => Ok((json!({"status": "unavailable"}), false)),
    }
}
