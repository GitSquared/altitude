use std::error::Error;

use sqlx::{FromRow, PgPool, Sqlite, SqlitePool, Transaction, types::Json};

use crate::id;
use crate::project::Project;
use crate::task::{
    Task, TaskError, TaskExecutionMode, TaskExecutionPauseReason, TaskExecutionStatus, TaskFacts,
    TaskHistoryEvent, ThreadKind,
};
use crate::{
    agent::AgentKind,
    db::Database,
    tracker::IssueReference,
    vcs::{PullRequest, PullRequestObservation},
};

mod claim;
mod commit;
mod dispatch;
mod events;
mod handoff;
mod intake;
mod journey;
mod memory;
mod owner;
// The Postgres backends, proven against a live server by an opt-in fixture. The reply
// runs the same verdict and guarded commit the SQLite path does, over a reduced
// projection instead of the display one. `journey` wires the reduced operations a
// one-shot host needs behind the opt-in `[store]` selection; the display projection
// and the resident's other operations are not implemented there yet.
mod postgres;
mod postgres_state;
mod read;
mod reply;
mod reports;
mod starts;
mod threads;
mod worker_admission;
mod worker_probe;
pub(crate) use worker_admission::WorkerAdmission;
pub(crate) use worker_probe::Scope as WorkerProbeScope;

pub(crate) use handoff::{HandoffCommit, HandoffInspection, HandoffStage};
pub use intake::{Delivery, IntakeCommit, IntakeReceipt};
pub(crate) use journey::{
    AcceptOutcome, SettleOutcome, init_store,
    worker_turn::{WorkerCheckpointReceipt, WorkerOutput, WorkerQuestion, WorkerTurnBinding},
};
pub use journey::{StoreKind, StoreSettings, TaskState};
pub use owner::StoreOwner;
pub(crate) use reply::{ReplyContinuation, ReplyOutcome};

// A pool onto the external store selected by `[store]`, for state that is not a task:
// the Linear installation a cold boot rereads. It is the same connection the task
// store uses, so a caller that already holds a `TaskState` still reaches one database.
pub(crate) async fn postgres_pool(settings: &StoreSettings) -> Result<PgPool, Box<dyn Error>> {
    Ok(postgres_state::PostgresState::connect(settings)
        .await?
        .pool()
        .clone())
}

#[derive(FromRow)]
struct TaskRow {
    id: String,
    agent_kind: Option<AgentKind>,
    host: String,
    last_event_sequence: i64,
    pull_requests: Json<Vec<PullRequest>>,
    observations: Json<Vec<PullRequestObservation>>,
    #[sqlx(flatten)]
    facts: TaskFacts,
}

impl From<TaskRow> for Task {
    fn from(row: TaskRow) -> Self {
        Self {
            id: row.id,
            agent_kind: row.agent_kind,
            host: row.host,
            pull_requests: row.pull_requests.0,
            pull_request_observations: row.observations.0,
            facts: row.facts,
        }
    }
}

#[derive(FromRow)]
struct IntakeRow {
    task_id: String,
    request: String,
}

#[derive(Clone, Debug)]
pub struct TaskDraft {
    pub intent: String,
    pub project: Project,
    pub operator_id: String,
    pub operator_label: String,
    pub host: String,
    pub agent_kind: Option<AgentKind>,
    pub agent_conversation_id: Option<String>,
}

pub enum TransferStaging {
    // The staged pause is recorded; the task is the state read in that transaction,
    // before the write, so the caller suspends what it decided from.
    Staged(Task),
    // The task is already staged and stopped, as read in the transaction.
    AlreadyStopped(Task),
    // A start claim holds the task, so a handover may not begin.
    Starting,
    // The task is gone.
    Missing,
}

#[derive(Clone)]
pub struct TaskStore {
    pool: SqlitePool,
}

impl TaskStore {
    pub fn new(database: &Database) -> Self {
        Self {
            pool: database.pool().clone(),
        }
    }

