use std::error::Error;
use std::future::Future;

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::db::Database;
use crate::task::{
    PendingReply, TaskError, TaskExecutionMode, TaskExecutionPauseReason, TaskExecutionStatus,
    TaskHistoryEvent, TaskInput, TaskInputSource, ThreadKind,
};

mod sqlite;
pub(crate) mod worker_turn;

use super::TaskStore;
use super::claim::{ClaimBackend, TaskRevision};
use super::read::{TaskLog, TaskRead, TaskReadBackend};
use super::reply::{ReplyBackend, ReplyOutcome, append_reply};
use super::threads::instruction_wake;

// The pause -> reply -> resume journey, written once over a backend. Each step is the
// same read -> decide -> commit shape the claim and the reply already use, so a second
// store answers the journey with its own projection and its own guarded write and none
// of the policy is restated.

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StoreKind {
    #[default]
    Sqlite,
    Postgres,
}

impl StoreKind {
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::Sqlite => "sqlite",
            Self::Postgres => "postgres",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct StoreSettings {
    #[serde(default)]
    pub kind: StoreKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url_env: Option<String>,
}

pub struct StartRead {
    pub kept: bool,
    pub sandbox_id: Option<String>,
    pub bound_sandbox_id: Option<String>,
    pub turn_recorded: bool,
    pub revision: TaskRevision,
}

pub struct StartDraft {
    pub turn_id: String,
    pub sandbox_id: String,
    pub execution_mode: TaskExecutionMode,
    pub answering_thread_id: Option<String>,
}

impl StartDraft {
    pub(super) fn event(&self) -> TaskHistoryEvent {
        TaskHistoryEvent::TurnStarted {
            execution_status: TaskExecutionStatus::Running,
            turn_id: self.turn_id.clone(),
            sandbox_id: self.sandbox_id.clone(),
            execution_mode: self.execution_mode,
            answering_thread_id: self.answering_thread_id.clone(),
        }
    }
}

pub enum StartOutcome {
    Started,
    AlreadyStarted,
    Refused(&'static str),
    Contended,
}

pub enum AcceptOutcome {
    Accepted,
    AlreadyAccepted,
    // The task exists but is another operator's. A caller must not be able to tell this
    // apart from `Missing`, so an unauthorized caller learns nothing.
    Foreign,
    Refused,
    Missing,
    Contended,
}

pub struct SettleRead {
    pub kept: bool,
    pub newest_turn_id: Option<String>,
    pub already_ended: bool,
    pub ended_in_tracker: bool,
    pub pending_inputs: Vec<TaskInput>,
    pub pending_replies: Vec<PendingReply>,
    // Every operator word the log holds, in order, for the wake prompt a yielding
    // pause is queued with. Read beside the pending facts so the decision and the
    // words it renders come from one snapshot.
    pub all_inputs: Vec<TaskInput>,
    pub revision: TaskRevision,
}

pub enum SettleOutcome {
    Settled,
    AlreadySettled,
    Refused,
    Contended,
}

pub(super) enum HandoffStageClaim {
    Staged,
    Contended,
    TransferInUse,
}

pub struct KeptRead {
    pub kept: bool,
    pub revision: TaskRevision,
}

pub(super) trait JourneyBackend: ClaimBackend + ReplyBackend {
    fn read_start(
        &self,
        task_id: &str,
        turn_id: &str,
    ) -> impl Future<Output = Result<Option<StartRead>, TaskError>> + Send;

    fn append_start(
        &self,
        task_id: &str,
        expected: TaskRevision,
        draft: &StartDraft,
    ) -> impl Future<Output = Result<bool, TaskError>> + Send;

    fn read_settle(
        &self,
        task_id: &str,
        turn_id: &str,
    ) -> impl Future<Output = Result<Option<SettleRead>, TaskError>> + Send;

    fn append_settle(
        &self,
        task_id: &str,
        expected: TaskRevision,
        turn_id: &str,
        events: &[TaskHistoryEvent],
    ) -> impl Future<Output = Result<bool, TaskError>> + Send;

    fn read_kept(
        &self,
        task_id: &str,
    ) -> impl Future<Output = Result<Option<KeptRead>, TaskError>> + Send;

    fn append_guarded(
        &self,
        task_id: &str,
        expected: TaskRevision,
        events: &[TaskHistoryEvent],
    ) -> impl Future<Output = Result<bool, TaskError>> + Send;

