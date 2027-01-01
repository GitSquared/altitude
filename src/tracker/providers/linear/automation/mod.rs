use std::{fmt, sync::RwLock};

#[cfg(any(debug_assertions, feature = "testkit"))]
use crate::testkit;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

use serde_json::{Value, json};

use super::scope_of;
use crate::tracker::{IssueCopy, IssueReference, TrackerError};

mod agent_sessions;
mod comments;
mod discussions;
mod issues;
mod queries;
mod sessions;

pub use agent_sessions::{
    AgentActivityContent, AgentSessionEvent, CommentSite, WebhookError, parse_agent_session_event,
    verify_signature,
};

use self::issues::summary_of;
use self::queries::*;

pub fn is_absence(refusal: &str) -> bool {
    refusal.contains("not found") || refusal.contains("Entity not found")
}

pub struct LinearAutomation {
    token: RwLock<String>,
    workspace_id: String,
    app_user_id: String,
    client: reqwest::Client,
    // The GraphQL address, `LINEAR_GRAPHQL_URL` except in a controlled build a
    // fixture points at a local server. It is a field so a test replaces the whole
    // provider without a token or a live call.
    endpoint: String,
}

impl fmt::Debug for LinearAutomation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The token is deliberately absent, not redacted: a redacted field still
        // invites someone to add a formatter that prints it.
        formatter
            .debug_struct("LinearAutomation")
            .field("workspace_id", &self.workspace_id)
            .field("app_user_id", &self.app_user_id)
            .finish()
    }
}

impl LinearAutomation {
    pub fn new(
        token: impl Into<String>,
        workspace_id: impl Into<String>,
        app_user_id: impl Into<String>,
    ) -> Result<Self, TrackerError> {
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|_| TrackerError::new("could not build the Linear HTTP client"))?;
        Ok(Self {
            token: RwLock::new(token.into()),
            workspace_id: workspace_id.into(),
            app_user_id: app_user_id.into(),
            client,
            endpoint: graphql_endpoint(),
        })
    }

    #[cfg(test)]
    pub(crate) fn at_fixture_endpoint(mut self, endpoint: String) -> Self {
        self.endpoint = endpoint;
        self
    }

    pub async fn verify(&self) -> Result<(), TrackerError> {
        let data = self.graphql(VIEWER_QUERY, json!({})).await?;
        let viewer = data
            .get("viewer")
            .ok_or_else(|| TrackerError::new("Linear returned no viewer for this token"))?;
        if viewer.get("app").and_then(Value::as_bool) != Some(true) {
            return Err(TrackerError::new(
                "the Linear token is not an app user token",
            ));
        }
        let id = string_field(viewer, "id")?;
        if id != self.app_user_id {
            return Err(TrackerError::new(
                "the Linear token belongs to a different app user",
            ));
        }
        let organization = viewer
            .pointer("/organization/id")
            .and_then(Value::as_str)
            .ok_or_else(|| TrackerError::new("Linear returned a viewer without a workspace"))?;
        if organization != self.workspace_id {
            return Err(TrackerError::new(
                "the Linear token belongs to a different workspace",
            ));
        }
        Ok(())
    }

    pub async fn read(&self, reference: &IssueReference) -> Result<IssueCopy, TrackerError> {
        let data = self
            .graphql(ISSUE_QUERY, json!({ "id": reference.id }))
            .await?;
        let issue = data
            .get("issue")
            .ok_or_else(|| TrackerError::new("Linear did not return that issue"))?;
        self.ensure_workspace(issue)?;
        let comments = self.comments(&reference.id).await?;
        Ok(IssueCopy {
            issue: summary_of(issue)?,
            description: issue
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            comments,
            pull_requests: super::issue::pull_requests_of(issue),
        })
    }

    fn ensure_workspace(&self, issue: &Value) -> Result<(), TrackerError> {
        let organization = issue
            .pointer("/team/organization/id")
            .and_then(Value::as_str)
            .ok_or_else(|| TrackerError::new("the Linear issue did not name its workspace"))?;
        if organization != self.workspace_id {
            return Err(TrackerError::new(
                "this issue belongs to a different Linear workspace than this connection",
            ));
        }
        Ok(())
    }

    pub fn replace_token(&self, token: String) -> Result<(), TrackerError> {
        *self
            .token
            .write()
            .map_err(|_| TrackerError::new("Linear credential lock is unavailable"))? = token;
        Ok(())
    }

    pub fn workspace_id(&self) -> &str {
        &self.workspace_id
    }

    pub fn app_user_id(&self) -> &str {
        &self.app_user_id
    }

    // HTTP success alone does not establish that a GraphQL operation succeeded.
    // A picture goes into Linear's own storage, which is what an issue comment can
    // show. The bytes were vetted when they entered altitude, so nothing is checked
    // again here: this is a courier.

    pub async fn upload_picture(
        &self,
        bytes: &[u8],
        mime: &str,
        name: &str,
    ) -> Result<String, TrackerError> {
        let reservation = self
            .graphql(
                FILE_UPLOAD_MUTATION,
                json!({ "filename": name, "size": bytes.len(), "contentType": mime }),
            )
            .await?;
        let upload = reservation
            .get("fileUpload")
            .and_then(|upload| upload.get("uploadFile"))
            .ok_or_else(|| TrackerError::new("Linear did not describe where to put the picture"))?;
        let url = upload
            .get("uploadUrl")
            .and_then(Value::as_str)
            .ok_or_else(|| TrackerError::new("Linear gave no place to put the picture"))?;
        let asset = upload
            .get("assetUrl")
            .and_then(Value::as_str)
            .ok_or_else(|| TrackerError::new("Linear gave no address for the picture"))?;
        // The upload URL is signed over the content type, which Linear leaves out of the
        // headers it hands back: a PUT without it is refused with a 400.
        let mut headers = HeaderMap::new();
        let mut set = |key: &str, value: &str| {
            if let (Ok(key), Ok(value)) = (
                HeaderName::from_bytes(key.as_bytes()),
                HeaderValue::from_str(value),
            ) {
                headers.insert(key, value);
            }
        };
        set("content-type", mime);
        set("cache-control", "public, max-age=31536000");
        if let Some(listed) = upload.get("headers").and_then(Value::as_array) {
            for header in listed {
                if let (Some(key), Some(value)) = (
                    header.get("key").and_then(Value::as_str),
                    header.get("value").and_then(Value::as_str),
                ) {
                    set(key, value);
                }
            }
        }
        let request = self.client.put(url).headers(headers).body(bytes.to_vec());
        let response = request
            .send()
            .await
            .map_err(|_| TrackerError::new("the picture could not be sent to Linear"))?;
        if !response.status().is_success() {
            return Err(TrackerError::new(format!(
                "Linear refused the picture with HTTP {}",
                response.status()
            )));
        }
        Ok(asset.to_owned())
    }

    async fn graphql(&self, query: &str, variables: Value) -> Result<Value, TrackerError> {
        let token = self
            .token
            .read()
            .map_err(|_| TrackerError::new("Linear credential lock is unavailable"))?
            .clone();
        let response = self
            .client
            .post(&self.endpoint)
            .bearer_auth(token)
            .json(&json!({ "query": query, "variables": variables }))
            .send()
            .await
            .map_err(|_| TrackerError::new("Linear did not answer"))?;
        let status = response.status();
        let payload: Value = response
            .json()
            .await
            .map_err(|_| TrackerError::new("Linear returned a response that was not JSON"))?;
        if !status.is_success() {
            // A refused request carries the reason in its body, and a status alone
            // sends whoever reads the log to guess at it.
            return Err(TrackerError::new(format!(
                "Linear rejected the request with HTTP {status}: {}",
                describe_refusal(&payload)
            )));
        }
        if let Some(errors) = payload.get("errors") {
            let errors = errors
                .as_array()
                .ok_or_else(|| TrackerError::new("Linear returned invalid GraphQL errors"))?;
            if !errors.is_empty() {
                return Err(TrackerError::new(graphql_error_message(errors)));
            }
        }
        payload
            .get("data")
            .cloned()
            .ok_or_else(|| TrackerError::new("Linear returned no data"))
    }
}

