use super::ledger::{CommentInput, CommentResolution, Cursor, SessionEvent};
use crate::remote::StartRefusal;
use crate::remote::host::admission::{self, Actor, Admission, InputFacts};
use crate::tracker::thread_marker;
use crate::{
    task::Thread,
    tracker::{
        TrackerKind,
        providers::linear::automation::{AgentActivityContent, CommentSite},
    },
};

use super::ledger::ReactionInput;
use super::*;
impl RemoteTracker {
    // Where a comment in the tracker belongs. A comment can be for no task, and every
    // kind of comment that arrives says so the same way, so the saying lives here
    // rather than in each of the three that ask.
    pub(super) async fn task_holding_comment(
        &self,
        site: &CommentSite,
        issue_id: Option<&str>,
        host: &dyn DelegatedWork,
    ) -> Result<Option<BoundTask>, String> {
        // The generated session root is Linear's own transcript surface, not a thread
        // comment. Its replies arrive as prompts on the session.
        if site.is_artificial_session_root {
            return Ok(None);
        }
        // A discussion that holds a task is that task's whatever the document belongs
        // to: it was asked there, and its replies are the conversation about it.
        let in_discussion = match self.report_for_discussion(&site.root_comment_id) {
            Some(report) => host
                .bound_tasks()
                .await?
                .into_iter()
                .find(|task| task.task_id == report.task_id),
            None => None,
        };
        let task = match (in_discussion, issue_id) {
            (Some(task), _) => task,
            // The task holding the issue is what decides whether a comment has anywhere
            // to go. Asking whether *this pass* already reports on it made a message
            // reach nothing whenever the report was not there yet, and said nothing
            // about it: an operator writing on a delegated issue is the one thing this
            // machine must never swallow.
            (None, Some(issue_id)) => {
                let Some(task) = host.work_for_issue(issue_id.to_owned(), Vec::new()).await? else {
                    tracing::info!(comment = %site.comment_id, issue = %issue_id, "a Linear comment reached no task on this machine");
                    return Ok(None);
                };
                task
            }
            (None, None) => {
                tracing::debug!(comment = %site.comment_id, "a Linear comment belongs to no issue and no task's discussion");
                return Ok(None);
            }
        };
        if !host.is_kept(task.task_id.clone()).await? {
            tracing::info!(comment = %site.comment_id, task = %task.task_id, "a Linear comment reached a task that is gone");
            return Ok(None);
        }
        // An accepted task takes no more messages, and its issue's next work is a new
        // delegation's.
        if task.accepted {
            tracing::info!(comment = %site.comment_id, task = %task.task_id, "a Linear comment reached a task that is accepted");
            return Ok(None);
        }
        Ok(Some(task))
    }

    // The question a comment was written under, found by the marker this machine
    // publishes its asks with: the reply belongs to the thread it is in, and the ids
    // derive from the task and the thread, so neither side keeps a table.
    pub(super) async fn thread_of_comment(
        &self,
        task_id: &str,
        site: &CommentSite,
        host: &dyn DelegatedWork,
    ) -> Result<Option<Thread>, String> {
        let root = site.root_comment_id.as_str();
        Ok(host
            .threads(task_id.to_owned())
            .await?
            .into_iter()
            .find(|thread| thread_marker(task_id, &thread.id) == root))
    }