    fn append_handoff(
        &self,
        task_id: &str,
        expected: TaskRevision,
        event: &TaskHistoryEvent,
    ) -> impl Future<Output = Result<bool, TaskError>> + Send;

    fn claim_handoff_stage(
        &self,
        task_id: &str,
        expected: TaskRevision,
        transfer_id: &str,
        event: &TaskHistoryEvent,
    ) -> impl Future<Output = Result<HandoffStageClaim, TaskError>> + Send;
}

const JOURNEY_ATTEMPTS: usize = 4;
const ACCEPT_ATTEMPTS: usize = 4;

pub(super) async fn record_start<B: JourneyBackend + Sync>(
    backend: &B,
    task_id: &str,
    draft: &StartDraft,
) -> Result<StartOutcome, TaskError> {
    for _ in 0..JOURNEY_ATTEMPTS {
        let Some(read) = backend.read_start(task_id, &draft.turn_id).await? else {
            return Ok(StartOutcome::Refused("this task is no longer in play"));
        };
        if !read.kept {
            return Ok(StartOutcome::Refused("this task is no longer in play"));
        }
        if read.turn_recorded {
            return Ok(StartOutcome::AlreadyStarted);
        }
        if read.sandbox_id.as_deref() != Some(draft.sandbox_id.as_str()) {
            return Ok(StartOutcome::Refused(
                "the task's sandbox changed while its run was being prepared",
            ));
        }
        if backend.append_start(task_id, read.revision, draft).await? {
            return Ok(StartOutcome::Started);
        }
    }
    Ok(StartOutcome::Contended)
}

pub(super) async fn record_settle<B: JourneyBackend + Sync>(
    backend: &B,
    task_id: &str,
    turn_id: &str,
    events: &[TaskHistoryEvent],
) -> Result<SettleOutcome, TaskError> {
    record_settle_on(backend, task_id, turn_id, None, events).await
}

async fn record_settle_on<B: JourneyBackend + Sync>(
    backend: &B,
    task_id: &str,
    turn_id: &str,
    sandbox: Option<&str>,
    events: &[TaskHistoryEvent],
) -> Result<SettleOutcome, TaskError> {
    for _ in 0..JOURNEY_ATTEMPTS {
        let Some(read) = backend.read_settle(task_id, turn_id).await? else {
            return Ok(SettleOutcome::Refused);
        };
        if !read.kept {
            return Ok(SettleOutcome::Refused);
        }
        if read.newest_turn_id.as_deref() != Some(turn_id) {
            return Ok(SettleOutcome::Refused);
        }
        if read.already_ended {
            return Ok(SettleOutcome::AlreadySettled);
        }
        if read.ended_in_tracker {
            return Ok(SettleOutcome::Refused);
        }
        if let Some(sandbox) = sandbox {
            let Some(current) = backend.read_start(task_id, turn_id).await? else {
                return Ok(SettleOutcome::Refused);
            };
            if current.revision != read.revision {
                continue;
            }
            if !current.kept || current.bound_sandbox_id.as_deref() != Some(sandbox) {
                return Ok(SettleOutcome::Refused);
            }
        }
        let mut batch = events.to_vec();
        if has_yielding_pause(&batch)
            && let Some(wake) = unread_wake(&read.pending_inputs, &read.pending_replies)
        {
            batch.push(TaskHistoryEvent::ExecutionQueued {
                execution_status: TaskExecutionStatus::Pending,
                opening: Some(wake.render(&read.all_inputs)),
            });
        }
        if backend
            .append_settle(task_id, read.revision, turn_id, &batch)
            .await?
        {
            return Ok(SettleOutcome::Settled);
        }
    }
    Ok(SettleOutcome::Contended)
}

pub(super) fn has_yielding_pause(events: &[TaskHistoryEvent]) -> bool {
    use crate::task::TaskExecutionPauseReason::*;
    events.iter().any(|event| {
        matches!(
            event,
            TaskHistoryEvent::ExecutionPaused {
                execution_pause_reason: AwaitingOperator | AwaitingReviewChecks,
                ..
            }
        )
    })
}

pub(super) fn unread_wake(
    pending_inputs: &[TaskInput],
    pending_replies: &[PendingReply],
) -> Option<UnreadWake> {
    let unread: Vec<&TaskInput> = pending_inputs
        .iter()
        .filter(|input| input.is_instruction())
        .collect();
    if !pending_replies.is_empty()
        || unread
            .iter()
            .any(|input| !matches!(input.source, TaskInputSource::PullRequests { .. }))
    {
        return Some(UnreadWake::Words);
    }
    unread
        .last()
        .map(|input| UnreadWake::Opening(input.body.clone()))
}

pub(super) enum UnreadWake {
    Words,
    Opening(String),
}

impl UnreadWake {
    pub(super) fn render(self, all_inputs: &[TaskInput]) -> String {
        match self {
            Self::Words => instruction_wake(all_inputs),
            Self::Opening(body) => body,
        }
    }
}

#[derive(Clone)]
pub enum TaskState {
    Sqlite(TaskStore),
    Postgres(super::postgres_state::PostgresState),
}

impl TaskState {
    pub async fn open(
        config: &Config,
        store: Option<&StoreSettings>,
    ) -> Result<Self, Box<dyn Error>> {
        match store {
            Some(settings) if settings.kind == StoreKind::Postgres => Ok(Self::Postgres(
                super::postgres_state::PostgresState::connect(settings).await?,
            )),
            _ => {
                let database = Database::open(config).await?;
                Ok(Self::Sqlite(TaskStore::new(&database)))
            }
        }
    }

