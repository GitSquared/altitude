use std::{
    collections::HashSet,
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use async_compression::tokio::{bufread::ZstdDecoder, write::ZstdEncoder};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use iroh::EndpointAddr;
use tempfile::NamedTempFile;
use tokio::{
    fs::File as AsyncFile,
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
};
use tokio::{sync::watch, time};

use crate::{
    config::Config,
    isolation::{
        BaseSandboxRecipe, CredentialSandbox, EnvironmentDescription, EnvironmentProgress,
        EnvironmentProgressSink, FileTally, FileTransferSink, IsolationEngine, IsolationError,
        IsolationStatus, LayerImage, LayerView, Pressure, ProfileRecipe, RunningCommand,
        SandboxCeiling, SandboxKind, SandboxLiveness, SandboxOptions, SandboxRoom, SignInCopy,
        TaskCapsule, VsockRoute,
        capacity::available_bytes,
        worker_protocol::{WorkerCall, WorkerProfile, WorkerReply, WorkerRequest},
    },
    project::Project,
    remote::{LinkClient, LinkError, LinkResult, caches::CACHE_PATIENCE},
};

use crate::remote::bundle::ProfileBundle;

use super::workers::WorkerFleet;

// What a host is given beyond its cache upload's own bound to take its sandbox down.
const REMOVE_MARGIN: Duration = Duration::from_secs(60);

// How long recovery gives a host the record already names to become visible again:
// three heartbeats, the same silence the fleet calls a host gone. A host still
// running after the master restarted at the same address re-registers within one;
// one that is truly gone costs this wait once per invocation and is then kept, not
// rebuilt over.
const RECONNECT_PATIENCE: Duration = Duration::from_secs(30);
const RECONNECT_POLL: Duration = Duration::from_millis(250);

// These calls return one answer and do not carry profiles, credentials or file streams.
enum WorkerControlCall {
    Create {
        id: String,
        options: SandboxOptions,
        kind: SandboxKind,
    },
    Stop {
        id: String,
    },
    Remove {
        id: String,
    },
    HasSandbox {
        id: String,
    },
    GuestFileExists {
        id: String,
        path: String,
    },
}

impl From<WorkerControlCall> for WorkerCall {
    fn from(call: WorkerControlCall) -> Self {
        match call {
            WorkerControlCall::Create { id, options, kind } => Self::Create { id, options, kind },
            WorkerControlCall::Stop { id } => Self::Stop { id },
            WorkerControlCall::Remove { id } => Self::Remove { id },
            WorkerControlCall::HasSandbox { id } => Self::HasSandbox { id },
            WorkerControlCall::GuestFileExists { id, path } => Self::GuestFileExists { id, path },
        }
    }
}

#[async_trait::async_trait]
trait WorkerControl: Send + Sync {
    fn is_connected(&self, worker: &str) -> bool;

    async fn call(
        &self,
        worker: &str,
        call: WorkerControlCall,
    ) -> Result<WorkerReply, IsolationError>;
}

struct IrohWorkerControl {
    fleet: Arc<WorkerFleet>,
    client: LinkClient,
}

#[async_trait::async_trait]
impl WorkerControl for IrohWorkerControl {
    fn is_connected(&self, worker: &str) -> bool {
        self.fleet.peer(worker).is_some()
    }

    async fn call(
        &self,
        worker: &str,
        call: WorkerControlCall,
    ) -> Result<WorkerReply, IsolationError> {
        let peer = self.fleet.peer(worker).ok_or_else(|| {
            IsolationError::new(format!("isolation worker {worker} is not connected"))
        })?;
        let request = WorkerRequest {
            token: self.fleet.host_token(worker),
            call: call.into(),
        };
        self.client
            .worker_call(peer, &request)
            .await
            .map_err(|error| IsolationError::new(error.to_string()))
    }
}

// The isolation provider for a master that has no sandbox runtime of its own: it
// spawns a disposable host per sandbox and speaks to it over the link. The master
// keeps every task's state; a host only ever holds one sandbox's compute.
#[derive(Clone)]
pub(crate) struct WorkersIsolation {
    control: Arc<dyn WorkerControl>,
    fleet: Arc<WorkerFleet>,
    client: LinkClient,
    config: Config,
    owner: Option<String>,
    // Bytes promised to captures still arriving. Several tasks are put away at once on a
    // shutdown or a burst of reviews, and each would otherwise be admitted against the
    // same free space.
    capturing_bytes: Arc<AtomicU64>,
}

impl WorkersIsolation {
    pub(crate) fn new(fleet: Arc<WorkerFleet>, client: LinkClient, config: &Config) -> Self {
        Self {
            control: Arc::new(IrohWorkerControl {
                fleet: Arc::clone(&fleet),
                client: client.clone(),
            }),
            fleet,
            client,
            config: config.clone(),
            owner: None,
            capturing_bytes: Arc::new(AtomicU64::new(0)),
        }
    }

    // Unanswered is not absent: only a host that answers can say it does not hold
    // this sandbox. A host that is not connected may join again with the sandbox
    // still on it, so the question is left open rather than answered for it.
    async fn sandbox_liveness_of(&self, id: &str) -> SandboxLiveness {
        if self.fleet.was_removed(id) {
            return SandboxLiveness::Exited;
        }
        if !self.control.is_connected(id) {
            return SandboxLiveness::Unknown;
        }
        match self
            .call_on(id, WorkerControlCall::HasSandbox { id: id.to_owned() })
            .await
        {
            Ok(WorkerReply::Bool(true)) => SandboxLiveness::Live,
            Ok(WorkerReply::Bool(false)) => SandboxLiveness::Exited,
            answer => {
                tracing::warn!(
                    sandbox = %id,
                    answer = ?answer,
                    "a host did not say whether it still holds a sandbox"
                );
                SandboxLiveness::Unknown
            }
        }
    }

    // An unanswered question must not destroy the work it was about, so a host that
    // cannot be asked is not a host that lost its sandbox.
    async fn sandbox_is_there(&self, id: &str) -> bool {
        !matches!(self.sandbox_liveness_of(id).await, SandboxLiveness::Exited)
    }

    // Unreachable is not gone: only this master's own record can say a host is.
    fn peer_of(&self, worker: &str) -> Result<EndpointAddr, IsolationError> {
        self.fleet.peer(worker).ok_or_else(|| {
            IsolationError::new(format!("isolation worker {worker} is not connected"))
        })
    }

    async fn call_on(
        &self,
        worker: &str,
        call: WorkerControlCall,
    ) -> Result<WorkerReply, IsolationError> {
        self.control.call(worker, call).await
    }

    async fn provision_on(
        &self,
        worker: &str,
        call: WorkerCall,
        profiles: &[WorkerProfile],
        progress: &dyn EnvironmentProgressSink,
    ) -> Result<WorkerReply, IsolationError> {
        let peer = self.peer_of(worker)?;
        let request = WorkerRequest {
            token: self.fleet.host_token(worker),
            call,
        };
        let body =
            serde_json::to_vec(profiles).map_err(|error| IsolationError::new(error.to_string()))?;
        tracing::info!(
            worker,
            profile_bytes = body.len(),
            "asking a host for a sandbox"
        );
        let began = Instant::now();
        let answer = self
            .client
            .worker_provision(peer, &request, &body, |says| match says {
                // The operator's line is the host's own words: only it knows which step
                // of a provision it is on.
                WorkerReply::Progress { label } => progress.report(EnvironmentProgress {
                    label,
                    completed: 0,
                    total: 0,
                }),
                // A host's log goes to this machine's journal with the host's name on
                // it, which outlives the host the lines came from.
                WorkerReply::Log { line } => tracing::info!(worker, "{line}"),
                _ => {}
            })
            .await
            .map_err(|error| IsolationError::new(error.to_string()));
        tracing::info!(
            worker,
            elapsed_ms = began.elapsed().as_millis() as u64,
            ok = answer.is_ok(),
            "a host answered"
        );
        answer
    }

    async fn call(&self, id: &str, call: WorkerControlCall) -> Result<WorkerReply, IsolationError> {
        self.call_on(id, call).await
    }

    // A host is given the agent channels of the sandbox it will hold, and may carry no
    // others. The host is named for the sandbox, so a master that restarts asks for the
    // name the record already carries.
    async fn provision_host(
        &self,
        id: &str,
        vsock: &[VsockRoute],
    ) -> Result<String, IsolationError> {
        let worker = self
            .fleet
            .provision_worker(id.to_owned())
            .await
            .map_err(IsolationError::new)?;
        self.fleet
            .grant_channels(&worker, vsock.iter().map(|route| route.host_socket.clone()));
        Ok(worker)
    }

    async fn deprovision_host(&self, id: &str) {
        let _ = self.fleet.deprovision_worker(id).await;
    }

    // The end of a sandbox's host, for a removal and for a park alike: the host hands its
    // project cache back and the master destroys it. Only a host that confirmed the
    // sandbox gone is destroyed, and the host is a second thing from the sandbox: a
    // teardown that fails leaves a billable machine, so the failure is returned rather
    // than reported and dropped. A caller that answers a durable release keeps the
    // obligation instead, and the retry's `Remove` is safe because the sandbox is gone.
    async fn release_host(&self, id: &str) -> Result<(), IsolationError> {
        let bound = CACHE_PATIENCE + REMOVE_MARGIN;
        let removed = match time::timeout(
            bound,
            self.call_on(id, WorkerControlCall::Remove { id: id.to_owned() }),
        )
        .await
        {
            Ok(answer) => answer.and_then(expect_ok),
            Err(_) => Err(IsolationError::new(format!(
                "isolation worker {id} did not remove sandbox {id} within {bound:?}"
            ))),
        };
        // The sandbox was not confirmed gone, so the host is left untouched: it may
        // still hold the only copy.
        removed?;
        // The sandbox is confirmed empty; the host is the machine to take down now. A
        // failure there is a billable host this process's memory would forget, so it is
        // returned and the durable obligation is not answered over it.
        self.fleet.deprovision_worker(id).await.map_err(|error| {
            IsolationError::new(format!(
                "sandbox {id} was removed but its host was not: {error}"
            ))
        })
    }

    // The archive a parked task left on the master, put back on its new host.
    async fn restore_workspace(&self, id: &str, capsule: &str) -> Result<(), IsolationError> {
        let phase =
            |error: String| IsolationError::new(format!("restoring the parked workspace: {error}"));
        let (peer, token) = self.host_for(id)?;
        let file = AsyncFile::open(capsule)
            .await
            .map_err(|error| phase(format!("{capsule}: {error}")))?;
        let mut source = BufReader::new(file);
        // A host restores the plain archive it captured, so the master undoes its own
        // compression on the way out. Capsules parked before it compressed them are
        // still on disk for tasks that have not resumed, and those go out as they are.
        let compressed = source
            .fill_buf()
            .await
            .map_err(|error| phase(format!("{capsule}: {error}")))?
            .starts_with(&ZSTD_MAGIC);
        let request = WorkerRequest {
            token,
            call: WorkerCall::Restore { id: id.to_owned() },
        };
        let delivered = if compressed {
            self.client
                .worker_deliver(peer, &request, ZstdDecoder::new(source))
                .await
        } else {
            self.client.worker_deliver(peer, &request, source).await
        };
        delivered.map_err(|error| phase(error.to_string()))
    }

    // The host a sandbox lives on and the token it answers to, for a call that must
    // reach it directly.
    fn host_for(&self, id: &str) -> Result<(EndpointAddr, String), IsolationError> {
        Ok((self.peer_of(id)?, self.fleet.host_token(id)))
    }

    // The operator's files for these recipes, gathered as the remote push gathers
    // them, so a host can mount real credentials.
    fn profile_bundles(
        &self,
        recipes: &[ProfileRecipe],
        sign_in_copy: SignInCopy,
    ) -> Result<Vec<WorkerProfile>, IsolationError> {
        let scope = match &self.owner {
            Some(owner) => self
                .config
                .for_operator(owner)
                .map_err(|error| IsolationError::new(error.to_string()))?,
            None => self.config.clone(),
        };
        let mut profiles = Vec::new();
        for recipe in recipes {
            let bundle = ProfileBundle::of(scope.scoped_data_dir(), &recipe.profile)
                .map_err(|error| IsolationError::new(error.to_string()))?;
            // Said here, before a host exists: a credential that cannot renew itself
            // would otherwise cost a machine, a clone and a setup before the agent
            // discovered it could not sign in.
            let rewrite = match sign_in_copy {
                SignInCopy::AsKept => None,
                SignInCopy::WithoutRenewal => recipe.sign_in_without_renewal,
                SignInCopy::DueNow => recipe.sign_in_due_now,
            };
            profiles.push(WorkerProfile {
                profile: bundle.profile,
                files: bundle
                    .files
                    .into_iter()
                    .map(|file| {
                        let is_sign_in = recipe.sign_in_file == Some(file.path.as_str());
                        let contents = match rewrite {
                            Some(rewrite) if is_sign_in => {
                                rewritten_sign_in(&file.contents, rewrite)?
                            }
                            _ => file.contents,
                        };
                        Ok((file.path, contents))
                    })
                    .collect::<Result<_, IsolationError>>()?,
            });
        }
        Ok(profiles)
    }
}

fn tar_directory(source: &Path, tar_path: &Path) -> Result<FileTally, String> {
    let file = fs::File::create(tar_path).map_err(|error| error.to_string())?;
    let mut builder = tar::Builder::new(file);
    builder
        .append_dir_all(".", source)
        .map_err(|error| error.to_string())?;
    builder.finish().map_err(|error| error.to_string())?;
    Ok(count_tree(source))
}

fn count_tree(root: &Path) -> FileTally {
    let mut tally = FileTally::default();
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                stack.push(entry.path());
            } else if metadata.is_file() {
                tally.files += 1;
                tally.bytes += metadata.len();
            }
        }
    }
    tally
}

