// The hosted front door for a signed Linear delegation: one request verifies the
// sender, the app, the workspace and the operator, then commits the task, its issue
// and session binding and its delivery record in one write, and answers. It never
// takes the store's execution owner and never grows a worker; a later `serve once`
// tick claims the task and advances it. A retry answers from the delivery record
// alone, so an edited issue description or a replaced receiver is not read again.

use std::{error::Error, sync::Arc};

use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::json;

use crate::{
    config::Config,
    task::{Delivery, TaskDraft, TaskError, TaskHistoryEvent, TaskState, store::IntakeReceipt},
    tracker::{
        IssueReference, TrackerKind, held_accounts,
        providers::linear::{
            automation::{
                AgentSessionEvent, LinearAutomation, WebhookError, parse_agent_session_event,
                verify_signature,
            },
            host::credentials_path,
            oauth::AppCredentials,
        },
    },
};

use super::{delegated_work::project_for_scope, settings::ServeSettings};

const SIGNATURE_HEADER: &str = "linear-signature";
const DELIVERY_HEADER: &str = "linear-delivery";
const MAX_BODY_BYTES: usize = 1024 * 1024;

#[derive(Clone)]
pub(super) struct LinearIntake {
    config: Config,
    settings: ServeSettings,
    state: TaskState,
}

// What a verified delivery did. `Committed` founded a task; `Replayed` found the one a
// previous delivery committed; `Ignored` is a signed event that is not this machine's
// work, acknowledged so the tracker stops retrying it.
pub(super) enum IntakeOutcome {
    Committed { task_id: String },
    Replayed { task_id: String },
    Ignored { reason: &'static str },
}

// Why a delivery was not committed. The status a hosted caller answers with follows
// from the kind: a missing or wrong signature, a malformed or conflicting delivery,
// and a store or tracker that cannot be reached are three different problems.
pub(super) enum IntakeRefusal {
    Unauthorized(String),
    Rejected(String),
    Unavailable(String),
}

impl LinearIntake {
    pub(super) async fn open(
        config: &Config,
        settings: &ServeSettings,
    ) -> Result<Self, Box<dyn Error>> {
        let state = TaskState::open(config, settings.store.as_ref()).await?;
        Ok(Self {
            config: config.clone(),
            settings: settings.clone(),
            state,
        })
    }

    pub(super) async fn commit(
        &self,
        delivery_id: &str,
        signature: &str,
        body: &[u8],
    ) -> Result<IntakeOutcome, IntakeRefusal> {
        if body.len() > MAX_BODY_BYTES {
            return Err(IntakeRefusal::Rejected(
                "the delivery is larger than a Linear webhook".to_owned(),
            ));
        }
        let tracker = self.settings.tracker.as_ref().ok_or_else(|| {
            IntakeRefusal::Unavailable("this machine has no Linear app configured".to_owned())
        })?;
        let secret = tracker
            .webhook_secret()
            .map_err(IntakeRefusal::Unavailable)?;
        if !verify_signature(secret.as_bytes(), Some(signature), body) {
            return Err(IntakeRefusal::Unauthorized(
                "the signature does not match this machine's Linear webhook secret".to_owned(),
            ));
        }
        let event = match parse_agent_session_event(body) {
            Ok(event) => event,
            Err(WebhookError::UnsupportedEvent(_)) => {
                return Ok(IntakeOutcome::Ignored {
                    reason: "not an agent session event",
                });
            }
            Err(error) => {
                return Err(IntakeRefusal::Rejected(format!(
                    "the Linear delegation could not be read: {error}"
                )));
            }
        };
        if event.action != "created" {
            return Ok(IntakeOutcome::Ignored {
                reason: "not a delegation-create",
            });
        }
        // The request fingerprint is built from the signed event's identity, never from
        // the issue's mutable text. A replay is answered from it before the issue is
        // read, so a retry after an edit keeps the receipt it already has.
        let request = delegation_request(&event);
        match self.state.intake_committed(delivery_id).await {
            Ok(Some(commit)) if commit.request == request => {
                return Ok(IntakeOutcome::Replayed {
                    task_id: commit.task_id,
                });
            }
            Ok(Some(_)) => {
                return Err(IntakeRefusal::Rejected(
                    "this delivery id already names a different Linear delegation".to_owned(),
                ));
            }
            Ok(None) => {}
            Err(error) => {
                return Err(IntakeRefusal::Unavailable(error.to_string()));
            }
        }
        self.create(delivery_id, &event, &request).await
    }

