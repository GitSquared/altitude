use std::{error::Error, io};

use crate::{
    config::Config,
    instance,
    isolation::{self, IsolationBackend, IsolationEngine, MicrosandboxIsolation, TestbedIsolation},
    logging,
    task::store::StoreOwner,
    task::{
        Task, TaskExecutionPauseReason, TaskExecutionStatus, TaskRecorder, TaskRunner, TaskState,
        TurnRest, is_due,
    },
};

use super::{once_workers, settings::ServeSettings};

// One shot of this remote's own work: take the same single-owner lock the resident
// client and remote take, recover what a process that is gone left behind, claim at
// most one due task, and drive it and every turn it starts to a durable rest.
// Ordinary admission is never enabled, so the command starts nothing else. The one
// line and the status are this command's contract and live here with it.
pub(super) async fn run(
    config: &Config,
    settings: &ServeSettings,
    listen: Option<&str>,
) -> Result<(), Box<dyn Error>> {
    // Logs go to the file, so stdout carries the one line a caller reads.
    let _log = logging::init(config).ok();
    // This file lock fences one machine's data directory and nothing else. On a shared
    // store it does not make this process the only owner, so the store's own invocation
    // lease below is what makes recovery and worker work safe.
    let _instance = instance::Instance::claim(&config.database_path())?;
    // A `[store]` selecting an external backend is opened here through the same
    // `TaskState` the reply and state callers use; the worker transport and the
    // checkpoint pipeline below are unchanged.
    let store = TaskState::open(config, settings.store.as_ref()).await?;
    let owner_id = format!("{}-{}", config.identity()?.id, uuid::Uuid::new_v4());
    let Some(owner) = store.acquire_owner(&owner_id).await? else {
        // Another live invocation owns this store. Refuse before a sandbox is grown or
        // anything is recovered, rather than recovering over a claim or a worker it is
        // still using.
        println!("store_busy");
        return Err(
            "another altitude invocation owns this task store; retry once it finishes".into(),
        );
    };
    // A remote configured with [workers] owns no sandbox runtime: it grows one
    // disposable host through the operator's scripts and drives the claimed task on
    // it. The rest of this file is the same either way, because the worker engine is
    // an `IsolationEngine` like the local ones.
    let store = store.with_owner(&owner_id);
    let report = if settings.workers.is_some() {
        let workers = once_workers::start(config, settings, listen).await?;
        work(config, settings, store, &owner, workers.isolation()).await
    } else {
        match IsolationBackend::from_env_var() {
            IsolationBackend::Microsandbox => {
                work(
                    config,
                    settings,
                    store,
                    &owner,
                    MicrosandboxIsolation::new(config),
                )
                .await
            }
            IsolationBackend::Testbed => {
                work(
                    config,
                    settings,
                    store,
                    &owner,
                    TestbedIsolation::new(config),
                )
                .await
            }
        }
    };
    // Give the lease back rather than leaving the next invocation to wait for it to
    // expire.
    owner.release().await;
    let report = report?;
    println!("{}", report.line());
    match report {
        Report::RecoveryFailed { failed } => {
            Err(format!("{failed} task(s) could not be recovered; nothing was claimed").into())
        }
        Report::Reconnecting { deferred } => Err(format!(
            "{deferred} task(s) are on a host that has not rejoined yet; they were kept and \
             this invocation should be retried"
        )
        .into()),
        _ => Ok(()),
    }
}

async fn work<E>(
    config: &Config,
    settings: &ServeSettings,
    store: TaskState,
    owner: &StoreOwner,
    isolation: E,
) -> Result<Report, Box<dyn Error>>
where
    E: IsolationEngine + Clone + 'static,
{
    // Losing the lease means another process has taken this store over. Stop before the
    // next step that would recover a claim or a sandbox it may own.
    let ensure_owner = |owner: &StoreOwner| -> Result<(), Box<dyn Error>> {
        if owner.has_lost() {
            Err(
                "this invocation lost the task store to another process; nothing more was written"
                    .into(),
            )
        } else {
            Ok(())
        }
    };
    ensure_owner(owner)?;
    // The runtime before the store: recovery may have to park a sandbox a previous
    // process left running, and a start cannot proceed without one. A runtime that
    // cannot come up is the caller's problem, not a task's, so it stops the
    // invocation rather than being reported as work.
    let mut prepared = isolation::prepare(isolation.clone());
    super::run::wait_until_ready(&mut prepared)
        .await
        .map_err(io::Error::other)?;
    ensure_owner(owner)?;
    let recorder = TaskRecorder::new(
        store,
        isolation,
        config.clone(),
        crate::agent_engines(),
        config.identity()?,
    )
    .with_checkpoints(super::run::checkpoint_stores(config, settings).map_err(io::Error::other)?);
    // The one recovery that may run, and only under the store's invocation lease: a
    // start claim belongs to the process that wrote it, and the lease says no other
    // process is live, so a claim present here is released and a run that was
    // interrupted is parked or queued by the same pass. A task that cannot be recovered
    // is not something to claim around: the scan is reported as failed rather than
    // mistaken for a quiet queue.
    ensure_owner(owner)?;
    let mut failed = 0;
    let mut deferred = 0;
    for result in recorder.recover_all().await {
        match result {
            Ok(_) => {}
            // A host the record names that is not visible yet is not a failure: the task
            // and its sandbox are kept, and a later invocation recovers it once the host
            // rejoins. Reporting it as idle would be a lie — nothing was claimed and the
            // work is still out there — so the caller is told to try again.
            Err(error) if error.is_sandbox_unreachable() => {
                tracing::warn!(%error, "a task's sandbox is not reachable yet");
                deferred += 1;
            }
            Err(error) => {
                tracing::error!(%error, "a task could not be recovered");
                failed += 1;
            }
        }
    }
    if failed > 0 {
        return Ok(Report::RecoveryFailed { failed });
    }
    if deferred > 0 {
        return Ok(Report::Reconnecting { deferred });
    }
    // The runner's notifications have no reader here, and an unbounded channel
    // nothing drains is memory a long run would spend for nothing: close it before
    // the run starts, so every notification is dropped rather than held.
    let (runner, updates) = TaskRunner::new(recorder);
    drop(updates);
    ensure_owner(owner)?;
    let Some(claimed) = runner.claim_due().await? else {
        return Ok(Report::Idle);
    };
    let task_id = claimed.task.id.clone();
    ensure_owner(owner)?;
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
    Reconnecting {
        deferred: usize,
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
            Report::Reconnecting { deferred } => format!("reconnecting {deferred}"),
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
