use super::reply::{
    ReplyDraft, ReplyFacts, ReplyOutcome, ReplyReceipt, append_reply, reply_events,
};
use super::*;
use crate::task::Cue;

use std::cmp::Ordering;

use sqlx::types::Json;

use crate::id;
use crate::task::{
    NewThread, ProjectProposal, Task, TaskError, TaskExecutionPauseReason, TaskExecutionStatus,
    TaskHistoryEvent, TaskInput, TaskInputAuthor, TaskInputSource, Thread, ThreadAuthor,
    ThreadKind, ThreadMessage, ThreadTransition,
};

impl TaskStore {
    // Only the events the wake prompt reads, in the order the log recorded them. A long
    // task's log is mostly agent and run events the prompt never mentions, and a stopped
    // task's message holds the writer while it is rendered: naming the three kinds it
    // uses keeps that hold to the facts the prompt is made of.
    pub(super) async fn inputs_in(
        transaction: &mut Transaction<'_, Sqlite>,
        task: &Task,
    ) -> Result<Vec<TaskInput>, TaskError> {
        let rows: Vec<(i64, String)> = sqlx::query_as(
            r#"
            SELECT recorded_at_ms, payload
            FROM task_event_logs
            WHERE task_id = ?1
              AND (
                event_type = 'intent_expressed'
                OR (event_type IN ('steer', 'wake')
                    AND json_type(payload, '$.data.input') IS NOT NULL
                    AND json_extract(payload, '$.data.input.source.kind') IS NOT 'pull_requests')
                OR (event_type = 'thread_message_posted'
                    AND json_extract(payload, '$.data.author') = 'operator')
              )
            ORDER BY sequence
            "#,
        )
        .bind(&task.id)
        .fetch_all(&mut **transaction)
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
        Ok(inputs_from_events(
            &task.id,
            task.facts.operator_id.as_deref(),
            task.facts.operator_label.as_deref(),
            &events,
        ))
    }

