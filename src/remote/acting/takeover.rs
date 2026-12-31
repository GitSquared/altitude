use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::time::sleep;

use crate::{
    config::{Config, DEFAULT_PORT},
    isolation::IsolationEngine,
    remote::{
        Compatibility, Handover, HandoverRecord, LinkClient, OperatorClient, OperatorError,
        RecordedEvent, RemoteKeyStatus, RemoteKeys, TRANSCRIPT_FILE, TaskSummary, Transfer,
        TransferPart, WORK_FILE, WORK_PLAIN_FILE, acting::pending_takeover, archive, meet,
        operator_client::TakeoverOutcome, operator_proof::TakeoverCheckpoint, protocol,
    },
    task::{
        Task, TaskArrival, TaskExecutionMode, TaskExecutionPauseReason, TaskExecutionStatus,
        TaskHistoryEvent, TaskRunner, capsule_name, checkpoint,
    },
};
use reqwest::redirect::Policy;
use std::fs;

pub async fn bring_home<E>(
    address: &str,
    summary: &TaskSummary,
    keys: &RemoteKeys,
    client: &LinkClient,
    runner: &TaskRunner<E>,
    transfer: &Transfer,
) -> Result<String, String>
where
    E: IsolationEngine + Clone + 'static,
{
    let remembered = keys.remembered(address).await.map_err(|e| e.to_string())?;
    let sighting = meet(address, DEFAULT_PORT, remembered.as_deref())
        .await
        .map_err(|e| e.to_string())?;
    if sighting.key_status == RemoteKeyStatus::Changed {
        return Err("the remote's key changed; trust its new key before taking a task".into());
    }
    if sighting.compatibility == Compatibility::RequiresUpdate {
        return Err(format!(
            "{} needs an update before it can hand a task over",
            sighting.announcement.label_or_address(address)
        ));
    }
    let peer: iroh::EndpointAddr = sighting.ticket.into();
    tracing::info!(task = %summary.id, address, "taking a task home from a remote");
    // While the other machine collects, the bar reports what it reports rather than
    // standing still: the files are being walked over there, not here.
    let polling = {
        let client = client.clone();
        let peer = peer.clone();
        let task_id = summary.id.clone();
        let transfer = transfer.watcher();
        let done = Arc::new(AtomicBool::new(false));
        let finished = Arc::clone(&done);
        tokio::spawn(async move {
            while !finished.load(Ordering::Relaxed) {
                if let Some(update) = client.take_progress(&peer, &task_id).await {
                    transfer.reported(update);
                }
                sleep(Duration::from_millis(300)).await;
            }
        });
        done
    };
    let handover = client
        .prepare_take(&peer, &summary.id)
        .await
        .map_err(|e| e.to_string())?;
    polling.store(true, Ordering::Relaxed);
    if handover.task_id != summary.id {
        return Err("the remote prepared another task".into());
    }
    uuid::Uuid::parse_str(&handover.transfer_id)
        .map_err(|_| "invalid transfer identifier".to_owned())?;
    // The staged record survives a lost acknowledgement or either process restarting.
    for task in runner.list().await.map_err(|e| e.to_string())? {
        let history = runner.events(&task.id).await.map_err(|e| e.to_string())?;
        let is_arrival = history.iter().any(|(_, event)| {
            matches!(event,
            TaskHistoryEvent::TransferArriving { transfer_id, source, .. }
            if transfer_id == &handover.transfer_id && source == &peer.id.to_string())
        });
        if !is_arrival {
            continue;
        }
        let is_landed = history.iter().any(|(_, event)| matches!(event,
            TaskHistoryEvent::TransferLanded { transfer_id, .. } if transfer_id == &handover.transfer_id));
        if !is_landed {
            complete_landing(
                &peer,
                &handover.transfer_id,
                client,
                runner,
                &task,
                transfer,
                address,
            )
            .await?;
        }
        return Ok(task.id);
    }
    let outcome = receive(&peer, &handover, client, runner, transfer, address).await;
    if let Err(error) = &outcome {
        // The task stays where it was, so the log is where the reason outlives the
        // line the interface showed for a moment.
        tracing::error!(
            task = %summary.id,
            transfer_id = %handover.transfer_id,
            %error,
            "a task could not be taken home; it stays where it was"
        );
        give_back(&peer, &handover.transfer_id, client).await;
    }
    outcome
}

