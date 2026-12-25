// The journey's writes still have no production caller: the one-shot host's scripted
// turn is the next slice, and until it is wired the start, settle and guarded append
// here are exercised only by the disposable fixture. The read side does have one:
// `altitude serve state` reads a task through `TaskState::read_task` and the shared
// replay in `read`.
#![allow(dead_code)]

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
use super::claim::{ClaimBackend, ClaimOutcome, TaskRevision, claim};
use super::read::{TaskLog, TaskRead, TaskReadBackend};
use super::reply::{ReplyBackend, ReplyOutcome, append_reply};
use super::threads::instruction_wake;

// The pause -> reply -> resume journey, written once over a backend. Each step is the
// same read -> decide -> commit shape the claim and the reply already use, so a second
// store answers the journey with its own projection and its own guarded write and none
// of the policy is restated.

// The two answers an opt-in store must give for the journey to be usable: which shape
// it is, and where it lives. SQLite is the default, so an absent `[store]` is the store
// every existing path already uses.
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

// A task a caller may ask the claim rule about. Discovery is deliberately not the
// decision: a candidate is read here and the claim re-reads under its own guard, so a
// task that stopped being due is refused there rather than trusted from the list.
pub struct DueTask {
    pub id: String,
}

// What a start read says: whether the task is still kept, the sandbox the run must be
// recorded against, whether this turn id already landed (a retry of a lost
// acknowledgment), and the append position the guard compares.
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

