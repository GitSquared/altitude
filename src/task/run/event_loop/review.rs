use std::{collections::HashSet, sync::atomic::Ordering};

use tokio::time;

use crate::{
    isolation::IsolationEngine,
    task::mirror::review::{OBSERVATION_ATTEMPTS, REVIEW_POLL_INTERVAL, news, unreadable},
    task::{
        DeferredReview, Task, TaskAskAuthor, TaskAskQuestion, TaskExecutionPauseReason,
        TaskExecutionStatus, TaskHistoryEvent, TaskInput, TaskInputAuthor, TaskInputSource,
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
        // or a turn that ended on them with nothing held.
        let held = task.facts.deferred_review.clone();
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
        // The operator can take over or remove a task while a pass is in flight;
        // acting on a hold that is gone would raise a signal nobody owns.
        match self.service.store.is_kept(&task.id).await {
            Ok(true) => {}
            Ok(false) | Err(_) => return,
        }
        if task
            .facts
            .deferred_review
            .as_ref()
            .map(|hold| &hold.signal.id)
            != held.as_ref().map(|hold| &hold.signal.id)
        {
            return;
        }
        self.review_waits.looked(&task.id, moved).await;
        // A linked pull request this pass could not read is one nobody has seen settle:
        // a pass that saw none of them has not seen them all pass.
        let unread = task.code_contributions.iter().any(|contribution| {
            !mine
                .iter()
                .any(|observation| observation.contribution_id == contribution.id)
        });
        match held {
            Some(deferred) if unread => self.deliver_when_overdue(&task, &deferred).await,
            Some(deferred) => self.resolve_held_review(&task, &deferred, &mine).await,
            None => self.resolve_checks_wait(&task, unread).await,
        }
    }

    // A turn that ended on its pull requests asked nobody anything, so whatever they
    // say next is the agent's to hear, a settled review included: putting work in
    // front of the operator is the agent's call, made through an ask, not the
    // machine's.
    pub(super) async fn resolve_checks_wait(&self, task: &Task, unread: bool) {
        let now = now_ms();
        self.end_checks_wait(task, |task, history| {
            checks_wait_ends(task, history, now, unread)
        })
        .await;
    }

    // Every ending of a wait on checks goes through the one transaction, and what it
    // wrote is what happens next: a queued task is admission's, a stopped one is news.
    pub(super) async fn end_checks_wait(
        &self,
        task: &Task,
        decide: impl FnOnce(&Task, &[(i64, TaskHistoryEvent)]) -> Vec<TaskHistoryEvent>,
    ) {
        match self.service.store.end_checks_wait(&task.id, decide).await {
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

    pub(super) async fn resolve_held_review(
        &self,
        task: &Task,
        deferred: &DeferredReview,
        observations: &[ContributionObservation],
    ) {
        // A hold is only ever looked at for a task that has stopped, and that is
        // what makes "the agent was already told this" mean "the agent is done
        // with it": there is no turn of its own still coming.
        debug_assert_eq!(
            task.facts.execution_status,
            TaskExecutionStatus::Paused,
            "a held review is watched for a task that has stopped"
        );
        let outlook = ContributionOutlook::of(observations, now_ms());
        match outlook.readiness {
            ContributionReadiness::NeedsAction => {
                let news = news(&outlook.needing_action);
                let prompt = wake_prompt(&news);
                // The machine has said this and the agent has stopped without saying
                // anything else about it. A hold that waits for a state which will not
                // move is a task the operator never hears about, so the review goes to
                // them now, with what is still outstanding said beside it.
                if task.facts.last_wake_news.as_deref() == Some(news.as_str()) {
                    tracing::info!(
                        task.id = %task.id,
                        "a held review outlived the agent's answer; handing it to the operator"
                    );
                    self.deliver_review(task, deferred.signal.clone(), Some(&outlook))
                        .await;
                    return;
                }
                if self.wake_review(task, deferred, &news, &prompt).await {
                    // The task is queued; admission decides whether the host has
                    // room, so a review that needs work does not jump the queue.
                    self.admit();
                }
            }
            // Pull requests that were merged or closed before this task ever saw one open
            // are not the work it is putting up: they came with the issue. Settled is
            // what they are, not what this work is, so the agent hears it rather than
            // the operator being asked to review someone else's merge.
            ContributionReadiness::Ready if !task.has_open_contributions() => {
                let history = match self.service.events(&task.id).await {
                    Ok(history) => history,
                    Err(error) => {
                        tracing::warn!(task_id = %task.id, %error, "could not read whether a held review's pull requests were ever open");
                        return;
                    }
                };
                if saw_one_open(task, &history) {
                    self.deliver_review(task, deferred.signal.clone(), None)
                        .await;
                } else if self
                    .wake_review(task, deferred, FINISHED_BEFORE, FINISHED_BEFORE)
                    .await
                {
                    self.admit();
                }
            }
            ContributionReadiness::Ready => {
                self.deliver_review(task, deferred.signal.clone(), None)
                    .await
            }
            // Checks are still running. The wait is already recorded, and the
            // review's own cadence decides when it is worth looking again, up to the
            // time any wait on checks gets.
            ContributionReadiness::Pending => self.deliver_when_overdue(task, deferred).await,
        }
    }

    // A hold whose pull requests never settle is a review the operator never sees, so
    // after the time a wait on checks gets it goes to them as it is, with what is still
    // outstanding said beside it.
    async fn deliver_when_overdue(&self, task: &Task, deferred: &DeferredReview) {
        let history = match self.service.events(&task.id).await {
            Ok(history) => history,
            Err(error) => {
                tracing::warn!(task_id = %task.id, %error, "could not read how long a review has been held");
                return;
            }
        };
        if !paused_since(&history).is_some_and(|at| now_ms() - at > CHECKS_WAIT_LIMIT_MS) {
            return;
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
        tracing::info!(task_id = %task.id, "a held review's pull requests never settled; handing it to the operator");
        self.deliver_review(task, deferred.signal.clone(), Some(&outlook))
            .await;
    }

    pub(super) async fn abandon_review(
        &self,
        task: &Task,
        deferred: &DeferredReview,
        reason: &str,
    ) {
        tracing::warn!(
            task_id = %task.id,
            attempts = OBSERVATION_ATTEMPTS,
            %reason,
            "giving up on linked contributions"
        );
        self.deliver_review(task, unreadable(&deferred.signal, reason), None)
            .await;
    }

    // Only the operator can sign a provider in again, so a task waiting on pull
    // requests nobody can read is waiting on them.
    pub(super) async fn abandon_checks_wait(&self, task: &Task, reason: &str) {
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
        self.end_checks_wait(task, |task, _| handed_to_operator(task, &notice))
            .await;
    }

    pub(super) async fn deliver_review(
        &self,
        task: &Task,
        signal: TaskAskQuestion,
        outstanding: Option<&ContributionOutlook>,
    ) {
        let mut events = vec![TaskHistoryEvent::OperatorSignalRaised { signal }];
        if let Some(outlook) = outstanding {
            events.extend(notice_event(task, &still_outstanding(task, outlook)));
        }
        events.push(TaskHistoryEvent::ExecutionPaused {
            execution_status: TaskExecutionStatus::Paused,
            // Read rather than assumed: a hold that could not release its capsule still
            // has the sandbox, and saying it is gone would forget the work in it until
            // the task was removed.
            sandbox_available: task.facts.sandbox_available,
            snapshot_available: task.facts.snapshot_available,
            execution_pause_reason: TaskExecutionPauseReason::AwaitingOperator,
            snapshot_path: task.facts.snapshot_path.clone().unwrap_or_default(),
        });
        let result = self.service.record(&task.id, &events).await;
        match &result {
            Ok(_) => tracing::info!(task_id = %task.id, "delivered a held review request"),
            Err(error) => {
                tracing::warn!(task_id = %task.id, %error, "could not deliver a held review request")
            }
        }
        let _ = self
            .events
            .send(TaskExecutionUpdate::Finished(task.id.clone(), result));
    }

    pub(super) async fn wake_review(
        &self,
        task: &Task,
        deferred: &DeferredReview,
        reason: &str,
        prompt: &str,
    ) -> bool {
        // A turn that is already running does not need waking, and stopping it would
        // lose the work in flight to say what it is about to be told anyway: the news
        // is left where the next turn reads it, the way an operator's message is.
        let is_running = task.facts.execution_status == TaskExecutionStatus::Running;
        let mut events = vec![
            TaskHistoryEvent::ReviewDeferralCleared {
                signal_id: deferred.signal.id.clone(),
                reason: reason.to_owned(),
            },
            // The review never reached the operator, and the agent is being given
            // the work it was asking about. Whatever thread the hold was continuing
            // ends here; the next request opens a new one.
            TaskHistoryEvent::OperatorSignalResolved {
                signal_id: deferred.signal.id.clone(),
                resolved: true,
                by: TaskAskAuthor::Agent,
                resolving_message_id: None,
            },
        ];
        if is_running {
            events.push(TaskHistoryEvent::TaskInputExpressed {
                input: TaskInput {
                    id: uuid::Uuid::new_v4().to_string(),
                    at_ms: now_ms(),
                    author: TaskInputAuthor::Operator {
                        id: task.facts.operator_id.clone().unwrap_or_default(),
                        label: task.facts.operator_label.clone().unwrap_or_default(),
                    },
                    source: TaskInputSource::Notice,
                    body: reason.to_owned(),
                    external_id: None,
                },
            });
        } else {
            events.push(TaskHistoryEvent::ExecutionQueued {
                execution_status: TaskExecutionStatus::Pending,
                wake: Some(prompt.to_owned()),
            });
        }
        match self.service.record(&task.id, &events).await {
            Ok(_) if is_running => {
                tracing::info!(
                    task_id = %task.id,
                    "a linked pull request needs attention while the agent is working; its next turn reads it"
                );
                false
            }
            Ok(_) => {
                tracing::info!(task_id = %task.id, "woke a task because a linked pull request needs attention");
                true
            }
            Err(error) => {
                tracing::warn!(task_id = %task.id, %error, "could not clear a held review request");
                false
            }
        }
    }
}

// Framed once, because the wake this pass would record and the wake the last pass
// recorded have to be the same words for the comparison to mean anything.
fn wake_prompt(news: &str) -> String {
    format!("altitude checked the pull requests linked to this task:\n\n{news}")
}

const FINISHED_BEFORE: &str = "Every pull request linked to this task was already merged or \
closed before this task saw it open, so it is not where this work is. Link the pull request \
this work is in, or ask for review again saying there is none.";

// Whether this task ever observed one of its linked pull requests still open: a merge
// it watched is the work landing, one it only ever saw merged is not its work at all.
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
) -> Vec<TaskHistoryEvent> {
    let woken = unread_messages(task);
    if !woken.is_empty() {
        return woken;
    }
    let observations: Vec<ContributionObservation> = task
        .code_contribution_observations
        .iter()
        .filter(|observation| {
            task.code_contributions
                .iter()
                .any(|contribution| contribution.id == observation.contribution_id)
        })
        .cloned()
        .collect();
    let outlook = ContributionOutlook::of(&observations, now_ms);
    let readiness = if unread {
        ContributionReadiness::Pending
    } else {
        outlook.readiness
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
    if waits_since_a_person(history) > WAKES_BEFORE_THE_OPERATOR {
        return vec![paused(task, TaskExecutionPauseReason::AgentWentQuiet)];
    }
    vec![queued(Some(prompt))]
}

// A message the turn ended without reading is the operator's, and it comes before
// anything the pull requests say: the turn it wakes reads them too.
pub(super) fn unread_messages(task: &Task) -> Vec<TaskHistoryEvent> {
    if task.facts.pending_inputs.is_empty() {
        Vec::new()
    } else {
        vec![queued(None)]
    }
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

// Each stop on the pull requests since a person last said anything is a turn that
// ended waiting on them, so their count is how many wakes the pull requests alone have
// bought. A message from a person is new direction and starts it again.
fn waits_since_a_person(history: &[(i64, TaskHistoryEvent)]) -> usize {
    history
        .iter()
        .rev()
        .take_while(|(_, event)| match event {
            TaskHistoryEvent::TaskInputExpressed { input } => {
                matches!(input.source, TaskInputSource::Notice)
            }
            TaskHistoryEvent::OperatorSignalMessage { author, .. } => {
                *author != TaskAskAuthor::Operator
            }
            _ => true,
        })
        .filter(|(_, event)| {
            matches!(
                event,
                TaskHistoryEvent::ExecutionPaused {
                    execution_pause_reason: TaskExecutionPauseReason::AwaitingReviewChecks,
                    ..
                }
            )
        })
        .count()
}

// The operator is being asked to review work whose pull requests are not ready, and
// the agent's words say the work is finished: what is still outstanding is the
// machine's to say, because only it looked. It says what the provider said rather
// than judging it again, so the two accounts cannot disagree.
fn still_outstanding(task: &Task, outlook: &ContributionOutlook) -> String {
    let said: Vec<String> = outlook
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
        .collect();
    format!(
        "altitude put this task's review in front of the operator with its pull requests as they \
         are: {}. Nothing here is waiting on the agent.",
        if said.is_empty() {
            "never read".to_owned()
        } else {
            said.join("; ")
        }
    )
}

fn who_wrote(comment: &LatestComment) -> String {
    match (&comment.author, comment.is_bot) {
        (Some(author), true) => format!("{author}, a bot"),
        (Some(author), false) => author.clone(),
        (None, true) => "a bot".to_owned(),
        (None, false) => "someone".to_owned(),
    }
}
