use std::error::Error;

use serde_json::{Value, json};

use crate::{config::Config, remote::TaskSummary, task::TaskState};

use super::settings::ServeSettings;

pub(super) async fn execute(
    config: &Config,
    settings: &ServeSettings,
    owner: &str,
) -> Result<(Value, bool), Box<dyn Error>> {
    let state = TaskState::open_read_only(config, settings.store.as_ref()).await?;
    let tasks = state
        .list()
        .await?
        .iter()
        .filter(|task| task.operator_id() == Some(owner))
        .map(TaskSummary::of)
        .collect::<Vec<_>>();
    Ok((json!({"status":"task_list","tasks":tasks}), true))
}
