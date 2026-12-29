// The reporting pass's host: the same `DelegatedWork` surface `OwnTasks` serves a
// resident, backed by the native task store rather than a running sandbox engine.
// A cold coordinator has no runner and no isolation: it reads tasks out of
// `TaskState`, writes the few events a report or a reply needs by appending them
// itself, and has no queue, no in-memory activity and no link. Everything the
// tracker asks of a host that is only about the record is here; the two operations
// that start work are the intake's on this path, so they refuse rather than
// silently founding a task no delegation asked for.

use std::collections::HashMap;

use crate::agent::Activity;
use crate::remote::{StartFuture, StartRefusal};
use crate::task::store::AcceptOutcome;
use crate::task::{
    Cue, QueuePlace, Task, TaskExecutionPauseReason, TaskExecutionStatus, TaskHistoryEvent,
    TaskInput, TaskInputAuthor, TaskInputSource, TaskState, Thread, ThreadAuthor,
};
use crate::tracker::{
    BoundTask, DelegatedDiscussion, DelegatedWork, DelegatedWorkFuture, IssueCopy, TrackerStatus,
};
use crate::vcs::now_ms;
use iroh::EndpointId;

pub(crate) struct StoreWork {
    state: TaskState,
}

impl StoreWork {
    pub(crate) fn new(state: TaskState) -> Self {
        Self { state }
    }
}

fn bound_of(task: Task) -> Option<BoundTask> {
    // Only a task still in play has anything to report. One that ended has told its
    // story, and adopting it again replays an acceptance the operator moved past.
    if !matches!(
        task.facts.execution_status,
        TaskExecutionStatus::Pending | TaskExecutionStatus::Running | TaskExecutionStatus::Paused
    ) {
        return None;
    }
    // Paused is not the same as in play: a task the tracker ended or a delegation
    // withdrew is a record, and its issue's next work is a new delegation's.
    if task
        .facts
        .execution_pause_reason
        .as_ref()
        .is_some_and(TaskExecutionPauseReason::is_out_of_play)
    {
        return None;
    }
    if task.facts.tracker_issue.is_none() && task.facts.tracker_delegation.is_none() {
        return None;
    }
    let owner = task.operator_id()?.to_owned();
    Some(BoundTask {
        task_id: task.id.clone(),
        owner,
        issue: task.facts.tracker_issue.clone(),
        delegation: task.facts.tracker_delegation.clone(),
        session_agent: task.session_agent(),
        status: task.facts.execution_status,
        accepted: task.facts.accepted,
        pause_reason: task.facts.execution_pause_reason.clone(),
        ask: task.facts.leading_thread.as_ref().map(|thread| thread.kind),
    })
}