    pub async fn list(&self) -> Result<Vec<Task>, TaskError> {
        sqlx::query_as::<_, TaskRow>(concat!(
            include_str!("read_task.sql"),
            " WHERE tasks.removed_at_ms IS NULL ORDER BY last_event_sequence DESC"
        ))
        .fetch_all(&self.pool)
        .await
        .map(|rows| rows.into_iter().map(Task::from).collect())
        .map_err(TaskError::Database)
    }

    pub async fn in_play(&self) -> Result<Vec<Task>, TaskError> {
        sqlx::query_as::<_, TaskRow>(concat!(
            include_str!("read_task.sql"),
            " WHERE tasks.removed_at_ms IS NULL",
            " AND NOT EXISTS (SELECT 1 FROM finished_tasks WHERE finished_tasks.task_id = tasks.id)",
            " ORDER BY last_event_sequence DESC"
        ))
        .fetch_all(&self.pool)
        .await
        .map(|rows| rows.into_iter().map(Task::from).collect())
        .map_err(TaskError::Database)
    }

    pub async fn list_pull_request_watches(&self) -> Result<Vec<Task>, TaskError> {
        sqlx::query_as::<_, TaskRow>(concat!(
            include_str!("read_task.sql"),
            " WHERE tasks.removed_at_ms IS NULL",
            " AND (execution_status IN ('running', 'pending')",
            " OR (execution_status = 'paused'",
            " AND execution_pause_reason IN ('awaiting_review_checks', 'awaiting_operator')))",
            " ORDER BY last_event_sequence DESC"
        ))
        .fetch_all(&self.pool)
        .await
        .map(|rows| rows.into_iter().map(Task::from).collect())
        .map_err(TaskError::Database)
    }

    pub async fn task_for_thread(
        &self,
        task_id: &str,
        thread_id: &str,
    ) -> Result<Option<Task>, TaskError> {
        let known: Option<i64> =
            sqlx::query_scalar("SELECT 1 FROM task_threads WHERE task_id = ?1 AND id = ?2")
                .bind(task_id)
                .bind(thread_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(TaskError::Database)?;
        match known {
            Some(_) => self.get(task_id).await,
            None => Ok(None),
        }
    }

    pub async fn get(&self, task_id: &str) -> Result<Option<Task>, TaskError> {
        sqlx::query_as::<_, TaskRow>(concat!(
            include_str!("read_task.sql"),
            " WHERE tasks.id = ?"
        ))
        .bind(task_id)
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.map(Task::from))
        .map_err(TaskError::Database)
    }

    pub(super) async fn operator_status(
        &self,
        task_id: &str,
        owner: &str,
    ) -> Result<Option<OperatorStatus>, TaskError> {
        let row: Option<(String, String, Option<String>)> = sqlx::query_as(r#"
SELECT tasks.id,
    CASE WHEN EXISTS (SELECT 1 FROM finished_tasks f WHERE f.task_id = tasks.id)
         THEN 'completed'
         ELSE COALESCE((SELECT payload ->> '$.data.execution_status'
                        FROM task_event_logs
                        WHERE task_id = tasks.id AND json_type(payload, '$.data.execution_status') IS NOT NULL
                        ORDER BY sequence DESC LIMIT 1), 'pending')
    END AS execution_status,
    (SELECT payload ->> '$.data.execution_pause_reason'
     FROM task_event_logs
     WHERE task_id = tasks.id AND json_type(payload, '$.data.execution_pause_reason') IS NOT NULL
     ORDER BY sequence DESC LIMIT 1) AS execution_pause_reason
FROM tasks
WHERE tasks.id = ?1 AND tasks.removed_at_ms IS NULL
  AND (SELECT payload ->> '$.data.operator_id' FROM task_event_logs
       WHERE task_id = tasks.id AND event_type = 'intent_expressed'
       ORDER BY sequence ASC LIMIT 1) = ?2
        "#).bind(task_id).bind(owner).fetch_optional(&self.pool)
            .await.map_err(TaskError::Database)?;
        row.map(OperatorStatus::decode).transpose()
    }

    pub async fn create(
        &self,
        draft: TaskDraft,
        history: Option<&[(i64, TaskHistoryEvent)]>,
        arrival: &[TaskHistoryEvent],
    ) -> Result<Task, TaskError> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(TaskError::Database)?;
        // Binding is idempotent: if an active task already holds this issue, that
        // task is the answer, and founding a second one would double the work.
        // Read under the same write lock that would have created the second task.
        if let Some(reference) = tracker_binding(arrival)
            && let Some(existing) = Self::active_bound_task(&mut transaction, reference).await?
        {
            transaction.commit().await.map_err(TaskError::Database)?;
            return Ok(existing);
        }
        let task_id = Self::insert_task(&mut transaction, draft, history, arrival).await?;
        let task = Self::read_task(&mut transaction, &task_id).await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(task)
    }

