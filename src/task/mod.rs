use crate::{
    agent::{AgentChannels, AgentEngines, AgentError, AgentKind, tool::AgentToolRegistry},
    config::{Config, InstallationIdentity},
    credentials::{Credentials, CredentialsError},
    isolation::{
        EnvironmentDescription, EnvironmentProgress, IsolationEngine, IsolationError, PortNotice,
        PortRelays, VsockRoute,
    },
    project::Project,
    tracker::{IssueReader, TrackerProvider},
    vcs::{self, Repository, VcsProviderKind, tools::VcsAgentTools},
};
use futures_util::future::BoxFuture;
use std::{
    collections::HashMap,
    collections::HashSet,
    error::Error,
    fmt, fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Mutex as AsyncMutex, broadcast};

use crate::remote::{TRANSCRIPT_FILE, WORK_PLAIN_FILE};
use uuid::Uuid;

#[cfg(any(test, debug_assertions, feature = "testkit"))]
use crate::isolation::ProfileRecipe;

mod agent;
pub(crate) mod checkpoint;
pub(crate) mod memory;
mod mirror;
pub mod picture;
mod run;
mod state;

use agent::tools::TaskAgentTools;
pub use run::runner::{ShellOpening, TaskExecutionUpdate, TaskRunner};
// What an awaitable run-to-rest hands back, so a one-shot caller can report the
// durable state it recorded without reaching into the runner's private modules.
pub(crate) use run::runner::TurnRest;

pub type HomeFuture = BoxFuture<'static, Result<(), String>>;

pub trait SendsTasksHome: Send + Sync {
    fn send_home(&self, task: Task) -> HomeFuture;
}
mod progress;
mod queue;
pub(crate) mod store;
pub use state::*;
pub use store::{Delivery, TaskDraft, TaskState, TaskStore, TransferStaging};

pub(crate) use mirror::tracker;
pub(crate) use tracker::{OwnTrackers, TrackerHost};

use progress::EnvironmentProgressRegistry;

pub struct TaskArrival {
    pub intent: String,
    pub project: Project,
    pub agent: AgentKind,
    pub conversation: Option<String>,
    pub history: Vec<(i64, TaskHistoryEvent)>,
    pub files: Option<PathBuf>,
    pub transfer_id: String,
    pub peer: String,
}

#[derive(Clone)]
pub struct TaskRecorder<E> {
    store: TaskState,
    isolation: E,
    checkpoints: Arc<checkpoint::Checkpoints>,
    attachments_dir: PathBuf,
    agents: AgentEngines,
    identity: InstallationIdentity,
    environment_progress: EnvironmentProgressRegistry,
    agent_channels: AgentChannels,
    port_relays: PortRelays,
    credentials: Credentials<E>,
    trackers: Option<Arc<dyn TrackerHost>>,
    issue_reader: Option<Arc<dyn IssueReader>>,
    thread_changes: broadcast::Sender<String>,
    review_cleanup: Arc<AsyncMutex<()>>,
    refused_status_syncs: Arc<Mutex<HashMap<String, usize>>>,
}

// What a task arrives with, filed under its own id until provisioning puts it in a
// sandbox. Moved rather than copied: this is the only copy of what came off the
// other machine, and a capsule can be hundreds of megabytes.
pub(crate) fn file_arrivals(source: &Path, arrivals: &Path) -> io::Result<()> {
    fs::create_dir_all(arrivals)?;
    for name in [WORK_PLAIN_FILE, TRANSCRIPT_FILE] {
        let from = source.join(name);
        if !from.is_file() {
            continue;
        }
        let to = arrivals.join(name);
        let _ = fs::remove_file(&to);
        fs::rename(&from, &to)?;
    }
    Ok(())
}

// A task that stopped is stopped, not asking anything: the thread it used to open
// made a state look like a question, so every resume had to remember to answer it.
// What an operator needs to know is the error, and the place they read it — the
// interface, or the session on the tracker — is the place that says it.
fn failure_events(error: String) -> [TaskHistoryEvent; 1] {
    [TaskHistoryEvent::ExecutionFailed {
        execution_status: TaskExecutionStatus::Failed,
        error,
    }]
}

fn capsule_name(task_id: &str) -> String {
    format!("task-{task_id}-{}", Uuid::new_v4())
}

// The task a capsule's file name says it was written for.
fn capsule_owner(name: &str) -> Option<&str> {
    let task_and_uuid = name.strip_prefix("task-")?;
    let split = task_and_uuid.len().checked_sub(37)?;
    let (task_id, uuid) = task_and_uuid.split_at(split);
    (uuid.starts_with('-') && Uuid::parse_str(&uuid[1..]).is_ok()).then_some(task_id)
}