    // The operator's message and the turn it queues are one write. Apart, a process that
    // stopped between them left the message visible on a stopped task with no
    // continuation, and no watcher looks at a task that is not already moving. Whether
    // the message steers a turn or queues one, and what that turn opens with, is read
    // under the same lock that records it. This is the trusted path: the local interface
    // and the tracker binding already established the operator.
    pub async fn express_operator_input(
        &self,
        task_id: &str,
        body: String,
    ) -> Result<Task, TaskError> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(TaskError::Database)?;
        let task = Self::read_task_optional(&mut transaction, task_id)
            .await?
            .ok_or(TaskError::OperationRejected(
                "this task is no longer in play",
            ))?;
        let task = Self::write_operator_input(&mut transaction, task, body, None).await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(task)
    }

    // The same message, proven against the task under the lock that records it. The
    // task must still be kept and the operator's, checked in the transaction rather
    // than from a list a removal could overtake: a caller that holds only the store
    // cannot queue a continuation for a task that is gone or belongs to somebody else.
    // Both refusals say the same words: a peer learns nothing about whether a task it
    // does not own exists here.
    pub async fn express_operator_input_as(
        &self,
        operator: &str,
        task_id: &str,
        body: String,
        delivery_id: Option<&str>,
    ) -> Result<Task, TaskError> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(TaskError::Database)?;
        let Some(task) = Self::read_task_if_kept(&mut transaction, task_id).await? else {
            return Err(TaskError::OperationRejected(
                "this task is not active under your identity",
            ));
        };
        if task.operator_id() != Some(operator) {
            return Err(TaskError::OperationRejected(
                "this task is not active under your identity",
            ));
        }
        let task = Self::write_operator_input(&mut transaction, task, body, delivery_id).await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(task)
    }

    // One write for both doors: the message, and the steer or wake decided from the
    // task the caller read under this lock. The turn opens with the same words whether
    // the message came through the resident host or a caller holding only the store.
    async fn write_operator_input(
        transaction: &mut Transaction<'_, Sqlite>,
        task: Task,
        body: String,
        delivery_id: Option<&str>,
    ) -> Result<Task, TaskError> {
        // A caller that names its delivery asks for the message to land once: the
        // input this id already recorded is this same message, and a replay of it is
        // answered with the task rather than written again. Read in the transaction
        // that would write it, so a concurrent retry cannot pass the check and append
        // a second input and wake.
        if let Some(delivery_id) = delivery_id
            && Self::has_operator_input_delivery(transaction, &task.id, delivery_id).await?
        {
            return Ok(task);
        }
        validate_operator_input(&task)?;
        let intends = if task.facts.is_awake() {
            Vec::new()
        } else {
            Self::inputs_in(transaction, &task).await?
        };
        let events = operator_input_events(&task, body, delivery_id.map(str::to_owned), intends);
        Self::write_events(transaction, &task.id, &events).await?;
        Self::read_task(transaction, &task.id).await
    }

    // Whether this task already holds the caller's delivery as an operator input. The
    // steer and the wake both carry the input the message became, so either is the
    // write a replay must recognise.
    async fn has_operator_input_delivery(
        transaction: &mut Transaction<'_, Sqlite>,
        task_id: &str,
        delivery_id: &str,
    ) -> Result<bool, TaskError> {
        let recorded: Option<i64> = sqlx::query_scalar(
            r#"
            SELECT 1 FROM task_event_logs
            WHERE task_id = ?1
              AND event_type IN ('steer', 'wake')
              AND json_extract(payload, '$.data.input.external_id') = ?2
            LIMIT 1
            "#,
        )
        .bind(task_id)
        .bind(delivery_id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(TaskError::Database)?;
        Ok(recorded.is_some())
    }

    pub async fn unresolved_threads(&self, task_id: &str) -> Result<Vec<Thread>, TaskError> {
        Ok(self
            .threads(task_id)
            .await?
            .into_iter()
            .filter(Thread::is_unresolved)
            .collect())
    }

    // The one open thread that still waits on the operator, newest first. This reads the
    // `task_threads` projection instead of replaying the log, so a status read is not
    // broken by an unrelated event this build cannot deserialize.
    pub(super) async fn leading_thread(
        &self,
        task_id: &str,
    ) -> Result<Option<(String, ThreadKind)>, TaskError> {
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT id, kind FROM task_threads \
             WHERE task_id = ?1 AND resolved = 0 AND wants_a_person = 1 \
             ORDER BY raised_at_ms DESC LIMIT 1",
        )
        .bind(task_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(TaskError::Database)?;
        row.map(|(id, kind)| decode_thread_kind(id, kind))
            .transpose()
    }

    pub async fn threads(&self, task_id: &str) -> Result<Vec<Thread>, TaskError> {
        let mut threads: Vec<Thread> = Vec::new();
        for (at_ms, event) in self.events(task_id).await? {
            match event {
                TaskHistoryEvent::ThreadOpened { thread: opened } => {
                    match threads.iter_mut().find(|thread| thread.id == opened.id) {
                        Some(thread) => {
                            thread.kind = opened.kind;
                            thread.title = opened.title.clone();
                            thread.last_raised_at_ms = at_ms;
                            thread.proposal = opened.proposal.clone();
                            thread.resolving_message_id = None;
                            thread.messages.push(ThreadMessage {
                                id: format!("m{}", thread.messages.len() + 1),
                                author: ThreadAuthor::Agent,
                                body: opened.body,
                                at_ms,
                            });
                        }
                        None => threads.push(Thread {
                            id: opened.id,
                            task_id: task_id.to_owned(),
                            kind: opened.kind,
                            title: opened.title,
                            opened_at_ms: opened.raised_at_ms,
                            last_raised_at_ms: at_ms,
                            messages: vec![ThreadMessage {
                                id: "m1".to_owned(),
                                author: ThreadAuthor::Agent,
                                body: opened.body,
                                at_ms,
                            }],
                            resolved: false,
                            resolved_by: None,
                            resolving_message_id: None,
                            resolved_at_ms: None,
                            transitions: Vec::new(),
                            proposal: opened.proposal,
                        }),
                    }
                }
                // Talking in a thread is talking, not asking: a message joins the
                // conversation and leaves the thread as open or as closed as it was.
                // Reopening is the separate act it sounds like.
                TaskHistoryEvent::ThreadMessagePosted {
                    thread_id,
                    author,
                    body,
                    ..
                } => {
                    if let Some(thread) = threads.iter_mut().find(|thread| thread.id == thread_id) {
                        thread.messages.push(ThreadMessage {
                            id: format!("m{}", thread.messages.len() + 1),
                            author,
                            body,
                            at_ms,
                        });
                    }
                }
                // Whether a thread is resolved is the view's to say, so the screens and
                // the pause read one answer. What the history adds is how it got there.
                TaskHistoryEvent::ThreadResolved {
                    thread_id,
                    by,
                    resolving_message_id,
                } => {
                    if let Some(thread) = threads.iter_mut().find(|thread| thread.id == thread_id) {
                        thread.resolving_message_id = resolving_message_id;
                        thread.transitions.push(ThreadTransition {
                            at_ms,
                            resolved: true,
                            by,
                        });
                    }
                }
                TaskHistoryEvent::ThreadReopened { thread_id, by } => {
                    if let Some(thread) = threads.iter_mut().find(|thread| thread.id == thread_id) {
                        thread.resolving_message_id = None;
                        thread.transitions.push(ThreadTransition {
                            at_ms,
                            resolved: false,
                            by,
                        });
                    }
                }
                _ => {}
            }
        }
        let resolutions: Vec<Resolution> = sqlx::query_as(
            "SELECT id, resolved, \
             CASE WHEN resolved_by IS NULL THEN NULL ELSE json_quote(resolved_by) END AS resolved_by, \
             resolved_at_ms FROM task_threads WHERE task_id = ?1",
        )
        .bind(task_id)
        .fetch_all(&self.pool)
        .await
        .map_err(TaskError::Database)?;
        for thread in &mut threads {
            if let Some(resolution) = resolutions
                .iter()
                .find(|resolution| resolution.id == thread.id)
            {
                thread.resolved = resolution.resolved;
                thread.resolved_by = resolution.resolved_by.as_ref().map(|by| by.0);
                thread.resolved_at_ms = resolution.resolved_at_ms;
            }
        }
        // Unresolved first, oldest first: an ask is answered in the order it was
        // asked, and it does not jump when somebody replies.
        threads.sort_by(|left, right| match (left.resolved, right.resolved) {
            (false, false) => left.opened_at_ms.cmp(&right.opened_at_ms),
            (false, true) => Ordering::Less,
            (true, false) => Ordering::Greater,
            (true, true) => right
                .resolved_at_ms
                .cmp(&left.resolved_at_ms)
                .then(right.opened_at_ms.cmp(&left.opened_at_ms)),
        });
        Ok(threads)
    }

    pub async fn thread(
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

    pub async fn message_thread(
        &self,
        task_id: &str,
        thread_id: &str,
        body: &str,
    ) -> Result<Task, TaskError> {
        self.message_thread_as(task_id, thread_id, ThreadAuthor::Agent, body)
            .await
    }

    // What the operator says in a thread is a message in it, and the turn that answers
    // reads it from there. Recording it only as a task input put their words in front
    // of the agent and nowhere the operator could see them: the thread still ended
    // with the agent's question, so the task read as unanswered after being answered.
    // The message and the work it sets moving are one write, and whether the reply
    // steers a run or queues one is read under that lock. This is the trusted path: the
    // local interface and the tracker binding already established the operator.
    pub async fn reply_in_thread(
        &self,
        task_id: &str,
        thread_id: &str,
        body: &str,
    ) -> Result<Task, TaskError> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(TaskError::Database)?;
        Self::thread_belongs_to_task(&mut transaction, task_id, thread_id).await?;
        let task = Self::read_task(&mut transaction, task_id).await?;
        let task = Self::write_operator_reply(&mut transaction, task, thread_id, body).await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(task)
    }

    // The same reply, proven against the task under the guard that records it. The task
    // must still be kept and the operator's, checked against the same read the append
    // position comes from, and the whole batch — the message and the one continuation —
    // moves or does not. The trusted tracker path above skips the proof because the
    // binding it arrived through established it.
    pub async fn reply_in_thread_as(
        &self,
        operator: &str,
        task_id: &str,
        thread_id: &str,
        body: &str,
    ) -> Result<ReplyReceipt, TaskError> {
        // A caller that can retry a lost acknowledgment supplies its own id through
        // `reply_in_thread_as_idempotently`; this convenience path has no id to reuse
        // and mints one, which cannot duplicate a reply it never saw fail.
        let reply_id = uuid::Uuid::new_v4().to_string();
        self.reply_in_thread_as_idempotently(operator, task_id, thread_id, body, &reply_id)
            .await
    }

    // The authorized reply with a durable identity the caller owns, so a commit whose
    // acknowledgment was lost can be retried under the same id and land once.
    pub async fn reply_in_thread_as_idempotently(
        &self,
        operator: &str,
        task_id: &str,
        thread_id: &str,
        body: &str,
        reply_id: &str,
    ) -> Result<ReplyReceipt, TaskError> {
        let draft = ReplyDraft {
            id: reply_id.to_owned(),
            thread_id: thread_id.to_owned(),
            body: body.to_owned(),
        };
        match append_reply(self, operator, task_id, &draft).await? {
            ReplyOutcome::Recorded(receipt) => Ok(receipt),
            ReplyOutcome::Refused(reason) => Err(TaskError::OperationRejected(reason)),
            // Nothing was written and the id is still the caller's, so a retry under the
            // same id is safe.
            ReplyOutcome::Contended => Err(TaskError::OperationRejected(
                "the task changed while the reply was being recorded; retry with the same reply id",
            )),
            ReplyOutcome::Missing => Err(TaskError::OperationRejected(
                "this task is no longer active",
            )),
        }
    }

    // The thread a reply names must be on the same task, checked under the write lock
    // so the reply cannot land on a task the thread does not belong to.
    async fn thread_belongs_to_task(
        transaction: &mut Transaction<'_, Sqlite>,
        task_id: &str,
        thread_id: &str,
    ) -> Result<(), TaskError> {
        let known: Option<i64> =
            sqlx::query_scalar("SELECT 1 FROM task_threads WHERE task_id = ?1 AND id = ?2")
                .bind(task_id)
                .bind(thread_id)
                .fetch_optional(&mut **transaction)
                .await
                .map_err(TaskError::Database)?;
        if known.is_none() {
            return Err(TaskError::OperationRejected("no such thread on this task"));
        }
        Ok(())
    }

    // One write for both doors: the message, and the steer or wake decided from the
    // task the caller read under this lock. The turn opens with the same words whether
    // the reply came through the resident host or a caller holding only the store.
    async fn write_operator_reply(
        transaction: &mut Transaction<'_, Sqlite>,
        task: Task,
        thread_id: &str,
        body: &str,
    ) -> Result<Task, TaskError> {
        let draft = ReplyDraft {
            id: uuid::Uuid::new_v4().to_string(),
            thread_id: thread_id.to_owned(),
            body: body.to_owned(),
        };
        let events = reply_events(&ReplyFacts::from(&task), &draft);
        Self::write_events(transaction, &task.id, &events).await?;
        Self::read_task(transaction, &task.id).await
    }

    pub(super) async fn message_thread_as(
        &self,
        task_id: &str,
        thread_id: &str,
        author: ThreadAuthor,
        body: &str,
    ) -> Result<Task, TaskError> {
        self.thread_of(task_id, thread_id).await?;
        self.append_events(
            task_id,
            &[TaskHistoryEvent::ThreadMessagePosted {
                thread_id: thread_id.to_owned(),
                author,
                body: body.to_owned(),
                id: None,
            }],
        )
        .await
    }

    pub async fn resolve_thread(
        &self,
        task_id: &str,
        thread_id: &str,
        by: ThreadAuthor,
        resolving_message_id: Option<String>,
    ) -> Result<Task, TaskError> {
        self.thread_of(task_id, thread_id).await?;
        self.append_events(
            task_id,
            &[TaskHistoryEvent::ThreadResolved {
                thread_id: thread_id.to_owned(),
                by,
                resolving_message_id,
            }],
        )
        .await
    }

    pub async fn reopen_thread(
        &self,
        task_id: &str,
        thread_id: &str,
        by: ThreadAuthor,
    ) -> Result<Task, TaskError> {
        self.thread_of(task_id, thread_id).await?;
        self.append_events(
            task_id,
            &[TaskHistoryEvent::ThreadReopened {
                thread_id: thread_id.to_owned(),
                by,
            }],
        )
        .await
    }

    pub(crate) async fn next_thread_id(&self, task_id: &str) -> Result<String, TaskError> {
        loop {
            let candidate = id::thread();
            let exists: Option<i64> = sqlx::query_scalar(
                r#"
                SELECT 1 FROM task_threads WHERE task_id = ?1 AND id = ?2
                "#,
            )
            .bind(task_id)
            .bind(&candidate)
            .fetch_optional(&self.pool)
            .await
            .map_err(TaskError::Database)?;
            if exists.is_none() {
                return Ok(candidate);
            }
        }
    }

    pub async fn open_thread(
        &self,
        task_id: &str,
        kind: ThreadKind,
        title: &str,
        body: &str,
        proposal: Option<ProjectProposal>,
    ) -> Result<(Task, String), TaskError> {
        let task = self
            .get(task_id)
            .await?
            .ok_or(TaskError::OperationRejected(
                "this task is no longer in play",
            ))?;
        if task.facts.accepted {
            return Err(TaskError::OperationRejected(
                "this task has already been accepted",
            ));
        }
        // One ask is one wait, and two open asks are two threads to read where the
        // operator wanted an answer to the first. An answered thread is not a wait:
        // closing it is the agent's to do before the next question, and this is what
        // makes doing it first the only way to ask again.
        if !self.unresolved_threads(task_id).await?.is_empty() {
            return Err(TaskError::OperationRejected(
                "this task is already asking something: if their answer has ended that
                 question, resolve it first and then open this one; if it has not, reply
                 in that thread with what changed",
            ));
        }
        let thread = NewThread {
            id: self.next_thread_id(task_id).await?,
            kind,
            title: title.to_owned(),
            body: body.to_owned(),
            raised_at_ms: now_ms(),
            proposal,
        };
        let id = thread.id.clone();
        let event = TaskHistoryEvent::ThreadOpened { thread };
        let task = self.append_events(task_id, &[event]).await?;
        Ok((task, id))
    }

    pub(super) async fn thread_of(
        &self,
        task_id: &str,
        thread_id: &str,
    ) -> Result<Thread, TaskError> {
        self.thread(task_id, thread_id)
            .await?
            .ok_or(TaskError::OperationRejected("no such thread on this task"))
    }

    pub async fn accept_review(&self, task_id: &str, thread_id: &str) -> Result<Task, TaskError> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(TaskError::Database)?;
        let (task_id, kind): (String, Json<ThreadKind>) = sqlx::query_as(
            r#"
            SELECT task_id, json_quote(kind)
            FROM task_threads
            WHERE task_id = ?1 AND id = ?2 AND resolved = 0
              AND EXISTS (SELECT 1 FROM tasks WHERE tasks.id = task_threads.task_id AND removed_at_ms IS NULL)
              AND NOT EXISTS (SELECT 1 FROM task_event_logs WHERE task_id = task_threads.task_id AND event_type IN ('review_accepted', 'task_completed'))
        "#,
        )
        .bind(task_id)
        .bind(thread_id)
        .fetch_one(&mut *transaction)
        .await
        .map_err(TaskError::Database)?;
        if kind.0 != ThreadKind::ReadyForReview {
            return Err(TaskError::OperationRejected(
                "only a review request can be accepted",
            ));
        }
        let task = Self::read_task(&mut transaction, &task_id).await?;
        if task.facts.execution_status != TaskExecutionStatus::Paused {
            return Err(TaskError::OperationRejected(
                "wait until the task is stopped before accepting it",
            ));
        }
        Self::write_events(
            &mut transaction,
            &task_id,
            &[TaskHistoryEvent::ReviewAccepted {
                thread_id: thread_id.to_owned(),
            }],
        )
        .await?;
        let task = Self::read_task(&mut transaction, &task_id).await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(task)
    }
}

