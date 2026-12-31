// The SQLite answer to the journey contract: the same read -> decide -> commit shape,
// over the append log the resident store already keeps. The decision lives in
// `super`; this owns the projection and the guarded write only.

use sqlx::Sqlite;
use std::slice;

use super::super::TaskStore;
use super::super::claim::TaskRevision;
use super::{HandoffStageClaim, KeptRead, SettleRead, StartDraft, StartRead};
use crate::task::{TaskError, TaskHistoryEvent};

impl TaskStore {
    pub(super) async fn read_start(
        &self,
        task_id: &str,
        turn_id: &str,
    ) -> Result<Option<StartRead>, TaskError> {
        sqlite_read_start(&self.pool, task_id, turn_id).await
    }

    pub(super) async fn append_start(
        &self,
        task_id: &str,
        expected: TaskRevision,
        draft: &StartDraft,
    ) -> Result<bool, TaskError> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(TaskError::Database)?;
        let Some(read) = sqlite_read_start(&mut *transaction, task_id, &draft.turn_id).await?
        else {
            transaction.rollback().await.map_err(TaskError::Database)?;
            return Ok(false);
        };
        if !read.kept
            || read.turn_recorded
            || read.revision != expected
            || read.sandbox_id.as_deref() != Some(draft.sandbox_id.as_str())
        {
            transaction.rollback().await.map_err(TaskError::Database)?;
            return Ok(false);
        }
        Self::write_events(&mut transaction, task_id, &[draft.event()]).await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(true)
    }

    pub(super) async fn read_settle(
        &self,
        task_id: &str,
        turn_id: &str,
    ) -> Result<Option<SettleRead>, TaskError> {
        let mut transaction = self.pool.begin().await.map_err(TaskError::Database)?;
        let Some(task) = Self::read_task_optional(&mut transaction, task_id).await? else {
            return Ok(None);
        };
        let all_inputs = Self::inputs_in(&mut transaction, &task).await?;
        let newest_turn_id = sqlite_newest_turn(&mut *transaction, task_id).await?;
        let already_ended = sqlite_turn_ended(&mut *transaction, task_id, turn_id).await?;
        let ended_in_tracker = sqlite_ended_in_tracker(&mut *transaction, task_id).await?;
        let kept = sqlite_is_kept(&mut *transaction, task_id).await?;
        let revision = sqlite_revision(&mut *transaction, task_id).await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(Some(SettleRead {
            kept,
            newest_turn_id,
            already_ended,
            ended_in_tracker,
            pending_inputs: task.facts.pending_inputs,
            pending_replies: task.facts.pending_replies,
            all_inputs,
            revision: TaskRevision(revision.unwrap_or_default()),
        }))
    }

    pub(super) async fn append_settle(
        &self,
        task_id: &str,
        expected: TaskRevision,
        turn_id: &str,
        events: &[TaskHistoryEvent],
    ) -> Result<bool, TaskError> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(TaskError::Database)?;
        if !super::super::events::run_can_settle(&mut transaction, task_id, turn_id).await? {
            transaction.rollback().await.map_err(TaskError::Database)?;
            return Ok(false);
        }
        let revision = sqlite_revision(&mut *transaction, task_id).await?;
        if revision != Some(expected.0) {
            transaction.rollback().await.map_err(TaskError::Database)?;
            return Ok(false);
        }
        Self::write_events(&mut transaction, task_id, events).await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(true)
    }

    pub(super) async fn read_kept(&self, task_id: &str) -> Result<Option<KeptRead>, TaskError> {
        let mut transaction = self.pool.begin().await.map_err(TaskError::Database)?;
        let kept = sqlite_is_kept(&mut *transaction, task_id).await?;
        let revision = sqlite_revision(&mut *transaction, task_id).await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(revision.map(|revision| KeptRead {
            kept,
            revision: TaskRevision(revision),
        }))
    }

    pub(super) async fn append_guarded(
        &self,
        task_id: &str,
        expected: TaskRevision,
        events: &[TaskHistoryEvent],
    ) -> Result<bool, TaskError> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(TaskError::Database)?;
        let kept = sqlite_is_kept(&mut *transaction, task_id).await?;
        let revision = sqlite_revision(&mut *transaction, task_id).await?;
        if !kept || revision != Some(expected.0) {
            transaction.rollback().await.map_err(TaskError::Database)?;
            return Ok(false);
        }
        Self::write_events(&mut transaction, task_id, events).await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(true)
    }

    pub(super) async fn claim_handoff_stage(
        &self,
        task_id: &str,
        expected: TaskRevision,
        transfer_id: &str,
        event: &TaskHistoryEvent,
    ) -> Result<HandoffStageClaim, TaskError> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(TaskError::Database)?;
        let kept = sqlite_is_kept(&mut *transaction, task_id).await?;
        let revision = sqlite_revision(&mut *transaction, task_id).await?;
        if !kept || revision != Some(expected.0) {
            transaction.rollback().await.map_err(TaskError::Database)?;
            return Ok(HandoffStageClaim::Contended);
        }
        let other: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM task_event_logs WHERE task_id <> ?1 \
             AND event_type IN ('transfer_staged', 'transfer_committed') \
             AND json_extract(payload, '$.data.transfer_id') = ?2 LIMIT 1",
        )
        .bind(task_id)
        .bind(transfer_id)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(TaskError::Database)?;
        if other.is_some() {
            transaction.rollback().await.map_err(TaskError::Database)?;
            return Ok(HandoffStageClaim::TransferInUse);
        }
        Self::write_events(&mut transaction, task_id, slice::from_ref(event)).await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(HandoffStageClaim::Staged)
    }

    pub(super) async fn append_handoff(
        &self,
        task_id: &str,
        expected: TaskRevision,
        event: &TaskHistoryEvent,
    ) -> Result<bool, TaskError> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(TaskError::Database)?;
        let kept = sqlite_is_kept(&mut *transaction, task_id).await?;
        let revision = sqlite_revision(&mut *transaction, task_id).await?;
        if !kept || revision != Some(expected.0) {
            transaction.rollback().await.map_err(TaskError::Database)?;
            return Ok(false);
        }
        Self::write_events(&mut transaction, task_id, slice::from_ref(event)).await?;
        sqlx::query("UPDATE tasks SET removed_at_ms = ? WHERE id = ?")
            .bind(super::super::now_ms())
            .bind(task_id)
            .execute(&mut *transaction)
            .await
            .map_err(TaskError::Database)?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(true)
    }
}