fn run_ended(turn: &Turn, outcome: TurnOutcome, exit_code: Option<i32>) -> TaskHistoryEvent {
    TaskHistoryEvent::TurnEnded {
        turn_id: turn.id.clone(),
        outcome,
        exit_code,
    }
}

#[derive(Debug)]
pub enum TaskError {
    Database(sqlx::Error),
    HistoryData(serde_json::Error),
    OperationRejected(&'static str),
    // An operation the configured external store has not implemented. It names the
    // operation rather than falling back to another store, and it is raised before
    // the operation can change task state or release a workspace.
    #[allow(dead_code)]
    Unsupported(&'static str),
    MissingSandbox,
    MissingAgent,
    MissingProject,
}
impl fmt::Display for TaskError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => write!(formatter, "task database error: {error}"),
            Self::HistoryData(error) => write!(formatter, "invalid task history data: {error}"),
            Self::OperationRejected(reason) => formatter.write_str(reason),
            Self::Unsupported(operation) => write!(
                formatter,
                "the configured external task store does not support {operation} yet"
            ),
            Self::MissingSandbox => formatter.write_str("task has no running sandbox"),
            Self::MissingAgent => formatter.write_str("task has no agent harness"),
            Self::MissingProject => formatter.write_str("task has no recorded project"),
        }
    }
}
impl Error for TaskError {}

#[derive(Debug)]
pub enum TaskRecorderError {
    Agent(AgentError),
    Task(TaskError),
    Isolation(IsolationError),
    Checkpoint(checkpoint::CheckpointStoreError),
    AgentChannel(io::Error),
    RepositoryListing(String),
    Credentials(CredentialsError),
    // A sandbox the record names is on a machine that could not be reached. That is not
    // a verified loss: the task and its sandbox are kept, and recovery is expected to
    // try again once the machine is visible.
    SandboxUnreachable { task_id: String },
}
impl fmt::Display for TaskRecorderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Agent(error) => error.fmt(formatter),
            Self::Task(error) => error.fmt(formatter),
            Self::Isolation(error) => error.fmt(formatter),
            Self::Checkpoint(error) => write!(formatter, "checkpoint store error: {error}"),
            Self::AgentChannel(error) => write!(formatter, "agent channel error: {error}"),
            Self::RepositoryListing(error) => formatter.write_str(error),
            Self::Credentials(error) => error.fmt(formatter),
            Self::SandboxUnreachable { task_id } => {
                write!(formatter, "task {task_id}'s sandbox is not reachable")
            }
        }
    }
}
impl TaskRecorderError {
    // Whether recovery could not decide because the machine was not visible, as opposed
    // to a loss the record can act on.
    pub fn is_sandbox_unreachable(&self) -> bool {
        matches!(self, Self::SandboxUnreachable { .. })
    }
}
impl Error for TaskRecorderError {}

// Execution policy consumes recorded values; the store does not infer these decisions.

pub use queue::{QueuePlace, Start};
pub(crate) use queue::{is_due, place_in_queue, tasks_waiting_for_room, waits_for_room};

fn should_resume(task: &Task) -> bool {
    matches!(
        task.facts.execution_status,
        TaskExecutionStatus::Pending | TaskExecutionStatus::Running
    ) || (task.facts.execution_status == TaskExecutionStatus::Paused
        && matches!(
            task.facts.execution_pause_reason,
            Some(TaskExecutionPauseReason::ApplicationShutdown)
        ))
}

fn should_suspend(task: &Task) -> bool {
    task.facts.has_sandbox
        && matches!(
            task.facts.execution_status,
            TaskExecutionStatus::Running | TaskExecutionStatus::Failed
        )
}