// What a start ended as. `Started` and `AlreadyStarted` both mean the turn is the
// task's newest; only the path to it differs.
pub enum StartOutcome {
    Started,
    AlreadyStarted,
    Refused(&'static str),
    Contended,
}

// What an owner-scoped review acceptance ended as. `Accepted` and `AlreadyAccepted`
// both mean the review asks nothing more; only the path to it differs. A retry after
// the write is `AlreadyAccepted` and writes nothing.
pub enum AcceptOutcome {
    Accepted,
    AlreadyAccepted,
    // The task exists but is another operator's. A caller must not be able to tell this
    // apart from `Missing`, so an unauthorized caller learns nothing.
    Foreign,
    Refused(&'static str),
    Missing,
    Contended,
}

// What a settle read says: the task's newest run, whether this run already ended or
// was ended from outside, the operator words a pause must carry into the next turn,
// and the append position.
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
    Refused(&'static str),
    Contended,
}

// A bare kept-and-revision read for the appends between a start and a settle that are
// not themselves a decision: a provisioning event, a thread opening, a pause.
pub struct KeptRead {
    pub kept: bool,
    pub revision: TaskRevision,
}

// The operations the journey needs beyond the claim and the reply. Every method is a
// single coherent read or a guarded write; the decision between them lives in the free
// functions below, not in a backend.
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
}

// A guarded write re-reads when the append position moved under it. The bound is the
// same shape the claim and the reply use.
const JOURNEY_ATTEMPTS: usize = 4;
// The same bound for a guarded acceptance: an append position that keeps moving under
// every attempt is contended, and the caller keeps the id it retries under.
const ACCEPT_ATTEMPTS: usize = 4;

// The bounded start, written once over any backend. The sandbox equality is the same
// guard the resident store uses, and the turn id makes a lost acknowledgment idempotent:
// a retry that finds the turn already recorded recognises the write it already made
// rather than writing a second one.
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

// The bounded settle, written once over any backend. The newest-run check is the same
// one `run_can_settle` makes, so a callback that arrives after a later attempt began, or
// a replay of an ending already consumed, cannot pause or complete a task it no longer
// owns. A yielding pause queues the operator words the run never read, in the same
// write, so the pause and its continuation cannot be separated.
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
            return Ok(SettleOutcome::Refused("this task is no longer in play"));
        };
        if !read.kept {
            return Ok(SettleOutcome::Refused("this task is no longer in play"));
        }
        if read.newest_turn_id.as_deref() != Some(turn_id) {
            return Ok(SettleOutcome::Refused("a newer run owns this task"));
        }
        if read.already_ended {
            return Ok(SettleOutcome::AlreadySettled);
        }
        if read.ended_in_tracker {
            return Ok(SettleOutcome::Refused("the tracker ended this task's work"));
        }
        if let Some(sandbox) = sandbox {
            let Some(current) = backend.read_start(task_id, turn_id).await? else {
                return Ok(SettleOutcome::Refused("this task is no longer in play"));
            };
            if current.revision != read.revision {
                continue;
            }
            if !current.kept || current.bound_sandbox_id.as_deref() != Some(sandbox) {
                return Ok(SettleOutcome::Refused("the task's sandbox changed"));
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

// The endings an operator can act on: an unanswered question, and a wait on pull
// requests. A message that reached the task mid-turn takes the place of that second
// action, so the pause carries it into the next turn instead of stopping on it.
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

// The rule the pause write and the next turn's opening share: a yielding pause queues
// the unread instruction the run never saw, and the words it opens with are the
// operator's when there are any, the pull requests' own words otherwise.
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

// What a yielding pause queues with, before the prompt is rendered: the operator's
// whole history, or the one instruction that opens it.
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

// The whole journey over a selected backend. The two answers the opt-in store cannot
// give — the display projection and the resident's other operations — are documented on
// the `serve` settings and the `state` subcommand, not modelled here.
#[derive(Clone)]
pub enum TaskState {
    Sqlite(TaskStore),
    Postgres(super::postgres_state::PostgresState),
}

impl TaskState {
    // The task-state backend the opt-in configuration selects. SQLite stays the
    // default: an absent `[store]` is the store every existing path already uses.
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

    // The candidates a start may ask about, in the order the store would take them.
    pub async fn discover_due(&self) -> Result<Vec<DueTask>, TaskError> {
        match self {
            Self::Sqlite(store) => store.discover_due().await,
            Self::Postgres(state) => state.discover_due().await,
        }
    }

    // The guarded claim, over the selected backend but decided by the shared verdict.
    pub async fn claim(
        &self,
        task_id: &str,
        claim_id: &str,
        owner: &str,
    ) -> Result<ClaimOutcome, TaskError> {
        claim(self, task_id, claim_id, owner).await
    }

    // The sandbox a run for this task would be recorded against, or none before one
    // is provisioned.
    pub async fn sandbox_id(&self, task_id: &str) -> Result<Option<String>, TaskError> {
        Ok(self
            .read_start(task_id, "")
            .await?
            .and_then(|read| read.sandbox_id))
    }

    // Append events only if the task is still kept and its log has not moved. The
    // caller retries with the read that refused it; a plain append is not a decision.
    pub async fn append_guarded(
        &self,
        task_id: &str,
        events: &[TaskHistoryEvent],
    ) -> Result<bool, TaskError> {
        for _ in 0..JOURNEY_ATTEMPTS {
            let Some(read) = self.read_kept(task_id).await? else {
                return Ok(false);
            };
            if !read.kept {
                return Ok(false);
            }
            if JourneyBackend::append_guarded(self, task_id, read.revision, events).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    // The guarded start, over the selected backend but decided by the shared verdict.
    pub async fn start(
        &self,
        task_id: &str,
        draft: &StartDraft,
    ) -> Result<StartOutcome, TaskError> {
        record_start(self, task_id, draft).await
    }

    // The guarded settle, over the selected backend but decided by the shared verdict.
    pub async fn settle(
        &self,
        task_id: &str,
        turn_id: &str,
        events: &[TaskHistoryEvent],
    ) -> Result<SettleOutcome, TaskError> {
        record_settle(self, task_id, turn_id, events).await
    }

    // Administrator-only, exact stopped-worker recovery. Record an ordinary failed
    // turn and release obligation instead of inventing a checkpoint or requeuing.
    pub(crate) async fn fail_stopped_https_worker(
        &self,
        task_id: &str,
        turn_id: &str,
        worker: &str,
    ) -> Result<SettleOutcome, TaskError> {
        use crate::task::TurnOutcome;
        const ERROR: &str = "the HTTPS worker stopped without returning a result";
        let valid_worker = worker.strip_prefix("https-").is_some_and(|id| {
            uuid::Uuid::parse_str(id)
                .is_ok_and(|parsed| !parsed.is_nil() && parsed.to_string() == id)
        });
        let valid_turn = turn_id.strip_prefix("worker-").is_some_and(|id| {
            id.len() == 64
                && id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        });
        if !valid_worker || !valid_turn {
            return Ok(SettleOutcome::Refused("invalid HTTPS worker or turn"));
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
        // A successful checkpoint or different failure may have won. Generic
        // already-ended is not proof this recovery was applied.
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
                SettleOutcome::Refused("the turn already ended with a different result")
            });
        }
        Ok(result)
    }

    // The guarded reply, over the selected backend but decided by the shared verdict.
    // The reply id is the durable identity a retried caller keeps: the Iroh request id,
    // or a hosted webhook's verified delivery id.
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

    // The guarded, owner-scoped acceptance of one review thread, over the selected
    // backend but decided by the shared read and committed under the shared guard. The
    // task's owner is the first `intent_expressed` id and is immutable, so checking it
    // before the guarded append authorizes without a second write path. Accepting is
    // terminal: the review and the task are completed in one guarded batch.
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
                    AcceptOutcome::Refused("this task has no such accepted review")
                });
            }
            // The task must be stopped on the operator's review, not on a transfer,
            // which also holds it Paused but is not the operator's to accept.
            if task.execution_status != TaskExecutionStatus::Paused
                || task.execution_pause_reason != Some(TaskExecutionPauseReason::AwaitingOperator)
            {
                return Ok(AcceptOutcome::Refused(
                    "wait until the task is stopped on the operator before accepting it",
                ));
            }
            let Some(thread) = self
                .threads(task_id)
                .await?
                .into_iter()
                .find(|thread| thread.id == thread_id)
            else {
                return Ok(AcceptOutcome::Refused("no such thread on this task"));
            };
            if thread.kind != ThreadKind::ReadyForReview {
                return Ok(AcceptOutcome::Refused(
                    "only a review request can be accepted",
                ));
            }
            if thread.is_resolved() {
                return Ok(AcceptOutcome::Refused(
                    "only an open review request can be accepted",
                ));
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

    // The task as a run reads it, folded from the log by the shared replay. This is
    // the read a one-shot host's kickoff and recovery make, without the display
    // projection those paths must not need.
    pub async fn read_task(&self, task_id: &str) -> Result<Option<TaskRead>, TaskError> {
        super::read::read_task(self, task_id).await
    }

    pub async fn read_tasks(&self) -> Result<Vec<TaskRead>, TaskError> {
        super::read::read_tasks(self).await
    }

    // Whether any task still owes the store a claim, a launch, a workspace or a source
    // release. The resident reads it before opening admission and again before giving
    // its store-wide ownership back.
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
}

// The schema an external store needs before it can answer a read or a reply. SQLite
// migrates itself, so only the opt-in store is prepared here.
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