async fn receive<E>(
    peer: &iroh::EndpointAddr,
    handover: &Handover,
    client: &LinkClient,
    runner: &TaskRunner<E>,
    transfer: &Transfer,
    address: &str,
) -> Result<String, String>
where
    E: IsolationEngine + Clone + 'static,
{
    let landing = tempfile::tempdir().map_err(|e| e.to_string())?;
    if handover.history.len > protocol::MAX_BLOB_BYTES {
        return Err("task history exceeds the transfer limit".into());
    }
    // The history is the smallest part and it decides the rest, so it arrives
    // before the bar appears: what is counted is what is still to come.
    transfer.waiting("taking over…");
    let history_path = landing.path().join("history.json");
    client
        .fetch_part(
            peer,
            &handover.transfer_id,
            TransferPart::History,
            &handover.history,
            &history_path,
            transfer,
        )
        .await
        .map_err(|e| e.to_string())?;
    let record: HandoverRecord =
        serde_json::from_reader(fs::File::open(history_path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    let project = record.draft.project;
    // Building the base here is a wait with nothing to count, so the bar gives
    // way to the words until there are bytes again.
    transfer.waiting("building the environment here…");
    runner
        .prepare_project(&project, record.draft.agent, transfer)
        .await
        .map_err(|e| e.to_string())?;
    // What travels is the task: its record, the files the work is made of, and the
    // harness's own conversation. Nothing image-shaped does, so the environment is
    // built here and the files go into the sandbox once it exists.
    let files = landing.path().join("files");
    fs::create_dir_all(&files).map_err(|e| e.to_string())?;
    let whole = handover.work.len + handover.transcript.len;
    if whole > 0 {
        transfer.counting(whole);
    }
    if handover.work.len > 0 {
        let packed = landing.path().join(WORK_FILE);
        client
            .fetch_part(
                peer,
                &handover.transfer_id,
                TransferPart::Work,
                &handover.work,
                &packed,
                transfer,
            )
            .await
            .map_err(|e| e.to_string())?;
        let started = Instant::now();
        let bytes = archive::expand(packed, files.join(WORK_PLAIN_FILE))
            .await
            .map_err(|error| format!("the working files could not be expanded: {error}"))?;
        tracing::info!(
            transfer_id = %handover.transfer_id,
            bytes,
            packed_bytes = handover.work.len,
            elapsed_ms = started.elapsed().as_millis(),
            "expanded a task's arriving working files"
        );
    }
    if handover.transcript.len > 0 {
        client
            .fetch_part(
                peer,
                &handover.transfer_id,
                TransferPart::Transcript,
                &handover.transcript,
                &files.join(TRANSCRIPT_FILE),
                transfer,
            )
            .await
            .map_err(|e| e.to_string())?;
    }
    let history = record
        .events
        .into_iter()
        .map(|recorded| (recorded.recorded_at_ms, recorded.event))
        .collect::<Vec<_>>();
    transfer.waiting("starting it…");
    let task = runner
        .land(TaskArrival {
            intent: record.draft.intent,
            project,
            agent: record.draft.agent,
            conversation: record.draft.agent_conversation_id,
            history,
            files: (whole > 0).then_some(files),
            transfer_id: handover.transfer_id.clone(),
            peer: peer.id.to_string(),
            execution_mode: TaskExecutionMode::Operator,
            remote_task_id: None,
            owner: None,
        })
        .await
        .map_err(|e| e.to_string())?;
    if let Err(error) = complete_landing(
        peer,
        &handover.transfer_id,
        client,
        runner,
        &task,
        transfer,
        address,
    )
    .await
    {
        // Nothing has been confirmed, so the source still owns this work: what
        // arrived here is a copy that would be a second task on the same issue.
        // It goes, and the source is told to carry on rather than wait.
        if let Err(problem) = runner.remove_and_wait(task.clone()).await {
            tracing::warn!(task = %task.id, %problem, "could not take back a task that did not land");
        }
        give_back(peer, &handover.transfer_id, client).await;
        return Err(error);
    }
    Ok(task.id)
}

async fn give_back(peer: &iroh::EndpointAddr, transfer_id: &str, client: &LinkClient) {
    if let Err(error) = client.abandon_take(peer, transfer_id).await {
        tracing::warn!(%error, transfer_id, "could not give a transfer back to its owner");
    }
}

async fn complete_landing<E>(
    peer: &iroh::EndpointAddr,
    transfer_id: &str,
    client: &LinkClient,
    runner: &TaskRunner<E>,
    task: &Task,
    transfer: &Transfer,
    address: &str,
) -> Result<(), String>
where
    E: IsolationEngine + Clone + 'static,
{
    // Provisioning is part of landing: the sandbox a task arrives with was the
    // other machine's, so the task that comes back says which one is here.
    let task = runner
        .verify_landing(task.clone())
        .await
        .map_err(|e| e.to_string())?;
    transfer.waiting("putting the files in…");
    runner
        .deliver_arrivals(&task, transfer)
        .await
        .map_err(|e| e.to_string())?;
    client
        .confirm_take(peer, transfer_id)
        .await
        .map_err(|e| e.to_string())?;
    runner
        .finish_transfer(&task.id, transfer_id)
        .await
        .map_err(|e| e.to_string())?;
    // This machine is now the desk the task is worked at, and the address is what
    // sends it home when the person at that desk stops.
    runner
        .note_arrived_from(&task.id, address)
        .await
        .map_err(|e| e.to_string())
}

#[derive(Clone, Debug)]
pub struct HttpsTakeover {
    pub task_id: String,
    pub transfer_id: String,
    pub created: bool,
}

const HTTPS_TAKEOVER_ATTEMPTS: usize = 4;
const HTTPS_TAKEOVER_RETRY_DELAY: Duration = Duration::from_millis(250);

async fn retry_operator<T, F, Fut>(mut operation: F) -> Result<T, OperatorError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, OperatorError>>,
{
    let mut attempt = 0;
    loop {
        attempt += 1;
        match operation().await {
            Ok(value) => return Ok(value),
            Err(error) if error.is_retryable() && attempt < HTTPS_TAKEOVER_ATTEMPTS => {
                sleep(HTTPS_TAKEOVER_RETRY_DELAY * attempt as u32).await;
            }
            Err(error) => return Err(error),
        }
    }
}

enum HttpsTakeoverError {
    Collision(String),
    Other(String),
}

impl From<String> for HttpsTakeoverError {
    fn from(value: String) -> Self {
        Self::Other(value)
    }
}

impl From<&str> for HttpsTakeoverError {
    fn from(value: &str) -> Self {
        Self::Other(value.to_owned())
    }
}

fn download_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(60 * 60))
        .build()
        .map_err(|error| {
            format!(
                "could not prepare the checkpoint download: {}",
                error.without_url()
            )
        })
}

