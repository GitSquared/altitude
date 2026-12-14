use super::*;
use std::collections::HashMap;

impl RemoteTracker {
    pub(in crate::tracker::providers::linear::host) async fn publish_thread(
        &self,
        report: &Cursor,
        thread_id: &str,
        kind: ThreadKind,
        title: &str,
        body: &str,
        pull_requests: &[String],
    ) -> Result<Option<TrackerStatus>, String> {
        let marker = thread_marker(&report.task_id, thread_id);
        let body = self.hosted_body(body).await;
        // A discussion was asked in plain words, and the ask is answered the same way:
        // what the agent wrote, with the pull requests it is about. The words it said on
        // the way there were its run-up to this, and the ask replaces them.
        if report.discussion.is_some() {
            let mut body = body.trim().to_owned();
            append_pull_requests(&mut body, pull_requests);
            self.forget_held_message(report);
            self.say_agent(
                report,
                &stable_id(&marker, &body),
                AgentActivityContent::Response { body },
            )
            .await
            .map_err(|error| error.to_string())?;
            return Ok(None);
        }
        let (body, status) = match kind {
            ThreadKind::BlockingQuestion => {
                // A question is not a review: the work is still in progress, and
                // moving the issue would tell a reader the milestone is finished.
                // The ask is what asks for attention.
                (
                    format!(
                        "{}**? Needs you:** {}\n\n{}",
                        self.mention_before_title(report),
                        title.trim(),
                        body.trim()
                    ),
                    None,
                )
            }
            ThreadKind::ReadyForReview => {
                let mut body = format!(
                    "{}**◆ Ready to review:** {}\n\n{}",
                    self.mention_before_title(report),
                    title.trim(),
                    body.trim()
                );
                append_pull_requests(&mut body, pull_requests);
                (body, Some(TrackerStatus::InReview))
            }
        };
        let Some(issue) = self.report_issue(report) else {
            return Ok(status);
        };
        self.config
            .automation
            .open_thread(&issue, &marker, &body)
            .await
            .map_err(|error| error.to_string())?;
        Ok(status)
    }

    // The mention goes ahead of the title: placed before the body, it joins the body's
    // first line, and a body that opens with a heading or a list stops rendering as one.
    fn mention_before_title(&self, report: &Cursor) -> String {
        self.mention_link(&report.tracker_user_id)
            .map(|mention| format!("{mention} "))
            .unwrap_or_default()
    }

    // A reply is posted into the discussion it answers, idempotently: a cursor can
    // replay an event it never managed to finish, and a second copy of a sentence is
    // the one thing a conversation cannot recover from.
    pub(in crate::tracker::providers::linear::host) async fn post_thread_reply(
        &self,
        report: &Cursor,
        thread_id: &str,
        body: &str,
    ) {
        // The id comes from the body as the task recorded it: a hosted picture's address
        // is new on every upload, and resolving the thread derives the same id from the
        // recorded body.
        let id = thread_reply_id(&report.task_id, thread_id, body);
        let Some(issue) = self.report_issue(report) else {
            let hosted = self.hosted_body(body).await;
            if let Err(error) = self
                .say_agent(report, &id, AgentActivityContent::Response { body: hosted })
                .await
            {
                tracing::warn!(task = %report.task_id, thread = thread_id, %error, "could not post the agent's reply in the discussion");
            }
            return;
        };
        let marker = thread_marker(&report.task_id, thread_id);
        match self.config.automation.has_thread(&marker).await {
            Ok(true) => {}
            // A discussion this machine never opened has nowhere to put a reply.
            Ok(false) => return,
            Err(error) => {
                tracing::warn!(task = %report.task_id, thread = thread_id, %error, "could not read a thread's discussion");
                return;
            }
        }
        let hosted = self.hosted_body(body).await;
        if let Err(error) = self
            .config
            .automation
            .answer_thread(&issue, &marker, &id, &hosted)
            .await
        {
            tracing::warn!(
                task = %report.task_id,
                thread = thread_id,
                %error,
                "could not post the agent's reply to a discussion"
            );
        }
    }

