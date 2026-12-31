use std::{
    env,
    error::Error,
    ffi::OsString,
    fmt, io,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use reqwest::{
    Client, StatusCode, Url,
    header::{AUTHORIZATION, CACHE_CONTROL, HeaderMap, HeaderName, HeaderValue},
    redirect::Policy,
};
use serde::{Deserialize, Serialize};

use crate::{
    cli::RemoteCommand,
    config::{Config, HttpsRemote},
    instance::Instance,
    isolation::{IsolationBackend, IsolationEngine, MicrosandboxIsolation, TestbedIsolation},
    remote::operator_proof::{
        Accept, ActionProof, Payload, Reply as ReplyPayload, StatusProof, Submit, Takeover,
        TakeoverCheckpoint, TakeoverConfirm, Task,
    },
    task::{OperatorStatus, TaskExecutionMode, TaskRecorder, TaskRunner, TaskState, Thread},
};

use super::{HandoverRecord, HttpsTakeover, InstallationKey, TaskSummary, bring_https_home};

const MAX_RESPONSE: usize = 4096;
const MAX_READ_RESPONSE: usize = 1024 * 1024;
const MAX_TAKEOVER_RESPONSE: usize = 2 * 1024 * 1024;

#[derive(Debug)]
pub(crate) enum OperatorError {
    Message(String),
    Retryable(String),
}

impl OperatorError {
    pub(crate) fn is_retryable(&self) -> bool {
        matches!(self, Self::Retryable(_))
    }
}

impl fmt::Display for OperatorError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Message(message) | Self::Retryable(message) => formatter.write_str(message),
        }
    }
}

impl Error for OperatorError {}

type OperatorResult<T> = Result<T, OperatorError>;

fn message(what: impl Into<String>) -> OperatorError {
    OperatorError::Message(what.into())
}

