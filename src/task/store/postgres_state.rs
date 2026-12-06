// The Postgres journey backend shares the reduced seam's fixture-only status for now;
// `serve once`'s scripted turn is the next consumer. See `journey`.
#![allow(dead_code)]

// The journey over a Postgres task log: the discovery, start, settle and guarded
// appends the one-shot host needs, each a reduced projection and a conditional batch
// over the same `tasks.revision` row the claim and reply use. The display projection
// and the resident's other operations are deliberately not here; the opt-in store
// cannot perform them yet.

use std::env;
use std::error::Error;

use uuid::Uuid;

use super::claim::{ClaimBackend, ClaimRead, TaskRevision};
use super::journey::{DueTask, JourneyBackend, KeptRead, SettleRead, StartDraft, StartRead};
use super::postgres::{PostgresClaim, PostgresReply};
use super::read::{TaskLog, TaskLogRow, TaskReadBackend};
use super::reply::{ReplyBackend, ReplyCommit, ReplyRead};
use super::{StoreSettings, TaskError, now_ms};
use crate::task::{PendingReply, TaskHistoryEvent, TaskInput};

// The journey over a Postgres task log: the discovery, start, settle and guarded
// appends the one-shot host needs, each a reduced projection and a conditional batch
// over the same `tasks.revision` row the claim and reply use. The display projection
// and the resident's other operations are deliberately not here; the opt-in store
// cannot perform them yet.
#[derive(Clone)]
pub struct PostgresState {
    pool: sqlx::PgPool,
}

impl PostgresState {
    // The DSN is a secret and lives in the environment, never serve.toml. The schema
    // is the operator's to provision for now: creating or migrating it from here is a
    // later slice, so a database with no tables fails on the first read rather than
    // being built under the operator's feet.
    pub async fn connect(settings: &StoreSettings) -> Result<Self, Box<dyn Error>> {
        let url = env::var(&settings.url_env).map_err(|_| {
            format!(
                "the postgres task store needs {} in the environment",
                settings.url_env
            )
        })?;
        Self::open(&url).await
    }

    // The store at a known address, for a caller that already holds the DSN rather
    // than the name of the environment that holds it.
    pub(super) async fn open(url: &str) -> Result<Self, Box<dyn Error>> {
        let pool = sqlx::PgPool::connect(url).await?;
        Ok(Self { pool })
    }

    // The schema is the operator's to create, and this is the reproducible way to do
    // it: the bundled SQL is the same shape the SQLite migrations define, applied
    // idempotently so running it against a live store changes nothing.
    pub async fn init_schema(settings: &StoreSettings) -> Result<(), Box<dyn Error>> {
        let state = Self::connect(settings).await?;
        sqlx::raw_sql(include_str!("postgres_schema.sql"))
            .execute(&state.pool)
            .await?;
        Ok(())
    }

    fn claim(&self) -> PostgresClaim {
        PostgresClaim::new(self.pool.clone())
    }

    fn reply(&self) -> PostgresReply {
        PostgresReply::new(self.pool.clone())
    }
}

impl ClaimBackend for PostgresState {
    async fn read_claim(
        &self,
        task_id: &str,
        claim_id: &str,
    ) -> Result<Option<ClaimRead>, TaskError> {
        self.claim().read_claim(task_id, claim_id).await
    }

    async fn claim_if_current(
        &self,
        task_id: &str,
        expected: TaskRevision,
        claim_id: &str,
        owner: &str,
    ) -> Result<bool, TaskError> {
        self.claim()
            .claim_if_current(task_id, expected, claim_id, owner)
            .await
    }
}

impl ReplyBackend for PostgresState {
    async fn read_reply(
        &self,
        task_id: &str,
        thread_id: &str,
        reply_id: &str,
    ) -> Result<Option<ReplyRead>, TaskError> {
        self.reply().read_reply(task_id, thread_id, reply_id).await
    }

    async fn append_reply(
        &self,
        task_id: &str,
        expected: TaskRevision,
        reply_id: &str,
        events: &[TaskHistoryEvent],
    ) -> Result<ReplyCommit, TaskError> {
        self.reply()
            .append_reply(task_id, expected, reply_id, events)
            .await
    }
}

