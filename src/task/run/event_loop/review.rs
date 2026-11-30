use std::{collections::HashSet, sync::atomic::Ordering};

use tokio::time;

use crate::{
    isolation::IsolationEngine,
    task::mirror::review::{OBSERVATION_ATTEMPTS, REVIEW_POLL_INTERVAL, news, unreadable},
    task::{
        DeferredReview, Task, TaskAskAuthor, TaskAskQuestion, TaskExecutionMode,
        TaskExecutionPauseReason, TaskExecutionStatus, TaskHistoryEvent, TaskInputSource,
    },
    vcs::{
        ContributionObservation, ContributionOutlook, ContributionReadiness, LatestComment,
        MergeStanding, now_ms,
    },
};

use super::super::lifecycle::notice_event;
use super::{TaskEventLoop, TaskExecutionUpdate, watcher_key};

impl<E> TaskEventLoop<E>
where
    E: IsolationEngine + Clone + 'static,
{
    pub(super) fn watch_held_reviews(&self) {
        let event_loop = self.clone();
        tokio::spawn(async move {
            let mut tick = time::interval(REVIEW_POLL_INTERVAL);
            tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                if event_loop.watchers.is_stopped() {
                    return;
                }
                // The runtime may not be ready yet; a held review waits for it
                // rather than being observed through a sandbox that cannot be
                // made.
                if !event_loop.admission_enabled.load(Ordering::Acquire) {
                    continue;
                }
                event_loop.observe_held_reviews().await;
            }
        });
    }

    pub(super) async fn observe_held_reviews(&self) {
        let tasks = match self.service.store.list_held_reviews().await {
            Ok(tasks) => tasks,
            Err(error) => {
                tracing::warn!(%error, "could not read held reviews");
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

    pub(super) async fn decide_held_review(
        &self,
        task: &Task,
        observations: &[ContributionObservation],
    ) {
        // What the pass was asked to decide for: a review held for these pull requests,
        // or a turn that ended on them with nothing held. The decision itself is taken
        // again under the lock, and only for that same wait.
        let held = task
            .facts
            .deferred_review
            .as_ref()
            .map(|hold| hold.signal.id.clone());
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
        self.end_pull_request_wait(&task, |task, history| match &held {
            Some(signal_id) => held_review_ends(task, history, now, unread, &mine, signal_id),
            None => checks_wait_ends(task, history, now, unread, &mine),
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
    // can read becomes theirs: a held review is delivered saying so, and a wait with
    // nothing held stops for them with a notice.
    pub(super) async fn abandon_pull_request_wait(&self, task: &Task, reason: &str) {
        tracing::warn!(
            task_id = %task.id,
            attempts = OBSERVATION_ATTEMPTS,
            %reason,
            "giving up on a task's pull requests"
        );
        let held = task
            .facts
            .deferred_review
            .as_ref()
            .map(|hold| hold.signal.id.clone());
        let notice = format!(
            "altitude could not read this task's pull requests after {OBSERVATION_ATTEMPTS} \
             attempts, so it has stopped waiting on them. What the provider said: {reason}"
        );
        self.end_pull_request_wait(task, |task, _| {
            match (&held, task.facts.deferred_review.as_ref()) {
                (Some(signal_id), Some(hold)) if hold.signal.id == *signal_id => {
                    delivered(task, unreadable(&hold.signal, reason), None)
                }
                (None, None) => handed_to_operator(task, &notice),
                _ => Vec::new(),
            }
        })
        .await;
    }
}

// What a held review's wait ends with, decided from the task and its history as the
// write lock reads them, and only while the same review is still held. Nothing is the
// wait going on.
fn held_review_ends(
    task: &Task,
    history: &[(i64, TaskHistoryEvent)],
    now_ms: i64,
    unread: bool,
    observations: &[ContributionObservation],
    signal_id: &str,
) -> Vec<TaskHistoryEvent> {
    let Some(held) = task
        .facts
        .deferred_review
        .as_ref()
        .filter(|hold| hold.signal.id == signal_id)
    else {
        return Vec::new();
    };
    // A hold is only ever decided for a task that has stopped, and that is what makes
    // "the agent was already told this" mean "the agent is done with it": there is no
    // turn of its own still coming.
    debug_assert_eq!(
        task.facts.execution_status,
        TaskExecutionStatus::Paused,
        "a held review is decided for a task that has stopped"
    );
    let answered = unread_messages(task);
    if !answered.is_empty() {
        return answered;
    }
    // A pull request this pass could not read hides nothing the others need fixing; it
    // only keeps them from all having settled.
    let outlook = ContributionOutlook::of(observations, now_ms);
    match outlook.readiness {
        ContributionReadiness::Ready if unread => overdue_review(task, held, history, now_ms),
        ContributionReadiness::NeedsAction => {
            let news = news(&outlook.needing_action);
            // The machine has said this and the agent has stopped without saying
            // anything else about it. A hold that waits for a state which will not
            // move is a task the operator never hears about, so the review goes to
            // them now, with what is still outstanding said beside it.
            // So is one whose news changes every time without anybody else speaking, a
            // bot answering each push: the pull requests alone have woken it enough.
            if task.facts.last_wake_news.as_deref() == Some(news.as_str())
                || wakes_since_a_person(history) >= WAKES_BEFORE_THE_OPERATOR
            {
                return delivered(task, held.signal.clone(), Some(&outlook));
            }
            let prompt = wake_prompt(&news);
            woken(held, &news, &prompt)
        }
        // Pull requests this task never saw open may have come with the issue, or been
        // merged before the first look. Only the agent knows whether they are where
        // this work is, so it hears that they are settled rather than the operator being
        // asked to review a merge nobody watched.
        ContributionReadiness::Ready if !task.has_open_contributions() => {
            if saw_one_open(task, history) {
                delivered(task, held.signal.clone(), None)
            } else {
                woken(held, FINISHED_BEFORE, FINISHED_BEFORE)
            }
        }
        ContributionReadiness::Ready => delivered(task, held.signal.clone(), None),
        // Checks are still running. The wait is already recorded, and the review's own
        // cadence decides when it is worth looking again, up to the time any wait on
        // checks gets.
        ContributionReadiness::Pending => overdue_review(task, held, history, now_ms),
    }
}

// A hold whose pull requests never settle is a review the operator never sees, so after
// the time a wait on checks gets it goes to them as it is, with what is still
// outstanding said beside it.
fn overdue_review(
    task: &Task,
    held: &DeferredReview,
    history: &[(i64, TaskHistoryEvent)],
    now_ms: i64,
) -> Vec<TaskHistoryEvent> {
    if !paused_since(history).is_some_and(|at| now_ms - at > CHECKS_WAIT_LIMIT_MS) {
        return Vec::new();
    }
    let outlook = ContributionOutlook {
        readiness: ContributionReadiness::Pending,
        needing_action: task
            .code_contribution_observations
            .iter()
            .filter(|observation| {
                task.code_contributions
                    .iter()
                    .any(|contribution| contribution.id == observation.contribution_id)
            })
            .cloned()
            .collect(),
    };
    delivered(task, held.signal.clone(), Some(&outlook))
}

fn delivered(
    task: &Task,
    signal: TaskAskQuestion,
    outstanding: Option<&ContributionOutlook>,
) -> Vec<TaskHistoryEvent> {
    let mut events = vec![TaskHistoryEvent::OperatorSignalRaised { signal }];
    if let Some(outlook) = outstanding {
        events.extend(notice_event(task, &still_outstanding(task, outlook)));
    }
    // Read rather than assumed: a hold that could not release its capsule still has
    // the sandbox, and saying it is gone would forget the work in it until the task was
    // removed.
    events.push(paused(task, TaskExecutionPauseReason::AwaitingOperator));
    events
}

// The review never reached the operator, and the agent is being given the work it was
// asking about. Whatever thread the hold was continuing ends here; the next request
// opens a new one.
fn woken(held: &DeferredReview, reason: &str, prompt: &str) -> Vec<TaskHistoryEvent> {
    vec![
        TaskHistoryEvent::ReviewDeferralCleared {
            signal_id: held.signal.id.clone(),
            reason: reason.to_owned(),
        },
        TaskHistoryEvent::OperatorSignalResolved {
            signal_id: held.signal.id.clone(),
            resolved: true,
            by: TaskAskAuthor::Agent,
            resolving_message_id: None,
        },
        TaskHistoryEvent::WokenByPullRequests,
        queued(Some(prompt.to_owned())),
    ]
}

// Framed once, because the wake this pass would record and the wake the last pass
// recorded have to be the same words for the comparison to mean anything.
fn wake_prompt(news: &str) -> String {
    format!("altitude checked the pull requests linked to this task:\n\n{news}")
}

const FINISHED_BEFORE: &str = "The pull requests linked to this task are already merged or \
closed. If this work is in another pull request, link it; if it has none, ask for review \
again saying so.";

// Whether this task ever observed one of its linked pull requests still open: a merge
// it watched is the work landing, and one it only ever saw merged is the agent's to
// place.
fn saw_one_open(task: &Task, history: &[(i64, TaskHistoryEvent)]) -> bool {
    history.iter().any(|(_, event)| match event {
        TaskHistoryEvent::CodeContributionObserved { observation } => {
            task.code_contributions
                .iter()
                .any(|contribution| contribution.id == observation.contribution_id)
                && !matches!(
                    observation.state.standing,
                    MergeStanding::Merged | MergeStanding::Closed
                )
        }
        _ => false,
    })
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
    // A review held since this pass began is that hold's to decide.
    if task.facts.deferred_review.is_some() {
        return Vec::new();
    }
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
    // The agent was woken with exactly this and stopped without changing it: the same
    // wake again is a turn that has nothing new to start from, so the operator hears.
    if last_wake_since_a_person(history) == Some(prompt.as_str()) {
        return handed_to_operator(task, &unchanged_since_woken(task, &outlook));
    }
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
    let mut events = TaskHistoryEvent::held_review_cleared(
        task,
        "the operator sent a message while this task's review was held",
    );
    events.push(queued(None));
    events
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
    since_a_person(history)
        .filter(|event| matches!(event, TaskHistoryEvent::WokenByPullRequests))
        .count()
}

// What the pull requests last woke the agent with, if nobody has spoken since.
fn last_wake_since_a_person(history: &[(i64, TaskHistoryEvent)]) -> Option<&str> {
    let mut newest_first = since_a_person(history);
    while let Some(event) = newest_first.next() {
        if let TaskHistoryEvent::ExecutionQueued {
            wake: Some(wake), ..
        } = event
        {
            return matches!(
                newest_first.next(),
                Some(TaskHistoryEvent::WokenByPullRequests)
            )
            .then_some(wake.as_str());
        }
    }
    None
}

fn since_a_person(history: &[(i64, TaskHistoryEvent)]) -> impl Iterator<Item = &TaskHistoryEvent> {
    history
        .iter()
        .rev()
        .map(|(_, event)| event)
        .take_while(|event| match event {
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
}

fn unchanged_since_woken(task: &Task, outlook: &ContributionOutlook) -> String {
    let said = outstanding(task, outlook);
    format!(
        "altitude stopped waking the agent: its pull requests say what they said when it \
         was last woken, and it stopped without changing them. Still outstanding: {}.",
        if said.is_empty() {
            "nothing, they have settled"
        } else {
            &said
        }
    )
}

// The operator is being asked to review work whose pull requests are not ready, and
// the agent's words say the work is finished: what is still outstanding is the
// machine's to say, because only it looked. It says what the provider said rather
// than judging it again, so the two accounts cannot disagree.
fn still_outstanding(task: &Task, outlook: &ContributionOutlook) -> String {
    let said = outstanding(task, outlook);
    format!(
        "altitude put this task's review in front of the operator with its pull requests as they \
         are: {}. Nothing here is waiting on the agent.",
        if said.is_empty() { "never read" } else { &said }
    )
}

fn outstanding(task: &Task, outlook: &ContributionOutlook) -> String {
    outlook
        .needing_action
        .iter()
        .map(|observation| {
            let reference = task
                .code_contributions
                .iter()
                .find(|contribution| contribution.id == observation.contribution_id)
                .map(|contribution| format!("PR #{}", contribution.reference))
                .unwrap_or_else(|| observation.contribution_id.clone());
            let mut facts = vec![observation.summary.clone()];
            if let Some(comment) = &observation.state.latest_comment {
                facts.push(format!("newest comment by {}", who_wrote(comment)));
            }
            format!("{reference} — {}", facts.join(", "))
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn who_wrote(comment: &LatestComment) -> String {
    match (&comment.author, comment.is_bot) {
        (Some(author), true) => format!("{author}, a bot"),
        (Some(author), false) => author.clone(),
        (None, true) => "a bot".to_owned(),
        (None, false) => "someone".to_owned(),
    }
}
