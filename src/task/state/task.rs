use super::*;

impl TaskFacts {
    pub fn waits_on_operator(&self) -> bool {
        self.leading_thread
            .as_ref()
            .is_some_and(LeadingThread::waits_on_operator)
    }

    // A task whose turn is running or about to: what reaches it now is read by that
    // turn rather than starting one of its own.
    pub fn is_awake(&self) -> bool {
        is_awake_facts(&self.execution_status)
    }
}

// The same rule for a caller that has only the status, so a store projecting a subset
// of a task decides whether a reply steers or wakes exactly as a whole task does.
pub(crate) fn is_awake_facts(execution_status: &TaskExecutionStatus) -> bool {
    matches!(
        execution_status,
        TaskExecutionStatus::Running | TaskExecutionStatus::Pending
    )
}

#[derive(Clone, Debug)]
pub struct Task {
    pub id: String,
    pub agent_kind: Option<AgentKind>,
    pub host: String,
    pub pull_requests: Vec<PullRequest>,
    pub pull_request_observations: Vec<PullRequestObservation>,
    pub facts: TaskFacts,
}

impl Task {
    // A task stopped on its pull requests: its turn ended with what is left waiting on
    // them, and nothing of it is the operator's.
    pub fn waits_on_pull_requests(&self) -> bool {
        self.facts.execution_status == TaskExecutionStatus::Paused
            && self.facts.execution_pause_reason
                == Some(TaskExecutionPauseReason::AwaitingReviewChecks)
    }

    // A task's pull requests are watched for its agent while it works, while it waits on
    // them and while it waits on the operator: what they say next is the agent's to act
    // on in every case.
    pub fn watches_pull_requests(&self) -> bool {
        (self.facts.is_awake()
            || self.facts.execution_status == TaskExecutionStatus::Paused
                && matches!(
                    self.facts.execution_pause_reason,
                    Some(
                        TaskExecutionPauseReason::AwaitingReviewChecks
                            | TaskExecutionPauseReason::AwaitingOperator
                    )
                ))
            && !self.facts.accepted
            && !self.facts.is_borrowed()
            && !self.pull_requests.is_empty()
    }

    // Whether a linked pull request is still somewhere the agent's work can land. One
    // never looked at counts: a pull request pushed in the turn that just ended is
    // exactly the one whose checks have not been read yet.
    pub fn has_open_pull_requests(&self) -> bool {
        self.open_pull_requests().next().is_some()
    }