#[derive(sqlx::FromRow)]
struct StateStartRow {
    kept: bool,
    sandbox_id: Option<String>,
    turn_recorded: bool,
    revision: i64,
}

const START_READ: &str = r#"
SELECT
    (tasks.removed_at_ms IS NULL) AS kept,
    (SELECT e.payload #>> '{data,sandbox_id}'
     FROM task_event_logs e
     WHERE e.task_id = tasks.id AND e.payload #> '{data,sandbox_id}' IS NOT NULL
     ORDER BY e.sequence DESC LIMIT 1) AS sandbox_id,
    EXISTS (SELECT 1 FROM task_event_logs e
            WHERE e.task_id = tasks.id AND e.event_type = 'turn_started'
              AND e.payload #>> '{data,turn_id}' = $2) AS turn_recorded,
    tasks.revision AS revision
FROM tasks WHERE tasks.id = $1
"#;

const SETTLE_NEWEST_TURN: &str = r#"
SELECT payload #>> '{data,turn_id}' FROM task_event_logs
WHERE task_id = $1 AND event_type = 'turn_started'
ORDER BY sequence DESC LIMIT 1
"#;

const SETTLE_ENDED: &str = r#"
SELECT 1 FROM task_event_logs
WHERE task_id = $1 AND event_type = 'turn_ended' AND payload #>> '{data,turn_id}' = $2
LIMIT 1
"#;

const SETTLE_ENDED_IN_TRACKER: &str = r#"
SELECT payload #>> '{data,execution_pause_reason}' FROM task_event_logs
WHERE task_id = $1 AND event_type = 'execution_paused'
  AND sequence > COALESCE((SELECT MAX(sequence) FROM task_event_logs
      WHERE task_id = $1 AND event_type = 'turn_started'), 0)
ORDER BY sequence DESC LIMIT 1
"#;

// The operator's words the latest run has not seen: a wake or a steer carrying an
// input, and a message posted to a thread. They are the same events the display
// projection gathers, read here without the projection.
const PENDING_INPUTS: &str = r#"
SELECT e.payload #> '{data,input}'
FROM task_event_logs e
WHERE e.task_id = $1 AND e.event_type IN ('steer', 'wake')
  AND e.payload #> '{data,input}' IS NOT NULL
  AND e.sequence > COALESCE((SELECT MAX(sequence) FROM task_event_logs
      WHERE task_id = $1 AND event_type = 'turn_started'), 0)
ORDER BY e.sequence
"#;

const PENDING_REPLIES: &str = r#"
SELECT e.payload #>> '{data,thread_id}', e.payload #>> '{data,body}'
FROM task_event_logs e
WHERE e.task_id = $1 AND e.event_type = 'thread_message_posted'
  AND e.payload #>> '{data,author}' = 'operator'
  AND e.sequence > COALESCE((SELECT MAX(sequence) FROM task_event_logs
      WHERE task_id = $1 AND event_type = 'turn_started'), 0)
ORDER BY e.sequence
"#;

// Every operator word the log holds, for the wake prompt a yielding pause is queued
// with; the same events `TaskStore::inputs_in` reads on SQLite.
const ALL_INPUTS: &str = r#"
SELECT e.recorded_at_ms, e.payload::text
FROM task_event_logs e
WHERE e.task_id = $1
  AND (
    e.event_type = 'intent_expressed'
    OR (e.event_type IN ('steer', 'wake') AND e.payload #> '{data,input}' IS NOT NULL
        AND e.payload #>> '{data,input,source,kind}' IS DISTINCT FROM 'pull_requests')
    OR (e.event_type = 'thread_message_posted' AND e.payload #>> '{data,author}' = 'operator')
  )
ORDER BY e.sequence
"#;

const OPERATOR_IDENTITY: &str = r#"
SELECT payload #>> '{data,operator_id}', payload #>> '{data,operator_label}'
FROM task_event_logs
WHERE task_id = $1 AND event_type = 'intent_expressed'
ORDER BY sequence ASC LIMIT 1
"#;

const KEPT_READ: &str = r#"
SELECT (removed_at_ms IS NULL) AS kept, revision FROM tasks WHERE id = $1
"#;

#[derive(sqlx::FromRow)]
struct KeptRow {
    kept: bool,
    revision: i64,
}

impl PostgresState {
    pub(super) async fn discover_due(&self) -> Result<Vec<DueTask>, TaskError> {
        let rows: Vec<(String,)> = sqlx::query_as(
            r#"
            SELECT tasks.id
            FROM tasks
            WHERE tasks.removed_at_ms IS NULL
              AND NOT EXISTS (SELECT 1 FROM finished_tasks f WHERE f.task_id = tasks.id)
              AND COALESCE((SELECT e.payload #>> '{data,execution_status}'
                            FROM task_event_logs e
                            WHERE e.task_id = tasks.id
                              AND e.payload #> '{data,execution_status}' IS NOT NULL
                            ORDER BY e.sequence DESC LIMIT 1), 'pending') = 'pending'
              AND NOT EXISTS (SELECT 1 FROM task_event_logs e
                              WHERE e.task_id = tasks.id AND e.event_type = 'task_arrived_from')
            ORDER BY tasks.created_at_ms
            "#,
        )
        .fetch_all(&self.pool)
        .await
        .map_err(TaskError::Database)?;
        Ok(rows.into_iter().map(|(id,)| DueTask { id }).collect())
    }
}

impl JourneyBackend for PostgresState {
    async fn read_start(
        &self,
        task_id: &str,
        turn_id: &str,
    ) -> Result<Option<StartRead>, TaskError> {
        let Some(row) = sqlx::query_as::<_, StateStartRow>(START_READ)
            .bind(task_id)
            .bind(turn_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(TaskError::Database)?
        else {
            return Ok(None);
        };
        Ok(Some(StartRead {
            kept: row.kept,
            sandbox_id: row.sandbox_id,
            turn_recorded: row.turn_recorded,
            revision: TaskRevision(row.revision),
        }))
    }

    async fn append_start(
        &self,
        task_id: &str,
        expected: TaskRevision,
        draft: &StartDraft,
    ) -> Result<bool, TaskError> {
        let payload = serde_json::to_string(&draft.event()).map_err(TaskError::HistoryData)?;
        let (written,): (bool,) = sqlx::query_as(
            r#"
            WITH won AS (
                UPDATE tasks SET revision = revision
                WHERE tasks.id = $1 AND tasks.removed_at_ms IS NULL
                  AND tasks.revision = $2
                  AND (SELECT e.payload #>> '{data,sandbox_id}'
                       FROM task_event_logs e
                       WHERE e.task_id = tasks.id
                         AND e.payload #> '{data,sandbox_id}' IS NOT NULL
                       ORDER BY e.sequence DESC LIMIT 1) = $3
                  AND NOT EXISTS (SELECT 1 FROM task_event_logs e
                                  WHERE e.task_id = tasks.id AND e.event_type = 'turn_started'
                                    AND e.payload #>> '{data,turn_id}' = $4)
                RETURNING tasks.id
            ),
            appended AS (
                INSERT INTO task_event_logs (id, task_id, recorded_at_ms, payload)
                SELECT $5, won.id, $6, $7::jsonb FROM won RETURNING 1
            )
            SELECT EXISTS (SELECT 1 FROM appended)
            "#,
        )
        .bind(task_id)
        .bind(expected.0)
        .bind(&draft.sandbox_id)
        .bind(&draft.turn_id)
        .bind(Uuid::new_v4().to_string())
        .bind(now_ms())
        .bind(payload)
        .fetch_one(&self.pool)
        .await
        .map_err(TaskError::Database)?;
        Ok(written)
    }

    async fn read_settle(
        &self,
        task_id: &str,
        turn_id: &str,
    ) -> Result<Option<SettleRead>, TaskError> {
        let Some(row) = sqlx::query_as::<_, KeptRow>(KEPT_READ)
            .bind(task_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(TaskError::Database)?
        else {
            return Ok(None);
        };
        let newest_turn_id = sqlx::query_scalar(SETTLE_NEWEST_TURN)
            .bind(task_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(TaskError::Database)?;
        let already_ended: Option<i32> = sqlx::query_scalar(SETTLE_ENDED)
            .bind(task_id)
            .bind(turn_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(TaskError::Database)?;
        let ended_reason: Option<String> = sqlx::query_scalar(SETTLE_ENDED_IN_TRACKER)
            .bind(task_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(TaskError::Database)?;
        let ended_in_tracker = matches!(
            ended_reason.as_deref(),
            Some("tracker_ended" | "stopped_in_tracker" | "delegation_withdrawn")
        );
        let pending_inputs = self.pending_inputs(task_id).await?;
        let pending_replies = self.pending_replies(task_id).await?;
        let all_inputs = self.all_inputs(task_id).await?;
        Ok(Some(SettleRead {
            kept: row.kept,
            newest_turn_id,
            already_ended: already_ended.is_some(),
            ended_in_tracker,
            pending_inputs,
            pending_replies,
            all_inputs,
            revision: TaskRevision(row.revision),
        }))
    }

    async fn append_settle(
        &self,
        task_id: &str,
        expected: TaskRevision,
        turn_id: &str,
        events: &[TaskHistoryEvent],
    ) -> Result<bool, TaskError> {
        append_batch(self.pool.clone(), task_id, expected, Some(turn_id), events).await
    }

    async fn read_kept(&self, task_id: &str) -> Result<Option<KeptRead>, TaskError> {
        let row = sqlx::query_as::<_, KeptRow>(KEPT_READ)
            .bind(task_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(TaskError::Database)?;
        Ok(row.map(|row| KeptRead {
            kept: row.kept,
            revision: TaskRevision(row.revision),
        }))
    }

    async fn append_guarded(
        &self,
        task_id: &str,
        expected: TaskRevision,
        events: &[TaskHistoryEvent],
    ) -> Result<bool, TaskError> {
        append_batch(self.pool.clone(), task_id, expected, None, events).await
    }
}

impl PostgresState {
    async fn pending_inputs(&self, task_id: &str) -> Result<Vec<TaskInput>, TaskError> {
        let rows: Vec<(serde_json::Value,)> = sqlx::query_as(PENDING_INPUTS)
            .bind(task_id)
            .fetch_all(&self.pool)
            .await
            .map_err(TaskError::Database)?;
        rows.into_iter()
            .map(|(value,)| serde_json::from_value(value).map_err(TaskError::HistoryData))
            .collect()
    }

    async fn pending_replies(&self, task_id: &str) -> Result<Vec<PendingReply>, TaskError> {
        let rows: Vec<(String, String)> = sqlx::query_as(PENDING_REPLIES)
            .bind(task_id)
            .fetch_all(&self.pool)
            .await
            .map_err(TaskError::Database)?;
        Ok(rows
            .into_iter()
            .map(|(thread_id, body)| PendingReply { thread_id, body })
            .collect())
    }

    async fn all_inputs(&self, task_id: &str) -> Result<Vec<TaskInput>, TaskError> {
        let rows: Vec<(i64, String)> = sqlx::query_as(ALL_INPUTS)
            .bind(task_id)
            .fetch_all(&self.pool)
            .await
            .map_err(TaskError::Database)?;
        let events = rows
            .into_iter()
            .map(|(recorded_at_ms, payload)| {
                serde_json::from_str(&payload)
                    .map(|event| (recorded_at_ms, event))
                    .map_err(TaskError::HistoryData)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let identity: Option<(Option<String>, Option<String>)> = sqlx::query_as(OPERATOR_IDENTITY)
            .bind(task_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(TaskError::Database)?;
        let (operator_id, operator_label) = identity.unwrap_or_default();
        Ok(super::threads::inputs_from_events(
            task_id,
            operator_id.as_deref(),
            operator_label.as_deref(),
            &events,
        ))
    }
}

// A guarded batch over the revision row. `turn_id` adds the settle guard: the newest
// started run must still be this one and must not already have ended. `None` is the
// plain append between a start and a settle.
async fn append_batch(
    pool: sqlx::PgPool,
    task_id: &str,
    expected: TaskRevision,
    turn_id: Option<&str>,
    events: &[TaskHistoryEvent],
) -> Result<bool, TaskError> {
    let mut sql = String::from(
        "WITH won AS (\n\
             UPDATE tasks SET revision = revision\n\
             WHERE tasks.id = $1 AND tasks.removed_at_ms IS NULL AND tasks.revision = $2\n",
    );
    // The next placeholder to write; $1 and $2 are the task and the revision.
    let mut next = 3;
    if turn_id.is_some() {
        sql.push_str(&format!(
            "  AND (SELECT payload #>> '{{data,turn_id}}' FROM task_event_logs\n\
                 WHERE task_id = tasks.id AND event_type = 'turn_started'\n\
                 ORDER BY sequence DESC LIMIT 1) = ${next}\n"
        ));
        next += 1;
        sql.push_str(&format!(
            "  AND NOT EXISTS (SELECT 1 FROM task_event_logs\n\
                 WHERE task_id = tasks.id AND event_type = 'turn_ended'\n\
                   AND payload #>> '{{data,turn_id}}' = ${next})\n"
        ));
        next += 1;
        sql.push_str(
            "  AND NOT EXISTS (SELECT 1 FROM task_event_logs p\n\
                 WHERE p.task_id = tasks.id AND p.event_type = 'execution_paused'\n\
                   AND p.payload #>> '{data,execution_pause_reason}' IN\n\
                       ('tracker_ended', 'stopped_in_tracker', 'delegation_withdrawn')\n\
                   AND p.sequence > COALESCE((SELECT MAX(sequence) FROM task_event_logs t\n\
                       WHERE t.task_id = tasks.id AND t.event_type = 'turn_started'), 0))\n",
        );
    }
    sql.push_str(
        "  RETURNING tasks.id\n\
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
        sql.push_str(&format!(
            "(${next}::text, ${}::bigint, ${}::jsonb)",
            next + 1,
            next + 2
        ));
        next += 3;
    }
    sql.push_str(
        ") AS v(id, recorded_at_ms, payload)\n\
         CROSS JOIN won\n\
         RETURNING 1)\n\
         SELECT EXISTS (SELECT 1 FROM appended)",
    );
    let mut query = sqlx::query_as::<_, (bool,)>(sqlx::AssertSqlSafe(sql))
        .bind(task_id)
        .bind(expected.0);
    if let Some(guarded_turn) = turn_id {
        query = query
            .bind(guarded_turn.to_owned())
            .bind(guarded_turn.to_owned());
    }
    for event in events {
        let payload = serde_json::to_string(event).map_err(TaskError::HistoryData)?;
        query = query
            .bind(Uuid::new_v4().to_string())
            .bind(now_ms())
            .bind(payload);
    }
    let (written,) = query.fetch_one(&pool).await.map_err(TaskError::Database)?;
    Ok(written)
}

impl TaskReadBackend for PostgresState {
    async fn read_task_log(&self, task_id: &str) -> Result<Option<TaskLog>, TaskError> {
        let row: Option<TaskLogRow> = sqlx::query_as(
            "SELECT id, agent_kind, host, removed_at_ms, created_at_ms FROM tasks WHERE id = $1",
        )
        .bind(task_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(TaskError::Database)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let events = self.task_events(&row.id).await?;
        Ok(Some(TaskLog {
            id: row.id,
            agent_kind: row.agent_kind,
            host: row.host,
            removed_at_ms: row.removed_at_ms,
            created_at_ms: row.created_at_ms,
            events,
        }))
    }

    async fn read_task_logs(&self) -> Result<Vec<TaskLog>, TaskError> {
        let rows: Vec<TaskLogRow> = sqlx::query_as(
            "SELECT id, agent_kind, host, removed_at_ms, created_at_ms FROM tasks \
             ORDER BY COALESCE((SELECT MAX(sequence) FROM task_event_logs \
             WHERE task_id = tasks.id), 0) DESC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(TaskError::Database)?;
        let mut logs = Vec::with_capacity(rows.len());
        for row in rows {
            let events = self.task_events(&row.id).await?;
            logs.push(TaskLog {
                id: row.id,
                agent_kind: row.agent_kind,
                host: row.host,
                removed_at_ms: row.removed_at_ms,
                created_at_ms: row.created_at_ms,
                events,
            });
        }
        Ok(logs)
    }
}

impl PostgresState {
    // The append log as the shared replay reads it: one row per event, in sequence
    // order, with the payload decoded into the same typed event the SQLite store
    // writes.
    async fn task_events(&self, task_id: &str) -> Result<Vec<(i64, TaskHistoryEvent)>, TaskError> {
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT recorded_at_ms, payload::text FROM task_event_logs \
             WHERE task_id = $1 ORDER BY sequence",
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
}
