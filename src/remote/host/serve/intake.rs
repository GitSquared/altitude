// The shared Linear intake: one signed delegation-create, verified and committed in
// one write. A hosted caller reaches it through `altitude serve once` with a signed
// request, and the same handler is what a resident HTTP route would mount, so the two
// paths cannot drift.
//
// The order matters. The sender is verified first, then the app, workspace and
// operator the request is authorized against, and only then is the delivery record
// looked up — within that operator's scope. So an authorized retry is answered from
// the record without reading the issue, while an unauthorized one is refused before
// any receipt is returned. A fresh admission still applies the resident's delegation
// eligibility rules (a session that takes no new work, an issue delegated elsewhere,
// a project that does not route the team) before it commits.
//
// Nothing here takes the store's execution owner or grows a worker; a later
// `serve once` tick claims the task and advances it.

use std::{error::Error, fs::File, io, io::Read, path::Path, sync::Arc};

use async_trait::async_trait;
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
        IssueCopy, IssueReference, TrackerKind, held_accounts,
        providers::linear::{
            automation::{
                AgentSessionEvent, LinearAutomation, WebhookError, parse_agent_session_event,
                verify_signature,
            },
            host::{
                FRESH_DELEGATION_MS, LedgerStore, RemoteTracker, RemoteTrackerConfig,
                credentials_path,
                ledger_store::{self, DurableLedger},
            },
            installation::{self, DurableInstallation},
            oauth::AppCredentials,
        },
    },
};

use super::{delegated_work::project_for_scope, settings::ServeSettings};

const SIGNATURE_HEADER: &str = "linear-signature";
const DELIVERY_HEADER: &str = "linear-delivery";
pub(super) const MAX_BODY_BYTES: usize = 1024 * 1024;
const TOO_LARGE: &str = "the delivery is larger than a Linear webhook";

pub(super) fn read_body(path: &Path) -> Result<Vec<u8>, String> {
    let file =
        File::open(path).map_err(|error| format!("could not read {}: {error}", path.display()))?;
    let mut body = Vec::new();
    file.take(MAX_BODY_BYTES as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|error| format!("could not read {}: {error}", path.display()))?;
    if body.len() > MAX_BODY_BYTES {
        return Err(TOO_LARGE.to_owned());
    }
    Ok(body)
}

#[async_trait]
pub(super) trait DelegationSource: Send + Sync {
    async fn session_is_eligible(&self, session_id: &str) -> Result<bool, String>;
    async fn delegated_to(&self, issue_id: &str) -> Result<Option<String>, String>;
    async fn read_issue(&self, reference: &IssueReference) -> Result<IssueCopy, String>;
}

#[async_trait]
impl DelegationSource for LinearAutomation {
    async fn session_is_eligible(&self, session_id: &str) -> Result<bool, String> {
        let session = self
            .session_state(session_id)
            .await
            .map_err(|error| error.to_string())?;
        // The resident's own rule: a session the operator dismissed or Linear stopped
        // takes nothing more, and a delegation older than the freshness window is not
        // started again by a delivery the tracker retried.
        Ok(session.can_receive
            && session.made_at_ms.is_some_and(|made| {
                chrono::Utc::now().timestamp_millis() - made <= FRESH_DELEGATION_MS
            }))
    }

    async fn delegated_to(&self, issue_id: &str) -> Result<Option<String>, String> {
        self.issue_delegation(issue_id)
            .await
            .map(|delegation| delegation.delegate_id)
            .map_err(|error| error.to_string())
    }

    async fn read_issue(&self, reference: &IssueReference) -> Result<IssueCopy, String> {
        self.read(reference)
            .await
            .map_err(|error| error.to_string())
    }
}

#[derive(Clone)]
pub(super) struct LinearIntake {
    config: Config,
    settings: ServeSettings,
    state: TaskState,
    // The durable installation, when `[store]` selects an external backend. Absent, the
    // intake reads the local file the running host refreshes.
    installation: Option<DurableInstallation>,
    // The coordinator's durable Linear ledger, when `[store]` selects an external
    // backend. Absent, the intake keeps no durable delivery/reporting cursor.
    ledger: Option<DurableLedger>,
}

struct Authorized {
    event: AgentSessionEvent,
    owner: String,
    author: String,
    app_user: String,
    request: String,
    delivery_id: String,
}

// Authentication and authorization finish before any provider call: a request that is
// not signed, foreign, or from a non-operator is refused without a token refresh.
enum Authorization {
    Proceed(Box<Authorized>),
    Done(IntakeOutcome),
}

