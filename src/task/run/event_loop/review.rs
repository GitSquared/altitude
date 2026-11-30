use std::{collections::HashSet, sync::atomic::Ordering};

use tokio::time;

use crate::{
    isolation::IsolationEngine,
    task::mirror::review::{OBSERVATION_ATTEMPTS, REVIEW_POLL_INTERVAL, news},
    task::{
        Task, TaskAskAuthor, TaskExecutionMode, TaskExecutionPauseReason, TaskExecutionStatus,
        TaskHistoryEvent, TaskInputSource,
    },
    vcs::{ContributionObservation, ContributionOutlook, ContributionReadiness, now_ms},
};

use super::super::lifecycle::notice_event;
use super::{TaskEventLoop, TaskExecutionUpdate, watcher_key};

impl<E> TaskEventLoop<E>
where
    E: IsolationEngine + Clone + 'static,
{
    pub(super) fn watch_pull_request_waits(&self) {
        let event_loop = self.clone();
        tokio::spawn(async move {
            let mut tick = time::interval(REVIEW_POLL_INTERVAL);
            tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                if event_loop.watchers.is_stopped() {
                    return;
                }
                // The runtime may not be ready yet; a wait on pull requests waits
                // for it rather than being observed through a sandbox that cannot be
                // made.
                if !event_loop.admission_enabled.load(Ordering::Acquire) {
                    continue;
                }
                event_loop.observe_pull_request_waits().await;
            }
        });
    }

    pub(super) async fn observe_pull_request_waits(&self) {
        let tasks = match self.service.store.list_pull_request_waits().await {
            Ok(tasks) => tasks,
            Err(error) => {
                tracing::warn!(%error, "could not read the tasks waiting on pull requests");
                return;
            }
        };
        // Only a task that has actually stopped for its review is watched: the hold is
        // recorded the moment the agent asks, and the turn that asked it may still be
        // running when the next look comes round.
        let watching: Vec<&Task> = tasks
            .iter()
            .filter(|task| {
                task.facts.execution_status == TaskExecutionStatus::Paused
                    && task.facts.execution_pause_reason
                        == Some(TaskExecutionPauseReason::AwaitingReviewChecks)
            })
            .collect();
        let owners: HashSet<String> = watching
            .iter()
            .filter_map(|task| watcher_key(task))
            .collect();
        self.watchers.retain(&owners).await;

        let watched: HashSet<String> = watching.iter().map(|task| task.id.clone()).collect();
        let due = self.review_waits.due(&watched).await;
        let waiting: Vec<&Task> = watching
            .into_iter()
            .filter(|task| due.contains(&task.id))
            .collect();
        // One request per owner covers every review that owner is waiting on, so
        // there is no per-review budget to keep: the pass is bounded by how many
        // owners have something due, and each of those is asked once.
        let mut owner_names: Vec<String> = waiting
            .iter()
            .filter_map(|task| watcher_key(task))
            .collect();
        owner_names.sort();
        owner_names.dedup();
        for owner in owner_names {
            if self.watchers.is_stopped() {
                return;
            }
            let theirs: Vec<&Task> = waiting
                .iter()
                .copied()
                .filter(|task| watcher_key(task).as_deref() == Some(owner.as_str()))
                .collect();
            self.observe_owner(&owner, &theirs).await;
        }
    }

    pub(super) async fn decide_pull_request_wait(
        &self,
        task: &Task,
        observations: &[ContributionObservation],
    ) {
        let mine: Vec<ContributionObservation> = observations
            .iter()
            .filter(|observation| {
                task.code_contributions
                    .iter()
                    .any(|contribution| contribution.id == observation.contribution_id)
            })
            .cloned()
            .collect();
        let Some((task, moved)) = self.record_observations(task, &mine).await else {
            return;
        };
        self.review_waits.looked(&task.id, moved).await;
        // A linked pull request this pass could not read is one nobody has seen settle:
        // a pass that saw none of them has not seen them all pass.
        let unread = task.code_contributions.iter().any(|contribution| {
            !mine
                .iter()
                .any(|observation| observation.contribution_id == contribution.id)
        });
        let now = now_ms();
        self.end_pull_request_wait(&task, |task, history| {
            checks_wait_ends(task, history, now, unread, &mine)
        })
        .await;
    }

    // Every ending of a wait on pull requests goes through the one transaction, and what
    // it wrote is what happens next: a queued task is admission's, a stopped one is news.
    pub(super) async fn end_pull_request_wait(
        &self,
        task: &Task,
        decide: impl FnOnce(&Task, &[(i64, TaskHistoryEvent)]) -> Vec<TaskHistoryEvent>,
    ) {
        match self
            .service
            .store
            .end_pull_request_wait(&task.id, decide)
            .await
        {
            Ok(None) => {}
            Ok(Some(ended)) => {
                let queued = ended.facts.execution_status == TaskExecutionStatus::Pending;
                tracing::info!(task_id = %task.id, queued, "a wait on pull requests ended");
                let _ = self
                    .events
                    .send(TaskExecutionUpdate::Finished(task.id.clone(), Ok(ended)));
                if queued {
                    self.admit();
                }
            }
            Err(error) => {
                tracing::warn!(task_id = %task.id, %error, "could not end a wait on pull requests")
            }
        }
    }

    // Only the operator can sign a provider in again, so a wait on pull requests nobody
    // can read becomes theirs.
    pub(super) async fn abandon_pull_request_wait(&self, task: &Task, reason: &str) {
        tracing::warn!(
            task_id = %task.id,
            attempts = OBSERVATION_ATTEMPTS,
            %reason,
            "giving up on a task's pull requests"
        );
        let notice = format!(
            "altitude could not read this task's pull requests after {OBSERVATION_ATTEMPTS} \
             attempts, so it has stopped waiting on them. What the provider said: {reason}"
        );
        self.end_pull_request_wait(task, |task, _| handed_to_operator(task, &notice))
            .await;
    }
}

