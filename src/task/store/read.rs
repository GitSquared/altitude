// What a task is, read from its append log. Every task fact is derived from the log,
// so the read is a fold over the events rather than a second projection written in
// each store's SQL dialect. The resident store's display projection stays where it is,
// as the operational default and the reference this replay is checked against; an
// external store has no SQL in that dialect at all, so it folds the same events into
// the same reduced facts. Only the facts a runnable task needs are here: the display
// projection (threads, pull requests, tracker, usage) is deliberately not, because the
// one-shot kickoff, recovery and pause do not read it.

use std::{cmp::Ordering, future::Future};

use serde::{Deserialize, Serialize};

use crate::agent::{AgentKind, AgentWindow};
use crate::task::{
    Cue, PendingReply, StartClaim, TaskError, TaskExecutionMode, TaskExecutionPauseReason,
    TaskExecutionStatus, TaskHistoryEvent, TaskInput, Thread, ThreadAuthor, ThreadKind,
    ThreadMessage, ThreadTransition,
};

// The row that names a task, read apart from its events. One shape serves both
// stores, so the replay never sees a store-shaped difference.
#[derive(sqlx::FromRow)]
pub(super) struct TaskLogRow {
    pub id: String,
    pub agent_kind: Option<AgentKind>,
    pub host: String,
    pub removed_at_ms: Option<i64>,
    pub created_at_ms: i64,
}

// The facts a store keeps outside the log, on the row that names the task. `host`
// and `agent_kind` are fixed at founding; `removed_at_ms` says whether the task is
// still in play.
pub(super) struct TaskLog {
    pub id: String,
    pub agent_kind: Option<AgentKind>,
    pub host: String,
    pub removed_at_ms: Option<i64>,
    pub created_at_ms: i64,
    pub events: Vec<(i64, TaskHistoryEvent)>,
}

// The task as a run needs to read it. Every field is derived from the log, so the
// same history answers the same way on any store, and `replay` is the only place the
// derivation is written.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TaskRead {
    pub id: String,
    pub agent_kind: Option<AgentKind>,
    pub host: String,
    pub kept: bool,
    pub created_at_ms: i64,
    pub intent: String,
    pub accepted: bool,
    pub execution_status: TaskExecutionStatus,
    pub execution_pause_reason: Option<TaskExecutionPauseReason>,
    pub execution_mode: TaskExecutionMode,
    pub has_sandbox: bool,
    pub sandbox_id: Option<String>,
    // A sandbox whose host was about to be grown and whose outcome is not recorded.
    pub launching_sandbox_id: Option<String>,
    // A source sandbox this machine still owes a release, kept apart from `sandbox_id`
    // because a resume overwrites the latter with the new sandbox.
    pub releasing_sandbox_id: Option<String>,
    pub has_capsule: bool,
    pub capsule_path: Option<String>,
    pub resumes_at_ms: Option<i64>,
    pub limit_window: Option<AgentWindow>,
    pub arrived_from: Option<String>,
    pub start_claim: Option<StartClaim>,
    pub opening: Option<String>,
    pub pending_inputs: Vec<TaskInput>,
    pub pending_replies: Vec<PendingReply>,
}

impl TaskRead {
    // A borrowed task is worked at a desk or not at all, so it never enters a queue.
    pub fn is_due(&self) -> bool {
        self.execution_status == TaskExecutionStatus::Pending && self.arrived_from.is_none()
    }

    pub(crate) fn has_unsettled_work(&self) -> bool {
        self.start_claim.is_some()
            || self.has_sandbox
            || self.launching_sandbox_id.is_some()
            || self.releasing_sandbox_id.is_some()
    }

