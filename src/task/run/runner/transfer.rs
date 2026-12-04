use std::path::{Path, PathBuf};

use crate::remote::{TRANSCRIPT_FILE, WORK_PLAIN_FILE};
use crate::task::{TaskArrival, TaskError, ThreadKind, file_arrivals};

use crate::{
    agent::AgentKind,
    isolation::{
        CommandEvent, EnvironmentProgressSink, FileTransferSink, IsolationEngine, guest_absolute,
    },
    project::Project,
    task::{
        Task, TaskExecutionMode, TaskExecutionPauseReason, TaskExecutionStatus, TaskHistoryEvent,
        TaskRecorderError, TransferStaging,
    },
};

use super::TaskRunner;

impl<E> TaskRunner<E>
where
    E: IsolationEngine + Clone + 'static,
{
    pub async fn stage_transfer(
        &self,
        task_id: &str,
        transfer_id: &str,
        peer: &str,
    ) -> Result<Task, TaskRecorderError> {
        // The store's transaction is authoritative: it reads the task and writes the
        // first staged pause together, so the facts used to suspend come from the same
        // read the staging was decided from. A read out here could be older than a
        // start that finished between it and the transaction, and suspending a task
        // whose sandbox was just made would miss the sandbox the record now names.
        let (mut capture, is_staged) = match self
            .recorder
            .store
            .begin_transfer(task_id, transfer_id, peer)
            .await
            .map_err(TaskRecorderError::Task)?
        {
            TransferStaging::Staged(task) => {
                let is_staged =
                    task.facts.execution_pause_reason == Some(TaskExecutionPauseReason::Transfer);
                (task, is_staged)
            }
            TransferStaging::AlreadyStopped(task) => return Ok(task),
            TransferStaging::Starting => {
                return Err(TaskRecorderError::Task(TaskError::OperationRejected(
                    "the task is still starting",
                )));
            }
            TransferStaging::Missing => {
                return Err(TaskRecorderError::Task(TaskError::MissingSandbox));
            }
        };
        if is_staged {
            capture.facts.execution_status = TaskExecutionStatus::Running;
        }
        self.suspend(capture, TaskExecutionPauseReason::Transfer)
            .await?;
        let stopped = self
            .list()
            .await?
            .into_iter()
            .find(|task| task.id == task_id)
            .ok_or(TaskRecorderError::Task(TaskError::MissingSandbox))?;
        self.recorder
            .record(
                task_id,
                &[TaskHistoryEvent::TransferStaged {
                    transfer_id: transfer_id.to_owned(),
                    destination: peer.to_owned(),
                    execution_status: TaskExecutionStatus::Paused,
                    execution_pause_reason: TaskExecutionPauseReason::Transfer,
                    execution_mode: stopped.facts.execution_mode,
                    has_sandbox: false,
                    has_capsule: stopped.facts.has_capsule,
                    capsule_path: stopped.facts.capsule_path.clone(),
                }],
            )
            .await
    }

    pub async fn pack_task_files(
        &self,
        task: &Task,
        destination: &Path,
        progress: &dyn FileTransferSink,
    ) -> Result<(), TaskRecorderError> {
        let owner =
            task.operator_id()
                .ok_or(TaskRecorderError::Task(TaskError::OperationRejected(
                    "the task records no operator to pack for",
                )))?;
        let isolation = self
            .recorder
            .isolation
            .for_operator(owner)
            .map_err(TaskRecorderError::Isolation)?;
        // Files come from a sandbox the task is holding, or from one restored from its
        // capsule. A task with neither has no files to carry — and provisioning a
        // machine to copy nothing out of it is a build that ends in the same failure
        // that ended the task, while whoever asked for the handover waits for it.
        if !task.facts.has_sandbox && !task.facts.has_capsule {
            tracing::info!(
                task = %task.id,
                "packing a task that holds no sandbox: its record is all it has"
            );
            return Ok(());
        }
        tracing::info!(task = %task.id, "resuming a task's sandbox to pack its files");
        // The record is what a handover must carry; the files are what it can carry. A
        // sandbox that cannot be stood up — its host is gone, or none can be had — is a
        // reason to hand the task over without its working tree, not a reason to leave
        // the operator with a progress line that cannot finish.
        let resumed = match self.recorder.provision(task.clone()).await {
            Ok(resumed) => resumed,
            Err(error) => {
                tracing::warn!(
                    task = %task.id,
                    %error,
                    "no sandbox could be stood up to pack from; the task travels as its record"
                );
                return Ok(());
            }
        };
        let Some(sandbox_id) = resumed.facts.sandbox_id.clone() else {
            tracing::warn!(task = %task.id, "the sandbox gave no id to pack from");
            return Ok(());
        };
        let packed = self
            .pack_into(
                &isolation,
                &resumed,
                sandbox_id.clone(),
                destination,
                progress,
            )
            .await
            .map(|_| ());
        // The sandbox was made to be read, so it goes once it has been, and the
        // task's record says so: a task left believing it has a sandbox that no
        // longer exists is one that fails the next time anything looks at it.
        //
        // When the pack failed it stays, because it holds the work the capsule never
        // got: what the agent has in that tree is the only copy of it, and a transfer
        // that ends without a capsule is not a reason to destroy it.
        if let Err(error) = &packed {
            // The sandbox stays — what the agent has in that tree is the only copy of it
            // — and the handover carries the record without the files rather than
            // leaving whoever asked waiting on a transfer that cannot complete.
            tracing::warn!(
                task = %task.id,
                sandbox_id = %sandbox_id,
                %error,
                "a task's files could not be packed; its sandbox stays where the work is"
            );
            return Ok(());
        }
        // Only a confirmed removal is recorded: a host that could not be reached may
        // still hold the tree, and the record must not say it is gone.
        match isolation.remove(sandbox_id.clone()).await {
            Ok(()) => {
                if let Err(error) = self
                    .recorder
                    .record(
                        &task.id,
                        &[TaskHistoryEvent::SandboxRemoved { has_sandbox: false }],
                    )
                    .await
                {
                    tracing::warn!(task = %task.id, %error, "could not record that a packed sandbox is gone");
                }
            }
            Err(error) => {
                tracing::warn!(task = %task.id, sandbox_id = %sandbox_id, %error, "could not remove the sandbox a task was packed from");
            }
        }
        self.recorder.release_agent_channel(&task.id);
        packed
    }

    pub(super) async fn pack_into(
        &self,
        isolation: &E,
        task: &Task,
        sandbox_id: String,
        destination: &Path,
        progress: &dyn FileTransferSink,
    ) -> Result<(), TaskRecorderError> {
        let project = task
            .project()
            .ok_or(TaskRecorderError::Task(TaskError::MissingProject))?;
        if let Some(checkout) = project.checkout_path() {
            let checkout = guest_absolute(&checkout).map_err(TaskRecorderError::Isolation)?;
            let mut excluded = Vec::new();
            for cache in &project.caches {
                excluded.push(guest_absolute(cache).map_err(TaskRecorderError::Isolation)?);
            }
            isolation
                .collect_files(
                    sandbox_id.clone(),
                    checkout,
                    excluded,
                    destination.join(WORK_PLAIN_FILE),
                    progress,
                )
                .await
                .map_err(TaskRecorderError::Isolation)?;
        }
        if let (Some(conversation), Some(kind)) =
            (&task.facts.agent_conversation_id, task.agent_kind)
        {
            let guest = self
                .recorder
                .agents
                .engine(kind)
                .conversation_transcript_path(conversation);
            // A conversation that has not written a transcript yet has nothing to
            // carry, and a move must not fail over the file it was never given: a
            // task that failed before its first turn still has work worth taking.
            // Asked of the filesystem rather than by running a program in there: the
            // guest is the agent's to have broken, and a task is not better off for
            // having its conversation left behind because `test` went missing.
            let exists = isolation
                .guest_regular_file_exists(sandbox_id.clone(), guest.clone())
                .await
                .map_err(TaskRecorderError::Isolation)?;
            if exists {
                isolation
                    .collect_file(sandbox_id, guest, destination.join(TRANSCRIPT_FILE))
                    .await
                    .map_err(TaskRecorderError::Isolation)?;
            }
        }
        Ok(())
    }

    pub async fn deliver_arrivals(
        &self,
        task: &Task,
        progress: &dyn FileTransferSink,
    ) -> Result<(), TaskRecorderError> {
        let owner =
            task.operator_id()
                .ok_or(TaskRecorderError::Task(TaskError::OperationRejected(
                    "the task records no operator to deliver for",
                )))?;
        let isolation = self
            .recorder
            .isolation
            .for_operator(owner)
            .map_err(TaskRecorderError::Isolation)?;
        let sandbox_id = task
            .facts
            .sandbox_id
            .clone()
            .ok_or(TaskRecorderError::Task(TaskError::MissingSandbox))?;
        self.recorder
            .deliver_arrivals(&isolation, task, &sandbox_id, progress)
            .await
    }

    pub async fn prepare_project(
        &self,
        project: &Project,
        agent: AgentKind,
        progress: &dyn EnvironmentProgressSink,
    ) -> Result<PathBuf, TaskRecorderError> {
        self.recorder
            .prepare_project(project, agent, progress)
            .await
    }

    pub async fn prepare_project_as_operator(
        &self,
        owner: &str,
        project: &Project,
        agent: AgentKind,
        progress: &dyn EnvironmentProgressSink,
    ) -> Result<PathBuf, TaskRecorderError> {
        self.recorder
            .prepare_project_as_operator(owner, project, agent, progress)
            .await
    }

    pub async fn land(&self, arrival: TaskArrival) -> Result<Task, TaskRecorderError> {
        let TaskArrival {
            intent,
            project,
            agent,
            conversation,
            history,
            files,
            transfer_id,
            peer,
        } = arrival;
        let project_id = project.id.clone();
        let task = self
            .recorder
            .adopt(
                self.recorder
                    .draft(intent, project, agent, conversation, None),
                Some(&history),
                &[TaskHistoryEvent::TransferArriving {
                    transfer_id: transfer_id.to_owned(),
                    source: peer.to_owned(),
                    execution_status: TaskExecutionStatus::Paused,
                    execution_pause_reason: TaskExecutionPauseReason::Transfer,
                    execution_mode: TaskExecutionMode::Operator,
                    has_sandbox: false,
                    has_capsule: false,
                    capsule_path: None,
                }],
            )
            .await?;
        // What the task brought with it: the memory events are in its history now, so
        // writing the directory from them gives this machine the project's memory as
        // the task that carried it found it.
        self.recorder
            .apply_project_memory(task.operator_id(), &project_id)
            .await;
        // Filed under the task's own id, where provisioning looks for them: the
        // sandbox does not exist yet, and this is the only place to put them until
        // it does.
        if let Some(files) = files {
            let arrivals = self.recorder.arrivals_dir(&task.id);
            match file_arrivals(&files, &arrivals) {
                Ok(()) => tracing::info!(
                    task = %task.id,
                    arrivals = %arrivals.display(),
                    "filed what this task arrived with"
                ),
                Err(error) => {
                    tracing::warn!(task = %task.id, %error, "could not keep the files this task arrived with")
                }
            }
        }
        Ok(task)
    }

    pub async fn abandon_transfer(
        &self,
        task_id: &str,
        transfer_id: &str,
    ) -> Result<(), TaskRecorderError> {
        let task = self
            .list()
            .await?
            .into_iter()
            .find(|task| task.id == task_id)
            .ok_or(TaskRecorderError::Task(TaskError::MissingSandbox))?;
        self.recorder
            .record(
                task_id,
                &[TaskHistoryEvent::TransferAbandoned {
                    transfer_id: transfer_id.to_owned(),
                    execution_status: TaskExecutionStatus::Pending,
                    execution_pause_reason: None,
                    has_capsule: task.facts.has_capsule,
                    capsule_path: task.facts.capsule_path.clone(),
                }],
            )
            .await?;
        self.admit();
        Ok(())
    }

    pub async fn verify_landing(&self, task: Task) -> Result<Task, TaskRecorderError> {
        let task = if task.facts.has_sandbox {
            task
        } else {
            self.recorder.provision(task).await?
        };
        let id = task
            .facts
            .sandbox_id
            .clone()
            .ok_or(TaskRecorderError::Task(TaskError::MissingSandbox))?;
        let mut running = self
            .recorder
            .isolation
            .run_command(id, "true".to_owned())
            .await
            .map_err(TaskRecorderError::Isolation)?;
        while let Some(event) = running.events.recv().await {
            match event {
                CommandEvent::Exited(0) => return Ok(task),
                CommandEvent::Output { .. } => {}
                _ => {
                    return Err(TaskRecorderError::Task(TaskError::OperationRejected(
                        "the transferred sandbox did not boot",
                    )));
                }
            }
        }
        Err(TaskRecorderError::Task(TaskError::MissingSandbox))
    }

    pub async fn finish_remote_transfer(
        &self,
        task_id: &str,
        transfer_id: &str,
    ) -> Result<(), TaskRecorderError> {
        let blocked = self
            .recorder
            .unresolved_threads(task_id)
            .await?
            .iter()
            .any(|thread| {
                matches!(
                    thread.kind,
                    ThreadKind::BlockingQuestion | ThreadKind::ReadyForReview
                )
            });
        self.recorder
            .record(
                task_id,
                &[TaskHistoryEvent::TransferLanded {
                    transfer_id: transfer_id.into(),
                    execution_status: if blocked {
                        TaskExecutionStatus::Paused
                    } else {
                        TaskExecutionStatus::Pending
                    },
                    execution_pause_reason: if blocked {
                        TaskExecutionPauseReason::AwaitingOperator
                    } else {
                        TaskExecutionPauseReason::Transfer
                    },
                }],
            )
            .await?;
        self.admit();
        Ok(())
    }

    pub async fn finish_transfer(
        &self,
        task_id: &str,
        transfer_id: &str,
    ) -> Result<(), TaskRecorderError> {
        self.recorder
            .record(
                task_id,
                &[TaskHistoryEvent::TransferLanded {
                    transfer_id: transfer_id.to_owned(),
                    execution_status: TaskExecutionStatus::Paused,
                    execution_pause_reason: TaskExecutionPauseReason::AwaitingOperator,
                }],
            )
            .await?;
        Ok(())
    }

    // Only a take over makes a machine the desk a task is being worked at, and only
    // a desk hands the task back. A task moved to the machine its project runs on has
    // arrived home, and saying it came from somewhere would make it a second desk.
    pub async fn note_arrived_from(
        &self,
        task_id: &str,
        address: &str,
    ) -> Result<(), TaskRecorderError> {
        self.recorder
            .record(
                task_id,
                &[TaskHistoryEvent::TaskArrivedFrom {
                    address: address.to_owned(),
                }],
            )
            .await?;
        Ok(())
    }
}