impl<E> TaskRecorder<E>
where
    E: IsolationEngine + Clone + 'static,
{
    pub(crate) fn new(
        store: TaskState,
        isolation: E,
        config: Config,
        agents: AgentEngines,
        identity: InstallationIdentity,
    ) -> Self {
        let port_relays = PortRelays::new(config.agent_channel_dir());
        Self {
            store,
            checkpoints: Arc::new(checkpoint::Checkpoints::local(config.capsules_dir())),
            attachments_dir: config.attachments_dir(),
            agent_channels: AgentChannels::new(config.agent_channel_dir()),
            port_relays: port_relays.clone(),
            credentials: Credentials::new(isolation.clone(), config, agents.clone(), port_relays),
            isolation,
            agents,
            identity,
            environment_progress: EnvironmentProgressRegistry::default(),
            trackers: None,
            issue_reader: None,
            // Small on purpose: a receiver that falls behind more than this has
            // missed changes it can read from the store anyway.
            thread_changes: broadcast::channel(32).0,
            review_cleanup: Arc::new(AsyncMutex::new(())),
            refused_status_syncs: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn subscribe_thread_changes(&self) -> broadcast::Receiver<String> {
        self.thread_changes.subscribe()
    }

    pub async fn task(&self, id: &str) -> Result<Option<Task>, TaskRecorderError> {
        self.store.get(id).await.map_err(TaskRecorderError::Task)
    }

    pub fn credentials(&self) -> &Credentials<E> {
        &self.credentials
    }

    pub async fn repositories(
        &self,
        kind: VcsProviderKind,
    ) -> Result<Vec<Repository>, TaskRecorderError> {
        vcs::listing::repositories(&self.isolation, kind)
            .await
            .map_err(|error| TaskRecorderError::RepositoryListing(error.to_string()))
    }

    pub fn with_trackers(mut self, trackers: Arc<dyn TrackerHost>) -> Self {
        self.trackers = Some(trackers);
        self
    }

    // A profile's recipe a test put in place of the installed one, so a task can be
    // provisioned without a harness or a version-control client being installed on
    // the machine first.
    #[cfg(any(test, debug_assertions, feature = "testkit"))]
    pub fn override_recipe(&mut self, profile: &str, recipe: ProfileRecipe) {
        self.credentials.override_recipe(profile, recipe);
    }

    // Write a portable capture through an external store. The local store keeps the
    // staging directory and answers for any reference written before this one existed.
    pub fn with_checkpoints(mut self, checkpoints: checkpoint::Checkpoints) -> Self {
        self.checkpoints = Arc::new(checkpoints);
        self
    }

    pub fn with_issue_reader(mut self, reader: Option<Arc<dyn IssueReader>>) -> Self {
        self.issue_reader = reader;
        self
    }

    pub fn tracker_connectable(&self, credential: &str) -> Option<Arc<dyn TrackerProvider>> {
        self.trackers
            .as_ref()
            .and_then(|host| host.connectable(&self.identity.id, credential))
    }

    pub fn tracker_for(&self, credential: &str) -> Option<Arc<dyn TrackerProvider>> {
        self.trackers
            .as_ref()
            .and_then(|host| host.for_credential(&self.identity.id, credential))
    }

    fn agent_tools(&self, task_id: &str) -> AgentToolRegistry {
        let mut tools = AgentToolRegistry::new();
        tools.register(TaskAgentTools::new(
            self.store.clone(),
            task_id.to_owned(),
            self.issue_reader.clone(),
            self.thread_changes.clone(),
            Some(Arc::new(self.isolation.clone())),
            self.attachments_dir.clone(),
        ));
        tools.register(VcsAgentTools::new(self.store.clone(), task_id.to_owned()));
        tools
    }

    // Pictures are named by the bodies that carry them, so what nothing names is
    // nothing. Run when the application starts: it is the only moment every body is
    // known and none is being written. Every recorded body is asked, because a deferred
    // review holds the same body a thread does, and a picture named by either is live.
    pub async fn sweep_pictures(&self) -> Result<usize, TaskRecorderError> {
        let mut keep = HashSet::new();
        for payload in self
            .store
            .payloads()
            .await
            .map_err(TaskRecorderError::Task)?
        {
            keep.extend(picture::take(&payload).1.into_iter().map(|named| named.id));
        }
        picture::sweep(&self.attachments_dir, &keep).map_err(|_| {
            TaskRecorderError::Task(TaskError::OperationRejected("could not sweep pictures"))
        })
    }

    // A capsule is the task's only while the task names it, and a few endings write one
    // that nothing goes on to name: a turn that lost to a stop, a write that failed after
    // the file was whole, a machine that went down between the two. The record says which
    // capsules are live, so the rest are what is left over.
    //
    // Only files altitude named, and only by name: the providers that write a capsule as
    // one file own it outright, while a microVM snapshot is a directory its runtime
    // indexes, beside lock files of its own; and a data directory that moved keeps its
    // names but not its paths. A file written since `written_before` may be a capsule
    // whose task has not named it yet, and so may one newer than everything its task has
    // recorded: a machine that stopped between keeping a capsule and recording it leaves
    // the only copy of that work, which waits until the task moves on.
    pub async fn sweep_capsules(
        &self,
        written_before: SystemTime,
    ) -> Result<usize, TaskRecorderError> {
        let mut named = HashSet::new();
        let mut last_moved_ms = HashMap::new();
        for task in self.list().await? {
            last_moved_ms.insert(task.id.clone(), task.facts.shown_updated_at_ms);
            let Some(path) = task
                .facts
                .capsule_path
                .clone()
                .filter(|_| task.facts.has_capsule)
            else {
                continue;
            };
            // Work the tracker ended is never resumed, and an ending from before that was
            // understood still holds its workspace. Releasing it here is the same
            // retirement a new ending gets, minus failing a task whose capsule cannot be
            // found: that capsule is gone either way.
            if task
                .facts
                .execution_pause_reason
                .as_ref()
                .is_some_and(TaskExecutionPauseReason::is_out_of_play)
            {
                match self.remove_checkpoint(&path).await {
                    Ok(()) => {
                        self.record(
                            &task.id,
                            &[TaskHistoryEvent::CapsuleRemoved { has_capsule: false }],
                        )
                        .await?;
                        continue;
                    }
                    Err(error) => {
                        tracing::warn!(task_id = %task.id, %error, "could not release the capsule of work the tracker ended");
                    }
                }
            }
            if let Some(name) = checkpoint::CheckpointRef::parse(&path).file_name() {
                named.insert(name);
            }
        }
        let entries = match fs::read_dir(self.checkpoints.staging_dir()) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(error) => {
                return Err(TaskRecorderError::Isolation(IsolationError::new(format!(
                    "{}: {error}",
                    self.checkpoints.staging_dir().display()
                ))));
            }
        };
        let mut swept = 0;
        for entry in entries.flatten() {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let name = entry.file_name();
            let Some(name_text) = name.to_str() else {
                continue;
            };
            let Ok(modified) = metadata.modified() else {
                continue;
            };
            let superseded = match capsule_owner(name_text) {
                Some(task_id) => last_moved_ms.get(task_id).is_none_or(|moved_ms| {
                    modified
                        .duration_since(UNIX_EPOCH)
                        .is_ok_and(|age| (age.as_millis() as i64) < *moved_ms)
                }),
                // A capture still arriving is written beside the capsules under a
                // temporary name.
                None => name_text.starts_with(".tmp"),
            };
            let left_over = metadata.is_file()
                && !named.contains(name_text)
                && modified < written_before
                && superseded;
            if !left_over {
                continue;
            }
            match fs::remove_file(entry.path()) {
                Ok(()) => swept += 1,
                Err(error) => {
                    tracing::warn!(%error, path = %entry.path().display(), "could not sweep a capsule nothing names")
                }
            }
        }
        Ok(swept)
    }

    pub(crate) fn bind_agent_channel(&self, task_id: &str) -> Result<PathBuf, TaskRecorderError> {
        self.agent_channels
            .bind(task_id, self.agent_tools(task_id))
            .map_err(TaskRecorderError::AgentChannel)
    }

    pub(crate) fn release_agent_channel(&self, task_id: &str) {
        self.agent_channels.release(task_id);
    }

    pub(crate) fn relay_channel(&self, sandbox_id: &str) -> VsockRoute {
        self.port_relays.channel(sandbox_id)
    }

    pub(crate) fn bind_ports(&self, sandbox_id: &str) -> Result<(), TaskRecorderError> {
        self.port_relays
            .bind(sandbox_id)
            .map(|_| ())
            .map_err(|error| TaskRecorderError::Isolation(IsolationError::new(error.to_string())))
    }

    pub fn port_notices(&self) -> broadcast::Receiver<PortNotice> {
        self.port_relays.subscribe()
    }

    pub(crate) fn release_ports(&self, task: &Task) {
        if let Some(sandbox_id) = &task.facts.sandbox_id {
            self.port_relays.release(sandbox_id);
        }
    }

    pub fn environment_builds(&self) -> HashMap<String, EnvironmentProgress> {
        self.environment_progress.published()
    }
    pub fn environment_step(&self, task_id: &str) -> Option<EnvironmentProgress> {
        self.environment_progress.step(task_id)
    }
    pub async fn list(&self) -> Result<Vec<Task>, TaskRecorderError> {
        self.store.list().await.map_err(TaskRecorderError::Task)
    }
    pub async fn list_in_play(&self) -> Result<Vec<Task>, TaskRecorderError> {
        self.store.in_play().await.map_err(TaskRecorderError::Task)
    }
    pub fn base_description(&self) -> Option<EnvironmentDescription> {
        self.isolation.base_description()
    }
}
