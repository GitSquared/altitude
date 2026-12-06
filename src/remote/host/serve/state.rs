use std::error::Error;

use crate::config::Config;
use crate::task::store::{ReplyContinuation, ReplyOutcome, TaskState};

use super::settings::ServeSettings;

// The state-only external caller: record an operator's reply in the configured store,
// keyed by the caller's durable id, without the interface. The id is the whole
// idempotency contract, so an Iroh request id or a hosted webhook's verified delivery id
// makes a retried delivery land once.
//
// The operator is named explicitly and must own the task; the reply is never recorded
// silently under this machine's identity. A store error propagates as a failure rather
// than being read as an absent or refused reply, so the caller cannot mistake an
// unreachable store for a delivered one.
pub(super) async fn reply(
    config: &Config,
    settings: &ServeSettings,
    task: &str,
    thread: &str,
    body: &str,
    reply_id: &str,
    operator: &str,
) -> Result<(), Box<dyn Error>> {
    let state = TaskState::open(config, settings.store.as_ref()).await?;
    match state.reply(operator, task, thread, reply_id, body).await? {
        ReplyOutcome::Recorded(receipt) => {
            let continuation = match receipt.continuation {
                Some(ReplyContinuation::Queued { .. }) => "queued",
                Some(ReplyContinuation::Steered) => "steered",
                None => "recorded",
            };
            println!("replied {} {continuation}", receipt.reply_id);
            Ok(())
        }
        ReplyOutcome::Refused(reason) => Err(reason.into()),
        ReplyOutcome::Contended => {
            Err("the task changed while the reply was recorded; retry with the same id".into())
        }
        ReplyOutcome::Missing => Err("no such task in this task store".into()),
    }
}
