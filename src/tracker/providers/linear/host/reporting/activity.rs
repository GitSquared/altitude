use super::super::ledger::{Discussion, HeldMessage};
use super::*;
use crate::agent::Activity;

impl RemoteTracker {
    // A write that fails is not a session that has ended: the line is only recorded once
    // Linear has it, so the next pass says the same thing in the same thread. What is
    // left is asking on the way up whether a session a previous run left behind can still
    // receive, which `verify_sessions` does.
    async fn write_activity(
        &self,
        report: &Cursor,
        activity_id: &str,
        content: AgentActivityContent,
    ) -> Result<(), TrackerError> {
        match (&report.session, &report.discussion) {
            (Some(session), _) => {
                self.config
                    .automation
                    .create_activity(session, activity_id, content)
                    .await?
            }
            (None, Some(discussion)) => {
                self.reply_in_discussion(discussion, activity_id, content)
                    .await?
            }
            (None, None) => return Ok(()),
        }
        self.stamp_session_write(report);
        Ok(())
    }

    // Every reply in a discussion notifies the people in it, so a discussion is told
    // what there is to read — a turn's ending, an ask, a failure — and not what the
    // agent is thinking on the way: a session shows that as a status that the next
    // line replaces, and a comment cannot be replaced.
    async fn reply_in_discussion(
        &self,
        discussion: &Discussion,
        activity_id: &str,
        content: AgentActivityContent,
    ) -> Result<(), TrackerError> {
        let body = match content {
            AgentActivityContent::Thought { .. } => return Ok(()),
            AgentActivityContent::Response { body } | AgentActivityContent::Error { body } => body,
        };
        self.config
            .automation
            .comment_reply(
                None,
                Some(&discussion.document_content_id),
                &discussion.root_comment_id,
                &body,
                activity_id,
            )
            .await
    }

    // Every line written through a report says the session is not quiet, so the
    // keepalive counts from here and never has to know who spoke last.
    fn stamp_session_write(&self, report: &Cursor) {
        if let Err(error) = self.record_session_write(&report.task_id) {
            tracing::warn!(task = %report.task_id, %error, "could not record when a session was written");
        }
    }

    // A response ends the turn, and it is the one line of the turn Linear leaves expanded,
    // so it carries the agent's held message above altitude's line instead of folding it
    // away. Any other line would replace the live one and put the agent's words after
    // it, so they are said first.
    pub(in crate::tracker::providers::linear::host) async fn say_system(
        &self,
        report: &Cursor,
        activity_id: &str,
        content: AgentActivityContent,
    ) -> Result<(), TrackerError> {
        if report.session.is_none() {
            return self
                .say_system_in_discussion(report, activity_id, content)
                .await;
        }
        let Some(held) = self.held_message(&report.task_id) else {
            return self
                .write_activity(report, activity_id, content.system())
                .await;
        };
        match content {
            AgentActivityContent::Response { body } => {
                let body = turn_ending_body(&held.text, &body);
                self.write_activity(report, activity_id, AgentActivityContent::Response { body })
                    .await?;
                self.forget_held_message(report);
            }
            content => {
                self.say_held_message(report, &held).await?;
                self.write_activity(report, activity_id, content.system())
                    .await?;
            }
        }
        Ok(())
    }

    // A discussion hears from the agent, not from altitude: where the task stands is
    // what a session shows and a reply cannot. A line that ends a turn brings the
    // agent's last words with it, and says nothing of its own; only a failure is
    // altitude's to say there.
    async fn say_system_in_discussion(
        &self,
        report: &Cursor,
        activity_id: &str,
        content: AgentActivityContent,
    ) -> Result<(), TrackerError> {
        match content {
            AgentActivityContent::Error { .. } => {
                self.write_activity(report, activity_id, content.system())
                    .await
            }
            AgentActivityContent::Thought { .. } => Ok(()),
            AgentActivityContent::Response { .. } => {
                let Some(held) = self.held_message(&report.task_id) else {
                    return Ok(());
                };
                self.write_activity(
                    report,
                    &stable_id(&held.activity_id, "said"),
                    AgentActivityContent::Response { body: held.text },
                )
                .await?;
                self.forget_held_message(report);
                Ok(())
            }
        }
    }