fn retryable(what: impl Into<String>) -> OperatorError {
    OperatorError::Retryable(what.into())
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum Reply {
    TaskStatus {
        version: u32,
        task: OperatorStatus,
    },
    TaskList {
        version: u32,
        tasks: Vec<TaskSummary>,
    },
    ThreadList {
        version: u32,
        task_id: String,
        threads: Vec<Thread>,
    },
    TaskSubmitted {
        version: u32,
        task_id: String,
        created: bool,
    },
    TaskReplied {
        version: u32,
        reply_id: String,
        continuation: Continuation,
    },
    TaskAccepted {
        version: u32,
        task_id: String,
        created: bool,
    },
    TaskTakeover {
        version: u32,
        task_id: String,
        transfer_id: String,
        created: bool,
        execution_mode: TaskExecutionMode,
        handover: Box<HandoverRecord>,
        checkpoint: Box<TakeoverCheckpoint>,
    },
    TakeoverCommitted {
        version: u32,
        task_id: String,
        transfer_id: String,
        created: bool,
    },
    NotFound {
        version: u32,
    },
    InputRefused {
        version: u32,
        reason: Refusal,
    },
    Unavailable {
        version: u32,
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Refusal {
    InvalidProof,
    Forbidden,
    InvalidDelivery,
    Conflict,
    NotPaused,
    NoPortableCheckpoint,
    TooLarge,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Continuation {
    Queued,
    Steered,
    Recorded,
}

impl Continuation {
    fn label(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Steered => "steered",
            Self::Recorded => "recorded",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SubmitReceipt {
    pub task_id: String,
    pub created: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct ReplyReceipt {
    pub reply_id: String,
    pub continuation: &'static str,
}

#[derive(Clone, Debug)]
pub(crate) struct AcceptReceipt {
    pub task_id: String,
    pub created: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct TakeoverReceipt {
    pub created: bool,
    pub execution_mode: TaskExecutionMode,
    pub handover: Box<HandoverRecord>,
    pub checkpoint: Box<TakeoverCheckpoint>,
}

#[derive(Clone, Debug)]
pub(crate) enum TakeoverOutcome {
    Staged(Box<TakeoverReceipt>),
    Committed,
}

#[derive(Clone, Debug)]
pub(crate) struct TakeoverCommitReceipt {
    pub transfer_id: String,
}

#[derive(Clone)]
pub(crate) struct OperatorClient {
    origin: String,
    coordinator: iroh::EndpointId,
    key: InstallationKey,
    http: Client,
}

impl OperatorClient {
    pub(crate) fn new(
        origin: &str,
        coordinator: iroh::EndpointId,
        key: InstallationKey,
    ) -> OperatorResult<Self> {
        endpoint(origin, "/")?;
        Ok(Self {
            origin: origin.to_owned(),
            coordinator,
            key,
            http: client()?,
        })
    }

    pub(crate) fn load(config: &Config, remote: &HttpsRemote) -> OperatorResult<Self> {
        let key = InstallationKey::load_existing(&config.data_dir().join("identity.key"))
            .map_err(|_| message("could not read the existing altitude installation identity"))?;
        Self::new(remote.origin(), remote.coordinator(), key)
    }

    fn url(&self, route: &str) -> OperatorResult<Url> {
        endpoint(&self.origin, route)
    }

    async fn action(
        &self,
        route: &str,
        payload: Payload,
        bound: usize,
    ) -> OperatorResult<(StatusCode, Vec<u8>)> {
        let proof = ActionProof::sign(self.key.secret_key(), self.coordinator, payload, now()?)
            .ok_or_else(|| message("invalid operator request"))?;
        post(&self.http, self.url(route)?, &proof, bound).await
    }

    pub(crate) async fn list(&self) -> OperatorResult<Vec<TaskSummary>> {
        let (status, body) = self
            .action("/operator/list", Payload::List, MAX_READ_RESPONSE)
            .await?;
        decode_list(status, &body)
    }

    pub(crate) async fn threads(&self, task_id: &str) -> OperatorResult<Vec<Thread>> {
        let (status, body) = self
            .action(
                "/operator/threads",
                Payload::Threads(Task {
                    task_id: task_id.to_owned(),
                }),
                MAX_READ_RESPONSE,
            )
            .await?;
        decode_threads(status, &body, task_id)
    }

    pub(crate) async fn submit(
        &self,
        project: &str,
        intent: &str,
        agent: Option<String>,
        delivery_id: &str,
    ) -> OperatorResult<SubmitReceipt> {
        let (status, body) = self
            .action(
                "/operator/submit",
                Payload::Submit(Submit {
                    project: project.to_owned(),
                    intent: intent.to_owned(),
                    agent,
                    delivery_id: delivery_id.to_owned(),
                }),
                MAX_RESPONSE,
            )
            .await?;
        match decode_submit(status, &body)? {
            Reply::TaskSubmitted {
                task_id, created, ..
            } => Ok(SubmitReceipt { task_id, created }),
            _ => Err(bad_reply("task-submit")),
        }
    }

    pub(crate) async fn reply(
        &self,
        task_id: &str,
        thread_id: &str,
        reply_id: &str,
        body: &str,
    ) -> OperatorResult<ReplyReceipt> {
        let (status, body) = self
            .action(
                "/operator/reply",
                Payload::Reply(ReplyPayload {
                    task_id: task_id.to_owned(),
                    thread_id: thread_id.to_owned(),
                    reply_id: reply_id.to_owned(),
                    body: body.to_owned(),
                }),
                MAX_RESPONSE,
            )
            .await?;
        match decode_reply(status, &body, reply_id)? {
            Reply::TaskReplied {
                reply_id,
                continuation,
                ..
            } => Ok(ReplyReceipt {
                reply_id,
                continuation: continuation.label(),
            }),
            _ => Err(bad_reply("task-reply")),
        }
    }

    pub(crate) async fn accept(
        &self,
        task_id: &str,
        thread_id: &str,
    ) -> OperatorResult<AcceptReceipt> {
        let (status, body) = self
            .action(
                "/operator/accept",
                Payload::Accept(Accept {
                    task_id: task_id.to_owned(),
                    thread_id: thread_id.to_owned(),
                }),
                MAX_RESPONSE,
            )
            .await?;
        match decode_accept(status, &body, task_id)? {
            Reply::TaskAccepted {
                task_id, created, ..
            } => Ok(AcceptReceipt { task_id, created }),
            _ => Err(bad_reply("task-accept")),
        }
    }

    pub(crate) async fn takeover(
        &self,
        task_id: &str,
        transfer_id: &str,
    ) -> OperatorResult<TakeoverOutcome> {
        let (status, body) = self
            .action(
                "/operator/takeover",
                Payload::Takeover(Takeover {
                    task_id: task_id.to_owned(),
                    transfer_id: transfer_id.to_owned(),
                }),
                MAX_TAKEOVER_RESPONSE,
            )
            .await?;
        let reply = decode_takeover(status, &body, task_id, transfer_id)?;
        match reply {
            Reply::TaskTakeover {
                created,
                execution_mode,
                handover,
                checkpoint,
                ..
            } => Ok(TakeoverOutcome::Staged(Box::new(TakeoverReceipt {
                created,
                execution_mode,
                handover,
                checkpoint,
            }))),
            Reply::TakeoverCommitted { .. } => Ok(TakeoverOutcome::Committed),
            _ => Err(bad_reply("task-takeover")),
        }
    }

    pub(crate) async fn confirm_takeover(
        &self,
        task_id: &str,
        transfer_id: &str,
    ) -> OperatorResult<TakeoverCommitReceipt> {
        let (status, body) = self
            .action(
                "/operator/takeover_confirm",
                Payload::TakeoverConfirm(TakeoverConfirm {
                    task_id: task_id.to_owned(),
                    transfer_id: transfer_id.to_owned(),
                }),
                MAX_RESPONSE,
            )
            .await?;
        let reply = decode_takeover_confirm(status, &body, task_id, transfer_id)?;
        match reply {
            Reply::TakeoverCommitted { transfer_id, .. } => {
                Ok(TakeoverCommitReceipt { transfer_id })
            }
            _ => Err(bad_reply("takeover-commit")),
        }
    }

    pub(crate) fn coordinator_id(&self) -> String {
        self.coordinator.to_string()
    }

    pub(crate) fn operator_id(&self) -> String {
        self.key.id().to_string()
    }
}

fn endpoint(origin: &str, route: &str) -> OperatorResult<Url> {
    let bad_origin = || {
        message("endpoint must be an HTTPS origin without a path, credentials, query, or fragment")
    };
    let mut url = Url::parse(origin).map_err(|_| bad_origin())?;
    if url.scheme() != "https"
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(bad_origin());
    }
    url.set_path(route);
    Ok(url)
}

fn bad_reply(what: &str) -> OperatorError {
    message(format!("coordinator returned an invalid {what} response"))
}

fn refusal(reply: &Reply) -> Option<&Refusal> {
    match reply {
        Reply::InputRefused { reason, .. } => Some(reason),
        _ => None,
    }
}

fn decode_status(status: StatusCode, body: &[u8], task_id: &str) -> OperatorResult<Reply> {
    let reply: Reply = serde_json::from_slice(body).map_err(|_| bad_reply("task-status"))?;
    match (status, &reply) {
        (StatusCode::OK, Reply::TaskStatus { version: 1, task }) if task.task_id() == task_id => {
            Ok(reply)
        }
        (StatusCode::NOT_FOUND, Reply::NotFound { version: 1 }) => Ok(reply),
        (StatusCode::FORBIDDEN, _) if refusal(&reply).is_some() => {
            Err(message("coordinator refused the task-status proof"))
        }
        (StatusCode::SERVICE_UNAVAILABLE, Reply::Unavailable { version: 1 }) => {
            Err(retryable("coordinator task status is unavailable"))
        }
        _ => Err(bad_reply("task-status")),
    }
}

fn decode_list(status: StatusCode, body: &[u8]) -> OperatorResult<Vec<TaskSummary>> {
    let reply: Reply = serde_json::from_slice(body).map_err(|_| bad_reply("task-list"))?;
    match (status, reply) {
        (StatusCode::OK, Reply::TaskList { version: 1, tasks }) => Ok(tasks),
        (StatusCode::FORBIDDEN, reply) if refusal(&reply).is_some() => {
            Err(message("coordinator refused the task-list proof"))
        }
        (StatusCode::SERVICE_UNAVAILABLE, Reply::Unavailable { version: 1 }) => {
            Err(retryable("coordinator task list is unavailable"))
        }
        _ => Err(bad_reply("task-list")),
    }
}

fn decode_threads(
    status: StatusCode,
    body: &[u8],
    sent_task_id: &str,
) -> OperatorResult<Vec<Thread>> {
    let reply: Reply = serde_json::from_slice(body).map_err(|_| bad_reply("thread-list"))?;
    match (status, reply) {
        (
            StatusCode::OK,
            Reply::ThreadList {
                version: 1,
                task_id,
                threads,
            },
        ) if task_id == sent_task_id => Ok(threads),
        (StatusCode::NOT_FOUND, Reply::NotFound { version: 1 }) => {
            Err(message("coordinator has no such task for this operator"))
        }
        (StatusCode::FORBIDDEN, reply) if refusal(&reply).is_some() => {
            Err(message("coordinator refused the thread-list proof"))
        }
        (StatusCode::SERVICE_UNAVAILABLE, Reply::Unavailable { version: 1 }) => {
            Err(retryable("coordinator thread list is unavailable"))
        }
        _ => Err(bad_reply("thread-list")),
    }
}

fn decode_submit(status: StatusCode, body: &[u8]) -> OperatorResult<Reply> {
    let reply: Reply = serde_json::from_slice(body).map_err(|_| bad_reply("task-submit"))?;
    match (status, &reply) {
        (
            StatusCode::OK,
            Reply::TaskSubmitted {
                version: 1,
                task_id,
                ..
            },
        ) if !task_id.is_empty() => Ok(reply),
        (StatusCode::FORBIDDEN | StatusCode::BAD_REQUEST, _) if refusal(&reply).is_some() => {
            Err(message("coordinator refused the task submission"))
        }
        (StatusCode::SERVICE_UNAVAILABLE, Reply::Unavailable { version: 1 }) => {
            Err(retryable("coordinator task submission is unavailable"))
        }
        _ => Err(bad_reply("task-submit")),
    }
}

fn decode_reply(status: StatusCode, body: &[u8], sent_reply_id: &str) -> OperatorResult<Reply> {
    let reply: Reply = serde_json::from_slice(body).map_err(|_| bad_reply("task-reply"))?;
    match (status, &reply) {
        (
            StatusCode::OK,
            Reply::TaskReplied {
                version: 1,
                reply_id,
                ..
            },
        ) if reply_id == sent_reply_id => Ok(reply),
        (StatusCode::NOT_FOUND, Reply::NotFound { version: 1 }) => {
            Err(message("coordinator has no such task for this operator"))
        }
        (StatusCode::FORBIDDEN | StatusCode::BAD_REQUEST, _) if refusal(&reply).is_some() => {
            Err(message("coordinator refused the reply"))
        }
        (StatusCode::SERVICE_UNAVAILABLE, Reply::Unavailable { version: 1 }) => {
            Err(retryable("coordinator reply is unavailable"))
        }
        _ => Err(bad_reply("task-reply")),
    }
}

fn decode_accept(status: StatusCode, body: &[u8], task_id: &str) -> OperatorResult<Reply> {
    let reply: Reply = serde_json::from_slice(body).map_err(|_| bad_reply("task-accept"))?;
    match (status, &reply) {
        (
            StatusCode::OK,
            Reply::TaskAccepted {
                version: 1,
                task_id: accepted,
                ..
            },
        ) if accepted == task_id => Ok(reply),
        (StatusCode::NOT_FOUND, Reply::NotFound { version: 1 }) => Err(message(
            "coordinator has no such task or review for this operator",
        )),
        (StatusCode::FORBIDDEN | StatusCode::BAD_REQUEST, _) if refusal(&reply).is_some() => {
            Err(message("coordinator refused the acceptance"))
        }
        (StatusCode::SERVICE_UNAVAILABLE, Reply::Unavailable { version: 1 }) => {
            Err(retryable("coordinator acceptance is unavailable"))
        }
        _ => Err(bad_reply("task-accept")),
    }
}

fn refusal_text(reason: &Refusal) -> &'static str {
    match reason {
        Refusal::InvalidProof => "invalid proof",
        Refusal::Forbidden => "forbidden",
        Refusal::InvalidDelivery => "invalid delivery",
        Refusal::Conflict => "the task changed or another handover is staged",
        Refusal::NotPaused => "the task is not paused with no resident worker",
        Refusal::NoPortableCheckpoint => "the task has no usable portable checkpoint",
        Refusal::TooLarge => "the task history is too large to take over",
    }
}

fn decode_takeover(
    status: StatusCode,
    body: &[u8],
    sent_task_id: &str,
    sent_transfer_id: &str,
) -> OperatorResult<Reply> {
    let reply: Reply = serde_json::from_slice(body).map_err(|_| bad_reply("task-takeover"))?;
    match (status, &reply) {
        (
            StatusCode::OK,
            Reply::TaskTakeover {
                version: 1,
                task_id,
                transfer_id,
                ..
            },
        ) if task_id == sent_task_id && transfer_id == sent_transfer_id => Ok(reply),
        (
            StatusCode::OK,
            Reply::TakeoverCommitted {
                version: 1,
                task_id,
                transfer_id,
                ..
            },
        ) if task_id == sent_task_id && transfer_id == sent_transfer_id => Ok(reply),
        (StatusCode::NOT_FOUND, Reply::NotFound { version: 1 }) => {
            Err(message("coordinator has no such task for this operator"))
        }
        (StatusCode::FORBIDDEN | StatusCode::BAD_REQUEST, Reply::InputRefused { reason, .. }) => {
            Err(message(format!(
                "coordinator refused the takeover: {}",
                refusal_text(reason)
            )))
        }
        (StatusCode::SERVICE_UNAVAILABLE, Reply::Unavailable { version: 1 }) => {
            Err(retryable("coordinator takeover is unavailable"))
        }
        _ => Err(bad_reply("task-takeover")),
    }
}

fn decode_takeover_confirm(
    status: StatusCode,
    body: &[u8],
    sent_task_id: &str,
    sent_transfer_id: &str,
) -> OperatorResult<Reply> {
    let reply: Reply = serde_json::from_slice(body).map_err(|_| bad_reply("takeover-commit"))?;
    match (status, &reply) {
        (
            StatusCode::OK,
            Reply::TakeoverCommitted {
                version: 1,
                task_id,
                transfer_id,
                ..
            },
        ) if task_id == sent_task_id && transfer_id == sent_transfer_id => Ok(reply),
        (StatusCode::NOT_FOUND, Reply::NotFound { version: 1 }) => {
            Err(message("coordinator has no such task for this operator"))
        }
        (StatusCode::FORBIDDEN | StatusCode::BAD_REQUEST, Reply::InputRefused { reason, .. }) => {
            Err(message(format!(
                "coordinator refused the takeover confirmation: {}",
                refusal_text(reason)
            )))
        }
        (StatusCode::SERVICE_UNAVAILABLE, Reply::Unavailable { version: 1 }) => Err(retryable(
            "coordinator takeover confirmation is unavailable",
        )),
        _ => Err(bad_reply("takeover-commit")),
    }
}

async fn post<T: Serialize>(
    client: &Client,
    url: Url,
    body: &T,
    bound: usize,
) -> OperatorResult<(StatusCode, Vec<u8>)> {
    // Don't retain the underlying HTTP error, which may contain request context.
    let mut response = client
        .post(url)
        .header(CACHE_CONTROL, "no-store")
        .json(body)
        .send()
        .await
        .map_err(|_| retryable("could not contact the HTTPS coordinator"))?;
    let status = response.status();
    if !matches!(
        status,
        StatusCode::OK
            | StatusCode::NOT_FOUND
            | StatusCode::FORBIDDEN
            | StatusCode::BAD_REQUEST
            | StatusCode::SERVICE_UNAVAILABLE
    ) {
        return Err(bad_reply("coordinator"));
    }
    if response
        .content_length()
        .is_some_and(|len| len > bound as u64)
    {
        return Err(bad_reply("coordinator"));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| retryable("the HTTPS coordinator response was interrupted"))?
    {
        if chunk.len() > bound.saturating_sub(body.len()) {
            return Err(bad_reply("coordinator"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok((status, body))
}

fn transport_headers(raw: Option<OsString>) -> OperatorResult<HeaderMap> {
    let mut headers = HeaderMap::new();
    let Some(raw) = raw else { return Ok(headers) };
    let invalid =
        || message("invalid ALTITUDE_REMOTE_HEADER (expected Authorization or X-* header: value)");
    let (name, value) = raw
        .to_str()
        .and_then(|s| s.split_once(':'))
        .ok_or_else(invalid)?;
    let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid())?;
    // Transport authentication is independent of native operator proofs. Do not
    // permit overrides of framing, TLS destination or protocol headers.
    if name != AUTHORIZATION && !name.as_str().starts_with("x-") {
        return Err(invalid());
    }
    let value = value.trim_matches(' ');
    if value.is_empty() || value.len() > 8192 {
        return Err(invalid());
    }
    let mut value = HeaderValue::from_str(value).map_err(|_| invalid())?;
    value.set_sensitive(true);
    headers.insert(name, value);
    Ok(headers)
}

fn client() -> OperatorResult<Client> {
    Client::builder()
        .https_only(true)
        .redirect(Policy::none())
        .default_headers(transport_headers(env::var_os("ALTITUDE_REMOTE_HEADER"))?)
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(|error| message(error.to_string()))
}

fn now() -> OperatorResult<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|error| message(error.to_string()))
}

fn sign_status(
    key: &InstallationKey,
    coordinator: iroh::EndpointId,
    task_id: &str,
) -> OperatorResult<StatusProof> {
    StatusProof::sign(key.secret_key(), coordinator, task_id, now()?)
        .ok_or_else(|| message("invalid operator request"))
}

fn sign(
    key: &InstallationKey,
    coordinator: iroh::EndpointId,
    payload: Payload,
) -> OperatorResult<ActionProof> {
    ActionProof::sign(key.secret_key(), coordinator, payload, now()?)
        .ok_or_else(|| message("invalid operator request"))
}

pub(crate) async fn run(command: RemoteCommand) -> Result<(), Box<dyn Error>> {
    let config = Config::load()?;
    let key =
        InstallationKey::load_existing(&config.data_dir().join("identity.key")).map_err(|_| {
            io::Error::other("could not read the existing altitude installation identity")
        })?;
    let client = client()?;
    match command {
        RemoteCommand::Status {
            task_id,
            endpoint: origin,
            coordinator,
        } => {
            let url = endpoint(&origin, "/operator/status")?;
            let proof = sign_status(&key, coordinator, &task_id)?;
            let (status, body) = post(&client, url, &proof, MAX_RESPONSE).await?;
            let reply = decode_status(status, &body, &task_id)?;
            println!("{}", serde_json::to_string(&reply)?);
        }
        RemoteCommand::List {
            endpoint: origin,
            coordinator,
        } => {
            let url = endpoint(&origin, "/operator/list")?;
            let proof = sign(&key, coordinator, Payload::List)?;
            let (status, body) = post(&client, url, &proof, MAX_READ_RESPONSE).await?;
            let reply: Reply = serde_json::from_slice(&body)
                .map_err(|_| bad_reply("task-list"))
                .map_err(io::Error::other)?;
            match (status, &reply) {
                (StatusCode::OK, Reply::TaskList { version: 1, .. }) => {}
                (StatusCode::FORBIDDEN, _) if refusal(&reply).is_some() => {
                    return Err("coordinator refused the task-list proof".into());
                }
                (StatusCode::SERVICE_UNAVAILABLE, Reply::Unavailable { version: 1 }) => {
                    return Err("coordinator task list is unavailable".into());
                }
                _ => return Err(bad_reply("task-list").into()),
            }
            println!("{}", serde_json::to_string(&reply)?);
        }
        RemoteCommand::Task {
            task_id,
            endpoint: origin,
            coordinator,
        } => {
            let url = endpoint(&origin, "/operator/task")?;
            let proof = sign(
                &key,
                coordinator,
                Payload::Task(Task {
                    task_id: task_id.clone(),
                }),
            )?;
            let (status, body) = post(&client, url, &proof, MAX_RESPONSE).await?;
            let reply = decode_status(status, &body, &task_id)?;
            println!("{}", serde_json::to_string(&reply)?);
        }
        RemoteCommand::Threads {
            task_id,
            endpoint: origin,
            coordinator,
        } => {
            let url = endpoint(&origin, "/operator/threads")?;
            let proof = sign(
                &key,
                coordinator,
                Payload::Threads(Task {
                    task_id: task_id.clone(),
                }),
            )?;
            let (status, body) = post(&client, url, &proof, MAX_READ_RESPONSE).await?;
            let reply: Reply = serde_json::from_slice(&body)
                .map_err(|_| bad_reply("thread-list"))
                .map_err(io::Error::other)?;
            match (status, &reply) {
                (
                    StatusCode::OK,
                    Reply::ThreadList {
                        version: 1,
                        task_id: answered,
                        ..
                    },
                ) if answered == &task_id => {}
                (StatusCode::NOT_FOUND, Reply::NotFound { version: 1 }) => {
                    return Err("coordinator has no such task for this operator".into());
                }
                (StatusCode::FORBIDDEN, _) if refusal(&reply).is_some() => {
                    return Err("coordinator refused the thread-list proof".into());
                }
                (StatusCode::SERVICE_UNAVAILABLE, Reply::Unavailable { version: 1 }) => {
                    return Err("coordinator thread list is unavailable".into());
                }
                _ => return Err(bad_reply("thread-list").into()),
            }
            println!("{}", serde_json::to_string(&reply)?);
        }
        RemoteCommand::Submit {
            endpoint: origin,
            coordinator,
            project,
            intent,
            agent,
            delivery_id,
        } => {
            let url = endpoint(&origin, "/operator/submit")?;
            let proof = sign(
                &key,
                coordinator,
                Payload::Submit(Submit {
                    project,
                    intent,
                    agent,
                    delivery_id,
                }),
            )?;
            let (status, body) = post(&client, url, &proof, MAX_RESPONSE).await?;
            let reply = decode_submit(status, &body)?;
            println!("{}", serde_json::to_string(&reply)?);
        }
        RemoteCommand::Reply {
            endpoint: origin,
            coordinator,
            task_id,
            thread_id,
            body,
            reply_id,
        } => {
            let url = endpoint(&origin, "/operator/reply")?;
            let proof = sign(
                &key,
                coordinator,
                Payload::Reply(ReplyPayload {
                    task_id,
                    thread_id,
                    reply_id: reply_id.clone(),
                    body,
                }),
            )?;
            let (status, body) = post(&client, url, &proof, MAX_RESPONSE).await?;
            let reply = decode_reply(status, &body, &reply_id)?;
            println!("{}", serde_json::to_string(&reply)?);
        }
        RemoteCommand::Accept {
            endpoint: origin,
            coordinator,
            task_id,
            thread_id,
        } => {
            let url = endpoint(&origin, "/operator/accept")?;
            let proof = sign(
                &key,
                coordinator,
                Payload::Accept(Accept {
                    task_id: task_id.clone(),
                    thread_id,
                }),
            )?;
            let (status, body) = post(&client, url, &proof, MAX_RESPONSE).await?;
            let reply = decode_accept(status, &body, &task_id)?;
            println!("{}", serde_json::to_string(&reply)?);
        }
        RemoteCommand::Takeover {
            task_id,
            endpoint: origin,
            coordinator,
            transfer_id,
        } => {
            let transfer_id = match transfer_id {
                Some(id) => {
                    if !uuid::Uuid::parse_str(&id).is_ok_and(|parsed| parsed.to_string() == id) {
                        return Err("--transfer-id must be a canonical UUID".into());
                    }
                    id
                }
                None => uuid::Uuid::new_v4().to_string(),
            };
            let operator = OperatorClient::new(&origin, coordinator, key.clone())?;
            let outcome = match IsolationBackend::from_env_var() {
                IsolationBackend::Microsandbox => {
                    take_over_here(
                        &config,
                        &operator,
                        &task_id,
                        &transfer_id,
                        MicrosandboxIsolation::new(&config),
                    )
                    .await?
                }
                IsolationBackend::Testbed => {
                    take_over_here(
                        &config,
                        &operator,
                        &task_id,
                        &transfer_id,
                        TestbedIsolation::new(&config),
                    )
                    .await?
                }
            };
            println!(
                "{}",
                serde_json::json!({
                    "status": "task_taken_over",
                    "task_id": outcome.task_id,
                    "remote_task_id": task_id,
                    "transfer_id": outcome.transfer_id,
                    "created": outcome.created,
                })
            );
        }
    }
    Ok(())
}

async fn take_over_here<E>(
    config: &Config,
    operator: &OperatorClient,
    task_id: &str,
    transfer_id: &str,
    isolation: E,
) -> Result<HttpsTakeover, Box<dyn Error>>
where
    E: IsolationEngine + Clone + 'static,
{
    let _instance = Instance::claim(&config.database_path())?;
    let owner = config.identity()?.id;
    let state = TaskState::open(config, None).await?;
    let recorder = TaskRecorder::new(
        state,
        isolation,
        config.clone(),
        crate::agent_engines(),
        config.identity()?,
    );
    let (runner, _updates) = TaskRunner::new(recorder);
    bring_https_home(
        config,
        operator,
        task_id,
        transfer_id,
        &owner,
        &runner,
        None,
    )
    .await
    .map_err(|error| error.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn optional_transport_header_is_sensitive_and_fail_closed() {
        assert!(transport_headers(None).unwrap().is_empty());
        let headers = transport_headers(Some("X-Platform-Auth: fixture:token".into())).unwrap();
        let value = &headers["x-platform-auth"];
        assert_eq!(value.to_str().unwrap(), "fixture:token");
        assert!(value.is_sensitive());
        assert!(!format!("{headers:?}").contains("fixture:token"));
        assert!(transport_headers(Some("Authorization: Bearer fixture".into())).is_ok());
        for bad in [
            "Host: example.com",
            "Content-Length: 1",
            "Content-Type: text/html",
            "X-Auth:",
            "X-Auth: a\r\nb",
            "no-separator",
        ] {
            let err = transport_headers(Some(bad.into())).unwrap_err();
            assert!(!err.to_string().contains(bad));
        }
    }
    #[test]
    fn enforces_reply_status_version_scope_and_schema() {
        let reply = br#"{"version":1,"status":"task_status","task":{"task_id":"a","execution_status":"paused","pause_reason":"awaiting_operator","thread_id":"t1","thread_kind":"ready_for_review"}}"#;
        assert!(decode_status(StatusCode::OK, reply, "a").is_ok());
        assert!(decode_status(StatusCode::OK, reply, "b").is_err());
        assert!(decode_status(StatusCode::NOT_FOUND, reply, "a").is_err());
        let reply = br#"{"version":1,"status":"not_found"}"#;
        assert!(decode_status(StatusCode::NOT_FOUND, reply, "a").is_ok());
        assert!(decode_status(StatusCode::OK, reply, "a").is_err());
        for malformed in [
            &br#"{"version":1,"status":"not_found","task":"other"}"#[..],
            &br#"{"version":2,"status":"not_found"}"#[..],
            &br#"{"version":1,"status":"not_found","version":1}"#[..],
        ] {
            assert!(decode_status(StatusCode::NOT_FOUND, malformed, "a").is_err());
        }
    }
}