#[derive(Debug)]
pub(super) enum IntakeOutcome {
    Committed { task_id: String },
    Replayed { task_id: String },
    Ignored { reason: &'static str },
}

pub(super) enum IntakeRefusal {
    Unauthorized(String),
    Forbidden(String),
    Rejected(String),
    Unavailable(String),
}

impl LinearIntake {
    pub(super) async fn open(
        config: &Config,
        settings: &ServeSettings,
    ) -> Result<Self, Box<dyn Error>> {
        let state = TaskState::open(config, settings.store.as_ref()).await?;
        let installation = match settings.external_store() {
            Some(store) => Some(
                DurableInstallation::open(store)
                    .await
                    .map_err(io::Error::other)?,
            ),
            None => None,
        };
        let ledger = match settings.external_store() {
            Some(store) => Some(
                DurableLedger::open(
                    store,
                    &ledger_store::ledger_id(config).map_err(io::Error::other)?,
                )
                .await
                .map_err(io::Error::other)?,
            ),
            None => None,
        };
        Ok(Self {
            config: config.clone(),
            settings: settings.clone(),
            state,
            installation,
            ledger,
        })
    }

    /// The reporting tracker a cold coordinator runs a bounded pass with: the same
    /// durable ledger and installation the intake admits through, so the cursor a
    /// pass advances is the one a later invocation reads back. None when `[store]`
    /// is not external, because a reporting pass needs the durable ledger and the
    /// resident file path already has a running tracker.
    ///
    /// `refresh` is false for the delivery route, which only records a signed event:
    /// it authorizes and classifies against the credentials as they stand, so an
    /// ignored or foreign delivery never causes a due refresh — and so a provider
    /// call — before it has been decided it is this coordinator's to record. The
    /// reporting pass sets it true, because its writes need a live token.
    pub(super) async fn coordinator_tracker(
        &self,
        refresh: bool,
    ) -> Result<Option<Arc<RemoteTracker>>, Box<dyn Error>> {
        let (Some(installation), Some(ledger)) = (&self.installation, &self.ledger) else {
            return Ok(None);
        };
        let tracker_settings = self
            .settings
            .tracker
            .as_ref()
            .ok_or("this machine has no Linear app configured")?;
        let credentials =
            installation::current_credentials(installation, &self.config, &self.settings)
                .await
                .map_err(io::Error::other)?;
        let credentials = if refresh {
            installation::refresh_credentials(
                installation,
                &self.settings,
                &credentials.workspace_id,
                &credentials.app_user_id,
            )
            .await
            .map_err(io::Error::other)?
        } else {
            credentials
        };
        let automation = Arc::new(
            LinearAutomation::new(
                credentials.access_token(),
                &credentials.workspace_id,
                &credentials.app_user_id,
            )
            .map_err(|error| error.to_string())?,
        );
        let webhook_secret = tracker_settings
            .webhook_secret()
            .map_err(io::Error::other)?;
        let tracker = RemoteTracker::open(RemoteTrackerConfig {
            automation,
            webhook_secret: webhook_secret.into_bytes(),
            oauth_client_id: tracker_settings.client_id.clone(),
            ledger: LedgerStore::Durable(Arc::new(ledger.clone())),
            attachments_dir: self.config.attachments_dir(),
            operators_dir: self.config.data_dir().join("operators"),
            host_label: whoami::hostname().unwrap_or_else(|_| "coordinator".to_owned()),
        })
        .await?;
        Ok(Some(tracker))
    }

    pub(super) async fn commit(
        &self,
        delivery_id: &str,
        signature: &str,
        body: &[u8],
    ) -> Result<IntakeOutcome, IntakeRefusal> {
        // The app and workspace a request is authorized against come from the current
        // credential, not the signed body, so a request for another app or workspace
        // cannot authorize itself.
        let credentials = match &self.installation {
            Some(durable) => {
                installation::current_credentials(durable, &self.config, &self.settings)
                    .await
                    .map_err(IntakeRefusal::Unavailable)?
            }
            None => AppCredentials::load(&credentials_path(&self.config))
                .map_err(IntakeRefusal::Unavailable)?,
        };
        let authorized = match self
            .authorize(
                &credentials.workspace_id,
                &credentials.app_user_id,
                delivery_id,
                signature,
                body,
            )
            .await?
        {
            Authorization::Done(outcome) => return Ok(outcome),
            Authorization::Proceed(authorized) => authorized,
        };
        // Only now, with the request authenticated and authorized, does a due token
        // refresh touch the provider: the eligibility reads below need the fresh token.
        // The refresh is bound to the identity just authorized, so a reinstall in
        // between cannot make it refresh or use another workspace or app.
        let workspace_id = credentials.workspace_id.clone();
        let app_user_id = credentials.app_user_id.clone();
        let credentials = match &self.installation {
            Some(durable) => installation::refresh_credentials(
                durable,
                &self.settings,
                &workspace_id,
                &app_user_id,
            )
            .await
            .map_err(IntakeRefusal::Unavailable)?,
            None => credentials,
        };
        let source = LinearAutomation::new(
            credentials.access_token(),
            &credentials.workspace_id,
            &credentials.app_user_id,
        )
        .map_err(|error| IntakeRefusal::Unavailable(error.to_string()))?;
        self.admit(&authorized, &source).await
    }