// Framed once, because the wake this pass would record and the wake the last pass
// recorded have to be the same words for the comparison to mean anything.
fn wake_prompt(news: &str) -> String {
    format!("altitude checked the pull requests linked to this task:\n\n{news}")
}

// What a wait on checks ends with, decided from the task and its history as the write
// lock reads them. Nothing is the wait going on.
fn checks_wait_ends(
    task: &Task,
    history: &[(i64, TaskHistoryEvent)],
    now_ms: i64,
    unread: bool,
    read: &[ContributionObservation],
) -> Vec<TaskHistoryEvent> {
    let woken = unread_messages(task);
    if !woken.is_empty() {
        return woken;
    }
    // What the pull requests this pass read say, as recorded. One it could not read
    // hides nothing the others need fixing; it only keeps them from all having settled.
    let observations: Vec<ContributionObservation> = task
        .code_contribution_observations
        .iter()
        .filter(|observation| {
            read.iter()
                .any(|seen| seen.contribution_id == observation.contribution_id)
        })
        .cloned()
        .collect();
    let outlook = ContributionOutlook::of(&observations, now_ms);
    let readiness = match outlook.readiness {
        ContributionReadiness::Ready if unread => ContributionReadiness::Pending,
        readiness => readiness,
    };
    let prompt = match readiness {
        // Checks that never finish are a wait nobody else will end: one stuck expected,
        // or held for a workflow approval only a person can give.
        ContributionReadiness::Pending
            if paused_since(history).is_some_and(|at| now_ms - at > CHECKS_WAIT_LIMIT_MS) =>
        {
            return handed_to_operator(task, CHECKS_NEVER_SETTLED);
        }
        ContributionReadiness::Pending => return Vec::new(),
        ContributionReadiness::NeedsAction => wake_prompt(&news(&outlook.needing_action)),
        ContributionReadiness::Ready => settled_prompt(&news(&observations)),
    };
    // The agent keeps stopping on what its pull requests say and nobody else has spoken:
    // waking it again is the loop this wait exists to break.
    if wakes_since_a_person(history) >= WAKES_BEFORE_THE_OPERATOR {
        return vec![paused(task, TaskExecutionPauseReason::AgentWentQuiet)];
    }
    vec![TaskHistoryEvent::WokenByPullRequests, queued(Some(prompt))]
}

