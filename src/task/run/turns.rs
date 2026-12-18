use super::suspension::Suspension;
use crate::{
    isolation::{
        CommandEvent, IsolationEngine, OutputStream, RunningCommand, Unwatched, guest_absolute,
        shell_quote, with_port_relay,
    },
    project::Project,
    vcs::{ProviderBatch, PullRequestObservation},
};
use std::time::Instant;
use uuid::Uuid;

use crate::{
    agent::AgentWindow,
    task::{
        IsolationError, Task, TaskError, TaskExecutionMode, TaskExecutionPauseReason,
        TaskExecutionStatus, TaskHistoryEvent, TaskRecorder, TaskRecorderError, ThreadAuthor,
        ThreadKind, Turn, TurnOutcome, run_ended,
    },
};

impl<E> TaskRecorder<E>
where
    E: IsolationEngine + Clone + 'static,
{
    pub async fn request_control(
        &self,
        task_id: &str,
        requested_mode: TaskExecutionMode,
        turn_id: &str,
    ) -> Result<Task, TaskRecorderError> {
        self.store
            .request_control(task_id, requested_mode, turn_id)
            .await
            .map_err(TaskRecorderError::Task)
    }
    pub async fn continue_autopilot(
        &self,
        task: Task,
    ) -> Result<(Task, Turn, RunningCommand), TaskRecorderError> {
        self.start_autopilot_turn(
            task,
            "Continue the task autonomously from the current state. You were resumed because nothing of yours is waiting on the operator: a message in a thread does not hand the work back. If the work is done, raise `in_review`; if you cannot go on without them, raise `blocked`. Otherwise carry on with the next step.",
            None,
        )
        .await
    }
    pub async fn resume_autopilot_after_operator(
        &self,
        task: Task,
    ) -> Result<(Task, Turn, RunningCommand), TaskRecorderError> {
        self.start_autopilot_turn(task, "The operator has returned control to altitude. Review the preceding conversation and current workspace state, then continue the task autonomously wherever the original intent reasonably permits. Do not wait for routine confirmation.", None).await
    }
    // A shell in the sandbox the operator is working in. It is not a run and it says
    // nothing in the task's history: the agent is at its prompt while this is open,
    // and what the operator types here is theirs to look at, not a task event.
    pub(crate) async fn start_task_shell(
        &self,
        task: &Task,
    ) -> Result<RunningCommand, TaskRecorderError> {
        let sandbox_id = task
            .facts
            .sandbox_id
            .clone()
            .ok_or(TaskRecorderError::Task(TaskError::MissingSandbox))?;
        let owner =
            task.operator_id()
                .ok_or(TaskRecorderError::Task(TaskError::OperationRejected(
                    "the task records no operator to open a shell for",
                )))?;
        let isolation = self
            .isolation
            .for_operator(owner)
            .map_err(TaskRecorderError::Isolation)?;
        // A debug shell belongs where the work is, and a login shell reads the
        // profile that put the toolchains on the path.
        let command = match task
            .project()
            .and_then(|project| project.checkout_path())
            .map(|checkout| guest_absolute(&checkout))
        {
            Some(Ok(checkout)) => format!("cd {} && exec bash -l", shell_quote(&checkout)),
            Some(Err(error)) => return Err(TaskRecorderError::Isolation(error)),
            None => "exec bash -l".to_owned(),
        };
        isolation
            .run_command(sandbox_id, command)
            .await
            .map_err(TaskRecorderError::Isolation)
    }

    pub(crate) async fn run_captured(
        &self,
        sandbox_id: &str,
        command: String,
    ) -> Result<String, TaskRecorderError> {
        let mut running = self
            .isolation
            .run_command(sandbox_id.to_owned(), command)
            .await
            .map_err(TaskRecorderError::Isolation)?;
        let mut output = String::new();
        // What it said when it failed is the only thing that explains why: a
        // provider that refuses without a reason leaves the operator guessing.
        let mut complaint = String::new();
        while let Some(event) = running.events.recv().await {
            match event {
                CommandEvent::Output {
                    stream: OutputStream::Stdout,
                    bytes,
                } => output.push_str(&String::from_utf8_lossy(&bytes)),
                CommandEvent::Output {
                    stream: OutputStream::Stderr,
                    bytes,
                } => complaint.push_str(&String::from_utf8_lossy(&bytes)),
                CommandEvent::Exited(0) => return Ok(output),
                CommandEvent::Exited(code) => {
                    let said = complaint.trim();
                    return Err(TaskRecorderError::Isolation(IsolationError::new(
                        if said.is_empty() {
                            format!("observation command exited with code {code}")
                        } else {
                            format!("observation command exited with code {code}: {said}")
                        },
                    )));
                }
                CommandEvent::Failed(error) => {
                    return Err(TaskRecorderError::Isolation(IsolationError::new(error)));
                }
            }
        }
        Err(TaskRecorderError::Isolation(IsolationError::new(
            "observation command closed without an exit status",
        )))
    }
    async fn pull_request_observations(&self, task: &Task) -> Vec<PullRequestObservation> {
        if !task.facts.has_sandbox || !task.has_open_pull_requests() {
            return Vec::new();
        }
        let Some(sandbox_id) = task.facts.sandbox_id.clone() else {
            return Vec::new();
        };
        let mut observations = Vec::new();
        for batch in ProviderBatch::of(&task.pull_requests) {
            let output = match self.run_captured(&sandbox_id, batch.command()).await {
                Ok(output) => output,
                Err(error) => {
                    tracing::warn!(task_id = %task.id, %error, "could not observe pull requests");
                    return Vec::new();
                }
            };
            match batch.observations(&output) {
                Some(read) => observations.extend(read),
                None => {
                    tracing::warn!(task_id = %task.id, "could not read pull request state");
                    return Vec::new();
                }
            }
        }
        observations
    }
    pub(crate) async fn refresh_pull_requests(&self, task: Task) -> Task {
        let observations = self.pull_request_observations(&task).await;
        if observations.is_empty() {
            return task;
        }
        match self
            .store
            .record_pull_request_observations(&task.id, &observations)
            .await
        {
            Ok((task, _)) => task,
            Err(error) => {
                tracing::warn!(%error, "could not record pull request observations");
                task
            }
        }
    }
    pub(crate) async fn start_autopilot_turn(
        &self,
        task: Task,
        prompt: &str,
        // The thread this turn answers, when the operator started it by
        // replying to one.
        answering: Option<String>,
    ) -> Result<(Task, Turn, RunningCommand), TaskRecorderError> {
        // The record is not the runtime: a task whose sandbox went away — a host
        // that restarted, a sandbox that could not be saved — is built again before
        // a turn reaches for its transcript or its files. Provisioning a task that
        // still has its sandbox is one check and no work.
        let task = self.provision(task).await?;
        // Refresh what the pull requests look like before the agent runs, so a
        // turn is planned against current external state rather than the state
        // as of the previous turn.
        let task = self.refresh_pull_requests(task).await;
        let engine = self.engine(&task)?;
        let conversation_id = self.agent_conversation(&task, false).await?;
        let has_begun = self.conversation_has_begun(&task, &conversation_id).await?;
        // A conversation that never began has not heard the intent.
        let prompt = if has_begun {
            prompt.to_owned()
        } else {
            format!("{}\n\n{prompt}", task.facts.intent)
        };
        self.launch(
            task,
            |recorded| {
                engine.autopilot_command(
                    &conversation_id,
                    &prompt,
                    &self.turn_context(recorded, TaskExecutionMode::Autopilot),
                    has_begun,
                )
            },
            TaskExecutionMode::Autopilot,
            answering,
        )
        .await
    }
    pub async fn start_operator(
        &self,
        mut task: Task,
    ) -> Result<(Task, Turn, RunningCommand), TaskRecorderError> {
        if task.facts.execution_pause_reason == Some(TaskExecutionPauseReason::Transfer) {
            return Err(TaskRecorderError::Task(TaskError::OperationRejected(
                "the task is awaiting transfer confirmation",
            )));
        }
        // The machine's remaining questions were addressed to a person, and a person
        // is now at the terminal: a failure thread or a review thread left open would
        // stop the very next report as though nothing had been answered. An agent
        // that is still stuck asks again, with what it has learned from them.
        let mut answered = Vec::new();
        for thread in self.threads(&task.id).await? {
            if !thread.is_unresolved()
                || !matches!(
                    thread.kind,
                    ThreadKind::BlockingQuestion | ThreadKind::ReadyForReview
                )
            {
                continue;
            }
            answered.push(TaskHistoryEvent::ThreadResolved {
                thread_id: thread.id,
                by: ThreadAuthor::Operator,
                resolving_message_id: None,
            });
        }
        if !answered.is_empty() {
            task = self.record(&task.id, &answered).await?;
        }
        let task = self.provision(task).await?;
        let engine = self.engine(&task)?;
        let conversation_id = self
            .agent_conversation(&task, engine.operator_requires_conversation())
            .await?;
        let command = engine.operator_command(
            &conversation_id,
            "altitude: the operator has taken this task over and will speak to you \
             directly from here. They are at the terminal now.",
        );
        let mut bound = None;
        let command = match task.facts.sandbox_id.as_deref() {
            Some(sandbox_id) => match self.bind_ports(sandbox_id) {
                Ok(()) => {
                    bound = Some(sandbox_id.to_owned());
                    with_port_relay(&command)
                }
                Err(error) => {
                    tracing::warn!(%error, "a taken-over task's ports stay in its sandbox");
                    command
                }
            },
            None => command,
        };
        let launched = self
            .launch(task, move |_| command, TaskExecutionMode::Operator, None)
            .await;
        if launched.is_err()
            && let Some(sandbox_id) = bound
        {
            self.port_relays.release(&sandbox_id);
        }
        launched
    }
    pub(crate) async fn launch(
        &self,
        task: Task,
        command: impl FnOnce(&Task) -> String,
        mode: TaskExecutionMode,
        answering_thread_id: Option<String>,
    ) -> Result<(Task, Turn, RunningCommand), TaskRecorderError> {
        if task.facts.accepted {
            return Err(TaskRecorderError::Task(TaskError::OperationRejected(
                "this task has already been accepted",
            )));
        }
        let sandbox_id = task
            .facts
            .sandbox_id
            .clone()
            .ok_or(TaskRecorderError::Task(TaskError::MissingSandbox))?;
        let turn = Turn {
            id: Uuid::new_v4().to_string(),
            task_id: task.id.clone(),
            answering_thread_id,
        };
        let run_start = self
            .store
            .record_run_start(
                &task.id,
                &turn.id,
                &sandbox_id,
                mode,
                turn.answering_thread_id.clone(),
            )
            .await
            .map_err(TaskRecorderError::Task)?;
        // The command is rendered from the task as the run start was written with it.
        let command = command(&run_start.before);
        let launching = Instant::now();
        match self.isolation.run_command(sandbox_id, command).await {
            Ok(running) => {
                tracing::info!(
                    task = %run_start.after.id,
                    run = %turn.id,
                    elapsed_ms = launching.elapsed().as_millis() as u64,
                    mode = ?mode,
                    "the agent is running"
                );
                Ok((run_start.after, turn, running))
            }
            Err(error) => {
                self.finish(
                    &run_start.after,
                    &turn,
                    CommandEvent::Failed(error.to_string()),
                    None,
                )
                .await?;
                Err(TaskRecorderError::Isolation(error))
            }
        }
    }
    pub async fn await_operator(
        &self,
        task: &Task,
        turn: &Turn,
        reason: TaskExecutionPauseReason,
    ) -> Result<Option<Task>, TaskRecorderError> {
        if !self.run_can_settle(turn).await? {
            return Ok(None);
        }
        let suspension = self.suspend_sandbox(task).await;
        let mut events = match suspension.pause_event(task, reason) {
            Some(pause) => vec![
                run_ended(turn, TurnOutcome::AwaitingOperator, Some(0)),
                pause,
            ],
            None => {
                let mut events = vec![run_ended(turn, TurnOutcome::Failed, None)];
                events.extend(suspension.unpaused_events(task, "This turn could not be paused."));
                events
            }
        };
        events.extend(suspension.release_pending_event());
        // The final write asks the guard again: an ending that loses to another one
        // while the sandbox is put away writes nothing, and says so with `None`.
        self.record_run_outcome_capsule(task, turn, &suspension, &events)
            .await
    }

    // The account's limit is a wait, not a loss: the sandbox is given back so the
    // wait costs no room, and the task comes back on its own once the clock runs out.
    pub async fn hold_for_limit(
        &self,
        task: &Task,
        turn: &Turn,
        window: AgentWindow,
        clears_at_ms: i64,
        exit_code: Option<i32>,
    ) -> Result<Option<Task>, TaskRecorderError> {
        if !self.run_can_settle(turn).await? {
            return Ok(None);
        }
        let suspension = self.suspend_sandbox(task).await;
        let mut events = match suspension.pause_event(task, TaskExecutionPauseReason::AwaitingLimit)
        {
            Some(pause) => vec![
                run_ended(turn, TurnOutcome::Limited, exit_code),
                pause,
                TaskHistoryEvent::LimitHeld {
                    window,
                    clears_at_ms,
                },
            ],
            None => {
                let mut events = vec![run_ended(turn, TurnOutcome::Failed, exit_code)];
                events.extend(suspension.unpaused_events(task, "This turn could not be paused."));
                events
            }
        };
        events.extend(suspension.release_pending_event());
        self.record_run_outcome_capsule(task, turn, &suspension, &events)
            .await
    }

    pub(crate) async fn wait_on_pull_requests(
        &self,
        task: &Task,
        turn: Option<&Turn>,
    ) -> Result<Option<Task>, TaskRecorderError> {
        if let Some(turn) = turn
            && !self.run_can_settle(turn).await?
        {
            return Ok(None);
        }
        let suspension = self.suspend_sandbox(task).await;
        let mut events = Vec::new();
        match suspension.pause_event(task, TaskExecutionPauseReason::AwaitingReviewChecks) {
            Some(pause) => {
                if let Some(turn) = turn {
                    events.push(run_ended(turn, TurnOutcome::AwaitingOperator, Some(0)));
                }
                events.push(pause);
            }
            None => {
                if let Some(turn) = turn {
                    events.push(run_ended(turn, TurnOutcome::Failed, None));
                }
                events.extend(suspension.unpaused_events(task, "This turn could not be paused."));
            }
        }
        events.extend(suspension.release_pending_event());
        match turn {
            Some(turn) => {
                self.record_run_outcome_capsule(task, turn, &suspension, &events)
                    .await
            }
            None => {
                let updated = self.record_capsule(task, &events).await.map(Some)?;
                self.release_staged_source(task, &suspension).await;
                Ok(updated)
            }
        }
    }

    pub(crate) async fn open_watcher(
        &self,
        id: String,
        vcs_credential: &str,
    ) -> Result<(), TaskRecorderError> {
        let recipe = self
            .credentials
            .recipe(vcs_credential)
            .map_err(TaskRecorderError::Credentials)?;
        self.isolation
            .watcher(
                id,
                Project::profile_only("vcs-observer"),
                vec![recipe],
                &Unwatched,
            )
            .await
            .map_err(TaskRecorderError::Isolation)
    }
    pub(super) async fn yield_continuation(
        &self,
        task: &Task,
        turn: &Turn,
    ) -> Result<Option<Task>, TaskRecorderError> {
        if !self.run_can_settle(turn).await? {
            return Ok(None);
        }
        let suspension = self.suspend_sandbox(task).await;
        let events = if let Suspension::Staged { .. } = &suspension {
            let mut events = vec![run_ended(turn, TurnOutcome::Continued, Some(0))];
            events.extend(suspension.workspace_events());
            events.push(TaskHistoryEvent::ExecutionQueued {
                execution_status: TaskExecutionStatus::Pending,
                opening: None,
            });
            events.extend(suspension.release_pending_event());
            events
        } else {
            let mut events = vec![run_ended(turn, TurnOutcome::Failed, None)];
            events.extend(suspension.unpaused_events(task, "The next turn could not be queued."));
            events
        };
        self.record_run_outcome_capsule(task, turn, &suspension, &events)
            .await
    }

    pub async fn continue_turn(&self, turn: &Turn) -> Result<bool, TaskRecorderError> {
        Ok(self
            .record_run_outcome(turn, &[run_ended(turn, TurnOutcome::Continued, Some(0))])
            .await?
            .is_some())
    }
}
