use super::claim::TaskRevision;
use super::journey::{HandoffStageClaim, JourneyBackend};
use super::*;

const HANDOFF_ATTEMPTS: usize = 4;

pub(crate) struct HandoffCandidate {
    pub(crate) task: Task,
    pub(crate) events: Vec<(i64, TaskHistoryEvent)>,
    pub(crate) checkpoint_path: String,
    pub(crate) already_staged: bool,
    revision: TaskRevision,
}

pub(crate) enum HandoffInspection {
    Candidate(Box<HandoffCandidate>),
    Committed,
    Missing,
    Foreign,
    NotPaused,
    NoCheckpoint,
    Conflict,
    Collision,
}

pub(crate) enum HandoffStage {
    Staged { created: bool },
    AlreadyStaged,
    Contended,
    Collision,
}

pub(crate) enum HandoffCommit {
    Committed { created: bool },
    Missing,
    Foreign,
    Conflict,
    Contended,
}

enum LastTransfer {
    Staged {
        transfer_id: String,
        destination: String,
    },
    Committed {
        transfer_id: String,
        destination: String,
    },
    Abandoned,
}

fn latest_transfer(events: &[(i64, TaskHistoryEvent)]) -> Option<LastTransfer> {
    events.iter().rev().find_map(|(_, event)| match event {
        TaskHistoryEvent::TransferStaged {
            transfer_id,
            destination,
            ..
        } => Some(LastTransfer::Staged {
            transfer_id: transfer_id.clone(),
            destination: destination.clone(),
        }),
        TaskHistoryEvent::TransferCommitted {
            transfer_id,
            destination,
        } => Some(LastTransfer::Committed {
            transfer_id: transfer_id.clone(),
            destination: destination.clone(),
        }),
        TaskHistoryEvent::TransferAbandoned { .. } => Some(LastTransfer::Abandoned),
        _ => None,
    })
}

fn founder(events: &[(i64, TaskHistoryEvent)]) -> Option<&str> {
    events.iter().find_map(|(_, event)| match event {
        TaskHistoryEvent::IntentExpressed { operator_id, .. } => Some(operator_id.as_str()),
        _ => None,
    })
}

impl TaskState {
    async fn transfer_task_ids(&self, transfer_id: &str) -> Result<Vec<String>, TaskError> {
        match self {
            Self::Sqlite(store) => sqlx::query_scalar(
                "SELECT DISTINCT task_id FROM task_event_logs \
                 WHERE event_type IN ('transfer_staged', 'transfer_committed') \
                   AND json_extract(payload, '$.data.transfer_id') = ?1 ORDER BY task_id",
            )
            .bind(transfer_id)
            .fetch_all(&store.pool)
            .await
            .map_err(TaskError::Database),
            Self::Postgres(state) => state.transfer_task_ids(transfer_id).await,
        }
    }

    pub(crate) async fn inspect_handoff(
        &self,
        owner: &str,
        task_id: &str,
        transfer_id: &str,
    ) -> Result<HandoffInspection, TaskError> {
        let Some(kept) = JourneyBackend::read_kept(self, task_id).await? else {
            return Ok(HandoffInspection::Missing);
        };
        let events = self.events(task_id).await?;
        let Some(task) = self.get(task_id).await? else {
            return Ok(HandoffInspection::Missing);
        };
        if founder(&events) != Some(owner) && task.operator_id() != Some(owner) {
            return Ok(HandoffInspection::Foreign);
        }
        let facts = &task.facts;
        let transfer = latest_transfer(&events);
        if !kept.kept {
            if let Some(LastTransfer::Committed {
                transfer_id: committed,
                destination,
            }) = transfer
                && committed == transfer_id
                && destination == owner
            {
                return Ok(HandoffInspection::Committed);
            }
            return Ok(HandoffInspection::Missing);
        }
        if facts.accepted {
            return Ok(HandoffInspection::NotPaused);
        }
        let other_tasks = self.transfer_task_ids(transfer_id).await?;
        if other_tasks.iter().any(|id| id != task_id) {
            return Ok(HandoffInspection::Collision);
        }
        if facts.execution_pause_reason == Some(TaskExecutionPauseReason::Transfer) {
            return Ok(match transfer {
                Some(LastTransfer::Staged {
                    transfer_id: staged,
                    destination,
                }) if staged == transfer_id && destination == owner => {
                    let Some(checkpoint_path) = facts.capsule_path.clone().filter(|_| {
                        facts.has_capsule
                            && !facts.capsule_path.as_deref().is_none_or(str::is_empty)
                    }) else {
                        return Ok(HandoffInspection::NoCheckpoint);
                    };
                    HandoffInspection::Candidate(Box::new(HandoffCandidate {
                        task,
                        events,
                        checkpoint_path,
                        already_staged: true,
                        revision: kept.revision,
                    }))
                }
                _ => HandoffInspection::Conflict,
            });
        }
        if facts.execution_status != TaskExecutionStatus::Paused
            || facts
                .execution_pause_reason
                .as_ref()
                .is_some_and(TaskExecutionPauseReason::is_out_of_play)
            || facts.has_sandbox
            || facts.launching_sandbox_id.is_some()
            || facts.releasing_sandbox_id.is_some()
            || facts.active_start_claim().is_some()
            || facts.arrived_from.is_some()
        {
            return Ok(HandoffInspection::NotPaused);
        }
        let Some(checkpoint_path) = facts
            .capsule_path
            .clone()
            .filter(|path| facts.has_capsule && !path.is_empty())
        else {
            return Ok(HandoffInspection::NoCheckpoint);
        };
        Ok(HandoffInspection::Candidate(Box::new(HandoffCandidate {
            task,
            events,
            checkpoint_path,
            already_staged: false,
            revision: kept.revision,
        })))
    }

