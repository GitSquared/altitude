use std::error::Error;

use serde_json::{Value, json};

use crate::{config::Config, remote::operator_proof::Submit};

use super::{
    operator::refused,
    settings::ServeSettings,
    state::{self, SubmitRefusal, SubmitRequest},
};

pub(super) async fn execute(
    config: &Config,
    settings: &ServeSettings,
    owner: &str,
    submit: &Submit,
) -> Result<(Value, bool), Box<dyn Error>> {
    match state::submit_task(
        config,
        settings,
        SubmitRequest {
            operator: owner,
            operator_label: None,
            project: &submit.project,
            agent: submit.agent.as_deref(),
            intent: &submit.intent,
            delivery_id: &submit.delivery_id,
        },
    )
    .await
    {
        Ok(submitted) => Ok((
            json!({
                "status": "task_submitted",
                "task_id": submitted.task_id,
                "created": submitted.created,
            }),
            true,
        )),
        // A foreign or unknown project is refused without saying which, so the route
        // does not become a way to enumerate another operator's projects.
        Err(SubmitRefusal::Forbidden(_)) => Ok(refused("forbidden")),
        Err(SubmitRefusal::Rejected(_)) => Ok(refused("invalid_delivery")),
        Err(SubmitRefusal::Unavailable(_)) => Ok((json!({"status": "unavailable"}), false)),
    }
}
