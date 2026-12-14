use crate::{
    agent::{AgentError, AgentRefusal, TaskStreamDecoder},
    isolation::{CommandEvent, IsolationEngine, RunningCommand},
    task::mirror::pull_requests::Look,
    task::{
        Task, TaskExecutionMode, TaskExecutionPauseReason, TaskHistoryEvent, TaskRecorderError,
        Turn, TurnOutcome,
    },
    vcs::{PullRequest, PullRequestObservation},
};

use super::super::lifecycle::notice_event;
use super::pull_requests::unread_messages;
use super::{ActiveTurn, TaskExecutionUpdate, TaskRunner};

// What observing a turn leaves behind.
enum TurnObservation {
    // The store records a durable outcome for the run: a pause, a completion, a
    // failure, or a review wait.
    Rested(Box<Task>),
    // Another owner is settling the run this observer was watching — a suspension,
    // a takeover, a supersede, a removal or a hand-back — so it stops without
    // claiming a rest of its own.
    SettledElsewhere,
    // The next run started and must be observed in the same operation.
    Continued(Box<(Task, Turn, RunningCommand)>),
    // The successor run failed to start. The resident has already been told; the
    // error is carried so the caller gets it instead of a stale task.
    StartFailed(Box<TaskRecorderError>),
}

// What an awaitable run-to-rest hands its caller: a durable state this operation
// recorded, or another owner settling the run it was observing. It never reports a
// task as resting on the strength of an outcome that was not written.
pub(crate) enum TurnRest {
    Durable(Box<Task>),
    SettledElsewhere,
}

fn at_rest(task: Task) -> TurnObservation {
    TurnObservation::Rested(Box::new(task))
}

// The event channel owns what it carries and `TaskRecorderError` is not cloneable, so
// a resident notification is told the same sentence through a fresh error while the
// original stays with the caller that asked for a result. Only the message is read.
fn restated(error: &TaskRecorderError) -> TaskRecorderError {
    TaskRecorderError::Agent(AgentError::new(error.to_string()))
}