    pub(crate) async fn open_read_only(
        config: &Config,
        store: Option<&StoreSettings>,
    ) -> Result<Self, Box<dyn Error>> {
        match store {
            Some(settings) if settings.kind == StoreKind::Postgres => Ok(Self::Postgres(
                super::postgres_state::PostgresState::connect(settings).await?,
            )),
            _ => Ok(Self::Sqlite(TaskStore::new(
                &Database::open_read_only(config).await?,
            ))),
        }
    }

    // Coordinator-local administrative recovery only: the caller has independently
    // established the exact named worker cannot execute again, and no HTTP client
    // reaches this authority.
    pub(crate) async fn fail_stopped_https_worker(
        &self,
        task_id: &str,
        turn_id: &str,
        worker: &str,
    ) -> Result<SettleOutcome, TaskError> {
        use crate::task::TurnOutcome;
        const ERROR: &str = "the HTTPS worker stopped without returning a result";
        let exact_worker = worker.strip_prefix("https-").is_some_and(|id| {
            uuid::Uuid::parse_str(id)
                .is_ok_and(|parsed| !parsed.is_nil() && parsed.to_string() == id)
        });
        let exact_turn = turn_id.strip_prefix("worker-").is_some_and(|id| {
            id.len() == 64
                && id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        });
        if !exact_worker || !exact_turn {
            return Ok(SettleOutcome::Refused);
        }
        let batch = [
            TaskHistoryEvent::TurnEnded {
                turn_id: turn_id.into(),
                outcome: TurnOutcome::Failed,
                exit_code: None,
            },
            TaskHistoryEvent::ExecutionFailed {
                execution_status: TaskExecutionStatus::Failed,
                error: ERROR.into(),
            },
            TaskHistoryEvent::SandboxRemoved { has_sandbox: false },
            TaskHistoryEvent::SandboxReleasing {
                sandbox_id: worker.into(),
            },
        ];
        let result = record_settle_on(self, task_id, turn_id, Some(worker), &batch).await?;
        // A checkpoint or a different ending may have won the race. Generic
        // already-ended is not proof this recovery was the write that landed.
        if matches!(result, SettleOutcome::AlreadySettled) {
            let history = self.events(task_id).await?;
            let applied = history.windows(4).any(|events| {
                matches!(&events[0].1, TaskHistoryEvent::TurnEnded {turn_id: id, outcome: TurnOutcome::Failed, exit_code: None} if id == turn_id)
                    && matches!(&events[1].1, TaskHistoryEvent::ExecutionFailed {execution_status: TaskExecutionStatus::Failed, error} if error == ERROR)
                    && matches!(&events[2].1, TaskHistoryEvent::SandboxRemoved {has_sandbox: false})
                    && matches!(&events[3].1, TaskHistoryEvent::SandboxReleasing {sandbox_id} if sandbox_id == worker)
            });
            return Ok(if applied {
                SettleOutcome::AlreadySettled
            } else {
                SettleOutcome::Refused
            });
        }
        Ok(result)
    }

    pub async fn reply(
        &self,
        operator: &str,
        task_id: &str,
        thread_id: &str,
        reply_id: &str,
        body: &str,
    ) -> Result<ReplyOutcome, TaskError> {
        let draft = super::reply::ReplyDraft {
            id: reply_id.to_owned(),
            thread_id: thread_id.to_owned(),
            body: body.to_owned(),
        };
        append_reply(self, operator, task_id, &draft).await
    }

