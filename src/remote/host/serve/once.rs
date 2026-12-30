use std::{error::Error, io, path::Path, sync::Arc, time::Duration};

use axum::{
    body::{Bytes, to_bytes},
    extract::State,
    http::{
        HeaderMap, StatusCode,
        header::{HeaderName, HeaderValue},
    },
};

use crate::{
    cli::OnceArgs,
    config::Config,
    credentials::renewal,
    instance,
    isolation::{self, IsolationBackend, IsolationEngine, MicrosandboxIsolation, TestbedIsolation},
    logging,
    task::{
        Task, TaskExecutionPauseReason, TaskExecutionStatus, TaskRecorder, TaskRunner, TaskState,
        TurnRest, is_due, store::StoreOwner,
    },
};

use super::{StoreWork, intake, once_workers, settings::ServeSettings};

pub(super) async fn run(
    config: &Config,
    settings: &ServeSettings,
    listen: Option<&str>,
    args: &OnceArgs,
) -> Result<(), Box<dyn Error>> {
    // Logs go to the file, so stdout carries the one line a caller reads.
    let _log = logging::init(config).ok();
    // A signed request is admitted and acknowledged, not run: it is not a task yet,
    // and a later invocation claims what it committed. This path takes no execution
    // owner, so concurrent deliveries do not serialize on one another and a running
    // resident does not block one.
    if let Some(path) = &args.linear_request {
        return admit_request(config, settings, args, path).await;
    }
    let (report, _retry) = tick(config, settings, listen).await?;
    if !matches!(report, Report::LocalBusy { .. }) {
        println!("{}", report.line());
    }
    report.finish()
}

