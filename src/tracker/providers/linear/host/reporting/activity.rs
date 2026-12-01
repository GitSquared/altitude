use super::*;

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
        self.config
            .automation
            .create_activity(&report.session, activity_id, content)
            .await?;
        self.stamp_session_write(report);
        Ok(())
    }

    // Every line written through a report says the session is not quiet, so the
    // keepalive counts from here and never has to know who spoke last.
    fn stamp_session_write(&self, report: &Cursor) {
        if let Err(error) = self.record_session_write(&report.task_id) {
            tracing::warn!(task = %report.task_id, %error, "could not record when a session was written");
        }
    }

    pub(in crate::tracker::providers::linear::host) async fn say_system(
        &self,
        report: &Cursor,
        activity_id: &str,
        content: AgentActivityContent,
    ) -> Result<(), TrackerError> {
        self.write_activity(report, activity_id, content.system())
            .await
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
        self.config
            .automation
            .create_ephemeral_thought(&report.session, activity_id, body)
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
        self.config
            .automation
            .create_continuing_response(&report.session, activity_id, body)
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
        self.config
            .automation
            .update_session_plan(&report.session, steps)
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
            // The count and the last line are the report's own bookkeeping rather than
            // this process's: naming an activity from a counter kept in memory meant a
            // restart reused ids Linear already had, and every publish after it was
            // accepted as a duplicate of something nobody could see.
            let (said, last_line) = self.activity_state(&task.task_id);
            if last_line.as_deref() == Some(activity.text.as_str()) {
                continue;
            }
            let published = said.saturating_add(1);
            let activity_id = stable_id(
                &report.task_id,
                &format!("activity-{}:{published}", self.started_at_ms),
            );
            let body = activity.text.clone();
            let working = still_working_line(&task.status, task.pause_reason.as_ref()).is_some();
            let published_activity = match publication(activity.kind, working) {
                Publication::EphemeralThought => {
                    self.say_agent_ephemerally(&report, &activity_id, body)
                        .await
                }
                Publication::SystemThought => {
                    self.say_system(
                        &report,
                        &activity_id,
                        AgentActivityContent::Thought { body },
                    )
                    .await
                }
                Publication::ContinuingResponse => {
                    self.say_agent_continuing(&report, &activity_id, body).await
                }
                Publication::Response => {
                    self.say_agent(
                        &report,
                        &activity_id,
                        AgentActivityContent::Response { body },
                    )
                    .await
                }
            };
            if let Err(error) = published_activity {
                tracing::debug!(task = %task.task_id, %error, "could not say what an agent is doing");
                continue;
            }
            if let Err(error) = self.record_activity(&task.task_id, published, activity.text) {
                tracing::warn!(task = %task.task_id, %error, "could not record what was said in a session");
            }
        }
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
                let mut body = line.to_owned();
                if task.status == TaskExecutionStatus::Paused {
                    let events = host.events(task.task_id.clone()).await.unwrap_or_default();
                    append_pull_requests(&mut body, &pull_request_details(&events));
                }
                // Named by the quiet it breaks: a line Linear took whose write was not
                // recorded is the same line the next pass tries, not a second one.
                let activity_id = stable_id(
                    &report.task_id,
                    &format!("keepalive:{}", report.quiet_since_ms()),
                );
                match self
                    .say_system_ephemerally(&report, &activity_id, body)
                    .await
                {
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
    ContinuingResponse,
    Response,
}

fn publication(kind: ActivityKind, working: bool) -> Publication {
    match kind {
        ActivityKind::Thinking => Publication::EphemeralThought,
        // The machine's own news is written where it does not read as a message, and it
        // already carries the mountain.
        ActivityKind::Altitude => Publication::SystemThought,
        // What the agent says is what it has concluded, and a conclusion is addressed to
        // a person: it stays in the session, expanded, instead of being folded away with
        // the reasoning. A plain response would finish the session's turn while the run
        // is still going, so one said mid-run asks Linear to keep the turn open; the
        // run's ending writes what finishes it, as every pause and failure does. A line
        // read once the task is only waiting on its checks is mid-run too. Neither
        // a thought nor an ephemeral "Working…" after each message did this: a thought
        // collapses under the work, and Linear kept a blank slot for every ephemeral it
        // replaced.
        ActivityKind::Speech | ActivityKind::Remote if working => Publication::ContinuingResponse,
        ActivityKind::Speech | ActivityKind::Remote => Publication::Response,
    }
}
