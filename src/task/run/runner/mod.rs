use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, Ordering},
    sync::{Arc, Mutex, MutexGuard},
    time::SystemTime,
};

use uuid::Uuid;

use crate::remote::TransferProgress;
use crate::task::{ProjectMemoryFile, SendsTasksHome, Thread};
use tokio::sync::{RwLock, mpsc};

use crate::{
    agent::Activity,
    isolation::{Command, IsolationEngine, OutputStream},
    task::mirror::pull_requests::PullRequestWatchers,
    task::{
        QueuePlace, Start, Task, TaskError, TaskExecutionMode, TaskHistoryEvent, TaskRecorder,
        TaskRecorderError, tasks_waiting_for_room,
    },
};

mod admission;
mod control;
mod lifecycle;
mod pull_requests;
mod shell;
mod terminal;
mod transfer;
mod watching;

use pull_requests::LastLook;
pub use shell::ShellOpening;
use shell::TaskShells;
use terminal::CachedTerminalOutput;
pub(crate) use watching::TurnRest;

pub enum TaskExecutionUpdate {
    HandingBack {
        task_id: String,
        address: String,
        transfer: TransferProgress,
    },
    HandedBack(String, Result<(), String>),
    Created(Result<Task, TaskRecorderError>),
    Started(Result<Task, TaskRecorderError>),
    Finished(String, Result<Task, TaskRecorderError>),
    Removed(String, Result<(), TaskRecorderError>),
    // A reply or a resolution the operator asked for could not be recorded. Nothing
    // about the task changed, so it carries no task, only what went wrong.
    ThreadActionFailed(TaskRecorderError),
    Output {
        task_id: String,
        stream: OutputStream,
        bytes: Vec<u8>,
    },
    OperatorReady(Task),
    // What the agent is doing right now, for anyone watching. Not history: it
    // is replaced by the next one and means nothing once the run ends.
    Activity {
        task_id: String,
        activity: Activity,
    },
    // What the shell the operator opened in a sandbox has to say, which is not the
    // task saying anything.
    ShellOutput {
        task_id: String,
        bytes: Vec<u8>,
    },
    // The shell ended by itself — the operator typed `exit`, or bash died. It is not
    // the take-over ending, so the terminal under it is what comes back.
    ShellEnded {
        task_id: String,
    },
}

#[derive(Clone)]
pub struct TaskRunner<E> {
    recorder: TaskRecorder<E>,
    admission_enabled: Arc<AtomicBool>,
    // Held for the whole of one admission pass, so a stop that has just closed
    // admission waits for the pass already claiming work instead of reading a task
    // list that misses it.
    admitting: Arc<RwLock<()>>,
    yields_after_turn: bool,
    // Whether the periodic watchers have been started, so a runner started twice does
    // not leave two of each behind.
    watching: Arc<AtomicBool>,
    events: mpsc::UnboundedSender<TaskExecutionUpdate>,
    runs: Arc<Mutex<HashMap<String, ActiveTurn>>>,
    control_requests: Arc<Mutex<HashMap<String, RequestedControl>>>,
    terminal_output: Arc<Mutex<HashMap<String, CachedTerminalOutput>>>,
    shells: TaskShells,
    // The newest line each running agent produced. Read by the interface and by a
    // tracker reporting on this machine, which is the same fact told twice.
    current_activity: Arc<Mutex<HashMap<String, Activity>>>,
    // What this process calls itself on a claim it records. It is the one thing that
    // lets a claim left behind be attributed to the run that made it.
    start_owner: Arc<str>,
    watchers: Arc<PullRequestWatchers<E>>,
    // Kept in memory only: a restart forgets a change still settling, and the first
    // look after it shows the change at once.
    last_looks: Arc<Mutex<HashMap<String, LastLook>>>,
    sends_home: Arc<Mutex<Option<Arc<dyn SendsTasksHome>>>>,
    // Whatever this process writes is newer than this, which is how a sweep tells a
    // capsule left by an earlier run from one a stop is writing now.
    started_at: SystemTime,
}

struct ActiveTurn {
    commands: mpsc::UnboundedSender<Command>,
    turn_id: String,
    suspending: bool,
}

