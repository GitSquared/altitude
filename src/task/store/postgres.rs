use super::claim::{ClaimBackend, ClaimFacts, ClaimRead, TaskRevision};
use super::{TaskError, now_ms};
use crate::task::{StartClaim, TaskExecutionStatus, TaskHistoryEvent};
use uuid::Uuid;

// A claim over a Postgres task log. The projection answers only the facts the claim
// decision touches, and the commit advances the task's own revision row, so the whole
// guard is conditions on one statement and needs no interactive transaction.
#[derive(Clone)]
pub struct PostgresClaim {
    pool: sqlx::PgPool,
}

impl PostgresClaim {
    pub fn new(pool: sqlx::PgPool) -> Self {
        Self { pool }
    }
}

// The status is stored as the event's own snake_case string; the Postgres read
// returns text, and the shared enum decides what it means.
fn parse_execution_status(value: &str) -> Result<TaskExecutionStatus, TaskError> {
    serde_json::from_value(serde_json::Value::String(value.to_owned()))
        .map_err(TaskError::HistoryData)
}

#[derive(sqlx::FromRow)]
struct ClaimRow {
    execution_status: String,
    borrowed: bool,
    accepted: bool,
    claim_id: Option<String>,
    claim_owner: Option<String>,
    claim_at_ms: Option<i64>,
    revision: i64,
    was_recorded: bool,
}

// The claim's projection, in Postgres's own dialect: the accepted flag, the latest
// execution status and arrival, the newest unspent start claim, the task's revision,
// and whether this claim id is recorded. Every subquery is per-task, so the whole
// read is one statement over a small slice of the log rather than the display
// projection the SQLite store carries.
const CLAIM_READ: &str = r#"
SELECT
    CASE WHEN EXISTS (SELECT 1 FROM finished_tasks f WHERE f.task_id = tasks.id)
         THEN 'completed'
         ELSE (SELECT e.payload #>> '{data,execution_status}'
               FROM task_event_logs e
               WHERE e.task_id = tasks.id
                 AND e.payload #> '{data,execution_status}' IS NOT NULL
               ORDER BY e.sequence DESC LIMIT 1)
    END AS execution_status,
    (SELECT e.payload #>> '{data,address}'
     FROM task_event_logs e
     WHERE e.task_id = tasks.id AND e.event_type = 'task_arrived_from'
     ORDER BY e.sequence DESC LIMIT 1) IS NOT NULL AS borrowed,
    EXISTS (SELECT 1 FROM finished_tasks f WHERE f.task_id = tasks.id) AS accepted,
    (SELECT e.payload #>> '{data,claim_id}'
     FROM task_event_logs e
     WHERE e.task_id = tasks.id AND e.event_type = 'start_claimed'
       AND e.sequence > COALESCE((SELECT MAX(s.sequence) FROM task_event_logs s
           WHERE s.task_id = tasks.id
             AND s.event_type IN ('start_relinquished', 'turn_started')), 0)
     ORDER BY e.sequence DESC LIMIT 1) AS claim_id,
    (SELECT e.payload #>> '{data,owner}'
     FROM task_event_logs e
     WHERE e.task_id = tasks.id AND e.event_type = 'start_claimed'
       AND e.sequence > COALESCE((SELECT MAX(s.sequence) FROM task_event_logs s
           WHERE s.task_id = tasks.id
             AND s.event_type IN ('start_relinquished', 'turn_started')), 0)
     ORDER BY e.sequence DESC LIMIT 1) AS claim_owner,
    (SELECT e.recorded_at_ms
     FROM task_event_logs e
     WHERE e.task_id = tasks.id AND e.event_type = 'start_claimed'
       AND e.sequence > COALESCE((SELECT MAX(s.sequence) FROM task_event_logs s
           WHERE s.task_id = tasks.id
             AND s.event_type IN ('start_relinquished', 'turn_started')), 0)
     ORDER BY e.sequence DESC LIMIT 1) AS claim_at_ms,
    tasks.revision AS revision,
    EXISTS (SELECT 1 FROM task_event_logs e
            WHERE e.task_id = tasks.id AND e.event_type = 'start_claimed'
              AND e.payload #>> '{data,claim_id}' = $2) AS was_recorded
FROM tasks
WHERE tasks.id = $1 AND tasks.removed_at_ms IS NULL
"#;

impl ClaimBackend for PostgresClaim {
    async fn read_claim(
        &self,
        task_id: &str,
        claim_id: &str,
    ) -> Result<Option<ClaimRead>, TaskError> {
        let Some(row) = sqlx::query_as::<_, ClaimRow>(CLAIM_READ)
            .bind(task_id)
            .bind(claim_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(TaskError::Database)?
        else {
            return Ok(None);
        };
        Ok(Some(ClaimRead {
            facts: ClaimFacts {
                execution_status: parse_execution_status(&row.execution_status)?,
                borrowed: row.borrowed,
                accepted: row.accepted,
                last_claim: row.claim_id.map(|id| StartClaim {
                    id,
                    owner: row.claim_owner.unwrap_or_default(),
                    at_ms: row.claim_at_ms.unwrap_or_default(),
                }),
            },
            revision: TaskRevision(row.revision),
            was_recorded: row.was_recorded,
        }))
    }

    // The guarded append as one conditional batch: the update locks the task row and
    // re-checks its revision, and the insert follows only if the update won. A trigger
    // keeps `tasks.revision` equal to the log's newest sequence, so any append — the
    // claim, a turn start, a release — moves the value this compares against. Two
    // distinct claim ids read at one revision therefore cannot both apply: the second
    // update blocks on the row lock, re-evaluates after the first commits, and finds
    // the revision already advanced. `false` means nothing was written.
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
        let (written,): (bool,) = sqlx::query_as(
            r#"
            WITH won AS (
                UPDATE tasks SET revision = revision
                WHERE tasks.id = $1
                  AND tasks.removed_at_ms IS NULL
                  AND tasks.revision = $2
                RETURNING tasks.id
            ),
            appended AS (
                INSERT INTO task_event_logs (id, task_id, recorded_at_ms, payload)
                SELECT $3, won.id, $4, $5::jsonb
                FROM won
                WHERE NOT EXISTS (
                    SELECT 1 FROM task_event_logs e
                    WHERE e.task_id = won.id
                      AND e.event_type = 'start_claimed'
                      AND e.payload #>> '{data,claim_id}' = $6
                )
                RETURNING task_id
            )
            SELECT EXISTS (SELECT 1 FROM appended)
            "#,
        )
        .bind(task_id)
        .bind(expected.0)
        .bind(Uuid::new_v4().to_string())
        .bind(now_ms())
        .bind(payload)
        .bind(claim_id)
        .fetch_one(&self.pool)
        .await
        .map_err(TaskError::Database)?;
        Ok(written)
    }
}
