use std::{error::Error, io};

use crate::{
    config::Config,
    db::Database,
    instance,
    isolation::{self, IsolationBackend, IsolationEngine, MicrosandboxIsolation, TestbedIsolation},
    logging,
    task::{
        Task, TaskExecutionPauseReason, TaskExecutionStatus, TaskRecorder, TaskRunner, TaskStore,
        TurnRest,
    },
};

// One shot of this remote's own work: take the same single-owner lock the resident
// client and remote take, recover what a process that is gone left behind, claim at
// most one due task, and drive it and every turn it starts to a durable rest.
// Ordinary admission is never enabled, so no second task starts and no watcher is left
// behind. What it prints is the store's own answer, not a future's, so a caller can
// trust the line and the exit status without reading the task.
pub(super) async fn run(config: &Config) -> Result<(), Box<dyn Error>> {
    // Logs go to the file, so stdout carries the one line a caller reads.
    let _log = logging::init(config).ok();
    // The lock is taken before the database is opened or anything is recovered: the
    // recovery below is safe only while this is the one process holding the store. A
    // resident remote working the same directory refuses this one, and this one
    // refuses it.
    let _instance = instance::Instance::claim(&config.database_path())?;
    match IsolationBackend::from_env_var() {
        IsolationBackend::Microsandbox => work(config, MicrosandboxIsolation::new(config)).await,
        IsolationBackend::Testbed => work(config, TestbedIsolation::new(config)).await,
    }
}

async fn work<E>(config: &Config, isolation: E) -> Result<(), Box<dyn Error>>
where
    E: IsolationEngine + Clone + 'static,
{
    // The runtime before the store: recovery may have to park a sandbox a previous
    // process left running, and a start cannot proceed without one. A runtime that
    // cannot come up is the caller's problem, not a task's, so it stops the
    // invocation rather than being reported as work.
    let mut prepared = isolation::prepare(isolation.clone());
    super::run::wait_until_ready(&mut prepared)
        .await
        .map_err(io::Error::other)?;
    let database = Database::open(config).await.map_err(io::Error::other)?;
    let recorder = TaskRecorder::new(
        TaskStore::new(&database),
        isolation,
        config.clone(),
        crate::agent_engines(),
        config.identity()?,
    );
    // The one recovery that may run: a start claim belongs to the process that wrote
    // it, and every other process is gone, so a claim present here is released, and a
    // run that was interrupted is parked or queued by the same pass. One task's
    // recovery failure is logged and the invocation carries on; stopping the queue
    // for it would hide the rest of it.
    for result in recorder.recover_all().await {
        if let Err(error) = result {
            tracing::warn!(%error, "a task could not be recovered");
        }
    }
    // Dropping the receiver closes the runner's event channel: nothing is watching
    // this process, and an unbounded channel nothing drains is memory the run would
    // spend for no reader.
    let (runner, _updates) = TaskRunner::new(recorder);
    let Some(claimed) = runner.claim_due().await? else {
        println!("idle");
        return Ok(());
    };
    let task_id = claimed.task.id.clone();
    match runner.run_claimed(claimed).await {
        Ok(TurnRest::Durable(task)) => {
            println!("{}", rested(&task));
            Ok(())
        }
        // Another owner settled the run while this one watched it: a suspension, a
        // hand-back or a newer attempt. There is nothing here to try again.
        Ok(TurnRest::SettledElsewhere) => {
            println!("settled {task_id}");
            Ok(())
        }
        Err(error) => Err(Box::new(error)),
    }
}

// One line, the task's own durable state: what a caller logs or parses. A failure
// the store recorded is still a completed invocation — the job was to drive the task
// to its rest — so it is a result and not an error.
fn rested(task: &Task) -> String {
    match &task.facts.execution_status {
        TaskExecutionStatus::Completed => format!("completed {}", task.id),
        TaskExecutionStatus::Failed => format!("failed {}", task.id),
        TaskExecutionStatus::Paused => match &task.facts.execution_pause_reason {
            Some(reason) => format!("paused {} {}", task.id, reason_name(reason)),
            None => format!("paused {}", task.id),
        },
        other => format!("rested {} {other:?}", task.id),
    }
}

fn reason_name(reason: &TaskExecutionPauseReason) -> &'static str {
    use TaskExecutionPauseReason::*;
    match reason {
        AwaitingOperator => "awaiting_operator",
        AwaitingReviewChecks => "awaiting_review_checks",
        ApplicationShutdown => "application_shutdown",
        AwaitingLimit => "awaiting_limit",
        Transfer => "transfer",
        TrackerEnded => "tracker_ended",
        StoppedInTracker => "stopped_in_tracker",
        DelegationWithdrawn => "delegation_withdrawn",
    }
}
