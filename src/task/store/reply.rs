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

// What a reply is: the durable identity of the message, the thread it lands in, and the
// operator's words.
#[derive(Clone, Debug)]
pub(super) struct ReplyDraft {
    pub id: String,
    pub thread_id: String,
    pub body: String,
}

// The facts a reply decides on. The rule touches only these, so a backend projecting a
// subset of a task fills them from its own read rather than building a whole Task.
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

// The continuation a reply produced: the work it set moving. One reply produces none or
// exactly one of these, never two.
//
// The continuation is read back rather than remembered: a fresh caller reading the log
// after the writer exited recovers it. Because that caller is the Postgres proof and the
// read-back API, the shape is allowed to sit unused on the SQLite path.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub enum ReplyContinuation {
    // The reply put a stopped task back in line, and this is what its next turn opens
    // with.
    Queued { opening: String },
    // The task was already awake, so the reply steered the turn it is in.
    Steered,
}

// The durable result of a reply: the identity of the message that landed and the one
// continuation it set moving. A caller needs this and not the whole display task, so the
// authorized reply returns it rather than re-projecting a task. It is also what the log
// already holds for a reply id, which is what makes a replay harmless.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct ReplyReceipt {
    pub reply_id: String,
    pub thread_id: String,
    pub body: String,
    pub continuation: Option<ReplyContinuation>,
}

// One coherent read for a reply: the facts the decision touches, the append position
// they stood at, whether the named thread is on this task, and the reply this id already
// names. They come from one statement, so an authorization fact and the revision it
// belongs to cannot disagree because a write landed between two reads.
pub(super) struct ReplyRead {
    pub facts: ReplyFacts,
    pub revision: TaskRevision,
    pub kept: bool,
    pub thread_exists: bool,
    pub recorded: Option<ReplyReceipt>,
}

// What one read of a task says a reply should do.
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

// The common rule, asked by every backend from the read it just made and touching no I/O
// of its own. The thread is checked first, then the task's life and who it belongs to,
// so a caller that holds only the store learns nothing it is not entitled to. The id is
// the retry identity: a replay that names the same thread is recognised, and one that
// names a different thread is a key reused rather than this reply.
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
        Some(recorded) if recorded.thread_id == draft.thread_id => {
            return ReplyVerdict::AlreadyApplied;
        }
        Some(_) => return ReplyVerdict::Refuse("this reply already names another thread"),
        None => {}
    }
    ReplyVerdict::Append(reply_events(&read.facts, draft))
}

// The message and the one continuation a reply writes. It is the one decision the
// trusted path and the authorized path share, so neither can reach the agent where the
// other would not: an accepted task and one being handed to another machine still show
// the reply in their thread, but neither is this machine's to wake.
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

// What a guarded append did. `Applied` and `AlreadyApplied` both mean the reply is in
// the log; only the path to it differs. `Conflict` means the append position moved under
// the read, so the caller re-reads and decides again.
pub(super) enum ReplyCommit {
    Applied,
    AlreadyApplied,
    Conflict,
}

// The two operations a reply needs from a store. Everything else — the bounded retry,
// the verdict, the authorization rule, the batch of events — is above this line, so a
// backend owns its projection and its atomic write and nothing of the policy.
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