    #[cfg(test)]
    async fn commit_with<S: DelegationSource + ?Sized>(
        &self,
        workspace: &str,
        app_user: &str,
        source: &S,
        delivery_id: &str,
        signature: &str,
        body: &[u8],
    ) -> Result<IntakeOutcome, IntakeRefusal> {
        match self
            .authorize(workspace, app_user, delivery_id, signature, body)
            .await?
        {
            Authorization::Done(outcome) => Ok(outcome),
            Authorization::Proceed(authorized) => self.admit(&authorized, source).await,
        }
    }

    async fn authorize(
        &self,
        workspace: &str,
        app_user: &str,
        delivery_id: &str,
        signature: &str,
        body: &[u8],
    ) -> Result<Authorization, IntakeRefusal> {
        if body.len() > MAX_BODY_BYTES {
            return Err(IntakeRefusal::Rejected(TOO_LARGE.to_owned()));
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
                return Ok(Authorization::Done(IntakeOutcome::Ignored {
                    reason: "not an agent session event",
                }));
            }
            Err(error) => {
                return Err(IntakeRefusal::Rejected(format!(
                    "the Linear delegation could not be read: {error}"
                )));
            }
        };
        if event.action != "created" {
            return Ok(Authorization::Done(IntakeOutcome::Ignored {
                reason: "not a delegation-create",
            }));
        }
        if event.oauth_client_id != tracker.client_id {
            return Err(IntakeRefusal::Forbidden(
                "this delegation belongs to another OAuth application".to_owned(),
            ));
        }
        if let Err(error) = event.validate(workspace, app_user) {
            return Err(match error {
                WebhookError::ForeignWorkspace | WebhookError::ForeignApp => {
                    IntakeRefusal::Forbidden(format!(
                        "this delegation is not for this app or workspace: {error}"
                    ))
                }
                other => IntakeRefusal::Rejected(format!(
                    "this delegation is not for this machine: {other}"
                )),
            });
        }
        let Some(author) = event.delegation_author_id() else {
            return Err(IntakeRefusal::Rejected(
                "the delegation names nobody who asked for it".to_owned(),
            ));
        };
        let author = author.to_owned();
        let Some(owner) = operator_for_user(&self.config, &author) else {
            return Err(IntakeRefusal::Forbidden(
                "this delegation was not made by one of this machine's operators".to_owned(),
            ));
        };
        let request = delegation_request(&event);
        // The record is looked up within the operator's own scope, after the app,
        // workspace and operator have all been checked. A retry is answered here, so
        // it never reads the mutable issue description, and another operator's
        // delivery id is not answered with a receipt that is not theirs.
        if let Some(commit) = match self.state.intake_committed(&owner, delivery_id).await {
            Ok(Some(commit)) if commit.request == request => Some(commit),
            Ok(Some(_)) => {
                return Err(IntakeRefusal::Rejected(
                    "this delivery id already names a different Linear delegation".to_owned(),
                ));
            }
            Ok(None) => None,
            Err(error) => {
                return Err(IntakeRefusal::Unavailable(error.to_string()));
            }
        } {
            // The task is already durable, but the cursor seed is a second write: a
            // refusal or a crash between them left no cursor, so the replay path seeds
            // it too. An existing cursor is never rewritten, so this cannot reset
            // reporting that already advanced.
            self.ensure_cursor(&event, &owner, &author, &commit.task_id)
                .await?;
            return Ok(Authorization::Done(IntakeOutcome::Replayed {
                task_id: commit.task_id,
            }));
        }
        // A delegation the durable ledger already has in play is the same work even if
        // the tracker gave the retry a new delivery id: answering with the task that
        // exists is what stops a cold boot founding a second one. The match is bound to
        // the workspace and owner, and a cursor that has since finished still answers,
        // because a completed delegation is not work to start again. The store's own
        // delivery receipt above is authoritative for the delivery id itself.
        if let Some(ledger) = &self.ledger
            && let Some(task_id) = ledger
                .report_for_admission(&event.organization_id, &owner, &event.agent_session.id)
                .await
                .map_err(IntakeRefusal::Unavailable)?
        {
            return Ok(Authorization::Done(IntakeOutcome::Replayed { task_id }));
        }
        Ok(Authorization::Proceed(Box::new(Authorized {
            event,
            owner,
            author,
            app_user: app_user.to_owned(),
            request,
            delivery_id: delivery_id.to_owned(),
        })))
    }

