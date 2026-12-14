use super::super::ledger::Cursor;
use crate::tracker::{DelegatedSession, providers::linear::automation::AgentActivityContent};
use iroh::EndpointId;

use super::*;

impl RemoteTracker {
    // Work asked for in a thread that belongs to no issue. The task is bound to the
    // session alone: it reports there, a reply there steers it, and closing the thread
    // is the operator's Done. The project is the one the document's team routes to,
    // the same as an issue's; a conversation with no team names no project, and is
    // told so rather than guessed for.
    pub(in crate::tracker::providers::linear::host) async fn delegate_session(
        &self,
        session_id: &str,
        author: &str,
        label: &str,
        host: &dyn DelegatedWork,
    ) -> Result<(), String> {
        if self.report_in_play_for_session(session_id).is_some() {
            return Ok(());
        }
        let Some(owner) = self.owner_for_user(author) else {
            self.post_sync_guidance(session_id).await?;
            return Ok(());
        };
        let peer: EndpointId = owner
            .parse()
            .map_err(|_| "the remote's key could not be read".to_owned())?;
        self.create_system_activity(
            session_id,
            &stable_id(session_id, "starting"),
            AgentActivityContent::Thought {
                body: format!("altitude is setting up this task for {label}."),
            },
        )
        .await
        .map_err(|error| error.to_string())?;
        let request = self
            .config
            .automation
            .session_request(session_id)
            .await
            .map_err(|error| error.to_string())?;
        let placed = request.document.as_ref().and_then(|document| {
            Some((
                document,
                document.scope.clone()?,
                request.thread_root.clone()?,
            ))
        });
        let Some((document, scope, thread_root)) = placed else {
            self.create_system_activity(
                session_id,
                &stable_id(session_id, "no-team"),
                AgentActivityContent::Error {
                    body: "altitude takes work from an issue, or from a comment in a \
                           document that belongs to a team: the team is what says which \
                           project the work is for. Delegate an issue, or ask in a team's \
                           document."
                        .to_owned(),
                },
            )
            .await
            .map_err(|error| error.to_string())?;
            return Ok(());
        };
        let session = DelegatedSession {
            session: session_id.to_owned(),
            scope,
            title: document.title.trim().to_owned(),
            intent: document.intent(&request.asked, label),
        };
        let task_id = match host.start_session(peer, session, label.to_owned()).await {
            Ok(task_id) => task_id,
            Err(refusal) => {
                self.post_start_guidance(session_id, &refusal).await?;
                return Ok(());
            }
        };
        self.upsert_report(Cursor {
            issue_id: None,
            issue_identifier: String::new(),
            thread_root: Some(thread_root),
            session: session_id.to_owned(),
            owner,
            tracker_user_id: author.to_owned(),
            task_id: task_id.clone(),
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
        })?;
        let session_agent = host.session_agent(task_id.clone()).await?;
        if let Err(error) = self
            .summarise_session(session_id, author, session_agent.as_deref())
            .await
        {
            tracing::warn!(session = %session_id, %error, "could not name a delegated session");
        }
        Ok(())
    }

    pub(in crate::tracker::providers::linear::host) async fn recover_session_delegations(
        &self,
        host: &dyn DelegatedWork,
    ) {
        let unanswered = match self
            .config
            .automation
            .unanswered_sessions_outside_issues()
            .await
        {
            Ok(unanswered) => unanswered,
            Err(error) => {
                tracing::debug!(%error, "could not ask which sessions were never answered");
                return;
            }
        };
        for session in unanswered {
            if self.report_for_session(&session.id).is_some()
                || self.is_terminated(&session.id)
                || now_ms() - session.created_at_ms > STALE_DELEGATION_MS
            {
                continue;
            }
            tracing::info!(
                session = %session.id,
                "picked up a session the webhook did not bring"
            );
            if let Err(error) = self
                .delegate_session(
                    &session.id,
                    &session.creator_id,
                    &session.creator_name,
                    host,
                )
                .await
            {
                tracing::warn!(session = %session.id, %error, "could not start a recovered session");
            }
        }
    }
}