// What a bounded reply ended as. `Recorded` carries the message that landed and the
// continuation it set moving, read from the log, so the caller does not re-project a
// whole task to learn what its reply did.
pub(super) enum ReplyOutcome {
    Recorded(ReplyReceipt),
    Refused(&'static str),
    Missing,
}

// A guarded append re-reads when the append position moved under it, so a reply that
// races ordinary work is retried a bounded number of times. The bound is what stops a
// task that is being written to continuously from holding the caller.
const REPLY_ATTEMPTS: usize = 4;

// The bounded reply, written once over any backend: decide from one read of the task,
// then append the message and its continuation only if the task has not changed under
// it. A lost acknowledgment is retried with the same id and the verdict recognises the
// write it already made, so it never becomes a second message. A caller that loses the
// race re-reads and the same rule re-decides, so a concurrent state update cannot drop
// the reply or queue it twice.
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
                // The id and the thread agree in one read, so the receipt is the reply
                // this caller already made.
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
                    // The id landed between the read and the write, so the batch was not
                    // written a second time. Read it back to return its durable result.
                    ReplyCommit::AlreadyApplied => {
                        return match backend
                            .read_reply(task_id, &draft.thread_id, &draft.id)
                            .await?
                        {
                            Some(read) => match read.recorded {
                                Some(recorded) => Ok(ReplyOutcome::Recorded(recorded)),
                                None => Ok(ReplyOutcome::Refused(
                                    "the reply was recorded but is not readable",
                                )),
                            },
                            None => Ok(ReplyOutcome::Missing),
                        };
                    }
                    // The guard refused: the task was removed, the log moved, or this
                    // reply id landed between the read and the write. Read again and let
                    // the verdict say which.
                    ReplyCommit::Conflict => continue,
                }
            }
        }
    }
    Ok(ReplyOutcome::Refused(
        "the task changed while the reply was being recorded",
    ))
}

// The durable result of the batch a caller just wrote: the message it names and the
// continuation in it. The events are the same ones the verdict decided, so this reads
// the decision rather than the log to say what landed.
fn receipt_from_events(draft: &ReplyDraft, events: &[TaskHistoryEvent]) -> ReplyReceipt {
    let continuation = events.iter().find_map(|event| match event {
        TaskHistoryEvent::Steer { .. } => Some(ReplyContinuation::Steered),
        TaskHistoryEvent::ExecutionQueued { opening, .. } => Some(ReplyContinuation::Queued {
            opening: opening.clone().unwrap_or_default(),
        }),
        _ => None,
    });
    ReplyReceipt {
        reply_id: draft.id.clone(),
        thread_id: draft.thread_id.clone(),
        body: draft.body.clone(),
        continuation,
    }
}

// The projection plus the four facts a reply adds to it — whether the task is kept,
// whether the thread is on it, and the reply id's presence and continuation — selected
// in one statement so they share a snapshot. `?1` is the task id, `?2` the thread id and
// `?3` the reply id.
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
    "     ORDER BY e.sequence DESC LIMIT 1) AS continuation_type,\n",
    "    (SELECT (SELECT q.payload ->> '$.data.opening'\n",
    "             FROM task_event_logs q\n",
    "             WHERE q.task_id = w.task_id AND q.event_type = 'execution_queued'\n",
    "               AND q.sequence > w.sequence\n",
    "             ORDER BY q.sequence LIMIT 1)\n",
    "     FROM task_event_logs w\n",
    "     WHERE w.task_id = kept.id AND w.event_type = 'wake'\n",
    "       AND json_extract(w.payload, '$.data.reply_id') = ?3\n",
    "     ORDER BY w.sequence DESC LIMIT 1) AS continuation_opening\n",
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
    continuation_opening: Option<String>,
}

impl ReplyBackend for TaskStore {
    // The read a reply is decided from: the facts the decision touches, the append
    // position, whether the thread is on the task, and the reply this id already names,
    // all from one statement. A removed task is present with `kept` false, so the
    // verdict can refuse it with its own words rather than a missing row.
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
                    Some("wake") => Some(ReplyContinuation::Queued {
                        opening: row.continuation_opening.unwrap_or_default(),
                    }),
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

    // The one write only a backend can make: append the message and its continuation
    // iff the task is still kept, the log is still at the position the read stood at,
    // and this reply id was never written. `BEGIN IMMEDIATE` serializes writers, so the
    // guard and the whole batch move together and a concurrent commit cannot land
    // between them. An id already in the log is recognised as the write that landed
    // rather than written again.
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
