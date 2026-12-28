use super::claim::{ClaimBackend, ClaimFacts, ClaimRead, TaskRevision};
use super::*;

use uuid::Uuid;

#[derive(FromRow)]
struct ClaimRow {
    #[sqlx(flatten)]
    task: TaskRow,
    claim_was_recorded: bool,
}

const CLAIM_READ: &str = concat!(
    "SELECT claimed.*, EXISTS (\n",
    "    SELECT 1 FROM task_event_logs\n",
    "    WHERE task_event_logs.task_id = ?1\n",
    "      AND event_type = 'start_claimed'\n",
    "      AND json_extract(payload, '$.data.claim_id') = ?2\n",
    ") AS claim_was_recorded\n",
    "FROM (",
    include_str!("read_task.sql"),
    " WHERE tasks.id = ?1 AND tasks.removed_at_ms IS NULL) AS claimed"
);

impl TaskStore {
    pub(super) async fn read_active_claim(
        &self,
        task_id: &str,
        claim_id: &str,
        owner: &str,
    ) -> Result<Option<Task>, TaskError> {
        let task = sqlx::query_as::<_, TaskRow>(concat!(
            include_str!("read_task.sql"),
            " WHERE tasks.id = ?1 AND tasks.removed_at_ms IS NULL"
        ))
        .bind(task_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(TaskError::Database)?
        .map(Task::from);
        Ok(task.filter(|task| {
            task.facts
                .active_start_claim()
                .is_some_and(|claim| claim.id.as_str() == claim_id && claim.owner.as_str() == owner)
        }))
    }
}

impl ClaimBackend for TaskStore {
    async fn read_claim(
        &self,
        task_id: &str,
        claim_id: &str,
    ) -> Result<Option<ClaimRead>, TaskError> {
        let row = sqlx::query_as::<_, ClaimRow>(CLAIM_READ)
            .bind(task_id)
            .bind(claim_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(TaskError::Database)?;
        Ok(row.map(|row| {
            let revision = TaskRevision(row.task.last_event_sequence);
            let facts = ClaimFacts::from(&Task::from(row.task));
            ClaimRead {
                facts,
                revision,
                was_recorded: row.claim_was_recorded,
            }
        }))
    }

    async fn claim_if_current(
        &self,
        task_id: &str,
        expected: TaskRevision,
        claim_id: &str,
        owner: &str,
    ) -> Result<bool, TaskError> {
        let event = TaskHistoryEvent::StartClaimed {
            claim_id: claim_id.to_owned(),
            owner: owner.to_owned(),
        };
        let payload = serde_json::to_string(&event).map_err(TaskError::HistoryData)?;
        let written = sqlx::query(
            r#"
            INSERT INTO task_event_logs (id, task_id, recorded_at_ms, payload)
            SELECT ?1, tasks.id, ?2, ?3
            FROM tasks
            WHERE tasks.id = ?4
              AND tasks.removed_at_ms IS NULL
              AND COALESCE(
                  (SELECT MAX(sequence) FROM task_event_logs WHERE task_id = tasks.id), 0) = ?5
              AND NOT EXISTS (
                  SELECT 1 FROM task_event_logs
                  WHERE task_id = tasks.id
                    AND event_type = 'start_claimed'
                    AND json_extract(payload, '$.data.claim_id') = ?6
              )
            "#,
        )
        .bind(Uuid::new_v4().to_string())
        .bind(now_ms())
        .bind(payload)
        .bind(task_id)
        .bind(expected.0)
        .bind(claim_id)
        .execute(&self.pool)
        .await
        .map_err(TaskError::Database)?
        .rows_affected()
            == 1;
        Ok(written)
    }
}