fn refusal_founder(events: &[RecordedEvent], owner: &str) -> Result<(), String> {
    let founder = events.iter().find_map(|recorded| match &recorded.event {
        TaskHistoryEvent::IntentExpressed { operator_id, .. } => Some(operator_id.as_str()),
        _ => None,
    });
    match founder {
        Some(founder) if founder == owner => Ok(()),
        _ => Err("the arriving task was founded by another operator".into()),
    }
}

#[derive(Clone)]
struct LocalTransferBinding {
    task: Task,
    source: String,
    remote_task_id: Option<String>,
    owner: Option<String>,
    transfer_id: String,
}

async fn local_transfers<E>(runner: &TaskRunner<E>) -> Result<Vec<LocalTransferBinding>, String>
where
    E: IsolationEngine + Clone + 'static,
{
    let mut found = Vec::new();
    for task in runner.list().await.map_err(|error| error.to_string())? {
        let history = runner
            .events(&task.id)
            .await
            .map_err(|error| error.to_string())?;
        for (_, event) in history {
            if let TaskHistoryEvent::TransferArriving {
                transfer_id,
                source,
                remote_task_id,
                owner,
                ..
            } = event
            {
                found.push(LocalTransferBinding {
                    task: task.clone(),
                    source,
                    remote_task_id,
                    owner,
                    transfer_id,
                });
            }
        }
    }
    Ok(found)
}

