use std::{
    collections::HashMap,
    env,
    error::Error,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use crate::brand;
use crate::version::VERSION;

use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio::task::spawn_blocking;

use crate::remote::send::IncomingTransfers;

use tokio::{
    signal::unix::{SignalKind, signal},
    sync::{Notify, watch},
    time::{self, timeout},
};

use crate::{
    agent::AgentKind,
    cli::{ServeArgs, ServeCommand, StoreCommand, TaskCommand, Tracker},
    config::{Config, DEFAULT_PORT},
    instance,
    isolation::{
        self, CacheBudgets, IsolationEngine, IsolationStatus, MicrosandboxIsolation, Unwatched,
        reclaim,
    },
    logging,
    project::Project,
    remote::protocol::TaskSummary,
    remote::{
        InstallationKey, LinkClient, LinkServer, TrackerConnection,
        announce::{Phase, TrackerReadiness},
        caches::CacheStore,
        protocol::builder,
        server::{AgentChannelAccess, ServerParts, WorkerHost},
    },
    task::checkpoint::{Checkpoints, GcsConfig, GcsStore, S3Config, S3Store},
    task::{TaskExecutionUpdate, TaskRecorder, TaskRunner, TaskState},
    tracker::providers::linear::host as linear_host,
    tracker::{DelegatedWork, TrackerIntegration, TrackerKind},
};
use uuid::Uuid;

use super::once;
use super::ownership::{ResidentOwnership, recovery_is_complete};
use super::pushed_trackers::PushedTrackers;
use super::settings::{CheckpointKind, ServeSettings, external_store_error};
use super::state;
use super::{OwnTasks, Subscribers, Transfers, publish_change, publish_queue, summary_of};
use super::{serve_isolation::ServeIsolation, workers_isolation::WorkersIsolation};
use super::{worker, worker_https, workers, workers::WorkerFleet};
use crate::remote::host::{admin, install};

const PARKING_BUDGET: Duration = Duration::from_secs(45);

const CACHE_SWEEP_INTERVAL: Duration = Duration::from_secs(10 * 60);

pub(super) fn base_config(args: &ServeArgs) -> io::Result<Config> {
    let base = Config::load()?;
    Ok(match &args.data_dir {
        Some(dir) => base.with_data_dir(dir.clone()),
        None => base,
    })
}

pub(super) fn settings_path(args: &ServeArgs, config: &Config) -> PathBuf {
    args.config
        .clone()
        .unwrap_or_else(|| config.serve_settings_path())
}

pub async fn run(args: ServeArgs) -> Result<(), Box<dyn Error>> {
    if matches!(&args.command, Some(ServeCommand::Once(once_args)) if once_args.json) {
        return super::once_machine::run(&args).await;
    }
    let base = base_config(&args)?;
    let config = base.serve();
    let settings_path = settings_path(&args, &config);
    // Everything below happens instead of serving, and before the log is pointed
    // at stdout: what it prints is the answer, not a report about it.
    if let Some(command) = &args.command {
        match command {
            ServeCommand::Clients => {
                let settings = ServeSettings::load_or_create(&settings_path)?;
                if let Some(store) = settings.external_store() {
                    return Err(external_store_error(store).into());
                }
                admin::list(&config)
                    .await
                    .map_err(|error| error.to_string())?;
                return Ok(());
            }
            ServeCommand::Evict { key } => {
                let settings = ServeSettings::load_or_create(&settings_path)?;
                if let Some(store) = settings.external_store() {
                    return Err(external_store_error(store).into());
                }
                admin::evict(&config, key)
                    .await
                    .map_err(|error| error.to_string())?;
                return Ok(());
            }
            ServeCommand::WorkerToken { name, https } => {
                let token = if *https {
                    worker_https::mint_grant(config.data_dir(), name)
                } else {
                    workers::token_for_host(config.data_dir(), name)
                }
                .map_err(|error| error.to_string())?;
                println!("{token}");
                return Ok(());
            }
            // A service definition carries this machine's own paths, so it is
            // written by the process that has them rather than from a template
            // somebody downloaded.
            ServeCommand::Install => {
                return install::install(&args, &base).await;
            }
            ServeCommand::Uninstall => {
                return install::uninstall(&args, &base).await;
            }
            ServeCommand::Connect(connect) => {
                let settings = ServeSettings::load_or_create(&settings_path)?;
                let credentials_path = linear_host::credentials_path(&config);
                return match connect.tracker {
                    Tracker::Linear => {
                        linear_host::connect_remote(&settings, &settings_path, &credentials_path)
                            .await
                    }
                };
            }
            ServeCommand::Worker(worker_args) => {
                return worker::run(worker_args, base).await;
            }
            // One-shot work is not serving: it parses the same settings the resident
            // reads, checks the boundary of this first slice, drives a single task to
            // its rest, and exits. A signed request is not a task: it is admitted and
            // acknowledged, and a later invocation claims what it committed.
            ServeCommand::Once(once_args) => {
                let settings = ServeSettings::load_or_create(&settings_path)?;
                return once::run(&config, &settings, args.listen.as_deref(), once_args).await;
            }
            // The state-only external caller: an operator's reply, recorded without the
            // interface, keyed by the caller's durable id and named by the operator's
            // own identity.
            ServeCommand::Reply(args) => {
                let settings = ServeSettings::load_or_create(&settings_path)?;
                return state::reply(
                    &config,
                    &settings,
                    &args.task,
                    &args.thread,
                    &args.body,
                    &args.reply_id,
                    &args.operator,
                )
                .await;
            }
            // The read-only external caller: one task or the whole store, printed
            // without the interface and without writing anything.
            ServeCommand::State(args) => {
                let settings = ServeSettings::load_or_create(&settings_path)?;
                return state::read(&config, &settings, args.task.as_deref(), args.due).await;
            }
            // The schema an external store needs, created idempotently from the
            // bundled SQL rather than an operator's own copy of it.
            ServeCommand::Store(args) => {
                let settings = ServeSettings::load_or_create(&settings_path)?;
                return match &args.command {
                    StoreCommand::Init => state::prepare_store(&settings).await,
                    StoreCommand::Reconcile { owner, yes } => {
                        state::reconcile(&config, &settings, *yes, owner.as_str()).await
                    }
                };
            }
            // The intake caller: a runnable task created through the same rules the
            // resident uses, keyed by a delivery id so a retried intake lands once.
            ServeCommand::Task(args) => {
                let settings = ServeSettings::load_or_create(&settings_path)?;
                return match &args.command {
                    TaskCommand::Create(create) => {
                        state::create_task(&config, &settings, create).await
                    }
                    TaskCommand::FailStoppedWorker {
                        task,
                        turn,
                        worker,
                        yes,
                    } => {
                        state::fail_stopped_worker(&config, &settings, task, turn, worker, *yes)
                            .await
                    }
                };
            }
        }
    }

    // The resident works the local append log, and nothing has ported it to an opt-in
    // external store yet. Refuse before the lock or the database is opened, so a
    // `[store]` that selects one is an explicit error rather than a silent fallback to
    // a different store.
    let settings = ServeSettings::load_or_create(&settings_path)?;
    if let Some(store) = settings.external_store() {
        return Err(external_store_error(store).into());
    }
    serve_owned(&config, &settings_path, &settings, args.listen.as_deref()).await
}

pub(super) async fn serve_owned(
    config: &Config,
    settings_path: &Path,
    settings: &ServeSettings,
    listen_override: Option<&str>,
) -> Result<(), Box<dyn Error>> {
    // One owner of this data directory. Recovery reads a start claim left behind as
    // proof that the process that made it is gone, so a second live remote may not run
    // it against the same database: take the same lock the standalone client takes,
    // before the database is opened or anything is recovered. One database with more
    // than one live owner needs a distributed decision this does not make.
    let _instance = instance::Instance::claim(&config.database_path())?;
    let store = TaskState::open(config, settings.store.as_ref()).await?;
    serve_open_store(config, settings_path, settings, listen_override, store).await
}

pub(super) async fn serve_open_store(
    config: &Config,
    settings_path: &Path,
    settings: &ServeSettings,
    listen_override: Option<&str>,
    store: TaskState,
) -> Result<(), Box<dyn Error>> {
    // How much persistent cache this machine may hold, before any sandbox is made.
    // A worker sets it from the environment; a remote from serve.toml.
    CacheBudgets::install(settings.cache_budgets());
    let listen = settings.listen_address(listen_override)?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;

    // The store-wide owner `serve once` also takes, taken before the fleet, the link or
    // recovery. A competing resident, one-shot or distinct data root reaching the same
    // store is refused here.
    let ownership = ResidentOwnership::take(&store, &invocation_id(config)?).await?;
    let gate_store = matches!(&store, TaskState::Postgres(_)).then(|| store.clone());

    // An empty host is a script plus a token, and the fleet is what keeps the hosts
    // the operator asked for alive and replaced. Which sandboxes land on them is
    // the isolation provider's business, not the fleet's.
    let fleet = match settings.workers.clone() {
        Some(workers) => Some(Arc::new(
            WorkerFleet::open(workers, config.data_dir()).map_err(io::Error::other)?,
        )),
        None => None,
    };
    let credentials_path = linear_host::credentials_path(config);
    logging::init_service();
    tracing::info!("{}  altitude {VERSION} · remote", brand::MOUNTAIN);
    if fleet.is_none() {
        tracing::debug!("Checking sandbox host requirements");
        MicrosandboxIsolation::check_host()?;
        tracing::debug!("Sandbox host requirements passed");
    }
    // Where it read its settings from, because a secret that was rotated into a
    // file this process is not reading looks exactly like a secret that is wrong.
    tracing::info!(
        settings = %settings_path.display(),
        data = %config.data_dir().display(),
        "Remote configuration"
    );

    let mut tracker_integration: Option<Arc<dyn TrackerIntegration>> = None;
    let mut tracker_error = None;
    if let Some(tracker_settings) = settings.tracker.clone() {
        match linear_host::connect(config, &tracker_settings, &credentials_path).await {
            Ok(runtime) => tracker_integration = Some(runtime),
            // Reported once, below, with what to run about it.
            Err(error) => tracker_error = Some(error),
        }
    }
    // A machine that will never run a tracker must not tell every client that one
    // is missing, so only a configured tracker is announced. An app that was never
    // installed is worth telling apart from one that will not sign in: they send
    // its owner to different steps.
    let readiness = settings
        .tracker
        .as_ref()
        .map(|_| match &tracker_integration {
            Some(_) => TrackerReadiness::Ready,
            None => linear_host::readiness(&credentials_path),
        });
    let kind = TrackerKind::sole();
    let trackers = readiness
        .map(|state| {
            vec![TrackerConnection {
                provider: kind,
                state,
            }]
        })
        .unwrap_or_default();
    match (readiness, &tracker_integration) {
        (Some(_), Some(runtime)) => tracing::info!(
            "{}: workspace {} · webhooks on {}",
            kind.label(),
            runtime.workspace_label(),
            runtime.webhook_address(),
        ),
        (Some(state), None) => tracing::warn!(
            error = tracker_error.as_deref().unwrap_or("no reason given"),
            "{}: {} · run `altitude serve connect {}` on this machine",
            kind.label(),
            state.said(),
            kind.slug()
        ),
        (None, _) => tracing::info!(
            "Task tracker: none configured · run `altitude serve connect {}` to pilot work \
             from {}",
            kind.slug(),
            kind.label()
        ),
    }

    let identity = InstallationKey::load_or_create(config.data_dir().join("identity.key"))
        .map_err(io::Error::other)?;
    let label = config.identity().map_err(io::Error::other)?.label;
    let serve_isolation = match &fleet {
        Some(fleet) => {
            // A remote that has hosts speaks to them on a link of its own; it
            // needs no sandbox runtime here. That link has a key of its own too: the
            // serving endpoint holds this machine's identity, and a second endpoint
            // under the same key is, to a host, one peer at two addresses. A host can
            // then send a connection meant for the server to this endpoint, which
            // serves nothing, and it hangs. Hosts know this machine by its fleet
            // token, not its key.
            let client =
                LinkClient::from_endpoint(builder().bind().await.map_err(io::Error::other)?);
            ServeIsolation::Workers(WorkersIsolation::new(Arc::clone(fleet), client, config))
        }
        None => ServeIsolation::Microsandbox(MicrosandboxIsolation::new(config)),
    };
    let isolation = serve_isolation.clone();
    let cache_sweeper = serve_isolation;
    let prepared = isolation::prepare(isolation.clone());
    // This machine's own answer to "can you be given work", which is not the same
    // question as "is the runtime up": it is ready once its runtime can make
    // sandboxes. Environments are built per operator, after a push or before a
    // run, rather than from a shared configuration at startup.
    let (phase, phases) = watch::channel(Phase::Runtime);
    let recorder = TaskRecorder::new(
        store,
        isolation,
        config.clone(),
        // The same engine selection the one-shot host makes, so a debug build's
        // scripted harness drives a resident turn too.
        crate::agent_engines(),
        config.identity().map_err(io::Error::other)?,
    )
    .with_checkpoints(checkpoint_stores(config, settings).map_err(io::Error::other)?);
    // A remote with no tracker app of its own still reports task status, through
    // the credential the task's own peer synced here. When the app is configured,
    // agent sessions own reporting and this would be a second voice.
    let reports_through_pushed_credentials = tracker_integration.is_none();
    let mut recorder = recorder.with_issue_reader(
        tracker_integration
            .as_ref()
            .and_then(|integration| integration.issue_reader()),
    );
    if reports_through_pushed_credentials {
        recorder = recorder.with_trackers(Arc::new(PushedTrackers::new(config.clone())));
    }
    let (runner, mut updates) = TaskRunner::new(recorder);
    let runner = Arc::new(runner);
    let watchers = Arc::new(Subscribers::default());
    {
        // A machine that finishes preparing says so, rather than leaving the
        // clients that asked before it was ready believing it never got there.
        // What it was doing until then is in its announcement, which a client that
        // is waiting on it reads again; the coarse word is the one that has to
        // reach every watcher, because it is the one that lets them work.
        let watchers = Arc::clone(&watchers);
        let mut phase = phases.clone();
        tokio::spawn(async move {
            while phase.changed().await.is_ok() {
                if phase.borrow_and_update().is_ready() {
                    watchers.ready();
                }
            }
        });
    }
    let tracker_sync = Arc::new(Notify::new());
    {
        let watchers = Arc::clone(&watchers);
        let tasks = Arc::clone(&runner);
        // A task's history moving is what the tracker has to look at, so it is told
        // here rather than left to ask on a clock of its own.
        let tracker = tracker_integration.clone();
        // The path that reports through the operator's own credential has no tracker to
        // wake, so it gets told the same way.
        let sync_signal = Arc::clone(&tracker_sync);
        tokio::spawn(async move {
            while let Some(update) = updates.recv().await {
                if let Some(tracker) = &tracker {
                    tracker.deliver_soon();
                }
                sync_signal.notify_one();
                match update {
                    // A remote host has no operator in front of it, so a shell opened
                    // in one of its sandboxes is not its to show.
                    TaskExecutionUpdate::ShellOutput { .. }
                    | TaskExecutionUpdate::ShellEnded { .. } => continue,
                    // Bytes for a terminal are not a card: what a watcher reads is
                    // the task, and only the events that carry one change it.
                    TaskExecutionUpdate::Output { .. } => {}
                    TaskExecutionUpdate::Activity { task_id, activity } => {
                        if let Ok(all) = tasks.list().await
                            && let Some(task) = all.iter().find(|task| task.id == task_id)
                            && let Some(operator) = task.operator_id()
                        {
                            let mut summary = TaskSummary::of(task);
                            summary.activity = Some(activity.text);
                            watchers.changed(operator, summary);
                        }
                    }
                    // A handback is the client's business: a remote watching this
                    // task sees the card change when the task moves, not before.
                    TaskExecutionUpdate::HandingBack { .. }
                    | TaskExecutionUpdate::HandedBack(..) => {}
                    // Nothing was recorded, so no card changed.
                    TaskExecutionUpdate::ThreadActionFailed(_) => {}
                    TaskExecutionUpdate::Created(Ok(task))
                    | TaskExecutionUpdate::Started(Ok(task))
                    | TaskExecutionUpdate::Finished(_, Ok(task))
                    | TaskExecutionUpdate::OperatorReady(task) => {
                        publish_change(&watchers, &tasks, &task).await
                    }
                    TaskExecutionUpdate::Removed(id, _) => {
                        watchers.removed(id);
                        publish_queue(&watchers, &tasks).await;
                    }
                    // A failure that came before a task existed carries no task
                    // with it, so what changed is read from the store rather than
                    // guessed at. Errors are rare; a card left saying the wrong
                    // thing is not.
                    TaskExecutionUpdate::Created(Err(_))
                    | TaskExecutionUpdate::Started(Err(_))
                    | TaskExecutionUpdate::Finished(_, Err(_)) => {
                        if let Ok(all) = tasks.list().await {
                            let places = tasks.places(&all);
                            for task in &all {
                                if let Some(operator) = task.operator_id() {
                                    watchers
                                        .publish(operator, summary_of(task, places.get(&task.id)));
                                }
                            }
                        }
                    }
                }
            }
        });
    }
    if reports_through_pushed_credentials {
        let syncing = Arc::clone(&runner);
        tokio::spawn(async move {
            // What a task's history added is what has to be reported, so the queue is
            // drained when it moves rather than every ten seconds whether it did.
            loop {
                tracker_sync.notified().await;
                if let Err(error) = syncing.recorder().sync_tracker().await {
                    tracing::warn!(%error, "tracker updates remain queued");
                }
            }
        });
    }
    let incoming = IncomingTransfers::new(config.clone(), runner.clone());
    let host = Arc::new(OwnTasks {
        config: Arc::new(config.clone()),
        runner,
        incoming,
        preparation_lock: Arc::new(AsyncMutex::new(())),
        transfers: Arc::new(Transfers::new()),
        collecting: Arc::new(Mutex::new(HashMap::new())),
        watchers,
        read_slots: Arc::new(Semaphore::new(4)),
        readiness: phase.clone(),
        runtime: prepared,
        tracker: tracker_integration.clone(),
        delegation_paused: settings.pause_delegated_work,
    });
    let mut tracker_to_wake = None;
    if let Some(integration) = tracker_integration {
        tracker_to_wake = Some(Arc::clone(&integration));
        let delegated_work: Arc<dyn DelegatedWork> = host.clone();
        integration.run(delegated_work);
    }
    let server = LinkServer::serve(ServerParts {
        identity,
        listen,
        label,
        data_dir: config.data_dir().to_owned(),
        phase: phases,
        trackers,
        tasks: host.clone(),
        workers: fleet
            .as_ref()
            .map(|fleet| Arc::clone(fleet) as Arc<dyn WorkerHost>),
        agent_channels: fleet.as_ref().map(|_| AgentChannelAccess {
            directory: config.agent_channel_dir(),
        }),
        caches: match &fleet {
            // A cache store is only worth keeping where hosts exist to share it with.
            Some(_) => Some(Arc::new(
                CacheStore::open(config).map_err(io::Error::other)?,
            )),
            None => None,
        },
    })
    .await
    .map_err(io::Error::other)?;
    let ticket = server.ticket().map_err(io::Error::other)?;
    if let Some(fleet) = &fleet {
        fleet.start(ticket.to_string());
        tracing::info!(
            maximum = settings
                .workers
                .as_ref()
                .map(|workers| workers.max)
                .unwrap_or(0),
            "Isolation workers configured · a host is spawned as each sandbox starts",
        );
    }
    let connect_address = if listen.ip().is_unspecified() {
        whoami::hostname()
            .ok()
            .filter(|host| !host.is_empty())
            .map(|host| {
                if listen.port() == DEFAULT_PORT {
                    host
                } else {
                    format!("{host}:{}", listen.port())
                }
            })
    } else {
        Some(listen.to_string())
    };

    // A remote that runs for weeks grows caches across turns. The engine sweeps once
    // when it starts; this keeps the absolute budget true while it runs, off the
    // runtime's thread because a sweep walks a tree.
    {
        let sweeper = cache_sweeper;
        let sweep_config = config.clone();
        tokio::spawn(async move {
            let mut ticker = time::interval(CACHE_SWEEP_INTERVAL);
            ticker.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                let active = sweeper.mounted_cache_projects();
                let config = sweep_config.clone();
                let Ok(report) = spawn_blocking(move || reclaim(&config, active.as_ref())).await
                else {
                    continue;
                };
                if report.dropped_anything() {
                    tracing::info!(
                        dropped = report.dropped.len(),
                        freed_bytes = report.freed_bytes,
                        "reclaimed project caches over the absolute budget"
                    );
                }
            }
        });
    }

    tracing::info!(address = %listen, "Listening · TCP discovery and UDP task connections · preparing sandboxes");
    tracing::debug!(identity = %server.id(), %ticket, "Remote connection details");

    // Readiness is behind the server, so the answer to "what can you do" is
    // available while the answer is still "not yet".
    let mut runtime = host.runtime.clone();
    let readiness = host.readiness.clone();
    let resumed = host.runner.clone();
    let keeper_runner = Arc::clone(&host.runner);
    let keeper_config = config.clone();
    let preparation = async {
        loop {
            let status = runtime.borrow_and_update().clone();
            let said = match status {
                IsolationStatus::Starting => Phase::Runtime,
                IsolationStatus::InstallingRuntime => {
                    tracing::info!("Installing sandbox runtime · first startup may take a moment");
                    Phase::Runtime
                }
                IsolationStatus::PreparingBaseImage(pull) => {
                    tracing::info!("Preparing base sandbox image");
                    Phase::BaseImage {
                        downloaded_bytes: pull.downloaded_bytes,
                        total_bytes: pull.total_bytes,
                    }
                }
                IsolationStatus::PreparingBasePackages(install) => {
                    tracing::info!(
                        installed = install.installed,
                        current = install.current.as_deref().unwrap_or(""),
                        "Installing base tools"
                    );
                    Phase::BasePackages
                }
                IsolationStatus::Failed(error) => return Err(io::Error::other(error)),
                IsolationStatus::Ready => break,
            };
            phase.send_replace(said);
            runtime.changed().await.map_err(io::Error::other)?;
        }
        tracing::info!("Sandbox ready · recovering saved tasks");
        let recovered = resumed.recover().await;
        for result in &recovered {
            if let Err(error) = result {
                tracing::warn!(%error, "a task needs attention after restart");
            }
        }
        // Recovery is what makes the saved work safe to work beside. On a shared store
        // that did not settle — a failed recovery, or a store still holding a claim,
        // launch, workspace or source release — admission stays closed rather than
        // running new work against a state this process cannot vouch for.
        let interrupted = match &gate_store {
            Some(store) => !recovery_is_complete(store, &recovered)
                .await
                .map_err(io::Error::other)?,
            None => false,
        };
        if interrupted {
            return Err(io::Error::other(
                "task recovery is incomplete; admission stays closed and store ownership is retained",
            ));
        }
        resumed.enable_admission();
        // Recovery is the one place a task's history moves without a run to say so,
        // and the tracker wakes on a run's updates: without this, what a restart
        // concluded sits in the history until something else happens to arrive, and
        // a task waiting on the operator says so only after they have written again.
        if let Some(tracker) = tracker_to_wake {
            tracker.deliver_soon();
        }
        readiness.send_replace(Phase::Ready);
        // The remote keeps each operator's sign-ins alive while that operator's client is
        // away. It is started once the runtime can make a sandbox, so a renewal is not
        // what builds the base image.
        {
            let recorder = keeper_runner.recorder().clone();
            let config = keeper_config.clone();
            tokio::spawn(async move {
                super::keepers::watch(recorder, config).await;
            });
        }
        tracing::info!("Remote ready · open altitude → Settings → Remotes");
        if !listen.ip().is_loopback() {
            tracing::info!("Clients on the same network can discover this remote automatically");
        }
        if let Some(address) = &connect_address {
            tracing::info!(address = %address, "To add it manually, enter this address");
        } else {
            tracing::info!("To add it manually, enter this machine’s hostname");
        }
        Ok::<(), io::Error>(())
    };
    tokio::pin!(preparation);

    // A transfer nobody is reading is a task nobody is running, and the only thing
    // that can tell is the machine holding it. It knows the moment a transfer in
    // flight would be stale, so that is what this waits for: no transfer, no wait.
    let mut transfers = host.watch_transfers();
    let mut is_ready = false;
    let result = loop {
        let stale_at = *transfers.borrow_and_update();
        tokio::select! {
            _ = time::sleep_until(stale_at.unwrap_or_else(Instant::now).into()), if stale_at.is_some() => {
                host.release_stalled_transfers().await;
            }
            _ = transfers.changed() => {}
            result = &mut preparation, if !is_ready => match result {
                Ok(()) => is_ready = true,
                Err(error) => {
                    tracing::error!(%error, logs = %config.isolation_data_dir().join("sandboxes/altitude-base-image-setup/logs").display(), "Remote startup failed · no tasks will be accepted");
                    break Err(error);
                }
            },
            _ = terminate.recv() => break Ok(()),
            _ = interrupt.recv() => break Ok(()),
        }
    };

    // Recovery may still be waiting for a worker this process cannot see. A stop here
    // must not reinterpret that workspace as one it can park or remove: close the link
    // and keep the record and the ownership for a process that can settle it.
    if gate_store.is_some() && !is_ready {
        let _ = server.shutdown().await;
        result?;
        return Err("the remote stopped during recovery; store ownership retained".into());
    }

    tracing::info!("Stopping remote · suspending active tasks");
    // Whoever is watching a delegated task sees the session stop, so it is told why
    // before the process goes: a session that just ends reads as a hang. It goes
    // first and it is bounded, because the tasks are what the minute is for.
    if let Some(tracker) = host.tracker.as_ref() {
        tracker
            .announce_shutdown(host.as_ref() as &dyn DelegatedWork)
            .await;
    }
    // Suspension comes before the links close: every task's disk is flushed to
    // this host first, so a link that refuses to shut down cleanly is a smaller
    // loss than work that never reached a capsule. The budget is what keeps the
    // wind-down ours: a host that is going away gives a guest a minute, and being
    // cut off inside a suspend is worse than a task that starts again afterwards.
    let suspended = timeout(PARKING_BUDGET, host.runner.suspend_all()).await;
    if suspended.is_err() {
        tracing::warn!(
            budget_s = PARKING_BUDGET.as_secs(),
            "stopping took longer than the wind-down has; tasks that were not parked are picked up after the restart"
        );
    }
    let stopped = server.shutdown().await.map_err(io::Error::other);
    // A shared store's owner goes back only when the drain left nothing owed: fleet
    // teardown can remove the only copy of a workspace, so what could not be parked or
    // settled keeps the owner and leaves the fleet alone.
    if let Some(store) = &gate_store {
        if let Err(error) = &stopped {
            return Err(format!("link shutdown failed; store ownership retained: {error}").into());
        }
        ownership
            .verify_drained(store, matches!(&suspended, Ok(Ok(()))))
            .await
            .map_err(|error| {
                io::Error::other(format!(
                    "cannot confirm clean shutdown; store ownership retained: {error}"
                ))
            })?;
    }
    if let Some(fleet) = &fleet {
        fleet.shutdown().await;
    }
    result?;
    if let Ok(suspended) = suspended {
        suspended?;
    }
    stopped?;
    ownership.release().await.map_err(|error| {
        io::Error::other(format!("could not confirm store owner release: {error}"))
    })?;
    tracing::info!("Remote stopped");
    Ok(())
}