    pub(crate) fn open_pull_requests(&self) -> impl Iterator<Item = &PullRequest> {
        self.pull_requests.iter().filter(|pull_request| {
            !self.pull_request_observations.iter().any(|observation| {
                observation.pull_request_id == pull_request.id
                    && observation.state.merge_state.is_terminal()
            })
        })
    }
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct TaskFacts {
    pub accepted: bool,
    pub created_at_ms: i64,
    pub shown_updated_at_ms: i64,
    pub intent: String,
    pub title: Option<String>,
    pub operator_id: Option<String>,
    pub operator_label: Option<String>,
    #[sqlx(json(nullable))]
    pub project: Option<Project>,
    pub agent_conversation_id: Option<String>,
    pub model: Option<String>,
    #[sqlx(json(nullable))]
    pub plan: Option<Vec<TaskPlanStep>>,
    pub execution_status: TaskExecutionStatus,
    pub execution_pause_reason: Option<TaskExecutionPauseReason>,
    pub execution_mode: TaskExecutionMode,
    pub sandbox_id: Option<String>,
    pub has_sandbox: bool,
    // A source sandbox the machine still owes a release, from a pause whose capsule
    // was recorded before the sandbox was removed. Separate from `sandbox_id`, which
    // a resume overwrites with the new sandbox.
    pub releasing_sandbox_id: Option<String>,
    // A sandbox whose host was about to be grown and whose outcome is not yet
    // recorded. A start reuses this identity rather than minting another, so a
    // retry reconciles with the same host instead of starting a second one.
    pub launching_sandbox_id: Option<String>,
    pub capsule_path: Option<String>,
    pub has_capsule: bool,
    // When the account's limit clears, and which of its windows ran out. Read as a
    // time and not a switch: a task is held only while a pause says it is waiting on
    // one, because a value left behind by a later pause would otherwise hold work
    // nobody is waiting on.
    pub resumes_at_ms: Option<i64>,
    pub limit_window: Option<AgentWindow>,
    // What this task has spent, as its harnesses counted it. A sum of every run's
    // report, because a run is what a harness knows the cost of.
    #[sqlx(json)]
    pub usage: TaskUsage,
    // The account this task's credential runs on, as its harness last said. A reading
    // and not a state: it is as old as the run that took it, and the interface says so.
    #[sqlx(json(nullable))]
    pub usage_limits: Option<UsageLimits>,
    pub last_error: Option<String>,
    #[sqlx(json(nullable))]
    pub latest_operator_message: Option<ThreadMessage>,
    #[sqlx(json(nullable))]
    pub tracker_issue: Option<IssueReference>,
    // None means no delegation asked for this task, never one that is unknown: it is
    // what keeps local work out of every question about delegations.
    pub tracker_delegation: Option<String>,
    // The machine this task was carried from to be worked at a desk here. Its work
    // belongs there: it runs only while a person holds it, and it goes back when
    // they stop.
    pub arrived_from: Option<String>,
    #[sqlx(default)]
    pub tracker_status: Option<TrackerStatus>,
    // The ask the task is in the middle of, read once from the threads so the row, the
    // pause and the agent all read the same answer to "does this wait on them?".
    #[sqlx(json(nullable))]
    pub leading_thread: Option<LeadingThread>,
    // The start claim a task is holding while its sandbox is prepared. A task that is
    // not Pending holds no claim even when one is recorded, because the run that
    // claim produced is what moved it on.
    #[sqlx(json(nullable))]
    pub start_claim: Option<StartClaim>,
    // What the run that is starting opens with, said by whatever queued the task.
    pub opening: Option<String>,
    #[sqlx(json)]
    pub pending_inputs: Vec<TaskInput>,
    #[sqlx(json)]
    pub pending_replies: Vec<PendingReply>,
}

impl TaskFacts {
    // A borrowed task is here for a desk, not for the queue: nothing carried to this
    // machine is this machine's to schedule.
    pub fn is_borrowed(&self) -> bool {
        self.arrived_from.is_some()
    }

    pub fn active_start_claim(&self) -> Option<&StartClaim> {
        if self.execution_status == TaskExecutionStatus::Pending {
            self.start_claim.as_ref()
        } else {
            None
        }
    }
}

#[derive(Clone, Debug)]
pub struct TaskAgentTurnContext {
    pub task_id: String,
    pub title: String,
    pub host: String,
    pub project: Option<Project>,
    pub agent: Option<AgentKind>,
    pub model: Option<String>,
    pub plan: Vec<TaskPlanStep>,
    pub execution_status: TaskExecutionStatus,
    pub execution_mode: TaskExecutionMode,
    pub leading_thread: Option<LeadingThread>,
    pub last_error: Option<String>,
    pub datetime: String,
    pub latest_operator_message: Option<ThreadMessage>,
    pub pull_request_observations: Vec<PullRequestObservation>,
    pub pending_inputs: Vec<TaskInput>,
    pub pending_replies: Vec<PendingReply>,
    // The account this project's work is contributed as, which is the one person
    // whose review the agent may answer.
    pub vcs_account: Option<String>,
    // A rule the task itself shows is unmet, so the turn says so rather than a
    // second model call being spent finding out.
    pub title_missing: bool,
}

impl fmt::Display for TaskAgentTurnContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            formatter,
            "task_id={}; title={:?}; harness={}; model={}; host={}; project={}",
            self.task_id,
            self.title,
            self.agent
                .map(|kind| kind.to_string())
                .unwrap_or_else(|| "none".into()),
            self.model.as_deref().unwrap_or("unknown"),
            self.host,
            self.project
                .as_ref()
                .map(|project| project.name.as_str())
                .unwrap_or("none"),
        )?;
        if let Some(project) = &self.project {
            if let Some(repository) = &project.repository {
                write!(formatter, "repository={repository}; ")?;
            }
            if let Some(checkout) = project.checkout_path() {
                write!(formatter, "checkout={checkout}; ")?;
            }
            writeln!(
                formatter,
                "project_brief=/altitude/project.md; rules=/altitude/rules.md"
            )?;
        }
        writeln!(
            formatter,
            "execution_status={:?}; execution_mode={:?}; ask={:?}; last_error={}",
            self.execution_status,
            self.execution_mode,
            self.leading_thread,
            self.last_error.as_deref().unwrap_or("none"),
        )?;
        write!(formatter, "current_datetime={}", self.datetime)?;
        if !self.plan.is_empty() {
            write!(formatter, "\nplan=")?;
            for (index, step) in self.plan.iter().enumerate() {
                if index > 0 {
                    write!(formatter, "; ")?;
                }
                write!(formatter, "{:?}: {}", step.status, step.content)?;
            }
        }
        if let Some(message) = &self.latest_operator_message {
            write!(
                formatter,
                "\nlatest_operator_message={}",
                serde_json::to_string(message).map_err(|_| fmt::Error)?
            )?;
        }
        if self.pull_request_observations.is_empty() {
            return Ok(());
        }
        write!(formatter, "\npull_requests=")?;
        for (index, observation) in self.pull_request_observations.iter().enumerate() {
            if index > 0 {
                write!(formatter, "; ")?;
            }
            write!(
                formatter,
                "{} @ {}: {}",
                observation.pull_request_id, observation.state.head_sha, observation.summary
            )?;
        }
        Ok(())
    }
}

