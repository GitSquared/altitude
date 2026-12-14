use serde_json::{Value, json};

use crate::task::{TaskPlanStatus, TaskPlanStep};
use crate::tracker::{IssueScope, TrackerError};

use super::agent_sessions::AgentActivityContent;
use super::issues::mutation_succeeded;
use super::queries::*;
use super::*;

pub struct UnansweredSession {
    pub id: String,
    pub created_at_ms: i64,
    pub creator_id: String,
    pub creator_name: String,
}

pub struct SessionRequest {
    pub thread_root: Option<String>,
    pub asked: String,
    pub document: Option<AskedInDocument>,
}

pub struct AskedInDocument {
    pub title: String,
    pub url: String,
    pub content: String,
    pub scope: Option<IssueScope>,
}

impl AskedInDocument {
    pub fn intent(&self, asked: &str, delegated_by: &str) -> String {
        let mut prompt = format!(
            "Work asked for in a comment on the tracker document \"{}\": {}\n",
            self.title.trim(),
            self.url
        );
        prompt.push_str(&format!(
            "Delegated by: {delegated_by}, through the tracker. They are away from the \
             terminal: your updates and questions appear in the thread they asked in, and \
             altitude answers you here when they reply.\n"
        ));
        prompt.push_str("\nWhat they asked:\n");
        prompt.push_str(asked.trim_end());
        prompt.push_str("\n\nThe document:\n");
        if self.content.trim().is_empty() {
            prompt.push_str("(empty)\n");
        } else {
            prompt.push_str(self.content.trim_end());
            prompt.push('\n');
        }
        prompt
    }
}

pub struct SessionState {
    pub can_receive: bool,
    pub never_answered: bool,
    // When the operator made the session. A tracker retries a delivery its endpoint
    // could not take, and the retry arrives looking new, so this is the only thing
    // that tells a delegation from a replay of one.
    pub made_at_ms: Option<i64>,
}

impl LinearAutomation {
    pub async fn update_session_summary(
        &self,
        session_id: &str,
        summary: &str,
    ) -> Result<(), TrackerError> {
        let data = self
            .graphql(
                UPDATE_SESSION_SUMMARY_MUTATION,
                json!({ "id": session_id, "input": { "summary": summary } }),
            )
            .await?;
        mutation_succeeded(&data, "agentSessionUpdate").map(|_| ())
    }

    pub async fn update_session_plan(
        &self,
        session_id: &str,
        steps: &[TaskPlanStep],
    ) -> Result<(), TrackerError> {
        let plan = steps
            .iter()
            .map(|step| {
                json!({
                    "content": step.content,
                    "status": match step.status {
                        TaskPlanStatus::Pending => "pending",
                        TaskPlanStatus::InProgress => "inProgress",
                        TaskPlanStatus::Completed => "completed",
                        TaskPlanStatus::Canceled => "canceled",
                    },
                })
            })
            .collect::<Vec<_>>();
        let data = self
            .graphql(
                UPDATE_SESSION_SUMMARY_MUTATION,
                json!({ "id": session_id, "input": { "plan": plan } }),
            )
            .await?;
        mutation_succeeded(&data, "agentSessionUpdate").map(|_| ())
    }

