use super::*;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
// What a thread wants from a person: an answer the work cannot go on without, or work
// that is ready for them to review.
pub enum ThreadKind {
    BlockingQuestion,
    ReadyForReview,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NewThread {
    pub id: String,
    pub kind: ThreadKind,
    pub title: String,
    pub body: String,
    pub raised_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<ProjectProposal>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectProposal {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caches: Option<Vec<String>>,
}

impl ProjectProposal {
    pub fn is_empty(&self) -> bool {
        self.setup_command.is_none() && self.caches.is_none()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Thread {
    pub id: String,
    pub task_id: String,
    pub kind: ThreadKind,
    pub title: String,
    pub opened_at_ms: i64,
    pub last_raised_at_ms: i64,
    pub messages: Vec<ThreadMessage>,
    pub resolved: bool,
    pub resolved_by: Option<ThreadAuthor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolving_message_id: Option<String>,
    pub resolved_at_ms: Option<i64>,
    #[serde(default)]
    pub transitions: Vec<ThreadTransition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<ProjectProposal>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct ThreadTransition {
    pub at_ms: i64,
    pub resolved: bool,
    pub by: ThreadAuthor,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ThreadMessage {
    #[serde(default)]
    pub id: String,
    pub author: ThreadAuthor,
    pub body: String,
    pub at_ms: i64,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ThreadAuthor {
    #[default]
    Agent,
    Operator,
}

impl Thread {
    pub fn is_resolved(&self) -> bool {
        self.resolved
    }

    pub fn is_unresolved(&self) -> bool {
        !self.resolved
    }

    pub fn latest_agent_message(&self) -> Option<&ThreadMessage> {
        self.messages
            .iter()
            .rev()
            .find(|message| message.author == ThreadAuthor::Agent)
    }

    // An open thread wants a person until the operator speaks in it after it was asked.
    // What a thread says after that is conversation, and an agent that keeps talking in one
    // the operator is already answering has not handed the work back by doing so: asking
    // again is raising it again, which moves the question to the end of the thread. The
    // agent's own messages never count as an answer, or an agent that adds a line after
    // raising would be taken for one that was replied to and be sent round again.
    pub fn waits_on_operator(&self) -> bool {
        self.is_unresolved()
            && self.messages.iter().all(|message| {
                message.author != ThreadAuthor::Operator || message.at_ms <= self.last_raised_at_ms
            })
    }
}

// What a task is in the middle of asking, without the thread: enough for a row, a
// summary and a pause, and no second opinion about whether it is waiting.
// What the operator wrote in a thread after the agent's latest turn began: words the
// turn that was running could not see, read from the thread rather than kept twice.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PendingReply {
    pub thread_id: String,
    pub body: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LeadingThread {
    pub kind: ThreadKind,
    pub title: String,
    #[serde(default)]
    pub wants_a_person: bool,
}

impl LeadingThread {
    pub fn waits_on_operator(&self) -> bool {
        self.wants_a_person
    }
}
