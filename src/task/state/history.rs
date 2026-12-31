use super::*;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum TaskHistoryEvent {
    TaskTitleSet {
        title: String,
    },
    // A project's memory is a directory of markdown files the agent edits directly;
    // this records the directory's state as a task leaves a machine, so another
    // machine can write the files it is missing. A path's latest event wins, and
    // `None` is a file that was removed.
    ProjectMemoryFileWritten {
        project_id: String,
        path: String,
        contents: Option<String>,
        written_at_ms: i64,
    },
    IntentExpressed {
        execution_status: TaskExecutionStatus,
        execution_mode: TaskExecutionMode,
        has_sandbox: bool,
        has_capsule: bool,
        intent: String,
        project: Project,
        operator_id: String,
        operator_label: String,
        agent_conversation_id: Option<String>,
    },
    // A task chosen for a start is claimed before any sandbox work begins. The task
    // stays Pending, so the claim — and not the execution status — is what says this
    // machine is already preparing it and no other caller may. The claim is spent by
    // the TurnStarted it produces, or given back by StartRelinquished.
    StartClaimed {
        claim_id: String,
        owner: String,
    },
    // A claim whose preparation ended without a run: the machine holding it has given
    // it back, and the next eligible caller may claim the task again.
    StartRelinquished {
        claim_id: String,
    },
    SandboxProvisioned {
        has_sandbox: bool,
        sandbox_id: String,
    },
    // A sandbox whose host is about to be grown, recorded before the script runs so
    // the identity survives a crash in the window between the mint and the record.
    // The name is the sandbox id, so a retry asks for the same host instead of
    // starting a second one for the same work.
    SandboxProvisioning {
        sandbox_id: String,
    },
    TurnStarted {
        execution_status: TaskExecutionStatus,
        turn_id: String,
        sandbox_id: String,
        execution_mode: TaskExecutionMode,
        #[serde(default)]
        answering_thread_id: Option<String>,
    },
    ControlRequested {
        requested_mode: TaskExecutionMode,
        turn_id: String,
    },
    TurnEnded {
        turn_id: String,
        outcome: TurnOutcome,
        exit_code: Option<i32>,
    },
    AgentModelObserved {
        model: String,
    },
    // Something for the agent that the turn it is in, or its next one, reads without a
    // turn being started for it: the operator's words to a task already working, a
    // reaction, a notice, pull requests changing under a running turn.
    Steer {
        #[serde(flatten)]
        cue: Cue,
    },
    // Something for the agent that starts its next turn. Written with the
    // ExecutionQueued that puts the stopped task back in line.
    Wake {
        #[serde(flatten)]
        cue: Cue,
    },
    PlanUpdated {
        steps: Vec<TaskPlanStep>,
    },
    ThreadOpened {
        thread: NewThread,
    },
    ThreadMessagePosted {
        thread_id: String,
        author: ThreadAuthor,
        body: String,
        // The durable identity of one reply, taken from the caller so a lost
        // acknowledgment can be retried without the message landing twice. Messages
        // the agent posts and the display's own ordering carry no such id.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    ThreadResolved {
        thread_id: String,
        by: ThreadAuthor,
        // The message that settled the thread, when the agent named one. A tracker
        // reads a closed thread as answered by whatever closed it, and only the agent
        // knows which of its own words closed a thread it withdrew unanswered.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resolving_message_id: Option<String>,
    },
    // A resolved thread asking again. Its own event, because a message in a thread
    // leaves it as open or as resolved as it was.
    ThreadReopened {
        thread_id: String,
        by: ThreadAuthor,
    },
    ReviewAccepted {
        thread_id: String,
    },
    PullRequestLinked {
        pull_request: PullRequest,
    },
    PullRequestObserved {
        observation: PullRequestObservation,
    },
    // What the agent was last told its pull requests look like. The next look is
    // compared with this and not with the last observation, because a change that
    // landed between the agent's own look and altitude's is one it has not seen.
    PullRequestsShown {
        pull_requests: String,
        #[serde(default)]
        is_nudge: bool,
    },
    ExecutionPaused {
        execution_status: TaskExecutionStatus,
        has_sandbox: bool,
        has_capsule: bool,
        execution_pause_reason: TaskExecutionPauseReason,
        capsule_path: String,
    },
    // The account's limit holding the task, recorded with the pause it explains: what
    // holds it and when it lets go, which is the one wait nobody has to clear.
    LimitHeld {
        window: AgentWindow,
        clears_at_ms: i64,
    },
    AgentUsageReported {
        cost_usd_micros: i64,
        has_provider_cost: bool,
        is_charged: bool,
    },
    UsageLimitsReported {
        usage_limits: UsageLimits,
    },
    ExecutionRecovered {
        execution_status: TaskExecutionStatus,
        has_sandbox: bool,
        has_capsule: bool,
        capsule_path: String,
    },
    CapsuleSaved {
        has_sandbox: bool,
        has_capsule: bool,
        capsule_path: String,
    },
    ExecutionFailed {
        execution_status: TaskExecutionStatus,
        error: String,
    },
    // The sending machine's record of a task leaving for `destination`.
    TransferStaged {
        transfer_id: String,
        destination: String,
        execution_status: TaskExecutionStatus,
        execution_pause_reason: TaskExecutionPauseReason,
        execution_mode: TaskExecutionMode,
        has_sandbox: bool,
        has_capsule: bool,
        capsule_path: Option<String>,
    },
    // The receiving machine's record of a task coming in from `source`, before it has
    // landed. Each end names the other by its role, so one history can hold both
    // ends of a move without a field that means a different machine on each.
    TransferArriving {
        transfer_id: String,
        source: String,
        // Bound for an HTTPS takeover: the exact remote task and owner this local
        // landing was staged for, so a reused transfer id cannot alias another task.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remote_task_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner: Option<String>,
        execution_status: TaskExecutionStatus,
        execution_pause_reason: TaskExecutionPauseReason,
        execution_mode: TaskExecutionMode,
        has_sandbox: bool,
        has_capsule: bool,
        capsule_path: Option<String>,
    },
    TransferLanded {
        transfer_id: String,
        execution_status: TaskExecutionStatus,
        execution_pause_reason: TaskExecutionPauseReason,
    },
    TransferCommitted {
        transfer_id: String,
        destination: String,
    },
    TransferAbandoned {
        transfer_id: String,
        execution_status: TaskExecutionStatus,
        execution_pause_reason: Option<TaskExecutionPauseReason>,
        has_capsule: bool,
        capsule_path: Option<String>,
    },
    ExecutionQueued {
        execution_status: TaskExecutionStatus,
        // What the run opens with, when something asked the task to move again.
        #[serde(default)]
        opening: Option<String>,
    },
    SandboxRemoved {
        has_sandbox: bool,
    },
    // A sandbox this machine owes a release: written with the pause that recorded its
    // capsule, before the sandbox is removed, so a crash in that window leaves an
    // obligation a later start retries instead of a sandbox nothing names. The id is
    // the source, not the task's current sandbox, so a resume cannot overwrite it.
    SandboxReleasing {
        sandbox_id: String,
    },
    // The release a `SandboxReleasing` asked for is done. A new source starts a new
    // obligation.
    SandboxReleased {
        sandbox_id: String,
    },
    CapsuleRemoved {
        has_capsule: bool,
    },
    TaskCompleted {
        execution_status: TaskExecutionStatus,
    },
    TaskArrivedFrom {
        address: String,
    },
    TaskHandedBack,
    TrackerIssueBound {
        issue: IssueCopy,
        #[serde(default)]
        delegation: Option<String>,
    },
    // Work asked for in a tracker discussion that belongs to no issue: a comment thread
    // on a document. The discussion is the delegation, and what was asked in it is the
    // task's intent.
    TrackerDiscussionBound {
        discussion: String,
    },
    TrackerSynced {
        event_count: usize,
        #[serde(default)]
        status: Option<TrackerStatus>,
    },
}

