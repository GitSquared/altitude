use std::error::Error;

use crate::config::Config;
use crate::task::store::{ReplyContinuation, ReplyOutcome, TaskState, init_store};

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

// The read-only external caller: one task, or the whole store, read from the selected
// store and printed as JSON. It writes nothing, so an operator can inspect an external
// store without the interface and without the store changing under them. A store that
// cannot be reached is an error, not an empty answer.
pub(super) async fn read(
    config: &Config,
    settings: &ServeSettings,
    task: Option<&str>,
    due_only: bool,
) -> Result<(), Box<dyn Error>> {
    let state = TaskState::open(config, settings.store.as_ref()).await?;
    match task {
        Some(task_id) => {
            let read = state
                .read_task(task_id)
                .await?
                .ok_or_else(|| format!("no such task in this task store: {task_id}"))?;
            println!("{}", serde_json::to_string(&read)?);
        }
        None => {
            let mut reads = state.read_tasks().await?;
            reads.retain(|read| read.kept);
            if due_only {
                reads.retain(|read| read.is_due());
            }
            println!("{}", serde_json::to_string(&reads)?);
        }
    }
    Ok(())
}

// The schema an external store needs before it can answer a read or a reply. It is
// idempotent, and only Postgres needs it: SQLite is this machine's own database and
// migrates itself.
pub(super) async fn prepare_store(settings: &ServeSettings) -> Result<(), Box<dyn Error>> {
    let Some(store) = settings.store.as_ref() else {
        return Err(
            "this remote has no [store]; `serve store init` prepares only the external store \
             [store] selects"
                .into(),
        );
    };
    init_store(store).await
}

// Clear the invocation owner a crashed one-shot left behind, after the operator has
// established the holder named by `store_busy` is gone. A fail-closed owner has no
// expiry, so this is the only way the row goes away. The owner is part of the command:
// a stale retry or a second operator clears only the exact owner they verified, never a
// newer one that has taken the store since.
pub(super) async fn reconcile(
    config: &Config,
    settings: &ServeSettings,
    yes: bool,
    owner: &str,
) -> Result<(), Box<dyn Error>> {
    if !yes {
        return Err("pass --yes once you have established the named holder is gone".into());
    }
    let state = TaskState::open(config, settings.store.as_ref()).await?;
    match state.reconcile_owner(owner).await? {
        Some(cleared) => println!("reconciled: released invocation {cleared}"),
        None => {
            println!("reconciled: invocation {owner} no longer owns the store; nothing was cleared")
        }
    }
    Ok(())
}
