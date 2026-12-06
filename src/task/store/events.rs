use super::*;

use super::threads::instruction_wake;
use sqlx::{Sqlite, Transaction};
use uuid::Uuid;

use crate::task::{
    Task, TaskError, TaskExecutionMode, TaskExecutionStatus, TaskHistoryEvent, TaskInput,
    TaskInputSource,
};

// A run's start, and the task as it was read under the lock that wrote it: `before`
// is the task the turn's command is rendered from, `after` the task once
// TurnStarted is recorded.
pub struct RunStart {
    pub before: Task,
    pub after: Task,
}

impl TaskStore {
    pub async fn append_events(
        &self,
        task_id: &str,
        events: &[TaskHistoryEvent],
    ) -> Result<Task, TaskError> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(TaskError::Database)?;
        Self::write_events(&mut transaction, task_id, events).await?;
        let task = Self::read_task(&mut transaction, task_id).await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(task)
    }

    // The read that decides what the turn is given happens under the same lock that
    // commits TurnStarted: an input cannot fall between the turn it arrived for
    // and the next turn's pending inputs. The run starts only on the task the command
    // was prepared for -- still in play and on the same sandbox the caller prepared --
    // and the command is rendered from `before` after the lock is gone. An accepted
    // task cannot reach here: `accept_review` requires the task to be
    // stopped, and `start_operator` resolves its review threads before provisioning.
    pub async fn record_run_start(
        &self,
        task_id: &str,
        turn_id: &str,
        sandbox_id: &str,
        execution_mode: TaskExecutionMode,
        answering_thread_id: Option<String>,
    ) -> Result<RunStart, TaskError> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(TaskError::Database)?;
        let Some(before) = Self::read_task_if_kept(&mut transaction, task_id).await? else {
            transaction.rollback().await.map_err(TaskError::Database)?;
            return Err(TaskError::OperationRejected(
                "this task is no longer in play",
            ));
        };
        if before.facts.sandbox_id.as_deref() != Some(sandbox_id) {
            transaction.rollback().await.map_err(TaskError::Database)?;
            return Err(TaskError::OperationRejected(
                "the task's sandbox changed while its run was being prepared",
            ));
        }
        Self::write_events(
            &mut transaction,
            task_id,
            &[TaskHistoryEvent::TurnStarted {
                execution_status: TaskExecutionStatus::Running,
                turn_id: turn_id.to_owned(),
                sandbox_id: sandbox_id.to_owned(),
                execution_mode,
                answering_thread_id,
            }],
        )
        .await?;
        let after = Self::read_task(&mut transaction, task_id).await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(RunStart { before, after })
    }

    // A run's ending is a fact about one attempt. It is accepted only while the run
    // is the task's newest and has no ending of its own recorded yet, read and
    // written under one lock: a callback that arrives after a later attempt began,
    // or a replay of an ending already consumed, must not pause, fail or continue a
    // task it no longer owns.
    pub async fn record_run_outcome(
        &self,
        task_id: &str,
        turn_id: &str,
        events: &[TaskHistoryEvent],
    ) -> Result<Option<Task>, TaskError> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(TaskError::Database)?;
        if !run_can_settle(&mut transaction, task_id, turn_id).await? {
            transaction.rollback().await.map_err(TaskError::Database)?;
            return Ok(None);
        }
        let mut events = events.to_vec();
        // An instruction a run never read has no turn left to read it in, so a pause
        // that ends the turn would record it and leave nothing to wake the task for
        // it. The instruction a run has not seen is exactly the one in
        // `pending_inputs`, and the one write that records the pause reads it here,
        // under the same lock, and queues the next turn instead. A notice or a
        // reaction is not an instruction and waits for a turn that starts for another
        // reason. A limit, a shutdown, a transfer and a deliberate stop are waits
        // something else owns, so they keep their outcome.
        if has_yielding_pause(&events) {
            let task = Self::read_task(&mut transaction, task_id).await?;
            let unread: Vec<&TaskInput> = task
                .facts
                .pending_inputs
                .iter()
                .filter(|input| input.is_instruction())
                .collect();
            // The operator's words open the turn when there are any; pull requests that
            // changed alone open it with what changed, which is what that input says.
            // A reply in a thread is the operator's words too, read from the thread.
            let wake = if !task.facts.pending_replies.is_empty()
                || unread
                    .iter()
                    .any(|input| !matches!(input.source, TaskInputSource::PullRequests { .. }))
            {
                Some(instruction_wake(
                    &Self::inputs_in(&mut transaction, &task).await?,
                ))
            } else {
                unread.last().map(|input| input.body.clone())
            };
            if let Some(wake) = wake {
                events.push(TaskHistoryEvent::ExecutionQueued {
                    execution_status: TaskExecutionStatus::Pending,
                    opening: Some(wake),
                });
            }
        }
        Self::write_events(&mut transaction, task_id, &events).await?;
        let task = Self::read_task(&mut transaction, task_id).await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(Some(task))
    }

    // The same predicate as the write, for a caller that only wants to know before
    // touching a sandbox: a duplicate or superseded ending can be dropped here
    // without suspending or releasing anything.
    pub async fn run_can_settle(&self, task_id: &str, turn_id: &str) -> Result<bool, TaskError> {
        let mut transaction = self.pool.begin().await.map_err(TaskError::Database)?;
        let can_settle = run_can_settle(&mut transaction, task_id, turn_id).await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(can_settle)
    }

    pub async fn events(&self, task_id: &str) -> Result<Vec<(i64, TaskHistoryEvent)>, TaskError> {
        read_history(&self.pool, task_id).await
    }

    // A wait on pull requests ends once, on what is read under the write lock: a message
    // that lands while the provider is being asked is what the next turn opens with, and
    // a wake, a review or a stop decided from an older read must not be written over it.
    // `decide` sees the task and its history as they are now, and says whether it is
    // still the wait it was asked about; nothing is written unless the task is still
    // stopped on its pull requests.
    pub async fn record_pull_request_look(
        &self,
        task_id: &str,
        decide: impl FnOnce(&Task, &[(i64, TaskHistoryEvent)]) -> Vec<TaskHistoryEvent>,
    ) -> Result<Option<Task>, TaskError> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(TaskError::Database)?;
        let events = match Self::read_task_if_kept(&mut transaction, task_id).await? {
            Some(task) if task.watches_pull_requests() => {
                decide(&task, &read_history(&mut *transaction, task_id).await?)
            }
            _ => Vec::new(),
        };
        if events.is_empty() {
            transaction.rollback().await.map_err(TaskError::Database)?;
            return Ok(None);
        }
        Self::write_events(&mut transaction, task_id, &events).await?;
        let task = Self::read_task(&mut transaction, task_id).await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(Some(task))
    }

    // Every body the log holds, as it was written. A picture is named by a body and not
    // by a field of one, so a caller asking what anything still names reads these rather
    // than a walk over the kinds of event this module happens to understand.
    pub async fn payloads(&self) -> Result<Vec<String>, TaskError> {
        sqlx::query_scalar("SELECT payload FROM task_event_logs")
            .fetch_all(&self.pool)
            .await
            .map_err(TaskError::Database)
    }

    pub(super) async fn write_recorded_events(
        transaction: &mut Transaction<'_, Sqlite>,
        task_id: &str,
        events: &[(i64, TaskHistoryEvent)],
    ) -> Result<(), TaskError> {
        for (recorded_at_ms, event) in events {
            let payload = serde_json::to_string(event).map_err(TaskError::HistoryData)?;
            sqlx::query(
                r#"
                INSERT INTO task_event_logs (id, task_id, recorded_at_ms, payload)
                VALUES (?1, ?2, ?3, ?4)
            "#,
            )
            .bind(Uuid::new_v4().to_string())
            .bind(task_id)
            .bind(recorded_at_ms)
            .bind(payload)
            .execute(&mut **transaction)
            .await
            .map_err(TaskError::Database)?;
        }
        Ok(())
    }

    pub(super) async fn write_events(
        transaction: &mut Transaction<'_, Sqlite>,
        task_id: &str,
        events: &[TaskHistoryEvent],
    ) -> Result<(), TaskError> {
        for event in events {
            let payload = serde_json::to_string(event).map_err(TaskError::HistoryData)?;
            sqlx::query(
                r#"
                INSERT INTO task_event_logs (id, task_id, recorded_at_ms, payload)
                VALUES (?1, ?2, ?3, ?4)
            "#,
            )
            .bind(Uuid::new_v4().to_string())
            .bind(task_id)
            .bind(now_ms())
            .bind(payload)
            .execute(&mut **transaction)
            .await
            .map_err(TaskError::Database)?;
        }
        Ok(())
    }
}