    pub(in crate::tracker::providers::linear::host) async fn follow_comment_thread(
        &self,
        report: &Cursor,
        thread_id: &str,
        resolved: bool,
        settled: Option<&ThreadMessage>,
    ) {
        let marker = thread_marker(&report.task_id, thread_id);
        // A thread resolved before this machine could report it has no discussion to
        // close: asking first is how that stays a fact rather than an error the
        // provider might also be giving for a real failure.
        match self.config.automation.has_thread(&marker).await {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                tracing::warn!(task = %report.task_id, thread = thread_id, %error, "could not read a thread's discussion");
                return;
            }
        }
        // Which comment closed the thread, when the agent named one of its own words.
        let resolving = settled.and_then(|message| match message.author {
            // A reply this machine published has an id only this side derives, and it
            // was published under exactly that id.
            ThreadAuthor::Agent => Some(thread_reply_id(&report.task_id, thread_id, &message.body)),
            // A person's comment has an id in the tracker already, and this machine
            // never kept it: the provider names their last word in the thread itself.
            ThreadAuthor::Operator => None,
        });
        if let Err(error) = self
            .config
            .automation
            .close_thread(&marker, resolved, resolving.as_deref())
            .await
        {
            tracing::warn!(
                task = %report.task_id,
                thread = thread_id,
                resolved,
                %error,
                "could not follow a thread's discussion in the tracker"
            );
        }
    }

    pub(in crate::tracker::providers::linear::host) async fn resolve_thread_comments(
        &self,
        report: &Cursor,
        events: &[(i64, TaskHistoryEvent)],
    ) {
        let mut seen = HashSet::new();
        for (_, event) in events {
            let TaskHistoryEvent::ThreadOpened { thread } = event else {
                continue;
            };
            if !seen.insert(thread.id.clone()) {
                continue;
            }
            self.follow_comment_thread(report, &thread.id, true, None)
                .await;
        }
    }

    // A picture in a thread becomes a picture in Linear's storage, which is the only
    // form an issue comment can show. The bytes were vetted when they entered
    // altitude, so nothing is checked again here.
    pub(in crate::tracker::providers::linear::host) async fn hosted_body(
        &self,
        body: &str,
    ) -> String {
        let (_, pictures) = picture::take(body);
        if pictures.is_empty() {
            return body.to_owned();
        }
        let mut hosted = HashMap::new();
        for stored in pictures {
            if hosted.contains_key(&stored.id) {
                continue;
            }
            let alt = &stored.alt;
            let hosted_as = match picture::read(&self.config.attachments_dir, &stored.id) {
                Err(_) => Err(format!("_(the picture {alt} is not on this machine)_")),
                Ok(bytes) => {
                    let mime = picture::mime(&bytes).unwrap_or("image/png");
                    let name =
                        format!("{}.{}", stored.id, mime.rsplit('/').next().unwrap_or("png"));
                    // Readable only by whoever can read the issue, so the picture goes
                    // no further than the comment it sits in.
                    match self
                        .config
                        .automation
                        .upload_picture(&bytes, mime, &name)
                        .await
                    {
                        Ok(url) => Ok(url),
                        Err(error) => {
                            tracing::warn!(%error, "could not give the tracker a picture");
                            Err(format!("_(the picture {alt} could not be sent)_"))
                        }
                    }
                }
            };
            hosted.insert(stored.id, hosted_as);
        }
        picture::substitute(body, |named| match hosted.get(&named.id) {
            Some(Ok(url)) => format!("![{}]({url})", named.alt),
            Some(Err(note)) => note.clone(),
            None => String::new(),
        })
    }

    // What the tracker says a task is waiting on is the only record of whether the
    // question reached the operator. A pass that failed to publish an ask leaves a
    // thread nobody has seen and a thread that does not exist, which then reads as an
    // error for as long as the task lives; asking the tracker where each open question
    // stands is cheaper than keeping a second copy of the answer here. The marker is
    // the comment's own id, so publishing one twice says the same thing once.
    pub(in crate::tracker::providers::linear::host) async fn ensure_asks_said(
        &self,
        host: &dyn DelegatedWork,
        report: &Cursor,
        threads: &[Thread],
        events: &[(i64, TaskHistoryEvent)],
    ) -> Result<(), String> {
        // An ask in a discussion is a reply in it, not a comment of its own to look for:
        // the event that raised it is not passed until the reply lands.
        if report.discussion.is_some() {
            return Ok(());
        }
        let pull_requests = pull_request_details(events);
        for thread in threads.iter().filter(|thread| thread.is_unresolved()) {
            let marker = thread_marker(&report.task_id, &thread.id);
            match self.config.automation.has_thread(&marker).await {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => {
                    tracing::debug!(task = %report.task_id, thread = %thread.id, %error, "could not ask the tracker about an open question");
                    continue;
                }
            }
            let Some(message) = thread.latest_agent_message() else {
                continue;
            };
            tracing::info!(
                task = %report.task_id,
                thread = %thread.id,
                "a question never reached the issue, so it is asked again"
            );
            if let Some(status) = self
                .publish_thread(
                    report,
                    &thread.id,
                    thread.kind,
                    &thread.title,
                    &message.body,
                    &pull_requests,
                )
                .await?
            {
                self.write_status(host, report, status).await?;
            }
        }
        Ok(())
    }
}