const TITLE_LIMIT: usize = 48;

pub fn normalize_title(title: &str) -> Option<String> {
    let collapsed = title.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    if collapsed.chars().count() <= TITLE_LIMIT {
        return Some(collapsed);
    }
    let mut short = String::new();
    for word in collapsed.split(' ') {
        let separator = usize::from(!short.is_empty());
        if short.chars().count() + separator + word.chars().count() > TITLE_LIMIT {
            break;
        }
        if separator == 1 {
            short.push(' ');
        }
        short.push_str(word);
    }
    // A single word longer than the limit is cut, because a title with no words
    // in it is worse than a truncated one.
    if short.is_empty() {
        return Some(collapsed.chars().take(TITLE_LIMIT).collect());
    }
    Some(short)
}

impl Task {
    pub fn operator_id(&self) -> Option<&str> {
        self.facts.operator_id.as_deref()
    }

    pub fn title(&self) -> &str {
        self.facts
            .title
            .as_deref()
            .unwrap_or_else(|| id::name(&self.id))
    }

    pub fn project(&self) -> Option<&Project> {
        self.facts.project.as_ref()
    }

    pub fn turn_context(&self, execution_mode: TaskExecutionMode) -> TaskAgentTurnContext {
        TaskAgentTurnContext {
            task_id: self.id.clone(),
            title: self.title().to_owned(),
            host: self.host.clone(),
            project: self.facts.project.clone(),
            agent: self.agent_kind,
            model: self.facts.model.clone(),
            plan: self.facts.plan.clone().unwrap_or_default(),
            execution_status: TaskExecutionStatus::Running,
            execution_mode,
            leading_thread: self.facts.leading_thread.clone(),
            last_error: self.facts.last_error.clone(),
            datetime: Local::now().to_rfc3339_opts(SecondsFormat::Secs, true),
            latest_operator_message: self.facts.latest_operator_message.clone(),
            pull_request_observations: self.pull_request_observations.clone(),
            pending_inputs: self.facts.pending_inputs.clone(),
            pending_replies: self.facts.pending_replies.clone(),
            vcs_account: None,
            title_missing: self.facts.title.is_none(),
        }
    }

    pub fn session_agent(&self) -> Option<String> {
        let harness = self
            .agent_kind
            .map(|kind| kind.to_string().to_ascii_lowercase());
        let model = self.facts.model.as_deref().map(|model| {
            model
                .rsplit('/')
                .next()
                .unwrap_or(model)
                .to_ascii_lowercase()
        });
        match (harness, model) {
            (Some(harness), Some(model)) => Some(format!("{harness}-{model}")),
            (Some(harness), None) => Some(harness),
            (None, Some(model)) => Some(model),
            (None, None) => None,
        }
    }
}
