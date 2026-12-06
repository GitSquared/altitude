// The store a `TaskRecorder` holds, over whichever backend `[store]` selects. The
// recorder and the agent tools call one type, so every method the journey uses is
// dispatched here and every method it does not call refuses on an external store
// before it can touch task state or release a workspace. SQLite is the operational
// default; the Postgres arm is only compiled when the feature is on.

use crate::task::{
    ProjectMemoryFile, ProjectProposal, Task, TaskDraft, TaskError, TaskExecutionMode,
    TaskHistoryEvent, TaskPlanStep, Thread, ThreadAuthor, ThreadKind,
};
use crate::vcs::{PullRequest, PullRequestObservation};

use super::events::RunStart;
use super::reply::ReplyReceipt;
use super::{Delivery, IntakeReceipt, StoreOwner, TaskState, TransferStaging};

impl TaskState {
    // The store-wide invocation lease a one-shot takes before it recovers anything. A
    // local database is already this machine's alone, so it answers a no-op owner.
    pub async fn acquire_owner(&self, owner: &str) -> Result<Option<StoreOwner>, TaskError> {
        match self {
            Self::Sqlite(_) => {
                let _ = owner;
                Ok(Some(StoreOwner::local()))
            }
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.acquire_owner(owner).await,
        }
    }

    // The owner a one-shot could not take, with the time it was taken, so the refusal
    // can name what to reconcile.
    pub async fn held_owner(&self) -> Result<Option<(String, i64)>, TaskError> {
        match self {
            Self::Sqlite(_) => Ok(None),
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.held_owner().await,
        }
    }

    // Clear the named store owner after the operator has established that exact holder
    // is gone. The owner is part of the guard, so a replayed command never clears a
    // newer owner that has taken the store since.
    pub async fn reconcile_owner(&self, owner: &str) -> Result<Option<String>, TaskError> {
        match self {
            Self::Sqlite(_) => {
                let _ = owner;
                Ok(None)
            }
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.release_owner(owner).await,
        }
    }

    pub async fn list(&self) -> Result<Vec<Task>, TaskError> {
        match self {
            Self::Sqlite(store) => store.list().await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.list().await,
        }
    }

    pub async fn in_play(&self) -> Result<Vec<Task>, TaskError> {
        match self {
            Self::Sqlite(store) => store.in_play().await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.in_play().await,
        }
    }

    pub async fn get(&self, task_id: &str) -> Result<Option<Task>, TaskError> {
        match self {
            Self::Sqlite(store) => store.get(task_id).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.get(task_id).await,
        }
    }

    pub async fn is_kept(&self, task_id: &str) -> Result<bool, TaskError> {
        match self {
            Self::Sqlite(store) => store.is_kept(task_id).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.is_kept(task_id).await,
        }
    }

    pub async fn create(
        &self,
        draft: TaskDraft,
        history: Option<&[(i64, TaskHistoryEvent)]>,
        arrival: &[TaskHistoryEvent],
    ) -> Result<Task, TaskError> {
        match self {
            Self::Sqlite(store) => store.create(draft, history, arrival).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.create(draft, history, arrival).await,
        }
    }

    // An intake with a durable delivery identity: the same id and the same request is
    // the same committed task, on whichever store is selected.
    pub async fn admit(
        &self,
        draft: TaskDraft,
        delivery: &Delivery,
    ) -> Result<IntakeReceipt, TaskError> {
        match self {
            Self::Sqlite(store) => store.admit(draft, delivery).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.admit(draft, delivery).await,
        }
    }

    pub async fn events(&self, task_id: &str) -> Result<Vec<(i64, TaskHistoryEvent)>, TaskError> {
        match self {
            Self::Sqlite(store) => store.events(task_id).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.events(task_id).await,
        }
    }

    pub async fn append_events(
        &self,
        task_id: &str,
        events: &[TaskHistoryEvent],
    ) -> Result<Task, TaskError> {
        match self {
            Self::Sqlite(store) => store.append_events(task_id, events).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.append_events(task_id, events).await,
        }
    }

    pub async fn record_run_start(
        &self,
        task_id: &str,
        turn_id: &str,
        sandbox_id: &str,
        execution_mode: TaskExecutionMode,
        answering_thread_id: Option<String>,
    ) -> Result<RunStart, TaskError> {
        match self {
            Self::Sqlite(store) => {
                store
                    .record_run_start(
                        task_id,
                        turn_id,
                        sandbox_id,
                        execution_mode,
                        answering_thread_id,
                    )
                    .await
            }
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => {
                state
                    .record_run_start(
                        task_id,
                        turn_id,
                        sandbox_id,
                        execution_mode,
                        answering_thread_id,
                    )
                    .await
            }
        }
    }

