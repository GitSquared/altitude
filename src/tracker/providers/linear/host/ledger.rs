use std::{cmp::Reverse, fs, io::ErrorKind, path::Path, time::Duration};

use serde::{Deserialize, Serialize};

use super::{
    DONE_RETENTION, KEEPALIVE_AFTER, MAX_DONE, MAX_TERMINATED, RETRY, RETRY_ATTEMPTS,
    RETRY_CEILING, TERMINATED_RETENTION,
};
use crate::tracker::TrackerStatus;

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Ledger {
    #[serde(default)]
    pub(super) deliveries: Vec<Delivery>,
    #[serde(default)]
    pub(super) cursors: Vec<Cursor>,
    #[serde(default)]
    pub(super) terminated_sessions: Vec<TerminatedSession>,
    #[serde(default)]
    pub(super) settled_issues: Vec<String>,
}

impl Ledger {
    pub(super) fn load(path: &Path) -> Result<Self, String> {
        match fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).map_err(|error| {
                format!(
                    "could not read the tracker ledger at {}: {error}",
                    path.display()
                )
            }),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(format!(
                "could not read the tracker ledger at {}: {error}",
                path.display()
            )),
        }
    }

    pub(super) fn prune(&mut self, now: i64) {
        self.prune_done(now);
        self.prune_terminated(now);
    }

    pub(super) fn prune_done(&mut self, now: i64) {
        let cutoff = now - DONE_RETENTION.as_millis() as i64;
        let mut pending = Vec::new();
        let mut done = Vec::new();
        for delivery in self.deliveries.drain(..) {
            if delivery.done {
                if delivery.received_at_ms >= cutoff {
                    done.push(delivery);
                }
            } else {
                pending.push(delivery);
            }
        }
        done.sort_by_key(|delivery| Reverse(delivery.received_at_ms));
        done.truncate(MAX_DONE);
        pending.extend(done);
        self.deliveries = pending;
    }

    pub(super) fn prune_terminated(&mut self, now: i64) {
        let cutoff = now - TERMINATED_RETENTION.as_millis() as i64;
        self.terminated_sessions
            .retain(|session| session.terminated_at_ms >= cutoff);
        if self.terminated_sessions.len() > MAX_TERMINATED {
            let excess = self.terminated_sessions.len() - MAX_TERMINATED;
            self.terminated_sessions.drain(..excess);
        }
    }
}

