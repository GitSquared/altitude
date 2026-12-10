use crate::task::Cue;
use std::{collections::HashSet, sync::atomic::Ordering};

use serde_json::Value;
use tokio::time;

use crate::{
    isolation::IsolationEngine,
    task::mirror::pull_requests::{
        PULL_REQUEST_POLL_INTERVAL, shown_pull_requests, unreadable_pull_requests,
    },
    task::{
        Task, TaskExecutionStatus, TaskHistoryEvent, TaskInput, TaskInputAuthor, TaskInputSource,
    },
    vcs::{PullRequestObservation, now_ms},
};

use super::{TaskExecutionUpdate, TaskRunner, watcher_key};

impl<E> TaskRunner<E>
where
    E: IsolationEngine + Clone + 'static,
{
    pub(super) fn watch_pull_requests(&self) {
        let runner = self.clone();
        tokio::spawn(async move {
            let mut tick = time::interval(PULL_REQUEST_POLL_INTERVAL);
            tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                if runner.watchers.is_stopped() {
                    return;
                }
                // The runtime may not be ready yet; a wait on pull requests waits
                // for it rather than being observed through a sandbox that cannot be
                // made.
                if !runner.admission_enabled.load(Ordering::Acquire) {
                    continue;
                }
                runner.observe_pull_requests().await;
            }
        });
    }

    pub(super) async fn observe_pull_requests(&self) {
        let tasks = match self.recorder.store.list_pull_request_watches().await {
            Ok(tasks) => tasks,
            Err(error) => {
                tracing::warn!(%error, "could not read the tasks whose pull requests are watched");
                return;
            }
        };
        let mut watching = Vec::new();
        for task in tasks.iter().filter(|task| task.watches_pull_requests()) {
            if task.has_open_pull_requests() {
                watching.push(task);
            } else {
                self.deliver_final_pull_requests(task).await;
            }
        }
        self.last_looks
            .lock()
            .expect("pull request look lock poisoned")
            .retain(|task_id, _| watching.iter().any(|task| &task.id == task_id));
        let owners: HashSet<String> = watching
            .iter()
            .filter_map(|task| watcher_key(task))
            .collect();
        self.watchers.retain(&owners).await;
        // One request per owner covers every pull request that owner's tasks wait on,
        // so the pass is bounded by how many owners there are, each asked once.
        let mut owner_names: Vec<String> = owners.into_iter().collect();
        owner_names.sort();
        for owner in owner_names {
            if self.watchers.is_stopped() {
                return;
            }
            let theirs: Vec<&Task> = watching
                .iter()
                .copied()
                .filter(|task| watcher_key(task).as_deref() == Some(owner.as_str()))
                .collect();
            self.observe_owner(&owner, &theirs).await;
        }
    }

    pub(super) async fn show_pull_requests(
        &self,
        task: &Task,
        observations: &[PullRequestObservation],
    ) {
        let mine: Vec<PullRequestObservation> = observations
            .iter()
            .filter(|observation| {
                task.pull_requests
                    .iter()
                    .any(|pull_request| pull_request.id == observation.pull_request_id)
            })
            .cloned()
            .collect();
        let Some((task, _)) = self.record_observations(task, &mine).await else {
            return;
        };
        let now = now_ms();
        // What was recorded, not what was read: an unknown merge state over a known
        // one is the provider thinking, and the record keeps what it last knew.
        let read: Vec<PullRequestObservation> = task
            .pull_request_observations
            .iter()
            .filter(|observation| {
                observation.state.merge_state.is_terminal()
                    || mine
                        .iter()
                        .any(|seen| seen.pull_request_id == observation.pull_request_id)
            })
            .cloned()
            .collect();
        let checks_running = read
            .iter()
            .any(|observation| observation.state.has_checks_running(now));
        let current = shown_pull_requests(&task.pull_requests, &read, now);
        let is_settled = {
            let mut last_looks = self
                .last_looks
                .lock()
                .expect("pull request look lock poisoned");
            let (is_settled, look) = settle(last_looks.remove(&task.id), &current, now);
            last_looks.insert(task.id.clone(), look);
            // Once every pull request has merged or closed, the task is not looked at
            // again, so this news is shown now or never.
            is_settled || !task.has_open_pull_requests()
        };
        self.record_pull_request_look(&task, |task, history| {
            pull_requests_seen(task, history, now, &current, checks_running, is_settled)
        })
        .await;
    }

    async fn deliver_final_pull_requests(&self, task: &Task) {
        let now = now_ms();
        self.record_pull_request_look(task, |task, history| {
            if task.has_open_pull_requests() {
                return Vec::new();
            }
            // The provider no longer needs to be asked. A check grace period
            // expiring cannot make a delivered terminal snapshot new again.
            let current =
                shown_pull_requests(&task.pull_requests, &task.pull_request_observations, now);
            if last_pull_requests_shown(history).is_some_and(|(_, shown, _)| {
                final_pull_request_snapshot(shown) == final_pull_request_snapshot(&current)
            }) {
                return Vec::new();
            }
            pull_requests_seen(task, history, now, &current, false, true)
        })
        .await;
    }

    pub(super) async fn show_unreadable_pull_requests(&self, task: &Task, reason: &str) {
        let current = unreadable_pull_requests(reason);
        let now = now_ms();
        self.record_pull_request_look(task, |task, history| {
            pull_requests_seen(task, history, now, &current, false, true)
        })
        .await;
    }

    // Every ending of a wait on pull requests goes through the one transaction, and what
    // it wrote is what happens next: a queued task is admission's.
    // `decide` runs under the store's write guard and, on an external store, is
    // re-run when a concurrent append wins the revision. It must be a pure decision
    // over the task and history it is handed: it may not read a forge or notify
    // anyone, or a retry would repeat that side effect.
    pub(super) async fn record_pull_request_look(
        &self,
        task: &Task,
        decide: impl Fn(&Task, &[(i64, TaskHistoryEvent)]) -> Vec<TaskHistoryEvent>,
    ) {
        match self
            .recorder
            .store
            .record_pull_request_look(&task.id, decide)
            .await
        {
            Ok(None) => {}
            Ok(Some(ended)) => {
                let queued = ended.facts.execution_status == TaskExecutionStatus::Pending;
                tracing::info!(task_id = %task.id, queued, "a task was told its pull requests changed");
                // A turn that was already running reads what was recorded when it next
                // starts, as an operator's message to it does; saying it finished would
                // close the shell of an operator working in it.
                if task.facts.execution_status == TaskExecutionStatus::Paused {
                    let _ = self
                        .events
                        .send(TaskExecutionUpdate::Finished(task.id.clone(), Ok(ended)));
                }
                if queued {
                    self.admit();
                }
            }
            Err(error) => {
                tracing::warn!(task_id = %task.id, %error, "could not tell a task its pull requests changed")
            }
        }
    }
}