    pub async fn accept_review_as(
        &self,
        operator: &str,
        task_id: &str,
        thread_id: &str,
    ) -> Result<AcceptOutcome, TaskError> {
        for _ in 0..ACCEPT_ATTEMPTS {
            let Some(kept) = self.read_kept(task_id).await? else {
                return Ok(AcceptOutcome::Missing);
            };
            let Some(task) = self.read_task(task_id).await? else {
                return Ok(AcceptOutcome::Missing);
            };
            // Ownership is checked before the task's life, so a foreign task and a
            // removed one answer alike and an unauthorized caller learns nothing.
            if task.operator_id.as_deref() != Some(operator) {
                return Ok(AcceptOutcome::Foreign);
            }
            if !kept.kept {
                return Ok(AcceptOutcome::Missing);
            }
            // A replay must name the exact review already accepted: a completed task,
            // or one accepted for another thread, is not this review's acceptance.
            if task.accepted {
                let accepted = self.events(task_id).await?.into_iter().any(|(_, event)| {
                    matches!(
                        event,
                        TaskHistoryEvent::ReviewAccepted { thread_id: accepted }
                            if accepted == thread_id
                    )
                });
                return Ok(if accepted {
                    AcceptOutcome::AlreadyAccepted
                } else {
                    AcceptOutcome::Refused
                });
            }
            // The task must be stopped on the operator's review, not on a transfer,
            // which also holds it Paused but is not the operator's to accept.
            if task.execution_status != TaskExecutionStatus::Paused
                || task.execution_pause_reason != Some(TaskExecutionPauseReason::AwaitingOperator)
            {
                return Ok(AcceptOutcome::Refused);
            }
            let Some(thread) = self
                .threads(task_id)
                .await?
                .into_iter()
                .find(|thread| thread.id == thread_id)
            else {
                return Ok(AcceptOutcome::Refused);
            };
            if thread.kind != ThreadKind::ReadyForReview {
                return Ok(AcceptOutcome::Refused);
            }
            if thread.is_resolved() {
                return Ok(AcceptOutcome::Refused);
            }
            let events = [
                TaskHistoryEvent::ReviewAccepted {
                    thread_id: thread_id.to_owned(),
                },
                TaskHistoryEvent::TaskCompleted {
                    execution_status: TaskExecutionStatus::Completed,
                },
            ];
            if JourneyBackend::append_guarded(self, task_id, kept.revision, &events).await? {
                return Ok(AcceptOutcome::Accepted);
            }
        }
        Ok(AcceptOutcome::Contended)
    }

    pub async fn read_task(&self, task_id: &str) -> Result<Option<TaskRead>, TaskError> {
        super::read::read_task(self, task_id).await
    }

    pub async fn read_tasks(&self) -> Result<Vec<TaskRead>, TaskError> {
        super::read::read_tasks(self).await
    }

    pub(crate) async fn has_unsettled_work(&self) -> Result<bool, TaskError> {
        Ok(self
            .read_tasks()
            .await?
            .iter()
            .any(TaskRead::has_unsettled_work))
    }
}

impl TaskReadBackend for TaskState {
    async fn read_task_log(&self, task_id: &str) -> Result<Option<TaskLog>, TaskError> {
        match self {
            Self::Sqlite(store) => store.read_task_log(task_id).await,
            Self::Postgres(state) => state.read_task_log(task_id).await,
        }
    }

    async fn read_task_logs(&self) -> Result<Vec<TaskLog>, TaskError> {
        match self {
            Self::Sqlite(store) => store.read_task_logs().await,
            Self::Postgres(state) => state.read_task_logs().await,
        }
    }
}

impl ClaimBackend for TaskState {
    async fn read_claim(
        &self,
        task_id: &str,
        claim_id: &str,
    ) -> Result<Option<super::claim::ClaimRead>, TaskError> {
        match self {
            Self::Sqlite(store) => store.read_claim(task_id, claim_id).await,
            Self::Postgres(state) => state.read_claim(task_id, claim_id).await,
        }
    }