fn extract_tree(tar_path: &Path, destination: &Path) -> Result<(), String> {
    fs::create_dir_all(destination).map_err(|error| error.to_string())?;
    let file = fs::File::open(tar_path).map_err(|error| error.to_string())?;
    let mut archive = tar::Archive::new(file);
    archive
        .unpack(destination)
        .map_err(|error| error.to_string())
}

// The first four bytes of every zstd frame.
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

// What a capsule must leave free on the master: its database and the other tasks' writes
// share this disk, and they fail with it when it fills.
const CAPSULE_HEADROOM_BYTES: u64 = 1024 * 1024 * 1024;

// Room held for one capture while it arrives, given back when it is dropped.
struct CaptureRoom {
    capturing_bytes: Arc<AtomicU64>,
    held: AtomicU64,
}

impl CaptureRoom {
    fn new(capturing_bytes: &Arc<AtomicU64>) -> Self {
        Self {
            capturing_bytes: Arc::clone(capturing_bytes),
            held: AtomicU64::new(0),
        }
    }

    // A workspace is admitted at its uncompressed size. How well it compresses is only
    // known once it has arrived, and a guess that is wrong fills the disk halfway through.
    fn admit(&self, directory: &Path, len: u64) -> LinkResult<()> {
        let Some(free) = available_bytes(directory) else {
            return Ok(());
        };
        let others = self.capturing_bytes.fetch_add(len, Ordering::AcqRel);
        let needed = len.saturating_add(CAPSULE_HEADROOM_BYTES);
        if free.saturating_sub(others) >= needed {
            self.held.store(len, Ordering::Release);
            return Ok(());
        }
        self.capturing_bytes.fetch_sub(len, Ordering::AcqRel);
        tracing::warn!(
            needed = %gigabytes(needed),
            free = %gigabytes(free.saturating_sub(others)),
            "no room to save a workspace"
        );
        Err(Box::new(out_of_disk()))
    }
}

