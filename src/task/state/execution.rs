use super::*;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskInput {
    pub id: String,
    pub at_ms: i64,
    pub author: TaskInputAuthor,
    pub source: TaskInputSource,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
}

impl TaskInput {
    // Whether this asks the task to carry on: the operator's words, or its pull requests
    // changing. A notice is altitude explaining itself and a reaction is not an
    // instruction, so neither queues a turn of its own; the founding intent is what the
    // task already is.
    pub fn is_instruction(&self) -> bool {
        matches!(
            self.source,
            TaskInputSource::Altitude | TaskInputSource::PullRequests { .. }
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum TaskInputAuthor {
    Operator { id: String, label: String },
    Participant { id: String, label: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TaskInputSource {
    TaskCreated,
    Altitude,
    // altitude's own news rather than something the operator said: a machine that
    // restarted under the work, a pull request that needs attention.
    Notice,
    // An emoji or a note the operator added without saying anything to the task: it
    // is read by a run that is already going and starts none of its own.
    Reaction,
    // The task's pull requests changed since the agent was last shown them. It reaches
    // the agent the way the operator's words do, and is state rather than intent. The
    // references are the pull requests it is about, as the tracker names them.
    PullRequests {
        references: Vec<String>,
    },
    TrackerComment {
        provider: TrackerKind,
        issue_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        document_id: Option<String>,
    },
}

// What a pause means, said once. The tracker writes it into a session and the
// interface writes it into its own stream, and a task that stopped is the same news in
// both places.
impl TaskExecutionPauseReason {
    pub fn notice(&self) -> &'static str {
        match self {
            Self::AwaitingOperator => "Waiting for a reply on this task.",
            Self::AwaitingReviewChecks => "Waiting for the pull request checks to settle.",
            // What happened, not what will happen: a pause that is over by the time it
            // is read must not promise a resume the line under it contradicts.
            Self::ApplicationShutdown => "The machine running this task restarted.",
            // The one pause nobody has to clear. It names the clock's owner and not the
            // hour, because a time is right for one machine's timezone and not another's.
            Self::AwaitingLimit => {
                "The account's usage limit is used up. This task resumes on its own when the \
                 limit clears; nothing here is waiting on you."
            }
            Self::Transfer => {
                "The operator is taking this task over on their own machine; it keeps running there."
            }
            Self::TrackerEnded => "The issue this task was working on ended, so the task stopped.",
            Self::StoppedInTracker => "This task was stopped in the tracker, so it stopped here.",
            Self::DelegationWithdrawn => {
                "This issue is no longer delegated to altitude, so the task stopped."
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum TaskExecutionStatus {
    Pending,
    Running,
    Paused,
    Completed,
    Failed,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum TaskExecutionPauseReason {
    AwaitingOperator,
    AwaitingReviewChecks,
    ApplicationShutdown,
    // The only pause nobody is waiting on: the account's limit clears by itself, so
    // the task comes back without the operator doing anything.
    AwaitingLimit,
    Transfer,
    // The endings a tracker hands down keep the task: what happened elsewhere is something
    // the operator can read here, rather than work that quietly disappears.
    TrackerEnded,
    StoppedInTracker,
    DelegationWithdrawn,
}

impl TaskExecutionPauseReason {
    pub fn is_out_of_play(&self) -> bool {
        matches!(
            self,
            Self::TrackerEnded | Self::StoppedInTracker | Self::DelegationWithdrawn
        )
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, sqlx::Type)]
#[serde(rename_all = "snake_case")]
#[sqlx(rename_all = "snake_case")]
pub enum TaskExecutionMode {
    Autopilot,
    Operator,
}

#[derive(Clone, Debug)]
pub struct TaskAgentRun {
    pub id: String,
    pub task_id: String,
    pub answering_signal_id: Option<String>,
}

// The durable fact that a start is in flight. It is read from the record rather than
// remembered in the process, because the process that claimed a task is exactly what
// a restart takes away. It carries its own identity so a caller can prove the claim
// it holds is the one still recorded, and its owner so a claim left behind can be
// attributed.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StartClaim {
    pub id: String,
    pub owner: String,
    pub at_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskAgentRunOutcome {
    Continued,
    AwaitingOperator,
    // The account refused the turn and said when it clears: nothing about the work
    // went wrong.
    Limited,
    Failed,
}
