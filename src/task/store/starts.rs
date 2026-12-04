use super::*;

use crate::task::is_due;

// A start is claimed in three steps, so the decision can be shared and the atomic
// write can be the only thing a backend owns: read the task with the append position
// it stood at, decide in Rust, then append the claim only if that position still
// holds. The verdict is pure, so a second store decides exactly as this one does.

// What one read of a task says a claim should do.
enum ClaimVerdict {
    // This caller's own claim is the one the task holds: the write that was retried
    // already landed, so it is recognised rather than written again.
    AlreadyClaimed,
    // The task is due and unclaimed; append the claim.
    Claim,
    // Somebody else holds it, the task is no longer claimable, or this claim id was
    // written and has since been consumed or replaced.
    Refuse,
}

// The common eligibility rule, asked by every backend from the read it just made and
// touching no I/O of its own. `was_recorded` is the claim id's presence in the log,
// which is what tells a retry of an old claim from a fresh one. The active claim is
// the caller's only when both its id and its owner match, so a replayed id from
// another owner is not mistaken for ownership.
fn claim_verdict(task: &Task, claim_id: &str, owner: &str, was_recorded: bool) -> ClaimVerdict {
    match task.facts.active_start_claim() {
        Some(active) if active.id.as_str() == claim_id && active.owner.as_str() == owner => {
            ClaimVerdict::AlreadyClaimed
        }
        Some(_) => ClaimVerdict::Refuse,
        // A claim id the log holds but the task no longer does is one that produced a
        // run or was given back: a retry of it must not confer ownership again.
        None if was_recorded => ClaimVerdict::Refuse,
        None if is_due(task) && !task.facts.accepted => ClaimVerdict::Claim,
        None => ClaimVerdict::Refuse,
    }
}

// A guarded write re-reads when the append position moved under it, so a start that
// races ordinary work is retried a bounded number of times before the caller is told
// there was nothing to claim. The bound is what stops a task that is being written to
// continuously from holding an admission pass.
const CLAIM_ATTEMPTS: usize = 4;

impl TaskStore {
    // The bounded start: decide from one read of the task, then append the claim only
    // if the task has not changed under it. A caller that loses the race re-reads and
    // the same rule refuses it, so only one caller records a claim. A retry with the
    // same claim id recognises the write it already made, or refuses if that claim was
    // consumed or replaced; a lost acknowledgment never becomes a second claim.
    pub async fn claim_start(
        &self,
        task_id: &str,
        claim_id: &str,
        owner: &str,
    ) -> Result<Option<Task>, TaskError> {
        for _ in 0..CLAIM_ATTEMPTS {
            let Some(read) = self.read_claim(task_id, claim_id).await? else {
                return Ok(None);
            };
            match claim_verdict(&read.task, claim_id, owner, read.was_recorded) {
                ClaimVerdict::AlreadyClaimed => {
                    // The active claim and the recorded flag come from one snapshot, so
                    // the claim that holds the task is the same one the log holds.
                    debug_assert!(read.was_recorded, "an active claim must be recorded");
                    return Ok(Some(read.task));
                }
                ClaimVerdict::Refuse => return Ok(None),
                ClaimVerdict::Claim => {
                    if self
                        .claim_if_current(task_id, read.revision, claim_id, owner)
                        .await?
                    {
                        // Ownership comes from the latest kept snapshot, not from the
                        // write's success: the claim may have been spent or replaced
                        // between the two.
                        return self.read_active_claim(task_id, claim_id, owner).await;
                    }
                    // The guard refused: the task was removed, the log moved, or this
                    // claim id landed between the read and the write. Read again and
                    // let the verdict say which, so a moved log is retried and every
                    // other reason stops.
                }
            }
        }
        Ok(None)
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