fn same_remote_binding(
    binding: &LocalTransferBinding,
    coordinator: &str,
    owner: &str,
    remote_task_id: &str,
) -> bool {
    binding.source == coordinator
        && binding.owner.as_deref() == Some(owner)
        && binding.remote_task_id.as_deref() == Some(remote_task_id)
}

async fn exact_local_task<E>(
    runner: &TaskRunner<E>,
    coordinator: &str,
    owner: &str,
    remote_task_id: &str,
    transfer_id: &str,
) -> Result<Option<Task>, String>
where
    E: IsolationEngine + Clone + 'static,
{
    let matches = local_transfers(runner)
        .await?
        .into_iter()
        .filter(|binding| {
            same_remote_binding(binding, coordinator, owner, remote_task_id)
                && binding.transfer_id == transfer_id
        })
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(one.task.clone())),
        _ => Err("more than one local task claims this takeover".into()),
    }
}

async fn download_checkpoint(
    http: &reqwest::Client,
    checkpoint: &TakeoverCheckpoint,
    destination: &Path,
) -> Result<(), String> {
    checkpoint::download_portable_checkpoint(
        http,
        &checkpoint.reference,
        &checkpoint.transfer,
        destination,
        Some(checkpoint.max_expanded_bytes),
    )
    .await
    .map_err(|error| error.to_string())
}

