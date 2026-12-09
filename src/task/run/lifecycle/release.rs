use super::events::{restart_events, resumed, was_running, woke_up_saying};
use super::*;
use crate::isolation::IsolationError;
use crate::task::checkpoint::CheckpointRef;
use crate::task::run::suspension::Suspension;

impl<E> TaskRecorder<E>
where
    E: IsolationEngine + Clone + 'static,
{
    pub(crate) async fn release_resources(&self, task: &Task) -> Result<Task, TaskRecorderError> {
        self.release_agent_channel(&task.id);
        self.release_ports(task);
        let mut task = task.clone();
        if task.facts.has_sandbox {
            let id = task
                .facts
                .sandbox_id
                .clone()
                .ok_or(TaskRecorderError::Task(TaskError::MissingSandbox))?;
            if let Err(error) = self.isolation.remove(id).await {
                if !task.facts.accepted {
                    self.fail(&task, error.to_string()).await?;
                }
                return Err(TaskRecorderError::Isolation(error));
            }
            task = self
                .record(
                    &task.id,
                    &[TaskHistoryEvent::SandboxRemoved { has_sandbox: false }],
                )
                .await?;
        }
        if task.facts.has_capsule {
            let path = task
                .facts
                .capsule_path
                .as_ref()
                .expect("a kept capsule has a recorded path");
            if let Err(error) = self.remove_checkpoint(path).await {
                if !task.facts.accepted {
                    self.fail(&task, error.to_string()).await?;
                }
                return Err(error);
            }
            task = self
                .record(
                    &task.id,
                    &[TaskHistoryEvent::CapsuleRemoved { has_capsule: false }],
                )
                .await?;
        }
        Ok(task)
    }
    // A limit that clears puts a task back without anyone being committed to it: the
    // same shape as a restart resuming what it was running, on a shorter clock. The
    // task is Pending again, which is what the queue already knows how to start. A
    // hold with no clock on it is not a hold, so it comes back rather than staying
    // stopped with nothing to wake it.
    pub async fn resume_limits_due(&self, tasks: &[Task]) -> Vec<Result<Task, TaskRecorderError>> {
        let due = tasks.iter().filter(|task| {
            task.facts.execution_status == TaskExecutionStatus::Paused
                && task.facts.execution_pause_reason
                    == Some(TaskExecutionPauseReason::AwaitingLimit)
                && task
                    .facts
                    .resumes_at_ms
                    .is_none_or(|clears_at_ms| clears_at_ms <= now_ms())
        });
        join_all(due.map(|task| {
            let recorder = self.clone();
            async move {
                let event = resumed(task, task.facts.capsule_path.clone().unwrap_or_default());
                recorder.record(&task.id, &[event]).await
            }
        }))
        .await
    }

    // Every source sandbox the record still owes a release, oldest first. A task can
    // hold more than one when releases failed across a resume; the projection carries
    // only the newest, so the retry drains the history instead.
    async fn outstanding_releases(&self, task_id: &str) -> Result<Vec<String>, TaskRecorderError> {
        let mut owed: Vec<String> = Vec::new();
        for (_, event) in self.events(task_id).await? {
            match event {
                TaskHistoryEvent::SandboxReleasing { sandbox_id } => owed.push(sandbox_id),
                TaskHistoryEvent::SandboxReleased { sandbox_id } => {
                    owed.retain(|id| id != &sandbox_id)
                }
                _ => {}
            }
        }
        Ok(owed)
    }

    // A `SandboxReleasing` the record still carries: remove its sandbox and answer the
    // obligation. The identity is durable, so the retry names the same source; a
    // removal that cannot be confirmed leaves the obligation for the next attempt.
    pub(super) async fn release_recorded_source(
        &self,
        task: &Task,
    ) -> Result<Task, TaskRecorderError> {
        if task.facts.releasing_sandbox_id.is_none() {
            return Ok(task.clone());
        }
        let mut updated = task.clone();
        for sandbox_id in self.outstanding_releases(&task.id).await? {
            match self
                .confirm_source_release(&task.id, sandbox_id.clone())
                .await
            {
                Ok(released) => updated = released,
                Err(error) => {
                    tracing::warn!(
                        task = %task.id,
                        sandbox = %sandbox_id,
                        %error,
                        "a source sandbox still could not be released; the record keeps the obligation"
                    );
                    return Err(error);
                }
            }
        }
        Ok(updated)
    }

    // A host that confirmed the sandbox is gone takes nothing with it but the work
    // that was only in it: the task is put back in line, and told what happened.
    async fn record_sandbox_lost(&self, task: &Task) -> Result<Task, TaskRecorderError> {
        tracing::info!(task_id = %task.id, "a task's sandbox did not survive the restart");
        let mut events = vec![TaskHistoryEvent::ExecutionQueued {
            execution_status: TaskExecutionStatus::Pending,
            opening: None,
        }];
        events.extend(restart_events(
            task,
            "This task's sandbox did not survive the restart, so it starts again from the \
             project's repository.",
        ));
        self.record(&task.id, &events).await
    }

    pub async fn recover_all(&self) -> Vec<Result<Task, TaskRecorderError>> {
        let tasks = match self.list().await {
            Ok(tasks) => tasks,
            Err(error) => return vec![Err(error)],
        };
        // Sandboxes the record already names on machines that may not be visible yet: a
        // worker's host can still be re-registering after the master restarted at the
        // same address. One bounded wait for all of them, before any decision, so a
        // liveness probe is not the first thing a returning host is judged by. Nothing
        // is provisioned here, so a host that is still running is not made twice.
        let mut named = Vec::new();
        for task in &tasks {
            if task.facts.has_sandbox
                && let Some(id) = &task.facts.sandbox_id
            {
                named.push(id.clone());
            }
            if let Some(id) = &task.facts.launching_sandbox_id {
                named.push(id.clone());
            }
            if let Some(id) = &task.facts.releasing_sandbox_id {
                named.push(id.clone());
            }
        }
        named.sort();
        named.dedup();
        if !named.is_empty() {
            self.isolation.await_reconnect(&named).await;
        }
        // A source sandbox a pause recorded but whose removal was never confirmed:
        // retry it before anything is admitted, so the identity the record carries is
        // the one removed and no resumed sandbox can be mistaken for the old source.
        let mut results = Vec::new();
        for task in tasks
            .iter()
            .filter(|task| task.facts.releasing_sandbox_id.is_some())
        {
            results.push(self.release_recorded_source(task).await);
        }
        let resume_results = join_all(tasks.into_iter().filter(should_resume).map(|task| {
            let recorder = self.clone();
            async move {
                let mut task = task;
                // A claim belongs to the process that made it, and every process but
                // this one is gone at recovery: whatever recovery decides below, the
                // claim is given back at the end so the task can be admitted again.
                let previous_claim = task
                    .facts
                    .active_start_claim()
                    .map(|claim| (claim.id.clone(), claim.owner.clone()));
                if let Some(sandbox_id) = &task.facts.sandbox_id
                    && task.facts.has_sandbox
                {
                    // A host that answers is trusted to say the sandbox is gone; one
                    // that cannot be asked is not a host that lost the sandbox. Keep the
                    // record and the work, and report the task as one a later invocation
                    // can still recover rather than failing it or rebuilding over it.
                    let liveness = recorder
                        .isolation
                        .sandbox_liveness(sandbox_id.clone())
                        .await;
                    if matches!(liveness, SandboxLiveness::Unknown) {
                        return Err(TaskRecorderError::SandboxUnreachable {
                            task_id: task.id.clone(),
                        });
                    }
                    if matches!(liveness, SandboxLiveness::Exited) {
                        task = recorder.record_sandbox_lost(&task).await?;
                    } else {
                    if let Err(error) = recorder.isolation.stop_work(sandbox_id.clone()).await {
                        tracing::warn!(%error, "could not stop the sandbox before archiving it");
                    }
                    let name = capsule_name(&task.id);
                    match recorder
                        .isolation
                        .stage_capsule(
                            sandbox_id.clone(),
                            name.clone(),
                            recorder.checkpoints.staging_dir().to_path_buf(),
                        )
                        .await
                    {
                        Ok(staged) => {
                            recorder.release_agent_channel(&task.id);
                            // The restart holds the run open, so there is no stale-attempt
                            // guard to lose: the record names the capsule and only then is
                            // the sandbox released.
                            let capsule = match recorder
                                .checkpoints
                                .put(staged, &name, recorder.isolation.capsule_is_portable())
                                .await
                            {
                                Ok(capsule) => capsule,
                                Err(error) => {
                                    recorder
                                        .fail(&task, format!("could not store the task's recovered sandbox: {error}"))
                                        .await?;
                                    return Err(TaskRecorderError::Isolation(IsolationError::new(
                                        error.to_string(),
                                    )));
                                }
                            };
                            let suspension = Suspension::Staged {
                                sandbox: sandbox_id.clone(),
                                capsule: capsule.clone(),
                            };
                            let mut events =
                                vec![resumed(&task, capsule.to_string())];
                            events.extend(suspension.release_pending_event());
                            task = recorder.record_capsule(&task, &events).await?;
                            recorder.release_staged_source(&task, &suspension).await;
                        }
                        Err(error) if error.is_missing_sandbox() => {
                            task = recorder.record_sandbox_lost(&task).await?;
                        }
                        Err(error) if error.is_out_of_disk() => {
                            let kept = Suspension::KeptForLackOfDisk {
                                detail: error.to_string(),
                            };
                            recorder
                                .fail(
                                    &task,
                                    format!(
                                        "This task could not be saved after the restart. {}",
                                        kept.workspace_report(&task)
                                    ),
                                )
                                .await?;
                            return Err(TaskRecorderError::Isolation(error));
                        }
                        Err(error) => {
                            recorder
                                .fail(
                                    &task,
                                    format!(
                                        "could not recover the task sandbox from {}: {error}",
                                        recorder.checkpoints.staging_dir().display()
                                    ),
                                )
                                .await?;
                            return Err(TaskRecorderError::Isolation(error));
                        }
                    }
                    }
                } else if task.facts.has_capsule
                    && task.facts.execution_pause_reason
                        == Some(TaskExecutionPauseReason::ApplicationShutdown)
                {
                    // The shutdown had already suspended the sandbox, so there is
                    // nothing to stop and no live sandbox to stop it: the task was
                    // left holding a capsule and nothing picked it up again. What the
                    // machine does now depends on what it cut in half: a task that was
                    // waiting is still waiting, and a task that was working has a turn
                    // to finish.
                    // A history that cannot be read is not a history that says the task
                    // was idle: saying nothing happened and saying nothing are the same
                    // answer here, and only one of them is honest.
                    let interrupted = match recorder.events(&task.id).await {
                        Ok(history) => {
                            let events: Vec<_> = history
                                .into_iter()
                                .map(|(_, event)| event)
                                .collect();
                            was_running(&events)
                        }
                        Err(error) => {
                            tracing::warn!(
                                task = %task.id,
                                %error,
                                "could not read a task's history to see what the restart cut in half"
                            );
                            false
                        }
                    };
                    let mut events = vec![if interrupted {
                        TaskHistoryEvent::ExecutionRecovered {
                            execution_status: TaskExecutionStatus::Pending,
                            has_sandbox: false,
                            has_capsule: true,
                            capsule_path: task.facts.capsule_path.clone().unwrap_or_default(),
                        }
                    } else {
                        resumed(&task, task.facts.capsule_path.clone().unwrap_or_default())
                    }];
                    events.extend(restart_events(&task, &woke_up_saying(&task, interrupted)));
                    task = recorder.record(&task.id, &events).await?;
                }
                // A launch recorded before its host was grown and never confirmed: say
                // what became of it before the claim is given back, so a live sandbox is
                // attached to the record and an unreachable one defers rather than being
                // claimed over.
                if !task.facts.has_sandbox
                    && let Some(launching) = task.facts.launching_sandbox_id.clone()
                {
                    match recorder.isolation.sandbox_liveness(launching.clone()).await {
                        SandboxLiveness::Live => {
                            task = recorder
                                .record(
                                    &task.id,
                                    &[TaskHistoryEvent::SandboxProvisioned {
                                        has_sandbox: true,
                                        sandbox_id: launching,
                                    }],
                                )
                                .await?;
                        }
                        SandboxLiveness::Exited => {
                            task = recorder
                                .record(
                                    &task.id,
                                    &[TaskHistoryEvent::SandboxRemoved { has_sandbox: false }],
                                )
                                .await?;
                        }
                        // A launch holds no work: the task's capsule is still here, and
                        // a turn starts only once a launch is recorded as done. So its
                        // host is taken down by name and the launch recorded as over,
                        // and the next start builds a new one and restores into it. A
                        // host left to come back later would be reattached with nothing
                        // restored, and deferring here keeps the claim below, so the
                        // task would never be admitted again. Only if the host cannot
                        // be taken down is the task left for a later recovery.
                        SandboxLiveness::Unknown => {
                            if let Err(error) = recorder.isolation.abandon_launch(launching.clone()).await {
                                tracing::warn!(task = %task.id, sandbox = %launching, %error, "could not take down a launch the restart cut off");
                                return Err(TaskRecorderError::SandboxUnreachable {
                                    task_id: task.id.clone(),
                                });
                            }
                            tracing::info!(
                                task = %task.id,
                                sandbox = %launching,
                                "a launch the restart cut off was taken down; the next start builds a new one"
                            );
                            task = recorder
                                .record(
                                    &task.id,
                                    &[TaskHistoryEvent::SandboxRemoved { has_sandbox: false }],
                                )
                                .await?;
                        }
                    }
                }
                if let Some((claim_id, owner)) = previous_claim {
                    // A start was claimed and the process that claimed it is gone.
                    // Recovery runs once at startup, before this process claims
                    // anything, and the host that runs it holds the database's
                    // `Instance` lock — the standalone client and a remote both take
                    // it before recovery — so a claim found here belongs to a previous
                    // life of this database and is given back to the queue.
                    tracing::info!(
                        task = %task.id,
                        claim = %claim_id,
                        owner = %owner,
                        "releasing a start claim left by a previous run"
                    );
                    if let Some(released) = recorder
                        .store
                        .relinquish_start(&task.id, &claim_id)
                        .await
                        .map_err(TaskRecorderError::Task)?
                    {
                        task = released;
                    }
                }
                Ok(task)
            }
        }))
        .await;
        results.extend(resume_results);
        results
    }
    pub async fn events(
        &self,
        task_id: &str,
    ) -> Result<Vec<(i64, TaskHistoryEvent)>, TaskRecorderError> {
        self.store
            .events(task_id)
            .await
            .map_err(TaskRecorderError::Task)
    }

    pub async fn suspend_all(
        &self,
        tasks: Vec<Task>,
        reason: TaskExecutionPauseReason,
    ) -> Vec<Result<(), TaskRecorderError>> {
        join_all(tasks.into_iter().filter(should_suspend).map(|task| {
            let recorder = self.clone();
            let reason = reason.clone();
            async move { recorder.put_away(&task, reason).await }
        }))
        .await
    }

    // A task stopped by something other than the end of its turn: the tracker said the
    // work is over, the operator is carrying it somewhere else, or the machine is going
    // down. It is the same suspension a pause does, and the same rule about what the
    // record may claim afterwards.
    async fn put_away(
        &self,
        task: &Task,
        reason: TaskExecutionPauseReason,
    ) -> Result<(), TaskRecorderError> {
        if reason.is_out_of_play() {
            return self.retire(task, reason).await;
        }
        let suspension = self.suspend_sandbox(task).await;
        // A sandbox that could not be put away keeps the work in it. A machine on its
        // way down leaves the record alone for the boot that follows to read, but
        // anywhere else the failure is recorded and returned: what comes next is a
        // hand-back or a hand-over, and neither is true of a workspace still on its host.
        let Some(pause) = suspension.pause_event(task, reason.clone()) else {
            if reason == TaskExecutionPauseReason::ApplicationShutdown {
                tracing::warn!(
                    task_id = %task.id,
                    "a task's sandbox could not be saved before the machine stopped"
                );
                return Ok(());
            }
            self.record(
                &task.id,
                &suspension.unpaused_events(task, "This task could not be stopped."),
            )
            .await?;
            return Err(TaskRecorderError::Task(TaskError::OperationRejected(
                "this task's sandbox could not be put away, so its work was kept where it is",
            )));
        };
        // A task that failed is not a pause: what it keeps is where its work went, and
        // the failure it stopped on stays the thing the operator reads.
        let mut events = if task.facts.execution_status == TaskExecutionStatus::Failed {
            suspension.workspace_events()
        } else {
            vec![pause]
        };
        events.extend(suspension.release_pending_event());
        if !events.is_empty() {
            self.record_capsule(task, &events).await?;
            self.release_staged_source(task, &suspension).await;
        }
        Ok(())
    }

    // Work the tracker ended is a record from here on: it is left out of the task lists
    // and never adopted again, so nothing would resume its workspace. It is released
    // rather than archived, which is gigabytes a capsule would keep for no one.
    //
    // Nothing here fails the task. A sandbox or capsule that will not go is left, and the
    // record says it is still there; the ending is the tracker's, and a worker that was
    // slow to answer does not make it a failure. What is recorded follows the task as it
    // was handed in, as `put_away` does, so a turn's ending that lands meanwhile does not
    // decide whether the tracker's pause is written.
    pub(crate) async fn retire(
        &self,
        task: &Task,
        reason: TaskExecutionPauseReason,
    ) -> Result<(), TaskRecorderError> {
        self.release_agent_channel(&task.id);
        self.release_ports(task);
        let mut has_sandbox = task.facts.has_sandbox;
        if has_sandbox && let Some(sandbox_id) = task.facts.sandbox_id.clone() {
            match self.isolation.remove(sandbox_id).await {
                Ok(()) => has_sandbox = false,
                Err(error) if error.is_missing_sandbox() => has_sandbox = false,
                Err(error) => {
                    tracing::warn!(task_id = %task.id, %error, "the sandbox of work the tracker ended would not go");
                }
            }
        }
        let mut has_capsule = task.facts.has_capsule;
        if has_capsule && let Some(path) = &task.facts.capsule_path {
            match self.remove_checkpoint(path).await {
                Ok(()) => has_capsule = false,
                Err(error) => {
                    tracing::warn!(task_id = %task.id, %error, "the capsule of work the tracker ended would not go");
                }
            }
        }
        // A task that failed is not a pause: the failure stays the thing the operator
        // reads, and only what was released is recorded.
        let events = if task.facts.execution_status == TaskExecutionStatus::Failed {
            let mut released = Vec::new();
            if task.facts.has_sandbox && !has_sandbox {
                released.push(TaskHistoryEvent::SandboxRemoved { has_sandbox: false });
            }
            if task.facts.has_capsule && !has_capsule {
                released.push(TaskHistoryEvent::CapsuleRemoved { has_capsule: false });
            }
            released
        } else {
            vec![TaskHistoryEvent::ExecutionPaused {
                execution_status: TaskExecutionStatus::Paused,
                has_sandbox,
                has_capsule,
                execution_pause_reason: reason,
                capsule_path: if has_capsule {
                    task.facts.capsule_path.clone().unwrap_or_default()
                } else {
                    String::new()
                },
            }]
        };
        if !events.is_empty() {
            self.record(&task.id, &events).await?;
        }
        Ok(())
    }

    pub(crate) async fn record_capsule(
        &self,
        task: &Task,
        events: &[TaskHistoryEvent],
    ) -> Result<Task, TaskRecorderError> {
        let updated = self.record(&task.id, events).await?;
        self.remove_superseded_capsule(task, &updated).await;
        Ok(updated)
    }

    // The same write as `record_capsule`, guarded by the run it ends: pausing for a
    // review, a limit or the operator is a terminal outcome like any other, so it is
    // refused once the run has ended or the task has moved past it, and no capsule
    // is left behind for a pause that was not recorded.
    pub(in crate::task::run) async fn record_run_outcome_capsule(
        &self,
        task: &Task,
        turn: &Turn,
        suspension: &Suspension,
        events: &[TaskHistoryEvent],
    ) -> Result<Option<Task>, TaskRecorderError> {
        let Some(updated) = self.record_run_outcome(turn, events).await? else {
            self.remove_unrecorded_capsule(task, events).await;
            return Ok(None);
        };
        self.release_staged_source(&updated, suspension).await;
        self.remove_superseded_capsule(task, &updated).await;
        Ok(Some(updated))
    }

    // Forgetting a checkpoint a task no longer names. A local capture belongs to the
    // engine that made it — a microVM snapshot needs the runtime's own removal — so
    // only a blob goes to the store.
    pub(crate) async fn remove_checkpoint(&self, reference: &str) -> Result<(), TaskRecorderError> {
        let reference = CheckpointRef::parse(reference);
        match &reference {
            CheckpointRef::Blob { .. } => self
                .checkpoints
                .remove(&reference)
                .await
                .map_err(TaskRecorderError::Checkpoint),
            CheckpointRef::Local(path) => self
                .isolation
                .remove_capsule(path.clone())
                .await
                .map_err(TaskRecorderError::Isolation),
        }
    }

    // The capsule a refused ending archived. A pause that kept the task's earlier
    // capsule names that one, which is still the task's, so only a new path is removed.
    pub(super) async fn remove_unrecorded_capsule(&self, task: &Task, events: &[TaskHistoryEvent]) {
        let written = events.iter().find_map(|event| match event {
            TaskHistoryEvent::ExecutionPaused {
                has_capsule: true,
                capsule_path,
                ..
            }
            | TaskHistoryEvent::CapsuleSaved {
                has_capsule: true,
                capsule_path,
                ..
            } => Some(capsule_path),
            _ => None,
        });
        if let Some(path) = written
            && task.facts.capsule_path.as_ref() != Some(path)
            && let Err(error) = self.remove_checkpoint(path).await
        {
            tracing::warn!(task_id = %task.id, %error, "could not remove the capsule of an ending that lost");
        }
    }

    async fn remove_superseded_capsule(&self, task: &Task, updated: &Task) {
        if let Some(previous) = &task.facts.capsule_path
            && task.facts.has_capsule
            && updated.facts.capsule_path.as_ref() != Some(previous)
            && let Err(error) = self.remove_checkpoint(previous).await
        {
            tracing::warn!(task_id = %task.id, %error, "could not remove a superseded capsule");
        }
    }

    pub(crate) async fn fail(&self, task: &Task, error: String) -> Result<Task, TaskRecorderError> {
        tracing::error!(task_id = %task.id, %error, "task execution failed");
        let events = self.stopped_events(error);
        self.record(&task.id, &events).await
    }
}
