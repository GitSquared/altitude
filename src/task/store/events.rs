use super::*;

use super::signals::render_inputs;
use sqlx::{Sqlite, Transaction};
use uuid::Uuid;

use crate::task::{Task, TaskError, TaskHistoryEvent, TaskInput};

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

    // A run's ending is a fact about one attempt. It is accepted only while the run
    // is the task's newest and has no ending of its own recorded yet, read and
    // written under one lock: a callback that arrives after a later attempt began,
    // or a replay of an ending already consumed, must not pause, fail or continue a
    // task it no longer owns.
    pub async fn record_run_outcome(
        &self,
        task_id: &str,
        agent_run_id: &str,
        events: &[TaskHistoryEvent],
    ) -> Result<Option<Task>, TaskError> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(TaskError::Database)?;
        if !run_can_settle(&mut transaction, task_id, agent_run_id).await? {
            transaction.rollback().await.map_err(TaskError::Database)?;
            return Ok(None);
        }
        let mut events = events.to_vec();
        // An input a run never read has no turn left to read it in, so a pause that
        // ends the turn would record the message and leave nothing to wake the task
        // for it. The message a run has not seen is exactly `pending_inputs`, and the
        // one write that records the pause reads it here, under the same lock, and
        // queues the next turn instead. A limit, a shutdown, a transfer and a
        // deliberate stop are waits something else owns, so they keep their outcome.
        if has_yielding_pause(&events) {
            let task = Self::read_task(&mut transaction, task_id).await?;
            if !task.facts.pending_inputs.is_empty() {
                let inputs = Self::inputs_in(&mut transaction, &task).await?;
                events.extend(TaskHistoryEvent::held_review_cleared(
                    &task,
                    "an input the agent had not read arrived while its review was held",
                ));
                events.push(TaskHistoryEvent::ExecutionQueued {
                    execution_status: TaskExecutionStatus::Pending,
                    wake: Some(unread_input_prompt(inputs)),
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
    pub async fn run_can_settle(
        &self,
        task_id: &str,
        agent_run_id: &str,
    ) -> Result<bool, TaskError> {
        let mut transaction = self.pool.begin().await.map_err(TaskError::Database)?;
        let can_settle = run_can_settle(&mut transaction, task_id, agent_run_id).await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(can_settle)
    }

    pub async fn events(&self, task_id: &str) -> Result<Vec<(i64, TaskHistoryEvent)>, TaskError> {
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT recorded_at_ms, payload FROM task_event_logs WHERE task_id = ? ORDER BY sequence",
        )
        .bind(task_id)
        .fetch_all(&self.pool)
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

// The predicate an outcome write consumes and a preflight reads: the task's newest
// started run is this one, and it carries no AgentRunEnded yet. The newest run is
// read from the same events that record it, and the ended marker is the outcome
// itself, so nothing new has to be kept in step.
async fn run_can_settle(
    transaction: &mut Transaction<'_, Sqlite>,
    task_id: &str,
    agent_run_id: &str,
) -> Result<bool, TaskError> {
    let latest: Option<String> = sqlx::query_scalar(
        r#"
        SELECT payload ->> '$.data.agent_run_id'
        FROM task_event_logs
        WHERE task_id = ?1 AND event_type = 'agent_run_started'
        ORDER BY sequence DESC LIMIT 1
        "#,
    )
    .bind(task_id)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(TaskError::Database)?;
    if latest.as_deref() != Some(agent_run_id) {
        return Ok(false);
    }
    let already_ended: Option<i64> = sqlx::query_scalar(
        r#"
        SELECT 1
        FROM task_event_logs
        WHERE task_id = ?1
          AND event_type = 'agent_run_ended'
          AND payload ->> '$.data.agent_run_id' = ?2
        LIMIT 1
        "#,
    )
    .bind(task_id)
    .bind(agent_run_id)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(TaskError::Database)?;
    Ok(already_ended.is_none())
}

// The endings an operator's message already wakes after the fact: an unanswered
// question, an agent that went quiet, and a review the machine is holding. They are
// the pauses that stop the task on something the operator can act on, so an input
// that reached the task mid-turn takes the place of that second action.
fn has_yielding_pause(events: &[TaskHistoryEvent]) -> bool {
    events.iter().any(|event| {
        matches!(
            event,
            TaskHistoryEvent::ExecutionPaused {
                execution_pause_reason: TaskExecutionPauseReason::AwaitingOperator
                    | TaskExecutionPauseReason::AgentWentQuiet
                    | TaskExecutionPauseReason::AwaitingReviewChecks,
                ..
            }
        )
    })
}

// What the queued turn opens with, in the same words a message that arrived after a
// pause would be given. The prompt names the whole expressed intent rather than only
// the new input, because the next run's context does the same and the two must not
// disagree about what the task has been told.
fn unread_input_prompt(inputs: Vec<TaskInput>) -> String {
    format!(
        "The operator sent a new message. Read it and the task, answer through a signal              if needed, and continue autonomously.\n\nExpressed intent so far:\n{}",
        render_inputs(&inputs)
    )
}