#[derive(sqlx::FromRow)]
struct StartRow {
    kept: bool,
    sandbox_id: Option<String>,
    bound_sandbox_id: Option<String>,
    turn_recorded: bool,
    revision: i64,
}

async fn sqlite_read_start<'e, E>(
    executor: E,
    task_id: &str,
    turn_id: &str,
) -> Result<Option<StartRead>, TaskError>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    let row = sqlx::query_as::<_, StartRow>(
        r#"
        SELECT (tasks.removed_at_ms IS NULL) AS kept,
            (SELECT e.payload ->> '$.data.sandbox_id'
             FROM task_event_logs e
             WHERE e.task_id = tasks.id
               AND json_type(e.payload, '$.data.sandbox_id') IS NOT NULL
             ORDER BY e.sequence DESC LIMIT 1) AS sandbox_id,
            (SELECT e.payload ->> '$.data.sandbox_id'
             FROM task_event_logs e
             WHERE e.task_id = tasks.id AND e.event_type IN
                 ('sandbox_provisioning', 'sandbox_provisioned', 'sandbox_removed')
             ORDER BY e.sequence DESC LIMIT 1) AS bound_sandbox_id,
            EXISTS (SELECT 1 FROM task_event_logs e
                    WHERE e.task_id = tasks.id
                      AND e.event_type = 'turn_started'
                      AND e.payload ->> '$.data.turn_id' = ?2) AS turn_recorded,
            COALESCE((SELECT MAX(sequence) FROM task_event_logs WHERE task_id = tasks.id), 0) AS revision
        FROM tasks WHERE tasks.id = ?1
        "#,
    )
    .bind(task_id)
    .bind(turn_id)
    .fetch_optional(executor)
    .await
    .map_err(TaskError::Database)?;
    Ok(row.map(|row| StartRead {
        kept: row.kept,
        sandbox_id: row.sandbox_id,
        bound_sandbox_id: row.bound_sandbox_id,
        turn_recorded: row.turn_recorded,
        revision: TaskRevision(row.revision),
    }))
}

