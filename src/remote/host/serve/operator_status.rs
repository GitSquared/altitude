use std::error::Error;

use serde_json::{Value, json};

use crate::{config::Config, task::TaskState};

use super::settings::ServeSettings;

// The v1 owner-scoped status: one task the operator owns, read through the store's fast
// projection and returned in exactly the shape v1 shipped. It is deliberately not
// enriched with the waiting thread; the `task` action is that successor, under a new
// proof and a new request type, so this contract is not migrated by surprise.
//
// Read-only signed inputs and their responses must not be logged or shared-cached.
pub(super) async fn execute(
    config: &Config,
    settings: &ServeSettings,
    owner: &str,
    task_id: &str,
) -> Result<(Value, bool), Box<dyn Error>> {
    let state = TaskState::open_read_only(config, settings.store.as_ref()).await?;
    let task = state.operator_status(task_id, owner).await?;
    Ok(match task {
        Some(task) => (json!({"status":"task_status","task":task}), true),
        None => (json!({"status":"not_found"}), true),
    })
}
