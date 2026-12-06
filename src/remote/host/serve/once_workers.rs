use std::{error::Error, io, net::SocketAddr, sync::Arc};

use iroh::EndpointId;
use tokio::sync::watch;

use crate::{
    config::Config,
    remote::{
        Handover, InstallationKey, LinkClient, LinkServer, TaskRequest, TaskSummary, TransferPart,
        announce::Phase,
        protocol::{ThreadCommand, builder},
        server::{AgentChannelAccess, BoxFuture, ServerParts, TaskFeed, TaskHost, WorkerHost},
        transfer::TransferUpdate,
    },
    task::Thread,
};

use super::{
    serve_isolation::ServeIsolation, settings::ServeSettings, workers::WorkerFleet,
    workers_isolation::WorkersIsolation,
};

// The isolation a one-shot grows through the operator's scripts, and the link
// server a host joins on. The server has to outlive the run it serves, so it is
// returned to the caller rather than shut down here: a host holding a kept
// sandbox must outlive the process that made it, and a host that is only
// `provisioned` is not this process's to destroy on the way out.
pub(super) struct ScriptedWorkers {
    _server: LinkServer,
    _phase: watch::Sender<Phase>,
    isolation: ServeIsolation,
}

impl ScriptedWorkers {
    pub(super) fn isolation(&self) -> ServeIsolation {
        self.isolation.clone()
    }
}

// Build the one-shot's worker remote from the same `[workers]` scripts the resident
// remote uses. The fleet is the resident one: a one-shot only differs in what it does
// on the way out, leaving a host alone rather than shutting the fleet down. Admission
// is never enabled, so nothing beyond the one claimed task pulls work in.
pub(super) async fn start(
    config: &Config,
    settings: &ServeSettings,
) -> Result<ScriptedWorkers, Box<dyn Error>> {
    let workers = settings
        .workers
        .clone()
        .ok_or("this one-shot was asked for scripted workers without [workers]")?;
    let fleet = Arc::new(WorkerFleet::open(workers, config.data_dir()).map_err(io::Error::other)?);
    let identity = InstallationKey::load_or_create(config.data_dir().join("identity.key"))
        .map_err(io::Error::other)?;
    let label = config.identity().map_err(io::Error::other)?.label;
    let listen: SocketAddr = settings.listen.parse().map_err(|error| {
        io::Error::other(format!(
            "{} is not an address and port: {error}",
            settings.listen
        ))
    })?;
    // A second endpoint under the serving identity would look like one peer at two
    // addresses to a host, so the master dials from a key of its own.
    let client = LinkClient::from_endpoint(builder().bind().await.map_err(io::Error::other)?);
    let isolation =
        ServeIsolation::Workers(WorkersIsolation::new(Arc::clone(&fleet), client, config));
    // A one-shot has no runtime to install: the hosts it grows build their own
    // sandboxes, so this machine is ready the moment the fleet can take a script.
    let (phase, phases) = watch::channel(Phase::Ready);
    let server = LinkServer::serve(ServerParts {
        identity,
        listen,
        label,
        data_dir: config.data_dir().to_owned(),
        phase: phases,
        trackers: Vec::new(),
        tasks: Arc::new(NoTasks),
        workers: Some(Arc::clone(&fleet) as Arc<dyn WorkerHost>),
        agent_channels: Some(AgentChannelAccess {
            directory: config.agent_channel_dir(),
        }),
        caches: None,
    })
    .await
    .map_err(io::Error::other)?;
    let ticket = server.ticket().map_err(io::Error::other)?;
    fleet.start(ticket.to_string());
    tracing::info!(
        maximum = fleet.capacity().ceiling,
        "Isolation workers configured · one host is spawned for the claimed task"
    );
    Ok(ScriptedWorkers {
        _server: server,
        _phase: phase,
        isolation,
    })
}

// A one-shot drives its task itself, so there is no client to answer. The link
// server is shared with a resident remote, which does serve clients; keeping the
// refusal in one name makes the boundary explicit rather than pretending a task
// host exists.
struct NoTasks;

impl TaskHost for NoTasks {
    fn threads(
        &self,
        _peer: EndpointId,
        _task_id: String,
    ) -> BoxFuture<Result<Vec<Thread>, String>> {
        not_serving()
    }

    fn thread(&self, _peer: EndpointId, _command: ThreadCommand) -> BoxFuture<Result<(), String>> {
        not_serving()
    }

    fn input(
        &self,
        _peer: EndpointId,
        _task_id: String,
        _body: String,
    ) -> BoxFuture<Result<(), String>> {
        not_serving()
    }

    fn configure(
        &self,
        _peer: EndpointId,
        _wants_profiles_forgotten: bool,
    ) -> BoxFuture<Result<(), String>> {
        not_serving()
    }

    fn run(&self, _peer: EndpointId, _request: TaskRequest) -> BoxFuture<Result<(), String>> {
        not_serving()
    }

    fn list(&self, _peer: EndpointId) -> BoxFuture<Result<Vec<TaskSummary>, String>> {
        not_serving()
    }

    fn watch(&self, _peer: EndpointId) -> BoxFuture<Result<TaskFeed, String>> {
        not_serving()
    }

    fn remove(&self, _peer: EndpointId, _task_id: String) -> BoxFuture<Result<(), String>> {
        not_serving()
    }

    fn take_progress(&self, _task_id: &str) -> Option<TransferUpdate> {
        None
    }

    fn hand_over(
        &self,
        _peer: EndpointId,
        _task_id: String,
    ) -> BoxFuture<Result<Handover, String>> {
        not_serving()
    }

    fn transfer_piece(
        &self,
        _peer: EndpointId,
        _transfer_id: String,
        _part: TransferPart,
        _offset: u64,
        _len: u64,
    ) -> BoxFuture<Result<Vec<u8>, String>> {
        not_serving()
    }

    fn abandon_take(
        &self,
        _peer: EndpointId,
        _transfer_id: String,
    ) -> BoxFuture<Result<(), String>> {
        not_serving()
    }

    fn abandon_import(
        &self,
        _peer: EndpointId,
        _transfer_id: String,
    ) -> BoxFuture<Result<(), String>> {
        not_serving()
    }

    fn handed_over(
        &self,
        _peer: EndpointId,
        _transfer_id: String,
    ) -> BoxFuture<Result<(), String>> {
        not_serving()
    }

    fn prepare_import(
        &self,
        _peer: EndpointId,
        _handover: Handover,
    ) -> BoxFuture<Result<(), String>> {
        not_serving()
    }

    fn put_import_part(
        &self,
        _peer: EndpointId,
        _transfer_id: String,
        _part: TransferPart,
        _offset: u64,
        _bytes: Vec<u8>,
    ) -> BoxFuture<Result<(), String>> {
        not_serving()
    }

    fn stage_import(
        &self,
        _peer: EndpointId,
        _transfer_id: String,
    ) -> BoxFuture<Result<String, String>> {
        not_serving()
    }

    fn commit_import(
        &self,
        _peer: EndpointId,
        _transfer_id: String,
    ) -> BoxFuture<Result<(), String>> {
        not_serving()
    }
}

fn not_serving<T: Send + 'static>() -> BoxFuture<Result<T, String>> {
    Box::pin(async { Err("this is a one-shot remote; it does not serve clients".to_owned()) })
}