impl Drop for CaptureRoom {
    fn drop(&mut self) {
        self.capturing_bytes
            .fetch_sub(*self.held.get_mut(), Ordering::AcqRel);
    }
}

// A refusal from `CaptureRoom::admit` comes back through the link as itself; a disk that
// filled anyway is named for what it is rather than as an operating system error.
fn capture_error(error: LinkError, directory: &Path) -> IsolationError {
    let error = match error.downcast::<IsolationError>() {
        Ok(refused) => return *refused,
        Err(error) => error,
    };
    match error.downcast::<io::Error>() {
        Ok(io) => saving_error(*io, directory),
        Err(error) => IsolationError::new(error.to_string()),
    }
}

fn saving_error(error: io::Error, directory: &Path) -> IsolationError {
    if !matches!(
        error.kind(),
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded
    ) {
        return IsolationError::new(error.to_string());
    }
    tracing::warn!(
        free = ?available_bytes(directory).map(gigabytes),
        "the disk filled while a workspace was being saved"
    );
    out_of_disk()
}

// What the operator reads: which machine is full. The figures behind it are in the log.
fn out_of_disk() -> IsolationError {
    let host = whoami::hostname()
        .ok()
        .filter(|host| !host.is_empty())
        .unwrap_or_else(|| "server".to_owned());
    IsolationError::out_of_disk(format!("altitude instance {host} is out of disk space"))
}