// The two answers that stop a plain message before it is written: an accepted task and
// one being handed to another machine. Both stores reach this one decision, so neither
// can record where the other would refuse.
pub(super) fn validate_operator_input(task: &Task) -> Result<(), TaskError> {
    if task.facts.accepted {
        return Err(TaskError::OperationRejected(
            "this task has already been accepted",
        ));
    }
    if task.facts.execution_pause_reason == Some(TaskExecutionPauseReason::Transfer) {
        return Err(TaskError::OperationRejected(
            "the task is awaiting transfer confirmation",
        ));
    }
    Ok(())
}

// The message and the steer or wake it becomes, from the task the caller read for the
// write that records it. The prompt is rendered from the inputs the caller read plus the
// new message, so a stopped task opens with the same words on both stores. `external_id`
// is the caller's durable delivery, kept on the input so a retry can recognise the write
// it already made.
pub(super) fn operator_input_events(
    task: &Task,
    body: String,
    external_id: Option<String>,
    mut inputs: Vec<TaskInput>,
) -> Vec<TaskHistoryEvent> {
    let input = TaskInput {
        id: uuid::Uuid::new_v4().to_string(),
        at_ms: now_ms(),
        author: TaskInputAuthor::Operator {
            id: task.facts.operator_id.clone().unwrap_or_default(),
            label: task.facts.operator_label.clone().unwrap_or_default(),
        },
        source: TaskInputSource::Interface,
        body,
        external_id,
    };
    TaskHistoryEvent::steer_or_wake(task.facts.is_awake(), Cue::Input { input }, |cue| {
        inputs.extend(cue.input().cloned());
        instruction_wake(&inputs)
    })
}