    async fn claim_if_current(
        &self,
        task_id: &str,
        expected: TaskRevision,
        claim_id: &str,
        owner: &str,
    ) -> Result<bool, TaskError> {
        match self {
            Self::Sqlite(store) => {
                store
                    .claim_if_current(task_id, expected, claim_id, owner)
                    .await
            }
            Self::Postgres(state) => {
                state
                    .claim_if_current(task_id, expected, claim_id, owner)
                    .await
            }
        }
    }
}

impl ReplyBackend for TaskState {
    async fn read_reply(
        &self,
        task_id: &str,
        thread_id: &str,
        reply_id: &str,
    ) -> Result<Option<super::reply::ReplyRead>, TaskError> {
        match self {
            Self::Sqlite(store) => store.read_reply(task_id, thread_id, reply_id).await,
            Self::Postgres(state) => state.read_reply(task_id, thread_id, reply_id).await,
        }
    }

    async fn append_reply(
        &self,
        task_id: &str,
        expected: TaskRevision,
        reply_id: &str,
        events: &[TaskHistoryEvent],
    ) -> Result<super::reply::ReplyCommit, TaskError> {
        match self {
            Self::Sqlite(store) => {
                store
                    .append_reply(task_id, expected, reply_id, events)
                    .await
            }
            Self::Postgres(state) => {
                state
                    .append_reply(task_id, expected, reply_id, events)
                    .await
            }
        }
    }
}

impl JourneyBackend for TaskState {
    async fn read_start(
        &self,
        task_id: &str,
        turn_id: &str,
    ) -> Result<Option<StartRead>, TaskError> {
        match self {
            Self::Sqlite(store) => store.read_start(task_id, turn_id).await,
            Self::Postgres(state) => state.read_start(task_id, turn_id).await,
        }
    }

    async fn append_start(
        &self,
        task_id: &str,
        expected: TaskRevision,
        draft: &StartDraft,
    ) -> Result<bool, TaskError> {
        match self {
            Self::Sqlite(store) => store.append_start(task_id, expected, draft).await,
            Self::Postgres(state) => state.append_start(task_id, expected, draft).await,
        }
    }

    async fn read_settle(
        &self,
        task_id: &str,
        turn_id: &str,
    ) -> Result<Option<SettleRead>, TaskError> {
        match self {
            Self::Sqlite(store) => store.read_settle(task_id, turn_id).await,
            Self::Postgres(state) => state.read_settle(task_id, turn_id).await,
        }
    }

    async fn append_settle(
        &self,
        task_id: &str,
        expected: TaskRevision,
        turn_id: &str,
        events: &[TaskHistoryEvent],
    ) -> Result<bool, TaskError> {
        match self {
            Self::Sqlite(store) => {
                store
                    .append_settle(task_id, expected, turn_id, events)
                    .await
            }
            Self::Postgres(state) => {
                state
                    .append_settle(task_id, expected, turn_id, events)
                    .await
            }
        }
    }

    async fn read_kept(&self, task_id: &str) -> Result<Option<KeptRead>, TaskError> {
        match self {
            Self::Sqlite(store) => store.read_kept(task_id).await,
            Self::Postgres(state) => state.read_kept(task_id).await,
        }
    }

    async fn append_guarded(
        &self,
        task_id: &str,
        expected: TaskRevision,
        events: &[TaskHistoryEvent],
    ) -> Result<bool, TaskError> {
        match self {
            Self::Sqlite(store) => store.append_guarded(task_id, expected, events).await,
            Self::Postgres(state) => state.append_guarded(task_id, expected, events).await,
        }
    }

    async fn append_handoff(
        &self,
        task_id: &str,
        expected: TaskRevision,
        event: &TaskHistoryEvent,
    ) -> Result<bool, TaskError> {
        match self {
            Self::Sqlite(store) => store.append_handoff(task_id, expected, event).await,
            Self::Postgres(state) => state.append_handoff(task_id, expected, event).await,
        }
    }

    async fn claim_handoff_stage(
        &self,
        task_id: &str,
        expected: TaskRevision,
        transfer_id: &str,
        event: &TaskHistoryEvent,
    ) -> Result<HandoffStageClaim, TaskError> {
        match self {
            Self::Sqlite(store) => {
                store
                    .claim_handoff_stage(task_id, expected, transfer_id, event)
                    .await
            }
            Self::Postgres(state) => {
                state
                    .claim_handoff_stage(task_id, expected, transfer_id, event)
                    .await
            }
        }
    }
}

pub(crate) async fn init_store(settings: &StoreSettings) -> Result<(), Box<dyn Error>> {
    match settings.kind {
        StoreKind::Postgres => super::postgres_state::PostgresState::init_schema(settings).await,
        StoreKind::Sqlite => Err(
            "this remote's [store] selects SQLite, which this machine's own database already \
             provides; there is nothing to prepare"
                .into(),
        ),
    }
}
