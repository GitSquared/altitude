use std::sync::Arc;

use super::claim::{ClaimBackend, ClaimFacts, ClaimRead, TaskRevision};
use super::owner::task_write;
use super::reply::{
    ReplyBackend, ReplyCommit, ReplyContinuation, ReplyFacts, ReplyRead, ReplyReceipt,
};
use super::{TaskError, now_ms};
use crate::task::{StartClaim, TaskExecutionPauseReason, TaskExecutionStatus, TaskHistoryEvent};
use uuid::Uuid;

// A claim over a Postgres task log. The projection answers only the facts the claim
// decision touches, and the commit advances the task's own revision row, so the whole
// guard is conditions on one statement and needs no interactive transaction.
#[derive(Clone)]
pub(super) struct PostgresClaim {
    pool: sqlx::PgPool,
    invocation: Option<Arc<str>>,
}

impl PostgresClaim {
    pub(super) fn new(pool: sqlx::PgPool, invocation: Option<Arc<str>>) -> Self {
        Self { pool, invocation }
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
        let mut transaction = task_write(&self.pool, self.invocation.as_deref()).await?;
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
        .fetch_one(&mut *transaction)
        .await
        .map_err(TaskError::Database)?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(written)
    }
}

// A reply over a Postgres task log. The projection answers only the facts the reply
// decision touches; the commit advances the task's own revision row and appends the
// message and its continuation in one statement, so the guard is on the row it locks and
// needs no interactive transaction.
#[derive(Clone)]
pub(super) struct PostgresReply {
    pool: sqlx::PgPool,
    invocation: Option<Arc<str>>,
}

impl PostgresReply {
    pub(super) fn new(pool: sqlx::PgPool, invocation: Option<Arc<str>>) -> Self {
        Self { pool, invocation }
    }
}