// How long pull requests may sit with nothing running and nothing new before the agent
// hears that nothing seems to be happening. Said once: what the agent does with it is
// its own, and the next word from altitude is the next change.
const QUIET_BEFORE_A_NUDGE_MS: i64 = 30 * 60 * 1000;

// How long pull requests may keep moving before the agent is shown them anyway.
const SETTLING_AT_MOST_MS: i64 = 2 * 60 * 1000;

pub(super) struct LastLook {
    pull_requests: String,
    moving_since_ms: Option<i64>,
}

// A change is shown once a look reads the same as the one before it: a bot that
// comments, reviews and finishes its checks within a minute is one piece of news,
// not three. Pull requests that never hold still are shown once they have moved for
// long enough, because waiting for them would hide them for good.
fn settle(last: Option<LastLook>, current: &str, now_ms: i64) -> (bool, LastLook) {
    let moving_since_ms = match last {
        Some(last) if last.pull_requests != current => last.moving_since_ms.or(Some(now_ms)),
        _ => None,
    };
    let is_settled =
        moving_since_ms.is_none_or(|since_ms| now_ms - since_ms >= SETTLING_AT_MOST_MS);
    let look = LastLook {
        pull_requests: current.to_owned(),
        moving_since_ms: moving_since_ms.filter(|_| !is_settled),
    };
    (is_settled, look)
}