fn gigabytes(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / 1e9)
}

async fn sync_directory(path: &Path) -> Result<(), IsolationError> {
    AsyncFile::open(path)
        .await
        .map_err(|error| IsolationError::new(error.to_string()))?
        .sync_all()
        .await
        .map_err(|error| IsolationError::new(error.to_string()))
}

fn expect_ok(reply: WorkerReply) -> Result<(), IsolationError> {
    match reply {
        WorkerReply::Ok => Ok(()),
        WorkerReply::Failed(reason) => Err(IsolationError::new(reason)),
        other => Err(IsolationError::new(format!(
            "unexpected answer from an isolation worker: {other:?}"
        ))),
    }
}

impl IsolationEngine for WorkersIsolation {
    // A worker's host has no host-pressure reading the master can lean on; the fleet
    // caps how many run, and the master's own valve is for its own machine.
    fn pressure(&self) -> Option<Pressure> {
        None
    }

    fn observe_pressure(&self) -> Option<Pressure> {
        None
    }

    fn sandbox_room(&self) -> SandboxRoom {
        let capacity = self.fleet.capacity();
        SandboxRoom {
            offered: Some(SandboxCeiling {
                cpus: 2,
                memory_mib: 4 * 1024,
                disk_mib: 30 * 1024,
            }),
            promised_mib: 0,
            fitting: capacity.ceiling.saturating_sub(capacity.assigned),
        }
    }

