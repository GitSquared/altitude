use crate::task::Cue;
use crate::{
    agent::{AgentKind, mcp},
    config::InstallationIdentity,
    credentials,
    isolation::{
        CommandEvent, FileTransferSink, GuestPath, IsolationEngine, RunningCommand, SandboxKind,
        SandboxLiveness, SandboxOptions, TaskCapsule, VsockRoute, guest_absolute, mounts,
    },
    project::Project,
    vcs::{VcsProviderKind, now_ms},
};
use futures_util::future::join_all;

use crate::isolation::{EnvironmentProgressSink, ProfileRecipe};
use std::{
    fs,
    path::Path,
    path::PathBuf,
    time::{Instant, UNIX_EPOCH},
};
use uuid::Uuid;

use crate::remote::{TRANSCRIPT_FILE, WORK_PLAIN_FILE};
use crate::task::{
    Task, TaskDraft, TaskError, TaskExecutionMode, TaskExecutionPauseReason, TaskExecutionStatus,
    TaskHistoryEvent, TaskInput, TaskInputAuthor, TaskInputSource, TaskRecorder, TaskRecorderError,
    Turn, TurnOutcome, capsule_name, checkpoint::CheckpointRef, failure_events, run_ended,
    should_resume, should_suspend,
};

mod events;
mod release;