async fn read_history<'e>(
    executor: impl sqlx::Executor<'e, Database = Sqlite>,
    task_id: &str,
) -> Result<Vec<(i64, TaskHistoryEvent)>, TaskError> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT recorded_at_ms, payload FROM task_event_logs WHERE task_id = ? ORDER BY sequence",
    )
    .bind(task_id)
    .fetch_all(executor)
    .await
    .map_err(TaskError::Database)?;
    rows.into_iter()
        .map(|(recorded_at_ms, payload)| {
            serde_json::from_str(&payload)
                .map(|event| (recorded_at_ms, event))
                .map_err(TaskError::HistoryData)
        })
        .collect()
}

// The predicate an outcome write consumes and a preflight reads: the task's newest
// started run is this one, it carries no TurnEnded yet, and the tracker has not ended
// the work since it started. The newest run is read from the same events that record
// it, and the ended marker is the outcome itself, so nothing new has to be kept in step.
pub(super) async fn run_can_settle(
    transaction: &mut Transaction<'_, Sqlite>,
    task_id: &str,
    turn_id: &str,
) -> Result<bool, TaskError> {
    let latest: Option<String> = sqlx::query_scalar(
        r#"
        SELECT payload ->> '$.data.turn_id'
        FROM task_event_logs
        WHERE task_id = ?1 AND event_type = 'turn_started'
        ORDER BY sequence DESC LIMIT 1
        "#,
    )
    .bind(task_id)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(TaskError::Database)?;
    if latest.as_deref() != Some(turn_id) {
        return Ok(false);
    }
    let already_ended: Option<i64> = sqlx::query_scalar(
        r#"
        SELECT 1
        FROM task_event_logs
        WHERE task_id = ?1
          AND event_type = 'turn_ended'
          AND payload ->> '$.data.turn_id' = ?2
        LIMIT 1
        "#,
    )
    .bind(task_id)
    .bind(turn_id)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(TaskError::Database)?;
    if already_ended.is_some() {
        return Ok(false);
    }
    // A stop from the tracker does not end the turn it interrupts, and that turn's own
    // ending can still arrive after it. Settling it then would write a pause over the
    // tracker's, and put back in play a task nothing adopts again.
    let paused_since_start: Option<String> = sqlx::query_scalar(
        r#"
        SELECT payload
        FROM task_event_logs
        WHERE task_id = ?1
          AND event_type = 'execution_paused'
          AND sequence > (
            SELECT MAX(sequence) FROM task_event_logs
            WHERE task_id = ?1 AND event_type = 'turn_started'
          )
        ORDER BY sequence DESC
        LIMIT 1
        "#,
    )
    .bind(task_id)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(TaskError::Database)?;
    let ended_in_tracker = match paused_since_start {
        Some(payload) => matches!(
            serde_json::from_str(&payload).map_err(TaskError::HistoryData)?,
            TaskHistoryEvent::ExecutionPaused { execution_pause_reason, .. }
                if execution_pause_reason.is_out_of_play()
        ),
        None => false,
    };
    Ok(!ended_in_tracker)
}

// The endings an operator's message already wakes after the fact: an unanswered
// question, and a wait on pull requests. They are
// the pauses that stop the task on something the operator can act on, so an input
// that reached the task mid-turn takes the place of that second action.
fn has_yielding_pause(events: &[TaskHistoryEvent]) -> bool {
    events.iter().any(|event| {
        matches!(
            event,
            TaskHistoryEvent::ExecutionPaused {
                execution_pause_reason: TaskExecutionPauseReason::AwaitingOperator
                    | TaskExecutionPauseReason::AwaitingReviewChecks,
                ..
            }
        )
    })
}
