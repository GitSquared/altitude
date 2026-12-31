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
    if state.operator_status(task_id, owner).await?.is_none() {
        return Ok((json!({"status":"not_found"}), true));
    }
    let threads = state.threads(task_id).await?;
    Ok((
        json!({"status":"thread_list","task_id":task_id,"threads":threads}),
        true,
    ))
}