pub(super) async fn tick(
    config: &Config,
    settings: &ServeSettings,
    listen: Option<&str>,
) -> Result<(Report, Option<Duration>), Box<dyn Error>> {
    // This file lock fences one machine's data directory and nothing else. On a shared
    // store it does not make this process the only owner, so the store's own invocation
    // owner below is what makes recovery and worker work safe.
    let _instance = match instance::Instance::claim(&config.database_path()) {
        Ok(instance) => instance,
        Err(error @ instance::ClaimError::InUse { .. }) => {
            return Ok((Report::LocalBusy { error }, None));
        }
        Err(error) => return Err(error.into()),
    };
    // A `[store]` selecting an external backend is opened here through the same
    // `TaskState` the reply and state callers use; the worker transport and the
    // checkpoint pipeline below are unchanged.
    let store = TaskState::open(config, settings.store.as_ref()).await?;
    let owner_id = super::run::invocation_id(config)?;
    let Some(owner) = store.acquire_owner(&owner_id).await? else {
        // Another process holds the store. Refuse before a sandbox is grown or anything
        // is recovered, and name what the operator has to reconcile: there is no
        // takeover by expiry, because an expired row cannot show the holder is gone.
        return Ok((
            Report::StoreBusy {
                holder: store.held_owner().await?.map(|(holder, _)| holder),
            },
            None,
        ));
    };
    let credential_retry = match renewal::run_once(config, settings).await {
        Ok(pass) => {
            if !pass.outcomes.is_empty() {
                tracing::debug!(profiles = pass.outcomes.len(), "checked credential renewal");
            }
            pass.retry_after_ms
                .map(|millis| Duration::from_millis(millis.max(1) as u64))
        }
        Err(error) => {
            return Err(release_before(
                owner,
                format!("the credential renewal pass could not finish: {error}").into(),
            )
            .await);
        }
    };
    // A cold coordinator reports to the tracker around the turn it takes: before, so
    // a reply that arrived since the last invocation is recorded and can put a task
    // back in line for this pass to claim; after, so the question or completion the
    // turn produced reaches the issue in the same invocation. The resident runs the
    // same passes from its own loop; a one-shot runs exactly one and flushes the
    // durable ledger when it is done.
    //
    // Every failure after the owner is taken releases it first. A stranded owner is
    // fail-closed and needs the operator to reconcile, so an ordinary credential or
    // database error must not leave one behind.
    let coordinator = if settings.tracker.is_some() {
        let built = match intake::LinearIntake::open(config, settings).await {
            Ok(intake) => intake.coordinator_tracker(true).await,
            Err(error) => Err(error),
        };
        match built {
            Ok(coordinator) => coordinator,
            Err(error) => {
                return Err(release_before(
                    owner,
                    format!("the Linear coordinator could not be opened: {error}").into(),
                )
                .await);
            }
        }
    } else {
        None
    };
    let reporting_host = coordinator.as_ref().map(|_| StoreWork::new(store.clone()));
    if let (Some(tracker), Some(reporting_host)) = (&coordinator, &reporting_host)
        && let Err(error) = tracker.run_once(reporting_host).await
    {
        return Err(release_before(
            owner,
            format!("the Linear reporting pass did not finish before the turn: {error}").into(),
        )
        .await);
    }
    // A remote configured with [workers] owns no sandbox runtime: it grows one
    // disposable host through the operator's scripts and drives the claimed task on
    // it. The rest of this file is the same either way, because the worker engine is
    // an `IsolationEngine` like the local ones.
    let report = if let Some(workers) = &settings.workers
        && let Some(endpoint) = &workers.https_url
    {
        super::worker_turn::dispatch(config, &store, workers, endpoint).await
    } else if settings.workers.is_some() {
        let workers = match once_workers::start(config, settings, listen).await {
            Ok(workers) => workers,
            Err(error) => return Err(release_before(owner, error).await),
        };
        work(config, settings, store, workers.isolation()).await
    } else {
        match IsolationBackend::from_env_var() {
            IsolationBackend::Microsandbox => {
                work(config, settings, store, MicrosandboxIsolation::new(config)).await
            }
            IsolationBackend::Testbed => {
                work(config, settings, store, TestbedIsolation::new(config)).await
            }
        }
    };
    // The pass after the turn rereads the ledger, so its deadline is the one the
    // caller schedules: a deferred delivery or a report the provider refused is a
    // reason to come back, and a one-shot never sleeps itself. The owner is given
    // back checked on every path, so a graceful failure leaves the store free.
    let reporting = match (&coordinator, &reporting_host) {
        (Some(tracker), Some(reporting_host)) => tracker.run_once(reporting_host).await,
        _ => Ok(None),
    };
    let released = owner.release_checked().await;
    let retry = match reporting {
        Ok(retry) => {
            released.map_err(|error| -> Box<dyn Error> {
                format!("could not release the task store: {error}").into()
            })?;
            retry
        }
        Err(error) => {
            return Err(match released {
                Ok(()) => {
                    format!("the Linear reporting pass did not finish after the turn: {error}")
                        .into()
                }
                Err(release) => format!(
                    "the Linear reporting pass did not finish after the turn: {error}; could not \
                     release the task store: {release}"
                )
                .into(),
            });
        }
    };
    let report = report?;
    let retry = match (retry, report.retry_after()) {
        (Some(reporting), Some(provision)) => Some(reporting.min(provision)),
        (Some(reporting), None) => Some(reporting),
        (None, provision) => provision,
    };
    let retry = match (retry, credential_retry) {
        (Some(current), Some(credential)) => Some(current.min(credential)),
        (Some(current), None) => Some(current),
        (None, credential) => credential,
    };
    Ok((report, retry))
}

async fn release_before(owner: StoreOwner, error: Box<dyn Error>) -> Box<dyn Error> {
    match owner.release_checked().await {
        Ok(()) => error,
        Err(release) => format!("{error}; could not release the task store: {release}").into(),
    }
}