impl Delivery {
    // Every attempt costs calls to the tracker, and one that keeps failing is usually
    // one that always will: a task that can no longer take the message, say. So each
    // retry waits twice as long as the one before, and after the last the delivery is
    // dropped rather than tried for as long as the machine runs. Answers how long until
    // the next attempt, or None when there is none.
    pub(super) fn record_failure(&mut self, now: i64) -> Option<Duration> {
        self.failures += 1;
        if self.failures >= RETRY_ATTEMPTS {
            self.done = true;
            return None;
        }
        let backoff = RETRY
            .saturating_mul(1 << (self.failures - 1).min(16))
            .min(RETRY_CEILING);
        self.next_attempt_at_ms = now + backoff.as_millis() as i64;
        Some(backoff)
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Delivery {
    pub(super) key: String,
    pub(super) received_at_ms: i64,
    pub(super) next_attempt_at_ms: i64,
    pub(super) done: bool,
    #[serde(default)]
    pub(super) failures: u32,
    pub(super) event: StoredEvent,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Discussion {
    pub(super) root_comment_id: String,
    pub(super) document_content_id: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Cursor {
    // Where the work is reported. Work on an issue speaks in the agent session Linear
    // opened for it. Work asked for in a document's discussion has no session, because
    // Linear opens them only on issues: it speaks in that discussion's replies, and the
    // operator resolving the discussion is what says the work is done.
    pub(super) issue_id: Option<String>,
    #[serde(default)]
    pub(super) issue_identifier: String,
    #[serde(default)]
    pub(super) discussion: Option<Discussion>,
    pub(super) session: Option<String>,
    pub(super) owner: String,
    pub(super) tracker_user_id: String,
    pub(super) task_id: String,
    // When this report began. A task outlives the report watching it, and what
    // happened before this is the task's own history rather than something the issue
    // was told. Zero on a report written before this was recorded, which replays.
    #[serde(default)]
    pub(super) created_at_ms: i64,
    #[serde(default)]
    pub(super) reported_events: usize,
    #[serde(default)]
    pub(super) finished: bool,
    #[serde(default)]
    pub(super) failed_at: Option<usize>,
    #[serde(default)]
    pub(super) failed_attempts: usize,
    #[serde(default)]
    pub(super) last_status: Option<TrackerStatus>,
    #[serde(default)]
    pub(super) unhooked_at: Option<i64>,
    // What this machine has already said in the session, kept where the rest of the
    // report's bookkeeping lives: the number names the next activity so a restart does
    // not reuse an id Linear already has, and the line is what makes a restart not say
    // the same thing twice.
    #[serde(default)]
    pub(super) activities: u32,
    #[serde(default)]
    pub(super) activity_line: Option<String>,
    // When this machine last wrote in the session, which is what Linear counts half an
    // hour of quiet from before it calls a working session stale. Kept with the report
    // like the count above, so a restart knows how long the session has been quiet.
    #[serde(default)]
    pub(super) session_written_at_ms: i64,
    // The agent's newest message while its turn is open, said only live so far: the line
    // that ends the turn is the one Linear leaves expanded, and it carries this. Kept with
    // the report so a restart neither loses it nor writes it twice.
    #[serde(default)]
    pub(super) held_message: Option<HeldMessage>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct HeldMessage {
    pub(super) activity_id: String,
    pub(super) text: String,
}

impl Cursor {
    // A report that has not written yet has been quiet since it began.
    pub(super) fn quiet_since_ms(&self) -> i64 {
        self.session_written_at_ms.max(self.created_at_ms)
    }

    pub(super) fn keepalive_due_at_ms(&self) -> i64 {
        self.quiet_since_ms() + KEEPALIVE_AFTER.as_millis() as i64
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct TerminatedSession {
    pub(super) session_id: String,
    pub(super) terminated_at_ms: i64,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) enum StoredEvent {
    Session(Box<SessionEvent>),
    IssueStateChanged(IssueStateChanged),
    Comment(CommentInput),
    CommentResolved(CommentResolution),
    Reaction(ReactionInput),
}

impl StoredEvent {
    pub(super) fn describe(&self) -> String {
        match self {
            StoredEvent::Session(event) => {
                format!("session {} · {}", event.session_id, event.action)
            }
            StoredEvent::IssueStateChanged(change) => {
                format!("issue {} · state {}", change.issue_id, change.state_id)
            }
            StoredEvent::CommentResolved(resolution) => format!(
                "comment {} · {}",
                resolution.comment_id,
                if resolution.resolved {
                    "resolved"
                } else {
                    "reopened"
                }
            ),
            StoredEvent::Comment(comment) => {
                format!(
                    "comment {} · {}",
                    comment.comment_id,
                    if comment.is_mention {
                        "mention"
                    } else {
                        "comment"
                    }
                )
            }
            StoredEvent::Reaction(reaction) => {
                format!("reaction {} · {}", reaction.comment_id, reaction.emoji)
            }
        }
    }

    pub(super) fn dedupe_key(&self) -> String {
        match self {
            StoredEvent::Session(session) => session.dedupe_key(),
            StoredEvent::IssueStateChanged(change) => format!(
                "issue:{}:{}:{}:{}",
                change.issue_id, change.state_id, change.actor_id, change.occurred_at_ms
            ),
            StoredEvent::CommentResolved(resolution) => {
                format!("comment:{}:{}", resolution.comment_id, resolution.resolved)
            }
            StoredEvent::Comment(comment) => format!("comment:{}", comment.comment_id),
            StoredEvent::Reaction(reaction) => format!("reaction:{}", reaction.id),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct ReactionInput {
    pub(super) id: String,
    pub(super) comment_id: String,
    pub(super) emoji: String,
    pub(super) actor_id: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct SessionEvent {
    pub(super) action: String,
    pub(super) session_id: String,
    #[serde(default)]
    pub(super) issue_id: Option<String>,
    #[serde(default)]
    pub(super) comment_id: Option<String>,
    #[serde(default)]
    pub(super) creator_id: Option<String>,
    #[serde(default)]
    pub(super) creator_name: Option<String>,
    #[serde(default)]
    pub(super) prompt_author_id: Option<String>,
    #[serde(default)]
    pub(super) prompt_body: Option<String>,
    #[serde(default)]
    pub(super) signal: Option<String>,
    #[serde(default)]
    pub(super) source_comment_id: Option<String>,
    #[serde(default)]
    pub(super) activity_id: Option<String>,
    #[serde(default)]
    pub(super) occurred_at_ms: i64,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct IssueStateChanged {
    pub(super) issue_id: String,
    pub(super) state_id: String,
    pub(super) actor_id: String,
    pub(super) occurred_at_ms: i64,
}

// A thread closed or reopened in the tracker. It names the comment the thread was
// raised on, because that is what both sides already know how to find.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct CommentResolution {
    pub(super) comment_id: String,
    pub(super) resolved: bool,
    #[serde(default)]
    pub(super) actor_id: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct CommentInput {
    pub(super) comment_id: String,
    #[serde(default)]
    pub(super) issue_id: Option<String>,
    #[serde(default)]
    pub(super) document_id: Option<String>,
    pub(super) actor_id: String,
    pub(super) is_mention: bool,
    pub(super) body: String,
}