    pub(super) async fn answer_prompt(
        &self,
        event: &SessionEvent,
        host: &dyn DelegatedWork,
    ) -> Result<(), String> {
        let Some(answer) = event.prompt_body.as_deref() else {
            return Ok(());
        };
        let Some(report) = self.report_for_session(&event.session_id) else {
            // No report for this session: it is either an operator's own prompt on
            // an issue still delegated to this app — which is how a session opened
            // from the issue starts work, and the retry path after a failed start —
            // or a session this machine is done with. Only a delegation the tracker
            // is actually asking for becomes work: a prompt on anything else must
            // not found a task nobody asked for.
            let Some(issue_id) = event.issue_id.as_deref() else {
                tracing::info!(session = %event.session_id, "a prompt arrived in a session with no issue");
                return Ok(());
            };
            // A prompt in a session this machine has not reported into is either a
            // mention beside the task holding the issue or a delegation. Only the
            // second is work to start: steering the task is what the first one asked
            // for, and delegating over it would stop the conversation the operator is
            // having to answer a message they wrote to it.
            let author = event
                .prompt_author_id
                .as_deref()
                .or(event.creator_id.as_deref());
            if self
                .mention_beside_task(event, author, Some(answer), host)
                .await?
            {
                return Ok(());
            }
            let delegation = self
                .config
                .automation
                .issue_delegation(issue_id)
                .await
                .map_err(|error| error.to_string())?;
            // The tracker has to still be asking for this issue's work. Otherwise
            // the prompt is a memory of a session this machine is done with, and
            // founding a task from it is work nobody asked for.
            if delegation.delegate_id.as_deref() != Some(self.config.automation.app_user_id()) {
                tracing::info!(
                    session = %event.session_id,
                    issue = %issue_id,
                    "a prompt arrived in a session whose issue this app is not delegated"
                );
                return Ok(());
            }
            if let Some(author) = event.prompt_author_id.as_deref()
                && event.creator_id.as_deref() == Some(author)
                && self.owner_for_user(author).is_some()
            {
                let label = event.creator_name.as_deref().unwrap_or(author);
                return self
                    .delegate(issue_id, &event.session_id, author, label, host)
                    .await;
            }
            return Ok(());
        };
        // Only the current delegation operator's reply counts; a teammate's
        // prompt is not a decision. Say so on the session and name the operator
        // rather than silently ignoring a human who spoke to the app.
        if !event.is_from(&report.tracker_user_id) {
            let body = self.boundary_reply(&report.tracker_user_id).await;
            let discriminator = event
                .activity_id
                .as_deref()
                .unwrap_or(event.session_id.as_str());
            self.create_system_activity(
                &event.session_id,
                &stable_id(
                    &event.session_id,
                    &format!("teammate-redirect:{discriminator}"),
                ),
                AgentActivityContent::Response { body },
            )
            .await
            .map_err(|error| error.to_string())?;
            return Ok(());
        }
        // The delivery this prompt arrived as: the provider's own activity id from
        // the signed body, which a retry keeps however its timestamp moves. A prompt
        // the tracker sends without one has only the ledger's textual fallback, which
        // is not a durable identity — two messages the operator meant to send could
        // match it — so such a prompt is left to the ledger alone and never
        // deduplicated in the task record.
        let delivery_id = event
            .activity_id
            .as_deref()
            .map(|activity_id| stable_id("linear-prompt", activity_id));
        if let Some(delivery_id) = delivery_id.as_deref()
            && delivery_recorded(host, &report.task_id, delivery_id).await?
        {
            return Ok(());
        }
        let threads = host.threads(report.task_id.clone()).await?;
        // A prompt answers only what was already waiting when it was written. A
        // prompt that predates a thread is stale, and letting it resolve the
        // newer question would answer something the operator never saw.
        let waiting: Vec<&Thread> = threads
            .iter()
            .filter(|thread| thread.is_unresolved())
            .filter(|thread| thread.last_raised_at_ms <= event.occurred_at_ms)
            .collect();
        // An answer in the issue belongs in the ask it answers. One is open at a time,
        // so there is nothing to choose between; a task with none is steered directly.
        let Some(thread) = waiting.first().copied() else {
            return host
                .steer(
                    report.owner.clone(),
                    report.task_id.clone(),
                    answer.to_owned(),
                    delivery_id,
                )
                .await;
        };
        host.reply(
            report.owner,
            report.task_id,
            thread.id.clone(),
            answer.to_owned(),
            delivery_id,
        )
        .await
    }