// The operator's own words, in the order the log recorded them: the founding intent,
// then every message they expressed, then what they said in a thread.
//
// A caller holding only the log passes the task's id and operator rather than a whole
// task, so the external backend can build the same wake prompt without the display
// projection.
pub(super) fn inputs_from_events(
    task_id: &str,
    operator_id: Option<&str>,
    operator_label: Option<&str>,
    events: &[(i64, TaskHistoryEvent)],
) -> Vec<TaskInput> {
    let mut inputs = Vec::new();
    for (at_ms, event) in events {
        match event {
            TaskHistoryEvent::IntentExpressed {
                intent,
                operator_id,
                operator_label,
                ..
            } if inputs.is_empty() => {
                inputs.push(TaskInput {
                    id: format!("founding:{task_id}"),
                    at_ms: *at_ms,
                    author: TaskInputAuthor::Operator {
                        id: operator_id.clone(),
                        label: operator_label.clone(),
                    },
                    source: TaskInputSource::TaskCreated,
                    body: intent.clone(),
                    external_id: None,
                });
            }
            TaskHistoryEvent::Steer { cue } | TaskHistoryEvent::Wake { cue } => {
                inputs.extend(cue.input().cloned())
            }
            TaskHistoryEvent::ThreadMessagePosted {
                thread_id,
                author: ThreadAuthor::Operator,
                body,
                ..
            } => {
                inputs.push(TaskInput {
                    id: format!("thread:{task_id}:{thread_id}:{at_ms}"),
                    at_ms: *at_ms,
                    author: TaskInputAuthor::Operator {
                        id: operator_id.unwrap_or_default().to_owned(),
                        label: operator_label.unwrap_or_default().to_owned(),
                    },
                    source: TaskInputSource::Interface,
                    body: body.clone(),
                    external_id: None,
                });
            }
            _ => {}
        }
    }
    inputs
}