    async fn create(
        &self,
        delivery_id: &str,
        event: &AgentSessionEvent,
        request: &str,
    ) -> Result<IntakeOutcome, IntakeRefusal> {
        let tracker = self
            .settings
            .tracker
            .as_ref()
            .expect("a delivery was verified against a configured tracker");
        if event.oauth_client_id != tracker.client_id {
            return Err(IntakeRefusal::Rejected(
                "this delegation belongs to another OAuth application".to_owned(),
            ));
        }
        let credentials = AppCredentials::load(&credentials_path(&self.config))
            .map_err(IntakeRefusal::Unavailable)?;
        if let Err(error) = event.validate(&credentials.workspace_id, &credentials.app_user_id) {
            return Err(IntakeRefusal::Rejected(format!(
                "this delegation is not for this machine: {error}"
            )));
        }
        let Some(author) = event.delegation_author_id() else {
            return Ok(IntakeOutcome::Ignored {
                reason: "a delegation with nobody to answer",
            });
        };
        let Some(owner) = operator_for_user(&self.config, author) else {
            return Ok(IntakeOutcome::Ignored {
                reason: "not one of this machine's operators",
            });
        };
        let Some(issue_id) = event.agent_session.issue_id.as_deref() else {
            return Ok(IntakeOutcome::Ignored {
                reason: "a delegation with no issue",
            });
        };
        let scoped = self
            .config
            .for_operator(&owner)
            .map_err(|error| IntakeRefusal::Unavailable(error.to_string()))?;
        // Read-only: an intake never creates or rewrites the operator's settings, and
        // several deliveries reading one operator's projects must not contend on the
        // settings lock.
        let operator_settings = scoped.settings_if_written().ok_or_else(|| {
            IntakeRefusal::Rejected(format!("operator {owner} has no settings on this machine"))
        })?;
        let reference = IssueReference {
            provider: TrackerKind::Linear,
            workspace_id: event.organization_id.clone(),
            id: issue_id.to_owned(),
            identifier: String::new(),
            url: String::new(),
        };
        let automation = LinearAutomation::new(
            credentials.access_token(),
            &credentials.workspace_id,
            &credentials.app_user_id,
        )
        .map_err(|error| IntakeRefusal::Unavailable(error.to_string()))?;
        let issue = automation
            .read(&reference)
            .await
            .map_err(|error| IntakeRefusal::Unavailable(error.to_string()))?;
        let Some(scope) = issue.issue.scope.as_ref() else {
            return Err(IntakeRefusal::Rejected(
                "the Linear issue names no team".to_owned(),
            ));
        };
        let Some(project) = project_for_scope(operator_settings.projects(), scope) else {
            return Ok(IntakeOutcome::Ignored {
                reason: "no project routes this issue's team",
            });
        };
        if !project
            .tracker
            .as_ref()
            .is_some_and(|route| route.accepts_delegated_work)
        {
            return Ok(IntakeOutcome::Ignored {
                reason: "the project does not accept delegated work",
            });
        }
        let agent = project
            .agent
            .or_else(|| operator_settings.agent())
            .ok_or_else(|| {
                IntakeRefusal::Rejected(format!("no agent is chosen for project {}", project.name))
            })?;
        let label = event
            .agent_session
            .creator
            .as_ref()
            .map(|creator| creator.name.clone())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| author.to_owned());
        let identity = self
            .config
            .identity()
            .map_err(|error| IntakeRefusal::Unavailable(error.to_string()))?;
        let intent = issue.intent(Some(&label));
        let title = issue.issue.title.trim().to_owned();
        let mut arrival = vec![TaskHistoryEvent::TrackerIssueBound {
            issue,
            delegation: Some(event.agent_session.id.clone()),
        }];
        if !title.is_empty() {
            arrival.push(TaskHistoryEvent::TaskTitleSet { title });
        }
        let draft = TaskDraft {
            intent,
            project,
            operator_id: owner,
            operator_label: label,
            host: identity.label,
            agent_kind: Some(agent),
            agent_conversation_id: Some(crate::agent_engines().engine(agent).new_conversation_id()),
        };
        let receipt = self
            .state
            .admit_bound(
                draft,
                &Delivery {
                    id: delivery_id.to_owned(),
                },
                request,
                &arrival,
            )
            .await
            .map_err(intake_refusal)?;
        Ok(outcome(receipt))
    }
}