    // The master's cores say nothing about how many hosts it may start; `max` is
    // what the fleet is allowed to run.
    fn start_landings(&self) -> usize {
        self.fleet.capacity().ceiling
    }

    fn project_memory_dir(&self, project_id: &str) -> PathBuf {
        // Memory belongs to the master, which owns the task's history; a host is
        // handed it and returns it.
        self.config.project_memory_dir(project_id)
    }

    // A host holds its own project caches; this machine holds none of them, so no
    // project's cache tree here is a running sandbox's. It is an answer rather than a
    // shrug, because it is exactly true.
    fn mounted_cache_projects(&self) -> Option<HashSet<String>> {
        Some(HashSet::new())
    }

    async fn prepare(
        &self,
        _status: &watch::Sender<IsolationStatus>,
    ) -> Result<(), IsolationError> {
        // There is no base image to build here: each host builds its own sandbox.
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn provision(
        &self,
        id: String,
        capsule: Option<TaskCapsule>,
        project: Project,
        recipes: Vec<ProfileRecipe>,
        vsock: Vec<VsockRoute>,
        progress: &dyn EnvironmentProgressSink,
    ) -> Result<(), IsolationError> {
        let agent_profile = recipes
            .first()
            .map(|r| r.profile.clone())
            .unwrap_or_default();
        let vcs_profile = recipes
            .get(1)
            .map(|r| r.profile.clone())
            .unwrap_or_default();
        // What a task waits for while a host is made, in the operator's words: the host
        // itself, then the files and software it needs before a sandbox can exist there.
        progress.report(EnvironmentProgress {
            label: "provisioning a worker".to_owned(),
            completed: 0,
            total: 0,
        });
        // The host is fresh, so the operator's profile files travel with the spawn.
        let profiles = self.profile_bundles(&recipes, SignInCopy::WithoutRenewal)?;
        let worker = self.provision_host(&id, &vsock).await?;
        // The host this name reached may already be running the sandbox: a master that
        // restarted reconciles a launch by the same name, and the host that answers is
        // the one that was running it. Asking first is what keeps the provision from
        // being a second, destructive one — a host engine's create removes the root it
        // finds, and the work with it.
        match self.sandbox_liveness_of(&id).await {
            SandboxLiveness::Exited => {}
            SandboxLiveness::Live => {
                progress.report(EnvironmentProgress {
                    label: "reattaching to the sandbox".to_owned(),
                    completed: 0,
                    total: 0,
                });
                return Ok(());
            }
            SandboxLiveness::Unknown => {
                return Err(IsolationError::new(format!(
                    "could not confirm whether sandbox {id} is already on its host"
                )));
            }
        }
        progress.report(EnvironmentProgress {
            label: "getting the worker ready".to_owned(),
            completed: 0,
            total: 0,
        });
        let call = WorkerCall::Provision {
            id: id.clone(),
            // The archive is delivered after the sandbox exists, so the host is only told
            // that this is a resume.
            capsule: capsule.as_ref().map(|_| TaskCapsule::Awaited),
            project,
            agent_profile,
            vcs_profile,
            vsock,
        };
        if let Err(error) = self
            .provision_on(&worker, call, &profiles, progress)
            .await
            .and_then(expect_ok)
        {
            // The call failed, which is not the same as the sandbox not existing: a
            // connection can break while the host carries on working. Whether the
            // sandbox is there is a fact only the host holds, and asking it is cheaper
            // than failing a task over a lost frame — and cheaper than throwing away a
            // host that has the sandbox a task is waiting for.
            if !self.sandbox_is_there(&id).await {
                self.deprovision_host(&id).await;
                return Err(error);
            }
            tracing::warn!(
                sandbox = %id,
                worker = %worker,
                %error,
                "the provision's call failed but the sandbox is there"
            );
        }
        progress.report(EnvironmentProgress {
            label: "launching the isolated sandbox".to_owned(),
            completed: 0,
            total: 0,
        });
        // A task that was parked gets its workspace back on the new host.
        if let Some(TaskCapsule::File(path)) = capsule
            && let Err(error) = self.restore_workspace(&id, &path).await
        {
            self.deprovision_host(&id).await;
            return Err(error);
        }
        Ok(())
    }

    fn for_operator(&self, owner: &str) -> Result<Self, IsolationError> {
        let mut scoped = self.clone();
        scoped.owner = Some(owner.to_owned());
        Ok(scoped)
    }

    // A box keeps its own profile files; what a sign-in renewal writes there has to
    // be collected back to this machine's operator directory.
    fn shares_host_paths(&self) -> bool {
        false
    }

    // The archive is received on the master as one zstd file, so a blob store can hold
    // it and any host can be handed it back.
    fn capsule_is_portable(&self) -> bool {
        true
    }

    async fn credential_shell(
        &self,
        sandbox: CredentialSandbox,
        profile: &str,
        progress: &dyn EnvironmentProgressSink,
    ) -> Result<String, IsolationError> {
        let worker = self.provision_host(&sandbox.id, &sandbox.vsock).await?;
        let call = WorkerCall::CredentialShell {
            id: sandbox.id.clone(),
            layer_image: sandbox.layer_image,
            vsock: sandbox.vsock,
            profile: profile.to_owned(),
        };
        // A call that never got an answer still made a host, and nothing else knows it.
        let answer = match self.profile_bundles(&sandbox.recipes, sandbox.sign_in_copy) {
            Ok(profiles) => self.provision_on(&worker, call, &profiles, progress).await,
            Err(error) => Err(error),
        };
        let answer = match answer {
            Ok(answer) => answer,
            Err(error) => {
                self.deprovision_host(&sandbox.id).await;
                return Err(error);
            }
        };
        match answer {
            WorkerReply::Text(command) => Ok(command),
            WorkerReply::Failed(reason) => {
                self.deprovision_host(&sandbox.id).await;
                Err(IsolationError::new(reason))
            }
            other => {
                self.deprovision_host(&sandbox.id).await;
                Err(IsolationError::new(format!(
                    "unexpected answer from an isolation worker: {other:?}"
                )))
            }
        }
    }

    async fn watcher(
        &self,
        id: String,
        project: Project,
        recipes: Vec<ProfileRecipe>,
        progress: &dyn EnvironmentProgressSink,
    ) -> Result<(), IsolationError> {
        let worker = self.provision_host(&id, &[]).await?;

        let call = WorkerCall::Watcher {
            id: id.clone(),
            project,
        };
        let answer = match self.profile_bundles(&recipes, SignInCopy::WithoutRenewal) {
            Ok(profiles) => self.provision_on(&worker, call, &profiles, progress).await,
            Err(error) => Err(error),
        };
        let answer = match answer {
            Ok(answer) => answer,
            Err(error) => {
                self.deprovision_host(&id).await;
                return Err(error);
            }
        };
        match answer {
            WorkerReply::Ok => Ok(()),
            WorkerReply::Failed(reason) => {
                self.deprovision_host(&id).await;
                Err(IsolationError::new(reason))
            }
            other => {
                self.deprovision_host(&id).await;
                Err(IsolationError::new(format!(
                    "unexpected answer from an isolation worker: {other:?}"
                )))
            }
        }
    }

    async fn create(
        &self,
        id: String,
        options: SandboxOptions,
        kind: SandboxKind,
    ) -> Result<(), IsolationError> {
        // The capsule is a file on this machine, which the host cannot open: it is
        // delivered once the sandbox exists, as a resume through `provision` does.
        let mut options = options;
        // Only a task has a workspace to get back. A command sandbox (a credential
        // renewal, a sign-in shell) is built from the installs layer alone, and a host
        // that has no layer file reports an empty path there, not an archive.
        let capsule = options
            .restore_from
            .take()
            .filter(|path| !path.is_empty() && kind == SandboxKind::Task);
        let worker = self.provision_host(&id, &options.vsock).await?;

        // A host that already holds this sandbox is the one that was running it: it is
        // reattached, not created again, because creating removes the root it finds.
        match self.sandbox_liveness_of(&id).await {
            SandboxLiveness::Exited => {}
            SandboxLiveness::Live => return Ok(()),
            SandboxLiveness::Unknown => {
                return Err(IsolationError::new(format!(
                    "could not confirm whether sandbox {id} is already on its host"
                )));
            }
        }

        let call = WorkerControlCall::Create {
            id: id.clone(),
            options,
            kind,
        };
        let created = match self.call_on(&worker, call).await.and_then(expect_ok) {
            Ok(()) => match capsule {
                Some(capsule) => self.restore_workspace(&id, &capsule).await,
                None => Ok(()),
            },
            Err(error) => Err(error),
        };
        if created.is_err() {
            self.deprovision_host(&id).await;
        }
        created
    }

    async fn ensure_project(
        &self,
        _project: Project,
        _recipes: Vec<ProfileRecipe>,
        _progress: &dyn EnvironmentProgressSink,
    ) -> Result<LayerImage, IsolationError> {
        // Environments are not pre-built here: a host builds its sandbox in
        // `provision`, and there is no image to hand to another host.
        Ok(LayerImage {
            path: PathBuf::new(),
            created_at_ms: 0,
            os_release: String::new(),
            packages: String::new(),
            setup_command: String::new(),
        })
    }

    async fn ensure_base(
        &self,
        _layers: Vec<BaseSandboxRecipe>,
        _view: LayerView,
        _progress: &dyn EnvironmentProgressSink,
    ) -> Result<LayerImage, IsolationError> {
        Ok(LayerImage {
            path: PathBuf::new(),
            created_at_ms: 0,
            os_release: String::new(),
            packages: String::new(),
            setup_command: String::new(),
        })
    }

    fn base_description(&self) -> Option<EnvironmentDescription> {
        None
    }

    async fn run_command(
        &self,
        id: String,
        command: String,
    ) -> Result<RunningCommand, IsolationError> {
        let peer = self.peer_of(&id)?;
        let request = WorkerRequest {
            token: self.fleet.host_token(&id),
            call: WorkerCall::RunCommand { id, command },
        };
        self.client
            .worker_command(peer, &request)
            .await
            .map_err(|error| IsolationError::new(error.to_string()))
    }

    async fn stop_work(&self, id: String) -> Result<(), IsolationError> {
        self.call_on(&id, WorkerControlCall::Stop { id: id.clone() })
            .await
            .and_then(expect_ok)
    }

    fn project_layer_image(
        &self,
        _project: Project,
        _recipes: Vec<ProfileRecipe>,
    ) -> Option<String> {
        None
    }

    async fn remove_leftover_sandboxes(&self) {
        // Boxes are destroyed with their sandbox, so there is nothing left here.
    }

    async fn remove(&self, id: String) -> Result<(), IsolationError> {
        self.release_host(&id).await
    }

    async fn has_sandbox(&self, id: String) -> bool {
        self.sandbox_is_there(&id).await
    }

    async fn sandbox_liveness(&self, id: String) -> SandboxLiveness {
        self.sandbox_liveness_of(&id).await
    }

    // Wait, without running the provision script, until every name the record carries
    // is connected again or the patience runs out. A host that reconnects on its own is
    // the one a restarted master must find; provisioning here could be a second host.
    async fn await_reconnect(&self, sandbox_ids: &[String]) {
        let deadline = Instant::now() + RECONNECT_PATIENCE;
        loop {
            if sandbox_ids.iter().all(|id| self.control.is_connected(id)) {
                return;
            }
            if Instant::now() >= deadline {
                return;
            }
            time::sleep(RECONNECT_POLL).await;
        }
    }

    // The host is never asked: it is the one that cannot be reached.
    async fn abandon_launch(&self, id: String) -> Result<(), IsolationError> {
        self.fleet
            .deprovision_worker(&id)
            .await
            .map_err(IsolationError::new)
    }

    async fn stage_capsule(
        &self,
        id: String,
        capsule_name: String,
        capsules_dir: PathBuf,
    ) -> Result<PathBuf, IsolationError> {
        let destination = capsules_dir.join(&capsule_name);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|error| IsolationError::new(error.to_string()))?;
        }
        // The archive is received beside its name and takes the name only once it is
        // whole and on this machine's disk: a transfer that stops halfway must not leave
        // a file a resume would trust, and must not disturb a capsule already kept.
        let partial = NamedTempFile::new_in(&capsules_dir)
            .map_err(|error| saving_error(error, &capsules_dir))?;
        let file = AsyncFile::create(partial.path())
            .await
            .map_err(|error| saving_error(error, &capsules_dir))?;
        let mut sink = ZstdEncoder::new(file);
        let (peer, token) = self.host_for(&id)?;
        let request = WorkerRequest {
            token,
            call: WorkerCall::Capture { id: id.clone() },
        };
        // The host is released only once the archive is whole and flushed, so a crash
        // mid-capture leaves the task rebuildable rather than silent.
        let room = CaptureRoom::new(&self.capturing_bytes);
        self.client
            .worker_collect(peer, &request, &mut sink, |len| {
                room.admit(&capsules_dir, len)
            })
            .await
            .map_err(|error| capture_error(error, &capsules_dir))?;
        // Ends the compressed stream; without it the last block never reaches the file.
        sink.shutdown()
            .await
            .map_err(|error| saving_error(error, &capsules_dir))?;
        let file = sink.into_inner();
        file.sync_all()
            .await
            .map_err(|error| saving_error(error, &capsules_dir))?;
        drop(file);
        partial
            .persist(&destination)
            .map_err(|error| saving_error(error.error, &capsules_dir))?;
        // A name is durable only once the directory that holds it is, and the host
        // holding the only other copy of this tree is released after this.
        if let Err(error) = sync_directory(&capsules_dir).await {
            let _ = fs::remove_file(&destination);
            return Err(error);
        }
        // The host is left for the caller to release once the record names the archive:
        // a capture this process cannot name is one a crash would lose.
        Ok(destination)
    }

    async fn remove_capsule(&self, path: PathBuf) -> Result<(), IsolationError> {
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(IsolationError::new(error.to_string())),
        }
    }

    async fn guest_regular_file_exists(
        &self,
        id: String,
        path: String,
    ) -> Result<bool, IsolationError> {
        match self
            .call(
                &id,
                WorkerControlCall::GuestFileExists {
                    id: id.clone(),
                    path,
                },
            )
            .await?
        {
            WorkerReply::Bool(exists) => Ok(exists),
            WorkerReply::Failed(reason) => Err(IsolationError::new(reason)),
            other => Err(IsolationError::new(format!(
                "unexpected answer from an isolation worker: {other:?}"
            ))),
        }
    }

    async fn collect_files(
        &self,
        id: String,
        root: String,
        excluded: Vec<String>,
        destination: PathBuf,
        _progress: &dyn FileTransferSink,
    ) -> Result<FileTally, IsolationError> {
        let (peer, token) = self.host_for(&id)?;
        let tar = NamedTempFile::new().map_err(|error| IsolationError::new(error.to_string()))?;
        let mut sink = AsyncFile::create(tar.path())
            .await
            .map_err(|error| IsolationError::new(error.to_string()))?;
        let request = WorkerRequest {
            token,
            call: WorkerCall::CollectFiles { id, root, excluded },
        };
        let (files, bytes) = self
            .client
            .worker_collect(peer, &request, &mut sink, |_| Ok(()))
            .await
            .map_err(|error| IsolationError::new(error.to_string()))?;
        extract_tree(tar.path(), &destination).map_err(IsolationError::new)?;
        Ok(FileTally { files, bytes })
    }

    async fn collect_file(
        &self,
        id: String,
        guest_path: String,
        host_path: PathBuf,
    ) -> Result<u64, IsolationError> {
        let (peer, token) = self.host_for(&id)?;
        let mut sink = AsyncFile::create(&host_path)
            .await
            .map_err(|error| IsolationError::new(error.to_string()))?;
        let request = WorkerRequest {
            token,
            call: WorkerCall::CollectFile { id, guest_path },
        };
        let (_files, bytes) = self
            .client
            .worker_collect(peer, &request, &mut sink, |_| Ok(()))
            .await
            .map_err(|error| IsolationError::new(error.to_string()))?;
        Ok(bytes)
    }

    async fn deliver_file(
        &self,
        id: String,
        host_path: PathBuf,
        guest_path: String,
    ) -> Result<(), IsolationError> {
        let (peer, token) = self.host_for(&id)?;
        let file = AsyncFile::open(&host_path)
            .await
            .map_err(|error| IsolationError::new(error.to_string()))?;
        let request = WorkerRequest {
            token,
            call: WorkerCall::DeliverFile { id, guest_path },
        };
        self.client
            .worker_deliver(peer, &request, file)
            .await
            .map_err(|error| IsolationError::new(error.to_string()))
    }

    async fn deliver_files(
        &self,
        id: String,
        source: PathBuf,
        root: String,
        _progress: &dyn FileTransferSink,
    ) -> Result<FileTally, IsolationError> {
        let (peer, token) = self.host_for(&id)?;
        let tar = NamedTempFile::new().map_err(|error| IsolationError::new(error.to_string()))?;
        let tally = tar_directory(&source, tar.path()).map_err(IsolationError::new)?;
        let file = AsyncFile::open(tar.path())
            .await
            .map_err(|error| IsolationError::new(error.to_string()))?;
        let request = WorkerRequest {
            token,
            call: WorkerCall::DeliverFiles { id, root },
        };
        self.client
            .worker_deliver(peer, &request, file)
            .await
            .map_err(|error| IsolationError::new(error.to_string()))?;
        Ok(tally)
    }
}

// A sign-in that cannot be rewritten is not sent as it is: the copy it would have
// replaced is the one that spends this machine's refresh.
fn rewritten_sign_in(
    encoded: &str,
    rewrite: fn(&str) -> Option<String>,
) -> Result<String, IsolationError> {
    let refused = || IsolationError::new("the sign-in could not be prepared for a sandbox");
    let contents = BASE64.decode(encoded).map_err(|_| refused())?;
    let contents = String::from_utf8(contents).map_err(|_| refused())?;
    let rewritten = rewrite(&contents).ok_or_else(refused)?;
    Ok(BASE64.encode(rewritten))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_control_keeps_existing_iroh_request_format() {
        let request = WorkerRequest {
            token: "test-token".into(),
            call: WorkerControlCall::GuestFileExists {
                id: "sandbox".into(),
                path: "/workspace/marker".into(),
            }
            .into(),
        };
        assert_eq!(
            serde_json::to_value(request).unwrap(),
            serde_json::json!({
                "token": "test-token",
                "call": {
                    "GuestFileExists": {"id": "sandbox", "path": "/workspace/marker"}
                }
            })
        );
    }
}