// A message the turn ended without reading is the operator's, and it comes before
// anything the pull requests say: the turn it wakes reads them too. One sent while the
// turn was still running only steered it, so a review that turn asked for is still
// held; the message answers it, so the hold ends with the wake, the way it does for a
// message sent to a task already stopped. It is the operator moving the task, not the
// pull requests, so it is not counted against them.
pub(super) fn unread_messages(task: &Task) -> Vec<TaskHistoryEvent> {
    if task.facts.pending_inputs.is_empty() {
        return Vec::new();
    }
    vec![queued(None)]
}

// Only the operator can move a wait nobody else will: what stopped it is said first,
// so the pause reads as that rather than as a question left unasked.
fn handed_to_operator(task: &Task, notice: &str) -> Vec<TaskHistoryEvent> {
    let mut events = notice_event(task, notice);
    events.push(paused(task, TaskExecutionPauseReason::AwaitingOperator));
    events
}

fn queued(wake: Option<String>) -> TaskHistoryEvent {
    TaskHistoryEvent::ExecutionQueued {
        execution_status: TaskExecutionStatus::Pending,
        wake,
    }
}

// The capsule is where the wait left it: read, not assumed.
fn paused(task: &Task, reason: TaskExecutionPauseReason) -> TaskHistoryEvent {
    TaskHistoryEvent::ExecutionPaused {
        execution_status: TaskExecutionStatus::Paused,
        sandbox_available: task.facts.sandbox_available,
        snapshot_available: task.facts.snapshot_available,
        execution_pause_reason: reason,
        snapshot_path: task.facts.snapshot_path.clone().unwrap_or_default(),
    }
}

// Nothing in these needs fixing, which is news too: the agent stopped to wait for
// them, and only it knows whether the work is finished or has a next step.
fn settled_prompt(news: &str) -> String {
    format!(
        "The pull requests linked to this task have settled and need nothing from you:\n\n{news}"
    )
}

const CHECKS_WAIT_LIMIT_MS: i64 = 2 * 60 * 60 * 1000;

const CHECKS_NEVER_SETTLED: &str = "altitude stopped waiting on this task's pull requests: \
their checks have not settled in two hours. One may be stuck, or waiting for an approval \
only a person can give.";

// When the task stopped to wait on its pull requests: the newest such stop, because a
// wake and another stop is a new wait with its own clock.
fn paused_since(history: &[(i64, TaskHistoryEvent)]) -> Option<i64> {
    history.iter().rev().find_map(|(at_ms, event)| match event {
        TaskHistoryEvent::ExecutionPaused {
            execution_pause_reason: TaskExecutionPauseReason::AwaitingReviewChecks,
            ..
        } => Some(*at_ms),
        _ => None,
    })
}

// How often the pull requests alone may wake the agent before the operator hears of
// it: room for a fix, a re-run and a re-review, and an end to a bot answering every
// push or a merge state flipping back and forth.
const WAKES_BEFORE_THE_OPERATOR: usize = 6;

// The wakes altitude issued on its own since a person last did anything with the task.
// Anything a person does is new direction and starts the count again: a message, a
// thread they settled or accepted, a turn they took at the terminal or a take over.
fn wakes_since_a_person(history: &[(i64, TaskHistoryEvent)]) -> usize {
    history
        .iter()
        .rev()
        .take_while(|(_, event)| match event {
            TaskHistoryEvent::TaskInputExpressed { input } => {
                matches!(input.source, TaskInputSource::Notice)
            }
            TaskHistoryEvent::OperatorSignalMessage { author, .. }
            | TaskHistoryEvent::OperatorSignalResolved { by: author, .. } => {
                *author != TaskAskAuthor::Operator
            }
            TaskHistoryEvent::AgentRunStarted { execution_mode, .. } => {
                *execution_mode != TaskExecutionMode::Operator
            }
            TaskHistoryEvent::OperatorSignalConfirmed { .. }
            | TaskHistoryEvent::ControlRequested { .. }
            | TaskHistoryEvent::TaskHandedBack => false,
            _ => true,
        })
        .filter(|(_, event)| matches!(event, TaskHistoryEvent::WokenByPullRequests))
        .count()
}
