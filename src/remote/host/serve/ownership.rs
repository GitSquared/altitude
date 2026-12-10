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
        let Some(mut owner) = store.acquire_owner(owner_id).await? else {
            return Err(held_message(store).await?.into());
        };
        owner.retain_on_drop();
        Ok(Self { owner })
    }

    pub(crate) async fn release(self) -> Result<(), sqlx::Error> {
        self.owner.release_checked().await
    }

    pub(crate) async fn verify_drained(
        &self,
        store: &TaskState,
        parked: bool,
    ) -> Result<(), Box<dyn Error>> {
        if !parked || store.has_unsettled_work().await? {
            return Err("the remote still owes task work; store ownership retained".into());
        }
        Ok(())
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