// A controlled debug build may point the provider at a local fixture through the
// environment, exactly as the scripted agent replaces a real harness. A release
// build never reads the variable, so the compiled-in Linear address is the only
// one an operator's machine can reach.
fn graphql_endpoint() -> String {
    #[cfg(any(debug_assertions, feature = "testkit"))]
    if let Some(endpoint) = testkit::linear_graphql_endpoint() {
        tracing::warn!(%endpoint, "the Linear provider is talking to a fixture endpoint");
        return endpoint;
    }
    LINEAR_GRAPHQL_URL.to_owned()
}

pub(super) fn string_field(value: &Value, field: &str) -> Result<String, TrackerError> {
    value
        .get(field)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| TrackerError::new(format!("the Linear response had no {field}")))
}
pub(super) fn describe_refusal(payload: &Value) -> String {
    if let Some(errors) = payload.get("errors").and_then(Value::as_array) {
        let messages: Vec<String> = errors
            .iter()
            .filter_map(|error| error.get("message").and_then(Value::as_str))
            .map(|message| message.chars().take(200).collect())
            .collect();
        if !messages.is_empty() {
            return messages.join("; ");
        }
    }
    let text = payload.to_string();
    let text: String = text.chars().take(200).collect();
    text
}
pub(super) fn graphql_error_message(errors: &[Value]) -> String {
    let detail = errors
        .iter()
        .find_map(|error| error.get("message").and_then(Value::as_str))
        .unwrap_or("Linear rejected the request");
    let detail: String = detail.chars().take(200).collect();
    format!("Linear rejected the request: {detail}")
}
