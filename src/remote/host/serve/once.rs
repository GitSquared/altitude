use std::{error::Error, io};

use crate::{
    config::Config,
    db::Database,
    instance,
    isolation::{self, IsolationBackend, IsolationEngine, MicrosandboxIsolation, TestbedIsolation},
    logging,
    task::{
        Task, TaskExecutionPauseReason, TaskExecutionStatus, TaskRecorder, TaskRunner, TaskStore,
        TurnRest, is_due,
    },
};

use super::settings::ServeSettings;

// One shot of this remote's own work: take the same single-owner lock the resident
// client and remote take, recover what a process that is gone left behind, claim at
// most one due task, and drive it and every turn it starts to a durable rest.
// Ordinary admission is never enabled, so the command starts nothing else. The one
// line and the status are this command's contract and live here with it.
pub(super) async fn run(config: &Config, settings: &ServeSettings) -> Result<(), Box<dyn Error>> {
    // The boundary of this first slice, checked before the store is opened or
    // anything is recovered. A remote configured with [workers] grows beyond this
    // machine through a fleet, and driving one box for one task is a later slice;
    // refusing here keeps that config from silently becoming local Microsandbox.
    if settings.workers.is_some() {
        return Err(
            "altitude serve once runs a standalone remote's own sandbox, but this \
             remote is configured with [workers]. Run `altitude serve` for a workers remote."
                .into(),
        );
    }
    // Logs go to the file, so stdout carries the one line a caller reads.
    let _log = logging::init(config).ok();
    // The lock is taken before the database is opened or anything is recovered: the
    // recovery below is safe only while this is the one process holding the store. A
    // resident remote working the same directory refuses this one, and this one
    // refuses it.
    let _instance = instance::Instance::claim(&config.database_path())?;
    let report = match IsolationBackend::from_env_var() {
        IsolationBackend::Microsandbox => {
            work(config, settings, MicrosandboxIsolation::new(config)).await?
        }
        IsolationBackend::Testbed => work(config, settings, TestbedIsolation::new(config)).await?,
    };
    println!("{}", report.line());
    match report {
        Report::RecoveryFailed { failed } => {
            Err(format!("{failed} task(s) could not be recovered; nothing was claimed").into())
        }
        _ => Ok(()),
    }
}

async fn work<E>(
    config: &Config,
    settings: &ServeSettings,
    isolation: E,
) -> Result<Report, Box<dyn Error>>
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
    )
    .with_checkpoints(super::run::checkpoint_stores(config, settings).map_err(io::Error::other)?);
    // The one recovery that may run: a start claim belongs to the process that wrote
    // it, and every other process is gone, so a claim present here is released, and a
    // run that was interrupted is parked or queued by the same pass. A task that
    // cannot be recovered is not something to claim around: the scan is reported as
    // failed rather than mistaken for a quiet queue.
    let mut failed = 0;
    for result in recorder.recover_all().await {
        if let Err(error) = result {
            tracing::error!(%error, "a task could not be recovered");
            failed += 1;
        }
    }
    if failed > 0 {
        return Ok(Report::RecoveryFailed { failed });
    }
    // The runner's notifications have no reader here, and an unbounded channel
    // nothing drains is memory a long run would spend for nothing: close it before
    // the run starts, so every notification is dropped rather than held.
    let (runner, updates) = TaskRunner::new(recorder);
    drop(updates);
    let Some(claimed) = runner.claim_due().await? else {
        return Ok(Report::Idle);
    };
    let task_id = claimed.task.id.clone();
    match runner.run_claimed(claimed).await {
        Ok(TurnRest::Durable(task)) => {
            // The store can queue the next turn in the same write that pauses the
            // task — an instruction the run never read — and a reply can land just
            // after that write. Either way a continuation is pending and another
            // invocation owns it, so the record is read again rather than reported
            // from the settled snapshot.
            let current = runner.task(&task.id).await.ok().flatten();
            Ok(report_rested(&task, current.as_ref()))
        }
        // Another owner settled the run while this one watched it: a suspension, a
        // hand-back or a newer attempt. There is nothing here to try again.
        Ok(TurnRest::SettledElsewhere) => Ok(Report::Settled { task_id }),
        Err(error) => Err(Box::new(error)),
    }
}

// The contract this command owns: one line and one status. A successful scan reports
// the store's own answer; a scan that could not read some tasks reports that instead
// of pretending nothing was due; and a task whose next turn is already queued is a
// continuation another invocation owns rather than a rest.
enum Report {
    Idle,
    Rested {
        task_id: String,
        state: &'static str,
        reason: Option<&'static str>,
    },
    Queued {
        task_id: String,
    },
    Settled {
        task_id: String,
    },
    RecoveryFailed {
        failed: usize,
    },
}

impl Report {
    fn line(&self) -> String {
        match self {
            Report::Idle => "idle".to_owned(),
            Report::Rested {
                task_id,
                state,
                reason,
            } => match reason {
                Some(reason) => format!("{state} {task_id} {reason}"),
                None => format!("{state} {task_id}"),
            },
            Report::Queued { task_id } => format!("queued {task_id}"),
            Report::Settled { task_id } => format!("settled {task_id}"),
            Report::RecoveryFailed { failed } => format!("recovery_failed {failed}"),
        }
    }
}

fn report_rested(settled: &Task, current: Option<&Task>) -> Report {
    let latest = current.unwrap_or(settled);
    if is_due(latest) {
        return Report::Queued {
            task_id: latest.id.clone(),
        };
    }
    let (state, reason) = match &latest.facts.execution_status {
        TaskExecutionStatus::Completed => ("completed", None),
        TaskExecutionStatus::Failed => ("failed", None),
        TaskExecutionStatus::Paused => (
            "paused",
            latest
                .facts
                .execution_pause_reason
                .as_ref()
                .map(reason_name),
        ),
        other => {
            tracing::warn!(task = %latest.id, ?other, "a settled task is not at a known rest");
            ("rested", None)
        }
    };
    Report::Rested {
        task_id: latest.id.clone(),
        state,
        reason,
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
