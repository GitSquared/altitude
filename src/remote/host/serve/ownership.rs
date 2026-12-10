// The resident's hold on the task store. On a shared store exactly one coordinator may
// recover or drive work, so the resident takes the same store-wide owner `serve once`
// takes, before it builds a fleet, opens a link or recovers anything, and gives it back
// only after a drain that left nothing owed. SQLite is one machine's own database and
// the `Instance` file lock already makes that machine the only writer, so it answers a
// local no-op.

use std::error::Error;

use crate::task::store::StoreOwner;
use crate::task::{Task, TaskError, TaskRecorderError, TaskState};

pub(crate) struct ResidentOwnership {
    owner: StoreOwner,
}

impl ResidentOwnership {
    // Take the store-wide owner, or name the holder that has it. A second resident,
    // a one-shot, or a resident on a different data directory that reaches the same
    // store is refused here, before this process recovers or grows anything.
    pub(crate) async fn take(store: &TaskState, owner_id: &str) -> Result<Self, Box<dyn Error>> {
        let Some(owner) = store.acquire_owner(owner_id).await? else {
            return Err(held_message(store).await?.into());
        };
        Ok(Self { owner })
    }

    // A clean stop gives the owner back so the next invocation may take it.
    pub(crate) async fn release(self) {
        self.owner.release().await;
    }

    // A stop that could not settle what it owed leaves the row behind: the next
    // invocation has to be told the store is held and the operator has to establish the
    // holder is gone before it may recover.
    pub(crate) fn retain(self) {
        self.owner.retain();
    }
}

// Whether recovery left a shared store in a state a resident may open admission from.
// A local store keeps its existing policy. A shared one refuses when any recovery
// failed, or when the store still owes a start claim, a launch, a workspace or a
// source release: a worker that reconnected but still holds a durable workspace is not
// settled work.
pub(crate) async fn recovery_is_complete(
    store: &TaskState,
    recovered: &[Result<Task, TaskRecorderError>],
) -> Result<bool, TaskError> {
    if !matches!(store, TaskState::Postgres(_)) {
        return Ok(true);
    }
    if recovered.iter().any(Result::is_err) {
        return Ok(false);
    }
    Ok(!store.has_unsettled_work().await?)
}

async fn held_message(store: &TaskState) -> Result<String, TaskError> {
    Ok(match store.held_owner().await? {
        Some((holder, _)) => format!(
            "altitude invocation {holder} owns this task store; if it is gone, run \
             `altitude serve store reconcile --owner {holder} --yes` once you have \
             established that"
        ),
        None => "another altitude invocation owns this task store; retry later".to_owned(),
    })
}

#[cfg(test)]
mod tests;