// What a look at a stopped task's pull requests ends with, decided from the task and its
// history as the write lock reads them. Nothing is the watch going on.
fn pull_requests_seen(
    task: &Task,
    history: &[(i64, TaskHistoryEvent)],
    now_ms: i64,
    current: &str,
    checks_running: bool,
    is_settled: bool,
) -> Vec<TaskHistoryEvent> {
    if !task.facts.is_awake() {
        let woken = unread_messages(task);
        if !woken.is_empty() {
            return woken;
        }
    }
    let Some((is_nudge, references, prompt)) = what_to_show(
        history,
        now_ms,
        current,
        is_settled,
        !checks_running && task.waits_on_pull_requests(),
    ) else {
        return Vec::new();
    };
    let input = TaskInput {
        id: uuid::Uuid::new_v4().to_string(),
        at_ms: now_ms,
        author: TaskInputAuthor::Operator {
            id: task.facts.operator_id.clone().unwrap_or_default(),
            label: task.facts.operator_label.clone().unwrap_or_default(),
        },
        source: TaskInputSource::PullRequests { references },
        body: prompt,
        external_id: None,
    };
    let mut events = vec![TaskHistoryEvent::PullRequestsShown {
        pull_requests: current.to_owned(),
        is_nudge,
    }];
    events.extend(TaskHistoryEvent::steer_or_wake(
        task.facts.is_awake(),
        Cue::Input { input },
        |cue| {
            cue.input()
                .map(|input| input.body.clone())
                .unwrap_or_default()
        },
    ));
    events
}

fn last_pull_requests_shown(history: &[(i64, TaskHistoryEvent)]) -> Option<(i64, &str, bool)> {
    history.iter().rev().find_map(|(at_ms, event)| match event {
        TaskHistoryEvent::PullRequestsShown {
            pull_requests,
            is_nudge,
        } => Some((*at_ms, pull_requests.as_str(), *is_nudge)),
        _ => None,
    })
}

// Whether the agent is shown its pull requests now, whether as a nudge, and which of
// them the news is about: shown when they differ from what it was last shown and have
// settled, nudged once when they have sat still.
fn what_to_show(
    history: &[(i64, TaskHistoryEvent)],
    now_ms: i64,
    current: &str,
    is_settled: bool,
    may_nudge: bool,
) -> Option<(bool, Vec<String>, String)> {
    let last_shown = last_pull_requests_shown(history);
    // A change still settling is not shown yet, and it is not a quiet spell either.
    if !is_settled && last_shown.is_none_or(|(_, previous, _)| previous != current) {
        return None;
    }
    match last_shown {
        None => Some((
            false,
            references(None, current),
            changed_prompt(None, current),
        )),
        Some((_, previous, _)) if previous != current => Some((
            false,
            references(Some(previous), current),
            changed_prompt(Some(previous), current),
        )),
        Some((shown_at, _, false))
            if may_nudge
                && now_ms - shown_at.max(stopped_at(history)) >= QUIET_BEFORE_A_NUDGE_MS =>
        {
            Some((true, references(None, current), nudge_prompt(current)))
        }
        Some(_) => None,
    }
}

// A message the turn ended without reading is the operator's, and it comes before
// anything the pull requests say: the turn it wakes reads them too. A notice or a
// reaction waits for a turn that starts for another reason, as it does everywhere.
pub(super) fn unread_messages(task: &Task) -> Vec<TaskHistoryEvent> {
    if !task
        .facts
        .pending_inputs
        .iter()
        .any(TaskInput::is_instruction)
    {
        return Vec::new();
    }
    vec![queued(None)]
}

