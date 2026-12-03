use crate::{
    isolation::IsolationEngine,
    task::{
        Task, TaskExecutionPauseReason, TaskExecutionStatus, TaskHistoryEvent, TaskRecorder,
        capsule_name, failure_events,
    },
};

// What became of a task's sandbox when a turn stopped using it. Only `Saved` lets a
// task claim a capsule: a resume from a path that was never written is a task nobody
// can pick up, and a tree that could not be archived is worth more on its host than in
// a claim that there is one.
pub(super) enum Suspension {
    Saved(String),
    // Still on this host with nothing archived: the work in it is the only copy.
    Kept { sandbox: String, error: String },
    // Kept for the same reason, with the cause named: there was no room to save it.
    // Nothing is wrong with the work, and what unblocks it is space, not a retry.
    KeptForLackOfDisk { sandbox: String, detail: String },
    // The engine says it is not there, so there is nothing left to keep.
    Gone { error: String },
}

impl Suspension {
    // The pause this suspension allows, if it allows one. A sandbox that is still there
    // and unarchived is not a pause — something may still be writing in it — and only
    // a failure says that honestly.
    pub(super) fn pause_event(
        &self,
        task: &Task,
        reason: TaskExecutionPauseReason,
    ) -> Option<TaskHistoryEvent> {
        let (has_sandbox, has_capsule, capsule_path) = match self {
            Self::Saved(path) => (false, true, path.clone()),
            // A sandbox that is gone does not take the workspace with it: the capsule
            // an earlier pause kept is still where a resume starts, and saying it is
            // not would throw away the best copy this task has.
            Self::Gone { .. } => (
                false,
                task.facts.has_capsule,
                task.facts.capsule_path.clone().unwrap_or_default(),
            ),
            Self::Kept { .. } | Self::KeptForLackOfDisk { .. } => return None,
        };
        Some(TaskHistoryEvent::ExecutionPaused {
            execution_status: TaskExecutionStatus::Paused,
            has_sandbox,
            has_capsule,
            execution_pause_reason: reason,
            capsule_path,
        })
    }

    // A stop or a pause that did not happen, with a workspace that would not be put
    // away. The opening sentence belongs to the caller: a turn that would not stop and
    // a task the tracker stopped are the same news about the work.
    pub(super) fn unpaused_events(&self, task: &Task, opening: &str) -> Vec<TaskHistoryEvent> {
        let mut events = self.workspace_events();
        events.extend(failure_events(format!(
            "{opening} {}",
            self.workspace_report(task)
        )));
        events
    }

    // Where the workspace is now, for the endings that are not a pause. Only a
    // capsule that was just written is claimed as one; a sandbox that is still there
    // goes on saying so, and one the engine no longer has says that instead.
    pub(super) fn workspace_events(&self) -> Vec<TaskHistoryEvent> {
        match self {
            Self::Saved(path) => vec![TaskHistoryEvent::CapsuleSaved {
                has_sandbox: false,
                has_capsule: true,
                capsule_path: path.clone(),
            }],
            Self::Kept { .. } | Self::KeptForLackOfDisk { .. } => Vec::new(),
            Self::Gone { .. } => vec![TaskHistoryEvent::SandboxRemoved { has_sandbox: false }],
        }
    }

    // What is left of the work, in the words the operator reads on the task row. A
    // failure is theirs to act on, so it says what survived and what a reply does.
    pub(super) fn workspace_report(&self, task: &Task) -> String {
        match self {
            Self::Saved(_) => {
                "Its workspace was saved, so replying to this task resumes it from there."
                    .to_owned()
            }
            Self::Kept { sandbox, error } => format!(
                "{error}, so it was kept as {sandbox} rather than thrown away; replying to this \
                 task resumes the work where it is."
            ),
            Self::KeptForLackOfDisk { sandbox, detail } => format!(
                "altitude's server ran out of disk saving its workspace ({detail}). Nothing \
                 was lost: its sandbox is kept as {sandbox}. Every paused task keeps its \
                 workspace there until it is accepted or removed, so finishing some frees \
                 the room; then reply to this task to resume it."
            ),
            Self::Gone { error } if task.facts.has_capsule => {
                format!("{error}; replying to this task resumes it from the capsule it last kept.")
            }
            Self::Gone { error } => format!(
                "{error}; replying to this task starts it again from the project's repository."
            ),
        }
    }
}

impl<E> TaskRecorder<E>
where
    E: IsolationEngine + Clone + 'static,
{
    pub(super) async fn suspend_sandbox(&self, task: &Task) -> Suspension {
        // Everything this machine holds open in the guest is closed first. An agent
        // channel or a port relay is a connection the guest is still serving, and a
        // guest with something to serve does not quiesce for a graceful stop — which
        // is what left a suspend waiting on a shutdown that never came.
        self.release_agent_channel(&task.id);
        self.release_ports(task);
        let Some(sandbox_id) = task.facts.sandbox_id.clone() else {
            return Suspension::Gone {
                error: "It has no sandbox to save".to_owned(),
            };
        };
        // Before the sandbox is stopped: the sign-in the turn refreshed lives in it, and it is
        // the only copy that was spent.
        self.keep_agent_sign_in(task).await;
        // The sandbox has to be still before it is packed, or the archive reads a tree
        // that is still being written and the pause keeps nothing. A sandbox that will
        // not stop is not a reason to throw its tree away: it stays on the host that
        // made it, and the record says so.
        match self.isolation.stop_work(sandbox_id.clone()).await {
            Ok(()) => {}
            // An engine that cannot find the sandbox to stop has none to archive either:
            // this is an absence, not a failure to preserve one.
            Err(error) if error.is_missing_sandbox() => {
                return Suspension::Gone {
                    error: format!("Its sandbox is gone ({error})"),
                };
            }
            Err(error) => {
                tracing::error!(
                    task_id = %task.id,
                    %error,
                    "a task's sandbox did not stop; nothing is archived and nothing is released"
                );
                return Suspension::Kept {
                    sandbox: sandbox_id,
                    error: format!("Its sandbox did not stop ({error})"),
                };
            }
        }
        match self
            .isolation
            .suspend(
                sandbox_id.clone(),
                capsule_name(&task.id),
                self.capsules_dir.clone(),
            )
            .await
        {
            Ok(path) => Suspension::Saved(path.to_string_lossy().into_owned()),
            Err(error) if error.is_missing_sandbox() => Suspension::Gone {
                error: format!("Its sandbox is gone ({error})"),
            },
            Err(error) if error.is_out_of_disk() => {
                tracing::error!(
                    task_id = %task.id,
                    capsules = %self.capsules_dir.display(),
                    %error,
                    "no room to save a task's sandbox; it is kept rather than released"
                );
                Suspension::KeptForLackOfDisk {
                    sandbox: sandbox_id,
                    detail: error.to_string(),
                }
            }
            // A host that did not answer is not a tree that is gone. Reporting it as
            // one would take the only copy of the work away from a task whose sandbox
            // may still be there, so the sandbox is kept and the failure says why.
            Err(error) => {
                tracing::error!(
                    task_id = %task.id,
                    capsules = %self.capsules_dir.display(),
                    %error,
                    "a task's sandbox could not be archived; it is kept rather than released"
                );
                Suspension::Kept {
                    sandbox: sandbox_id,
                    error: format!("Its sandbox could not be archived ({error})"),
                }
            }
        }
    }
}
