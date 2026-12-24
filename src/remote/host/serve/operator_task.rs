use std::error::Error;

use serde_json::{Value, json};

use crate::{config::Config, task::TaskState};

use super::settings::ServeSettings;

// The owner-scoped task read that succeeds v1 status: the same task facts plus the one
// open thread it is waiting on, so a client can name the thread to reply in or accept.
// It is its own request type and v2 proof, so the v1 `/operator/status` response is
// untouched.
//
// The task is read through the store's fast projection and the thread through the
// store's own thread projection, not a replay of the whole log, so an unrelated
// malformed event cannot break the read. Nothing is written.
pub(super) async fn execute(
    config: &Config,
    settings: &ServeSettings,
    owner: &str,
    task_id: &str,
) -> Result<(Value, bool), Box<dyn Error>> {
    let state = TaskState::open_read_only(config, settings.store.as_ref()).await?;
    let task = state.operator_status(task_id, owner).await?;
    Ok(match task {
        Some(task) => {
            let thread = state.leading_thread(task.task_id()).await?;
            (
                json!({"status":"task_status","task": task.with_thread(thread)}),
                true,
            )
        }
        None => (json!({"status":"not_found"}), true),
    })
}