    pub(crate) async fn stage_handoff(
        &self,
        candidate: &HandoffCandidate,
        owner: &str,
        transfer_id: &str,
    ) -> Result<HandoffStage, TaskError> {
        if candidate.already_staged {
            return Ok(HandoffStage::AlreadyStaged);
        }
        let facts = &candidate.task.facts;
        let event = TaskHistoryEvent::TransferStaged {
            transfer_id: transfer_id.to_owned(),
            destination: owner.to_owned(),
            execution_status: TaskExecutionStatus::Paused,
            execution_pause_reason: TaskExecutionPauseReason::Transfer,
            execution_mode: facts.execution_mode,
            has_sandbox: facts.has_sandbox,
            has_capsule: facts.has_capsule,
            capsule_path: Some(candidate.checkpoint_path.clone()),
        };
        match JourneyBackend::claim_handoff_stage(
            self,
            &candidate.task.id,
            candidate.revision,
            transfer_id,
            &event,
        )
        .await?
        {
            HandoffStageClaim::Staged => Ok(HandoffStage::Staged { created: true }),
            HandoffStageClaim::Contended => Ok(HandoffStage::Contended),
            HandoffStageClaim::TransferInUse => Ok(HandoffStage::Collision),
        }
    }

    pub(crate) async fn commit_handoff(
        &self,
        owner: &str,
        task_id: &str,
        transfer_id: &str,
    ) -> Result<HandoffCommit, TaskError> {
        for _ in 0..HANDOFF_ATTEMPTS {
            let Some(kept) = JourneyBackend::read_kept(self, task_id).await? else {
                return Ok(HandoffCommit::Missing);
            };
            let events = self.events(task_id).await?;
            let Some(task) = self.get(task_id).await? else {
                return Ok(HandoffCommit::Missing);
            };
            if founder(&events) != Some(owner) && task.operator_id() != Some(owner) {
                return Ok(HandoffCommit::Foreign);
            }
            let committed = events.iter().rev().find_map(|(_, event)| match event {
                TaskHistoryEvent::TransferCommitted {
                    transfer_id,
                    destination,
                } => Some((transfer_id.as_str(), destination.as_str())),
                _ => None,
            });
            if let Some((committed_id, destination)) = committed
                && committed_id == transfer_id
                && destination == owner
            {
                return Ok(HandoffCommit::Committed { created: false });
            }
            if !kept.kept {
                return Ok(HandoffCommit::Missing);
            }
            if task.facts.accepted
                || task.facts.execution_status != TaskExecutionStatus::Paused
                || task.facts.execution_pause_reason != Some(TaskExecutionPauseReason::Transfer)
            {
                return Ok(HandoffCommit::Conflict);
            }
            let staged = matches!(
                latest_transfer(&events),
                Some(LastTransfer::Staged { transfer_id: staged, destination })
                    if staged == transfer_id && destination == owner
            );
            if !staged {
                return Ok(HandoffCommit::Conflict);
            }
            let other_tasks = self.transfer_task_ids(transfer_id).await?;
            if other_tasks.iter().any(|id| id != task_id) {
                return Ok(HandoffCommit::Conflict);
            }
            let event = TaskHistoryEvent::TransferCommitted {
                transfer_id: transfer_id.to_owned(),
                destination: owner.to_owned(),
            };
            if JourneyBackend::append_handoff(self, task_id, kept.revision, &event).await? {
                return Ok(HandoffCommit::Committed { created: true });
            }
        }
        Ok(HandoffCommit::Contended)
    }
}