impl DelegatedWork for StoreWork {
    fn start_issue(
        &self,
        _peer: EndpointId,
        _issue: IssueCopy,
        _label: String,
        _delegation: Option<String>,
    ) -> StartFuture<'_, String> {
        Box::pin(async {
            Err(StartRefusal::Unavailable {
                reason: "a cold coordinator starts delegated work through the Linear intake, \
                         not the reporting pass"
                    .to_owned(),
            })
        })
    }

    fn start_discussion(
        &self,
        _peer: EndpointId,
        _discussion: DelegatedDiscussion,
        _label: String,
    ) -> StartFuture<'_, String> {
        Box::pin(async {
            Err(StartRefusal::Unavailable {
                reason: "a cold coordinator starts delegated work through the Linear intake, \
                         not the reporting pass"
                    .to_owned(),
            })
        })
    }

    fn stop(
        &self,
        task_id: String,
        reason: TaskExecutionPauseReason,
    ) -> DelegatedWorkFuture<'_, ()> {
        Box::pin(async move {
            let Some(task) = self.state.get(&task_id).await.map_err(|e| e.to_string())? else {
                return Ok(());
            };
            if task.facts.execution_pause_reason.as_ref() == Some(&reason) {
                return Ok(());
            }
            // A task that failed keeps its failure: the resident's retire preserves it,
            // and a pause would replace the one thing the operator reads with a reason
            // that is not why the work stopped.
            if task.facts.execution_status == TaskExecutionStatus::Failed {
                return Ok(());
            }
            // A task with a sandbox or a capsule is one a resident owns; a cold
            // coordinator cannot release it and must not pretend it did. It records
            // the pause and leaves the obligation to the machine that can settle it.
            if task.facts.has_sandbox || task.facts.has_capsule {
                tracing::warn!(
                    task = %task_id,
                    "a cold coordinator is stopping a task that still holds a sandbox or capsule"
                );
            }
            let has_capsule = task.facts.has_capsule;
            self.state
                .append_events(
                    &task_id,
                    &[TaskHistoryEvent::ExecutionPaused {
                        execution_status: TaskExecutionStatus::Paused,
                        has_sandbox: task.facts.has_sandbox,
                        has_capsule,
                        execution_pause_reason: reason,
                        capsule_path: if has_capsule {
                            task.facts.capsule_path.clone().unwrap_or_default()
                        } else {
                            String::new()
                        },
                    }],
                )
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }

    fn complete(&self, task_id: String) -> DelegatedWorkFuture<'_, ()> {
        Box::pin(async move {
            let Some(task) = self.state.get(&task_id).await.map_err(|e| e.to_string())? else {
                return Ok(());
            };
            if task.facts.execution_status == TaskExecutionStatus::Completed {
                return Ok(());
            }
            self.state
                .append_events(
                    &task_id,
                    &[TaskHistoryEvent::TaskCompleted {
                        execution_status: TaskExecutionStatus::Completed,
                    }],
                )
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }

    fn record_status(&self, task_id: String, status: TrackerStatus) -> DelegatedWorkFuture<'_, ()> {
        Box::pin(async move {
            let count = self
                .state
                .events(&task_id)
                .await
                .map_err(|e| e.to_string())?
                .len();
            self.state
                .append_events(
                    &task_id,
                    &[TaskHistoryEvent::TrackerSynced {
                        event_count: count,
                        status: Some(status),
                    }],
                )
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }

    fn threads(&self, task_id: String) -> DelegatedWorkFuture<'_, Vec<Thread>> {
        Box::pin(async move {
            self.state
                .threads(&task_id)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn resolve_thread(&self, task_id: String, thread_id: String) -> DelegatedWorkFuture<'_, ()> {
        Box::pin(async move {
            self.state
                .resolve_thread(&task_id, &thread_id, ThreadAuthor::Operator, None)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }

    fn reopen_thread(&self, task_id: String, thread_id: String) -> DelegatedWorkFuture<'_, ()> {
        Box::pin(async move {
            self.state
                .reopen_thread(&task_id, &thread_id, ThreadAuthor::Operator)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }

    fn events(&self, task_id: String) -> DelegatedWorkFuture<'_, Vec<(i64, TaskHistoryEvent)>> {
        Box::pin(async move { self.state.events(&task_id).await.map_err(|e| e.to_string()) })
    }

    fn steer(
        &self,
        owner: String,
        task_id: String,
        message: String,
        delivery_id: Option<String>,
    ) -> DelegatedWorkFuture<'_, ()> {
        Box::pin(async move {
            self.state
                .express_operator_input_as(&owner, &task_id, message, delivery_id.as_deref())
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }

    fn reply(
        &self,
        owner: String,
        task_id: String,
        thread_id: String,
        answer: String,
        reply_id: Option<String>,
    ) -> DelegatedWorkFuture<'_, ()> {
        Box::pin(async move {
            // The provider's own id when it gave one, so a redelivery is the same
            // message; a caller with no durable id gets a fresh one, exactly as the
            // resident's convenience path does.
            let reply_id = reply_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            self.state
                .reply(&owner, &task_id, &thread_id, &reply_id, &answer)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }

    fn react(&self, task_id: String, note: String) -> DelegatedWorkFuture<'_, ()> {
        Box::pin(async move {
            let Some(task) = self.state.get(&task_id).await.map_err(|e| e.to_string())? else {
                return Ok(());
            };
            // A reaction is read by a run that is already going and starts none.
            if !matches!(
                task.facts.execution_status,
                TaskExecutionStatus::Running | TaskExecutionStatus::Pending
            ) {
                return Ok(());
            }
            let input = TaskInput {
                id: uuid::Uuid::new_v4().to_string(),
                at_ms: now_ms(),
                author: TaskInputAuthor::Operator {
                    id: task.facts.operator_id.clone().unwrap_or_default(),
                    label: task.facts.operator_label.clone().unwrap_or_default(),
                },
                source: TaskInputSource::Reaction,
                body: note,
                external_id: None,
            };
            self.state
                .append_events(
                    &task_id,
                    &[TaskHistoryEvent::Steer {
                        cue: Cue::Input { input },
                    }],
                )
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }

    fn accept(&self, task_id: String, thread_id: String) -> DelegatedWorkFuture<'_, ()> {
        Box::pin(async move {
            let Some(task) = self.state.get(&task_id).await.map_err(|e| e.to_string())? else {
                return Err("no such task in this task store".to_owned());
            };
            let Some(owner) = task.operator_id().map(str::to_owned) else {
                return Err("this task has no operator to accept its review".to_owned());
            };
            match self
                .state
                .accept_review_as(&owner, &task_id, &thread_id)
                .await
                .map_err(|e| e.to_string())?
            {
                AcceptOutcome::Accepted | AcceptOutcome::AlreadyAccepted => Ok(()),
                AcceptOutcome::Foreign => Err("the review belongs to another operator".to_owned()),
                AcceptOutcome::Refused => {
                    Err("the review is not the one waiting to be accepted".to_owned())
                }
                AcceptOutcome::Missing => Err("no such task in this task store".to_owned()),
                AcceptOutcome::Contended => {
                    Err("the task changed while the review was accepted; retry".to_owned())
                }
            }
        })
    }

    fn is_kept(&self, task_id: String) -> DelegatedWorkFuture<'_, bool> {
        Box::pin(async move {
            self.state
                .is_kept(&task_id)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn bound_tasks(&self) -> DelegatedWorkFuture<'_, Vec<BoundTask>> {
        Box::pin(async move {
            Ok(self
                .state
                .list()
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .filter_map(bound_of)
                .collect())
        })
    }

    fn delegation_of(&self, task_id: String) -> DelegatedWorkFuture<'_, Option<String>> {
        Box::pin(async move {
            Ok(self
                .state
                .get(&task_id)
                .await
                .map_err(|e| e.to_string())?
                .and_then(|task| task.facts.tracker_delegation.clone()))
        })
    }

    fn work_for_issue(
        &self,
        issue_id: String,
        delegations: Vec<String>,
    ) -> DelegatedWorkFuture<'_, Option<BoundTask>> {
        Box::pin(async move {
            Ok(self
                .state
                .list()
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .find(|task| {
                    task.facts
                        .tracker_issue
                        .as_ref()
                        .is_some_and(|bound| bound.id == issue_id || bound.identifier == issue_id)
                        && !task
                            .facts
                            .execution_pause_reason
                            .as_ref()
                            .is_some_and(TaskExecutionPauseReason::is_out_of_play)
                        && (delegations.is_empty()
                            || task
                                .facts
                                .tracker_delegation
                                .as_deref()
                                .is_some_and(|held| {
                                    delegations.iter().any(|wanted| wanted == held)
                                }))
                })
                .and_then(bound_of))
        })
    }

    fn session_agent(&self, task_id: String) -> DelegatedWorkFuture<'_, Option<String>> {
        Box::pin(async move {
            Ok(self
                .state
                .get(&task_id)
                .await
                .map_err(|e| e.to_string())?
                .and_then(|task| task.session_agent()))
        })
    }

    fn queue_places(&self) -> DelegatedWorkFuture<'_, HashMap<String, QueuePlace>> {
        // A cold invocation claims at most one task and holds no queue view: there is
        // nothing to tell an operator about where work stands behind it.
        Box::pin(async move { Ok(HashMap::new()) })
    }

    fn current_activity(&self, _task_id: String) -> DelegatedWorkFuture<'_, Option<Activity>> {
        // Activity is what a live run is saying; a cold boot was not there to hear it.
        Box::pin(async move { Ok(None) })
    }
}
