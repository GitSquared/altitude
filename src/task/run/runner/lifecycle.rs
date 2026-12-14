use std::sync::atomic::Ordering;

use crate::task::should_suspend;

use crate::{
    agent::AgentKind,
    config::InstallationIdentity,
    isolation::IsolationEngine,
    project::Project,
    task::{
        Task, TaskExecutionPauseReason, TaskExecutionStatus, TaskHistoryEvent, TaskRecorderError,
    },
    tracker::{DelegatedDiscussion, IssueCopy, TrackerStatus},
};

use super::{TaskExecutionUpdate, TaskRunner};

impl<E> TaskRunner<E>
where
    E: IsolationEngine + Clone + 'static,
{
    pub fn create(
        &self,
        prompt: String,
        project: Project,
        agent: AgentKind,
        requester: Option<InstallationIdentity>,
    ) {
        tracing::info!(agent = %agent, project = %project.name, "creating task");
        let runner = self.clone();
        tokio::spawn(async move {
            let task = match runner
                .recorder
                .create(prompt, project, agent, requester)
                .await
            {
                Ok(task) => task,
                Err(error) => {
                    let _ = runner.events.send(TaskExecutionUpdate::Created(Err(error)));
                    return;
                }
            };
            let _ = runner
                .events
                .send(TaskExecutionUpdate::Created(Ok(task.clone())));
            // A new task is not started here: it waits for a slot like everything
            // else, so a burst of them queues instead of all running at once.
            runner.admit();
        });
    }

    pub fn create_from_issue(&self, issue: IssueCopy, project: Project, agent: AgentKind) {
        tracing::info!(issue = %issue.issue.reference.identifier, "creating task from issue");
        let runner = self.clone();
        tokio::spawn(async move {
            let task = match runner
                .recorder
                .create_from_issue(issue, project, agent)
                .await
            {
                Ok(task) => task,
                Err(error) => {
                    let _ = runner.events.send(TaskExecutionUpdate::Created(Err(error)));
                    return;
                }
            };
            let _ = runner.events.send(TaskExecutionUpdate::Created(Ok(task)));
            runner.admit();
        });
    }

    pub fn reply_thread(&self, task_id: String, thread_id: String, body: String) {
        let runner = self.clone();
        tokio::spawn(async move {
            match runner
                .recorder
                .reply_in_thread(&task_id, &thread_id, body)
                .await
            {
                Ok(()) => runner.admit(),
                Err(error) => runner.thread_action_failed(error),
            }
        });
    }

    pub fn settle_thread(&self, task_id: String, thread_id: String, body: String) {
        let runner = self.clone();
        tokio::spawn(async move {
            if let Err(error) = runner
                .recorder
                .reply_in_thread(&task_id, &thread_id, body)
                .await
            {
                runner.thread_action_failed(error);
                return;
            }
            if let Err(error) = runner.recorder.resolve_thread(&task_id, &thread_id).await {
                runner.thread_action_failed(error);
                return;
            }
            runner.admit();
        });
    }

    fn thread_action_failed(&self, error: TaskRecorderError) {
        tracing::warn!(%error, "could not record what the operator did in a thread");
        let _ = self
            .events
            .send(TaskExecutionUpdate::ThreadActionFailed(error));
    }

    pub(super) fn detach_task(&self, task_id: &str) {
        self.terminal_output
            .lock()
            .expect("terminal output lock poisoned")
            .remove(task_id);
        self.runs
            .lock()
            .expect("task run lock poisoned")
            .remove(task_id);
        self.control_requests
            .lock()
            .expect("task control request lock poisoned")
            .remove(task_id);
    }

    pub fn remove(&self, task: Task) {
        let runner = self.clone();
        tokio::spawn(async move {
            let id = task.id.clone();
            let result = runner.remove_and_wait(task).await;
            if let Err(error) = result {
                let _ = runner
                    .events
                    .send(TaskExecutionUpdate::Removed(id, Err(error)));
            }
        });
    }

    pub async fn remove_and_wait(&self, task: Task) -> Result<(), TaskRecorderError> {
        self.detach_task(&task.id);
        let id = task.id.clone();
        self.recorder.remove(task).await?;
        let _ = self.events.send(TaskExecutionUpdate::Removed(id, Ok(())));
        Ok(())
    }

    pub async fn suspend(
        &self,
        task: Task,
        reason: TaskExecutionPauseReason,
    ) -> Result<(), TaskRecorderError> {
        self.mark_suspending(&task.id);
        for result in self.recorder.suspend_all(vec![task], reason).await {
            result?;
        }
        Ok(())
    }

    pub async fn suspend_all(&self) -> Result<(), TaskRecorderError> {
        self.admission_enabled.store(false, Ordering::Release);
        // Wait for any claim already in flight before inspecting the tasks to park: a
        // claim that lands after the list is a start the stop would leave behind.
        drop(self.admitting.write().await);
        let tasks = self.list().await?;
        // The flag lives on the run it describes, so a task suspended now and
        // resumed later does not carry a stale reason for its next ending.
        for task in tasks.iter().filter(|task| should_suspend(task)) {
            self.mark_suspending(&task.id);
        }
        // Every task is attempted even when one cannot be stopped: most of the
        // work suspended is better than none, and the first failure is reported
        // once the rest have had their turn.
        let mut first_error = None;
        for result in self
            .recorder
            .suspend_all(tasks, TaskExecutionPauseReason::ApplicationShutdown)
            .await
        {
            if let Err(error) = result {
                tracing::error!(%error, "a task could not be suspended");
                first_error.get_or_insert(error);
            }
        }
        // The scheduler owns no task, but it does own the sandboxes it observes
        // through; they are this host's to dispose of like any task sandbox.
        self.watchers.shutdown().await;
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    pub async fn record_status(
        &self,
        task_id: &str,
        status: TrackerStatus,
    ) -> Result<(), TaskRecorderError> {
        let events = self.recorder.events(task_id).await?;
        self.recorder
            .record(
                task_id,
                &[TaskHistoryEvent::TrackerSynced {
                    event_count: events.len(),
                    status: Some(status),
                }],
            )
            .await
            .map(|_| ())
    }

    // The tracker is where the operator said this work is over, which is the same
    // ending accepting it in altitude would be: the task is done, not paused with a
    // reason someone has to interpret later.
    pub async fn complete_task(&self, task_id: &str) -> Result<(), TaskRecorderError> {
        let Some(task) = self
            .list()
            .await?
            .into_iter()
            .find(|task| task.id == task_id)
        else {
            return Ok(());
        };
        if task.facts.execution_status == TaskExecutionStatus::Completed {
            return Ok(());
        }
        self.recorder.release_resources(&task).await?;
        let task = self
            .recorder
            .record(
                &task.id,
                &[TaskHistoryEvent::TaskCompleted {
                    execution_status: TaskExecutionStatus::Completed,
                }],
            )
            .await?;
        tracing::debug!(task = %task.id, "a task ended in the tracker");
        let _ = self
            .events
            .send(TaskExecutionUpdate::Finished(task.id.clone(), Ok(task)));
        Ok(())
    }

    pub async fn stop(
        &self,
        task: Task,
        reason: TaskExecutionPauseReason,
    ) -> Result<(), TaskRecorderError> {
        if task.facts.execution_pause_reason.as_ref() == Some(&reason) {
            return Ok(());
        }
        if should_suspend(&task) {
            self.suspend(task, reason).await?;
            return Ok(());
        }
        if reason.is_out_of_play() {
            return self.recorder.retire(&task, reason).await;
        }
        self.recorder
            .record(
                &task.id,
                &[TaskHistoryEvent::ExecutionPaused {
                    execution_status: TaskExecutionStatus::Paused,
                    has_sandbox: task.facts.has_sandbox,
                    has_capsule: task.facts.has_capsule,
                    execution_pause_reason: reason,
                    capsule_path: task.facts.capsule_path.clone().unwrap_or_default(),
                }],
            )
            .await?;
        Ok(())
    }

    pub async fn relinquish(
        &self,
        task: Task,
        transfer_id: &str,
        recipient: &str,
    ) -> Result<(), TaskRecorderError> {
        self.recorder
            .store
            .relinquish(&task.id, transfer_id, recipient)
            .await
            .map_err(TaskRecorderError::Task)?;
        if let Err(error) = self.recorder.release_resources(&task).await {
            tracing::warn!(task = %task.id, %error, "transferred task storage needs cleanup");
        }
        let _ = self
            .events
            .send(TaskExecutionUpdate::Removed(task.id, Ok(())));
        Ok(())
    }

    pub async fn create_issue_for_operator(
        &self,
        issue: IssueCopy,
        project: Project,
        agent: AgentKind,
        operator: InstallationIdentity,
        delegation: Option<String>,
    ) -> Result<Task, TaskRecorderError> {
        let task = self
            .recorder
            .create_from_issue_bound(issue, project, agent, Some(operator), delegation)
            .await?;
        let _ = self
            .events
            .send(TaskExecutionUpdate::Created(Ok(task.clone())));
        self.admit();
        Ok(task)
    }

    pub async fn create_discussion_for_operator(
        &self,
        discussion: DelegatedDiscussion,
        project: Project,
        agent: AgentKind,
        operator: InstallationIdentity,
    ) -> Result<Task, TaskRecorderError> {
        let task = self
            .recorder
            .create_from_discussion_bound(discussion, project, agent, operator)
            .await?;
        let _ = self
            .events
            .send(TaskExecutionUpdate::Created(Ok(task.clone())));
        self.admit();
        Ok(task)
    }

    // The newest task on an issue that is still in play, which is the one the issue
    // is being worked on by. Every condition is asked of the same task: the list is
    // ordered by whatever moved last, so a task on another issue answering "which
    // task is this issue's" is the bug this shape had — a mention, a comment and a
    // reply all found nothing to wake whenever a more recent task was running.
    pub async fn work_for_issue(
        &self,
        issue_id: &str,
        delegations: &[&str],
    ) -> Result<Option<Task>, TaskRecorderError> {
        Ok(self.list().await?.into_iter().find(|task| {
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
                        .is_some_and(|held| delegations.contains(&held)))
        }))
    }
}
