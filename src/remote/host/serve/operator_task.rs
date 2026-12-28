use std::error::Error;

use serde_json::{Value, json};

use crate::{config::Config, task::TaskState};

use super::settings::ServeSettings;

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