    pub async fn record_run_outcome(
        &self,
        task_id: &str,
        turn_id: &str,
        events: &[TaskHistoryEvent],
    ) -> Result<Option<Task>, TaskError> {
        match self {
            Self::Sqlite(store) => store.record_run_outcome(task_id, turn_id, events).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.record_run_outcome(task_id, turn_id, events).await,
        }
    }

    pub async fn run_can_settle(&self, task_id: &str, turn_id: &str) -> Result<bool, TaskError> {
        match self {
            Self::Sqlite(store) => store.run_can_settle(task_id, turn_id).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.run_can_settle(task_id, turn_id).await,
        }
    }

    pub async fn claim_start(
        &self,
        task_id: &str,
        claim_id: &str,
        owner: &str,
    ) -> Result<Option<Task>, TaskError> {
        match self {
            Self::Sqlite(store) => store.claim_start(task_id, claim_id, owner).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.claim_start(task_id, claim_id, owner).await,
        }
    }

    pub async fn relinquish_start(
        &self,
        task_id: &str,
        claim_id: &str,
    ) -> Result<Option<Task>, TaskError> {
        match self {
            Self::Sqlite(store) => store.relinquish_start(task_id, claim_id).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.relinquish_start(task_id, claim_id).await,
        }
    }

    pub async fn remove(&self, task_id: &str) -> Result<(), TaskError> {
        match self {
            Self::Sqlite(store) => store.remove(task_id).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.remove(task_id).await,
        }
    }

    pub async fn threads(&self, task_id: &str) -> Result<Vec<Thread>, TaskError> {
        match self {
            Self::Sqlite(store) => store.threads(task_id).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.threads(task_id).await,
        }
    }

    // Everything below is resident work the one-shot journey does not call. An
    // external store answers it by naming the operation, before it can change a task
    // or release a workspace.
    pub async fn list_pull_request_watches(&self) -> Result<Vec<Task>, TaskError> {
        match self {
            Self::Sqlite(store) => store.list_pull_request_watches().await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.unsupported("list_pull_request_watches"),
        }
    }

    pub async fn task_for_thread(
        &self,
        task_id: &str,
        thread_id: &str,
    ) -> Result<Option<Task>, TaskError> {
        match self {
            Self::Sqlite(store) => store.task_for_thread(task_id, thread_id).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.unsupported("task_for_thread"),
        }
    }

    pub async fn request_control(
        &self,
        task_id: &str,
        requested_mode: TaskExecutionMode,
        turn_id: &str,
    ) -> Result<Task, TaskError> {
        match self {
            Self::Sqlite(store) => {
                store
                    .request_control(task_id, requested_mode, turn_id)
                    .await
            }
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.unsupported("request_control"),
        }
    }

    pub async fn relinquish(
        &self,
        task_id: &str,
        transfer_id: &str,
        recipient: &str,
    ) -> Result<(), TaskError> {
        match self {
            Self::Sqlite(store) => store.relinquish(task_id, transfer_id, recipient).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.unsupported("relinquish"),
        }
    }

    pub async fn record_pull_request_look(
        &self,
        task_id: &str,
        decide: impl FnOnce(&Task, &[(i64, TaskHistoryEvent)]) -> Vec<TaskHistoryEvent>,
    ) -> Result<Option<Task>, TaskError> {
        match self {
            Self::Sqlite(store) => store.record_pull_request_look(task_id, decide).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.unsupported("record_pull_request_look"),
        }
    }

    pub async fn payloads(&self) -> Result<Vec<String>, TaskError> {
        match self {
            Self::Sqlite(store) => store.payloads().await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.unsupported("payloads"),
        }
    }

    pub async fn begin_transfer(
        &self,
        task_id: &str,
        transfer_id: &str,
        peer: &str,
    ) -> Result<TransferStaging, TaskError> {
        match self {
            Self::Sqlite(store) => store.begin_transfer(task_id, transfer_id, peer).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.unsupported("begin_transfer"),
        }
    }

    pub async fn express_operator_input(
        &self,
        task_id: &str,
        body: String,
    ) -> Result<Task, TaskError> {
        match self {
            Self::Sqlite(store) => store.express_operator_input(task_id, body).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.unsupported("express_operator_input"),
        }
    }

    pub async fn express_operator_input_as(
        &self,
        operator: &str,
        task_id: &str,
        body: String,
    ) -> Result<Task, TaskError> {
        match self {
            Self::Sqlite(store) => {
                store
                    .express_operator_input_as(operator, task_id, body)
                    .await
            }
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.unsupported("express_operator_input_as"),
        }
    }

    pub async fn unresolved_threads(&self, task_id: &str) -> Result<Vec<Thread>, TaskError> {
        match self {
            Self::Sqlite(store) => store.unresolved_threads(task_id).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.unresolved_threads(task_id).await,
        }
    }

