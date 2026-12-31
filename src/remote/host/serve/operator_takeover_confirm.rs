use std::error::Error;

use serde_json::{Value, json};

use crate::{
    config::Config,
    remote::operator_proof::TakeoverConfirm,
    task::{TaskState, store::HandoffCommit},
};

use super::{operator::refused, settings::ServeSettings};

pub(super) async fn execute(
    config: &Config,
    settings: &ServeSettings,
    owner: &str,
    confirm: &TakeoverConfirm,
) -> Result<(Value, bool), Box<dyn Error>> {
    let state = TaskState::open(config, settings.store.as_ref()).await?;
    match state
        .commit_handoff(owner, &confirm.task_id, &confirm.transfer_id)
        .await?
    {
        HandoffCommit::Committed { created } => Ok((
            json!({
                "status": "takeover_committed",
                "task_id": confirm.task_id,
                "transfer_id": confirm.transfer_id,
                "created": created,
            }),
            true,
        )),
        HandoffCommit::Missing | HandoffCommit::Foreign => {
            Ok((json!({"status": "not_found"}), true))
        }
        HandoffCommit::Conflict | HandoffCommit::Contended => Ok(refused("conflict")),
    }
}