struct RequestedControl {
    turn_id: String,
    requested_mode: TaskExecutionMode,
}

impl<E> TaskRunner<E>
where
    E: IsolationEngine + Clone + 'static,
{
    // Built dormant under every interface: nothing is scheduled until the sandbox runtime
    // can make a sandbox and the tasks this machine held are recovered, which `resume`
    // does once, the same way under the TUI and under serve. Construction starts
    // nothing, so a caller can handle a command and return without a scheduler left
    // behind.
    pub fn new(recorder: TaskRecorder<E>) -> (Self, mpsc::UnboundedReceiver<TaskExecutionUpdate>) {
        Self::with_admission(recorder, false)
    }

    pub(crate) fn for_one_turn(
        recorder: TaskRecorder<E>,
    ) -> (Self, mpsc::UnboundedReceiver<TaskExecutionUpdate>) {
        let (mut runner, updates) = Self::new(recorder);
        runner.yields_after_turn = true;
        (runner, updates)
    }

    // The start every interface shares once the runtime is ready. Pictures nothing names
    // are swept while no turn can be naming one, the tasks this machine held are
    // recovered, and admission opens. A caller that owns a shared store can split the
    // two: `recover` first, decide whether recovery settled, and only then open.
    pub async fn resume(&self) -> Vec<Result<Task, TaskRecorderError>> {
        let recovered = self.recover().await;
        self.enable_admission();
        recovered
    }

    // The recovery half of `resume`, without opening admission: sweeping what nothing
    // names and settling what a previous process left behind.
    pub(crate) async fn recover(&self) -> Vec<Result<Task, TaskRecorderError>> {
        match self.recorder.sweep_pictures().await {
            Ok(0) => {}
            Ok(swept) => tracing::info!(swept, "swept pictures nothing names"),
            Err(error) => tracing::warn!(%error, "pictures could not be swept"),
        }
        match self.recorder.sweep_capsules(self.started_at).await {
            Ok(0) => {}
            Ok(swept) => tracing::info!(swept, "swept capsules nothing names"),
            Err(error) => tracing::warn!(%error, "capsules could not be swept"),
        }
        self.recorder.recover_all().await
    }

    fn with_admission(
        recorder: TaskRecorder<E>,
        enabled: bool,
    ) -> (Self, mpsc::UnboundedReceiver<TaskExecutionUpdate>) {
        let (events, receiver) = mpsc::unbounded_channel();
        let watchers = Arc::new(PullRequestWatchers::new(recorder.clone()));
        let runner = Self {
            recorder,
            admission_enabled: Arc::new(AtomicBool::new(enabled)),
            admitting: Arc::new(RwLock::new(())),
            yields_after_turn: false,
            watching: Arc::new(AtomicBool::new(false)),
            events,
            runs: Arc::new(Mutex::new(HashMap::new())),
            control_requests: Arc::new(Mutex::new(HashMap::new())),
            terminal_output: Arc::new(Mutex::new(HashMap::new())),
            shells: TaskShells::default(),
            current_activity: Arc::new(Mutex::new(HashMap::new())),
            start_owner: Arc::from(Uuid::new_v4().to_string()),
            watchers,
            last_looks: Arc::new(Mutex::new(HashMap::new())),
            sends_home: Arc::new(Mutex::new(None)),
            started_at: SystemTime::now(),
        };
        (runner, receiver)
    }

    // The periodic work only a resident host does: sampling the machine so room opens
    // as it frees, and observing the pull requests tasks wait on. A dormant
    // host starts neither, and a runner already watching starts nothing a second time.
    fn watch_for_work(&self) {
        if self.watching.swap(true, Ordering::AcqRel) {
            return;
        }
        self.watch_pressure();
        self.watch_pull_requests();
    }

    pub async fn task(&self, task_id: &str) -> Result<Option<Task>, TaskRecorderError> {
        self.recorder.task(task_id).await
    }

    // Where every task waiting for room stands, read once for the whole queue. A
    // client cannot number the queue a machine is serving: the order is the order the
    // machine takes them in, so the machine is where the answer comes from.
    pub fn places(&self, tasks: &[Task]) -> HashMap<String, QueuePlace> {
        let holding = self.pressure();
        let on_machine = tasks.iter().filter(|task| task.facts.has_sandbox).count();
        tasks_waiting_for_room(tasks)
            .into_iter()
            .enumerate()
            .map(|(ahead, task)| {
                let start = task.facts.active_start_claim().is_some().then(|| {
                    match self.recorder.environment_step(&task.id) {
                        Some(progress) => Start::Building(progress),
                        None => Start::Provisioning,
                    }
                });
                (
                    task.id.clone(),
                    QueuePlace {
                        ahead,
                        on_machine,
                        holding,
                        start,
                    },
                )
            })
            .collect()
    }

    pub async fn queue_places(&self) -> Result<HashMap<String, QueuePlace>, TaskRecorderError> {
        let tasks = self.recorder.list_in_play().await?;
        Ok(self.places(&tasks))
    }

    pub async fn list(&self) -> Result<Vec<Task>, TaskRecorderError> {
        self.recorder.list().await
    }

    pub async fn events(
        &self,
        task_id: &str,
    ) -> Result<Vec<(i64, TaskHistoryEvent)>, TaskRecorderError> {
        self.recorder.events(task_id).await
    }

    pub async fn project_memory_state(
        &self,
        project_id: &str,
    ) -> Result<Vec<ProjectMemoryFile>, TaskRecorderError> {
        self.recorder.project_memory_state(project_id).await
    }

    pub async fn capture_project_memory(
        &self,
        owner: Option<&str>,
        task_id: &str,
        project_id: &str,
    ) {
        self.recorder
            .capture_project_memory(owner, task_id, project_id)
            .await
    }

    pub async fn threads(&self, task_id: &str) -> Result<Vec<Thread>, TaskRecorderError> {
        self.recorder.threads(task_id).await
    }

    pub async fn reply(
        &self,
        task_id: &str,
        thread_id: &str,
        answer: String,
    ) -> Result<(), TaskRecorderError> {
        self.recorder
            .reply_in_thread(task_id, thread_id, answer)
            .await?;
        self.admit();
        Ok(())
    }

    // The operator's reply, proven against the task's owner. A transport says who is
    // asking; the task says whether they may, so the rule lives below any one link.
    // The store proves it in the same transaction that records the reply; the resident
    // host adds the admission wake that only a driver has. `reply_id` is the caller's
    // identity for one reply, so its own retry lands once; absent, the store mints one
    // and no idempotency is promised across that caller.
    pub async fn reply_for_operator(
        &self,
        operator: &str,
        task_id: &str,
        thread_id: &str,
        reply_id: Option<String>,
        answer: String,
    ) -> Result<(), TaskRecorderError> {
        self.recorder
            .reply_in_thread_as(operator, task_id, thread_id, answer, reply_id)
            .await?;
        self.admit();
        Ok(())
    }

    // The task a thread belongs to, proven to be the operator's and still in play. A
    // removed task keeps its threads readable, so being in the list is the check that
    // it is still active. This guards resolve and accept, whose own writes already ask
    // for the state they need.
    pub async fn task_for_thread(
        &self,
        operator: &str,
        task_id: &str,
        thread_id: &str,
    ) -> Result<Task, TaskRecorderError> {
        let task = self
            .recorder
            .task_for_thread(task_id, thread_id)
            .await?
            .ok_or(TaskRecorderError::Task(TaskError::OperationRejected(
                "this task is no longer active",
            )))?;
        if task.operator_id() != Some(operator) {
            return Err(TaskRecorderError::Task(TaskError::OperationRejected(
                "this task belongs to another operator",
            )));
        }
        if !self.list().await?.iter().any(|active| active.id == task.id) {
            return Err(TaskRecorderError::Task(TaskError::OperationRejected(
                "this task is no longer active",
            )));
        }
        Ok(task)
    }

    pub async fn resolve_and_resume(
        &self,
        task_id: &str,
        thread_id: &str,
    ) -> Result<(), TaskRecorderError> {
        self.recorder.resolve_and_resume(task_id, thread_id).await?;
        self.admit();
        Ok(())
    }

    pub async fn reopen_thread(
        &self,
        task_id: &str,
        thread_id: &str,
    ) -> Result<(), TaskRecorderError> {
        self.recorder.reopen_thread(task_id, thread_id).await?;
        Ok(())
    }

    pub async fn express_input(
        &self,
        task_id: &str,
        body: String,
    ) -> Result<(), TaskRecorderError> {
        self.recorder.express_input(task_id, body).await?;
        self.admit();
        Ok(())
    }

    // The same plain message from a transport that says who is asking. The store
    // proves the task is still kept and theirs in the transaction that records the
    // message; the resident host adds the admission wake that only a driver has. A
    // caller-owned delivery id makes a retry of the same message land once.
    pub async fn express_input_for_operator(
        &self,
        operator: &str,
        task_id: &str,
        body: String,
        delivery_id: Option<&str>,
    ) -> Result<(), TaskRecorderError> {
        self.recorder
            .express_input_as(operator, task_id, body, delivery_id)
            .await?;
        self.admit();
        Ok(())
    }

    // Accepting is the end of a task whichever door it came through, and the ending is
    // announced here rather than by whoever asked for it: every surface watching learns
    // that the task finished, rather than reading a card until something refreshes.
    pub async fn accept(&self, task_id: &str, thread_id: &str) -> Result<(), TaskRecorderError> {
        let task = self.recorder.accept_review(task_id, thread_id).await?;
        tracing::debug!(task = %task.id, thread = %thread_id, "a task was accepted");
        let _ = self
            .events
            .send(TaskExecutionUpdate::Finished(task.id.clone(), Ok(task)));
        Ok(())
    }

    // A reaction is news for a run that is going and nothing worth starting one for.
    pub async fn react(&self, task_id: &str, note: String) -> Result<(), TaskRecorderError> {
        self.recorder.note_operator_reaction(task_id, note).await
    }

    fn activity(&self) -> MutexGuard<'_, HashMap<String, Activity>> {
        self.current_activity
            .lock()
            .expect("activity lock poisoned")
    }

    pub fn current_activity(&self, task_id: &str) -> Option<Activity> {
        self.activity().get(task_id).cloned()
    }

    pub fn attach_sends_home(&self, home: Arc<dyn SendsTasksHome>) {
        if let Ok(mut slot) = self.sends_home.lock() {
            *slot = Some(home);
        }
    }

    fn sends_home(&self) -> Option<Arc<dyn SendsTasksHome>> {
        self.sends_home.lock().ok().and_then(|slot| slot.clone())
    }

    pub fn announce_transfer(&self, task_id: String, address: String, transfer: TransferProgress) {
        let _ = self.events.send(TaskExecutionUpdate::HandingBack {
            task_id,
            address,
            transfer,
        });
    }

    // Hand a borrowed task back to the machine it came from. The interface asks for
    // this when the operator leaves; the run ending asks for it too.
    pub fn hand_back(&self, task: Task) {
        let Some(home) = self.sends_home() else {
            return;
        };
        let runner = self.clone();
        tokio::spawn(async move {
            let _ = runner
                .recorder
                .record(&task.id, &[TaskHistoryEvent::TaskHandedBack])
                .await;
            let outcome = home.send_home(task.clone()).await;
            if let Err(error) = &outcome {
                tracing::warn!(task = %task.id, %error, "could not hand a task back to its machine");
                // The task is here with no desk holding it, which is a state the
                // operator has to be told about rather than left to discover: taking
                // it over again is the way to try the move once more.
                let _ = runner.recorder.fail(&task, error.clone()).await;
            }
            let _ = runner
                .events
                .send(TaskExecutionUpdate::HandedBack(task.id, outcome));
        });
    }
}

pub(super) fn watcher_key(task: &Task) -> Option<String> {
    let operator = task.operator_id()?;
    let project = task.project()?;
    let credential = project
        .vcs_credential
        .clone()
        .unwrap_or_else(|| project.vcs_provider().profile().to_owned());
    Some(format!("{operator}\0{credential}"))
}
