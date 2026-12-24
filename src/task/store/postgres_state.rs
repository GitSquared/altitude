// The Postgres journey backend shares the reduced seam's fixture-only status for now;
// `serve once`'s scripted turn is the next consumer. See `journey`.
#![allow(dead_code)]

// The journey over a Postgres task log: the discovery, start, settle and guarded
// appends the one-shot host needs, each a reduced projection and a conditional batch
// over the same `tasks.revision` row the claim and reply use. The display projection
// and the resident's other operations are deliberately not here; the opt-in store
// cannot perform them yet.

use std::cmp::Ordering;
use std::env;
use std::error::Error;
use std::slice;

use uuid::Uuid;

use super::claim::{ClaimBackend, ClaimOutcome, ClaimRead, TaskRevision};
use super::events::RunStart;
use super::journey::{
    DueTask, JourneyBackend, KeptRead, SettleOutcome, SettleRead, StartDraft, StartOutcome,
    StartRead, record_settle, record_start,
};
use super::owner::{PostgresInvocation, StoreOwner};
use super::postgres::{PostgresClaim, PostgresReply};
use super::read::{TaskLog, TaskLogRow, TaskRead, TaskReadBackend};
use super::reply::{ReplyBackend, ReplyCommit, ReplyRead};
use super::reports::same_observation;
use super::threads::{inputs_from_events, operator_input_events, validate_operator_input};
use super::{Delivery, IntakeCommit, IntakeReceipt, StoreSettings, TaskError, now_ms};
use crate::agent::TaskUsage;
use crate::id;
use crate::task::{
    LeadingThread, NewThread, PendingReply, ProjectMemoryFile, ProjectProposal, Task, TaskDraft,
    TaskExecutionMode, TaskExecutionPauseReason, TaskExecutionStatus, TaskFacts, TaskHistoryEvent,
    TaskInput, Thread, ThreadAuthor, ThreadKind, ThreadMessage, ThreadTransition,
};
use crate::tracker::IssueReference;
use crate::vcs::{PullRequest, PullRequestObservation};

// The journey over a Postgres task log: the discovery, start, settle and guarded
// appends the one-shot host needs, each a reduced projection and a conditional batch
// over the same `tasks.revision` row the claim and reply use. The display projection
// and the resident's other operations are deliberately not here; the opt-in store
// cannot perform them yet.
#[derive(Clone)]
pub struct PostgresState {
    pool: sqlx::PgPool,
}

// A store over a pool the caller holds, so a fixture can point it at its own schema.
// The production `open` reads a DSN from the environment and targets the default
// schema instead.
#[cfg(test)]
impl super::journey::TaskState {
    pub(crate) fn postgres_for_test(pool: sqlx::PgPool) -> Self {
        Self::Postgres(PostgresState { pool })
    }
}

impl PostgresState {
    pub(super) fn pool(&self) -> &sqlx::PgPool {
        &self.pool
    }