impl From<&AgentUsage> for TaskHistoryEvent {
    fn from(usage: &AgentUsage) -> Self {
        Self::AgentUsageReported {
            cost_usd_micros: usage.cost_usd_micros,
            has_provider_cost: usage.has_provider_cost,
            is_charged: usage.is_charged,
        }
    }
}

impl TaskHistoryEvent {
    pub(crate) fn is_machine_local(&self) -> bool {
        matches!(
            self,
            Self::CapsuleSaved { .. }
                | Self::TrackerSynced { .. }
                | Self::ExecutionRecovered { .. }
                | Self::ExecutionPaused { .. }
                | Self::TransferStaged { .. }
                | Self::TransferArriving { .. }
                | Self::TransferCommitted { .. }
                | Self::TransferLanded { .. }
                | Self::TransferAbandoned { .. }
                | Self::SandboxProvisioned { .. }
                | Self::SandboxProvisioning { .. }
                | Self::SandboxRemoved { .. }
                | Self::SandboxReleasing { .. }
                | Self::SandboxReleased { .. }
                | Self::CapsuleRemoved { .. }
                | Self::TaskArrivedFrom { .. }
                | Self::TaskHandedBack
        )
    }

    pub(crate) fn steer_or_wake(
        is_awake: bool,
        cue: Cue,
        opening: impl FnOnce(&Cue) -> String,
    ) -> Vec<Self> {
        if is_awake {
            return vec![Self::Steer { cue }];
        }
        let opening = opening(&cue);
        vec![
            Self::Wake { cue },
            Self::ExecutionQueued {
                execution_status: TaskExecutionStatus::Pending,
                opening: Some(opening),
            },
        ]
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Cue {
    Input {
        input: TaskInput,
    },
    Reply {
        thread_id: String,
        // The reply's own durable identity, shared with its message, so the
        // continuation a reply queued is discoverable from the reply itself rather
        // than by where it happens to sit in the log.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_id: Option<String>,
    },
}

impl Cue {
    pub fn input(&self) -> Option<&TaskInput> {
        match self {
            Self::Input { input } => Some(input),
            Self::Reply { .. } => None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskPlanStep {
    pub content: String,
    pub status: TaskPlanStatus,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskPlanStatus {
    Pending,
    InProgress,
    Completed,
    Canceled,
}

#[derive(Clone, Debug)]
pub struct ProjectMemoryFile {
    pub path: String,
    pub contents: Option<String>,
    pub at_ms: i64,
}