    pub(super) fn replay(log: TaskLog) -> Self {
        let mut read = Self {
            id: log.id,
            agent_kind: log.agent_kind,
            host: log.host,
            kept: log.removed_at_ms.is_none(),
            created_at_ms: log.created_at_ms,
            intent: String::new(),
            accepted: false,
            execution_status: TaskExecutionStatus::Pending,
            execution_pause_reason: None,
            execution_mode: TaskExecutionMode::Autopilot,
            has_sandbox: false,
            sandbox_id: None,
            launching_sandbox_id: None,
            releasing_sandbox_id: None,
            has_capsule: false,
            capsule_path: None,
            resumes_at_ms: None,
            limit_window: None,
            arrived_from: None,
            start_claim: None,
            opening: None,
            pending_inputs: Vec::new(),
            pending_replies: Vec::new(),
        };
        // A source sandbox is one this machine still owes a release: pushed when the
        // pause records it, dropped when the release is confirmed. The newest still
        // owed is the obligation a later start retries.
        let mut owed_releases: Vec<String> = Vec::new();
        for (recorded_at_ms, event) in log.events {
            match &event {
                TaskHistoryEvent::IntentExpressed { intent, .. } => {
                    read.intent.clone_from(intent);
                }
                TaskHistoryEvent::TaskCompleted { .. }
                | TaskHistoryEvent::ReviewAccepted { .. } => read.accepted = true,
                TaskHistoryEvent::StartClaimed { claim_id, owner } => {
                    read.start_claim = Some(StartClaim {
                        id: claim_id.clone(),
                        owner: owner.clone(),
                        at_ms: recorded_at_ms,
                    });
                }
                // A claim is spent by the run it produced or given back, so either
                // supersedes it; a later claim may still follow.
                TaskHistoryEvent::StartRelinquished { .. } => read.start_claim = None,
                TaskHistoryEvent::TurnStarted { .. } => {
                    read.start_claim = None;
                    read.opening = None;
                    read.pending_inputs.clear();
                    read.pending_replies.clear();
                }
                TaskHistoryEvent::SandboxProvisioning { sandbox_id } => {
                    read.launching_sandbox_id = Some(sandbox_id.clone());
                }
                // A provisioning whose outcome is recorded is no longer launching.
                TaskHistoryEvent::SandboxProvisioned { .. }
                | TaskHistoryEvent::SandboxRemoved { .. } => {
                    read.launching_sandbox_id = None;
                }
                TaskHistoryEvent::SandboxReleasing { sandbox_id } => {
                    owed_releases.push(sandbox_id.clone());
                }
                TaskHistoryEvent::SandboxReleased { sandbox_id } => {
                    owed_releases.retain(|owed| owed != sandbox_id);
                }
                TaskHistoryEvent::LimitHeld {
                    window,
                    clears_at_ms,
                } => {
                    read.resumes_at_ms = Some(*clears_at_ms);
                    read.limit_window = Some(window.clone());
                }
                TaskHistoryEvent::TaskArrivedFrom { address } => {
                    read.arrived_from = Some(address.clone());
                }
                TaskHistoryEvent::ExecutionQueued {
                    opening: Some(opening),
                    ..
                } => read.opening = Some(opening.clone()),
                TaskHistoryEvent::Steer {
                    cue: Cue::Input { input },
                }
                | TaskHistoryEvent::Wake {
                    cue: Cue::Input { input },
                } => read.pending_inputs.push(input.clone()),
                TaskHistoryEvent::ThreadMessagePosted {
                    thread_id,
                    author: ThreadAuthor::Operator,
                    body,
                    ..
                } => read.pending_replies.push(PendingReply {
                    thread_id: thread_id.clone(),
                    body: body.clone(),
                }),
                _ => {}
            }
            // The latest value wins, and a variant carrying the field writes it even
            // when the value is null: absence leaves the previous value, which is the
            // rule the display projection states for its own columns.
            if let Some(status) = status_of(&event) {
                read.execution_status = status;
            }
            if let Some(reason) = pause_reason_of(&event) {
                read.execution_pause_reason = reason;
            }
            if let Some(mode) = mode_of(&event) {
                read.execution_mode = mode;
            }
            if let Some(sandbox_id) = sandbox_of(&event) {
                read.sandbox_id = Some(sandbox_id);
            }
            if let Some(has_sandbox) = has_sandbox_of(&event) {
                read.has_sandbox = has_sandbox;
            }
            if let Some(capsule_path) = capsule_path_of(&event) {
                read.capsule_path = capsule_path;
            }
            if let Some(has_capsule) = has_capsule_of(&event) {
                read.has_capsule = has_capsule;
            }
        }
        read.releasing_sandbox_id = owed_releases.last().cloned();
        // A finished task is Completed however the last run left it.
        if read.accepted {
            read.execution_status = TaskExecutionStatus::Completed;
        }
        read
    }
}