async fn admit_request(
    config: &Config,
    settings: &ServeSettings,
    args: &OnceArgs,
    path: &Path,
) -> Result<(), Box<dyn Error>> {
    let signature = args
        .linear_signature
        .as_deref()
        .ok_or("--linear-request needs --linear-signature")?;
    let delivery_id = args
        .linear_delivery
        .as_deref()
        .ok_or("--linear-request needs --linear-delivery")?;
    // The size is enforced while reading: a delivery larger than the handler accepts
    // is refused after one byte past the limit, never read whole into memory.
    let body = intake::read_body(path)?;
    let intake = intake::LinearIntake::open(config, settings).await?;
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("linear-signature"),
        HeaderValue::from_str(signature)?,
    );
    headers.insert(
        HeaderName::from_static("linear-delivery"),
        HeaderValue::from_str(delivery_id)?,
    );
    // The same handler a hosted `POST` reaches, so the acknowledgement and the
    // refusals the CLI reports are the ones the request path answers.
    let response = intake::webhook(State(Arc::new(intake)), headers, Bytes::from(body)).await;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await?;
    let line = String::from_utf8_lossy(&bytes);
    let line = line.trim_end();
    if !line.is_empty() {
        println!("{line}");
    }
    match status {
        StatusCode::OK => Ok(()),
        other => Err(format!("the Linear intake was refused with HTTP {other}").into()),
    }
}
pub(super) async fn work<E>(
    config: &Config,
    settings: &ServeSettings,
    store: TaskState,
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
    work_prepared(config, settings, store, isolation).await
}

pub(super) async fn work_prepared<E>(
    config: &Config,
    settings: &ServeSettings,
    store: TaskState,
    isolation: E,
) -> Result<Report, Box<dyn Error>>
where
    E: IsolationEngine + Clone + 'static,
{
    let recorder = TaskRecorder::new(
        store,
        isolation,
        config.clone(),
        crate::agent_engines(),
        config.identity()?,
    )
    .with_checkpoints(super::run::checkpoint_stores(config, settings).map_err(io::Error::other)?)
    .without_sandbox_renewal();
    // The one recovery that may run, and only under the store's invocation lease: a
    // start claim belongs to the process that wrote it, and the lease says no other
    // process is live, so a claim present here is released and a run that was
    // interrupted is parked or queued by the same pass. A task that cannot be recovered
    // is not something to claim around: the scan is reported as failed rather than
    // mistaken for a quiet queue.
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
    let (runner, updates) = TaskRunner::for_one_turn(recorder);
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

// How long a cold tick waits before re-running an idempotent enqueue hook. The
// worker's own callbacks wake it sooner once the turn starts; this only bounds a
// lost or slow hand-off.
const PROVISION_RECONCILE: Duration = Duration::from_secs(60);

pub(super) enum Report {
    Idle,
    Dispatched {
        task_id: String,
    },
    // The worker request is durably recorded but no worker is active yet: the
    // deployment's own queue consumer runs the slow provision and the worker's
    // authenticated callbacks later drive the turn. Distinct from `dispatched`,
    // so a delayed provision is never mistaken for a live worker.
    Provisioning {
        task_id: String,
    },
    LocalBusy {
        error: instance::ClaimError,
    },
    StoreBusy {
        holder: Option<String>,
    },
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
            Report::Dispatched { task_id } => format!("dispatched {task_id}"),
            Report::Provisioning { task_id } => format!("provisioning {task_id}"),
            Report::LocalBusy { .. } | Report::StoreBusy { .. } => "store_busy".to_owned(),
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

    // A recorded-but-not-yet-active request is a reason to come back: the VM may
    // still be starting, or the enqueue hook lost its hand-off. The worker's own
    // callbacks wake the tick sooner once the turn really starts.
    pub(super) fn retry_after(&self) -> Option<Duration> {
        matches!(self, Report::Provisioning { .. }).then_some(PROVISION_RECONCILE)
    }

    pub(super) fn finish(self) -> Result<(), Box<dyn Error>> {
        match self {
            Report::LocalBusy { error } => Err(error.into()),
            Report::StoreBusy {
                holder: Some(holder),
            } => Err(format!(
                "altitude invocation {holder} owns this task store; if it is gone, run \
                 `altitude serve store reconcile --owner {holder} --yes` once you have \
                 established that"
            )
            .into()),
            Report::StoreBusy { holder: None } => {
                Err("another altitude invocation owns this task store; retry later".into())
            }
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
