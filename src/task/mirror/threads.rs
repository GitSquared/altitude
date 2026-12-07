use crate::isolation::IsolationEngine;
use crate::task::Cue;
use crate::task::store::ReplyOutcome;
use uuid::Uuid;

use crate::task::{
    Task, TaskError, TaskExecutionPauseReason, TaskExecutionStatus, TaskHistoryEvent, TaskInput,
    TaskInputAuthor, TaskInputSource, TaskRecorder, TaskRecorderError, Thread, ThreadAuthor,
};

impl<E> TaskRecorder<E>
where
    E: IsolationEngine + Clone + 'static,
{
    pub async fn task_for_thread(
        &self,
        task_id: &str,
        thread_id: &str,
    ) -> Result<Option<Task>, TaskRecorderError> {
        self.store
            .task_for_thread(task_id, thread_id)
            .await
            .map_err(TaskRecorderError::Task)
    }

    pub async fn express_input(
        &self,
        task_id: &str,
        body: String,
    ) -> Result<(), TaskRecorderError> {
        self.store
            .express_operator_input(task_id, body)
            .await
            .map_err(TaskRecorderError::Task)?;
        Ok(())
    }

    // The same message from a transport that already says who is asking: the store
    // proves the task is still kept and theirs in the transaction that records it.
    pub async fn express_input_as(
        &self,
        operator: &str,
        task_id: &str,
        body: String,
        delivery_id: Option<&str>,
    ) -> Result<(), TaskRecorderError> {
        self.store
            .express_operator_input_as(operator, task_id, body, delivery_id)
            .await
            .map_err(TaskRecorderError::Task)?;
        Ok(())
    }

    // A reaction is not an instruction: it is read by a run that is already going, and a
    // task that is not working has not asked for a sandbox to be built so it can hear
    // about an emoji. Nothing is said in the thread either, because an operator's message
    // there is their answer and this is not one.
    pub async fn note_operator_reaction(
        &self,
        task_id: &str,
        note: String,
    ) -> Result<(), TaskRecorderError> {
        let task = self
            .store
            .get(task_id)
            .await
            .map_err(TaskRecorderError::Task)?
            .ok_or(TaskRecorderError::Task(TaskError::OperationRejected(
                "this task is no longer in play",
            )))?;
        if !matches!(
            task.facts.execution_status,
            TaskExecutionStatus::Running | TaskExecutionStatus::Pending
        ) {
            return Ok(());
        }
        let input = TaskInput {
            id: uuid::Uuid::new_v4().to_string(),
            at_ms: chrono::Utc::now().timestamp_millis(),
            author: TaskInputAuthor::Operator {
                id: task.facts.operator_id.clone().unwrap_or_default(),
                label: task.facts.operator_label.clone().unwrap_or_default(),
            },
            source: TaskInputSource::Reaction,
            body: note,
            external_id: None,
        };
        self.record(
            &task.id,
            &[TaskHistoryEvent::Steer {
                cue: Cue::Input { input },
            }],
        )
        .await?;
        Ok(())
    }

    pub async fn unresolved_threads(
        &self,
        task_id: &str,
    ) -> Result<Vec<Thread>, TaskRecorderError> {
        self.store
            .unresolved_threads(task_id)
            .await
            .map_err(TaskRecorderError::Task)
    }

    pub async fn threads(&self, task_id: &str) -> Result<Vec<Thread>, TaskRecorderError> {
        self.store
            .threads(task_id)
            .await
            .map_err(TaskRecorderError::Task)
    }

    pub async fn resolve_thread(
        &self,
        task_id: &str,
        thread_id: &str,
    ) -> Result<Task, TaskRecorderError> {
        self.store
            .resolve_thread(task_id, thread_id, ThreadAuthor::Operator, None)
            .await
            .map_err(TaskRecorderError::Task)
    }

    pub async fn reopen_thread(
        &self,
        task_id: &str,
        thread_id: &str,
    ) -> Result<Task, TaskRecorderError> {
        self.store
            .reopen_thread(task_id, thread_id, ThreadAuthor::Operator)
            .await
            .map_err(TaskRecorderError::Task)
    }

    // Resolving a thread is the operator's word like any other, and a word wakes the
    // task it was waiting on: leaving a task paused behind a question nobody is asking
    // any more is the same silence as a question that was never heard.
    pub async fn resolve_and_resume(
        &self,
        task_id: &str,
        thread_id: &str,
    ) -> Result<(), TaskRecorderError> {
        let thread = self
            .store
            .thread(task_id, thread_id)
            .await
            .map_err(TaskRecorderError::Task)?;
        let task = self.resolve_thread(task_id, thread_id).await?;
        let was_waiting = thread.as_ref().is_some_and(Thread::waits_on_operator);
        if !was_waiting
            || task.facts.waits_on_operator()
            || task.facts.accepted
            || task.facts.execution_pause_reason != Some(TaskExecutionPauseReason::AwaitingOperator)
        {
            return Ok(());
        }
        let title = thread.map(|thread| thread.title).unwrap_or_default();
        let prompt = format!(
            "The operator resolved the thread \"{title}\", so it needs nothing more from them. Read the task, carry on with the work, and say what you are doing in the thread if it is still worth saying."
        );
        self.queue_turn(&task, prompt).await
    }

    // The turn reads the whole task and the thread; it does not receive a
    // pre-digested command.
    pub async fn reply_in_thread(
        &self,
        task_id: &str,
        thread_id: &str,
        reply: String,
    ) -> Result<(), TaskRecorderError> {
        self.store
            .reply_in_thread(task_id, thread_id, &reply)
            .await
            .map_err(TaskRecorderError::Task)?;
        Ok(())
    }

    // The same reply from a transport that already says who is asking: the store
    // proves the task is still kept and theirs in the transaction that records it. A
    // caller-owned id makes a retry of the same reply land once; absent, a fresh id is
    // minted and the behaviour is what it was.
    pub async fn reply_in_thread_as(
        &self,
        operator: &str,
        task_id: &str,
        thread_id: &str,
        reply: String,
        reply_id: Option<String>,
    ) -> Result<(), TaskRecorderError> {
        let reply_id = reply_id.unwrap_or_else(|| Uuid::new_v4().to_string());
        let reason = match self
            .store
            .reply(operator, task_id, thread_id, &reply_id, &reply)
            .await
            .map_err(TaskRecorderError::Task)?
        {
            ReplyOutcome::Recorded(_) => return Ok(()),
            ReplyOutcome::Refused(reason) => reason,
            ReplyOutcome::Contended => {
                "the task changed while the reply was being recorded; retry with the same reply id"
            }
            ReplyOutcome::Missing => "this task is not active under your identity",
        };
        Err(TaskRecorderError::Task(TaskError::OperationRejected(
            reason,
        )))
    }

    // Every way a person or a pull request puts a task back to work ends here: the
    // task is queued with what woke it, and admission decides when the machine has
    // room for its sandbox. A wake is never the thing that makes a sandbox.
    async fn queue_turn(&self, task: &Task, prompt: String) -> Result<(), TaskRecorderError> {
        self.record(
            &task.id,
            &[TaskHistoryEvent::ExecutionQueued {
                execution_status: TaskExecutionStatus::Pending,
                opening: Some(prompt),
            }],
        )
        .await?;
        Ok(())
    }

    pub async fn accept_review(
        &self,
        task_id: &str,
        thread_id: &str,
    ) -> Result<Task, TaskRecorderError> {
        let _cleanup = self.review_cleanup.lock().await;
        let task = match self.store.accept_review(task_id, thread_id).await {
            Ok(task) => task,
            Err(error) => {
                let existing = self
                    .store
                    .task_for_thread(task_id, thread_id)
                    .await
                    .map_err(TaskRecorderError::Task)?;
                let Some(task) = existing else {
                    return Err(TaskRecorderError::Task(error));
                };
                let events = self.events(&task.id).await?;
                if !events.iter().any(|(_, event)| {
                    matches!(event, TaskHistoryEvent::ReviewAccepted { thread_id: confirmed } if confirmed == thread_id)
                }) {
                    return Err(TaskRecorderError::Task(error));
                }
                if review_is_completed(&events) {
                    return Ok(task);
                }
                task
            }
        };
        self.finish_review_cleanup(&task).await
    }

    pub(crate) async fn recover_accepted_review(
        &self,
        task_id: &str,
    ) -> Result<Option<Task>, TaskRecorderError> {
        let _cleanup = self.review_cleanup.lock().await;
        if !self
            .store
            .is_kept(task_id)
            .await
            .map_err(TaskRecorderError::Task)?
        {
            return Ok(None);
        }
        let events = self.events(task_id).await?;
        if review_is_completed(&events)
            || !events
                .iter()
                .any(|(_, event)| matches!(event, TaskHistoryEvent::ReviewAccepted { .. }))
        {
            return Ok(None);
        }
        let task = self.task(task_id).await?.ok_or(TaskRecorderError::Task(
            TaskError::OperationRejected("the accepted task is missing"),
        ))?;
        self.finish_review_cleanup(&task).await.map(Some)
    }

    async fn finish_review_cleanup(&self, task: &Task) -> Result<Task, TaskRecorderError> {
        if task.facts.launching_sandbox_id.is_some() || task.facts.releasing_sandbox_id.is_some() {
            return Err(TaskRecorderError::SandboxUnreachable {
                task_id: task.id.clone(),
            });
        }
        let task = self.release_resources(task).await?;
        self.record(
            &task.id,
            &[TaskHistoryEvent::TaskCompleted {
                execution_status: TaskExecutionStatus::Completed,
            }],
        )
        .await
    }
}

fn review_is_completed(events: &[(i64, TaskHistoryEvent)]) -> bool {
    events
        .iter()
        .any(|(_, event)| matches!(event, TaskHistoryEvent::TaskCompleted { .. }))
}