fn queued(opening: Option<String>) -> TaskHistoryEvent {
    TaskHistoryEvent::ExecutionQueued {
        execution_status: TaskExecutionStatus::Pending,
        opening,
    }
}

fn stopped_at(history: &[(i64, TaskHistoryEvent)]) -> i64 {
    history
        .iter()
        .rev()
        .find_map(|(at_ms, event)| {
            matches!(event, TaskHistoryEvent::ExecutionPaused { .. }).then_some(*at_ms)
        })
        .unwrap_or_default()
}

fn changed_prompt(previous: Option<&str>, current: &str) -> String {
    let opening = match previous.map(|previous| what_changed(previous, current)) {
        Some(changed) if !changed.is_empty() => format!(
            "The pull requests linked to this task changed since altitude last showed them \
             to you: {}.",
            changed.join("; ")
        ),
        Some(_) => "The pull requests linked to this task changed since altitude last showed \
                    them to you."
            .to_owned(),
        None => "This is where the pull requests linked to this task stand.".to_owned(),
    };
    format!(
        "{opening}\n\n{current}\n\nDo what they need. If what is left is waiting on something \
         still to come, such as checks, a review or a reply, end your turn: altitude is \
         watching them and wakes you as soon as they change."
    )
}

fn nudge_prompt(current: &str) -> String {
    format!(
        "altitude has been watching the pull requests linked to this task for you. Nothing \
         about them has changed in {} minutes, no checks are running, and you ended your \
         turn without asking the operator anything. If you are expecting something to be \
         in progress, such as a review, a re-run or a reply, it does not look like it is \
         happening.\n\n{current}\n\naltitude says this once; the next time it wakes you is \
         the next time they change.",
        QUIET_BEFORE_A_NUDGE_MS / 60_000
    )
}

// The pull requests that differ from what was shown before, or all of them when nothing
// was.
fn references(previous: Option<&str>, current: &str) -> Vec<String> {
    let before = previous.map(pull_requests).unwrap_or_default();
    pull_requests(current)
        .iter()
        .filter(|now| !before.contains(now))
        .filter_map(|now| now.get("pull_request")?.as_str().map(str::to_owned))
        .collect()
}

fn final_pull_request_snapshot(shown: &str) -> Vec<Value> {
    let mut snapshot = pull_requests(shown);
    for pull_request in &mut snapshot {
        if let Some(checks) = pull_request
            .get_mut("checks")
            .and_then(Value::as_object_mut)
        {
            checks.remove("running");
        }
    }
    snapshot
}

fn pull_requests(shown: &str) -> Vec<Value> {
    serde_json::from_str::<Value>(shown)
        .ok()
        .and_then(|value| {
            value
                .get("pull_requests")
                .and_then(Value::as_array)
                .cloned()
        })
        .unwrap_or_default()
}

// Which parts of which pull requests moved, named by the field the agent will read
// them under, so it starts from what happened rather than from a diff of its own.
fn what_changed(previous: &str, current: &str) -> Vec<String> {
    let before = pull_requests(previous);
    pull_requests(current)
        .iter()
        .filter_map(|now| {
            let reference = now.get("pull_request")?.as_str()?.to_owned();
            let Some(then) = before
                .iter()
                .find(|then| then.get("pull_request") == now.get("pull_request"))
            else {
                return Some(format!("PR {reference} is new"));
            };
            let fields: Vec<&str> = now
                .as_object()?
                .iter()
                .filter(|(field, value)| then.get(field.as_str()) != Some(*value))
                .map(|(field, _)| field.as_str())
                .collect();
            (!fields.is_empty()).then(|| format!("PR {reference}: {}", fields.join(", ")))
        })
        .collect()
}
