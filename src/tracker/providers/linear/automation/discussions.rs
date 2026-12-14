use serde_json::{Value, json};

use crate::tracker::{IssueScope, TrackerError};

use super::queries::*;
use super::scope_of;
use super::*;

pub struct AskedInDocument {
    pub document_content_id: String,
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
             terminal: what you say when you finish a turn, and your questions, appear as \
             replies in the discussion they asked in, and altitude answers you here when \
             they reply.\n"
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

pub struct DiscussionResolution {
    pub resolved_by: String,
    pub resolved_at_ms: i64,
}

pub struct UnansweredMention {
    pub comment_id: String,
    pub author_id: String,
}

impl LinearAutomation {
    pub async fn asked_in_document(
        &self,
        comment_id: &str,
    ) -> Result<Option<AskedInDocument>, TrackerError> {
        let data = self
            .graphql(ASKED_IN_DOCUMENT_QUERY, json!({ "id": comment_id }))
            .await?;
        let Some(content) = data
            .pointer("/comment/documentContent")
            .filter(|content| !content.is_null())
        else {
            return Ok(None);
        };
        let Some(document) = content
            .get("document")
            .filter(|document| !document.is_null())
        else {
            return Ok(None);
        };
        let text = |key: &str| {
            document
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let scope = match scope_of(document)? {
            Some(scope) => Some(scope),
            None => match document.get("issue").filter(|issue| !issue.is_null()) {
                Some(issue) => scope_of(issue)?,
                None => None,
            },
        };
        Ok(Some(AskedInDocument {
            document_content_id: string_field(content, "id")?,
            title: text("title"),
            url: text("url"),
            content: text("content"),
            scope,
        }))
    }

    pub async fn discussion_resolution(
        &self,
        root_comment_id: &str,
    ) -> Result<Option<DiscussionResolution>, TrackerError> {
        let data = self
            .graphql(
                DISCUSSION_RESOLUTION_QUERY,
                json!({ "id": root_comment_id }),
            )
            .await?;
        let resolved_at_ms = data
            .pointer("/comment/resolvedAt")
            .and_then(Value::as_str)
            .and_then(|resolved| chrono::DateTime::parse_from_rfc3339(resolved).ok())
            .map(|at| at.timestamp_millis());
        let resolved_by = data
            .pointer("/comment/resolvingUser/id")
            .and_then(Value::as_str);
        Ok(resolved_at_ms
            .zip(resolved_by)
            .map(|(resolved_at_ms, resolved_by)| DiscussionResolution {
                resolved_by: resolved_by.to_owned(),
                resolved_at_ms,
            }))
    }

    // Mentions of this app on documents that it never acknowledged. Taking one up
    // starts by reacting to it, so the reaction is the record that it was seen: a
    // mention is found here once and never again, without a list of the ones seen.
    pub async fn unanswered_document_mentions(
        &self,
        since_ms: i64,
    ) -> Result<Vec<UnansweredMention>, TrackerError> {
        let since = chrono::DateTime::from_timestamp_millis(since_ms)
            .ok_or_else(|| TrackerError::new("a moment before the epoch"))?
            .to_rfc3339();
        let data = self
            .graphql(RECENT_DOCUMENT_COMMENTS_QUERY, json!({ "since": since }))
            .await?;
        let nodes = data
            .pointer("/comments/nodes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(nodes
            .iter()
            .filter(|comment| comment.get("resolvedAt").is_none_or(Value::is_null))
            .filter(|comment| {
                comment
                    .get("bodyData")
                    .and_then(Value::as_str)
                    .and_then(|body| serde_json::from_str::<Value>(body).ok())
                    .is_some_and(|body| mentions(&body, &self.app_user_id))
            })
            .filter(|comment| {
                !comment
                    .get("reactions")
                    .and_then(Value::as_array)
                    .is_some_and(|reactions| {
                        reactions.iter().any(|reaction| {
                            reaction.pointer("/user/id").and_then(Value::as_str)
                                == Some(self.app_user_id.as_str())
                        })
                    })
            })
            .filter_map(|comment| {
                let author_id = comment.pointer("/user/id").and_then(Value::as_str)?;
                if author_id == self.app_user_id {
                    return None;
                }
                Some(UnansweredMention {
                    comment_id: comment.get("id").and_then(Value::as_str)?.to_owned(),
                    author_id: author_id.to_owned(),
                })
            })
            .collect())
    }
}

// A mention is a node in the comment's document, not the name in its text: a person
// who writes the app's name without picking it from the list has not addressed it.
pub(super) fn mentions(node: &Value, user_id: &str) -> bool {
    match node {
        Value::Object(fields) => {
            let is_mention = fields.get("type").and_then(Value::as_str)
                == Some("suggestion_userMentions")
                && node.pointer("/attrs/id").and_then(Value::as_str) == Some(user_id);
            is_mention || fields.values().any(|value| mentions(value, user_id))
        }
        Value::Array(items) => items.iter().any(|item| mentions(item, user_id)),
        _ => false,
    }
}