    pub async fn connect(settings: &StoreSettings) -> Result<Self, Box<dyn Error>> {
        // Keep an existing remote pointed at its original database when its host
        // also has DATABASE_URL for another application.
        let variable = settings.url_env.as_deref().unwrap_or_else(|| {
            if env::var_os("ALTITUDE_POSTGRES_URL").is_some() {
                "ALTITUDE_POSTGRES_URL"
            } else {
                "DATABASE_URL"
            }
        });
        let url = env::var(variable)
            .map_err(|_| format!("the postgres task store needs {variable} in the environment"))?;
        let pool = sqlx::PgPool::connect(&url).await?;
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
    bound_sandbox_id: Option<String>,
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
            (SELECT e.payload #>> '{data,sandbox_id}'
             FROM task_event_logs e
             WHERE e.task_id = tasks.id AND e.event_type IN
                 ('sandbox_provisioning', 'sandbox_provisioned', 'sandbox_removed')
             ORDER BY e.sequence DESC LIMIT 1) AS bound_sandbox_id,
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
            bound_sandbox_id: row.bound_sandbox_id,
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
        append_batch(
            self.pool.clone(),
            task_id,
            expected,
            Some(turn_id),
            false,
            events,
        )
        .await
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
        append_batch(
            self.pool.clone(),
            task_id,
            expected,
            None,
            allow_removed(events),
            events,
        )
        .await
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
    allow_removed: bool,
    events: &[TaskHistoryEvent],
) -> Result<bool, TaskError> {
    let mut sql = String::from(
        "WITH won AS (\n\
             UPDATE tasks SET revision = revision\n\
             WHERE tasks.id = $1 AND tasks.revision = $2\n\
               AND (tasks.removed_at_ms IS NULL OR $3)\n",
    );
    // $1 and $2 are the task and the revision; $3 allows an append to a task that was
    // logically removed, and only the cleanup events a removal still owes set it.
    let mut next = 4;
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
        // The ordinal is the event's position in the batch. The identity `sequence`
        // is assigned in the order the INSERT's SELECT emits rows, and an unordered
        // SELECT from a VALUES list has no guaranteed order, so the batch is ordered
        // by this ordinal: two observations of the same pull request replay in the
        // order they were submitted, the later one last.
        sql.push_str(&format!(
            "(${next}::int, ${}::text, ${}::bigint, ${}::jsonb)",
            next + 1,
            next + 2,
            next + 3
        ));
        next += 4;
    }
    sql.push_str(
        ") AS v(ordinal, id, recorded_at_ms, payload)\n\
         CROSS JOIN won\n\
         ORDER BY v.ordinal\n\
         RETURNING 1)\n\
         SELECT EXISTS (SELECT 1 FROM appended)",
    );
    let mut query = sqlx::query_as::<_, (bool,)>(sqlx::AssertSqlSafe(sql))
        .bind(task_id)
        .bind(expected.0)
        .bind(allow_removed);
    if let Some(guarded_turn) = turn_id {
        query = query
            .bind(guarded_turn.to_owned())
            .bind(guarded_turn.to_owned());
    }
    for (index, event) in events.iter().enumerate() {
        let payload = serde_json::to_string(event).map_err(TaskError::HistoryData)?;
        query = query
            .bind(index as i32)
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
        self.read_logs_for_rows(rows).await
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

    // The logs of the rows a query already bounded, in the order the query returned
    // them. Reading only these rows is what keeps a list from folding the whole store.
    async fn read_logs_for_rows(&self, rows: Vec<TaskLogRow>) -> Result<Vec<TaskLog>, TaskError> {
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

// The journey's reads and writes over the external log. Every write is a guarded
// append over `tasks.revision`; every read folds the same events the SQLite replay
// folds, so the two stores answer the same task. Everything the one-shot journey does
// not call is refused by name in `dispatch`, never here by a silent fallback.
impl PostgresState {
    // An operation this store has not implemented. Naming it is the whole point: a
    // caller learns which operation an external store cannot yet answer rather than
    // working a different store by accident.
    pub(super) fn unsupported<T>(&self, operation: &'static str) -> Result<T, TaskError> {
        Err(TaskError::Unsupported(operation))
    }

    // Take the store-wide invocation owner, or answer `None` when another process
    // holds it. There is no expiry and no takeover: a holder that did not release its
    // owner is reported to the operator rather than assumed gone.
    pub(super) async fn acquire_owner(&self, owner: &str) -> Result<Option<StoreOwner>, TaskError> {
        let acquired: Option<(String,)> = sqlx::query_as(
            "INSERT INTO store_invocation (id, owner, acquired_at_ms) \
             VALUES ('invocation', $1, $2) \
             ON CONFLICT (id) DO NOTHING \
             RETURNING owner",
        )
        .bind(owner)
        .bind(now_ms())
        .fetch_optional(&self.pool)
        .await
        .map_err(TaskError::Database)?;
        if acquired.is_none() {
            return Ok(None);
        }
        Ok(Some(StoreOwner::postgres(PostgresInvocation::new(
            self.pool.clone(),
            owner.to_owned(),
        ))))
    }

    // The owner a one-shot could not take, with the time it was taken, for the message
    // that asks the operator to reconcile.
    pub(super) async fn held_owner(&self) -> Result<Option<(String, i64)>, TaskError> {
        sqlx::query_as("SELECT owner, acquired_at_ms FROM store_invocation WHERE id = 'invocation'")
            .fetch_optional(&self.pool)
            .await
            .map_err(TaskError::Database)
    }

    // Clear the named owner after the operator has established the holder is gone. The
    // owner is part of the guard, so a replayed command cannot clear a newer owner.
    pub(super) async fn release_owner(&self, owner: &str) -> Result<Option<String>, TaskError> {
        let held: Option<(String,)> = sqlx::query_as(
            "DELETE FROM store_invocation WHERE id = 'invocation' AND owner = $1 RETURNING owner",
        )
        .bind(owner)
        .fetch_optional(&self.pool)
        .await
        .map_err(TaskError::Database)?;
        Ok(held.map(|(owner,)| owner))
    }

    pub(super) async fn read_task(&self, task_id: &str) -> Result<Option<Task>, TaskError> {
        Ok(self.read_task_log(task_id).await?.map(task_from_log))
    }

    pub(super) async fn list(&self) -> Result<Vec<Task>, TaskError> {
        Ok(self
            .read_task_logs()
            .await?
            .into_iter()
            .filter(|log| log.removed_at_ms.is_none())
            .map(task_from_log)
            .collect())
    }

    pub(super) async fn in_play(&self) -> Result<Vec<Task>, TaskError> {
        Ok(self
            .read_task_logs()
            .await?
            .into_iter()
            .filter(|log| log.removed_at_ms.is_none())
            .map(task_from_log)
            .filter(|task| !task.facts.accepted)
            .collect())
    }

    // The tasks a pull request watch may look at, newest event first. The query bounds
    // the read to kept tasks that are not yet accepted; `is_pull_request_watch` then
    // applies the selector from the typed replay both stores fold, so the rule is not
    // restated in a second SQL dialect. The resident keeps its own
    // `Task::watches_pull_requests` filter, which also drops the tasks with no linked
    // pull request.
    pub(super) async fn list_pull_request_watches(&self) -> Result<Vec<Task>, TaskError> {
        let rows: Vec<TaskLogRow> = sqlx::query_as(
            "SELECT id, agent_kind, host, removed_at_ms, created_at_ms FROM tasks \
             WHERE removed_at_ms IS NULL \
               AND NOT EXISTS (SELECT 1 FROM finished_tasks \
                   WHERE finished_tasks.task_id = tasks.id) \
             ORDER BY COALESCE((SELECT MAX(sequence) FROM task_event_logs \
                 WHERE task_id = tasks.id), 0) DESC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(TaskError::Database)?;
        Ok(self
            .read_logs_for_rows(rows)
            .await?
            .into_iter()
            .filter_map(|log| {
                let kept = log.removed_at_ms.is_none();
                let task = task_from_log(log);
                is_pull_request_watch(kept, &task).then_some(task)
            })
            .collect())
    }

    pub(super) async fn get(&self, task_id: &str) -> Result<Option<Task>, TaskError> {
        self.read_task(task_id).await
    }

    pub(super) async fn operator_status(
        &self,
        task_id: &str,
        owner: &str,
    ) -> Result<Option<super::OperatorStatus>, TaskError> {
        let row: Option<(String, String, Option<String>)> = sqlx::query_as(r#"
SELECT tasks.id,
    CASE WHEN EXISTS (SELECT 1 FROM finished_tasks f WHERE f.task_id = tasks.id)
         THEN 'completed'
         ELSE COALESCE((SELECT payload #>> '{data,execution_status}'
                        FROM task_event_logs
                        WHERE task_id = tasks.id AND (payload #> '{data,execution_status}') IS NOT NULL
                        ORDER BY sequence DESC LIMIT 1), 'pending')
    END AS execution_status,
    (SELECT payload #>> '{data,execution_pause_reason}'
     FROM task_event_logs
     WHERE task_id = tasks.id AND (payload #> '{data,execution_pause_reason}') IS NOT NULL
     ORDER BY sequence DESC LIMIT 1) AS execution_pause_reason
FROM tasks
WHERE tasks.id = $1 AND tasks.removed_at_ms IS NULL
  AND (SELECT payload #>> '{data,operator_id}' FROM task_event_logs
       WHERE task_id = tasks.id AND event_type = 'intent_expressed'
       ORDER BY sequence ASC LIMIT 1) = $2
        "#).bind(task_id).bind(owner).fetch_optional(&self.pool)
            .await.map_err(TaskError::Database)?;
        row.map(super::OperatorStatus::decode).transpose()
    }

    pub(super) async fn is_kept(&self, task_id: &str) -> Result<bool, TaskError> {
        let kept: Option<bool> =
            sqlx::query_scalar("SELECT removed_at_ms IS NULL FROM tasks WHERE id = $1")
                .bind(task_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(TaskError::Database)?;
        Ok(kept.unwrap_or(false))
    }

    pub(super) async fn events(
        &self,
        task_id: &str,
    ) -> Result<Vec<(i64, TaskHistoryEvent)>, TaskError> {
        self.task_events(task_id).await
    }

    pub(super) async fn threads(&self, task_id: &str) -> Result<Vec<Thread>, TaskError> {
        Ok(threads_from_events(
            task_id,
            &self.task_events(task_id).await?,
        ))
    }

    // The one open thread that still waits on the operator, newest first, over the same
    // fold the display projection uses. Only the thread's own events are read, so a
    // status read is not broken by an unrelated event this build cannot deserialize.
    pub(super) async fn leading_thread(
        &self,
        task_id: &str,
    ) -> Result<Option<(String, ThreadKind)>, TaskError> {
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT recorded_at_ms, payload::text FROM task_event_logs WHERE task_id = $1 \
             AND event_type IN ('thread_opened', 'thread_message_posted', 'thread_resolved', \
                                 'thread_reopened', 'review_accepted') \
             ORDER BY sequence",
        )
        .bind(task_id)
        .fetch_all(&self.pool)
        .await
        .map_err(TaskError::Database)?;
        let events: Vec<(i64, TaskHistoryEvent)> = rows
            .into_iter()
            .map(|(recorded_at_ms, payload)| {
                serde_json::from_str(&payload)
                    .map(|event| (recorded_at_ms, event))
                    .map_err(TaskError::HistoryData)
            })
            .collect::<Result<_, _>>()?;
        Ok(threads_from_events(task_id, &events)
            .into_iter()
            .filter(Thread::waits_on_operator)
            .max_by_key(|thread| thread.last_raised_at_ms)
            .map(|thread| (thread.id, thread.kind)))
    }

    pub(super) async fn unresolved_threads(&self, task_id: &str) -> Result<Vec<Thread>, TaskError> {
        Ok(self
            .threads(task_id)
            .await?
            .into_iter()
            .filter(Thread::is_unresolved)
            .collect())
    }

    pub(super) async fn thread(
        &self,
        task_id: &str,
        thread_id: &str,
    ) -> Result<Option<Thread>, TaskError> {
        Ok(self
            .threads(task_id)
            .await?
            .into_iter()
            .find(|thread| thread.id == thread_id))
    }

    // The task a thread belongs to, if the log raised that thread for it. The fold is
    // the same one `threads` reads and a thread only comes from a `thread_opened`, so a
    // message or a resolution that names a thread nobody opened is not one — the same
    // row the SQLite `task_threads` view would have. The task is returned whether or
    // not it was removed or accepted; proving the operator owns it and that it is still
    // in play is the caller's.
    pub(super) async fn task_for_thread(
        &self,
        task_id: &str,
        thread_id: &str,
    ) -> Result<Option<Task>, TaskError> {
        let Some(log) = self.read_task_log(task_id).await? else {
            return Ok(None);
        };
        let known = threads_from_events(task_id, &log.events)
            .iter()
            .any(|thread| thread.id == thread_id);
        Ok(known.then(|| task_from_log(log)))
    }

    // The newest event about each file of a project's memory, across every task's log:
    // the state the memory directory is written from. A path whose newest event has no
    // contents was removed, and it is returned as a tombstone with its original time so
    // the caller can decide whether a newer file on disk survives it. `written_at_ms`
    // picks the winner — records that reached this machine out of order still settle on
    // the newest writing — and the append sequence breaks a tie. The project filter and
    // the ordering are both in the query, and paths are ordered by their bytes as SQLite's
    // BINARY collation would, so nothing beyond this project's rows leaves the database.
    pub(super) async fn project_memory_state(
        &self,
        project_id: &str,
    ) -> Result<Vec<ProjectMemoryFile>, TaskError> {
        let rows: Vec<(String, Option<String>, i64)> = sqlx::query_as(
            r#"
            SELECT path, contents, at_ms FROM (
                SELECT payload #>> '{data,path}' AS path,
                       payload #>> '{data,contents}' AS contents,
                       (payload #>> '{data,written_at_ms}')::bigint AS at_ms,
                       ROW_NUMBER() OVER (
                           PARTITION BY (payload #>> '{data,path}') COLLATE "C"
                           ORDER BY (payload #>> '{data,written_at_ms}')::bigint DESC,
                                    sequence DESC
                       ) AS newest
                FROM task_event_logs
                WHERE event_type = 'project_memory_file_written'
                  AND payload #>> '{data,project_id}' = $1
            ) ranked
            WHERE newest = 1
            ORDER BY path COLLATE "C"
            "#,
        )
        .bind(project_id)
        .fetch_all(&self.pool)
        .await
        .map_err(TaskError::Database)?;
        Ok(rows
            .into_iter()
            .map(|(path, contents, at_ms)| ProjectMemoryFile {
                path,
                contents,
                at_ms,
            })
            .collect())
    }

    // The reduced create the one-shot's fixture bootstrap uses: a task's row and its
    // `intent_expressed`, through the same production path a recorder's create takes.
    // A handover's recorded history is deliberately not here; that is the transfer
    // slice, not the journey.
    pub(super) async fn create(
        &self,
        draft: TaskDraft,
        history: Option<&[(i64, TaskHistoryEvent)]>,
        arrival: &[TaskHistoryEvent],
    ) -> Result<Task, TaskError> {
        if history.is_some() {
            return Err(TaskError::Unsupported("create with recorded history"));
        }
        let task_id = id::task();
        let mut transaction = self.pool.begin().await.map_err(TaskError::Database)?;
        Self::insert_task(&mut transaction, &task_id, draft, arrival).await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        self.read_task(&task_id)
            .await?
            .ok_or(TaskError::OperationRejected(
                "this task is no longer in play",
            ))
    }

    // An intake keyed by a delivery id: the caller's durable identity for one request.
    // The delivery record and the task it commits are one transaction, so a retry finds
    // the committed task id rather than founding a second task, and a failure leaves no
    // record. The key is scoped to the operator, and the request it names must match, so
    // a reused id cannot quietly point at different work.
    pub(super) async fn admit(
        &self,
        draft: TaskDraft,
        delivery: &Delivery,
    ) -> Result<IntakeReceipt, TaskError> {
        let request = super::intake::request_of(&draft)?;
        self.admit_bound(draft, delivery, &request, &[]).await
    }

    // The same intake, with a caller-supplied request fingerprint and the founding
    // events a tracker binding needs. An issue already worked by an active task keeps
    // that task, so intake and the resident `create` found one task per issue. The
    // advisory lock serializes the binding check before the first task row exists, the
    // same way `create` must.
    pub(super) async fn admit_bound(
        &self,
        draft: TaskDraft,
        delivery: &Delivery,
        request: &str,
        arrival: &[TaskHistoryEvent],
    ) -> Result<IntakeReceipt, TaskError> {
        let operator_id = draft.operator_id.clone();
        let task_id = id::task();
        let mut transaction = self.pool.begin().await.map_err(TaskError::Database)?;
        let bound = match super::tracker_binding(arrival) {
            Some(reference) => {
                Self::lock_issue_binding(&mut transaction, reference).await?;
                Self::active_bound_task(&mut transaction, reference).await?
            }
            None => None,
        };
        let binding_task_id = bound.clone().unwrap_or_else(|| task_id.clone());
        let inserted: Option<(String,)> = sqlx::query_as(
            "INSERT INTO task_intake (operator_id, delivery_id, task_id, request, received_at_ms) \
             VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (operator_id, delivery_id) DO NOTHING \
             RETURNING task_id",
        )
        .bind(&operator_id)
        .bind(&delivery.id)
        .bind(&binding_task_id)
        .bind(request)
        .bind(now_ms())
        .fetch_optional(&mut *transaction)
        .await
        .map_err(TaskError::Database)?;
        if inserted.is_none() {
            // The id was already committed: nothing of ours is written. The conflicting
            // transaction has committed by the time the conflict resolves, so the row
            // read here is the one that owns the id.
            transaction.rollback().await.map_err(TaskError::Database)?;
            let existing: (String, String) = sqlx::query_as(
                "SELECT task_id, request FROM task_intake \
                 WHERE operator_id = $1 AND delivery_id = $2",
            )
            .bind(&operator_id)
            .bind(&delivery.id)
            .fetch_one(&self.pool)
            .await
            .map_err(TaskError::Database)?;
            if existing.1 != request {
                return Err(super::intake::request_mismatch());
            }
            return Ok(IntakeReceipt {
                task_id: existing.0,
                created: false,
            });
        }
        if let Some(bound) = bound {
            transaction.commit().await.map_err(TaskError::Database)?;
            return Ok(IntakeReceipt {
                task_id: bound,
                created: false,
            });
        }
        Self::insert_task(&mut transaction, &task_id, draft, arrival).await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(IntakeReceipt {
            task_id,
            created: true,
        })
    }

    // The delivery record a replay answers from, scoped to the operator resolved from
    // the signed request. The key is the delivery id, so a retry finds it without
    // reading the tracker.
    pub(super) async fn intake_committed(
        &self,
        operator_id: &str,
        delivery_id: &str,
    ) -> Result<Option<IntakeCommit>, TaskError> {
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT task_id, request FROM task_intake \
             WHERE operator_id = $1 AND delivery_id = $2",
        )
        .bind(operator_id)
        .bind(delivery_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(TaskError::Database)?;
        Ok(row.map(|(task_id, request)| IntakeCommit { task_id, request }))
    }

    // The first delivery has no task row to lock yet, so creation is serialized on the
    // issue's own identity. Without it two deliveries for one issue would both find no
    // active task and each found one.
    async fn lock_issue_binding(
        connection: &mut sqlx::PgConnection,
        reference: &IssueReference,
    ) -> Result<(), TaskError> {
        let provider = serde_json::to_value(reference.provider).map_err(TaskError::HistoryData)?;
        let binding = serde_json::to_string(&(&provider, &reference.workspace_id, &reference.id))
            .map_err(TaskError::HistoryData)?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(binding)
            .execute(&mut *connection)
            .await
            .map_err(TaskError::Database)?;
        Ok(())
    }

    // The active task an issue is already being worked by, read in the same transaction
    // that would found a second one. A task that ended or was taken out of play is a
    // record, not work: the intake may found its replacement.
    async fn active_bound_task(
        connection: &mut sqlx::PgConnection,
        reference: &IssueReference,
    ) -> Result<Option<String>, TaskError> {
        let provider = match serde_json::to_value(reference.provider) {
            Ok(serde_json::Value::String(provider)) => provider,
            Ok(_) => unreachable!("a tracker kind serializes to a string"),
            Err(error) => return Err(TaskError::HistoryData(error)),
        };
        let candidates: Vec<String> = sqlx::query_scalar(
            r#"SELECT tasks.id FROM tasks
               WHERE tasks.removed_at_ms IS NULL
                 AND NOT EXISTS (SELECT 1 FROM finished_tasks WHERE task_id = tasks.id)
                 AND EXISTS (
                     SELECT 1 FROM task_event_logs AS bound
                     WHERE bound.task_id = tasks.id
                       AND bound.event_type = 'tracker_issue_bound'
                       AND bound.payload #>> '{data,issue,issue,reference,provider}' = $1
                       AND bound.payload #>> '{data,issue,issue,reference,workspace_id}' = $2
                       AND bound.payload #>> '{data,issue,issue,reference,id}' = $3
                 )
               ORDER BY tasks.created_at_ms DESC
               LIMIT 5"#,
        )
        .bind(provider)
        .bind(&reference.workspace_id)
        .bind(&reference.id)
        .fetch_all(&mut *connection)
        .await
        .map_err(TaskError::Database)?;
        for candidate in candidates {
            let row: Option<TaskLogRow> = sqlx::query_as(
                "SELECT id, agent_kind, host, removed_at_ms, created_at_ms FROM tasks WHERE id = $1",
            )
            .bind(&candidate)
            .fetch_optional(&mut *connection)
            .await
            .map_err(TaskError::Database)?;
            let Some(row) = row else {
                continue;
            };
            let events: Vec<(i64, String)> = sqlx::query_as(
                "SELECT recorded_at_ms, payload::text FROM task_event_logs \
                 WHERE task_id = $1 ORDER BY sequence",
            )
            .bind(&candidate)
            .fetch_all(&mut *connection)
            .await
            .map_err(TaskError::Database)?;
            let events = events
                .into_iter()
                .map(|(recorded_at_ms, payload)| {
                    serde_json::from_str(&payload)
                        .map(|event| (recorded_at_ms, event))
                        .map_err(TaskError::HistoryData)
                })
                .collect::<Result<Vec<(i64, TaskHistoryEvent)>, _>>()?;
            let read = TaskRead::replay(TaskLog {
                id: row.id,
                agent_kind: row.agent_kind,
                host: row.host,
                removed_at_ms: row.removed_at_ms,
                created_at_ms: row.created_at_ms,
                events,
            });
            if !read.accepted
                && !read
                    .execution_pause_reason
                    .as_ref()
                    .is_some_and(TaskExecutionPauseReason::is_out_of_play)
            {
                return Ok(Some(candidate));
            }
        }
        Ok(None)
    }

    // A task's row and its founding events in one transaction the caller owns, so an
    // intake can write its delivery record beside them.
    async fn insert_task(
        transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        task_id: &str,
        draft: TaskDraft,
        arrival: &[TaskHistoryEvent],
    ) -> Result<(), TaskError> {
        let TaskDraft {
            intent,
            project,
            operator_id,
            operator_label,
            host,
            agent_kind,
            agent_conversation_id,
        } = draft;
        let mut events = vec![TaskHistoryEvent::IntentExpressed {
            execution_status: TaskExecutionStatus::Pending,
            execution_mode: TaskExecutionMode::Autopilot,
            has_sandbox: false,
            has_capsule: false,
            intent,
            project,
            operator_id,
            operator_label,
            agent_conversation_id,
        }];
        events.extend_from_slice(arrival);
        // The row and every founding event are one write: a crash between them would
        // leave a task whose log does not describe it, which no replay could repair.
        sqlx::query(
            "INSERT INTO tasks (id, agent_kind, host, created_at_ms) VALUES ($1, $2, $3, $4)",
        )
        .bind(task_id)
        .bind(agent_kind)
        .bind(&host)
        .bind(now_ms())
        .execute(&mut **transaction)
        .await
        .map_err(TaskError::Database)?;
        for event in &events {
            let payload = serde_json::to_string(event).map_err(TaskError::HistoryData)?;
            sqlx::query(
                "INSERT INTO task_event_logs (id, task_id, recorded_at_ms, payload) \
                 VALUES ($1, $2, $3, $4::jsonb)",
            )
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(task_id)
            .bind(now_ms())
            .bind(payload)
            .execute(&mut **transaction)
            .await
            .map_err(TaskError::Database)?;
        }
        Ok(())
    }

    pub(super) async fn append_events(
        &self,
        task_id: &str,
        events: &[TaskHistoryEvent],
    ) -> Result<Task, TaskError> {
        // One guard for every append, a removed task included: the revision CAS is the
        // only way in, so nothing writes live events beside it.
        for _ in 0..JOURNEY_ATTEMPTS {
            let Some(read) = self.read_kept(task_id).await? else {
                return Err(TaskError::OperationRejected(
                    "this task is no longer in play",
                ));
            };
            if self.append_guarded(task_id, read.revision, events).await? {
                return self
                    .read_task(task_id)
                    .await?
                    .ok_or(TaskError::OperationRejected(
                        "this task is no longer in play",
                    ));
            }
        }
        Err(TaskError::OperationRejected(
            "the task changed while its events were being recorded; retry",
        ))
    }

    // The authorized plain message, proven against the task under the same revision
    // its events are built from. The read that decides the message and the batch that
    // records it are joined by a compare-and-swap on the task's revision, so a write
    // landing between them loses and the caller re-reads the log: the message, the
    // steer or the wake and its queue are built from the task as it still is, and land
    // together or not at all. The task must be kept and the operator's; both refusals
    // say the same words, so a caller learns nothing about whether a task it does not
    // own exists here. A caller that names its delivery is answered with the task when
    // this store already holds that message, the one write a retry keeps.
    pub(super) async fn express_operator_input_as(
        &self,
        operator: &str,
        task_id: &str,
        body: String,
        delivery_id: Option<&str>,
    ) -> Result<Task, TaskError> {
        let refused =
            || TaskError::OperationRejected("this task is not active under your identity");
        for _ in 0..JOURNEY_ATTEMPTS {
            // Sample the revision before reading the log so a concurrent write can
            // only invalidate this decision, never make an older decision current.
            let Some(read) = self.read_kept(task_id).await? else {
                return Err(refused());
            };
            if !read.kept {
                return Err(refused());
            }
            // The kept read and the log read are separate: a removal landing between
            // them must not let a message be written to a task the log already shows
            // as removed, so the log's own removal is filtered here too.
            let Some(log) = self
                .read_task_log(task_id)
                .await?
                .filter(|log| log.removed_at_ms.is_none())
            else {
                return Err(refused());
            };
            let history = log.events.clone();
            let task = task_from_log(log);
            // Ownership is read from the same log the events are built from, so the
            // proof and the write cannot disagree about who the task belongs to.
            if task.operator_id() != Some(operator) {
                return Err(refused());
            }
            if let Some(delivery_id) = delivery_id
                && operator_input_delivery_recorded(&history, delivery_id)
            {
                return Ok(task);
            }
            validate_operator_input(&task)?;
            let inputs = if task.facts.is_awake() {
                Vec::new()
            } else {
                inputs_from_events(
                    &task.id,
                    task.facts.operator_id.as_deref(),
                    task.facts.operator_label.as_deref(),
                    &history,
                )
            };
            let events =
                operator_input_events(&task, body.clone(), delivery_id.map(str::to_owned), inputs);
            if self.append_guarded(task_id, read.revision, &events).await? {
                return self.read_task(task_id).await?.ok_or_else(refused);
            }
        }
        Err(TaskError::OperationRejected(
            "the task changed while the operator's message was being recorded; retry",
        ))
    }

    pub(super) async fn claim_start(
        &self,
        task_id: &str,
        claim_id: &str,
        owner: &str,
    ) -> Result<Option<Task>, TaskError> {
        match super::claim::claim(self, task_id, claim_id, owner).await? {
            ClaimOutcome::Applied | ClaimOutcome::Held => {
                let Some(task) = self.read_task(task_id).await? else {
                    return Ok(None);
                };
                match task.facts.active_start_claim() {
                    Some(claim) if claim.id == claim_id && claim.owner == owner => Ok(Some(task)),
                    _ => Ok(None),
                }
            }
            ClaimOutcome::Refused => Ok(None),
        }
    }

    pub(super) async fn relinquish_start(
        &self,
        task_id: &str,
        claim_id: &str,
    ) -> Result<Option<Task>, TaskError> {
        for _ in 0..JOURNEY_ATTEMPTS {
            let Some(read) = self.read_claim(task_id, claim_id).await? else {
                return Ok(None);
            };
            if read
                .facts
                .last_claim
                .as_ref()
                .map(|claim| claim.id.as_str())
                != Some(claim_id)
            {
                return Ok(None);
            }
            let event = TaskHistoryEvent::StartRelinquished {
                claim_id: claim_id.to_owned(),
            };
            if self
                .append_guarded(task_id, read.revision, &[event])
                .await?
            {
                return self.read_task(task_id).await;
            }
        }
        Err(TaskError::OperationRejected(
            "the task changed while its claim was being released; retry",
        ))
    }

    pub(super) async fn record_run_start(
        &self,
        task_id: &str,
        turn_id: &str,
        sandbox_id: &str,
        execution_mode: TaskExecutionMode,
        answering_thread_id: Option<String>,
    ) -> Result<RunStart, TaskError> {
        let Some(before) = self.read_task(task_id).await? else {
            return Err(TaskError::OperationRejected(
                "this task is no longer in play",
            ));
        };
        if before.facts.sandbox_id.as_deref() != Some(sandbox_id) {
            return Err(TaskError::OperationRejected(
                "the task's sandbox changed while its run was being prepared",
            ));
        }
        let draft = StartDraft {
            turn_id: turn_id.to_owned(),
            sandbox_id: sandbox_id.to_owned(),
            execution_mode,
            answering_thread_id,
        };
        match record_start(self, task_id, &draft).await? {
            StartOutcome::Started | StartOutcome::AlreadyStarted => {}
            StartOutcome::Refused(reason) => return Err(TaskError::OperationRejected(reason)),
            StartOutcome::Contended => {
                return Err(TaskError::OperationRejected(
                    "the task changed while its run was starting; retry",
                ));
            }
        }
        let Some(after) = self.read_task(task_id).await? else {
            return Err(TaskError::OperationRejected(
                "this task is no longer in play",
            ));
        };
        Ok(RunStart { before, after })
    }

    pub(super) async fn record_run_outcome(
        &self,
        task_id: &str,
        turn_id: &str,
        events: &[TaskHistoryEvent],
    ) -> Result<Option<Task>, TaskError> {
        match record_settle(self, task_id, turn_id, events).await? {
            SettleOutcome::Settled => self.read_task(task_id).await,
            // A newer run owns the task, this run already ended, or the tracker ended
            // it: nothing was written and the caller is told so.
            SettleOutcome::AlreadySettled
            | SettleOutcome::Refused(_)
            | SettleOutcome::Contended => Ok(None),
        }
    }

    pub(super) async fn run_can_settle(
        &self,
        task_id: &str,
        turn_id: &str,
    ) -> Result<bool, TaskError> {
        let Some(read) = self.read_settle(task_id, turn_id).await? else {
            return Ok(false);
        };
        Ok(read.kept
            && read.newest_turn_id.as_deref() == Some(turn_id)
            && !read.already_ended
            && !read.ended_in_tracker)
    }

    pub(super) async fn remove(&self, task_id: &str) -> Result<(), TaskError> {
        sqlx::query("UPDATE tasks SET removed_at_ms = $2 WHERE id = $1")
            .bind(task_id)
            .bind(now_ms())
            .execute(&self.pool)
            .await
            .map_err(TaskError::Database)?;
        Ok(())
    }

    // Link a pull request to a task, at most once. Identity is the task and the pull
    // request id, the same key the SQLite store's fixed event id carries. The decision
    // is made from the replayed log and committed by the same revision CAS every other
    // append uses, so two concurrent calls over separate connections cannot both
    // append: the loser re-reads, sees the link the winner recorded, and answers
    // `false` for the insert. A task that is gone or removed is refused rather than
    // written, the external store's stricter boundary; SQLite appends to a removed
    // task and reads it back.
    pub(super) async fn link_pull_request(
        &self,
        task_id: &str,
        pull_request: &PullRequest,
    ) -> Result<(Task, bool), TaskError> {
        for _ in 0..JOURNEY_ATTEMPTS {
            // Sample the revision before reading the log so a concurrent write can
            // only invalidate this decision, never make an older decision current.
            let Some(read) = self.read_kept(task_id).await? else {
                return Err(TaskError::OperationRejected(
                    "this task is no longer in play",
                ));
            };
            if !read.kept {
                return Err(TaskError::OperationRejected(
                    "this task is no longer in play",
                ));
            }
            // The kept read and the log read are separate: a removal landing between
            // them must not let the duplicate no-op report a task the log already
            // shows as removed, so the log's own removal is filtered here too.
            let Some(log) = self
                .read_task_log(task_id)
                .await?
                .filter(|log| log.removed_at_ms.is_none())
            else {
                return Err(TaskError::OperationRejected(
                    "this task is no longer in play",
                ));
            };
            let task = task_from_log(log);
            let events = link_if_missing(&task, pull_request);
            if events.is_empty() {
                return Ok((task, false));
            }
            if self.append_guarded(task_id, read.revision, &events).await? {
                return self
                    .read_task(task_id)
                    .await?
                    .map(|task| (task, true))
                    .ok_or(TaskError::OperationRejected(
                        "this task is no longer in play",
                    ));
            }
        }
        Err(TaskError::OperationRejected(
            "the task changed while its pull request was being linked; retry",
        ))
    }

    // Record the observations a pull request look actually changed. The decision is
    // made from the replayed log with the same comparison SQLite uses, so an exact
    // repeat and an unknown merge state over an otherwise unchanged known state write
    // nothing and the known observation stays; the accepted events are committed
    // together by the same revision CAS every other append uses. Concurrent equal
    // observations both read the older log, only one CAS wins, and the loser re-reads
    // the winner's row and answers `false`, so the same observation is not appended
    // twice. A task that is gone or removed is refused rather than written, the
    // external store's stricter boundary, even when the batch would have been a no-op.
    pub(super) async fn record_pull_request_observations(
        &self,
        task_id: &str,
        observations: &[PullRequestObservation],
    ) -> Result<(Task, bool), TaskError> {
        for _ in 0..JOURNEY_ATTEMPTS {
            // Sample the revision before reading the log so a concurrent write can
            // only invalidate this decision, never make an older decision current.
            let Some(read) = self.read_kept(task_id).await? else {
                return Err(TaskError::OperationRejected(
                    "this task is no longer in play",
                ));
            };
            if !read.kept {
                return Err(TaskError::OperationRejected(
                    "this task is no longer in play",
                ));
            }
            // The log's own removal is filtered too: a removal landing between the
            // kept read and the log read must not let a duplicate no-op report a task
            // the log already shows as removed.
            let Some(log) = self
                .read_task_log(task_id)
                .await?
                .filter(|log| log.removed_at_ms.is_none())
            else {
                return Err(TaskError::OperationRejected(
                    "this task is no longer in play",
                ));
            };
            let task = task_from_log(log);
            let events = observation_events(&task, observations);
            if events.is_empty() {
                return Ok((task, false));
            }
            if self.append_guarded(task_id, read.revision, &events).await? {
                return self
                    .read_task(task_id)
                    .await?
                    .map(|task| (task, true))
                    .ok_or(TaskError::OperationRejected(
                        "this task is no longer in play",
                    ));
            }
        }
        Err(TaskError::OperationRejected(
            "the task changed while its pull request observations were being recorded; retry",
        ))
    }

    // Show a stopped task what a look at its pull requests found. The decision is
    // made from the replayed log under the same revision CAS every other append uses,
    // and only while the task still watches its pull requests: an operator's reply, a
    // stop or another look that landed since the caller read the task changes that,
    // so the decision is re-made from the task as it is now rather than written over
    // it. `None` is the wait going on: a no-op decision, a task that no longer
    // watches, and one that is gone or removed all answer nothing, the same three
    // cases SQLite answers under its own lock.
    pub(super) async fn record_pull_request_look(
        &self,
        task_id: &str,
        decide: impl Fn(&Task, &[(i64, TaskHistoryEvent)]) -> Vec<TaskHistoryEvent>,
    ) -> Result<Option<Task>, TaskError> {
        for _ in 0..JOURNEY_ATTEMPTS {
            // Sample the revision before reading the log so a concurrent write can
            // only invalidate this decision, never make an older decision current.
            let Some(read) = self.read_kept(task_id).await? else {
                return Ok(None);
            };
            if !read.kept {
                return Ok(None);
            }
            // The kept read and the log read are separate: a removal landing between
            // them must not let a decision made from a removed task be written, so
            // the log's own removal is filtered here too.
            let Some(log) = self
                .read_task_log(task_id)
                .await?
                .filter(|log| log.removed_at_ms.is_none())
            else {
                return Ok(None);
            };
            let history = log.events.clone();
            let task = task_from_log(log);
            // The gate is read from the task just folded, not the caller's copy: only
            // the task the write would land on decides whether the look still counts.
            if !task.watches_pull_requests() {
                return Ok(None);
            }
            let events = decide(&task, &history);
            if events.is_empty() {
                return Ok(None);
            }
            if self.append_guarded(task_id, read.revision, &events).await? {
                return self.read_task(task_id).await;
            }
        }
        Err(TaskError::OperationRejected(
            "the task changed while its pull requests were being looked at; retry",
        ))
    }

    // The agent's thread mutations, under the same open-ask rule the SQLite store
    // applies: a task that is gone or accepted cannot be asked, and only one thread may
    // be waiting on a person at a time. Each is decided from a read and committed by
    // the revision CAS, so a concurrent writer makes the append lose and the caller
    // decide again rather than landing a second ask beside the first.
    pub(super) async fn open_thread(
        &self,
        task_id: &str,
        kind: ThreadKind,
        title: &str,
        body: &str,
        proposal: Option<ProjectProposal>,
    ) -> Result<(Task, String), TaskError> {
        for _ in 0..JOURNEY_ATTEMPTS {
            let Some(read) = self.read_kept(task_id).await? else {
                return Err(TaskError::OperationRejected(
                    "this task is no longer in play",
                ));
            };
            if !read.kept {
                return Err(TaskError::OperationRejected(
                    "this task is no longer in play",
                ));
            }
            let Some(task) = self.read_task(task_id).await? else {
                return Err(TaskError::OperationRejected(
                    "this task is no longer in play",
                ));
            };
            if task.facts.accepted {
                return Err(TaskError::OperationRejected(
                    "this task has already been accepted",
                ));
            }
            if !self.unresolved_threads(task_id).await?.is_empty() {
                return Err(TaskError::OperationRejected(
                    "this task is already asking something: if their answer has ended that
                     question, resolve it first and then open this one; if it has not, reply
                     in that thread with what changed",
                ));
            }
            let thread_id = self.next_thread_id(task_id).await?;
            let event = TaskHistoryEvent::ThreadOpened {
                thread: NewThread {
                    id: thread_id.clone(),
                    kind,
                    title: title.to_owned(),
                    body: body.to_owned(),
                    raised_at_ms: now_ms(),
                    proposal: proposal.clone(),
                },
            };
            if self
                .append_guarded(task_id, read.revision, &[event])
                .await?
            {
                let Some(task) = self.read_task(task_id).await? else {
                    return Err(TaskError::OperationRejected(
                        "this task is no longer in play",
                    ));
                };
                return Ok((task, thread_id));
            }
        }
        Err(TaskError::OperationRejected(
            "the task changed while its thread was being opened; retry",
        ))
    }

    pub(super) async fn message_thread(
        &self,
        task_id: &str,
        thread_id: &str,
        body: &str,
    ) -> Result<Task, TaskError> {
        self.append_thread_event(
            task_id,
            thread_id,
            TaskHistoryEvent::ThreadMessagePosted {
                thread_id: thread_id.to_owned(),
                author: ThreadAuthor::Agent,
                body: body.to_owned(),
                id: None,
            },
        )
        .await
    }

    pub(super) async fn resolve_thread(
        &self,
        task_id: &str,
        thread_id: &str,
        by: ThreadAuthor,
        resolving_message_id: Option<String>,
    ) -> Result<Task, TaskError> {
        self.append_thread_event(
            task_id,
            thread_id,
            TaskHistoryEvent::ThreadResolved {
                thread_id: thread_id.to_owned(),
                by,
                resolving_message_id,
            },
        )
        .await
    }

    pub(super) async fn reopen_thread(
        &self,
        task_id: &str,
        thread_id: &str,
        by: ThreadAuthor,
    ) -> Result<Task, TaskError> {
        self.append_thread_event(
            task_id,
            thread_id,
            TaskHistoryEvent::ThreadReopened {
                thread_id: thread_id.to_owned(),
                by,
            },
        )
        .await
    }

    async fn append_thread_event(
        &self,
        task_id: &str,
        thread_id: &str,
        event: TaskHistoryEvent,
    ) -> Result<Task, TaskError> {
        for _ in 0..JOURNEY_ATTEMPTS {
            let Some(read) = self.read_kept(task_id).await? else {
                return Err(TaskError::OperationRejected(
                    "this task is no longer in play",
                ));
            };
            if !read.kept {
                return Err(TaskError::OperationRejected(
                    "this task is no longer in play",
                ));
            }
            if self.thread(task_id, thread_id).await?.is_none() {
                return Err(TaskError::OperationRejected("no such thread on this task"));
            }
            if self
                .append_guarded(task_id, read.revision, slice::from_ref(&event))
                .await?
            {
                return self
                    .read_task(task_id)
                    .await?
                    .ok_or(TaskError::OperationRejected(
                        "this task is no longer in play",
                    ));
            }
        }
        Err(TaskError::OperationRejected(
            "the task changed while its thread was being written; retry",
        ))
    }

    async fn next_thread_id(&self, task_id: &str) -> Result<String, TaskError> {
        loop {
            let candidate = id::thread();
            if self.thread(task_id, &candidate).await?.is_none() {
                return Ok(candidate);
            }
        }
    }
}

const JOURNEY_ATTEMPTS: usize = 4;

// A task as the recorder reads it: the reduced replay for the runnable facts, plus
// the project and operator its intent was expressed for, the title the agent last
// recorded, and the leading ask that decides whether a finished turn waits for a
// person. All of it comes from the same log, so an external store answers the same
// task the display projection would.
pub(super) fn task_from_log(log: TaskLog) -> Task {
    let TaskLog {
        id,
        agent_kind,
        host,
        removed_at_ms,
        created_at_ms,
        events,
    } = log;
    let mut project = None;
    let mut operator_id = None;
    let mut operator_label = None;
    let mut agent_conversation_id = None;
    let mut title = None;
    let mut plan = None;
    let mut pull_requests: Vec<PullRequest> = Vec::new();
    let mut pull_request_observations: Vec<PullRequestObservation> = Vec::new();
    let mut last_error = None;
    for (_, event) in &events {
        match event {
            TaskHistoryEvent::IntentExpressed {
                project: expressed,
                operator_id: oid,
                operator_label: label,
                agent_conversation_id: conversation,
                ..
            } => {
                project = Some(expressed.clone());
                operator_id = Some(oid.clone());
                operator_label = Some(label.clone());
                agent_conversation_id = conversation.clone();
            }
            // The newest recorded title wins, the rule the display projection's
            // `task_title_set` subquery states; a task never renamed keeps `None`.
            TaskHistoryEvent::TaskTitleSet { title: recorded } => title = Some(recorded.clone()),
            // The newest recorded plan wins, the rule the display projection's
            // `plan_updated` subquery states; an empty update is an explicit plan.
            TaskHistoryEvent::PlanUpdated { steps } => plan = Some(steps.clone()),
            // Every `pull_request_linked` row stays, in append order. The display
            // projection's `task_pull_requests` view groups the rows of every link
            // event without collapsing a repeated link, so a replayed link is a
            // second entry rather than one the fold silently drops.
            TaskHistoryEvent::PullRequestLinked { pull_request } => {
                pull_requests.push(pull_request.clone())
            }
            // The newest observation of each pull request, the rule the display
            // projection's `task_pull_request_observations` subquery states: the row
            // with the greatest sequence per `pull_request_id`, in the order those
            // latest rows landed. An observation for a pull request this task never
            // linked is kept too; the view does not join the two.
            TaskHistoryEvent::PullRequestObserved { observation } => {
                remember_observation(&mut pull_request_observations, observation)
            }
            // The failure the task is in, the rule the display projection's
            // `last_error` subquery states: `execution_failed` is the only event
            // carrying an error, and a `turn_started` after it is the task going
            // back to work, so it clears the error it left behind.
            TaskHistoryEvent::ExecutionFailed { error, .. } => last_error = Some(error.clone()),
            TaskHistoryEvent::TurnStarted { .. } => last_error = None,
            _ => {}
        }
    }
    let leading_thread = leading_thread(&threads_from_events(&id, &events));
    let read = TaskRead::replay(TaskLog {
        id,
        agent_kind,
        host,
        removed_at_ms,
        created_at_ms,
        events,
    });
    Task {
        id: read.id,
        agent_kind: read.agent_kind,
        host: read.host,
        pull_requests,
        pull_request_observations,
        facts: TaskFacts {
            accepted: read.accepted,
            created_at_ms: read.created_at_ms,
            shown_updated_at_ms: read.created_at_ms,
            intent: read.intent,
            title,
            operator_id,
            operator_label,
            project,
            agent_conversation_id,
            model: None,
            plan,
            execution_status: read.execution_status,
            execution_pause_reason: read.execution_pause_reason,
            execution_mode: read.execution_mode,
            sandbox_id: read.sandbox_id,
            has_sandbox: read.has_sandbox,
            releasing_sandbox_id: read.releasing_sandbox_id,
            launching_sandbox_id: read.launching_sandbox_id,
            capsule_path: read.capsule_path,
            has_capsule: read.has_capsule,
            resumes_at_ms: read.resumes_at_ms,
            limit_window: read.limit_window,
            usage: TaskUsage::default(),
            usage_limits: None,
            last_error,
            latest_operator_message: None,
            tracker_issue: None,
            tracker_delegation: None,
            arrived_from: read.arrived_from,
            tracker_status: None,
            leading_thread,
            start_claim: read.start_claim,
            opening: read.opening,
            pending_inputs: read.pending_inputs,
            pending_replies: read.pending_replies,
        },
    }
}

// Whether a task is one the pull request watch's selector reads: kept, not accepted,
// and either working or stopped on a pause that still watches the pull requests. It
// is the same rule the SQLite projection states in its `WHERE`, read from the typed
// replay both stores fold. The resident's `Task::watches_pull_requests` then narrows
// it to a task that actually linked a pull request and may still work on it.
fn is_pull_request_watch(kept: bool, task: &Task) -> bool {
    if !kept || task.facts.accepted {
        return false;
    }
    match task.facts.execution_status {
        TaskExecutionStatus::Running | TaskExecutionStatus::Pending => true,
        TaskExecutionStatus::Paused => matches!(
            task.facts.execution_pause_reason,
            Some(
                TaskExecutionPauseReason::AwaitingReviewChecks
                    | TaskExecutionPauseReason::AwaitingOperator
            )
        ),
        TaskExecutionStatus::Completed | TaskExecutionStatus::Failed => false,
    }
}

// Whether the log already holds this delivery as an operator input. The steer and the
// wake both carry the input the message became, so either is the write a retry must
// recognise. The Postgres twin of the SQLite `has_operator_input_delivery`, over the
// same events and the same field.
fn operator_input_delivery_recorded(events: &[(i64, TaskHistoryEvent)], delivery_id: &str) -> bool {
    events.iter().any(|(_, event)| match event {
        TaskHistoryEvent::Steer { cue } | TaskHistoryEvent::Wake { cue } => {
            cue.input().and_then(|input| input.external_id.as_deref()) == Some(delivery_id)
        }
        _ => false,
    })
}

// The one event that records a link this task is still missing, or nothing when its
// replayed log already carries the pull request. Identity is the task and the pull
// request id, the same key the SQLite store's fixed event id carries, so a link that
// was already recorded is never appended a second time.
fn link_if_missing(task: &Task, pull_request: &PullRequest) -> Vec<TaskHistoryEvent> {
    if task
        .pull_requests
        .iter()
        .any(|linked| linked.id == pull_request.id)
    {
        return Vec::new();
    }
    vec![TaskHistoryEvent::PullRequestLinked {
        pull_request: pull_request.clone(),
    }]
}

// The observations this batch actually changes, in the order they are accepted. The
// SQLite store decides each observation against the row it just wrote in the same
// transaction, so a second copy of an id in the batch is measured against the first
// rather than the log's older state; folding the batch here does the same. Identity
// for the comparison is the id and the replayed state: an exact repeat and an unknown
// merge state over an otherwise unchanged known state are skipped and the prior
// observation stands.
fn observation_events(
    task: &Task,
    observations: &[PullRequestObservation],
) -> Vec<TaskHistoryEvent> {
    let mut latest = task.pull_request_observations.clone();
    let mut events = Vec::new();
    for observation in observations {
        if latest
            .iter()
            .find(|previous| previous.pull_request_id == observation.pull_request_id)
            .is_some_and(|previous| same_observation(previous, observation))
        {
            continue;
        }
        remember_observation(&mut latest, observation);
        events.push(TaskHistoryEvent::PullRequestObserved {
            observation: observation.clone(),
        });
    }
    events
}

// The SQLite view returns the latest row per pull request in append order.
fn remember_observation(
    observations: &mut Vec<PullRequestObservation>,
    observation: &PullRequestObservation,
) {
    observations.retain(|previous| previous.pull_request_id != observation.pull_request_id);
    observations.push(observation.clone());
}

// The threads a task's log describes, folded in Rust so an external store needs no
// `task_threads` view. Resolution is the newest transition, which is what the view
// derives too.
pub(super) fn threads_from_events(
    task_id: &str,
    events: &[(i64, TaskHistoryEvent)],
) -> Vec<Thread> {
    let mut threads: Vec<Thread> = Vec::new();
    for (at_ms, event) in events {
        match event {
            TaskHistoryEvent::ThreadOpened { thread: opened } => {
                match threads.iter_mut().find(|thread| thread.id == opened.id) {
                    Some(thread) => {
                        thread.kind = opened.kind;
                        thread.title = opened.title.clone();
                        thread.last_raised_at_ms = *at_ms;
                        thread.proposal = opened.proposal.clone();
                        thread.resolving_message_id = None;
                        thread.resolved = false;
                        thread.resolved_by = None;
                        thread.resolved_at_ms = None;
                        thread.messages.push(ThreadMessage {
                            id: format!("m{}", thread.messages.len() + 1),
                            author: ThreadAuthor::Agent,
                            body: opened.body.clone(),
                            at_ms: *at_ms,
                        });
                    }
                    None => threads.push(Thread {
                        id: opened.id.clone(),
                        task_id: task_id.to_owned(),
                        kind: opened.kind,
                        title: opened.title.clone(),
                        opened_at_ms: opened.raised_at_ms,
                        last_raised_at_ms: *at_ms,
                        messages: vec![ThreadMessage {
                            id: "m1".to_owned(),
                            author: ThreadAuthor::Agent,
                            body: opened.body.clone(),
                            at_ms: *at_ms,
                        }],
                        resolved: false,
                        resolved_by: None,
                        resolving_message_id: None,
                        resolved_at_ms: None,
                        transitions: Vec::new(),
                        proposal: opened.proposal.clone(),
                    }),
                }
            }
            TaskHistoryEvent::ThreadMessagePosted {
                thread_id,
                author,
                body,
                ..
            } => {
                if let Some(thread) = threads.iter_mut().find(|thread| thread.id == *thread_id) {
                    thread.messages.push(ThreadMessage {
                        id: format!("m{}", thread.messages.len() + 1),
                        author: *author,
                        body: body.clone(),
                        at_ms: *at_ms,
                    });
                }
            }
            TaskHistoryEvent::ThreadResolved {
                thread_id,
                by,
                resolving_message_id,
            } => {
                if let Some(thread) = threads.iter_mut().find(|thread| thread.id == *thread_id) {
                    thread.resolving_message_id = resolving_message_id.clone();
                    thread.resolved = true;
                    thread.resolved_by = Some(*by);
                    thread.resolved_at_ms = Some(*at_ms);
                    thread.transitions.push(ThreadTransition {
                        at_ms: *at_ms,
                        resolved: true,
                        by: *by,
                    });
                }
            }
            TaskHistoryEvent::ThreadReopened { thread_id, by } => {
                if let Some(thread) = threads.iter_mut().find(|thread| thread.id == *thread_id) {
                    thread.resolving_message_id = None;
                    thread.resolved = false;
                    thread.resolved_by = None;
                    thread.resolved_at_ms = None;
                    thread.transitions.push(ThreadTransition {
                        at_ms: *at_ms,
                        resolved: false,
                        by: *by,
                    });
                }
            }
            _ => {}
        }
    }
    threads.sort_by(|left, right| match (left.resolved, right.resolved) {
        (false, false) => left.opened_at_ms.cmp(&right.opened_at_ms),
        (false, true) => Ordering::Less,
        (true, false) => Ordering::Greater,
        (true, true) => right
            .resolved_at_ms
            .cmp(&left.resolved_at_ms)
            .then(right.opened_at_ms.cmp(&left.opened_at_ms)),
    });
    threads
}

// The ask a task is in the middle of: the newest unresolved thread, which is what the
// display projection names `leading_thread`.
fn leading_thread(threads: &[Thread]) -> Option<LeadingThread> {
    threads
        .iter()
        .filter(|thread| thread.is_unresolved())
        .max_by_key(|thread| thread.last_raised_at_ms)
        .map(|thread| LeadingThread {
            kind: thread.kind,
            title: thread.title.clone(),
            wants_a_person: thread.waits_on_operator(),
        })
}

// The only appends a task that was logically removed still owes: the events that say a
// sandbox or a capsule is gone. Everything else is guarded by the task being kept, or a
// stale lifecycle write could land after the removal.
fn allow_removed(events: &[TaskHistoryEvent]) -> bool {
    !events.is_empty()
        && events.iter().all(|event| {
            matches!(
                event,
                TaskHistoryEvent::SandboxRemoved { .. }
                    | TaskHistoryEvent::SandboxReleased { .. }
                    | TaskHistoryEvent::CapsuleRemoved { .. }
            )
        })
}

#[cfg(test)]
mod tests;
