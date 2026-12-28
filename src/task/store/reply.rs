use std::future::Future;

use super::*;

use crate::task::{Cue, ThreadAuthor, is_awake_facts};

use super::claim::TaskRevision;

// A reply is read → decide → commit, so the decision can be shared and the two
// backend-specific operations can be the only thing a store owns: one coherent read of
// the facts the decision touches and the message id it must not write twice, and one
// guarded append of the whole batch. The verdict between them is pure, so a second
// store decides exactly as this one does and no authorization or wake rule is restated
// per backend.

#[derive(Clone, Debug)]
pub(super) struct ReplyDraft {
    pub id: String,
    pub thread_id: String,
    pub body: String,
}

#[derive(Clone, Debug)]
pub(super) struct ReplyFacts {
    pub execution_status: TaskExecutionStatus,
    pub accepted: bool,
    pub pause_reason: Option<TaskExecutionPauseReason>,
    pub operator_id: Option<String>,
}

impl From<&Task> for ReplyFacts {
    fn from(task: &Task) -> Self {
        Self {
            execution_status: task.facts.execution_status.clone(),
            accepted: task.facts.accepted,
            pause_reason: task.facts.execution_pause_reason.clone(),
            operator_id: task.facts.operator_id.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub enum ReplyContinuation {
    // The reply put a stopped task back in line.
    Queued,
    // The task was already awake, so the reply steered the turn it is in.
    Steered,
}

#[derive(Clone, Debug)]
pub struct ReplyReceipt {
    pub reply_id: String,
    pub thread_id: String,
    pub body: String,
    pub continuation: Option<ReplyContinuation>,
}

pub(super) struct ReplyRead {
    pub facts: ReplyFacts,
    pub revision: TaskRevision,
    pub kept: bool,
    pub thread_exists: bool,
    pub recorded: Option<ReplyReceipt>,
}

pub(super) enum ReplyVerdict {
    // Append these events: the operator's message and, when the task is not finished
    // with, the one continuation it sets moving.
    Append(Vec<TaskHistoryEvent>),
    // The reply id is already in the log: the write that was retried already landed.
    AlreadyApplied,
    // The task is gone or another operator's, the thread is not on it, or the id names a
    // reply in a different thread.
    Refuse(&'static str),
}

pub(super) fn reply_verdict(read: &ReplyRead, operator: &str, draft: &ReplyDraft) -> ReplyVerdict {
    if !read.thread_exists {
        return ReplyVerdict::Refuse("no such thread on this task");
    }
    if !read.kept {
        return ReplyVerdict::Refuse("this task is no longer active");
    }
    if read.facts.operator_id.as_deref() != Some(operator) {
        return ReplyVerdict::Refuse("this task belongs to another operator");
    }
    match &read.recorded {
        Some(recorded) if recorded.thread_id != draft.thread_id => {
            return ReplyVerdict::Refuse("this reply id already names another thread");
        }
        Some(recorded) if recorded.body != draft.body => {
            return ReplyVerdict::Refuse("this reply id already names another message");
        }
        Some(_) => return ReplyVerdict::AlreadyApplied,
        None => {}
    }
    ReplyVerdict::Append(reply_events(&read.facts, draft))
}

pub(super) fn reply_events(facts: &ReplyFacts, draft: &ReplyDraft) -> Vec<TaskHistoryEvent> {
    let mut events = vec![TaskHistoryEvent::ThreadMessagePosted {
        thread_id: draft.thread_id.clone(),
        author: ThreadAuthor::Operator,
        body: draft.body.clone(),
        id: Some(draft.id.clone()),
    }];
    let may_wake =
        !facts.accepted && facts.pause_reason != Some(TaskExecutionPauseReason::Transfer);
    if may_wake {
        events.extend(TaskHistoryEvent::steer_or_wake(
            is_awake_facts(&facts.execution_status),
            Cue::Reply {
                thread_id: draft.thread_id.clone(),
                reply_id: Some(draft.id.clone()),
            },
            |_| reply_opening(&draft.thread_id),
        ));
    }
    events
}

// What a reply opens the turn it queues with. It is built beside the write so a caller
// holding only the store wakes the next run with the same words the resident host does.
pub(super) fn reply_opening(thread_id: &str) -> String {
    format!(
        "The operator replied on thread {thread_id}. Read the thread and the task, answer in the thread, and do the work the reply asks for. Continue autonomously if there is more to do."
    )
}

pub(super) enum ReplyCommit {
    Applied,
    AlreadyApplied,
    Conflict,
}

pub(super) trait ReplyBackend {
    fn read_reply(
        &self,
        task_id: &str,
        thread_id: &str,
        reply_id: &str,
    ) -> impl Future<Output = Result<Option<ReplyRead>, TaskError>> + Send;

    fn append_reply(
        &self,
        task_id: &str,
        expected: TaskRevision,
        reply_id: &str,
        events: &[TaskHistoryEvent],
    ) -> impl Future<Output = Result<ReplyCommit, TaskError>> + Send;
}

pub(crate) enum ReplyOutcome {
    Recorded(ReplyReceipt),
    Refused(&'static str),
    Contended,
    Missing,
}

const REPLY_ATTEMPTS: usize = 4;

pub(super) async fn append_reply<B: ReplyBackend + Sync>(
    backend: &B,
    operator: &str,
    task_id: &str,
    draft: &ReplyDraft,
) -> Result<ReplyOutcome, TaskError> {
    for _ in 0..REPLY_ATTEMPTS {
        let Some(read) = backend
            .read_reply(task_id, &draft.thread_id, &draft.id)
            .await?
        else {
            return Ok(ReplyOutcome::Missing);
        };
        match reply_verdict(&read, operator, draft) {
            ReplyVerdict::AlreadyApplied => {
                // The verdict checked the thread, the body, the task's life and its owner
                // against this read, so the record it names is the reply this caller made.
                return Ok(match read.recorded {
                    Some(recorded) => ReplyOutcome::Recorded(recorded),
                    None => ReplyOutcome::Refused("the reply was recorded but is not readable"),
                });
            }
            ReplyVerdict::Refuse(reason) => return Ok(ReplyOutcome::Refused(reason)),
            ReplyVerdict::Append(events) => {
                match backend
                    .append_reply(task_id, read.revision, &draft.id, &events)
                    .await?
                {
                    ReplyCommit::Applied => {
                        return Ok(ReplyOutcome::Recorded(receipt_from_events(draft, &events)));
                    }
                    // The guard refused to write: the task was removed, the log moved, or
                    // this reply id landed between the read and the write. Read again and
                    // let the same verdict check the task's life, owner, thread and body
                    // before the write is recognised. The commit outcome never returns a
                    // receipt by itself.
                    ReplyCommit::AlreadyApplied | ReplyCommit::Conflict => continue,
                }
            }
        }
    }
    // Nothing was written after every attempt: the append position kept moving under the
    // read, so the reply was neither dropped nor written. The id is still the caller's,
    // so retrying under it is safe.
    Ok(ReplyOutcome::Contended)
}

fn receipt_from_events(draft: &ReplyDraft, events: &[TaskHistoryEvent]) -> ReplyReceipt {
    let continuation = events.iter().find_map(|event| match event {
        TaskHistoryEvent::Steer { .. } => Some(ReplyContinuation::Steered),
        TaskHistoryEvent::ExecutionQueued { .. } => Some(ReplyContinuation::Queued),
        _ => None,
    });
    ReplyReceipt {
        reply_id: draft.id.clone(),
        thread_id: draft.thread_id.clone(),
        body: draft.body.clone(),
        continuation,
    }
}

const REPLY_READ: &str = concat!(
    "SELECT kept.*,\n",
    "    EXISTS (SELECT 1 FROM tasks t WHERE t.id = kept.id AND t.removed_at_ms IS NULL) AS kept,\n",
    "    EXISTS (SELECT 1 FROM task_threads th WHERE th.task_id = kept.id AND th.id = ?2) AS thread_exists,\n",
    "    (SELECT json_extract(e.payload, '$.data.thread_id')\n",
    "     FROM task_event_logs e\n",
    "     WHERE e.task_id = kept.id AND e.event_type = 'thread_message_posted'\n",
    "       AND json_extract(e.payload, '$.data.id') = ?3\n",
    "     ORDER BY e.sequence DESC LIMIT 1) AS recorded_reply_thread,\n",
    "    (SELECT json_extract(e.payload, '$.data.body')\n",
    "     FROM task_event_logs e\n",
    "     WHERE e.task_id = kept.id AND e.event_type = 'thread_message_posted'\n",
    "       AND json_extract(e.payload, '$.data.id') = ?3\n",
    "     ORDER BY e.sequence DESC LIMIT 1) AS recorded_reply_body,\n",
    "    (SELECT e.event_type\n",
    "     FROM task_event_logs e\n",
    "     WHERE e.task_id = kept.id\n",
    "       AND e.event_type IN ('wake', 'steer')\n",
    "       AND json_extract(e.payload, '$.data.reply_id') = ?3\n",
    "     ORDER BY e.sequence DESC LIMIT 1) AS continuation_type\n",
    "FROM (",
    include_str!("read_task.sql"),
    " WHERE tasks.id = ?1) AS kept"
);

#[derive(FromRow)]
struct ReplyRow {
    #[sqlx(flatten)]
    task: TaskRow,
    kept: bool,
    thread_exists: bool,
    recorded_reply_thread: Option<String>,
    recorded_reply_body: Option<String>,
    continuation_type: Option<String>,
}

impl ReplyBackend for TaskStore {
    async fn read_reply(
        &self,
        task_id: &str,
        thread_id: &str,
        reply_id: &str,
    ) -> Result<Option<ReplyRead>, TaskError> {
        let row = sqlx::query_as::<_, ReplyRow>(REPLY_READ)
            .bind(task_id)
            .bind(thread_id)
            .bind(reply_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(TaskError::Database)?;
        Ok(row.map(|row| {
            let revision = TaskRevision(row.task.last_event_sequence);
            let facts = ReplyFacts::from(&Task::from(row.task));
            let recorded = row.recorded_reply_thread.map(|thread_id| ReplyReceipt {
                reply_id: reply_id.to_owned(),
                thread_id,
                body: row.recorded_reply_body.unwrap_or_default(),
                continuation: match row.continuation_type.as_deref() {
                    Some("steer") => Some(ReplyContinuation::Steered),
                    Some("wake") => Some(ReplyContinuation::Queued),
                    _ => None,
                },
            });
            ReplyRead {
                facts,
                revision,
                kept: row.kept,
                thread_exists: row.thread_exists,
                recorded,
            }
        }))
    }

    async fn append_reply(
        &self,
        task_id: &str,
        expected: TaskRevision,
        reply_id: &str,
        events: &[TaskHistoryEvent],
    ) -> Result<ReplyCommit, TaskError> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(TaskError::Database)?;
        let recorded: Option<i64> = sqlx::query_scalar(
            r#"
            SELECT 1 FROM task_event_logs
            WHERE task_id = ?1
              AND event_type = 'thread_message_posted'
              AND json_extract(payload, '$.data.id') = ?2
            LIMIT 1
            "#,
        )
        .bind(task_id)
        .bind(reply_id)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(TaskError::Database)?;
        if recorded.is_some() {
            transaction.commit().await.map_err(TaskError::Database)?;
            return Ok(ReplyCommit::AlreadyApplied);
        }
        let current: Option<i64> = sqlx::query_scalar(
            r#"
            SELECT COALESCE(
                (SELECT MAX(sequence) FROM task_event_logs WHERE task_id = tasks.id), 0)
            FROM tasks
            WHERE id = ?1 AND removed_at_ms IS NULL
            "#,
        )
        .bind(task_id)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(TaskError::Database)?;
        if current != Some(expected.0) {
            transaction.rollback().await.map_err(TaskError::Database)?;
            return Ok(ReplyCommit::Conflict);
        }
        Self::write_events(&mut transaction, task_id, events).await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(ReplyCommit::Applied)
    }
}