    pub async fn thread(
        &self,
        task_id: &str,
        thread_id: &str,
    ) -> Result<Option<Thread>, TaskError> {
        match self {
            Self::Sqlite(store) => store.thread(task_id, thread_id).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.thread(task_id, thread_id).await,
        }
    }

    pub async fn message_thread(
        &self,
        task_id: &str,
        thread_id: &str,
        body: &str,
    ) -> Result<Task, TaskError> {
        match self {
            Self::Sqlite(store) => store.message_thread(task_id, thread_id, body).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.message_thread(task_id, thread_id, body).await,
        }
    }

    pub async fn record_plan(
        &self,
        task_id: &str,
        steps: Vec<TaskPlanStep>,
    ) -> Result<Task, TaskError> {
        match self {
            Self::Sqlite(store) => store.record_plan(task_id, steps).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.unsupported("record_plan"),
        }
    }

    pub async fn reply_in_thread(
        &self,
        task_id: &str,
        thread_id: &str,
        body: &str,
    ) -> Result<Task, TaskError> {
        match self {
            Self::Sqlite(store) => store.reply_in_thread(task_id, thread_id, body).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.unsupported("reply_in_thread"),
        }
    }

    pub async fn reply_in_thread_as(
        &self,
        operator: &str,
        task_id: &str,
        thread_id: &str,
        body: &str,
    ) -> Result<ReplyReceipt, TaskError> {
        match self {
            Self::Sqlite(store) => {
                store
                    .reply_in_thread_as(operator, task_id, thread_id, body)
                    .await
            }
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.unsupported("reply_in_thread_as"),
        }
    }

    pub async fn reply_in_thread_as_idempotently(
        &self,
        operator: &str,
        task_id: &str,
        thread_id: &str,
        body: &str,
        reply_id: &str,
    ) -> Result<ReplyReceipt, TaskError> {
        match self {
            Self::Sqlite(store) => {
                store
                    .reply_in_thread_as_idempotently(operator, task_id, thread_id, body, reply_id)
                    .await
            }
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.unsupported("reply_in_thread_as_idempotently"),
        }
    }

    pub async fn resolve_thread(
        &self,
        task_id: &str,
        thread_id: &str,
        by: ThreadAuthor,
        resolving_message_id: Option<String>,
    ) -> Result<Task, TaskError> {
        match self {
            Self::Sqlite(store) => {
                store
                    .resolve_thread(task_id, thread_id, by, resolving_message_id)
                    .await
            }
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => {
                state
                    .resolve_thread(task_id, thread_id, by, resolving_message_id)
                    .await
            }
        }
    }

    pub async fn reopen_thread(
        &self,
        task_id: &str,
        thread_id: &str,
        by: ThreadAuthor,
    ) -> Result<Task, TaskError> {
        match self {
            Self::Sqlite(store) => store.reopen_thread(task_id, thread_id, by).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.reopen_thread(task_id, thread_id, by).await,
        }
    }

    pub async fn open_thread(
        &self,
        task_id: &str,
        kind: ThreadKind,
        title: &str,
        body: &str,
        proposal: Option<ProjectProposal>,
    ) -> Result<(Task, String), TaskError> {
        match self {
            Self::Sqlite(store) => {
                store
                    .open_thread(task_id, kind, title, body, proposal)
                    .await
            }
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => {
                state
                    .open_thread(task_id, kind, title, body, proposal)
                    .await
            }
        }
    }

    pub async fn accept_review(&self, task_id: &str, thread_id: &str) -> Result<Task, TaskError> {
        match self {
            Self::Sqlite(store) => store.accept_review(task_id, thread_id).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.unsupported("accept_review"),
        }
    }

    pub async fn link_pull_request(
        &self,
        task_id: &str,
        pull_request: &PullRequest,
    ) -> Result<(Task, bool), TaskError> {
        match self {
            Self::Sqlite(store) => store.link_pull_request(task_id, pull_request).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.unsupported("link_pull_request"),
        }
    }

    pub async fn record_pull_request_observations(
        &self,
        task_id: &str,
        observations: &[PullRequestObservation],
    ) -> Result<(Task, bool), TaskError> {
        match self {
            Self::Sqlite(store) => {
                store
                    .record_pull_request_observations(task_id, observations)
                    .await
            }
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.unsupported("record_pull_request_observations"),
        }
    }

    pub async fn project_memory_state(
        &self,
        project_id: &str,
    ) -> Result<Vec<ProjectMemoryFile>, TaskError> {
        match self {
            Self::Sqlite(store) => store.project_memory_state(project_id).await,
            #[cfg(feature = "postgres")]
            Self::Postgres(state) => state.unsupported("project_memory_state"),
        }
    }
}