    pub(super) async fn answer_comment(
        &self,
        event: &CommentInput,
        host: &dyn DelegatedWork,
    ) -> Result<(), String> {
        // Everything this machine says on an issue comes back as a delivery too. There
        // is nothing to read in it, and asking the tracker which thread it belongs to
        // is the only cost of finding that out the slow way.
        let app_user_id = self.config.automation.app_user_id();
        if event.actor_id == app_user_id {
            return Ok(());
        }
        let site = self
            .config
            .automation
            .comment_site(&event.comment_id)
            .await
            .map_err(|error| error.to_string())?;
        let issue_id = site.issue_id.clone().or_else(|| event.issue_id.clone());
        // A mention on an issue also opens a session, and the session is what answers
        // it. One on a document opens nothing, so the comment is all there is of it.
        let is_mention =
            event.is_mention || (site.document_content_id.is_some() && site.mentions_app);
        let body = if event.body.trim().is_empty() {
            site.body.as_str()
        } else {
            event.body.as_str()
        };
        let Some(task) = self
            .task_holding_comment(&site, issue_id.as_deref(), host)
            .await?
        else {
            // A mention on a document that no task is answering for is work asked for
            // there. A document inside an issue that has its task was answered above,
            // by that task: the issue is the fuller account of the work.
            if is_mention && site.document_content_id.is_some() {
                return self
                    .delegate_discussion(
                        &event.comment_id,
                        &site.root_comment_id,
                        body,
                        &event.actor_id,
                        host,
                    )
                    .await;
            }
            return Ok(());
        };
        let operator = self.user_for_owner(&task.owner);
        let actor = if operator.as_deref() == Some(event.actor_id.as_str()) {
            Actor::Operator
        } else {
            Actor::OtherHuman
        };
        // A non-operator speaking is enough to make the thread shared, even if
        // Linear's author list is incomplete.
        let has_other_humans = actor == Actor::OtherHuman
            || site.authors_truncated
            || site
                .human_authors
                .iter()
                .any(|id| Some(id.as_str()) != operator.as_deref() && id.as_str() != app_user_id);
        // A comment on a thread this machine closed is the thread being reopened.
        // The tracker does not tell a separate story about an un-resolve, but a
        // reply in a closed thread is exactly that: nobody writes into an answered
        // question unless it is being asked again.
        self.reopen_closed_thread(&task.task_id, &site, host).await;
        // A reply inside a thread this machine published is an answer to the question
        // that thread asked. One is open at a time, so only an open thread is an
        // answer rather than a memory of one.
        let is_task_discussion = self
            .report_for_discussion(&site.root_comment_id)
            .is_some_and(|report| report.task_id == task.task_id);
        // In the discussion a task was asked in, its asks are said as replies, so there
        // is no thread of their own to answer in: the operator answering there is
        // answering the ask that is waiting.
        let answered = match self.thread_of_comment(&task.task_id, &site, host).await? {
            Some(thread) => Some(thread),
            None if is_task_discussion => host
                .threads(task.task_id.clone())
                .await?
                .into_iter()
                .find(Thread::is_unresolved),
            None => None,
        }
        .filter(Thread::is_unresolved);
        let facts = InputFacts {
            actor,
            is_mention,
            is_agent_thread: site.root_author_id.as_deref() == Some(app_user_id),
            is_agent_document_comment: site.document_content_id.is_some()
                && site.parent_id.is_none()
                && site.document_creator_id.as_deref() == Some(app_user_id),
            is_tracked_thread: answered.is_some(),
            is_task_issue: site.document_content_id.is_none()
                && site.issue_id.is_some()
                && site.parent_id.is_none(),
            is_task_discussion,
            has_other_humans,
            addresses_someone_else: !is_mention && names_someone(body),
        };
        let decision = admission::decide(&facts);
        tracing::info!(
            comment = %event.comment_id,
            root = %site.root_comment_id,
            site_comment = %site.comment_id,
            task = %task.task_id,
            ?decision,
            reason = decision.reason(),
            mention = is_mention,
            "Linear comment admitted"
        );
        match decision {
            Admission::Ignore | Admission::Context => Ok(()),
            Admission::Wake => {
                self.react_eyes(&event.comment_id).await;
                let body = body.to_owned();
                if let Some(thread) = &answered {
                    // The reply answers the thread it is in. Whether an answer
                    // settles a question is the agent's to judge and it says so with
                    // its own resolve, and whether the *work* is accepted is not
                    // something words decide at all: the operator says that by
                    // moving the issue to Done, which is theirs to do and cannot be
                    // misread as a comment.
                    return host
                        .reply(
                            task.owner.clone(),
                            task.task_id.clone(),
                            thread.id.clone(),
                            body,
                            None,
                        )
                        .await;
                }
                let source = if site.document_id.is_some() {
                    "document"
                } else {
                    "issue"
                };
                let author = site.author_name.as_deref().unwrap_or("The operator");
                let instruction = format!(
                    "A comment from {author} on the task's {source}:\n\n{body}\n\n\
                     This comment was addressed to you. Continue the task with it."
                );
                host.steer(task.owner, task.task_id, instruction, None)
                    .await
            }
            Admission::Redirect => {
                self.react_eyes(&event.comment_id).await;
                let Some(operator) = operator else {
                    tracing::info!(comment = %event.comment_id, "a teammate wrote on an issue this machine has no operator for");
                    return Ok(());
                };
                let body = self.boundary_reply(&operator).await;
                self.config
                    .automation
                    .comment_reply(
                        site.issue_id.as_deref(),
                        site.document_content_id.as_deref(),
                        &event.comment_id,
                        &body,
                        &stable_id("comment", &format!("{}:redirect", event.comment_id)),
                    )
                    .await
                    .map_err(|error| error.to_string())
            }
        }
    }