pub(super) fn invocation_id(config: &Config) -> Result<String, Box<dyn Error>> {
    Ok(format!("{}-{}", config.identity()?.id, Uuid::new_v4()))
}

pub(super) async fn wait_until_ready(
    runtime: &mut watch::Receiver<IsolationStatus>,
) -> Result<(), String> {
    loop {
        match &*runtime.borrow_and_update() {
            IsolationStatus::Ready => return Ok(()),
            IsolationStatus::Failed(error) => return Err(error.clone()),
            _ => {}
        }
        runtime.changed().await.map_err(|error| error.to_string())?;
    }
}

pub(super) async fn prepare_projects(
    tasks: &TaskRunner<ServeIsolation>,
    owner: &str,
    projects: &[Project],
    agent: AgentKind,
    phase: &watch::Sender<Phase>,
) -> Result<(), String> {
    for project in projects {
        phase.send_replace(Phase::Project {
            name: project.name.clone(),
        });
        tasks
            .prepare_project_as_operator(owner, project, agent, &Unwatched)
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

pub(super) fn checkpoint_stores(
    config: &Config,
    settings: &ServeSettings,
) -> Result<Checkpoints, String> {
    let mut stores = Checkpoints::local(config.capsules_dir());
    let Some(checkpoints) = &settings.checkpoints else {
        return Ok(stores);
    };
    match checkpoints.kind {
        CheckpointKind::S3 => {
            let endpoint = checkpoints
                .endpoint
                .clone()
                .ok_or_else(|| "the S3-compatible checkpoint store names no endpoint".to_owned())?;
            let region = checkpoints
                .region
                .clone()
                .ok_or_else(|| "the S3-compatible checkpoint store names no region".to_owned())?;
            let access_key_id = env::var(&checkpoints.access_key_id_env).map_err(|_| {
                format!(
                    "the checkpoint access key {} is not set in this machine's environment",
                    checkpoints.access_key_id_env
                )
            })?;
            let secret_access_key = env::var(&checkpoints.secret_access_key_env).map_err(|_| {
                format!(
                    "the checkpoint secret key {} is not set in this machine's environment",
                    checkpoints.secret_access_key_env
                )
            })?;
            let session_token = if checkpoints.access_key_id_env == "AWS_ACCESS_KEY_ID"
                && checkpoints.secret_access_key_env == "AWS_SECRET_ACCESS_KEY"
            {
                match env::var("AWS_SESSION_TOKEN") {
                    Ok(token) => Some(token),
                    Err(env::VarError::NotPresent) => None,
                    Err(env::VarError::NotUnicode(_)) => {
                        return Err("AWS_SESSION_TOKEN must be valid UTF-8".into());
                    }
                }
            } else {
                None
            };
            let store = S3Store::new(
                S3Config {
                    endpoint,
                    bucket: checkpoints.bucket.clone(),
                    region,
                    access_key_id,
                    secret_access_key,
                    session_token,
                    path_style: checkpoints.path_style,
                    prefix: checkpoints.prefix.clone(),
                    reference_label: checkpoints.reference_label.clone(),
                },
                config.capsules_dir(),
            )
            .map_err(|error| error.to_string())?;
            tracing::info!(
                store = %store.identity(),
                bucket = %checkpoints.bucket,
                "parking portable checkpoints in an S3-compatible object store"
            );
            stores = stores
                .with_blob(Arc::new(store))
                .with_out_of_band(checkpoints.out_of_band);
        }
        CheckpointKind::Gcs => {
            // GCS out-of-band transfer is deliberately not in this slice; the
            // bounded inline path is the existing large-checkpoint gap, and a
            // silently inert capability setting would mislead.
            if checkpoints.out_of_band {
                return Err(
                    "GCS out-of-band checkpoint transfer is not supported yet; leave \
                     [checkpoints] out_of_band off and keep the inline path"
                        .into(),
                );
            }
            let endpoint = checkpoints
                .endpoint
                .clone()
                .unwrap_or_else(|| "https://storage.googleapis.com".to_owned());
            let store = GcsStore::new(
                GcsConfig {
                    endpoint,
                    bucket: checkpoints.bucket.clone(),
                    prefix: checkpoints.prefix.clone(),
                    reference_label: checkpoints.reference_label.clone(),
                },
                config.capsules_dir(),
            )
            .map_err(|error| error.to_string())?;
            tracing::info!(
                store = %store.identity(),
                bucket = %checkpoints.bucket,
                "parking portable checkpoints in a Google Cloud Storage bucket"
            );
            stores = stores.with_blob(Arc::new(store));
        }
    }
    Ok(stores)
}
