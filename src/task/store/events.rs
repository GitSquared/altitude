use super::*;

use super::threads::instruction_wake;
use sqlx::{Sqlite, Transaction};
use uuid::Uuid;

use crate::task::{
    Task, TaskError, TaskExecutionMode, TaskExecutionStatus, TaskHistoryEvent, TaskInput,
    TaskInputSource,
};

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

    pub async fn run_can_settle(&self, task_id: &str, turn_id: &str) -> Result<bool, TaskError> {
        let mut transaction = self.pool.begin().await.map_err(TaskError::Database)?;
        let can_settle = run_can_settle(&mut transaction, task_id, turn_id).await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(can_settle)
    }

    pub async fn events(&self, task_id: &str) -> Result<Vec<(i64, TaskHistoryEvent)>, TaskError> {
        read_history(&self.pool, task_id).await
    }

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