impl<E> TaskRunner<E>
where
    E: IsolationEngine + Clone + 'static,
{
    // Announce a run and hold its command handle where a control request or a
    // terminal keystroke can reach it. Every path that starts observing a run goes
    // through here, so an operator run is only announced once it is registered.
    pub(super) fn begin_turn(&self, task: &Task, run: &Turn, running: &RunningCommand) {
        self.terminal_output
            .lock()
            .expect("terminal output lock poisoned")
            .remove(&task.id);
        let _ = self
            .events
            .send(TaskExecutionUpdate::Started(Ok(task.clone())));
        self.runs.lock().expect("task run lock poisoned").insert(
            task.id.clone(),
            ActiveTurn {
                commands: running.commands.clone(),
                turn_id: run.id.clone(),
                suspending: false,
            },
        );
        if task.facts.execution_mode == TaskExecutionMode::Operator {
            let _ = self
                .events
                .send(TaskExecutionUpdate::OperatorReady(task.clone()));
        }
    }

    pub(super) fn announce_start_failure(&self, error: &TaskRecorderError) {
        tracing::error!(error = %error, "task failed to start");
        let _ = self
            .events
            .send(TaskExecutionUpdate::Started(Err(restated(error))));
    }

    // The resident host's way in: register the run, then pump it and every turn it
    // starts implicitly in a task of its own. It is the same pump a caller without a
    // scheduler awaits, so both observe a task exactly alike.
    pub(super) fn watch_turn(
        &self,
        result: Result<(Task, Turn, RunningCommand), TaskRecorderError>,
    ) {
        let (task, run, running) = match result {
            Ok(result) => result,
            Err(error) => {
                self.announce_start_failure(&error);
                return;
            }
        };
        self.begin_turn(&task, &run, &running);
        let runner = self.clone();
        tokio::spawn(async move {
            // The resident host reads the notifications the pump sends as it runs;
            // the result is for a caller that awaits the operation itself.
            let _ = runner.run_to_rest((task, run, running)).await;
        });
    }

    // Observe one started run and every run that follows it implicitly, in the
    // caller's own task, until the task rests. The first run must already be
    // registered; each successor is registered here. A durable wait, a completion or
    // a failure is the only thing that ends a continued task, so an operation that
    // awaits this stops at the task's rest rather than at a harness exit.
    pub(super) async fn run_to_rest(
        &self,
        started: (Task, Turn, RunningCommand),
    ) -> Result<TurnRest, TaskRecorderError> {
        let mut started = started;
        loop {
            let observation = match self.observe_turn(started).await {
                Ok(observation) => observation,
                Err(error) => {
                    self.admit();
                    return Err(error);
                }
            };
            match observation {
                TurnObservation::Rested(task) => {
                    self.admit();
                    return Ok(TurnRest::Durable(task));
                }
                TurnObservation::SettledElsewhere => {
                    self.admit();
                    return Ok(TurnRest::SettledElsewhere);
                }
                TurnObservation::Continued(next) => {
                    let (task, run, running) = *next;
                    self.begin_turn(&task, &run, &running);
                    // A run ending is the main way a slot frees; the next one is
                    // already registered by the time admission looks.
                    self.admit();
                    started = (task, run, running);
                }
                TurnObservation::StartFailed(error) => {
                    self.admit();
                    return Err(*error);
                }
            }
        }
    }

    // The pump itself: read the run's events into output, activity and the terminal
    // cache, and settle the run when they end. Settling can hand back the next run;
    // it is returned rather than started so the same operation owns observing it.
    async fn observe_turn(
        &self,
        (task, run, mut running): (Task, Turn, RunningCommand),
    ) -> Result<TurnObservation, TaskRecorderError> {
        let mode = task.facts.execution_mode;
        let mut stream = match mode {
            TaskExecutionMode::Autopilot => self.recorder.stream_decoder(&task),
            _ => None,
        };
        let mut progress = match mode {
            TaskExecutionMode::Autopilot => self.recorder.progress_decoder(&task),
            _ => None,
        };
        loop {
            let event = running.events.recv().await.unwrap_or_else(|| {
                CommandEvent::Failed("command event channel closed without an exit status".into())
            });
            match event {
                CommandEvent::Output {
                    stream: output,
                    bytes,
                } => {
                    if let Some(decoder) = &mut stream {
                        decoder.process(&bytes);
                    }
                    if let Some(decoder) = &mut progress
                        && let Some(activity) = {
                            decoder.process(&bytes);
                            decoder.take_activity()
                        }
                    {
                        self.current_activity
                            .lock()
                            .expect("activity lock poisoned")
                            .insert(task.id.clone(), activity.clone());
                        let _ = self.events.send(TaskExecutionUpdate::Activity {
                            task_id: task.id.clone(),
                            activity,
                        });
                    }
                    self.cache_terminal_output(&task.id, &bytes);
                    let _ = self.events.send(TaskExecutionUpdate::Output {
                        task_id: task.id.clone(),
                        stream: output,
                        bytes,
                    });
                }
                event => {
                    // This run's entry, its control request and its suspension
                    // reason are taken together: all three describe the run that is
                    // ending now and mean nothing to the next one.
                    let suspending = self
                        .take_active_run(&task.id, &run.id)
                        .is_some_and(|active| active.suspending);
                    let control = self.take_control_request(&task.id, &run.id);
                    if suspending {
                        // The run taken above is this task's current one, and a
                        // suspension is tearing its sandbox down, so its ports go
                        // with it. A superseded run never reaches here and never
                        // releases a sandbox a newer turn is still using.
                        self.recorder.release_ports(&task);
                        tracing::debug!(task_id = %task.id, "command ended during intentional suspension");
                        return Ok(TurnObservation::SettledElsewhere);
                    }
                    return match self
                        .settle_finished_run(task.clone(), &run, mode, control, stream, event)
                        .await
                    {
                        Ok(observation) => Ok(observation),
                        Err(error) => {
                            // The ending could not be recorded as itself, so it is
                            // recorded as the failure it now is rather than left
                            // running with nothing behind it.
                            let result = self
                                .recorder
                                .finish(&task, &run, CommandEvent::Failed(error.to_string()), None)
                                .await;
                            self.settled(&task, result)
                        }
                    };
                }
            }
        }
    }

    pub(super) async fn observe_owner(&self, owner: &str, tasks: &[&Task]) {
        // A sandbox that outlived its hold is given back before observing, so
        // watching never competes with running work.
        let mut watching = Vec::with_capacity(tasks.len());
        for task in tasks {
            if !task.facts.has_sandbox || !task.waits_on_pull_requests() {
                watching.push((*task).clone());
                continue;
            }
            match self.recorder.wait_on_pull_requests(task, None).await {
                Ok(Some(task)) => watching.push(task),
                // A task with no turn to guard always writes its capsule, so this is
                // the no-turn branch's shape rather than a refusal.
                Ok(None) => watching.push((*task).clone()),
                Err(error) => {
                    tracing::warn!(task_id = %task.id, %error, "could not release a task sandbox while watching its pull requests");
                }
            }
        }
        // A pull request linked to two reviews is one pull request, asked about
        // once.
        let mut pull_requests: Vec<PullRequest> = Vec::new();
        for task in &watching {
            // While another PR keeps the task watched, a closed PR can reopen.
            for pull_request in &task.pull_requests {
                if !pull_requests.iter().any(|seen| seen.id == pull_request.id) {
                    pull_requests.push(pull_request.clone());
                }
            }
        }
        let observations = match self.watchers.look(owner, &pull_requests).await {
            Look::Read(observations) => observations,
            // Nothing to decide from: either the provider was not asked, or it was
            // asked and could not be read. A provider that cannot be read must not
            // be mistaken for a finished check, and the owner's backoff decides
            // when either is tried again.
            Look::Unreadable | Look::NotAsked => return,
            // The agent is told, because asking the operator to sign the provider in
            // again is a call only it can make about its own work.
            Look::GivenUp(reason) => {
                for task in &watching {
                    self.show_unreadable_pull_requests(task, &reason).await;
                }
                return;
            }
        };
        for task in &watching {
            self.show_pull_requests(task, &observations).await;
        }
    }

    pub(super) async fn record_observations(
        &self,
        task: &Task,
        observations: &[PullRequestObservation],
    ) -> Option<(Task, bool)> {
        match self
            .recorder
            .store
            .record_pull_request_observations(&task.id, observations)
            .await
        {
            Ok(recorded) => Some(recorded),
            Err(error) => {
                tracing::warn!(task_id = %task.id, %error, "could not record PR observations");
                None
            }
        }
    }

    // Record an ending's own result as the resident notification it is, and hand the
    // caller the same sentence as a result. Only a written durable outcome is a rest;
    // an outcome the guard refused because another ending won is `SettledElsewhere`,
    // and a write that failed is an error.
    fn settled(
        &self,
        task: &Task,
        result: Result<Option<Task>, TaskRecorderError>,
    ) -> Result<TurnObservation, TaskRecorderError> {
        match result {
            Ok(Some(rested)) => {
                let _ = self.events.send(TaskExecutionUpdate::Finished(
                    task.id.clone(),
                    Ok(rested.clone()),
                ));
                Ok(at_rest(rested))
            }
            // The resident still gets its Finished, naming the task the record has,
            // as it did before; only the awaited result distinguishes the no-op.
            Ok(None) => {
                let _ = self.events.send(TaskExecutionUpdate::Finished(
                    task.id.clone(),
                    Ok(task.clone()),
                ));
                Ok(TurnObservation::SettledElsewhere)
            }
            Err(error) => {
                let _ = self.events.send(TaskExecutionUpdate::Finished(
                    task.id.clone(),
                    Err(restated(&error)),
                ));
                Err(error)
            }
        }
    }

    async fn settle_finished_run(
        &self,
        task: Task,
        run: &Turn,
        mode: TaskExecutionMode,
        control: Option<TaskExecutionMode>,
        mut stream: Option<Box<dyn TaskStreamDecoder>>,
        event: CommandEvent,
    ) -> Result<TurnObservation, TaskRecorderError> {
        // The run that is ending must still be the task's current one and must not
        // have ended already. A callback can be delivered after a later attempt has
        // begun — a takeover, or a continuation launched from an earlier callback — or
        // a duplicate can arrive for the same attempt, and everything below would then
        // be recorded against the newer run or a second time: its account, its cost, a
        // pause the task is not in, a failure it recovered from, or one more attempt
        // stacked on a live one. The outcome writes repeat this check under their own
        // lock; this read is what keeps the sandbox and the record from being touched
        // at all.
        let task = match self.recorder.store.get(&task.id).await {
            Ok(Some(current)) => current,
            Ok(None) => return Ok(TurnObservation::SettledElsewhere),
            Err(error) => return Err(TaskRecorderError::Task(error)),
        };
        if !self.recorder.run_can_settle(run).await? {
            tracing::info!(
                task = %task.id,
                run = %run.id,
                "ignoring a superseded or already-settled run's ending"
            );
            return Ok(TurnObservation::SettledElsewhere);
        }
        // The run is the one that owns the sandbox, so its ports are this ending's
        // to release; a refused ending never gets here.
        self.recorder.release_ports(&task);
        // What the account looks like is recorded before the run is judged, because
        // the judgement reads it: a refusal is a spent window, not a sentence.
        let task = match stream
            .as_mut()
            .and_then(|decoder| decoder.take_usage_limits())
        {
            Some(usage_limits) => match self
                .recorder
                .record(
                    &task.id,
                    &[TaskHistoryEvent::UsageLimitsReported { usage_limits }],
                )
                .await
            {
                Ok(task) => task,
                Err(error) => {
                    tracing::warn!(task_id = %task.id, %error, "could not record an account's standing");
                    task
                }
            },
            None => task,
        };
        // What the run spent is recorded before anything is decided about it: a run
        // that ends in a pause or a refusal has still cost what it cost.
        let task = match stream.as_mut().and_then(|decoder| decoder.take_usage()) {
            Some(usage) => match self
                .recorder
                .record(&task.id, &[TaskHistoryEvent::from(&usage)])
                .await
            {
                Ok(task) => task,
                Err(error) => {
                    tracing::warn!(task_id = %task.id, %error, "could not record what a run cost");
                    task
                }
            },
            None => task,
        };
        // Which model a run used is decoded from its own stream now that no report
        // turn names it, and it is a reading of the run like what it cost.
        let task = match stream.as_mut().and_then(|decoder| decoder.take_model()) {
            Some(model) => match self
                .recorder
                .record(&task.id, &[TaskHistoryEvent::AgentModelObserved { model }])
                .await
            {
                Ok(task) => task,
                Err(error) => {
                    tracing::warn!(task_id = %task.id, %error, "could not record a run's model");
                    task
                }
            },
            None => task,
        };
        if let Some(target) = control {
            if !self.recorder.continue_turn(run).await? {
                return Ok(TurnObservation::SettledElsewhere);
            }
            // Handing control back ends the take over: the terminal closes before the
            // next run starts, so what the agent says next goes to the threads rather
            // than into a terminal the operator has already left.
            let _ = self.events.send(TaskExecutionUpdate::Finished(
                task.id.clone(),
                Ok(task.clone()),
            ));
            let result = match target {
                TaskExecutionMode::Autopilot => {
                    self.recorder
                        .resume_autopilot_after_operator(task.clone())
                        .await
                }
                TaskExecutionMode::Operator => self.recorder.start_operator(task.clone()).await,
            };
            return match result {
                Ok(started) => Ok(TurnObservation::Continued(Box::new(started))),
                Err(error) => {
                    self.announce_start_failure(&error);
                    Ok(TurnObservation::StartFailed(Box::new(error)))
                }
            };
        }
        if !matches!(event, CommandEvent::Exited(0)) {
            let refusal = stream.as_mut().and_then(|decoder| decoder.refusal());
            // A window that reopens on its own is the one ending that is not a
            // failure: the task keeps its place, and comes back when the clock runs
            // out rather than when the operator reads about it.
            if let Some(AgentRefusal::Window {
                window,
                clears_at_ms,
            }) = &refusal
            {
                let exit_code = match event {
                    CommandEvent::Exited(code) => Some(code),
                    _ => None,
                };
                let result = self
                    .recorder
                    .hold_for_limit(&task, run, window.clone(), *clears_at_ms, exit_code)
                    .await;
                return self.settled(&task, result);
            }
            // A token a renewal revoked mid-run is not the operator's to fix: the next
            // turn starts with the newer sign-in.
            if let Some(AgentRefusal::SignIn {
                run_began_at_ms, ..
            }) = &refusal
                && self.recorder.sign_in_renewed_since(&task, *run_began_at_ms)
            {
                tracing::info!(
                    task = %task.id,
                    "the account refused a sign-in renewed during the run; resuming with the newer one"
                );
                return self.continue_autopilot(task, run).await;
            }
            // What the account said is a better account of the ending than the exit
            // code is, and it is the only sentence a stopped task has to offer.
            let said = match &refusal {
                Some(AgentRefusal::Stopped { said } | AgentRefusal::SignIn { said, .. }) => {
                    Some(said.as_str())
                }
                _ => None,
            };
            let diagnostic = said.or_else(|| {
                stream
                    .as_mut()
                    .and_then(|decoder| decoder.failure_message())
            });
            let result = self.recorder.finish(&task, run, event, diagnostic).await;
            return self.settled(&task, result);
        }
        match mode {
            TaskExecutionMode::Autopilot => {
                // What a turn decided is what it said. A turn that left something
                // for the operator waits for them; one that left nothing is resumed,
                // because altitude keeps a task going until the agent can say why it
                // should stop. Nothing is asked again: the threads are the answer,
                // and the ending each of these paths records is the run's own.
                let task = match self.recorder.store.get(&task.id).await {
                    Ok(Some(moved)) => moved,
                    _ => task,
                };
                if task.facts.waits_on_operator() {
                    let result = self
                        .recorder
                        .await_operator(&task, run, TaskExecutionPauseReason::AwaitingOperator)
                        .await;
                    return self.settled(&task, result);
                }
                // A turn that ends with nothing asked while its pull requests are
                // still open has nothing to start the next one from but those pull
                // requests, so the next one waits for them to say something.
                if task.facts.pending_inputs.is_empty() && task.has_open_pull_requests() {
                    let result = self.recorder.wait_on_pull_requests(&task, Some(run)).await;
                    let observation = self.settled(&task, result);
                    // A message that landed after the ending was read is still unread,
                    // and the wait would sit on it until the checks move: it wakes the
                    // task now, under the same lock any other ending of the wait takes.
                    self.record_pull_request_look(&task, |task, _| unread_messages(task))
                        .await;
                    return observation;
                }
                if !task.facts.pending_inputs.is_empty() {
                    tracing::info!(
                        task_id = %task.id,
                        messages = task.facts.pending_inputs.len(),
                        "a message arrived mid-turn; the next turn reads it"
                    );
                } else if self.nudge_changed_nothing(&task, run).await {
                    // Resuming it again would find the same state and end the same way,
                    // turn after turn: an agent that answered a reply in its review and
                    // left it open has nothing to raise. It waits for the operator.
                    tracing::info!(task = %task.id, "a resumed turn said nothing; waiting on the operator");
                    let result = self
                        .recorder
                        .await_operator(&task, run, TaskExecutionPauseReason::AwaitingOperator)
                        .await;
                    return self.settled(&task, result);
                }
                self.continue_autopilot(task, run).await
            }
            // An operator's terminal ending is dropping the task off their desk,
            // which is the same thing as handing it back deliberately: the work
            // carries on under autopilot rather than the task being closed out.
            TaskExecutionMode::Operator => {
                if !self.recorder.continue_turn(run).await? {
                    return Ok(TurnObservation::SettledElsewhere);
                }
                // Exiting the harness is leaving the terminal: the take over is over,
                // so the shell that was the operator's closes and the task carries on
                // headless. Without this the autopilot run that follows paints its
                // conversation into a terminal nobody is holding.
                let _ = self.events.send(TaskExecutionUpdate::Finished(
                    task.id.clone(),
                    Ok(task.clone()),
                ));
                // A task carried to an operator's machine goes back when they leave it.
                // Only an operator's machine can be the one holding it: a take over moves
                // work towards a person, and a remote has none. So the way home is
                // attached here or not at all, and where it is not, the task is simply
                // piloted where it is.
                if task.facts.arrived_from.is_some() && self.sends_home().is_some() {
                    self.hand_back(task.clone());
                    return Ok(TurnObservation::SettledElsewhere);
                }
                // The next turn is told what happened to it, so the agent picks up from
                // the conversation rather than wondering why the operator went quiet.
                // Recorded as a notice rather than as input: this task has a live
                // sandbox and the turn continuing in it, so there is nothing to queue.
                if let Err(error) = self
                    .recorder
                    .record(
                        &task.id,
                        &notice_event(
                            &task,
                            "altitude: the operator has left the task. You are back under \
                             altitude's control; continue the work from wherever the \
                             conversation left it.",
                        ),
                    )
                    .await
                {
                    tracing::warn!(task_id = %task.id, %error, "could not say the operator left a task");
                }
                return match self
                    .recorder
                    .resume_autopilot_after_operator(task.clone())
                    .await
                {
                    Ok(started) => Ok(TurnObservation::Continued(Box::new(started))),
                    Err(error) => {
                        self.announce_start_failure(&error);
                        Ok(TurnObservation::StartFailed(Box::new(error)))
                    }
                };
            }
        }
    }

    // Whether this turn was the resume that follows a turn ending with nothing handed
    // back, and the agent spent it without opening, answering or closing a thread.
    async fn nudge_changed_nothing(&self, task: &Task, run: &Turn) -> bool {
        let Ok(events) = self.recorder.store.events(&task.id).await else {
            return false;
        };
        let Some(started) = events.iter().rposition(|(_, event)| {
            matches!(event, TaskHistoryEvent::TurnStarted { turn_id, .. } if *turn_id == run.id)
        }) else {
            return false;
        };
        let is_nudge = started > 0
            && matches!(
                events[started - 1].1,
                TaskHistoryEvent::TurnEnded {
                    outcome: TurnOutcome::Continued,
                    ..
                }
            );
        is_nudge
            && !events[started + 1..].iter().any(|(_, event)| {
                matches!(
                    event,
                    TaskHistoryEvent::ThreadOpened { .. }
                        | TaskHistoryEvent::ThreadMessagePosted { .. }
                        | TaskHistoryEvent::ThreadResolved { .. }
                        | TaskHistoryEvent::ThreadReopened { .. }
                        | TaskHistoryEvent::PullRequestLinked { .. }
                )
            })
    }

    async fn continue_autopilot(
        &self,
        task: Task,
        run: &Turn,
    ) -> Result<TurnObservation, TaskRecorderError> {
        if self.yields_after_turn {
            let result = self.recorder.yield_continuation(&task, run).await;
            return self.settled(&task, result);
        }
        if !self.recorder.continue_turn(run).await? {
            return Ok(TurnObservation::SettledElsewhere);
        }
        match self.recorder.continue_autopilot(task).await {
            Ok(started) => Ok(TurnObservation::Continued(Box::new(started))),
            Err(error) => {
                self.announce_start_failure(&error);
                Ok(TurnObservation::StartFailed(Box::new(error)))
            }
        }
    }
}