// What a plain operator message opens the turn it queues with, in one place: a
// message arriving after a pause and a pause that finds one unread must wake the
// next run with the same words.
pub(super) fn instruction_wake(inputs: &[TaskInput]) -> String {
    format!(
        "The operator sent a new message. Read it and the task, answer through a thread              if needed, and continue autonomously.\n\nExpressed intent so far:\n{}",
        render_inputs(inputs)
    )
}

fn render_inputs(inputs: &[TaskInput]) -> String {
    let mut text = String::new();
    for input in inputs {
        let source = match &input.source {
            TaskInputSource::TaskCreated => "task created".to_owned(),
            TaskInputSource::Interface => "operator".to_owned(),
            TaskInputSource::Notice => "altitude".to_owned(),
            TaskInputSource::Reaction => "operator reaction".to_owned(),
            TaskInputSource::PullRequests { .. } => "pull requests".to_owned(),
            TaskInputSource::TrackerComment { provider, .. } => {
                format!("{} comment", provider.label())
            }
        };
        text.push_str(&format!(
            "- [{} · {source}] {}\n",
            chrono::DateTime::from_timestamp_millis(input.at_ms)
                .map(|at| at
                    .with_timezone(&chrono::Local)
                    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
                .unwrap_or_default(),
            input.body.trim()
        ));
    }
    text
}

#[derive(sqlx::FromRow)]
struct Resolution {
    id: String,
    resolved: bool,
    resolved_by: Option<Json<ThreadAuthor>>,
    resolved_at_ms: Option<i64>,
}

// A thread id and kind as either store's projection returns them: the kind is the same
// snake_case name the serde representation uses.
pub(super) fn decode_thread_kind(
    id: String,
    kind: String,
) -> Result<(String, ThreadKind), TaskError> {
    let kind =
        serde_json::from_value(serde_json::Value::String(kind)).map_err(TaskError::HistoryData)?;
    Ok((id, kind))
}