    pub async fn admit(
        &self,
        draft: TaskDraft,
        delivery: &Delivery,
    ) -> Result<IntakeReceipt, TaskError> {
        let request = intake::request_of(&draft)?;
        self.admit_bound(draft, delivery, &request, &[]).await
    }

    pub async fn admit_bound(
        &self,
        draft: TaskDraft,
        delivery: &Delivery,
        request: &str,
        arrival: &[TaskHistoryEvent],
    ) -> Result<IntakeReceipt, TaskError> {
        let operator_id = draft.operator_id.clone();
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(TaskError::Database)?;
        if let Some(existing) = Self::intake(&mut transaction, &operator_id, &delivery.id).await? {
            transaction.commit().await.map_err(TaskError::Database)?;
            if existing.request != request {
                return Err(intake::request_mismatch());
            }
            return Ok(IntakeReceipt {
                task_id: existing.task_id,
                created: false,
            });
        }
        // A session-bound delegation is identified by its session, not by the issue:
        // the issue binding is about the issue and only while the task is active, and
        // another operator's active task is not this delivery's to capture. A delivery
        // with no session keeps the issue binding exactly as before.
        let reference = tracker_binding(arrival);
        let session = tracker_session(arrival);
        let admitted = match reference {
            Some(reference) => match session {
                Some(session) => {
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
                        None => match Self::active_bound_task(&mut transaction, reference)
                            .await?
                            .map(|task| task.id)
                        {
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
                        },
                    }
                }
                None => Self::active_bound_task(&mut transaction, reference)
                    .await?
                    .map(|task| task.id),
            },
            None => None,
        };
        if let Some(existing) = admitted {
            // Bind this delivery's session to the task it reused as well as to one it
            // founded: a reused active task leaves this session unbound otherwise, and a
            // later completion would let a redelivery found a second one.
            if let (Some(reference), Some(session)) = (reference, session) {
                Self::record_session_admission(
                    &mut transaction,
                    &reference.workspace_id,
                    &operator_id,
                    session,
                    &existing,
                )
                .await?;
            }
            Self::record_intake(
                &mut transaction,
                &operator_id,
                &delivery.id,
                &existing,
                request,
            )
            .await?;
            transaction.commit().await.map_err(TaskError::Database)?;
            return Ok(IntakeReceipt {
                task_id: existing,
                created: false,
            });
        }
        let task_id = Self::insert_task(&mut transaction, draft, None, arrival).await?;
        if let (Some(reference), Some(session)) = (reference, session) {
            Self::record_session_admission(
                &mut transaction,
                &reference.workspace_id,
                &operator_id,
                session,
                &task_id,
            )
            .await?;
        }
        Self::record_intake(
            &mut transaction,
            &operator_id,
            &delivery.id,
            &task_id,
            request,
        )
        .await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(IntakeReceipt {
            task_id,
            created: true,
        })
    }

    pub async fn intake_committed(
        &self,
        operator_id: &str,
        delivery_id: &str,
    ) -> Result<Option<IntakeCommit>, TaskError> {
        let row = sqlx::query_as::<_, (String, String)>(
            "SELECT task_id, request FROM task_intake \
             WHERE operator_id = ?1 AND delivery_id = ?2",
        )
        .bind(operator_id)
        .bind(delivery_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(TaskError::Database)?;
        Ok(row.map(|(task_id, request)| IntakeCommit { task_id, request }))
    }

    async fn insert_task(
        transaction: &mut Transaction<'_, Sqlite>,
        draft: TaskDraft,
        history: Option<&[(i64, TaskHistoryEvent)]>,
        arrival: &[TaskHistoryEvent],
    ) -> Result<String, TaskError> {
        let TaskDraft {
            intent,
            project,
            operator_id,
            operator_label,
            host,
            agent_kind,
            agent_conversation_id,
        } = draft;
        let task_id = loop {
            let candidate = id::task();
            let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM tasks WHERE id = ?")
                .bind(&candidate)
                .fetch_optional(&mut **transaction)
                .await
                .map_err(TaskError::Database)?;
            if exists.is_none() {
                break candidate;
            }
        };
        sqlx::query(
            r#"
            INSERT INTO tasks (id, agent_kind, host, created_at_ms)
            VALUES (?1, ?2, ?3, ?4)
        "#,
        )
        .bind(&task_id)
        .bind(agent_kind)
        .bind(host)
        .bind(now_ms())
        .execute(&mut **transaction)
        .await
        .map_err(TaskError::Database)?;
        match history {
            Some(history) => {
                Self::write_recorded_events(transaction, &task_id, history).await?;
            }
            None => {
                Self::write_events(
                    transaction,
                    &task_id,
                    &[TaskHistoryEvent::IntentExpressed {
                        execution_status: TaskExecutionStatus::Pending,
                        execution_mode: TaskExecutionMode::Autopilot,
                        has_sandbox: false,
                        has_capsule: false,
                        intent,
                        project,
                        operator_id,
                        operator_label,
                        agent_conversation_id,
                    }],
                )
                .await?;
            }
        }
        Self::write_events(transaction, &task_id, arrival).await?;
        Ok(task_id)
    }

    async fn intake(
        transaction: &mut Transaction<'_, Sqlite>,
        operator_id: &str,
        delivery_id: &str,
    ) -> Result<Option<IntakeRow>, TaskError> {
        sqlx::query_as::<_, IntakeRow>(
            "SELECT task_id, request FROM task_intake \
             WHERE operator_id = ?1 AND delivery_id = ?2",
        )
        .bind(operator_id)
        .bind(delivery_id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(TaskError::Database)
    }

    async fn record_intake(
        transaction: &mut Transaction<'_, Sqlite>,
        operator_id: &str,
        delivery_id: &str,
        task_id: &str,
        request: &str,
    ) -> Result<(), TaskError> {
        sqlx::query(
            "INSERT INTO task_intake (operator_id, delivery_id, task_id, request, received_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .bind(operator_id)
        .bind(delivery_id)
        .bind(task_id)
        .bind(request)
        .bind(now_ms())
        .execute(&mut **transaction)
        .await
        .map_err(TaskError::Database)?;
        Ok(())
    }

    async fn session_admitted_task(
        transaction: &mut Transaction<'_, Sqlite>,
        workspace_id: &str,
        operator_id: &str,
        session_id: &str,
    ) -> Result<Option<String>, TaskError> {
        sqlx::query_scalar::<_, String>(
            "SELECT task_id FROM tracker_session_admission \
             WHERE workspace_id = ?1 AND operator_id = ?2 AND session_id = ?3",
        )
        .bind(workspace_id)
        .bind(operator_id)
        .bind(session_id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(TaskError::Database)
    }

    async fn record_session_admission(
        transaction: &mut Transaction<'_, Sqlite>,
        workspace_id: &str,
        operator_id: &str,
        session_id: &str,
        task_id: &str,
    ) -> Result<(), TaskError> {
        sqlx::query(
            "INSERT INTO tracker_session_admission \
             (workspace_id, operator_id, session_id, task_id, admitted_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT (workspace_id, operator_id, session_id) DO NOTHING",
        )
        .bind(workspace_id)
        .bind(operator_id)
        .bind(session_id)
        .bind(task_id)
        .bind(now_ms())
        .execute(&mut **transaction)
        .await
        .map_err(TaskError::Database)?;
        Ok(())
    }

    // The operator a task was founded for, read from its founding event rather than a
    // session-admission row: a task admitted before the session table existed still has
    // an owner, and that owner is the one who may redelegate it.
    async fn task_operator(
        transaction: &mut Transaction<'_, Sqlite>,
        task_id: &str,
    ) -> Result<Option<String>, TaskError> {
        sqlx::query_scalar::<_, String>(
            "SELECT json_extract(payload, '$.data.operator_id') FROM task_event_logs \
             WHERE task_id = ?1 AND event_type = 'intent_expressed' \
             ORDER BY sequence ASC LIMIT 1",
        )
        .bind(task_id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(TaskError::Database)
    }

    async fn active_bound_task(
        transaction: &mut Transaction<'_, Sqlite>,
        reference: &IssueReference,
    ) -> Result<Option<Task>, TaskError> {
        let provider = match serde_json::to_value(reference.provider) {
            Ok(serde_json::Value::String(provider)) => provider,
            Ok(_) => unreachable!("a tracker kind serializes to a string"),
            Err(error) => return Err(TaskError::HistoryData(error)),
        };
        // The reasons that mean "the tracker ended this" are a rule about a task, not
        // about a query: the newest candidates come back and the rule leaves out the
        // ones that are records rather than work, so one list serves every caller.
        let rows = sqlx::query_as::<_, TaskRow>(concat!(
            include_str!("read_task.sql"),
            r#" WHERE tasks.removed_at_ms IS NULL
                  AND NOT EXISTS (
                      SELECT 1 FROM finished_tasks WHERE finished_tasks.task_id = tasks.id
                  )
                  AND EXISTS (
                      SELECT 1 FROM task_event_logs AS bound
                      WHERE bound.task_id = tasks.id
                        AND bound.event_type = 'tracker_issue_bound'
                        AND bound.payload ->> '$.data.issue.issue.reference.provider' = ?1
                        AND bound.payload ->> '$.data.issue.issue.reference.workspace_id' = ?2
                        AND bound.payload ->> '$.data.issue.issue.reference.id' = ?3
                  )
                ORDER BY tasks.created_at_ms DESC
                LIMIT 5"#
        ))
        .bind(provider)
        .bind(&reference.workspace_id)
        .bind(&reference.id)
        .fetch_all(&mut **transaction)
        .await
        .map_err(TaskError::Database)?;
        Ok(rows.into_iter().map(Task::from).find(|task| {
            !task
                .facts
                .execution_pause_reason
                .as_ref()
                .is_some_and(TaskExecutionPauseReason::is_out_of_play)
        }))
    }

    pub async fn is_kept(&self, task_id: &str) -> Result<bool, TaskError> {
        let active: Option<bool> =
            sqlx::query_scalar("SELECT removed_at_ms IS NULL FROM tasks WHERE id = ?")
                .bind(task_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(TaskError::Database)?;
        Ok(active.unwrap_or(false))
    }

    async fn read_task(
        transaction: &mut Transaction<'_, Sqlite>,
        task_id: &str,
    ) -> Result<Task, TaskError> {
        Self::read_task_optional(transaction, task_id)
            .await?
            .ok_or(TaskError::Database(sqlx::Error::RowNotFound))
    }

    async fn read_task_optional(
        transaction: &mut Transaction<'_, Sqlite>,
        task_id: &str,
    ) -> Result<Option<Task>, TaskError> {
        sqlx::query_as::<_, TaskRow>(concat!(
            include_str!("read_task.sql"),
            " WHERE tasks.id = ?"
        ))
        .bind(task_id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(TaskError::Database)
        .map(|row| row.map(Task::from))
    }

    async fn read_task_if_kept(
        transaction: &mut Transaction<'_, Sqlite>,
        task_id: &str,
    ) -> Result<Option<Task>, TaskError> {
        sqlx::query_as::<_, TaskRow>(concat!(
            include_str!("read_task.sql"),
            " WHERE tasks.id = ? AND tasks.removed_at_ms IS NULL"
        ))
        .bind(task_id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(TaskError::Database)
        .map(|row| row.map(Task::from))
    }

    pub async fn relinquish(
        &self,
        task_id: &str,
        transfer_id: &str,
        recipient: &str,
    ) -> Result<(), TaskError> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(TaskError::Database)?;
        Self::write_events(
            &mut transaction,
            task_id,
            &[TaskHistoryEvent::TransferCommitted {
                transfer_id: transfer_id.to_owned(),
                destination: recipient.to_owned(),
            }],
        )
        .await?;
        sqlx::query("UPDATE tasks SET removed_at_ms = ? WHERE id = ?")
            .bind(now_ms())
            .bind(task_id)
            .execute(&mut *transaction)
            .await
            .map_err(TaskError::Database)?;
        transaction.commit().await.map_err(TaskError::Database)
    }

    pub async fn forget(&self, task_id: &str) -> Result<(), TaskError> {
        sqlx::query("DELETE FROM tasks WHERE id = ?")
            .bind(task_id)
            .execute(&self.pool)
            .await
            .map_err(TaskError::Database)?;
        Ok(())
    }

    pub async fn remove(&self, task_id: &str) -> Result<(), TaskError> {
        sqlx::query("UPDATE tasks SET removed_at_ms = ? WHERE id = ?")
            .bind(now_ms())
            .bind(task_id)
            .execute(&self.pool)
            .await
            .map_err(TaskError::Database)?;
        Ok(())
    }
}

fn tracker_binding(events: &[TaskHistoryEvent]) -> Option<&IssueReference> {
    events.iter().find_map(|event| match event {
        TaskHistoryEvent::TrackerIssueBound { issue, .. } => Some(&issue.issue.reference),
        _ => None,
    })
}

// The session a delegation was made in, when the tracker opened one for it. A task
// founded for a session is that session's one task, whether or not it is still active.
fn tracker_session(events: &[TaskHistoryEvent]) -> Option<&str> {
    events.iter().find_map(|event| match event {
        TaskHistoryEvent::TrackerIssueBound {
            delegation: Some(session),
            ..
        } => Some(session.as_str()),
        _ => None,
    })
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OperatorStatus {
    task_id: String,
    execution_status: TaskExecutionStatus,
    pause_reason: Option<TaskExecutionPauseReason>,
    // The one open thread that still waits on the operator, so a client can name the
    // thread it must reply in rather than read every event to find it. The store's own
    // `operator_status` projection does not fold threads; the caller adds this from the
    // shared thread read, which both backends answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thread_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thread_kind: Option<ThreadKind>,
}

impl OperatorStatus {
    pub(crate) fn task_id(&self) -> &str {
        &self.task_id
    }

    pub(crate) fn with_thread(mut self, thread: Option<(String, ThreadKind)>) -> Self {
        if let Some((id, kind)) = thread {
            self.thread_id = Some(id);
            self.thread_kind = Some(kind);
        }
        self
    }

    fn decode(
        (task_id, status, pause_reason): (String, String, Option<String>),
    ) -> Result<Self, TaskError> {
        let execution_status = serde_json::from_value(serde_json::Value::String(status))
            .map_err(TaskError::HistoryData)?;
        let pause_reason = pause_reason
            .map(|reason| serde_json::from_value(serde_json::Value::String(reason)))
            .transpose()
            .map_err(TaskError::HistoryData)?;
        Ok(Self {
            task_id,
            execution_status,
            pause_reason,
            thread_id: None,
            thread_kind: None,
        })
    }
}
