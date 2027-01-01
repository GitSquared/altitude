use super::ledger::{Cursor, Delivery, StoredEvent};
use crate::tracker::thread_marker;
use crate::{
    task::{TaskExecutionPauseReason, TaskHistoryEvent, TaskInputSource, Thread, ThreadAuthor},
    tracker::{
        TrackerStatus,
        providers::linear::automation::{AgentActivityContent, CommentSite},
    },
};
use std::time::Instant;

use super::*;

// A resident wakes for every task's progress, not just for changes to its own
// issue. Cache only the polling result; explicit operator actions still verify
// live delegation, and a cold boot always reads the provider itself.
pub(super) struct DelegationPoll {
    issue_id: String,
    report_created_at_ms: i64,
    pub(super) retry_at: Instant,
    allows_report: bool,
}

fn earlier(current: &mut Option<Instant>, at: Instant) {
    *current = Some(current.map_or(at, |held| held.min(at)));
}

impl RemoteTracker {
    pub(super) fn enqueue(&self, key: String, event: StoredEvent) -> Result<bool, String> {
        let now = now_ms();
        let is_new = self.mutate(|ledger| {
            ledger.prune(now);
            if ledger.deliveries.iter().any(|delivery| delivery.key == key) {
                return false;
            }
            ledger.deliveries.push(Delivery {
                key: key.clone(),
                received_at_ms: now,
                next_attempt_at_ms: now,
                done: false,
                failures: 0,
                event,
            });
            true
        })?;
        if is_new {
            self.notify.notify_one();
        }
        Ok(is_new)
    }