    // Closing a thread in the tracker is the operator saying what they would say in
    // the interface, and it is read the same way: the question needs nothing more, so
    // the task stops waiting on it — and, if that was what held it, it works again.
    pub(super) async fn answer_thread_resolution(
        &self,
        event: &CommentResolution,
        host: &dyn DelegatedWork,
    ) -> Result<(), String> {
        let site = self
            .config
            .automation
            .comment_site(&event.comment_id)
            .await
            .map_err(|error| error.to_string())?;
        let Some(task) = self
            .task_holding_comment(&site, site.issue_id.as_deref(), host)
            .await?
        else {
            return Ok(());
        };
        let Some(thread) = self.thread_of_comment(&task.task_id, &site, host).await? else {
            return Ok(());
        };
        if thread.is_resolved() == event.resolved {
            return Ok(());
        }
        // Linear says resolved or not; altitude hears which of the two the operator did.
        if event.resolved {
            host.resolve_thread(task.task_id.clone(), thread.id.clone())
                .await?;
        } else {
            host.reopen_thread(task.task_id.clone(), thread.id.clone())
                .await?;
        }
        tracing::info!(
            task = %task.task_id,
            thread = %thread.id,
            resolved = event.resolved,
            "the operator closed or reopened a thread in the tracker"
        );
        Ok(())
    }

    // Work asked for in a document's discussion ends where it was asked: the operator
    // resolving that discussion is what moving an issue to Done is, and it accepts the
    // work the same way. Read from the discussion on every pass rather than heard: no
    // delivery reached altitude when a document's discussion was resolved. A teammate
    // resolving it is not the operator's decision.
    pub(super) async fn follow_discussion(
        &self,
        report: &Cursor,
        host: &dyn DelegatedWork,
    ) -> Result<bool, String> {
        let Some(discussion) = &report.discussion else {
            return Ok(false);
        };
        let Some(resolution) = self
            .config
            .automation
            .discussion_resolution(&discussion.root_comment_id)
            .await
            .map_err(|error| error.to_string())?
        else {
            return Ok(false);
        };
        if resolution.resolved_by != report.tracker_user_id {
            return Ok(false);
        }
        if let Some(review) = self
            .waiting_review(report, resolution.resolved_at_ms, host)
            .await?
        {
            host.accept(report.task_id.clone(), review.id.clone())
                .await?;
            let events = host.events(report.task_id.clone()).await?;
            self.finish_accepted(host, report, &events).await?;
            return Ok(true);
        }
        self.stop_for_ending(host, report, true).await?;
        Ok(true)
    }

    // A reaction is the operator answering with a symbol. What it means is theirs and
    // the agent's to read: this says what happened in the thread the comment belongs
    // to, and leaves every judgement about it to the one who has the tools to make it.
    pub(super) async fn answer_reaction(
        &self,
        event: &ReactionInput,
        host: &dyn DelegatedWork,
    ) -> Result<(), String> {
        // This machine's own reaction — the acknowledgement it adds to a comment it has
        // read — is not the operator answering anything.
        if event.actor_id == self.config.automation.app_user_id() {
            return Ok(());
        }
        let site = self
            .config
            .automation
            .comment_site(&event.comment_id)
            .await
            .map_err(|error| error.to_string())?;
        let Some(task) = self
            .task_holding_comment(&site, site.issue_id.as_deref(), host)
            .await?
        else {
            return Ok(());
        };
        // Only the operator directs this task. A teammate's symbol is not a decision,
        // and this machine's own acknowledgements are not anybody speaking.
        if self.user_for_owner(&task.owner).as_deref() != Some(event.actor_id.as_str()) {
            return Ok(());
        }
        let Some(thread) = self.thread_of_comment(&task.task_id, &site, host).await? else {
            return Ok(());
        };
        let about = site
            .body
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("a comment in this thread");
        let said = format!(
            "The operator reacted {} to a comment in the thread \"{}\":\n\n{about}",
            event.emoji, thread.title
        );
        host.react(task.task_id, said).await
    }

    pub(super) async fn react_eyes(&self, comment_id: &str) {
        let id = stable_id("reaction", &format!("{comment_id}:eyes"));
        if let Err(error) = self
            .config
            .automation
            .react_to_comment(comment_id, "eyes", Some(&id))
            .await
        {
            tracing::debug!(comment = comment_id, %error, "could not add the acknowledgement reaction");
        }
    }

    pub(super) async fn boundary_reply(&self, operator_id: &str) -> String {
        let operator = self.operator_mention(operator_id);
        format!(
            "This task belongs to {operator}, so altitude only takes direction from them here. \
             Ask them to reply if you want it changed."
        )
    }