    // Named from the held message's own id rather than this process's start, so a
    // restart between saying it and recording that it was said says it once.
    async fn say_held_message(
        &self,
        report: &Cursor,
        held: &HeldMessage,
    ) -> Result<(), TrackerError> {
        self.say_agent_continuing(
            report,
            &stable_id(&held.activity_id, "said"),
            held.text.clone(),
        )
        .await?;
        self.forget_held_message(report);
        Ok(())
    }

    pub(in crate::tracker::providers::linear::host) fn forget_held_message(&self, report: &Cursor) {
        if let Err(error) = self.forget_held(&report.task_id) {
            tracing::warn!(task = %report.task_id, %error, "could not record that a held message was said");
        }
    }

    pub(in crate::tracker::providers::linear::host) async fn say_agent(
        &self,
        report: &Cursor,
        activity_id: &str,
        content: AgentActivityContent,
    ) -> Result<(), TrackerError> {
        self.write_activity(report, activity_id, content).await
    }

    pub(in crate::tracker::providers::linear::host) async fn say_system_ephemerally(
        &self,
        report: &Cursor,
        activity_id: &str,
        body: String,
    ) -> Result<(), TrackerError> {
        self.write_ephemeral(report, activity_id, brand::mark(body))
            .await
    }

    pub(in crate::tracker::providers::linear::host) async fn say_agent_ephemerally(
        &self,
        report: &Cursor,
        activity_id: &str,
        body: String,
    ) -> Result<(), TrackerError> {
        self.write_ephemeral(report, activity_id, body).await
    }

    async fn write_ephemeral(
        &self,
        report: &Cursor,
        activity_id: &str,
        body: String,
    ) -> Result<(), TrackerError> {
        let Some(session) = report.session.as_deref() else {
            return Ok(());
        };
        self.config
            .automation
            .create_ephemeral_thought(session, activity_id, body)
            .await?;
        self.stamp_session_write(report);
        Ok(())
    }

    async fn say_agent_continuing(
        &self,
        report: &Cursor,
        activity_id: &str,
        body: String,
    ) -> Result<(), TrackerError> {
        let Some(session) = report.session.as_deref() else {
            return Ok(());
        };
        self.config
            .automation
            .create_continuing_response(session, activity_id, body)
            .await?;
        self.stamp_session_write(report);
        Ok(())
    }

    // The paths that write into a session before a report exists still sign the
    // machine's words; they just have no report to mark broken if the write fails.
    pub(in crate::tracker::providers::linear::host) async fn create_system_activity(
        &self,
        session_id: &str,
        activity_id: &str,
        content: AgentActivityContent,
    ) -> Result<(), TrackerError> {
        self.config
            .automation
            .create_activity(session_id, activity_id, content.system())
            .await
    }

    pub(in crate::tracker::providers::linear::host) async fn set_plan(
        &self,
        report: &Cursor,
        steps: &[TaskPlanStep],
    ) -> Result<(), TrackerError> {
        let Some(session) = report.session.as_deref() else {
            return Ok(());
        };
        self.config
            .automation
            .update_session_plan(session, steps)
            .await
    }

    // What the agent says and what it is thinking both go to the session as they happen:
    // the operator watching the issue should not have to take the task over to find out
    // whether it is still working. They are different things and they are published
    // differently — what it says is part of the transcript, and what it is thinking is
    // the state it is in, replaced by the next thing this machine says.
    pub(in crate::tracker::providers::linear::host) async fn report_activity(
        &self,
        host: &dyn DelegatedWork,
    ) {
        let bound = match host.bound_tasks().await {
            Ok(bound) => bound,
            Err(error) => {
                tracing::debug!(%error, "could not read bound tasks to report activity");
                return;
            }
        };
        for task in bound {
            let activity = match host.current_activity(task.task_id.clone()).await {
                Ok(Some(activity)) if !activity.text.trim().is_empty() => activity,
                _ => continue,
            };
            let Some(report) = self.report_for_task(&task.task_id) else {
                continue;
            };
            // Said already, and asking the history below for every task that is not
            // working would read it on every pass for nothing.
            if self.activity_state(&task.task_id).1.as_deref() == Some(activity.text.as_str()) {
                continue;
            }
            // A run's last words reach its activity before its ending reaches its
            // history, so a pass can read them after the run stopped and before the
            // ending is reported. They are not late then: the ending is still to be
            // written, and it is the line that carries them.
            let is_turn_open = still_working_line(&task.status, task.pause_reason.as_ref())
                .is_some()
                || self.has_unreported_ending(host, &report).await;
            self.follow_activity(&report, activity, is_turn_open).await;
        }
    }