    async fn admit<S: DelegationSource + ?Sized>(
        &self,
        authorized: &Authorized,
        source: &S,
    ) -> Result<IntakeOutcome, IntakeRefusal> {
        let Authorized {
            event,
            owner,
            author,
            app_user,
            request,
            delivery_id,
        } = authorized;
        let session_id = event.agent_session.id.as_str();
        if !source
            .session_is_eligible(session_id)
            .await
            .map_err(IntakeRefusal::Unavailable)?
        {
            return Err(IntakeRefusal::Forbidden(
                "the Linear session this delegation was made in takes no new work".to_owned(),
            ));
        }
        let Some(issue_id) = event.agent_session.issue_id.as_deref() else {
            return Err(IntakeRefusal::Rejected(
                "the delegation names no issue".to_owned(),
            ));
        };
        match source
            .delegated_to(issue_id)
            .await
            .map_err(IntakeRefusal::Unavailable)?
        {
            Some(delegate) if &delegate == app_user => {}
            // The resident's rule: an issue delegated to another app, or to nobody, is
            // not this machine's work, and a task founded here would be one no sweep
            // would keep watching.
            Some(_) => {
                return Err(IntakeRefusal::Forbidden(
                    "this issue is delegated to another app".to_owned(),
                ));
            }
            None => {
                return Err(IntakeRefusal::Forbidden(
                    "this issue is not delegated to this app".to_owned(),
                ));
            }
        }
        let reference = IssueReference {
            provider: TrackerKind::Linear,
            workspace_id: event.organization_id.clone(),
            id: issue_id.to_owned(),
            identifier: String::new(),
            url: String::new(),
        };
        let issue = source
            .read_issue(&reference)
            .await
            .map_err(IntakeRefusal::Unavailable)?;
        let scoped = self
            .config
            .for_operator(owner)
            .map_err(|error| IntakeRefusal::Unavailable(error.to_string()))?;
        // Read-only: an intake never creates or rewrites the operator's settings, and
        // several deliveries reading one operator's projects must not contend on the
        // settings lock.
        let operator_settings = scoped.settings_if_written().ok_or_else(|| {
            IntakeRefusal::Forbidden(format!("operator {owner} has no settings on this machine"))
        })?;
        let Some(scope) = issue.issue.scope.as_ref() else {
            return Err(IntakeRefusal::Forbidden(
                "the Linear issue names no team to route".to_owned(),
            ));
        };
        let Some(project) = project_for_scope(operator_settings.projects(), scope) else {
            return Err(IntakeRefusal::Forbidden(
                "no project routes this issue's team".to_owned(),
            ));
        };
        if !project
            .tracker
            .as_ref()
            .is_some_and(|route| route.accepts_delegated_work)
        {
            return Err(IntakeRefusal::Forbidden(
                "the project does not accept delegated work".to_owned(),
            ));
        }
        let agent = project
            .agent
            .or_else(|| operator_settings.agent())
            .ok_or_else(|| {
                IntakeRefusal::Forbidden(format!("no agent is chosen for project {}", project.name))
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
            delegation: Some(session_id.to_owned()),
        }];
        if !title.is_empty() {
            arrival.push(TaskHistoryEvent::TaskTitleSet { title });
        }
        let draft = TaskDraft {
            intent,
            project,
            operator_id: owner.to_owned(),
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
        // Record the reporting cursor only after the task is durable, and never
        // overwrite one that exists: a replay can neither lose reporting nor reset a
        // cursor that already advanced.
        self.ensure_cursor(event, owner, author, &receipt.task_id)
            .await?;
        Ok(outcome(receipt))
    }

    // The durable seed both the fresh admission and the replay path run. It is
    // idempotent and bound to the workspace, owner and session, so the second path
    // recovering a crash cannot create a second cursor or reset an existing one.
    async fn ensure_cursor(
        &self,
        event: &AgentSessionEvent,
        owner: &str,
        tracker_user_id: &str,
        task_id: &str,
    ) -> Result<(), IntakeRefusal> {
        let Some(ledger) = &self.ledger else {
            return Ok(());
        };
        let admission = ledger_store::CursorAdmission {
            workspace_id: &event.organization_id,
            owner,
            session: &event.agent_session.id,
            issue_id: event.agent_session.issue_id.as_deref().unwrap_or_default(),
            tracker_user_id,
            task_id,
        };
        ledger
            .ensure_cursor(&admission, installation::now_ms())
            .await
            .map_err(IntakeRefusal::Unavailable)
            .map(|_| ())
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
        IntakeRefusal::Forbidden(reason) => {
            (StatusCode::FORBIDDEN, format!("{reason}\n")).into_response()
        }
        IntakeRefusal::Rejected(reason) => {
            (StatusCode::BAD_REQUEST, format!("{reason}\n")).into_response()
        }
        IntakeRefusal::Unavailable(reason) => {
            (StatusCode::SERVICE_UNAVAILABLE, format!("{reason}\n")).into_response()
        }
    }
}

#[cfg(test)]
mod tests;