    pub(super) async fn summarise_session(
        &self,
        session_id: &str,
        operator_id: &str,
        agent: Option<&str>,
    ) -> Result<(), String> {
        let operator = self.operator_handle(operator_id).await;
        let agent = agent.unwrap_or("agent");
        let summary = format!("altitude / {operator}@{} / {agent}", self.config.host_label);
        self.config
            .automation
            .update_session_summary(session_id, &summary)
            .await
            .map_err(|error| error.to_string())
    }

    pub(super) async fn operator_handle(&self, user_id: &str) -> String {
        match self.config.automation.user_url(user_id).await {
            Ok(url) => url
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .filter(|handle| !handle.is_empty())
                .unwrap_or("operator")
                .to_owned(),
            Err(_) => "operator".to_owned(),
        }
    }

    pub(super) fn operator_mention(&self, user_id: &str) -> String {
        self.mention_link(user_id)
            .unwrap_or_else(|| "the person who delegated it".to_owned())
    }

    pub(super) fn mention_link(&self, user_id: &str) -> Option<String> {
        self.name_for_user(user_id)
            .map(|name| format!("[@{name}](mention://user/{user_id})"))
    }

    // The operator's own name, for the lines that say who a task is waiting on: a
    // tracker is shared with a team, and "you" is only one of the people reading it.
    // It comes from the credential this machine already holds. Asking Linear for it made the
    // name a round trip, and a round trip that failed left a line saying "Waiting for
    // the operator" under a task that was waiting for one particular person.
    pub(super) fn operator_name(&self, user_id: &str) -> String {
        self.name_for_user(user_id)
            .unwrap_or_else(|| "the operator".to_owned())
    }

    pub(super) async fn post_sync_guidance(&self, session_id: &str) -> Result<(), String> {
        let body = sync_guidance("reply here once that's done");
        self.create_system_activity(
            session_id,
            &stable_id(session_id, "sync-error"),
            AgentActivityContent::Error { body },
        )
        .await
        .map_err(|error| error.to_string())
    }

    pub(super) async fn post_start_guidance(
        &self,
        session_id: &str,
        refusal: &StartRefusal,
    ) -> Result<(), String> {
        let body = start_guidance(refusal, "Reply here");
        self.create_system_activity(
            session_id,
            &stable_id(session_id, "start-error"),
            AgentActivityContent::Error { body },
        )
        .await
        .map_err(|error| error.to_string())
    }
}

pub(super) fn sync_guidance(retry: &str) -> String {
    let tracker = TrackerKind::Linear.label();
    format!(
        "**altitude does not know whose work this is.**\n\n\
         This remote holds no {tracker} credential from a person it could report to, so it \
         cannot start a task for you.\n\n\
         On your computer, in Settings → Task tracker, sign in to {tracker} as \
         yourself. The credential is passed to this remote in the background; {retry}."
    )
}

pub(super) fn start_guidance(refusal: &StartRefusal, retry: &str) -> String {
    format!(
        "**Nothing was started.**\n\n{refusal}\n\n\
         {retry} once that's sorted, and altitude will try again."
    )
}

// Whether this task already holds the delivery, as the plain input it steered or
// woke with or as the reply it posted: whichever it became, a replay names the same
// id and must not write again. Both are the durable identities a write leaves on the
// event it recorded, so neither side keeps a table.
async fn delivery_recorded(
    host: &dyn DelegatedWork,
    task_id: &str,
    delivery_id: &str,
) -> Result<bool, String> {
    Ok(host
        .events(task_id.to_owned())
        .await?
        .iter()
        .any(|(_, event)| match event {
            TaskHistoryEvent::ThreadMessagePosted { id: Some(id), .. } => id == delivery_id,
            TaskHistoryEvent::Steer { cue } | TaskHistoryEvent::Wake { cue } => cue
                .input()
                .is_some_and(|input| input.external_id.as_deref() == Some(delivery_id)),
            _ => false,
        }))
}

// Only asked of a comment that does not mention the agent, so any name it finds is
// somebody else's. An `@` inside a word, as in `name@example.com`, names nobody.
fn names_someone(body: &str) -> bool {
    if body.contains("mention://user/") {
        return true;
    }
    let mut previous = None;
    let mut characters = body.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '@'
            && previous.is_none_or(|before: char| before.is_whitespace() || "([".contains(before))
            && characters.peek().is_some_and(|next| next.is_alphanumeric())
        {
            return true;
        }
        previous = Some(character);
    }
    false
}

#[cfg(test)]
mod tests;
