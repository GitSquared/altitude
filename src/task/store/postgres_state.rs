// The Postgres journey backend: the start, settle and guarded appends the one-shot
// host needs, each a reduced projection and a conditional batch over the same
// `tasks.revision` row the claim and reply use. The display projection and the
// resident's other operations are deliberately not here; the opt-in store cannot
// perform them yet.

use std::cmp::Ordering;
use std::env;
use std::error::Error;
use std::slice;

use uuid::Uuid;

use super::claim::{ClaimBackend, ClaimOutcome, ClaimRead, TaskRevision};
use super::events::RunStart;
use super::journey::{
    HandoffStageClaim, JourneyBackend, KeptRead, SettleOutcome, SettleRead, StartDraft,
    StartOutcome, StartRead, record_settle, record_start,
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

#[derive(Clone)]
pub struct PostgresState {
    pool: sqlx::PgPool,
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

    async fn claim_handoff_stage(
        &self,
        task_id: &str,
        expected: TaskRevision,
        transfer_id: &str,
        event: &TaskHistoryEvent,
    ) -> Result<HandoffStageClaim, TaskError> {
        let mut transaction = self.pool.begin().await.map_err(TaskError::Database)?;
        let lock_key = handoff_lock_key(transfer_id);
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(lock_key)
            .execute(&mut *transaction)
            .await
            .map_err(TaskError::Database)?;
        let task: Option<(bool, i64)> =
            sqlx::query_as("SELECT removed_at_ms IS NULL, revision FROM tasks WHERE id = $1")
                .bind(task_id)
                .fetch_optional(&mut *transaction)
                .await
                .map_err(TaskError::Database)?;
        let Some((kept, revision)) = task else {
            transaction.rollback().await.map_err(TaskError::Database)?;
            return Ok(HandoffStageClaim::Contended);
        };
        if !kept || revision != expected.0 {
            transaction.rollback().await.map_err(TaskError::Database)?;
            return Ok(HandoffStageClaim::Contended);
        }
        let other: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM task_event_logs WHERE task_id <> $1 \
             AND event_type IN ('transfer_staged', 'transfer_committed') \
             AND payload #>> '{data,transfer_id}' = $2 LIMIT 1",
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
        let payload = serde_json::to_string(event).map_err(TaskError::HistoryData)?;
        sqlx::query(
            "INSERT INTO task_event_logs (id, task_id, recorded_at_ms, payload) \
             VALUES ($1, $2, $3, $4::jsonb)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(task_id)
        .bind(now_ms())
        .bind(payload)
        .execute(&mut *transaction)
        .await
        .map_err(TaskError::Database)?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(HandoffStageClaim::Staged)
    }

    async fn append_handoff(
        &self,
        task_id: &str,
        expected: TaskRevision,
        event: &TaskHistoryEvent,
    ) -> Result<bool, TaskError> {
        let payload = serde_json::to_string(event).map_err(TaskError::HistoryData)?;
        let (written,): (bool,) = sqlx::query_as(
            r#"
            WITH won AS (
                UPDATE tasks SET removed_at_ms = $3, revision = revision
                WHERE tasks.id = $1 AND tasks.removed_at_ms IS NULL
                  AND tasks.revision = $2
                RETURNING tasks.id
            ),
            appended AS (
                INSERT INTO task_event_logs (id, task_id, recorded_at_ms, payload)
                SELECT $4, won.id, $5, $6::jsonb FROM won RETURNING 1
            )
            SELECT EXISTS (SELECT 1 FROM appended)
            "#,
        )
        .bind(task_id)
        .bind(expected.0)
        .bind(now_ms())
        .bind(Uuid::new_v4().to_string())
        .bind(now_ms())
        .bind(payload)
        .fetch_one(&self.pool)
        .await
        .map_err(TaskError::Database)?;
        Ok(written)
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

impl PostgresState {
    pub(super) fn unsupported<T>(&self, operation: &'static str) -> Result<T, TaskError> {
        Err(TaskError::Unsupported(operation))
    }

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

    pub(super) async fn held_owner(&self) -> Result<Option<(String, i64)>, TaskError> {
        sqlx::query_as("SELECT owner, acquired_at_ms FROM store_invocation WHERE id = 'invocation'")
            .fetch_optional(&self.pool)
            .await
            .map_err(TaskError::Database)
    }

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

    pub(super) async fn transfer_task_ids(
        &self,
        transfer_id: &str,
    ) -> Result<Vec<String>, TaskError> {
        sqlx::query_scalar(
            "SELECT DISTINCT task_id FROM task_event_logs \
             WHERE event_type IN ('transfer_staged', 'transfer_committed') \
               AND payload #>> '{data,transfer_id}' = $1 ORDER BY task_id",
        )
        .bind(transfer_id)
        .fetch_all(&self.pool)
        .await
        .map_err(TaskError::Database)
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

    pub(super) async fn admit(
        &self,
        draft: TaskDraft,
        delivery: &Delivery,
    ) -> Result<IntakeReceipt, TaskError> {
        let request = super::intake::request_of(&draft)?;
        self.admit_bound(draft, delivery, &request, &[]).await
    }

    pub(super) async fn admit_bound(
        &self,
        draft: TaskDraft,
        delivery: &Delivery,
        request: &str,
        arrival: &[TaskHistoryEvent],
    ) -> Result<IntakeReceipt, TaskError> {
        let operator_id = draft.operator_id.clone();
        let task_id = id::task();
        let session = super::tracker_session(arrival);
        let mut transaction = self.pool.begin().await.map_err(TaskError::Database)?;
        let bound = match (super::tracker_binding(arrival), session) {
            // A session-bound delegation is identified by its session, not by the
            // issue: the issue binding is about the issue and only while the task is
            // active, and another operator's active task is not this delivery's to
            // capture.
            (Some(reference), Some(session)) => {
                Self::lock_session(&mut transaction, reference, &operator_id, session).await?;
                match Self::session_admitted_task(
                    &mut transaction,
                    &reference.workspace_id,
                    &operator_id,
                    session,
                )
                .await?
                {
                    // The session's own task, whether or not it is still active.
                    Some(task) => Some(task),
                    None => {
                        Self::lock_issue_binding(&mut transaction, reference).await?;
                        match Self::active_bound_task(&mut transaction, reference).await? {
                            // The operator's own work on the issue, taken from the
                            // task's founding event rather than a new admission row, so
                            // a task admitted before the session table existed is still
                            // this operator's to redelegate.
                            Some(active)
                                if Self::task_operator(&mut transaction, &active)
                                    .await?
                                    .as_deref()
                                    == Some(operator_id.as_str()) =>
                            {
                                Some(active)
                            }
                            // Another operator's work is not this delivery's to take.
                            Some(_) => {
                                return Err(TaskError::OperationRejected(
                                    "the issue this delegation names is already being worked by another operator",
                                ));
                            }
                            None => None,
                        }
                    }
                }
            }
            (Some(reference), None) => {
                Self::lock_issue_binding(&mut transaction, reference).await?;
                Self::active_bound_task(&mut transaction, reference).await?
            }
            (None, _) => None,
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
            // Bind this delivery's session to the task it reused as well as to one it
            // founded: a reused active task leaves this session unbound otherwise, and a
            // later completion would let a redelivery found a second one.
            if let (Some(reference), Some(session)) = (super::tracker_binding(arrival), session) {
                Self::record_session_admission(
                    &mut transaction,
                    &reference.workspace_id,
                    &operator_id,
                    session,
                    &bound,
                )
                .await?;
            }
            transaction.commit().await.map_err(TaskError::Database)?;
            return Ok(IntakeReceipt {
                task_id: bound,
                created: false,
            });
        }
        Self::insert_task(&mut transaction, &task_id, draft, arrival).await?;
        if let (Some(reference), Some(session)) = (super::tracker_binding(arrival), session) {
            Self::record_session_admission(
                &mut transaction,
                &reference.workspace_id,
                &operator_id,
                session,
                &task_id,
            )
            .await?;
        }
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(IntakeReceipt {
            task_id,
            created: true,
        })
    }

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

    async fn lock_session(
        connection: &mut sqlx::PgConnection,
        reference: &IssueReference,
        operator_id: &str,
        session_id: &str,
    ) -> Result<(), TaskError> {
        let key = format!("{}:{}:{}", reference.workspace_id, operator_id, session_id);
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(key)
            .execute(&mut *connection)
            .await
            .map_err(TaskError::Database)?;
        Ok(())
    }

    async fn session_admitted_task(
        connection: &mut sqlx::PgConnection,
        workspace_id: &str,
        operator_id: &str,
        session_id: &str,
    ) -> Result<Option<String>, TaskError> {
        sqlx::query_scalar::<_, String>(
            "SELECT task_id FROM tracker_session_admission \
             WHERE workspace_id = $1 AND operator_id = $2 AND session_id = $3",
        )
        .bind(workspace_id)
        .bind(operator_id)
        .bind(session_id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(TaskError::Database)
    }

    async fn record_session_admission(
        connection: &mut sqlx::PgConnection,
        workspace_id: &str,
        operator_id: &str,
        session_id: &str,
        task_id: &str,
    ) -> Result<(), TaskError> {
        sqlx::query(
            "INSERT INTO tracker_session_admission \
             (workspace_id, operator_id, session_id, task_id, admitted_at_ms) \
             VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (workspace_id, operator_id, session_id) DO NOTHING",
        )
        .bind(workspace_id)
        .bind(operator_id)
        .bind(session_id)
        .bind(task_id)
        .bind(now_ms())
        .execute(&mut *connection)
        .await
        .map_err(TaskError::Database)?;
        Ok(())
    }

    // The operator a task was founded for, read from its founding event rather than a
    // session-admission row: a task admitted before the session table existed still has
    // an owner, and that owner is the one who may redelegate it.
    async fn task_operator(
        connection: &mut sqlx::PgConnection,
        task_id: &str,
    ) -> Result<Option<String>, TaskError> {
        sqlx::query_scalar::<_, String>(
            "SELECT payload #>> '{data,operator_id}' FROM task_event_logs \
             WHERE task_id = $1 AND event_type = 'intent_expressed' \
             ORDER BY sequence ASC LIMIT 1",
        )
        .bind(task_id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(TaskError::Database)
    }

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
            SettleOutcome::AlreadySettled | SettleOutcome::Refused | SettleOutcome::Contended => {
                Ok(None)
            }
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
    let mut tracker_issue = None;
    let mut tracker_delegation = None;
    let mut tracker_status = None;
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
            // The binding the display projection's `tracker_issue` subquery states: the
            // latest `tracker_issue_bound` names the issue. `tracker_delegation` is the
            // latest of either binding event, the session for an issue and the document
            // for a discussion, so a cold reporter can tell whose work a task is.
            TaskHistoryEvent::TrackerIssueBound { issue, delegation } => {
                tracker_issue = Some(issue.issue.reference.clone());
                tracker_delegation = delegation.clone();
            }
            TaskHistoryEvent::TrackerDiscussionBound { discussion } => {
                tracker_delegation = Some(discussion.clone());
            }
            TaskHistoryEvent::TrackerSynced { status, .. } => tracker_status = *status,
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
            tracker_issue,
            tracker_delegation,
            arrived_from: read.arrived_from,
            tracker_status,
            leading_thread,
            start_claim: read.start_claim,
            opening: read.opening,
            pending_inputs: read.pending_inputs,
            pending_replies: read.pending_replies,
        },
    }
}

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

fn operator_input_delivery_recorded(events: &[(i64, TaskHistoryEvent)], delivery_id: &str) -> bool {
    events.iter().any(|(_, event)| match event {
        TaskHistoryEvent::Steer { cue } | TaskHistoryEvent::Wake { cue } => {
            cue.input().and_then(|input| input.external_id.as_deref()) == Some(delivery_id)
        }
        _ => false,
    })
}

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

fn remember_observation(
    observations: &mut Vec<PullRequestObservation>,
    observation: &PullRequestObservation,
) {
    observations.retain(|previous| previous.pull_request_id != observation.pull_request_id);
    observations.push(observation.clone());
}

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

fn handoff_lock_key(transfer_id: &str) -> i64 {
    let hash =
        blake3::hash(format!("altitude https handoff transfer v1\n{transfer_id}").as_bytes());
    i64::from_le_bytes(
        hash.as_bytes()[..8]
            .try_into()
            .expect("a fixed-length digest"),
    )
}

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