pub(super) async fn webhook(
    State(intake): State<Arc<LinearIntake>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let signature = headers
        .get(SIGNATURE_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let Some(delivery_id) = headers
        .get(DELIVERY_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return refusal_response(IntakeRefusal::Rejected(
            "the delivery carries no delivery id".to_owned(),
        ));
    };
    match intake.commit(delivery_id, signature, &body).await {
        Ok(outcome) => answer(outcome),
        Err(refusal) => refusal_response(refusal),
    }
}

fn delegation_request(event: &AgentSessionEvent) -> String {
    json!({
        "action": event.action,
        "workspace": event.organization_id,
        "issue": event.agent_session.issue_id,
        "session": event.agent_session.id,
    })
    .to_string()
}

fn operator_for_user(config: &Config, tracker_user_id: &str) -> Option<String> {
    held_accounts(&config.data_dir().join("operators"))
        .into_iter()
        .filter(|held| held.account.user_id == tracker_user_id)
        .max_by(|left, right| {
            left.arrived
                .cmp(&right.arrived)
                .then_with(|| right.owner.cmp(&left.owner))
        })
        .map(|held| held.owner)
}

fn outcome(receipt: IntakeReceipt) -> IntakeOutcome {
    if receipt.created {
        IntakeOutcome::Committed {
            task_id: receipt.task_id,
        }
    } else {
        IntakeOutcome::Replayed {
            task_id: receipt.task_id,
        }
    }
}

fn intake_refusal(error: TaskError) -> IntakeRefusal {
    match error {
        TaskError::OperationRejected(reason) => IntakeRefusal::Rejected(reason.to_owned()),
        other => IntakeRefusal::Unavailable(other.to_string()),
    }
}

fn answer(outcome: IntakeOutcome) -> Response {
    match outcome {
        IntakeOutcome::Committed { task_id } => {
            (StatusCode::OK, format!("committed {task_id}\n")).into_response()
        }
        IntakeOutcome::Replayed { task_id } => {
            (StatusCode::OK, format!("replayed {task_id}\n")).into_response()
        }
        IntakeOutcome::Ignored { reason } => {
            (StatusCode::OK, format!("ignored {reason}\n")).into_response()
        }
    }
}

fn refusal_response(refusal: IntakeRefusal) -> Response {
    match refusal {
        IntakeRefusal::Unauthorized(reason) => {
            (StatusCode::UNAUTHORIZED, format!("{reason}\n")).into_response()
        }
        IntakeRefusal::Rejected(reason) => {
            (StatusCode::BAD_REQUEST, format!("{reason}\n")).into_response()
        }
        IntakeRefusal::Unavailable(reason) => {
            (StatusCode::SERVICE_UNAVAILABLE, format!("{reason}\n")).into_response()
        }
    }
}