// The reply's projection, in Postgres's own dialect: the facts the decision touches,
// whether the task is kept, whether the thread is on it, and the message and
// continuation this reply id already names. A thread is a `thread_opened` event, so the
// read needs no view over the log. Every subquery is per-task, so the whole read is one
// statement over a slice of the log rather than the display projection.
const REPLY_READ: &str = r#"
SELECT
    CASE WHEN EXISTS (SELECT 1 FROM finished_tasks f WHERE f.task_id = tasks.id)
         THEN 'completed'
         ELSE (SELECT e.payload #>> '{data,execution_status}'
               FROM task_event_logs e
               WHERE e.task_id = tasks.id AND e.payload #> '{data,execution_status}' IS NOT NULL
               ORDER BY e.sequence DESC LIMIT 1)
    END AS execution_status,
    EXISTS (SELECT 1 FROM finished_tasks f WHERE f.task_id = tasks.id) AS accepted,
    (SELECT e.payload #>> '{data,execution_pause_reason}'
     FROM task_event_logs e
     WHERE e.task_id = tasks.id AND e.payload #> '{data,execution_pause_reason}' IS NOT NULL
     ORDER BY e.sequence DESC LIMIT 1) AS pause_reason,
    (SELECT e.payload #>> '{data,operator_id}'
     FROM task_event_logs e
     WHERE e.task_id = tasks.id AND e.event_type = 'intent_expressed'
     ORDER BY e.sequence ASC LIMIT 1) AS operator_id,
    tasks.revision AS revision,
    tasks.removed_at_ms IS NULL AS kept,
    EXISTS (SELECT 1 FROM task_event_logs e
            WHERE e.task_id = tasks.id AND e.event_type = 'thread_opened'
              AND e.payload #>> '{data,thread,id}' = $2) AS thread_exists,
    (SELECT e.payload #>> '{data,thread_id}'
     FROM task_event_logs e
     WHERE e.task_id = tasks.id AND e.event_type = 'thread_message_posted'
       AND e.payload #>> '{data,id}' = $3
     ORDER BY e.sequence DESC LIMIT 1) AS recorded_reply_thread,
    (SELECT e.payload #>> '{data,body}'
     FROM task_event_logs e
     WHERE e.task_id = tasks.id AND e.event_type = 'thread_message_posted'
       AND e.payload #>> '{data,id}' = $3
     ORDER BY e.sequence DESC LIMIT 1) AS recorded_reply_body,
    (SELECT e.event_type
     FROM task_event_logs e
     WHERE e.task_id = tasks.id
       AND e.event_type IN ('wake', 'steer')
       AND e.payload #>> '{data,reply_id}' = $3
     ORDER BY e.sequence DESC LIMIT 1) AS continuation_type,
    (SELECT (SELECT q.payload #>> '{data,opening}'
             FROM task_event_logs q
             WHERE q.task_id = w.task_id AND q.event_type = 'execution_queued'
               AND q.sequence > w.sequence
             ORDER BY q.sequence LIMIT 1)
     FROM task_event_logs w
     WHERE w.task_id = tasks.id AND w.event_type = 'wake'
       AND w.payload #>> '{data,reply_id}' = $3
     ORDER BY w.sequence DESC LIMIT 1) AS continuation_opening
FROM tasks
WHERE tasks.id = $1
"#;

#[derive(sqlx::FromRow)]
struct ReplyRow {
    execution_status: String,
    accepted: bool,
    pause_reason: Option<String>,
    operator_id: Option<String>,
    revision: i64,
    kept: bool,
    thread_exists: bool,
    recorded_reply_thread: Option<String>,
    recorded_reply_body: Option<String>,
    continuation_type: Option<String>,
    continuation_opening: Option<String>,
}

// The pause reason is stored as the event's own snake_case string; the Postgres read
// returns text, and the shared enum decides what it means.
fn parse_pause_reason(value: &str) -> Result<TaskExecutionPauseReason, TaskError> {
    serde_json::from_value(serde_json::Value::String(value.to_owned()))
        .map_err(TaskError::HistoryData)
}

impl ReplyBackend for PostgresReply {
    async fn read_reply(
        &self,
        task_id: &str,
        thread_id: &str,
        reply_id: &str,
    ) -> Result<Option<ReplyRead>, TaskError> {
        let Some(row) = sqlx::query_as::<_, ReplyRow>(REPLY_READ)
            .bind(task_id)
            .bind(thread_id)
            .bind(reply_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(TaskError::Database)?
        else {
            return Ok(None);
        };
        let recorded = row.recorded_reply_thread.map(|thread_id| ReplyReceipt {
            reply_id: reply_id.to_owned(),
            thread_id,
            body: row.recorded_reply_body.unwrap_or_default(),
            continuation: match row.continuation_type.as_deref() {
                Some("steer") => Some(ReplyContinuation::Steered),
                Some("wake") => Some(ReplyContinuation::Queued {
                    opening: row.continuation_opening.unwrap_or_default(),
                }),
                _ => None,
            },
        });
        Ok(Some(ReplyRead {
            facts: ReplyFacts {
                execution_status: parse_execution_status(&row.execution_status)?,
                accepted: row.accepted,
                pause_reason: row
                    .pause_reason
                    .as_deref()
                    .map(parse_pause_reason)
                    .transpose()?,
                operator_id: row.operator_id,
            },
            revision: TaskRevision(row.revision),
            kept: row.kept,
            thread_exists: row.thread_exists,
            recorded,
        }))
    }

    // The guarded append as one conditional batch: the update locks the task row and
    // re-checks its revision, and the insert of every event follows only if the update
    // won. A trigger keeps `tasks.revision` equal to the log's newest sequence, so any
    // append — the message, its continuation, a turn start — moves the value this
    // compares against. Two callers reading one revision therefore cannot both land a
    // batch, and one reply id cannot append twice: the loser re-reads and the shared
    // verdict recognises what already landed.
    async fn append_reply(
        &self,
        task_id: &str,
        expected: TaskRevision,
        reply_id: &str,
        events: &[TaskHistoryEvent],
    ) -> Result<ReplyCommit, TaskError> {
        let mut sql = String::from(
            "WITH recorded AS (\n\
                 SELECT EXISTS (\n\
                   SELECT 1 FROM task_event_logs e\n\
                   WHERE e.task_id = $1 AND e.event_type = 'thread_message_posted'\n\
                     AND e.payload #>> '{data,id}' = $2) AS done\n\
             ),\n\
             won AS (\n\
                 UPDATE tasks SET revision = revision\n\
                 WHERE tasks.id = $1 AND tasks.removed_at_ms IS NULL\n\
                   AND tasks.revision = $3\n\
                   AND NOT (SELECT done FROM recorded)\n\
                 RETURNING tasks.id\n\
             ),\n\
             appended AS (\n\
                 INSERT INTO task_event_logs (id, task_id, recorded_at_ms, payload)\n\
                 SELECT v.id, won.id, v.recorded_at_ms, v.payload::jsonb\n\
                 FROM (VALUES ",
        );
        for index in 0..events.len() {
            if index > 0 {
                sql.push(',');
            }
            let id = 4 + index * 3;
            sql.push_str(&format!(
                "(${id}::text, ${}::bigint, ${}::jsonb)",
                id + 1,
                id + 2
            ));
        }
        sql.push_str(
            ") AS v(id, recorded_at_ms, payload)\n\
                 CROSS JOIN won\n\
                 RETURNING 1)\n\
             SELECT (SELECT done FROM recorded), EXISTS (SELECT 1 FROM appended)",
        );
        // The only thing interpolated is the placeholder number of each event, which the
        // loop generates from the batch length; every value is bound.
        let mut query = sqlx::query_as::<_, (bool, bool)>(sqlx::AssertSqlSafe(sql))
            .bind(task_id)
            .bind(reply_id)
            .bind(expected.0);
        for event in events {
            let payload = serde_json::to_string(event).map_err(TaskError::HistoryData)?;
            query = query
                .bind(Uuid::new_v4().to_string())
                .bind(now_ms())
                .bind(payload);
        }
        let mut transaction = task_write(&self.pool, self.invocation.as_deref()).await?;
        let (recorded, applied) = query
            .fetch_one(&mut *transaction)
            .await
            .map_err(TaskError::Database)?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(if recorded {
            ReplyCommit::AlreadyApplied
        } else if applied {
            ReplyCommit::Applied
        } else {
            ReplyCommit::Conflict
        })
    }
}
