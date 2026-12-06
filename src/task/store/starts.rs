use super::claim::{ClaimOutcome, claim};
use super::*;

// A start is claimed in three steps, so the decision can be shared and the atomic
// write can be the only thing a backend owns: read the task with the append position
// it stood at, decide in Rust, then append the claim only if that position still
// holds. The verdict and the bounded retry live in `claim`, over any backend.

impl TaskStore {
    // The bounded start: decide from one read of the task, then append the claim only
    // if the task has not changed under it. A caller that loses the race re-reads and
    // the same rule refuses it, so only one caller records a claim. A retry with the
    // same claim id recognises the write it already made, or refuses if that claim was
    // consumed or replaced; a lost acknowledgment never becomes a second claim. The
    // task comes from the backend's own projection once ownership is confirmed.
    pub async fn claim_start(
        &self,
        task_id: &str,
        claim_id: &str,
        owner: &str,
    ) -> Result<Option<Task>, TaskError> {
        match claim(self, task_id, claim_id, owner).await? {
            ClaimOutcome::Applied | ClaimOutcome::Held => {
                // Ownership comes from the latest kept snapshot, not from the write's
                // success: the claim may have been spent or replaced between the two.
                self.read_active_claim(task_id, claim_id, owner).await
            }
            ClaimOutcome::Refused => Ok(None),
        }
    }

    // Give back the claim this caller holds. A claim that is no longer the active one
    // — because the run it produced has started, or a newer claim replaced it — is
    // left alone: a caller releases its own fact, never another's. Returns the task
    // as it stands once the release has been considered.
    pub async fn relinquish_start(
        &self,
        task_id: &str,
        claim_id: &str,
    ) -> Result<Option<Task>, TaskError> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(TaskError::Database)?;
        let active: Option<String> = sqlx::query_scalar(
            r#"
            SELECT json_extract(payload, '$.data.claim_id')
            FROM task_event_logs
            WHERE task_id = ?1
              AND event_type = 'start_claimed'
              AND sequence > COALESCE((
                  SELECT MAX(sequence) FROM task_event_logs
                  WHERE task_id = ?1
                    AND event_type IN ('start_relinquished', 'turn_started')
              ), 0)
            ORDER BY sequence DESC LIMIT 1
            "#,
        )
        .bind(task_id)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(TaskError::Database)?;
        if active.as_deref() != Some(claim_id) {
            transaction.commit().await.map_err(TaskError::Database)?;
            return Ok(None);
        }
        Self::write_events(
            &mut transaction,
            task_id,
            &[TaskHistoryEvent::StartRelinquished {
                claim_id: claim_id.to_owned(),
            }],
        )
        .await?;
        let task = Self::read_task(&mut transaction, task_id).await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(Some(task))
    }

    // Reserve a task for a handover, in one transaction with the staged write. A start
    // claim that committed first is read here and stops the staging; a staged write
    // that committed first leaves the task Paused, which its own due rule stops a
    // claim from.
    pub async fn begin_transfer(
        &self,
        task_id: &str,
        transfer_id: &str,
        peer: &str,
    ) -> Result<TransferStaging, TaskError> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(TaskError::Database)?;
        let Some(task) = Self::read_task_if_kept(&mut transaction, task_id).await? else {
            transaction.commit().await.map_err(TaskError::Database)?;
            return Ok(TransferStaging::Missing);
        };
        let is_staged =
            task.facts.execution_pause_reason == Some(TaskExecutionPauseReason::Transfer);
        if is_staged && !task.facts.has_sandbox {
            transaction.commit().await.map_err(TaskError::Database)?;
            return Ok(TransferStaging::AlreadyStopped(task));
        }
        if !is_staged && task.facts.active_start_claim().is_some() {
            transaction.commit().await.map_err(TaskError::Database)?;
            return Ok(TransferStaging::Starting);
        }
        Self::write_events(
            &mut transaction,
            task_id,
            &[TaskHistoryEvent::TransferStaged {
                transfer_id: transfer_id.to_owned(),
                destination: peer.to_owned(),
                execution_status: TaskExecutionStatus::Paused,
                execution_pause_reason: TaskExecutionPauseReason::Transfer,
                execution_mode: task.facts.execution_mode,
                has_sandbox: task.facts.has_sandbox,
                has_capsule: task.facts.has_capsule,
                capsule_path: task.facts.capsule_path.clone(),
            }],
        )
        .await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        // The task as read before the staged write: the sandbox it names is the one the
        // staging was decided from, so the caller suspends it rather than one named by
        // a read taken before the lock.
        Ok(TransferStaging::Staged(task))
    }
}