    pub(super) fn pending(&self) -> Vec<Delivery> {
        self.lock()
            .map(|ledger| {
                ledger
                    .deliveries
                    .iter()
                    .filter(|delivery| !delivery.done)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(super) fn complete_delivery(&self, key: &str) -> Result<(), String> {
        self.mutate(|ledger| {
            if let Some(delivery) = ledger.deliveries.iter_mut().find(|d| d.key == key) {
                delivery.done = true;
            }
            ledger.prune(now_ms());
        })
    }

    pub(super) fn defer_delivery(&self, key: &str) -> Result<Option<Duration>, String> {
        let now = now_ms();
        self.mutate(|ledger| {
            ledger
                .deliveries
                .iter_mut()
                .find(|d| d.key == key)
                .and_then(|delivery| delivery.record_failure(now))
        })
    }

    pub(super) async fn process_deliveries(&self, host: &dyn DelegatedWork) -> Option<Instant> {
        let mut retry = None;
        for delivery in self.pending() {
            if delivery.next_attempt_at_ms > now_ms() {
                let at = Instant::now()
                    + Duration::from_millis((delivery.next_attempt_at_ms - now_ms()) as u64);
                retry = Some(retry.map_or(at, |held: Instant| held.min(at)));
                continue;
            }
            match self.apply_delivery(&delivery.event, host).await {
                Ok(()) => {
                    // Said out loud so a delivery has a beginning and an end in the
                    // log: what it did is the lines between them, and one that did
                    // nothing is the thing that otherwise reads as a hang.
                    tracing::info!(delivery = %delivery.key, "a Linear delivery was answered");
                    if let Err(error) = self.complete_delivery(&delivery.key) {
                        tracing::error!(delivery = %delivery.key, %error, "could not record a completed Linear delivery; it stays queued");
                    }
                }
                Err(error) => match self.defer_delivery(&delivery.key) {
                    Ok(Some(wait)) => {
                        tracing::warn!(delivery = %delivery.key, %error, retry_in_s = wait.as_secs(), "a Linear delivery will be retried");
                        let at = Instant::now() + wait;
                        retry = Some(retry.map_or(at, |held: Instant| held.min(at)));
                    }
                    Ok(None) => {
                        tracing::error!(delivery = %delivery.key, %error, "a Linear delivery failed every attempt and is dropped");
                    }
                    Err(persist_error) => {
                        tracing::error!(delivery = %delivery.key, %error, %persist_error, "could not record a failed Linear delivery");
                        let at = Instant::now() + RETRY_CEILING;
                        retry = Some(retry.map_or(at, |held: Instant| held.min(at)));
                    }
                },
            }
        }
        retry
    }

    pub(super) async fn apply_delivery(
        &self,
        event: &StoredEvent,
        host: &dyn DelegatedWork,
    ) -> Result<(), String> {
        match event {
            StoredEvent::Session(session) => {
                if session.is_stop() {
                    return self.stop_for_terminated_session(session, host).await;
                }
                match session.action.as_str() {
                    "created" => self.delegate_new_session(session, host).await,
                    "prompted" => self.answer_prompt(session, host).await,
                    _ => Ok(()),
                }
            }
            StoredEvent::IssueStateChanged(change) => {
                self.follow_issue_state(
                    &change.issue_id,
                    &change.state_id,
                    &change.actor_id,
                    change.occurred_at_ms,
                    host,
                )
                .await
            }
            StoredEvent::Comment(comment) => self.answer_comment(comment, host).await,
            StoredEvent::CommentResolved(resolution) => {
                self.answer_thread_resolution(resolution, host).await
            }
            StoredEvent::Reaction(reaction) => self.answer_reaction(reaction, host).await,
        }
    }

    pub(super) async fn reopen_closed_thread(
        &self,
        task_id: &str,
        site: &CommentSite,
        host: &dyn DelegatedWork,
    ) {
        let root = site.root_comment_id.as_str();
        let Ok(threads) = host.threads(task_id.to_owned()).await else {
            return;
        };
        let Some(thread) = threads
            .iter()
            .find(|thread| thread.is_resolved() && thread_marker(task_id, &thread.id) == root)
        else {
            return;
        };
        if let Err(error) = host
            .reopen_thread(task_id.to_owned(), thread.id.clone())
            .await
        {
            tracing::warn!(task = task_id, thread = %thread.id, %error, "could not reopen a closed thread");
            return;
        }
        tracing::info!(
            task = task_id,
            thread = %thread.id,
            "a reply reopened a closed thread"
        );
    }

    pub(super) fn refused_event(
        &self,
        report: &Cursor,
        index: usize,
        error: String,
    ) -> Result<(), String> {
        let attempts = if report.failed_at == Some(index) {
            report.failed_attempts + 1
        } else {
            1
        };
        if attempts < EVENT_ATTEMPTS {
            self.mutate(|ledger| {
                if let Some(held) = ledger
                    .cursors
                    .iter_mut()
                    .find(|held| held.task_id == report.task_id)
                {
                    held.failed_at = Some(index);
                    held.failed_attempts = attempts;
                }
            })?;
            return Err(error);
        }
        tracing::warn!(
            task = %report.task_id,
            index,
            %error,
            "skipping an event the tracker kept refusing"
        );
        self.mutate(|ledger| {
            if let Some(held) = ledger
                .cursors
                .iter_mut()
                .find(|held| held.task_id == report.task_id)
            {
                held.failed_at = None;
                held.failed_attempts = 0;
            }
        })?;
        self.advance_cursor(&report.task_id, index + 1)
    }

    pub(super) async fn report_event(
        &self,
        host: &dyn DelegatedWork,
        report: &Cursor,
        events: &[(i64, TaskHistoryEvent)],
        index: usize,
        threads: &[Thread],
        status: &mut Option<TrackerStatus>,
    ) -> Result<Option<()>, String> {
        let (_, event) = &events[index];
        match event {
            TaskHistoryEvent::AgentModelObserved { .. } => {
                if let Some(session) = report.session.as_deref()
                    && let Ok(Some(session_agent)) =
                        host.session_agent(report.task_id.clone()).await
                    && let Err(error) = self
                        .summarise_session(session, &report.tracker_user_id, Some(&session_agent))
                        .await
                {
                    tracing::warn!(task = %report.task_id, %error, "could not update the session model label");
                }
            }
            // A pause is why the session stops looking like it is thinking. The
            // tracker shows the last thing told to it, and a machine that
            // restarted or an agent waiting on a reply used to leave it saying
            // "working" forever.
            TaskHistoryEvent::ExecutionPaused {
                execution_pause_reason,
                ..
            } => {
                // Only the latest run's ending: the activity is one line, and it is
                // that run's.
                if is_latest_run(events, index) {
                    self.hold_last_words(host, report).await;
                }
                let id = stable_id(&format!("{}-{index}", report.task_id), "paused");
                // Per pause, not per task: a thread that says nothing the second time
                // it waits is a thread the operator thinks is still thinking.
                let asking = if waits_on_a_person(execution_pause_reason) {
                    events[..=index]
                        .iter()
                        .rev()
                        .find_map(|(_, event)| match event {
                            TaskHistoryEvent::ThreadOpened { thread }
                                if open_in(threads, &thread.id) =>
                            {
                                Some(thread.kind)
                            }
                            _ => None,
                        })
                } else {
                    None
                };
                // In a discussion the ask is already the agent's last comment, and
                // what it said after asking is the same thing again in a second one.
                if report.discussion.is_some() && asking.is_some() {
                    self.forget_held_message(report);
                }
                let content = if waits_on_a_person(execution_pause_reason) {
                    let operator = self.operator_name(&report.tracker_user_id);
                    // The last thing a run says is the handoff, and it is said to a
                    // person: it is what leaves the session waiting on them rather than
                    // ticking as if the work were still going on.
                    AgentActivityContent::Response {
                        body: pause_message(execution_pause_reason, &operator, asking),
                    }
                } else if pause_keeps_working(execution_pause_reason) {
                    // A thought, so the session still reads as working: the agent's turn
                    // comes back when the checks settle. The keepalive breaks the quiet
                    // before Linear calls it stale, and a session it does call stale
                    // still takes the next line.
                    AgentActivityContent::Thought {
                        body: execution_pause_reason.notice().to_owned(),
                    }
                } else {
                    AgentActivityContent::Response {
                        body: execution_pause_reason.notice().to_owned(),
                    }
                };
                self.say_system(report, &id, content)
                    .await
                    .map_err(|error| error.to_string())?;
                // A review the operator has not accepted is work waiting on them, and
                // the issue said In Progress because the run that just ended put it
                // there. Leaving it says the agent is still busy when the only thing
                // busy is the operator's attention.
                if asking == Some(ThreadKind::ReadyForReview) && !self.is_report_settled(report) {
                    *status = Some(TrackerStatus::InReview);
                }
            }
            // A task that stopped is not a task that is working. The thread the
            // failure raised carries the detail; this is what stops the session
            // claiming the agent is still busy, which is what it looked like while
            // the machine had already given up.
            TaskHistoryEvent::ExecutionFailed {
                execution_status,
                error,
            } => {
                if is_latest_run(events, index) {
                    self.hold_last_words(host, report).await;
                }
                self.say_system(
                    report,
                    &stable_id(&format!("{}-{index}", report.task_id), "failed"),
                    AgentActivityContent::Error {
                        body: failure_notice(error, execution_status),
                    },
                )
                .await
                .map_err(|error| error.to_string())?;
            }
            // What reached the agent is said as it happened: whose words, or which pull
            // requests moved, and whether the agent was handed them or woken for them.
            // A notice is the machine explaining itself to the agent and is not news here.
            TaskHistoryEvent::Steer { cue } | TaskHistoryEvent::Wake { cue } => {
                let woke = matches!(events[index].1, TaskHistoryEvent::Wake { .. });
                let agent = host
                    .session_agent(report.task_id.clone())
                    .await
                    .ok()
                    .flatten();
                let agent = agent
                    .as_deref()
                    .map(str::trim)
                    .filter(|agent| !agent.is_empty())
                    .map(agent_name)
                    .unwrap_or_else(|| "the agent".to_owned());
                let nudged = events[..index]
                    .iter()
                    .rev()
                    .find_map(|(_, event)| match event {
                        TaskHistoryEvent::PullRequestsShown { is_nudge, .. } => Some(*is_nudge),
                        _ => None,
                    })
                    == Some(true);
                let body = match (cue.input().map(|input| &input.source), woke) {
                    (Some(TaskInputSource::Notice | TaskInputSource::TaskCreated), _) => None,
                    (Some(TaskInputSource::PullRequests { references }), _) if nudged => {
                        Some(format!(
                            "altitude saw nothing happen on {} and checked in with {agent}",
                            pull_requests_named(references)
                        ))
                    }
                    (Some(TaskInputSource::PullRequests { references }), woke) => Some(format!(
                        "altitude detected new activity on {} and {} {agent}",
                        pull_requests_named(references),
                        if woke { "woke" } else { "notified" }
                    )),
                    (Some(TaskInputSource::Reaction), _) => {
                        Some(format!("altitude forwarded a message reaction to {agent}"))
                    }
                    (_, true) => Some(wake_notice(events, index).to_owned()),
                    (_, false) => Some(format!("altitude forwarded a new message to {agent}")),
                };
                if let Some(body) = body {
                    self.say_system(
                        report,
                        &stable_id(
                            &format!("{}-{index}", report.task_id),
                            if woke { "woken" } else { "steered" },
                        ),
                        AgentActivityContent::Thought { body },
                    )
                    .await
                    .map_err(|error| error.to_string())?;
                }
            }
            TaskHistoryEvent::PlanUpdated { steps } => {
                self.set_plan(report, steps)
                    .await
                    .map_err(|error| error.to_string())?;
            }
            TaskHistoryEvent::TurnStarted { turn_id, .. } => {
                let previous_run = events[..index]
                    .iter()
                    .rposition(|(_, event)| matches!(event, TaskHistoryEvent::TurnStarted { .. }));
                match previous_run {
                    // The session's first run, and the one activity that replaces
                    // whatever was said while the task waited: a queue notice is
                    // ephemeral, so it stays on screen until something else is said.
                    None => {
                        let agent = host
                            .session_agent(report.task_id.clone())
                            .await
                            .ok()
                            .flatten();
                        let operator = self.name_for_user(&report.tracker_user_id);
                        self.say_system(
                            report,
                            &stable_id(&report.task_id, "picked-up"),
                            AgentActivityContent::Thought {
                                body: picking_up(operator.as_deref(), agent.as_deref()),
                            },
                        )
                        .await
                        .map_err(|error| error.to_string())?;
                    }
                    // A run answers the reply that arrived after the last one. A message
                    // from before that has already been answered, and saying so again on
                    // every later run repeats a line the operator has already read.
                    Some(previous_run)
                        if events[previous_run + 1..index].iter().any(|(_, event)| {
                            matches!(
                                event,
                                TaskHistoryEvent::ThreadMessagePosted {
                                    author: ThreadAuthor::Operator,
                                    ..
                                }
                            )
                        }) =>
                    {
                        self.say_system(
                            report,
                            &stable_id(&report.task_id, turn_id),
                            AgentActivityContent::Thought {
                                body: format!(
                                    "altitude read {}'s reply and is continuing the task.",
                                    self.operator_name(&report.tracker_user_id)
                                ),
                            },
                        )
                        .await
                        .map_err(|error| error.to_string())?;
                    }
                    Some(_) => {}
                }
                *status = Some(TrackerStatus::InProgress);
            }
            // What the agent says in a thread belongs to the thread. Until this, a reply
            // lived only in the task's history: whoever read the issue saw the question
            // and never the answer.
            TaskHistoryEvent::ThreadMessagePosted {
                thread_id,
                author: ThreadAuthor::Agent,
                body,
                ..
            } => {
                self.post_thread_reply(report, thread_id, body).await;
            }
            TaskHistoryEvent::ThreadOpened { thread } => {
                if open_in(threads, &thread.id) {
                    let pull_requests = pull_request_details(&events[..=index]);
                    if let Some(published) = self
                        .publish_thread(
                            report,
                            &thread.id,
                            thread.kind,
                            &thread.title,
                            &thread.body,
                            &pull_requests,
                        )
                        .await?
                    {
                        *status = Some(published);
                    }
                }
            }
            TaskHistoryEvent::ThreadResolved {
                thread_id,
                resolving_message_id,
                ..
            } => {
                let settled = threads
                    .iter()
                    .find(|thread| &thread.id == thread_id)
                    .and_then(|thread| {
                        resolving_message_id
                            .as_deref()
                            .and_then(|id| thread.messages.iter().find(|message| message.id == id))
                    });
                self.follow_comment_thread(report, thread_id, true, settled)
                    .await;
                // Answering a question puts the work back in progress: the issue
                // said In Review while the task was waiting, and it is not waiting
                // any more. An issue whose ending was already written is left as
                // the operator left it.
                if !self.is_report_settled(report) {
                    *status = Some(TrackerStatus::InProgress);
                }
            }
            TaskHistoryEvent::ThreadReopened { thread_id, .. } => {
                // Reopening a thread says the question is live again, so the
                // tracker shows it open and the issue is waiting on the operator.
                self.follow_comment_thread(report, thread_id, false, None)
                    .await;
                if !self.is_report_settled(report) {
                    *status = Some(TrackerStatus::InReview);
                }
            }
            TaskHistoryEvent::ReviewAccepted { thread_id } => {
                self.follow_comment_thread(report, thread_id, true, None)
                    .await;
                self.finish_accepted(host, report, &events[..=index])
                    .await?;
                return Ok(Some(()));
            }
            TaskHistoryEvent::TaskCompleted { .. } => {
                self.resolve_thread_comments(report, &events[..=index])
                    .await;
                self.finish_accepted(host, report, &events[..=index])
                    .await?;
                return Ok(Some(()));
            }
            _ => {}
        }
        Ok(None)
    }

    pub(super) async fn sync_report(
        &self,
        host: &dyn DelegatedWork,
        report: &Cursor,
    ) -> Result<(), String> {
        let events = host.events(report.task_id.clone()).await?;
        // A cursor past the end means the history it counted is gone, which is not a
        // reason to replay from the beginning: a replay re-writes statuses and
        // re-resolves threads the operator has since touched themselves.
        if report.reported_events > events.len() {
            self.advance_cursor(&report.task_id, events.len())?;
            return Ok(());
        }
        // What the task is waiting on, read once: publishing an ask and repairing
        // one that never landed both need the same list.
        let threads = host.threads(report.task_id.clone()).await?;
        // A report says what happens from when it existed. A task can be older than
        // the report watching it — adopted after a restart, or moved here — and the
        // turn it took before then is not news now: replaying it says this week what
        // was said last week, in the same thread the operator is reading.
        let watched_from = events
            .iter()
            .position(|(recorded_at_ms, _)| *recorded_at_ms > report.created_at_ms)
            .unwrap_or(events.len());
        let start = report.reported_events.max(watched_from);
        // A task founded for this report is the only thing its unwatched history can
        // hold; anything more means this machine adopted a task that was already
        // going, and the only thing to say about it is where it stands now.
        let founded_only = events[..start].iter().all(|(_, event)| {
            matches!(
                event,
                TaskHistoryEvent::IntentExpressed { .. }
                    | TaskHistoryEvent::TrackerIssueBound { .. }
                    | TaskHistoryEvent::TrackerDiscussionBound { .. }
                    | TaskHistoryEvent::TaskTitleSet { .. }
            )
        });
        let projecting = report.reported_events == 0 && !founded_only;
        let mut status = None;
        for index in start..events.len() {
            let outcome = self
                .report_event(host, report, &events, index, &threads, &mut status)
                .await;
            match outcome {
                Ok(Some(done)) => return Ok(done),
                Ok(None) => {}
                Err(error) => return self.refused_event(report, index, error),
            }
            self.advance_cursor(&report.task_id, index + 1)?;
        }
        // One write for the whole pass: a status per event made the issue flicker
        // through every state a batch passed through before settling on the last.
        if let Some(status) = status {
            self.write_status(host, report, status).await?;
        }
        if projecting {
            self.project_state(host, report, &events, &threads).await?;
            self.advance_cursor(&report.task_id, events.len())?;
        }
        self.ensure_asks_said(host, report, &threads, &events)
            .await?;
        Ok(())
    }

    pub(super) fn unhook_held(&self, report: &Cursor) -> Result<bool, String> {
        let now = now_ms();
        let mut held_for = None;
        self.mutate(|ledger| {
            if let Some(held) = ledger
                .cursors
                .iter_mut()
                .find(|held| held.task_id == report.task_id)
            {
                let at = *held.unhooked_at.get_or_insert(now);
                held_for = Some(now - at);
            }
        })?;
        Ok(held_for.is_some_and(|held_for| held_for >= UNHOOK_GRACE_MS))
    }

    pub(super) fn clear_unhook(&self, report: &Cursor) -> Result<(), String> {
        if report.unhooked_at.is_none() {
            return Ok(());
        }
        self.mutate(|ledger| {
            if let Some(held) = ledger
                .cursors
                .iter_mut()
                .find(|held| held.task_id == report.task_id)
            {
                held.unhooked_at = None;
            }
        })
    }

    pub(super) async fn unhook(&self, host: &dyn DelegatedWork, report: &Cursor) {
        if host
            .stop(
                report.task_id.clone(),
                TaskExecutionPauseReason::DelegationWithdrawn,
            )
            .await
            .is_err()
        {
            return;
        }
        self.hold_last_words(host, report).await;
        if let Err(error) = self
            .say_system(
                report,
                &stable_id(&report.task_id, "unhooked"),
                AgentActivityContent::Response {
                    body: TaskExecutionPauseReason::DelegationWithdrawn
                        .notice()
                        .to_owned(),
                },
            )
            .await
            // A session Linear no longer has takes no goodbye, and waiting to say
            // one there kept the report open, trying again on every pass.
            && !is_absence(&error.to_string())
        {
            tracing::warn!(task = %report.task_id, %error, "could not say why a task was unhooked");
            return;
        }
        if let Err(error) = self.finish_report(report) {
            tracing::warn!(task = %report.task_id, %error, "could not close an unhooked report");
        }
    }

    async fn poll_delegation(
        &self,
        host: &dyn DelegatedWork,
        report: &Cursor,
        issue_id: &str,
    ) -> (bool, Instant) {
        let now = Instant::now();
        if let Some(cached) = self.delegation_polls.lock().ok().and_then(|polls| {
            polls
                .get(&report.task_id)
                .filter(|poll| {
                    poll.issue_id == issue_id
                        && poll.report_created_at_ms == report.created_at_ms
                        && poll.retry_at > now
                })
                .map(|poll| (poll.allows_report, poll.retry_at))
        }) {
            return cached;
        }
        let allows_report = match self.config.automation.issue_delegation(issue_id).await {
            Ok(delegation)
                if delegation.delegate_id.as_deref()
                    == Some(self.config.automation.app_user_id()) =>
            {
                match self.clear_unhook(report) {
                    Ok(()) => true,
                    Err(error) => {
                        tracing::warn!(task = %report.task_id, %error, "could not clear a lapsed delegation");
                        false
                    }
                }
            }
            Ok(_) => {
                // Only a fresh provider observation can confirm a withdrawal.
                match self.unhook_held(report) {
                    Ok(true) => self.unhook(host, report).await,
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(task = %report.task_id, %error, "could not record a lapsed delegation")
                    }
                }
                false
            }
            Err(error) => {
                tracing::warn!(issue = %issue_id, %error, "could not read the issue's delegation");
                false
            }
        };
        let retry_at = Instant::now() + DELEGATION_POLL_INTERVAL;
        if let Ok(mut polls) = self.delegation_polls.lock() {
            polls.insert(
                report.task_id.clone(),
                DelegationPoll {
                    issue_id: issue_id.to_owned(),
                    report_created_at_ms: report.created_at_ms,
                    retry_at,
                    allows_report,
                },
            );
        }
        (allows_report, retry_at)
    }

    pub(super) async fn poll_reports(&self, host: &dyn DelegatedWork) -> Option<Instant> {
        let mut retry = None;
        let reports: Vec<_> = self
            .cursors()
            .into_iter()
            .filter(|report| !report.finished)
            .collect();
        if let Ok(mut polls) = self.delegation_polls.lock() {
            polls.retain(|task, _| reports.iter().any(|report| &report.task_id == task));
        }
        for report in reports {
            // A task the operator removed is no longer work: stop writing about
            // it rather than reporting a history that will never advance. A task
            // that left because it moved elsewhere still gets one goodbye, and
            // neither ending stops the work or marks the issue Done.
            match host.is_kept(report.task_id.clone()).await {
                Ok(true) => {}
                Ok(false) => {
                    let moved = host
                        .events(report.task_id.clone())
                        .await
                        .unwrap_or_default()
                        .iter()
                        .any(|(_, event)| {
                            matches!(event, TaskHistoryEvent::TransferCommitted { .. })
                        });
                    let outcome = if moved {
                        self.finish_transferred(&report).await
                    } else {
                        self.finish_report(&report)
                    };
                    if let Err(error) = outcome {
                        tracing::warn!(task = %report.task_id, %error, "could not drop a removed task's report");
                    }
                    continue;
                }
                Err(error) => {
                    tracing::warn!(task = %report.task_id, %error, "could not tell whether a task is still here");
                    continue;
                }
            }
            // Whether this work came from a delegation is a fact about the task, not
            // a second record beside it: a delegation's work ends when the issue
            // stops being delegated, and a client's own work does not. Not compared
            // with the report's session: a report moves to a new session when the old
            // one can take nothing more, and the comparison then stopped this check
            // for good, so an issue taken back from altitude kept its task running.
            let delegated = host
                .delegation_of(report.task_id.clone())
                .await
                .ok()
                .flatten()
                .is_some();
            if report.discussion.is_some() {
                match self.follow_discussion(&report, host).await {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(error) => {
                        tracing::warn!(task = %report.task_id, %error, "could not follow the discussion a task was asked in");
                    }
                }
            }
            if delegated && let Some(issue_id) = report.issue_id.as_deref() {
                let (allowed, retry_at) = self.poll_delegation(host, &report, issue_id).await;
                if !allowed {
                    if self
                        .report_for_task(&report.task_id)
                        .is_some_and(|held| !held.finished)
                    {
                        earlier(&mut retry, retry_at);
                    }
                    continue;
                }
            }
            if let Err(error) = self.sync_report(host, &report).await {
                tracing::warn!(task = %report.task_id, %error, "task updates remain queued");
                earlier(&mut retry, Instant::now() + RETRY);
            }
        }
        retry
    }
}

fn pull_requests_named(references: &[String]) -> String {
    match references {
        [] => "its pull requests".to_owned(),
        [one] => format!("PR {one}"),
        many => format!("PRs {}", many.join(", ")),
    }
}

fn is_latest_run(events: &[(i64, TaskHistoryEvent)], index: usize) -> bool {
    !events[index + 1..]
        .iter()
        .any(|(_, event)| matches!(event, TaskHistoryEvent::TurnStarted { .. }))
}

fn wake_notice(events: &[(i64, TaskHistoryEvent)], index: usize) -> &'static str {
    let kept = events[..index].iter().any(|(_, event)| match event {
        TaskHistoryEvent::CapsuleSaved { has_capsule, .. }
        | TaskHistoryEvent::ExecutionPaused { has_capsule, .. } => *has_capsule,
        _ => false,
    });
    let ran = events[..index]
        .iter()
        .any(|(_, event)| matches!(event, TaskHistoryEvent::TurnStarted { .. }));
    match (kept, ran) {
        (true, _) => "altitude is resuming this task from its saved workspace",
        (false, true) => "altitude is starting this task again from the project's repository",
        (false, false) => "altitude is retrying this task's setup",
    }
}