impl<E> TaskRecorder<E>
where
    E: IsolationEngine + Clone + 'static,
{
    pub(crate) fn draft(
        &self,
        intent: String,
        project: Project,
        agent: AgentKind,
        conversation: Option<String>,
        requester: Option<InstallationIdentity>,
    ) -> TaskDraft {
        let requester = requester.unwrap_or_else(|| self.identity.clone());
        TaskDraft {
            intent,
            project,
            operator_id: requester.id,
            operator_label: requester.label,
            host: self.identity.label.clone(),
            agent_kind: Some(agent),
            agent_conversation_id: conversation
                .or_else(|| Some(self.agents.engine(agent).new_conversation_id())),
        }
    }

    pub(crate) async fn adopt(
        &self,
        draft: TaskDraft,
        history: Option<&[(i64, TaskHistoryEvent)]>,
        arrival: &[TaskHistoryEvent],
    ) -> Result<Task, TaskRecorderError> {
        self.store
            .create(draft, history, arrival)
            .await
            .map_err(TaskRecorderError::Task)
    }

    pub async fn create(
        &self,
        intent: String,
        project: Project,
        agent: AgentKind,
        requester: Option<InstallationIdentity>,
    ) -> Result<Task, TaskRecorderError> {
        self.adopt(
            self.draft(intent, project, agent, None, requester),
            None,
            &[],
        )
        .await
    }

    pub(crate) fn as_operator(&self, owner: &str) -> Result<Self, TaskRecorderError> {
        Ok(Self {
            isolation: self
                .isolation
                .for_operator(owner)
                .map_err(TaskRecorderError::Isolation)?,
            credentials: self
                .credentials
                .for_operator(owner)
                .map_err(TaskRecorderError::Credentials)?,
            ..self.clone()
        })
    }

    // A remote's operator scope as its own credentials, for a keeper that keeps an
    // operator's sign-ins alive while no task is running.
    pub(crate) fn credentials_for_operator(
        &self,
        owner: &str,
    ) -> Result<credentials::Credentials<E>, TaskRecorderError> {
        self.credentials
            .for_operator(owner)
            .map_err(TaskRecorderError::Credentials)
    }

    // Where the minutes of a cold environment go. A caller with something to say
    // about them passes a sink; one with nothing to say passes `Unwatched`.
    pub async fn prepare_project(
        &self,
        project: &Project,
        agent: AgentKind,
        progress: &dyn EnvironmentProgressSink,
    ) -> Result<PathBuf, TaskRecorderError> {
        self.isolation
            .ensure_project(project.clone(), mounts::task(&self.agents, agent), progress)
            .await
            .map(|image| image.path)
            .map_err(TaskRecorderError::Isolation)
    }

    pub async fn prepare_project_as_operator(
        &self,
        owner: &str,
        project: &Project,
        agent: AgentKind,
        progress: &dyn EnvironmentProgressSink,
    ) -> Result<PathBuf, TaskRecorderError> {
        self.as_operator(owner)?
            .prepare_project(project, agent, progress)
            .await
    }

    pub(crate) async fn record(
        &self,
        task_id: &str,
        events: &[TaskHistoryEvent],
    ) -> Result<Task, TaskRecorderError> {
        self.store
            .append_events(task_id, events)
            .await
            .map_err(TaskRecorderError::Task)
    }

    // The ending of a run is written only while that run may still settle: it is
    // the task's newest run and has no ending recorded yet. Every caller that ends a
    // run goes through here, so a superseded or replayed ending writes nothing and
    // is told so with None.
    pub(crate) async fn record_run_outcome(
        &self,
        turn: &Turn,
        events: &[TaskHistoryEvent],
    ) -> Result<Option<Task>, TaskRecorderError> {
        self.store
            .record_run_outcome(&turn.task_id, &turn.id, events)
            .await
            .map_err(TaskRecorderError::Task)
    }

    // Whether this run may still settle: the task names it as its newest run and has
    // no ending of its own recorded for it. The outcome write asks again under its
    // own lock; this read is here so a duplicate or superseded run does not touch
    // its sandbox.
    pub(crate) async fn run_can_settle(&self, turn: &Turn) -> Result<bool, TaskRecorderError> {
        self.store
            .run_can_settle(&turn.task_id, &turn.id)
            .await
            .map_err(TaskRecorderError::Task)
    }
    pub async fn start(
        &self,
        task: Task,
    ) -> Result<(Task, Turn, RunningCommand), TaskRecorderError> {
        let resume = task.facts.has_capsule;
        let task = self.provision(task).await?;
        match task.agent_kind {
            Some(kind) => {
                let engine = self.agents.engine(kind);
                let asking = Instant::now();
                let conversation_id = self.agent_conversation(&task, resume).await?;
                tracing::info!(
                    task = %task.id,
                    elapsed_ms = asking.elapsed().as_millis() as u64,
                    resumed = resume,
                    "the agent's conversation is ready"
                );
                self.launch(
                    task,
                    |recorded| {
                        // Whatever woke this task says what the turn opens with. Anything
                        // else is a paused task coming back from its capsule, whose last
                        // turn may be days old, so the agent is told what happened to it
                        // rather than asked to resume.
                        let prompt = recorded.facts.opening.clone().unwrap_or_else(|| {
                            if resume {
                                "altitude paused this task and restored its sandbox from its capsule. You \
                                 are continuing the same conversation, and the current time is in the \
                                 context below. Review the conversation and workspace state, then continue \
                                 the task where it left off."
                                    .to_owned()
                            } else {
                                recorded.facts.intent.clone()
                            }
                        });
                        engine.autopilot_command(
                            &conversation_id,
                            &prompt,
                            &self.turn_context(recorded, TaskExecutionMode::Autopilot),
                            resume,
                        )
                    },
                    TaskExecutionMode::Autopilot,
                    None,
                )
                .await
            }
            None => {
                self.launch(
                    task,
                    |recorded| recorded.facts.intent.clone(),
                    TaskExecutionMode::Autopilot,
                    None,
                )
                .await
            }
        }
    }
    pub(crate) fn arrivals_dir(&self, task_id: &str) -> PathBuf {
        self.credentials
            .config()
            .data_dir()
            .join("arrivals")
            .join(task_id)
    }

    pub(crate) async fn provision(&self, task: Task) -> Result<Task, TaskRecorderError> {
        if task.facts.accepted {
            return Err(TaskRecorderError::Task(TaskError::OperationRejected(
                "this task has already been accepted",
            )));
        }
        let owner =
            task.operator_id()
                .map(|owner| owner.to_owned())
                .ok_or(TaskRecorderError::Task(TaskError::OperationRejected(
                    "the task records no operator to build for",
                )))?;
        let scoped = self.as_operator(&owner)?;
        let isolation = scoped.isolation.clone();
        // The record is not the runtime: a task whose sandbox went away with a hard
        // stop would otherwise be provisioned for the sandbox it says it has, and
        // every later step would be reaching for something that is not there. Only a
        // host that answers is trusted to say it: a host that cannot be asked leaves
        // the record as it is rather than declaring the work gone.
        let mut task = task;
        // A source sandbox the record still owes a release: retry it before a new one
        // is minted, so a machine that can name the source does not wait for a restart.
        // A failure leaves the obligation recorded and the next start retries it.
        if task.facts.releasing_sandbox_id.is_some() {
            match self.release_recorded_source(&task).await {
                Ok(released) => task = released,
                Err(error) => tracing::warn!(
                    task = %task.id,
                    %error,
                    "a source sandbox is still owed a release"
                ),
            }
        }
        if task.facts.has_sandbox
            && let Some(sandbox_id) = task.facts.sandbox_id.clone()
            && matches!(
                isolation.sandbox_liveness(sandbox_id).await,
                SandboxLiveness::Exited
            )
        {
            // This is the one place that knows a sandbox is gone rather than
            // unparked, so it is where the agent is told its workspace went with it.
            let mut events = vec![TaskHistoryEvent::SandboxRemoved { has_sandbox: false }];
            events.extend(notice_event(
                &task,
                "altitude lost this task's sandbox, so the workspace from earlier turns is \
                 gone. The project's repository is checked out fresh for you; recreate what \
                 you need and carry on with the work.",
            ));
            task = self.record(&task.id, &events).await?;
        }
        if task.facts.has_sandbox {
            scoped.hand_agent_sign_in(&isolation, &task).await;
            return Ok(task);
        }
        // A launch recorded before a host was grown and whose outcome was never
        // written: the identity stands, and what is done with it depends on whether
        // the host it names still holds the sandbox. Reusing it is what makes a retry
        // reconcile with the same host rather than start a second one for the work.
        if let Some(sandbox_id) = task.facts.launching_sandbox_id.clone() {
            match isolation.sandbox_liveness(sandbox_id.clone()).await {
                SandboxLiveness::Live => {
                    task = self
                        .record(
                            &task.id,
                            &[TaskHistoryEvent::SandboxProvisioned {
                                has_sandbox: true,
                                sandbox_id,
                            }],
                        )
                        .await?;
                }
                SandboxLiveness::Exited => {
                    task = self
                        .record(
                            &task.id,
                            &[TaskHistoryEvent::SandboxRemoved { has_sandbox: false }],
                        )
                        .await?;
                }
                // The host that would answer is not here; the identity is kept so a
                // script that creates-or-gets by name is asked about the same one.
                SandboxLiveness::Unknown => {}
            }
        }
        if task.facts.has_sandbox {
            scoped.hand_agent_sign_in(&isolation, &task).await;
            return Ok(task);
        }
        // The identity is durable before anything outside this machine is asked to
        // make a host, so a crash in the window leaves a launch that can be
        // reconciled rather than a second host nobody can name.
        let sandbox_id = match task.facts.launching_sandbox_id.clone() {
            Some(sandbox_id) => sandbox_id,
            None => {
                let sandbox_id = format!("altitude-{}", Uuid::new_v4());
                task = self
                    .record(
                        &task.id,
                        &[TaskHistoryEvent::SandboxProvisioning {
                            sandbox_id: sandbox_id.clone(),
                        }],
                    )
                    .await?;
                sandbox_id
            }
        };
        let capsule_path = if task.facts.has_capsule {
            match task.facts.capsule_path.as_deref() {
                Some(reference) => {
                    match self.checkpoints.get(&CheckpointRef::parse(reference)).await {
                        Ok(path) => Some(path.to_string_lossy().into_owned()),
                        Err(error) => {
                            self.fail(
                                &task,
                                format!("could not read the task's checkpoint: {error}"),
                            )
                            .await?;
                            return Err(TaskRecorderError::Checkpoint(error));
                        }
                    }
                }
                None => None,
            }
        } else {
            None
        };
        let progress = self.environment_progress.writer(&task.id);
        // The agent's channel belongs to the sandbox: opened before it is made,
        // because a vsock route is fixed at creation and does not survive a
        // sandbox's rebuild from its capsule without being asked for again.
        let vsock = match task.agent_kind {
            Some(_) => vec![
                VsockRoute {
                    host_socket: self.bind_agent_channel(&task.id)?,
                    guest_port: mcp::AGENT_CHANNEL_PORT,
                },
                // Fixed now, bound when the operator opens a terminal: a task
                // started before a takeover is still reachable when it comes.
                self.relay_channel(&sandbox_id),
            ],
            None => Vec::new(),
        };
        let project = task
            .project()
            .cloned()
            .ok_or(TaskRecorderError::Task(TaskError::MissingProject))?;
        // The longest wait in a start, and the one a wedged machine never gets past,
        // so it is bracketed: what a log shows between these two lines is the answer.
        let preparing = Instant::now();
        tracing::info!(
            task = %task.id,
            resumed = capsule_path.is_some(),
            agent = task.agent_kind.is_some(),
            "preparing a task's sandbox"
        );
        let create = match task.agent_kind {
            Some(kind) => {
                let agent_id = project
                    .agent_credential
                    .clone()
                    .unwrap_or_else(|| kind.profile().to_owned());
                let vcs_id = project
                    .vcs_credential
                    .clone()
                    .or_else(|| project.vcs.map(VcsProviderKind::profile).map(str::to_owned))
                    .unwrap_or_else(|| VcsProviderKind::sole().profile().to_owned());
                let agent_recipe = self
                    .credentials
                    .recipe(&agent_id)
                    .map_err(TaskRecorderError::Credentials)?;
                let vcs_recipe = self
                    .credentials
                    .recipe(&vcs_id)
                    .map_err(TaskRecorderError::Credentials)?;
                // The sign-in this task is about to be handed is renewed first, here, by the
                // machine handing it out: a credential is refreshed because work is waiting on
                // it, not because a clock said so, and a machine holding a sign-in has the
                // harness that refreshes it.
                for profile in [&agent_id, &vcs_id] {
                    credentials::keeper::renew_if_due(&scoped.credentials, profile).await;
                }
                isolation
                    .provision(
                        sandbox_id.clone(),
                        capsule_path.clone().map(TaskCapsule::File),
                        project,
                        vec![agent_recipe, vcs_recipe],
                        vsock,
                        &progress,
                    )
                    .await
            }
            None => {
                isolation
                    .create(
                        sandbox_id.clone(),
                        SandboxOptions::isolated(capsule_path),
                        SandboxKind::Task,
                    )
                    .await
            }
        };
        self.environment_progress.clear(&task.id);
        tracing::info!(
            task = %task.id,
            elapsed_ms = preparing.elapsed().as_millis() as u64,
            ready = create.is_ok(),
            "a task's sandbox is ready"
        );
        if let Err(error) = create {
            self.release_agent_channel(&task.id);
            self.fail(&task, error.to_string()).await?;
            return Err(TaskRecorderError::Isolation(error));
        }
        match self
            .record(
                &task.id,
                &[TaskHistoryEvent::SandboxProvisioned {
                    has_sandbox: true,
                    sandbox_id: sandbox_id.clone(),
                }],
            )
            .await
        {
            Ok(task) => {
                if self
                    .store
                    .is_kept(&task.id)
                    .await
                    .map_err(TaskRecorderError::Task)?
                {
                    // Its copy was taken when the sandbox started to be made, minutes ago,
                    // or came back with a capsule: a renewal since then has to reach it.
                    scoped.hand_agent_sign_in(&isolation, &task).await;
                    Ok(task)
                } else {
                    self.release_resources(&task).await?;
                    Err(TaskRecorderError::Task(TaskError::OperationRejected(
                        "the task was cancelled during preparation",
                    )))
                }
            }
            Err(error) => {
                if let Err(cleanup_error) = self.isolation.remove(sandbox_id).await {
                    tracing::warn!(%cleanup_error, "could not remove unrecorded task sandbox");
                }
                Err(error)
            }
        }
    }
    pub(crate) async fn deliver_arrivals(
        &self,
        isolation: &E,
        task: &Task,
        sandbox_id: &str,
        progress: &dyn FileTransferSink,
    ) -> Result<(), TaskRecorderError> {
        let arrivals = self.arrivals_dir(&task.id);
        if !arrivals.is_dir() {
            return Ok(());
        }
        let checkout = task
            .project()
            .and_then(|project| project.checkout_path())
            .and_then(|path| guest_absolute(&path).ok());
        let work = arrivals.join(WORK_PLAIN_FILE);
        if let Some(checkout) = checkout
            && work.is_file()
        {
            let tally = isolation
                .deliver_files(sandbox_id.to_owned(), work, checkout, progress)
                .await
                .map_err(TaskRecorderError::Isolation)?;
            tracing::info!(
                task = %task.id,
                files = tally.files,
                bytes = tally.bytes,
                "put the files this task arrived with into its sandbox"
            );
        }
        let transcript = arrivals.join(TRANSCRIPT_FILE);
        if let (true, Some(kind), Some(conversation)) = (
            transcript.is_file(),
            task.agent_kind,
            task.facts.agent_conversation_id.as_deref(),
        ) {
            let guest = self
                .agents
                .engine(kind)
                .conversation_transcript_path(conversation);
            isolation
                .deliver_file(sandbox_id.to_owned(), transcript, guest)
                .await
                .map_err(TaskRecorderError::Isolation)?;
        }
        // The arrivals are the only copy of what came off the other machine, so they
        // are dropped once they are in the sandbox and not before.
        let _ = fs::remove_dir_all(&arrivals);
        Ok(())
    }

    pub async fn finish(
        &self,
        task: &Task,
        turn: &Turn,
        event: CommandEvent,
        diagnostic: Option<&str>,
    ) -> Result<Option<Task>, TaskRecorderError> {
        let (exit_code, error) = match event {
            // A clean exit reached here is not an ending the task has words for: a
            // turn that exits without raising anything is resumed by the loop, so this
            // is only the command that ended before the loop could read it.
            CommandEvent::Exited(0) => (
                Some(0),
                "the run ended without saying what happened".to_owned(),
            ),
            CommandEvent::Exited(code) => (Some(code), format!("command exited with code {code}")),
            CommandEvent::Failed(error) => (None, error),
            CommandEvent::Output { .. } => unreachable!("output is handled by the runner"),
        };
        let error = diagnostic.map_or(error.clone(), |detail| format!("{error}: {detail}"));
        // A failed turn is still a turn that is over, so its sandbox is put away the way
        // a pause puts one away: a task that stopped working must not go on holding a
        // machine while the record says nothing is happening.
        let suspension = self.suspend_sandbox(task).await;
        let mut events = vec![run_ended(turn, TurnOutcome::Failed, exit_code)];
        events.extend(suspension.workspace_events());
        events.extend(failure_events(format!(
            "{error}. {}",
            suspension.workspace_report(task)
        )));
        events.extend(suspension.release_pending_event());
        self.record_run_outcome_capsule(task, turn, &suspension, &events)
            .await
    }

    // Where a task's agent keeps its sign-in, in its sandbox and in the operator's
    // profile on this machine. None when the task has no agent sign-in to move.
    fn sign_in_place(&self, task: &Task) -> Option<SignInPlace> {
        let (Some(sandbox), Some(project), Some(kind)) = (
            task.facts.sandbox_id.clone(),
            task.project(),
            task.agent_kind,
        ) else {
            return None;
        };
        let profile = project
            .agent_credential
            .clone()
            .unwrap_or_else(|| kind.profile().to_owned());
        let Ok(recipe) = self.credentials.recipe(&profile) else {
            return None;
        };
        let root = recipe
            .directories
            .first()
            .map(|directory| match directory.guest_path {
                GuestPath::Absolute(path) | GuestPath::HomeRelative(path) => path.to_owned(),
            })?;
        if recipe.sign_in_files.is_empty() {
            return None;
        }
        let scope = match task.operator_id() {
            Some(owner) => match self.credentials.config().for_operator(owner) {
                Ok(scope) => scope,
                Err(error) => {
                    tracing::warn!(task = %task.id, %error, "a refreshed sign-in has no profile to go back to");
                    return None;
                }
            },
            None => self.credentials.config().clone(),
        };
        let directory = scope.scoped_data_dir().join(&profile).join("profile");
        if let Err(error) = fs::create_dir_all(&directory) {
            tracing::warn!(task = %task.id, %error, "a refreshed sign-in has nowhere to go");
            return None;
        }
        Some(SignInPlace {
            sandbox,
            profile,
            recipe,
            root,
            directory,
        })
    }

    // A sandbox holds the sign-in it was given when it was made, without the means to
    // renew it, so a renewal here is what keeps it working: before a turn reuses a
    // sandbox, and after this machine renews, the profile's copy goes in when it lasts
    // longer than the one already there. A provider that mounts this machine's profile
    // sees the profile itself, and has nothing to be handed.
    pub(crate) async fn hand_agent_sign_in(&self, isolation: &E, task: &Task) {
        if isolation.shares_host_paths() {
            return;
        }
        let Some(SignInPlace {
            sandbox,
            profile,
            recipe,
            root,
            directory,
        }) = self.sign_in_place(task)
        else {
            return;
        };
        // Beside the profile rather than in it: everything in the profile travels to the
        // next sandbox made from it.
        let staging = directory.parent().unwrap_or(&directory);
        let deadline_of = |path: &Path| {
            fs::read_to_string(path)
                .ok()
                .and_then(|contents| (recipe.read_sign_in_expiry?)(&contents))
        };
        for name in recipe.sign_in_files {
            let guest = format!("{root}/{name}");
            let profile_file = directory.join(name);
            let Some(here) = deadline_of(&profile_file) else {
                continue;
            };
            let staged = staging.join(format!(".{name}.{}.inside", Uuid::new_v4()));
            let inside = match isolation
                .collect_file(sandbox.clone(), guest.clone(), staged.clone())
                .await
            {
                Ok(_) => fs::read_to_string(&staged).ok(),
                Err(_) => None,
            };
            let _ = fs::remove_file(&staged);
            // A copy that can still renew is replaced whatever its deadline: a capsule from
            // before sandboxes were given copies without one brings it back.
            let inside_can_renew = inside.as_deref().is_some_and(|contents| {
                recipe
                    .sign_in_without_renewal
                    .and_then(|without_renewal| without_renewal(contents))
                    .is_some_and(|stripped| stripped != contents)
            });
            let inside_deadline = inside
                .as_deref()
                .and_then(|contents| (recipe.read_sign_in_expiry?)(contents));
            if !inside_can_renew && inside_deadline.is_some_and(|inside| inside >= here) {
                continue;
            }
            let Some(handed) = fs::read_to_string(&profile_file).ok().and_then(|contents| {
                match recipe.sign_in_without_renewal {
                    Some(without_renewal) => without_renewal(&contents),
                    None => Some(contents),
                }
            }) else {
                continue;
            };
            let outgoing = staging.join(format!(".{name}.{}.handed", Uuid::new_v4()));
            if fs::write(&outgoing, handed).is_err() {
                let _ = fs::remove_file(&outgoing);
                continue;
            }
            let delivered = isolation
                .deliver_file(sandbox.clone(), outgoing.clone(), guest)
                .await;
            let _ = fs::remove_file(&outgoing);
            match delivered {
                Ok(()) => {
                    tracing::info!(task = %task.id, %profile, "handed a sandbox the newer sign-in")
                }
                Err(error) => {
                    tracing::warn!(task = %task.id, %error, %profile, "a sandbox could not be handed the newer sign-in")
                }
            }
        }
    }

    // Whether the profile's sign-in was rewritten after `since_ms`, which is what makes a
    // run the account refused worth one more turn: the next turn is handed the newer
    // sign-in as it starts, and a sign-in refused again by a run that began after it is
    // one more turn would fail with too. Read once, never waited on: the run has already
    // ended, and a pause or a transfer arriving while this waited would be undone by the
    // turn it then started. A refusal that lands before the renewal is written here ends
    // the task as before. A provider that mounts the profile itself has no stale copy to
    // be refused for.
    pub(crate) fn sign_in_renewed_since(&self, task: &Task, since_ms: i64) -> bool {
        if self.isolation.shares_host_paths() {
            return false;
        }
        let Some(SignInPlace {
            recipe, directory, ..
        }) = self.sign_in_place(task)
        else {
            return false;
        };
        let Some(name) = recipe.sign_in_file else {
            return false;
        };
        fs::metadata(directory.join(name))
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|written| written.duration_since(UNIX_EPOCH).ok())
            .is_some_and(|since_epoch| since_epoch.as_millis() as i64 > since_ms)
    }

    // None of an operator's sandboxes can renew the sign-in they hold, so a renewal here is
    // handed to every one of them, mid-turn included: the agent rereads the file when it
    // changes.
    pub(crate) async fn hand_sign_in_to_sandboxes(&self, owner: &str) {
        let Ok(scoped) = self.as_operator(owner) else {
            return;
        };
        let Ok(tasks) = self.store.list().await else {
            return;
        };
        let holding_a_sandbox: Vec<&Task> = tasks
            .iter()
            .filter(|task| {
                task.facts.has_sandbox && task.facts.operator_id.as_deref() == Some(owner)
            })
            .collect();
        // All at once: the old token is already refused, so every second a slow sandbox
        // holds up the others is a second their agents can fail in.
        let began = Instant::now();
        join_all(
            holding_a_sandbox
                .iter()
                .map(|task| scoped.hand_agent_sign_in(&scoped.isolation, task)),
        )
        .await;
        tracing::info!(
            %owner,
            sandboxes = holding_a_sandbox.len(),
            elapsed_ms = began.elapsed().as_millis() as u64,
            "handed the operator's sandboxes the current sign-in"
        );
    }

    pub async fn remove(&self, task: Task) -> Result<(), TaskRecorderError> {
        // Record cancellation before cleanup so a concurrent provision cannot resume the work.
        self.store
            .remove(&task.id)
            .await
            .map_err(TaskRecorderError::Task)?;
        let task = self
            .store
            .get(&task.id)
            .await
            .map_err(TaskRecorderError::Task)?
            .unwrap_or(task);
        self.release_resources(&task).await?;
        Ok(())
    }
}

struct SignInPlace {
    sandbox: String,
    profile: String,
    recipe: ProfileRecipe,
    root: String,
    directory: PathBuf,
}

// The machine telling the agent something it has to know at its next turn: what it is
// starting from, when the workspace it had is gone.
pub(super) fn notice_event(task: &Task, body: &str) -> Vec<TaskHistoryEvent> {
    vec![TaskHistoryEvent::Steer {
        cue: Cue::Input {
            input: TaskInput {
                id: uuid::Uuid::new_v4().to_string(),
                at_ms: chrono::Utc::now().timestamp_millis(),
                author: TaskInputAuthor::Operator {
                    id: task.facts.operator_id.clone().unwrap_or_default(),
                    label: task.facts.operator_label.clone().unwrap_or_default(),
                },
                source: TaskInputSource::Notice,
                body: body.to_owned(),
                external_id: None,
            },
        },
    }]
}
