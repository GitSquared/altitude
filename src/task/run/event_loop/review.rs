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
            Some(_) if unread => {}
            Some(deferred) => self.resolve_held_review(&task, &deferred, &mine).await,
            None if unread => {}
            None => self.resolve_checks_wait(&task, &mine).await,
        }
    }

    // A turn that ended on its pull requests asked nobody anything, so whatever they
    // say next is the agent's to hear, a settled review included: putting work in
    // front of the operator is the agent's call, made through an ask, not the
    // machine's.
    pub(super) async fn resolve_checks_wait(
        &self,
        task: &Task,
        observations: &[ContributionObservation],
    ) {
        // A wake from here never clears a hold, so a held review must not reach it: its
        // signal would be left held for a task that has moved on.
        debug_assert!(
            task.facts.deferred_review.is_none(),
            "a wait on checks is decided for a task holding no review"
        );
        // A message from the operator can wake the task between the read and here, and
        // that turn sees the pull requests for itself.
        if task.facts.execution_status != TaskExecutionStatus::Paused
            || task.facts.execution_pause_reason
                != Some(TaskExecutionPauseReason::AwaitingReviewChecks)
        {
            return;
        }
        let outlook = ContributionOutlook::of(observations, now_ms());
        let prompt = match outlook.readiness {
            ContributionReadiness::Pending => return,
            ContributionReadiness::NeedsAction => wake_prompt(&news(&outlook.needing_action)),
            ContributionReadiness::Ready => settled_prompt(&news(observations)),
        };
        // The agent was woken with these very words and stopped again without asking
        // for anything. Saying them a second time is the loop this wait exists to
        // break, so the task stops where the operator sees it instead.
        let history = match self.service.events(&task.id).await {
            Ok(history) => history,
            Err(error) => {
                tracing::warn!(task_id = %task.id, %error, "could not read what a waiting task was last told");
                return;
            }
        };
        if last_wake(history.iter().map(|(_, event)| event)) == Some(prompt.as_str()) {
            tracing::info!(
                task_id = %task.id,
                "the agent stopped on news it was already given; handing the task to the operator"
            );
            self.stop_gone_quiet(task).await;
            return;
        }
        let events = [TaskHistoryEvent::ExecutionQueued {
            execution_status: TaskExecutionStatus::Pending,
            wake: Some(prompt),
        }];
        match self.service.record(&task.id, &events).await {
            // The task is queued; admission decides whether the host has room.
            Ok(_) => {
                tracing::info!(task_id = %task.id, "woke a task because its pull requests said something");
                self.admit();
            }
            Err(error) => {
                tracing::warn!(task_id = %task.id, %error, "could not wake a task for its pull requests")
            }
        }
    }

    async fn stop_gone_quiet(&self, task: &Task) {
        let events = [TaskHistoryEvent::ExecutionPaused {
            execution_status: TaskExecutionStatus::Paused,
            sandbox_available: task.facts.sandbox_available,
            snapshot_available: task.facts.snapshot_available,
            execution_pause_reason: TaskExecutionPauseReason::AgentWentQuiet,
            snapshot_path: task.facts.snapshot_path.clone().unwrap_or_default(),
        }];
        let result = self.service.record(&task.id, &events).await;
        if let Err(error) = &result {
            tracing::warn!(task_id = %task.id, %error, "could not stop a task that went quiet");
        }
        let _ = self
            .events
            .send(TaskExecutionUpdate::Finished(task.id.clone(), result));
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
            // review's own cadence decides when it is worth looking again.
            ContributionReadiness::Pending => {}
        }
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
        let mut events = notice_event(
            task,
            &format!(
                "altitude could not read this task's pull requests after \
                 {OBSERVATION_ATTEMPTS} attempts, so it has stopped waiting on them. What the \
                 provider said: {reason}"
            ),
        );
        events.push(TaskHistoryEvent::ExecutionPaused {
            execution_status: TaskExecutionStatus::Paused,
            sandbox_available: task.facts.sandbox_available,
            snapshot_available: task.facts.snapshot_available,
            execution_pause_reason: TaskExecutionPauseReason::AwaitingOperator,
            snapshot_path: task.facts.snapshot_path.clone().unwrap_or_default(),
        });
        let result = self.service.record(&task.id, &events).await;
        if let Err(error) = &result {
            tracing::warn!(task_id = %task.id, %error, "could not hand a task's unreadable pull requests to the operator");
        }
        let _ = self
            .events
            .send(TaskExecutionUpdate::Finished(task.id.clone(), result));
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

// Nothing in these needs fixing, which is news too: the agent stopped to wait for
// them, and only it knows whether the work is finished or has a next step.
fn settled_prompt(news: &str) -> String {
    format!(
        "The pull requests linked to this task have settled and need nothing from you:\n\n{news}"
    )
}

// What the machine last woke the task with, whoever queued it. A wake from the
// operator in between is something new, so it is compared against too.
fn last_wake<'a>(
    history: impl DoubleEndedIterator<Item = &'a TaskHistoryEvent>,
) -> Option<&'a str> {
    history.rev().find_map(|event| match event {
        TaskHistoryEvent::ExecutionQueued {
            wake: Some(wake), ..
        } => Some(wake.as_str()),
        _ => None,
    })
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
        said.join("; ")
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