    // The ending a pass reports is written after its run's last words were read, which
    // is what keeps them from arriving a pass later as a second ending.
    pub(in crate::tracker::providers::linear::host) async fn hold_last_words(
        &self,
        host: &dyn DelegatedWork,
        report: &Cursor,
    ) {
        if let Ok(Some(activity)) = host.current_activity(report.task_id.clone()).await
            && matches!(activity.kind, ActivityKind::Speech | ActivityKind::Remote)
            && !activity.text.trim().is_empty()
        {
            self.follow_activity(report, activity, true).await;
        }
    }

    async fn has_unreported_ending(&self, host: &dyn DelegatedWork, report: &Cursor) -> bool {
        if report.finished {
            return false;
        }
        host.events(report.task_id.clone())
            .await
            .is_ok_and(|events| {
                events
                    .iter()
                    .skip(report.reported_events)
                    .filter(|(recorded_at_ms, _)| *recorded_at_ms > report.created_at_ms)
                    .any(|(_, event)| ends_a_run(event))
            })
    }

    async fn follow_activity(&self, report: &Cursor, activity: Activity, is_turn_open: bool) {
        // The count and the last line are the report's own bookkeeping rather than
        // this process's: naming an activity from a counter kept in memory meant a
        // restart reused ids Linear already had, and every publish after it was
        // accepted as a duplicate of something nobody could see.
        let (said, last_line) = self.activity_state(&report.task_id);
        if last_line.as_deref() == Some(activity.text.as_str()) {
            return;
        }
        let published = said.saturating_add(1);
        let activity_id = stable_id(
            &report.task_id,
            &format!("activity-{}:{published}", self.started_at_ms),
        );
        let body = activity.text.clone();
        let published_activity = match publication(activity.kind, is_turn_open) {
            Publication::EphemeralThought => {
                self.say_agent_ephemerally(report, &activity_id, body).await
            }
            Publication::SystemThought => {
                self.say_system(report, &activity_id, AgentActivityContent::Thought { body })
                    .await
            }
            Publication::Held => {
                if let Err(error) = self.hold(report, activity_id, published, body).await {
                    tracing::debug!(task = %report.task_id, %error, "could not hold what an agent said");
                }
                return;
            }
            Publication::Response => {
                self.say_agent(
                    report,
                    &activity_id,
                    AgentActivityContent::Response { body },
                )
                .await
            }
        };
        if let Err(error) = published_activity {
            tracing::debug!(task = %report.task_id, %error, "could not say what an agent is doing");
            return;
        }
        if let Err(error) = self.record_activity(&report.task_id, published, activity.text) {
            tracing::warn!(task = %report.task_id, %error, "could not record what was said in a session");
        }
    }

    // The message before is said for good once there is a newer one to hold. The ledger
    // is what is held; the session only shows it.
    async fn hold(
        &self,
        report: &Cursor,
        activity_id: String,
        published: u32,
        text: String,
    ) -> Result<(), String> {
        match self.held_message(&report.task_id) {
            // The report moved to a new session, which forgets the line it compares
            // against but not what is held: it is the same message, shown again.
            Some(held) if held.text == text => {}
            Some(held) => self
                .say_held_message(report, &held)
                .await
                .map_err(|error| error.to_string())?,
            None => {}
        }
        self.record_held(
            &report.task_id,
            published,
            HeldMessage {
                activity_id: activity_id.clone(),
                text: text.clone(),
            },
        )?;
        if let Err(error) = self.say_agent_ephemerally(report, &activity_id, text).await {
            tracing::debug!(task = %report.task_id, %error, "could not show a held message");
        }
        Ok(())
    }

