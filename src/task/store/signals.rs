use super::*;

use std::cmp::Ordering;

use sqlx::types::Json;

use crate::id;
use crate::task::{
    AskTransition, ProjectProposal, Task, TaskAsk, TaskAskAuthor, TaskAskKind, TaskAskMessage,
    TaskAskQuestion, TaskError, TaskExecutionPauseReason, TaskExecutionStatus, TaskHistoryEvent,
    TaskInput, TaskInputAuthor, TaskInputSource, TaskPlanStep,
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
                event_type IN ('intent_expressed', 'task_input_expressed')
                OR (event_type = 'operator_signal_message'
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
        Ok(inputs_from_events(task, &events))
    }

    // The operator's message and the turn it queues are one write. Apart, a process that
    // stopped between them left the message visible on a stopped task with no
    // continuation, and no watcher looks at a task that is not already moving. Whether
    // the message steers a turn or queues one, and what that turn opens with, is read
    // under the same lock that records it.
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
        let input = TaskInput {
            id: uuid::Uuid::new_v4().to_string(),
            at_ms: now_ms(),
            author: TaskInputAuthor::Operator {
                id: task.facts.operator_id.clone().unwrap_or_default(),
                label: task.facts.operator_label.clone().unwrap_or_default(),
            },
            source: TaskInputSource::Altitude,
            body,
            external_id: None,
        };
        let awake = matches!(
            task.facts.execution_status,
            TaskExecutionStatus::Running | TaskExecutionStatus::Pending
        );
        let taken = if awake {
            TaskHistoryEvent::Steer
        } else {
            TaskHistoryEvent::Wake
        };
        let mut events = vec![
            TaskHistoryEvent::TaskInputExpressed {
                input: input.clone(),
            },
            taken,
        ];
        // A held review ends only where a turn is already guaranteed: a queued task has
        // its wake, and a stopped task's hold is cleared with the queue that wakes it, in
        // one write. A running task's ending reads the hold and pauses into it, so
        // clearing it here would race that pause and leave a task stopped for a review
        // that is no longer held, with no turn queued.
        if !awake {
            let mut intends = Self::inputs_in(&mut transaction, &task).await?;
            intends.push(input);
            events.extend(TaskHistoryEvent::held_review_cleared(
                &task,
                "the operator asked this task to continue while its review was held",
            ));
            events.push(TaskHistoryEvent::ExecutionQueued {
                execution_status: TaskExecutionStatus::Pending,
                wake: Some(instruction_wake(&intends)),
            });
        } else if task.facts.execution_status == TaskExecutionStatus::Pending {
            events.extend(TaskHistoryEvent::held_review_cleared(
                &task,
                "the operator asked this task to continue while its review was held",
            ));
        }
        Self::write_events(&mut transaction, task_id, &events).await?;
        let task = Self::read_task(&mut transaction, task_id).await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(task)
    }

    pub async fn unresolved_signal_threads(
        &self,
        task_id: &str,
    ) -> Result<Vec<TaskAsk>, TaskError> {
        Ok(self
            .signal_threads(task_id)
            .await?
            .into_iter()
            .filter(TaskAsk::is_unresolved)
            .collect())
    }

    pub async fn signal_threads(&self, task_id: &str) -> Result<Vec<TaskAsk>, TaskError> {
        let mut threads: Vec<TaskAsk> = Vec::new();
        for (at_ms, event) in self.events(task_id).await? {
            match event {
                TaskHistoryEvent::OperatorSignalRaised { signal } => {
                    match threads.iter_mut().find(|thread| thread.id == signal.id) {
                        Some(thread) => {
                            thread.kind = signal.kind;
                            thread.title = signal.title.clone();
                            thread.last_raised_at_ms = at_ms;
                            thread.proposal = signal.proposal.clone();
                            thread.resolved = false;
                            thread.resolved_by = None;
                            thread.resolved_at_ms = None;
                            thread.messages.push(TaskAskMessage {
                                id: format!("m{}", thread.messages.len() + 1),
                                author: TaskAskAuthor::Agent,
                                body: signal.body,
                                at_ms,
                            });
                        }
                        None => threads.push(TaskAsk {
                            id: signal.id,
                            task_id: signal.task_id,
                            kind: signal.kind,
                            title: signal.title,
                            opened_at_ms: signal.raised_at_ms,
                            last_raised_at_ms: at_ms,
                            messages: vec![TaskAskMessage {
                                id: "m1".to_owned(),
                                author: TaskAskAuthor::Agent,
                                body: signal.body,
                                at_ms,
                            }],
                            resolved: false,
                            resolved_by: None,
                            resolving_message_id: None,
                            resolved_at_ms: None,
                            transitions: Vec::new(),
                            proposal: signal.proposal,
                        }),
                    }
                }
                // Talking in a thread is talking, not asking: a message joins the
                // conversation and leaves the thread as open or as closed as it was.
                // Reopening is the separate act it sounds like.
                TaskHistoryEvent::OperatorSignalMessage {
                    signal_id,
                    author,
                    body,
                } => {
                    if let Some(thread) = threads.iter_mut().find(|thread| thread.id == signal_id) {
                        thread.messages.push(TaskAskMessage {
                            id: format!("m{}", thread.messages.len() + 1),
                            author,
                            body,
                            at_ms,
                        });
                    }
                }
                TaskHistoryEvent::OperatorSignalResolved {
                    signal_id,
                    resolved,
                    by,
                    resolving_message_id,
                } => {
                    if let Some(thread) = threads.iter_mut().find(|thread| thread.id == signal_id) {
                        thread.resolved = resolved;
                        thread.resolved_by = resolved.then_some(by);
                        thread.resolving_message_id =
                            resolved.then_some(resolving_message_id).flatten();
                        thread.resolved_at_ms = resolved.then_some(at_ms);
                        thread.transitions.push(AskTransition {
                            at_ms,
                            resolved,
                            by,
                        });
                    }
                }
                TaskHistoryEvent::OperatorSignalConfirmed { signal_id } => {
                    if let Some(thread) = threads.iter_mut().find(|thread| thread.id == signal_id) {
                        thread.resolved = true;
                        thread.resolved_by = Some(TaskAskAuthor::Operator);
                        thread.resolved_at_ms = Some(at_ms);
                    }
                }
                _ => {}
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

    pub async fn signal_thread(
        &self,
        task_id: &str,
        signal_id: &str,
    ) -> Result<Option<TaskAsk>, TaskError> {
        Ok(self
            .signal_threads(task_id)
            .await?
            .into_iter()
            .find(|thread| thread.id == signal_id))
    }

    pub async fn message_signal(
        &self,
        task_id: &str,
        signal_id: &str,
        body: &str,
    ) -> Result<Task, TaskError> {
        self.message_signal_as(task_id, signal_id, TaskAskAuthor::Agent, body)
            .await
    }

    pub async fn record_plan(
        &self,
        task_id: &str,
        steps: Vec<TaskPlanStep>,
    ) -> Result<Task, TaskError> {
        self.append_events(task_id, &[TaskHistoryEvent::PlanUpdated { steps }])
            .await
    }

    // What the operator says in a thread is a message in it, and the turn that answers
    // reads it from there. Recording it only as a task input put their words in front
    // of the agent and nowhere the operator could see them: the thread still ended
    // with the agent's question, so the task read as unanswered after being answered.
    // The message and the work it sets moving are one write: apart, a process that
    // stopped between them left the task visible as answered while still paused, with
    // nothing to wake it. Whether the reply steers a run that is going or queues the
    // turn that is not is decided from the state read under the same lock that records
    // it.
    pub async fn reply_operator_signal(
        &self,
        task_id: &str,
        signal_id: &str,
        body: &str,
        wake_news: String,
    ) -> Result<Task, TaskError> {
        self.thread_of(task_id, signal_id).await?;
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(TaskError::Database)?;
        let task = Self::read_task(&mut transaction, task_id).await?;
        let mut events = vec![TaskHistoryEvent::OperatorSignalMessage {
            signal_id: signal_id.to_owned(),
            author: TaskAskAuthor::Operator,
            body: body.to_owned(),
        }];
        // An accepted task and one being handed to another machine still show the
        // reply in their thread, but neither is this machine's to wake.
        let may_wake = !task.facts.accepted
            && task.facts.execution_pause_reason != Some(TaskExecutionPauseReason::Transfer);
        if may_wake {
            if matches!(
                task.facts.execution_status,
                TaskExecutionStatus::Running | TaskExecutionStatus::Pending
            ) {
                events.push(TaskHistoryEvent::Steer);
            } else {
                events.push(TaskHistoryEvent::Wake);
                events.push(TaskHistoryEvent::ExecutionQueued {
                    execution_status: TaskExecutionStatus::Pending,
                    wake: Some(wake_news),
                });
            }
            // The hold is cleared only where a turn is already guaranteed. A running
            // task keeps it: its ending read the hold and will pause into it, and the
            // review watcher is what clears a stopped, held task.
            if !matches!(task.facts.execution_status, TaskExecutionStatus::Running) {
                events.extend(TaskHistoryEvent::held_review_cleared(
                    &task,
                    "the operator replied while this task's review was held",
                ));
            }
        }
        Self::write_events(&mut transaction, task_id, &events).await?;
        let task = Self::read_task(&mut transaction, task_id).await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(task)
    }

    pub(super) async fn message_signal_as(
        &self,
        task_id: &str,
        signal_id: &str,
        author: TaskAskAuthor,
        body: &str,
    ) -> Result<Task, TaskError> {
        self.thread_of(task_id, signal_id).await?;
        self.append_events(
            task_id,
            &[TaskHistoryEvent::OperatorSignalMessage {
                signal_id: signal_id.to_owned(),
                author,
                body: body.to_owned(),
            }],
        )
        .await
    }

    pub async fn resolve_signal(
        &self,
        task_id: &str,
        signal_id: &str,
        resolved: bool,
        by: TaskAskAuthor,
        resolving_message_id: Option<String>,
    ) -> Result<Task, TaskError> {
        self.thread_of(task_id, signal_id).await?;
        self.append_events(
            task_id,
            &[TaskHistoryEvent::OperatorSignalResolved {
                signal_id: signal_id.to_owned(),
                resolved,
                by,
                resolving_message_id,
            }],
        )
        .await
    }

    pub(crate) async fn next_signal_id(&self, task_id: &str) -> Result<String, TaskError> {
        loop {
            let candidate = id::signal();
            let exists: Option<i64> = sqlx::query_scalar(
                r#"
                SELECT 1 FROM task_operator_signals WHERE task_id = ?1 AND id = ?2
                UNION ALL
                SELECT 1 FROM task_deferred_reviews
                WHERE task_id = ?1 AND json_extract(payload, '$.data.signal.id') = ?2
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

    pub async fn open_signal(
        &self,
        task_id: &str,
        kind: TaskAskKind,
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
        if !self.unresolved_signal_threads(task_id).await?.is_empty() {
            return Err(TaskError::OperationRejected(
                "this task is already asking something: if their answer has ended that
                 question, resolve it first and then open this one; if it has not, reply
                 in that thread with what changed",
            ));
        }
        // A review this machine is holding for its pull requests is a wait of its own:
        // it becomes a thread once they settle, so a second one now would be the same
        // question asked twice with nothing to review in between.
        if task.facts.deferred_review.is_some() {
            return Err(TaskError::OperationRejected(
                "this task's review is already asked for and held until its pull requests \
                 settle; it becomes a thread by itself then, and nothing about it waits on \
                 the operator",
            ));
        }
        let signal = TaskAskQuestion {
            id: self.next_signal_id(task_id).await?,
            task_id: task_id.to_owned(),
            kind,
            title: title.to_owned(),
            body: body.to_owned(),
            raised_at_ms: now_ms(),
            proposal,
        };
        let id = signal.id.clone();
        // A review with pull requests to wait for is held rather than raised: the
        // host watches them and delivers it when they can answer, so the operator
        // is asked to look at work that is actually reviewable. One with nothing to
        // watch goes out at once, and a pull request this task has seen merged or
        // closed is nothing to watch.
        let event = if kind == TaskAskKind::ReadyForReview && task.has_open_contributions() {
            TaskHistoryEvent::ReviewDeferred { signal }
        } else {
            TaskHistoryEvent::OperatorSignalRaised { signal }
        };
        let task = self.append_events(task_id, &[event]).await?;
        Ok((task, id))
    }

    pub(super) async fn thread_of(
        &self,
        task_id: &str,
        signal_id: &str,
    ) -> Result<TaskAsk, TaskError> {
        self.signal_thread(task_id, signal_id)
            .await?
            .ok_or(TaskError::OperationRejected(
                "no such signal thread on this task",
            ))
    }

    pub async fn confirm_operator_signal(
        &self,
        task_id: &str,
        signal_id: &str,
    ) -> Result<Task, TaskError> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(TaskError::Database)?;
        let (task_id, kind): (String, Json<TaskAskKind>) = sqlx::query_as(
            r#"
            SELECT task_id, json_quote(kind)
            FROM task_operator_signals
            WHERE task_id = ?1 AND id = ?2 AND resolved = 0
              AND EXISTS (SELECT 1 FROM tasks WHERE tasks.id = task_operator_signals.task_id AND removed_at_ms IS NULL)
              AND NOT EXISTS (SELECT 1 FROM task_event_logs WHERE task_id = task_operator_signals.task_id AND event_type IN ('operator_signal_confirmed', 'task_completed'))
        "#,
        )
        .bind(task_id)
        .bind(signal_id)
        .fetch_one(&mut *transaction)
        .await
        .map_err(TaskError::Database)?;
        if kind.0 != TaskAskKind::ReadyForReview {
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
            &[TaskHistoryEvent::OperatorSignalConfirmed {
                signal_id: signal_id.to_owned(),
            }],
        )
        .await?;
        let task = Self::read_task(&mut transaction, &task_id).await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok(task)
    }
}

// The operator's own words, in the order the log recorded them: the founding intent,
// then every message they expressed, then what they said in a thread.
fn inputs_from_events(task: &Task, events: &[(i64, TaskHistoryEvent)]) -> Vec<TaskInput> {
    let task_id = task.id.as_str();
    let mut inputs = Vec::new();
    for (at_ms, event) in events {
        match event {
            TaskHistoryEvent::IntentExpressed {
                intent,
                identity_id,
                identity_label,
                ..
            } if inputs.is_empty() => {
                inputs.push(TaskInput {
                    id: format!("founding:{task_id}"),
                    at_ms: *at_ms,
                    author: TaskInputAuthor::Operator {
                        id: identity_id.clone(),
                        label: identity_label.clone(),
                    },
                    source: TaskInputSource::TaskCreated,
                    body: intent.clone(),
                    external_id: None,
                });
            }
            TaskHistoryEvent::TaskInputExpressed { input } => inputs.push(input.clone()),
            TaskHistoryEvent::OperatorSignalMessage {
                signal_id,
                author: TaskAskAuthor::Operator,
                body,
            } => {
                inputs.push(TaskInput {
                    id: format!("signal:{task_id}:{signal_id}:{at_ms}"),
                    at_ms: *at_ms,
                    author: TaskInputAuthor::Operator {
                        id: task.facts.operator_id.clone().unwrap_or_default(),
                        label: task.facts.operator_label.clone().unwrap_or_default(),
                    },
                    source: TaskInputSource::Altitude,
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
        "The operator sent a new message. Read it and the task, answer through a signal              if needed, and continue autonomously.\n\nExpressed intent so far:\n{}",
        render_inputs(inputs)
    )
}

fn render_inputs(inputs: &[TaskInput]) -> String {
    let mut text = String::new();
    for input in inputs {
        let source = match &input.source {
            TaskInputSource::TaskCreated => "task created".to_owned(),
            TaskInputSource::Altitude | TaskInputSource::Notice => "altitude".to_owned(),
            TaskInputSource::Reaction => "operator reaction".to_owned(),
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