async fn sqlite_is_kept<'e, E>(executor: E, task_id: &str) -> Result<bool, TaskError>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    let kept: Option<bool> =
        sqlx::query_scalar("SELECT removed_at_ms IS NULL FROM tasks WHERE id = ?")
            .bind(task_id)
            .fetch_optional(executor)
            .await
            .map_err(TaskError::Database)?;
    Ok(kept.unwrap_or(false))
}

async fn sqlite_revision<'e, E>(executor: E, task_id: &str) -> Result<Option<i64>, TaskError>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    let row: Option<(i64,)> = sqlx::query_as(
        "SELECT COALESCE((SELECT MAX(sequence) FROM task_event_logs WHERE task_id = tasks.id), 0) \
         FROM tasks WHERE tasks.id = ?1",
    )
    .bind(task_id)
    .fetch_optional(executor)
    .await
    .map_err(TaskError::Database)?;
    Ok(row.map(|(revision,)| revision))
}

async fn sqlite_newest_turn<'e, E>(executor: E, task_id: &str) -> Result<Option<String>, TaskError>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    sqlx::query_scalar(
        r#"
        SELECT payload ->> '$.data.turn_id'
        FROM task_event_logs
        WHERE task_id = ?1 AND event_type = 'turn_started'
        ORDER BY sequence DESC LIMIT 1
        "#,
    )
    .bind(task_id)
    .fetch_optional(executor)
    .await
    .map_err(TaskError::Database)
}

async fn sqlite_turn_ended<'e, E>(
    executor: E,
    task_id: &str,
    turn_id: &str,
) -> Result<bool, TaskError>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    let ended: Option<i64> = sqlx::query_scalar(
        r#"
        SELECT 1 FROM task_event_logs
        WHERE task_id = ?1 AND event_type = 'turn_ended'
          AND payload ->> '$.data.turn_id' = ?2
        LIMIT 1
        "#,
    )
    .bind(task_id)
    .bind(turn_id)
    .fetch_optional(executor)
    .await
    .map_err(TaskError::Database)?;
    Ok(ended.is_some())
}

async fn sqlite_ended_in_tracker<'e, E>(executor: E, task_id: &str) -> Result<bool, TaskError>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    let payload: Option<String> = sqlx::query_scalar(
        r#"
        SELECT payload FROM task_event_logs
        WHERE task_id = ?1 AND event_type = 'execution_paused'
          AND sequence > COALESCE((SELECT MAX(sequence) FROM task_event_logs
              WHERE task_id = ?1 AND event_type = 'turn_started'), 0)
        ORDER BY sequence DESC LIMIT 1
        "#,
    )
    .bind(task_id)
    .fetch_optional(executor)
    .await
    .map_err(TaskError::Database)?;
    match payload {
        Some(payload) => Ok(matches!(
            serde_json::from_str(&payload).map_err(TaskError::HistoryData)?,
            TaskHistoryEvent::ExecutionPaused { execution_pause_reason, .. }
                if execution_pause_reason.is_out_of_play()
        )),
        None => Ok(false),
    }
}