// What a store must answer for a task to be read from its log: the row that names it
// and the events that describe it, in append order. Both come from one place so the
// replay is the only projection.
pub(super) trait TaskReadBackend {
    fn read_task_log(
        &self,
        task_id: &str,
    ) -> impl Future<Output = Result<Option<TaskLog>, TaskError>> + Send;

    fn read_task_logs(&self) -> impl Future<Output = Result<Vec<TaskLog>, TaskError>> + Send;
}

pub(super) async fn read_task<B: TaskReadBackend + Sync>(
    backend: &B,
    task_id: &str,
) -> Result<Option<TaskRead>, TaskError> {
    Ok(backend.read_task_log(task_id).await?.map(TaskRead::replay))
}

// Every task in the store, in the order the display list uses: newest event first,
// which the backend's own query decides.
pub(super) async fn read_tasks<B: TaskReadBackend + Sync>(
    backend: &B,
) -> Result<Vec<TaskRead>, TaskError> {
    Ok(backend
        .read_task_logs()
        .await?
        .into_iter()
        .map(TaskRead::replay)
        .collect())
}

// The variants that carry `execution_status`, matched where the field lives so a
// variant that merely has a status-like field is not mistaken for one that moves the
// task.
fn status_of(event: &TaskHistoryEvent) -> Option<TaskExecutionStatus> {
    match event {
        TaskHistoryEvent::IntentExpressed {
            execution_status, ..
        }
        | TaskHistoryEvent::TurnStarted {
            execution_status, ..
        }
        | TaskHistoryEvent::ExecutionPaused {
            execution_status, ..
        }
        | TaskHistoryEvent::ExecutionRecovered {
            execution_status, ..
        }
        | TaskHistoryEvent::ExecutionFailed {
            execution_status, ..
        }
        | TaskHistoryEvent::TransferStaged {
            execution_status, ..
        }
        | TaskHistoryEvent::TransferArriving {
            execution_status, ..
        }
        | TaskHistoryEvent::TransferLanded {
            execution_status, ..
        }
        | TaskHistoryEvent::TransferAbandoned {
            execution_status, ..
        }
        | TaskHistoryEvent::ExecutionQueued {
            execution_status, ..
        }
        | TaskHistoryEvent::TaskCompleted {
            execution_status, ..
        } => Some(execution_status.clone()),
        _ => None,
    }
}

fn pause_reason_of(event: &TaskHistoryEvent) -> Option<Option<TaskExecutionPauseReason>> {
    match event {
        TaskHistoryEvent::ExecutionPaused {
            execution_pause_reason,
            ..
        }
        | TaskHistoryEvent::TransferStaged {
            execution_pause_reason,
            ..
        }
        | TaskHistoryEvent::TransferArriving {
            execution_pause_reason,
            ..
        }
        | TaskHistoryEvent::TransferLanded {
            execution_pause_reason,
            ..
        } => Some(Some(execution_pause_reason.clone())),
        // A transfer that was abandoned may carry no reason, and a null is an explicit
        // value that clears the one it replaced.
        TaskHistoryEvent::TransferAbandoned {
            execution_pause_reason,
            ..
        } => Some(execution_pause_reason.clone()),
        _ => None,
    }
}

fn mode_of(event: &TaskHistoryEvent) -> Option<TaskExecutionMode> {
    match event {
        TaskHistoryEvent::IntentExpressed { execution_mode, .. }
        | TaskHistoryEvent::TurnStarted { execution_mode, .. }
        | TaskHistoryEvent::TransferStaged { execution_mode, .. }
        | TaskHistoryEvent::TransferArriving { execution_mode, .. } => Some(*execution_mode),
        _ => None,
    }
}