    // Linear decides what a session is from the last thing said in it, and calls a
    // working session that has been quiet for half an hour stale. A long build, a queue
    // or checks that take their time can say nothing for that long, so a session whose
    // task is still working is told so before then. Ephemeral, because it is only where
    // the task stands: the next real line replaces it. Answers when the next one is due.
    pub(in crate::tracker::providers::linear::host) async fn keep_sessions_working(
        &self,
        host: &dyn DelegatedWork,
    ) -> Option<Instant> {
        let bound = match host.bound_tasks().await {
            Ok(bound) => bound,
            Err(error) => {
                tracing::debug!(%error, "could not read bound tasks to keep sessions working");
                return None;
            }
        };
        let mut next = None;
        for task in bound {
            let Some(line) = still_working_line(&task.status, task.pause_reason.as_ref()) else {
                continue;
            };
            let Some(report) = self
                .report_for_task(&task.task_id)
                .filter(|report| !report.finished)
            else {
                continue;
            };
            let due_in_ms = report.keepalive_due_at_ms() - now_ms();
            let at = if due_in_ms > 0 {
                Instant::now() + Duration::from_millis(due_in_ms as u64)
            } else {
                // Named by the quiet it breaks: a line Linear took whose write was not
                // recorded is the same line the next pass tries, not a second one.
                let activity_id = stable_id(
                    &report.task_id,
                    &format!("keepalive:{}", report.quiet_since_ms()),
                );
                // Still working is what the agent's held message already says, and
                // replacing it would leave the session showing altitude instead of it.
                let written = match report.held_message.clone() {
                    Some(held) => {
                        self.say_agent_ephemerally(&report, &activity_id, held.text)
                            .await
                    }
                    None => {
                        let mut body = line.to_owned();
                        if task.status == TaskExecutionStatus::Paused {
                            let events =
                                host.events(task.task_id.clone()).await.unwrap_or_default();
                            append_pull_requests(&mut body, &pull_request_details(&events));
                        }
                        self.say_system_ephemerally(&report, &activity_id, body)
                            .await
                    }
                };
                match written {
                    Ok(()) => Instant::now() + KEEPALIVE_AFTER,
                    Err(error) => {
                        // A stale session takes the next line, so a missed one is only
                        // late: tried again in a minute, not hammered.
                        tracing::debug!(task = %task.task_id, %error, "could not keep a session working");
                        Instant::now() + KEEPALIVE_RETRY
                    }
                }
            };
            next = Some(next.map_or(at, |held: Instant| held.min(at)));
        }
        next
    }
}

#[derive(Debug, PartialEq)]
enum Publication {
    EphemeralThought,
    SystemThought,
    Held,
    Response,
}

fn publication(kind: ActivityKind, is_turn_open: bool) -> Publication {
    match kind {
        ActivityKind::Thinking => Publication::EphemeralThought,
        // The machine's own news is written where it does not read as a message, and it
        // already carries the mountain.
        ActivityKind::Altitude => Publication::SystemThought,
        // What the agent says is what it has concluded, and a conclusion is addressed to
        // a person. Within a turn Linear folds everything above the response that ends
        // it, so the newest message is held, shown live, until either a newer one says
        // it for good or the turn's ending carries it expanded. A plain response said
        // mid-run would end the turn while the run is still going.
        ActivityKind::Speech | ActivityKind::Remote if is_turn_open => Publication::Held,
        ActivityKind::Speech | ActivityKind::Remote => Publication::Response,
    }
}

fn ends_a_run(event: &TaskHistoryEvent) -> bool {
    matches!(
        event,
        TaskHistoryEvent::ExecutionPaused { .. }
            | TaskHistoryEvent::ExecutionFailed { .. }
            | TaskHistoryEvent::ReviewAccepted { .. }
            | TaskHistoryEvent::TaskCompleted { .. }
    )
}

// Plain, with nothing around the mountain: emphasis there makes Linear draw it as a
// colour emoji instead of its glyph.
fn turn_ending_body(held: &str, altitude_line: &str) -> String {
    format!("{held}\n\n---\n\n{}", brand::mark(altitude_line))
}