async fn record_capsule_saved<E>(
    runner: &TaskRunner<E>,
    task_id: &str,
    checkpoint_path: &Path,
) -> Result<(), String>
where
    E: IsolationEngine + Clone + 'static,
{
    let path = checkpoint_path.to_string_lossy().into_owned();
    let history = runner
        .events(task_id)
        .await
        .map_err(|error| error.to_string())?;
    let recorded = history.iter().any(|(_, event)| {
        matches!(event,
            TaskHistoryEvent::CapsuleSaved { has_capsule: true, capsule_path, .. }
                if capsule_path == &path)
    });
    if recorded {
        return Ok(());
    }
    runner
        .recorder()
        .record(
            task_id,
            &[TaskHistoryEvent::CapsuleSaved {
                has_sandbox: false,
                has_capsule: true,
                capsule_path: path,
            }],
        )
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

async fn record_confirmed_landing<E>(
    runner: &TaskRunner<E>,
    task_id: &str,
    transfer_id: &str,
) -> Result<(), String>
where
    E: IsolationEngine + Clone + 'static,
{
    let history = runner
        .events(task_id)
        .await
        .map_err(|error| error.to_string())?;
    let landed = history.iter().any(|(_, event)| {
        matches!(event,
            TaskHistoryEvent::TransferLanded { transfer_id: id, .. } if id == transfer_id)
    });
    if landed {
        return Ok(());
    }
    runner
        .recorder()
        .record(
            task_id,
            &[TaskHistoryEvent::TransferLanded {
                transfer_id: transfer_id.to_owned(),
                execution_status: TaskExecutionStatus::Paused,
                execution_pause_reason: TaskExecutionPauseReason::AwaitingOperator,
            }],
        )
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

async fn bring_https_home_staged<E>(
    config: &Config,
    client: &OperatorClient,
    remote_task_id: &str,
    transfer_id: &str,
    local_owner: &str,
    runner: &TaskRunner<E>,
    transfer: Option<&Transfer>,
) -> Result<HttpsTakeover, HttpsTakeoverError>
where
    E: IsolationEngine + Clone + 'static,
{
    let source = client.coordinator_id();
    let receipt =
        match retry_operator(|| async { client.takeover(remote_task_id, transfer_id).await })
            .await
            .map_err(|error| match error {
                OperatorError::Collision(message) => HttpsTakeoverError::Collision(message),
                other => HttpsTakeoverError::Other(other.to_string()),
            })? {
            TakeoverOutcome::Staged(receipt) => *receipt,
            TakeoverOutcome::Committed => {
                let Some(task) =
                    exact_local_task(runner, &source, local_owner, remote_task_id, transfer_id)
                        .await?
                else {
                    return Err(
                        "the coordinator committed this takeover without a local task for it"
                            .into(),
                    );
                };
                let has_checkpoint = task
                    .facts
                    .capsule_path
                    .as_deref()
                    .filter(|_| task.facts.has_capsule)
                    .map(Path::new)
                    .is_some_and(Path::is_file);
                if !has_checkpoint {
                    return Err(
                    "the coordinator committed this takeover, but the local checkpoint is missing"
                        .into(),
                );
                }
                record_confirmed_landing(runner, &task.id, transfer_id).await?;
                return Ok(HttpsTakeover {
                    task_id: task.id,
                    transfer_id: transfer_id.to_owned(),
                    created: false,
                });
            }
        };
    refusal_founder(&receipt.handover.events, local_owner)?;
    if let Some(transfer) = transfer {
        transfer.waiting("fetching the checkpoint…");
    }
    let http = download_client()?;
    let capsules = config.capsules_dir();
    let existing =
        exact_local_task(runner, &source, local_owner, remote_task_id, transfer_id).await?;
    let local_task_id = if let Some(task) = existing {
        let recorded_path = task
            .facts
            .capsule_path
            .clone()
            .filter(|_| task.facts.has_capsule)
            .map(PathBuf::from)
            .filter(|path| path.parent() == Some(capsules.as_path()));
        let has_file = recorded_path.as_ref().is_some_and(|path| path.is_file());
        if !has_file {
            let destination =
                recorded_path.unwrap_or_else(|| capsules.join(capsule_name(&task.id)));
            download_checkpoint(&http, &receipt.checkpoint, &destination).await?;
            record_capsule_saved(runner, &task.id, &destination).await?;
        }
        task.id
    } else {
        let temporary = capsules.join(format!(".tmp-takeover-{transfer_id}.capsule"));
        if let Err(error) = download_checkpoint(&http, &receipt.checkpoint, &temporary).await {
            let _ = fs::remove_file(&temporary);
            return Err(error.into());
        }
        let history = receipt
            .handover
            .events
            .iter()
            .map(|recorded| (recorded.recorded_at_ms, recorded.event.clone()))
            .collect::<Vec<_>>();
        let draft = &receipt.handover.draft;
        let task = match runner
            .land(TaskArrival {
                intent: draft.intent.clone(),
                project: draft.project.clone(),
                agent: draft.agent,
                conversation: draft.agent_conversation_id.clone(),
                history,
                files: None,
                transfer_id: transfer_id.to_owned(),
                peer: source,
                execution_mode: receipt.execution_mode,
                remote_task_id: Some(remote_task_id.to_owned()),
                owner: Some(local_owner.to_owned()),
            })
            .await
        {
            Ok(task) => task,
            Err(error) => {
                let _ = fs::remove_file(&temporary);
                return Err(error.to_string().into());
            }
        };
        if let Some(transfer) = transfer {
            transfer.waiting("placing the checkpoint…");
        }
        let destination = capsules.join(capsule_name(&task.id));
        if let Err(error) = fs::rename(&temporary, &destination) {
            let _ = fs::remove_file(&temporary);
            return Err(format!("could not place the task's checkpoint: {error}").into());
        }
        record_capsule_saved(runner, &task.id, &destination).await?;
        task.id
    };
    if let Some(transfer) = transfer {
        transfer.waiting("confirming the handover…");
    }
    let commit =
        retry_operator(|| async { client.confirm_takeover(remote_task_id, transfer_id).await })
            .await
            .map_err(|error| HttpsTakeoverError::Other(error.to_string()))?;
    record_confirmed_landing(runner, &local_task_id, transfer_id).await?;
    Ok(HttpsTakeover {
        task_id: local_task_id,
        transfer_id: commit.transfer_id,
        created: receipt.created,
    })
}

/// Complete a take-over initiated by an HTTPS operator: persist the private
/// transfer identity before any network call, stage a fenced handoff, fetch the
/// portable checkpoint directly from its store through the signed capability,
/// land it locally paused as a transfer, and only after confirmation mark it
/// ready for the operator. Retrying the same task recovers the same transfer id.
pub async fn bring_https_home<E>(
    config: &Config,
    client: &OperatorClient,
    remote_task_id: &str,
    requested_transfer_id: Option<&str>,
    local_owner: &str,
    runner: &TaskRunner<E>,
    transfer: Option<&Transfer>,
) -> Result<HttpsTakeover, String>
where
    E: IsolationEngine + Clone + 'static,
{
    if local_owner != client.operator_id() {
        return Err("this machine's operator identity does not match the request".into());
    }
    let source = client.coordinator_id();
    let bindings = local_transfers(runner).await?;
    let for_task = bindings
        .iter()
        .filter(|binding| same_remote_binding(binding, &source, local_owner, remote_task_id))
        .collect::<Vec<_>>();
    let existing_transfer_id = match for_task.as_slice() {
        [] => None,
        [first, rest @ ..] => {
            for other in rest {
                if other.transfer_id != first.transfer_id {
                    return Err(
                        "this remote task is already bound locally to different transfer ids"
                            .into(),
                    );
                }
            }
            Some(first.transfer_id.clone())
        }
    };
    if let (Some(requested), Some(existing)) =
        (requested_transfer_id, existing_transfer_id.as_deref())
        && requested != existing
    {
        return Err(format!(
            "this remote task is already bound locally to transfer id {existing}; retry with that id"
        ));
    }
    let preferred = requested_transfer_id.or(existing_transfer_id.as_deref());
    if let Some(preferred) = preferred
        && let Some(other) = bindings.iter().find(|binding| {
            binding.transfer_id == preferred
                && !same_remote_binding(binding, &source, local_owner, remote_task_id)
        })
    {
        return Err(format!(
            "transfer id {preferred} is already bound locally to task {}; use a new transfer id",
            other.task.id
        ));
    }
    let mut requested = requested_transfer_id;
    let mut rebinds = 0;
    loop {
        let pending =
            pending_takeover::bind(config, &source, local_owner, remote_task_id, requested)?;
        let transfer_id = pending.transfer_id().to_owned();
        if let Some(other) = bindings.iter().find(|binding| {
            binding.transfer_id == transfer_id
                && !same_remote_binding(binding, &source, local_owner, remote_task_id)
        }) {
            if pending.created() {
                let _ = pending.clear();
            }
            return Err(format!(
                "transfer id {transfer_id} is already bound locally to task {}; use a new transfer id",
                other.task.id
            ));
        }
        let outcome = bring_https_home_staged(
            config,
            client,
            remote_task_id,
            &transfer_id,
            local_owner,
            runner,
            transfer,
        )
        .await;
        match outcome {
            Ok(outcome) => {
                pending.clear()?;
                return Ok(outcome);
            }
            Err(HttpsTakeoverError::Collision(error)) => {
                let no_local =
                    exact_local_task(runner, &source, local_owner, remote_task_id, &transfer_id)
                        .await?
                        .is_none();
                if no_local && rebinds == 0 {
                    pending.clear()?;
                    if requested.is_some() {
                        return Err(format!(
                            "{error}; cleared the collided pending transfer, retry with a fresh transfer id"
                        ));
                    }
                    requested = None;
                    rebinds += 1;
                    continue;
                }
                return Err(format!(
                    "{error}; pending takeover {transfer_id} is saved, retry this takeover to resume it"
                ));
            }
            Err(HttpsTakeoverError::Other(error)) => {
                return Err(format!(
                    "{error}; pending takeover {transfer_id} is saved, retry this takeover to resume it"
                ));
            }
        }
    }
}