// The sandbox a task holds, which the release bookkeeping does not move: a retried
// release landing after a resume must not overwrite the new sandbox.
fn sandbox_of(event: &TaskHistoryEvent) -> Option<String> {
    match event {
        TaskHistoryEvent::SandboxProvisioned { sandbox_id, .. }
        | TaskHistoryEvent::SandboxProvisioning { sandbox_id, .. }
        | TaskHistoryEvent::TurnStarted { sandbox_id, .. } => Some(sandbox_id.clone()),
        _ => None,
    }
}

fn has_sandbox_of(event: &TaskHistoryEvent) -> Option<bool> {
    match event {
        TaskHistoryEvent::IntentExpressed { has_sandbox, .. }
        | TaskHistoryEvent::SandboxProvisioned { has_sandbox, .. }
        | TaskHistoryEvent::ExecutionPaused { has_sandbox, .. }
        | TaskHistoryEvent::ExecutionRecovered { has_sandbox, .. }
        | TaskHistoryEvent::CapsuleSaved { has_sandbox, .. }
        | TaskHistoryEvent::TransferStaged { has_sandbox, .. }
        | TaskHistoryEvent::TransferArriving { has_sandbox, .. }
        | TaskHistoryEvent::SandboxRemoved { has_sandbox, .. } => Some(*has_sandbox),
        _ => None,
    }
}

fn capsule_path_of(event: &TaskHistoryEvent) -> Option<Option<String>> {
    match event {
        TaskHistoryEvent::ExecutionPaused { capsule_path, .. }
        | TaskHistoryEvent::ExecutionRecovered { capsule_path, .. }
        | TaskHistoryEvent::CapsuleSaved { capsule_path, .. } => Some(Some(capsule_path.clone())),
        TaskHistoryEvent::TransferStaged { capsule_path, .. }
        | TaskHistoryEvent::TransferArriving { capsule_path, .. }
        | TaskHistoryEvent::TransferAbandoned { capsule_path, .. } => Some(capsule_path.clone()),
        _ => None,
    }
}

fn has_capsule_of(event: &TaskHistoryEvent) -> Option<bool> {
    match event {
        TaskHistoryEvent::IntentExpressed { has_capsule, .. }
        | TaskHistoryEvent::ExecutionPaused { has_capsule, .. }
        | TaskHistoryEvent::ExecutionRecovered { has_capsule, .. }
        | TaskHistoryEvent::CapsuleSaved { has_capsule, .. }
        | TaskHistoryEvent::TransferStaged { has_capsule, .. }
        | TaskHistoryEvent::TransferArriving { has_capsule, .. }
        | TaskHistoryEvent::TransferAbandoned { has_capsule, .. }
        | TaskHistoryEvent::CapsuleRemoved { has_capsule, .. } => Some(*has_capsule),
        _ => None,
    }
}

impl super::TaskState {
    pub(crate) async fn question(
        &self,
        task_id: &str,
        operator: &str,
    ) -> Result<Option<Thread>, TaskError> {
        let log = self
            .read_task_log(task_id)
            .await?
            .filter(|log| log.removed_at_ms.is_none());
        let Some(log) = log else {
            return Err(TaskError::OperationRejected(
                "no such active task for this operator",
            ));
        };
        let owner = log.events.iter().rev().find_map(|(_, event)| match event {
            TaskHistoryEvent::IntentExpressed { operator_id, .. } => Some(operator_id.as_str()),
            _ => None,
        });
        if owner != Some(operator) {
            return Err(TaskError::OperationRejected(
                "no such active task for this operator",
            ));
        }
        let question = threads_from_events(&log.id, &log.events)
            .into_iter()
            .find(|thread| {
                thread.kind == ThreadKind::BlockingQuestion && thread.waits_on_operator()
            });
        if TaskRead::replay(log).accepted {
            return Ok(None);
        }
        Ok(question)
    }
}

impl TaskReadBackend for super::TaskStore {
    async fn read_task_log(&self, task_id: &str) -> Result<Option<TaskLog>, TaskError> {
        let row: Option<TaskLogRow> = sqlx::query_as(
            "SELECT id, agent_kind, host, removed_at_ms, created_at_ms FROM tasks WHERE id = ?1",
        )
        .bind(task_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(TaskError::Database)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let events = self.events(&row.id).await?;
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
            let events = self.events(&row.id).await?;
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