    pub async fn user_url(&self, user_id: &str) -> Result<String, TrackerError> {
        let data = self
            .graphql(USER_URL_QUERY, json!({ "id": user_id }))
            .await?;
        data.pointer("/user/url")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| TrackerError::new("Linear returned no profile URL for that user"))
    }

    pub async fn create_session_on_issue(&self, issue_id: &str) -> Result<String, TrackerError> {
        let data = self
            .graphql(
                CREATE_SESSION_ON_ISSUE_MUTATION,
                json!({ "input": { "issueId": issue_id } }),
            )
            .await?;
        let payload = mutation_succeeded(&data, "agentSessionCreateOnIssue")?;
        payload
            .pointer("/agentSession/id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| TrackerError::new("Linear created the agent session but returned no id"))
    }

    // What a session is like before anything is said in it. Linear accepts an activity
    // for a session that is complete or dismissed and shows it nowhere, so asking is the
    // only way to know; and one this machine has never answered sits in Linear as
    // "thinking", which is a claim about work rather than a fact about it.
    pub async fn session_state(&self, session_id: &str) -> Result<SessionState, TrackerError> {
        let data = self
            .graphql(SESSION_STATE_QUERY, json!({ "id": session_id }))
            .await?;
        let session = data
            .get("agentSession")
            .ok_or_else(|| TrackerError::new("Linear did not return that session"))?;
        let dismissed = session.get("dismissedAt").is_some_and(|at| !at.is_null());
        let status = session
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        Ok(SessionState {
            can_receive: can_receive(dismissed, status),
            never_answered: session.get("lastAgentReplyAt").is_none_or(Value::is_null),
            made_at_ms: session
                .get("createdAt")
                .and_then(Value::as_str)
                .and_then(|created| {
                    chrono::DateTime::parse_from_rfc3339(created)
                        .ok()
                        .map(|at| at.timestamp_millis())
                }),
        })
    }

    // Sessions asked outside an issue that nothing has answered yet. An answer of any
    // kind — the line that says a task is starting, or the one that says it cannot —
    // is what Linear records as the agent's last reply, so a session is found here
    // once and never again, without this machine keeping a list of the ones it saw.
    pub async fn unanswered_sessions_outside_issues(
        &self,
    ) -> Result<Vec<UnansweredSession>, TrackerError> {
        let data = self.graphql(RECENT_SESSIONS_QUERY, json!({})).await?;
        let nodes = data
            .pointer("/agentSessions/nodes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(nodes
            .iter()
            .filter(|session| session.get("issue").is_none_or(Value::is_null))
            .filter(|session| session.get("lastAgentReplyAt").is_none_or(Value::is_null))
            .filter(|session| {
                let dismissed = session.get("dismissedAt").is_some_and(|at| !at.is_null());
                let status = session
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                can_receive(dismissed, status)
            })
            .filter_map(|session| {
                let creator_id = session.pointer("/creator/id").and_then(Value::as_str)?;
                if creator_id == self.app_user_id {
                    return None;
                }
                Some(UnansweredSession {
                    id: session.get("id").and_then(Value::as_str)?.to_owned(),
                    created_at_ms: session
                        .get("createdAt")
                        .and_then(Value::as_str)
                        .and_then(|created| chrono::DateTime::parse_from_rfc3339(created).ok())
                        .map(|at| at.timestamp_millis())?,
                    creator_id: creator_id.to_owned(),
                    creator_name: session
                        .pointer("/creator/name")
                        .and_then(Value::as_str)
                        .unwrap_or(creator_id)
                        .to_owned(),
                })
            })
            .collect())
    }

    pub async fn session_request(&self, session_id: &str) -> Result<SessionRequest, TrackerError> {
        let data = self
            .graphql(SESSION_REQUEST_QUERY, json!({ "id": session_id }))
            .await?;
        let present = |pointer: &str| data.pointer(pointer).filter(|value| !value.is_null());
        // The session's comment is the thread it lives in. The comment that asked is the
        // source when Linear names one, and the thread's comment when it does not.
        let thread = present("/agentSession/comment");
        let comment = present("/agentSession/sourceComment").or(thread);
        let text = |value: Option<&Value>, key: &str| {
            value
                .and_then(|value| value.get(key))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let document = [comment, thread].into_iter().flatten().find_map(|comment| {
            comment
                .pointer("/documentContent/document")
                .filter(|document| !document.is_null())
        });
        // A reply's thread is its parent's: Linear threads are one level deep.
        let thread_root = thread.and_then(|comment| {
            comment
                .get("parentId")
                .and_then(Value::as_str)
                .or_else(|| comment.get("id").and_then(Value::as_str))
                .map(str::to_owned)
        });
        Ok(SessionRequest {
            thread_root,
            asked: text(comment, "body"),
            document: document
                .map(|document| -> Result<_, TrackerError> {
                    Ok(AskedInDocument {
                        title: text(Some(document), "title"),
                        url: text(Some(document), "url"),
                        content: text(Some(document), "content"),
                        scope: scope_of(document)?,
                    })
                })
                .transpose()?,
        })
    }

    pub async fn create_activity(
        &self,
        agent_session_id: &str,
        activity_id: &str,
        content: AgentActivityContent,
    ) -> Result<(), TrackerError> {
        self.create_activity_with(agent_session_id, activity_id, content, false, None)
            .await
    }

    pub async fn create_continuing_response(
        &self,
        agent_session_id: &str,
        activity_id: &str,
        body: String,
    ) -> Result<(), TrackerError> {
        self.create_activity_with(
            agent_session_id,
            activity_id,
            AgentActivityContent::Response { body },
            false,
            Some("continue"),
        )
        .await
    }

    pub async fn create_ephemeral_thought(
        &self,
        agent_session_id: &str,
        activity_id: &str,
        body: String,
    ) -> Result<(), TrackerError> {
        self.create_activity_with(
            agent_session_id,
            activity_id,
            AgentActivityContent::Thought { body },
            true,
            None,
        )
        .await
    }

    async fn create_activity_with(
        &self,
        agent_session_id: &str,
        activity_id: &str,
        content: AgentActivityContent,
        ephemeral: bool,
        signal: Option<&str>,
    ) -> Result<(), TrackerError> {
        let mut input = json!({
            "agentSessionId": agent_session_id,
            "id": activity_id,
            "content": content,
            "ephemeral": ephemeral,
        });
        if let Some(signal) = signal {
            input["signal"] = json!(signal);
        }
        let outcome = self
            .graphql(CREATE_ACTIVITY_MUTATION, json!({ "input": input }))
            .await
            .and_then(|data| mutation_succeeded(&data, "agentActivityCreate").map(|_| ()));
        if let Err(error) = outcome {
            // The id belongs to this task's own history, so an activity sitting under
            // it is this activity and there is nothing left to do: a response can be
            // lost after creation, and a pass that stopped before advancing its
            // cursor replays the same event. Asking again would stop reporting for
            // good, which is what a stricter check did.
            let existing = self
                .graphql(
                    "query Activity($id: String!) { agentActivity(id: $id) { id } }",
                    json!({"id": activity_id}),
                )
                .await;
            if existing.as_ref().is_ok_and(|data| {
                data.pointer("/agentActivity/id").and_then(Value::as_str) == Some(activity_id)
            }) {
                return Ok(());
            }
            return Err(error);
        }
        Ok(())
    }
}

// `complete` is where a session rests once its last prompt has been answered, and it
// takes the next activity like any other. So does `stale`: Linear calls a session that
// went quiet for half an hour stale and lets the next activity bring it back, so
// replacing it opened a second session on the issue for no reason. What cannot be
// spoken in is a session the operator dismissed, and the states Linear gives one that
// stopped working.
fn can_receive(dismissed: bool, status: &str) -> bool {
    !dismissed && !matches!(status, "stopping" | "error")
}
