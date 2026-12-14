use super::super::answering::{start_guidance, sync_guidance};
use super::super::ledger::{CommentInput, Cursor, Discussion};
use crate::brand;
use crate::tracker::DelegatedDiscussion;
use iroh::EndpointId;

use super::*;

const RETRY_IN_DISCUSSION: &str = "mention altitude in this discussion again";

impl RemoteTracker {
    // Work asked for in a document's discussion that no issue holds. Linear opens agent
    // sessions on issues only, so the task is bound to the discussion itself: it answers
    // there, a reply there steers it, and the operator resolving it is their Done. The
    // project is the one the document's team routes to, the same as an issue's; a
    // document with no team names no project, and is told so rather than guessed for.
    pub(in crate::tracker::providers::linear::host) async fn delegate_discussion(
        &self,
        comment_id: &str,
        root_comment_id: &str,
        asked: &str,
        author: &str,
        host: &dyn DelegatedWork,
    ) -> Result<(), String> {
        if self.report_for_discussion(root_comment_id).is_some() {
            return Ok(());
        }
        self.react_eyes(comment_id).await;
        let Some(document) = self
            .config
            .automation
            .asked_in_document(comment_id)
            .await
            .map_err(|error| error.to_string())?
        else {
            return Ok(());
        };
        let reply = |key: &'static str, body: String| {
            let document_content_id = document.document_content_id.clone();
            async move {
                self.config
                    .automation
                    .comment_reply(
                        None,
                        Some(&document_content_id),
                        root_comment_id,
                        &brand::mark(body),
                        &stable_id(comment_id, key),
                    )
                    .await
                    .map_err(|error| error.to_string())
            }
        };
        let Some(owner) = self.owner_for_user(author) else {
            return reply("sync-error", sync_guidance(RETRY_IN_DISCUSSION)).await;
        };
        let Some(scope) = document.scope.clone() else {
            return reply(
                "no-team",
                "**altitude cannot tell which project this is for.**\n\nThis document \
                 belongs to no team, and a team is what says which project the work goes \
                 to. Ask in a team's document, or on an issue."
                    .to_owned(),
            )
            .await;
        };
        let peer: EndpointId = owner
            .parse()
            .map_err(|_| "the remote's key could not be read".to_owned())?;
        let label = self.operator_name(author);
        let discussion = DelegatedDiscussion {
            discussion: root_comment_id.to_owned(),
            scope,
            title: document.title.trim().to_owned(),
            intent: document.intent(asked, &label),
        };
        let task_id = match host.start_discussion(peer, discussion, label).await {
            Ok(task_id) => task_id,
            Err(refusal) => {
                return reply(
                    "start-error",
                    start_guidance(&refusal, "Mention altitude here again"),
                )
                .await;
            }
        };
        self.upsert_report(Cursor {
            issue_id: None,
            issue_identifier: String::new(),
            discussion: Some(Discussion {
                root_comment_id: root_comment_id.to_owned(),
                document_content_id: document.document_content_id.clone(),
            }),
            session: None,
            owner,
            tracker_user_id: author.to_owned(),
            task_id,
            created_at_ms: now_ms(),
            reported_events: 0,
            finished: false,
            last_status: None,
            failed_at: None,
            failed_attempts: 0,
            unhooked_at: None,
            activities: 0,
            activity_line: None,
            session_written_at_ms: 0,
            held_message: None,
        })
    }

    // A mention on a document arrives as a comment, and a comment that arrived while
    // this machine was not listening is gone for good unless something asks for it. It
    // is answered the way the delivery would have been, so the document's issue still
    // takes it when that issue has a task.
    pub(in crate::tracker::providers::linear::host) async fn recover_discussions(
        &self,
        host: &dyn DelegatedWork,
    ) {
        let unanswered = match self
            .config
            .automation
            .unanswered_document_mentions(now_ms() - STALE_DELEGATION_MS)
            .await
        {
            Ok(unanswered) => unanswered,
            Err(error) => {
                tracing::debug!(%error, "could not ask which document mentions were never answered");
                return;
            }
        };
        for mention in unanswered {
            tracing::info!(
                comment = %mention.comment_id,
                "picked up a document mention the webhook did not bring"
            );
            let comment = CommentInput {
                comment_id: mention.comment_id.clone(),
                issue_id: None,
                document_id: None,
                actor_id: mention.author_id,
                is_mention: true,
                body: String::new(),
            };
            if let Err(error) = self.answer_comment(&comment, host).await {
                tracing::warn!(comment = %mention.comment_id, %error, "could not answer a recovered document mention");
            }
        }
    }
}
