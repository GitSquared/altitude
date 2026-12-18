use std::{
    collections::{HashMap, HashSet},
    fs, io, mem,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use iroh::{EndpointAddr, EndpointId};
use tokio::{process::Command, sync::Notify, time};

use crate::remote::identity::write_private;
use crate::remote::protocol::WorkerReport;
use crate::remote::server::{BoxFuture, WorkerHost};

use super::settings::WorkersSettings;

// The whole infra contract. A script is handed who it is growing for and which
// worker to grow, and nothing about altitude beyond that.
pub(crate) const MASTER_TICKET_ENV: &str = "ALTITUDE_MASTER_TICKET";
pub(crate) const WORKER_TOKEN_ENV: &str = "ALTITUDE_WORKER_TOKEN";
pub(crate) const WORKER_NAME_ENV: &str = "ALTITUDE_WORKER_NAME";

// What every host's token is made from. It never leaves this machine.
const SECRET_FILE: &str = "workers.secret";

// Part of the infra contract: the hosts something outside altitude removed, one name a
// line, written by whatever removed them. An unanswered host is otherwise never gone, so
// a task whose host was deleted under it would wait for that host for ever.
const REMOVED_FILE: &str = "workers.removed";

// The cadence the worker says it is alive at, and the silence that means it is
// not: three missed beats. The worker role and this master have to agree on the
// first, which is why it lives here.
pub(crate) const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
const WORKER_SILENCE: Duration = HEARTBEAT_INTERVAL.saturating_mul(3);

// How often the fleet compares what is connected with what it was asked to keep.
const SUPERVISE_INTERVAL: Duration = Duration::from_secs(10);

// A provision that cannot land is tried a few times, then left alone for a while:
// an infrastructure outage should not turn into a script running every ten
// seconds forever.
const PROVISION_ATTEMPTS: usize = 3;
const AFTER_FAILURE: Duration = Duration::from_secs(60);
// A host with no spares to hand is a cold machine: it boots, runs its startup script and
// only then dials. A minute was the wait for a warm spare that no longer exists, and it
// declared a healthy boot dead while leaving the instance holding its own name.
const JOIN_PATIENCE: Duration = Duration::from_secs(300);

struct ConnectedWorker {
    peer: EndpointAddr,
    capacity: WorkerReport,
    last_seen: Instant,
}

// What the fleet is carrying: hosts given a sandbox, and the most it may run.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FleetCapacity {
    pub assigned: usize,
    pub ceiling: usize,
}

#[derive(Default)]
struct FleetState {
    connected: HashMap<String, ConnectedWorker>,
    provisioned: HashSet<String>,
    provisioning: HashSet<String>,
    // Sandboxes a host has been given. A host's name is the sandbox id it holds,
    // so this is also how many the fleet is carrying.
    assigned: HashSet<String>,
    // The agent channel sockets each host was given, and the only ones it may carry.
    channels: HashMap<String, HashSet<PathBuf>>,
    // Sandbox identities waiting for a host of their own. A retry asks for the
    // same name, so a script that is idempotent on it reconciles with the host
    // already made instead of starting a second one.
    wanted: HashSet<String>,
    retry_after: Option<Instant>,
    stopping: bool,
}

// A master's isolation workers and the scripts that make them. It knows a worker
// by the name it was provisioned under, because a restarted worker is a new peer
// and the same host.
pub(crate) struct WorkerFleet {
    settings: WorkersSettings,
    secret: String,
    removed: HashSet<String>,
    ticket: Mutex<Option<String>>,
    state: Mutex<FleetState>,
    changed: Notify,
}

impl WorkerFleet {
    pub(crate) fn open(settings: WorkersSettings, data_dir: &Path) -> io::Result<Self> {
        if settings.https_url.is_some() {
            return Err(io::Error::other(
                "HTTPS workers require altitude serve once",
            ));
        }
        let secret = load_or_create_secret(&data_dir.join(SECRET_FILE))?;
        let removed = read_removed_hosts(&data_dir.join(REMOVED_FILE))?;
        Ok(Self {
            settings,
            secret,
            removed,
            ticket: Mutex::new(None),
            state: Mutex::new(FleetState::default()),
            changed: Notify::new(),
        })
    }

    // The ticket only exists once the link is listening, and a worker cannot find
    // this machine without it, so the fleet starts after the server does.
    pub(crate) fn start(self: &Arc<Self>, master_ticket: String) {
        *self.ticket.lock().expect("worker fleet lock poisoned") = Some(master_ticket);
        let fleet = Arc::clone(self);
        tokio::spawn(async move { fleet.supervise().await });
    }

    pub(crate) async fn shutdown(self: &Arc<Self>) {
        let names: HashSet<String> = {
            let mut state = self.state.lock().expect("worker fleet lock poisoned");
            state.stopping = true;
            // A spare the pool made is not one this machine provisioned, but once it
            // holds a sandbox it is this machine's to remove like any other.
            let mut names = mem::take(&mut state.provisioned);
            names.extend(state.assigned.drain());
            names
        };
        self.changed.notify_waiters();
        let mut stopping = Vec::new();
        for name in names {
            let fleet = Arc::clone(self);
            stopping.push(tokio::spawn(async move { fleet.deprovision(&name).await }));
        }
        for task in stopping {
            let _ = task.await;
        }
    }

    // What a host named `name` is provisioned with and sends on every call.
    pub(crate) fn host_token(&self, name: &str) -> String {
        host_token(&self.secret, name).to_hex().to_string()
    }

    fn holds_token(&self, name: &str, token: &str) -> bool {
        blake3::Hash::from_hex(token).is_ok_and(|token| token == host_token(&self.secret, name))
    }

    // The host a connection comes from, by the endpoint it joined with, and only if the
    // token it sent is the one made for that host's name.
    fn joined_name(&self, peer: EndpointId, token: &str) -> Option<String> {
        let name = self
            .state
            .lock()
            .expect("worker fleet lock poisoned")
            .connected
            .iter()
            .find(|(_, worker)| worker.peer.id == peer)
            .map(|(name, _)| name.clone())?;
        self.holds_token(&name, token).then_some(name)
    }

    // Only a socket handed to a host may be reached through it, so one host cannot
    // speak on another sandbox's channel.
    pub(crate) fn grant_channels(&self, name: &str, sockets: impl IntoIterator<Item = PathBuf>) {
        self.state
            .lock()
            .expect("worker fleet lock poisoned")
            .channels
            .entry(name.to_owned())
            .or_default()
            .extend(sockets);
    }

    pub(crate) fn was_removed(&self, name: &str) -> bool {
        self.removed.contains(name)
    }

    pub(crate) fn peer(&self, name: &str) -> Option<EndpointAddr> {
        self.state
            .lock()
            .expect("worker fleet lock poisoned")
            .connected
            .get(name)
            .map(|worker| worker.peer.clone())
    }

    // How many hosts are joined, how many are given a sandbox, and how many this
    // master will ever run at once.
    // How many hosts are given a sandbox and how many this master will ever run at
    // once.
    pub(crate) fn capacity(&self) -> FleetCapacity {
        let state = self.state.lock().expect("worker fleet lock poisoned");
        FleetCapacity {
            assigned: state.assigned.len(),
            ceiling: self.settings.ceiling(),
        }
    }

    // A host for the sandbox this name identifies. The name is the sandbox id, so
    // the host the script makes and the sandbox the record carries share one
    // identity: a master that restarts asks for the same name and reattaches to
    // the host that is still running it instead of starting a second one. The
    // provision script is the whole of the idempotency, and must create-or-get
    // the host by this name.
    pub(crate) async fn provision_worker(&self, name: String) -> Result<String, String> {
        let deadline = Instant::now() + Duration::from_secs(self.settings.provision_timeout_secs);
        loop {
            {
                let mut state = self.state.lock().expect("worker fleet lock poisoned");
                if state.connected.contains_key(&name) {
                    state.wanted.remove(&name);
                    state.assigned.insert(name.clone());
                    return Ok(name);
                }
                state.wanted.insert(name.clone());
            }
            self.changed.notify_waiters();
            if Instant::now() >= deadline {
                self.state
                    .lock()
                    .expect("worker fleet lock poisoned")
                    .wanted
                    .remove(&name);
                return Err(format!("no isolation worker named {name} joined in time"));
            }
            tokio::select! {
                _ = time::sleep(Duration::from_millis(250)) => {}
                _ = self.changed.notified() => {}
            }
        }
    }

    // A sandbox is over, so its host is destroyed rather than reused. The script
    // is handed exactly this name, and only this name's host is taken down. The
    // result is returned rather than swallowed: a host that would not go is not
    // one the record may call gone.
    pub(crate) async fn deprovision_worker(&self, name: &str) -> Result<(), String> {
        let removed = self.deprovision(name).await;
        {
            let mut state = self.state.lock().expect("worker fleet lock poisoned");
            state.wanted.remove(name);
            if removed.is_ok() {
                state.assigned.remove(name);
                state.provisioned.remove(name);
                state.channels.remove(name);
            }
        }
        self.changed.notify_waiters();
        removed
    }

    fn ticket(&self) -> String {
        self.ticket
            .lock()
            .expect("worker fleet lock poisoned")
            .clone()
            .unwrap_or_default()
    }

    fn script_env(&self, name: &str) -> Vec<(String, String)> {
        vec![
            (MASTER_TICKET_ENV.to_owned(), self.ticket()),
            (WORKER_TOKEN_ENV.to_owned(), self.host_token(name)),
            (WORKER_NAME_ENV.to_owned(), name.to_owned()),
        ]
    }

    async fn supervise(self: Arc<Self>) {
        loop {
            let reaped = self.reap();
            for name in reaped {
                let fleet = Arc::clone(&self);
                tokio::spawn(async move { fleet.deprovision(&name).await });
            }
            self.consider_provisioning();
            {
                let state = self.state.lock().expect("worker fleet lock poisoned");
                tracing::debug!(
                    workers = state.connected.len(),
                    provisioning = state.provisioning.len(),
                    memory_mib = state
                        .connected
                        .values()
                        .map(|worker| worker.capacity.memory_mib)
                        .sum::<u64>(),
                    "isolation worker capacity"
                );
                if state.stopping {
                    break;
                }
            }
            tokio::select! {
                _ = time::sleep(SUPERVISE_INTERVAL) => {}
                _ = self.changed.notified() => {}
            }
        }
    }

    // A worker this machine made is this machine's to remove, however it left:
    // only the ones that are still here can be deprovisioned meaningfully, but the
    // deprovision script is the place that knows whether a host is already gone.
    fn reap(&self) -> Vec<String> {
        let now = Instant::now();
        let mut state = self.state.lock().expect("worker fleet lock poisoned");
        let mut gone = Vec::new();
        for (name, worker) in &state.connected {
            // A host this machine has given work to is answering the call it was given,
            // not going quiet: provisioning a sandbox is minutes of unpacking and
            // installing, and a heartbeat is a second thing to do. Deleting a host in the
            // middle of that is how every task failed to start, so the call decides how
            // this host ends, and a call that cannot finish fails on its own link.
            if state.assigned.contains(name) {
                continue;
            }
            // A host that rejoined from a previous process is holding the sandbox the
            // record names, and this process did not grow it: its silence is not
            // evidence that the sandbox is gone, and reaping it would destroy the only
            // copy of the work. Only a host this process grew and no sandbox claimed is
            // this process's to reap.
            if !state.provisioned.contains(name) {
                continue;
            }
            if now.duration_since(worker.last_seen) > WORKER_SILENCE {
                gone.push(name.clone());
            }
        }
        // Only a worker holding no work reaches here, so its silence loses nothing: most
        // often it is a spare that stopped itself because nothing claimed it, which is
        // how a fleet empties. Said as news, not as a warning.
        for name in &gone {
            state.connected.remove(name);
            state.provisioned.remove(name);
            tracing::info!(worker = %name, "an idle isolation worker went quiet, so it is being removed");
        }
        gone
    }

    fn consider_provisioning(self: &Arc<Self>) {
        let mut state = self.state.lock().expect("worker fleet lock poisoned");
        if state.stopping {
            return;
        }
        if state
            .retry_after
            .is_some_and(|retry_after| Instant::now() < retry_after)
        {
            return;
        }
        let ceiling = self.settings.ceiling();
        let mut spawning = Vec::new();
        let mut current = state.connected.len() + state.provisioning.len();
        for name in state.wanted.clone() {
            if current >= ceiling {
                break;
            }
            if state.connected.contains_key(&name) || state.provisioning.contains(&name) {
                continue;
            }
            state.provisioning.insert(name.clone());
            current += 1;
            spawning.push(name);
        }
        drop(state);
        for name in spawning {
            let fleet = Arc::clone(self);
            tokio::spawn(async move { fleet.provision(name).await });
        }
    }

    async fn provision(self: Arc<Self>, name: String) {
        let env = self.script_env(&name);
        for attempt in 1..=PROVISION_ATTEMPTS {
            match run_script(
                &self.settings.provision,
                &env,
                Duration::from_secs(self.settings.provision_timeout_secs),
            )
            .await
            {
                Ok(()) => {
                    if self.wait_until_joined(&name).await {
                        let stopping = self
                            .state
                            .lock()
                            .expect("worker fleet lock poisoned")
                            .stopping;
                        if stopping {
                            // Shutdown already drained what it knew about, so a
                            // worker that joined during it would be left behind.
                            let _ = run_script(
                                &self.settings.deprovision,
                                &env,
                                Duration::from_secs(self.settings.deprovision_timeout_secs),
                            )
                            .await;
                            self.state
                                .lock()
                                .expect("worker fleet lock poisoned")
                                .provisioning
                                .remove(&name);
                            return;
                        }
                        tracing::info!(worker = %name, "a provisioned isolation worker joined");
                        let mut state = self.state.lock().expect("worker fleet lock poisoned");
                        state.provisioning.remove(&name);
                        state.provisioned.insert(name);
                        self.changed.notify_waiters();
                        return;
                    }
                    tracing::warn!(
                        worker = %name,
                        attempt,
                        "a provisioned worker never joined; removing it"
                    );
                    let _ = run_script(
                        &self.settings.deprovision,
                        &env,
                        Duration::from_secs(self.settings.deprovision_timeout_secs),
                    )
                    .await;
                }
                Err(error) => {
                    tracing::warn!(worker = %name, attempt, %error, "could not provision a worker");
                }
            }
            if attempt < PROVISION_ATTEMPTS {
                time::sleep(provision_backoff(attempt)).await;
            }
        }
        // A host this master cannot reach is a host that is not doing anything for it —
        // often because it stopped its own worker when nothing claimed it. Leaving the
        // machine behind is how a fleet leaks addresses it cannot use.
        tracing::error!(
            worker = %name,
            "gave up on a worker after {PROVISION_ATTEMPTS} attempts; removing it"
        );
        {
            let mut state = self.state.lock().expect("worker fleet lock poisoned");
            state.provisioning.remove(&name);
            state.retry_after = Some(Instant::now() + AFTER_FAILURE);
        }
        let _ = self.deprovision(&name).await;
    }

    async fn wait_until_joined(&self, name: &str) -> bool {
        let deadline = Instant::now() + JOIN_PATIENCE;
        loop {
            if self
                .state
                .lock()
                .expect("worker fleet lock poisoned")
                .connected
                .contains_key(name)
            {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            time::sleep(Duration::from_millis(500)).await;
        }
    }

    async fn deprovision(&self, name: &str) -> Result<(), String> {
        let env = self.script_env(name);
        let result = match run_script(
            &self.settings.deprovision,
            &env,
            Duration::from_secs(self.settings.deprovision_timeout_secs),
        )
        .await
        {
            Ok(()) => {
                tracing::info!(worker = %name, "an isolation worker was removed");
                Ok(())
            }
            Err(error) => {
                tracing::warn!(worker = %name, %error, "could not remove an isolation worker");
                Err(error)
            }
        };
        if result.is_ok() {
            self.state
                .lock()
                .expect("worker fleet lock poisoned")
                .connected
                .remove(name);
        }
        result
    }
}

impl WorkerHost for WorkerFleet {
    fn register_worker(
        &self,
        peer: EndpointAddr,
        token: String,
        name: String,
        capacity: WorkerReport,
    ) -> BoxFuture<Result<(), String>> {
        let answer = {
            let mut state = self.state.lock().expect("worker fleet lock poisoned");
            let ceiling = self.settings.ceiling();
            if !self.holds_token(&name, &token) {
                Err("this host's token was not made for its name".to_owned())
            } else if state
                .connected
                .get(&name)
                .is_some_and(|known| known.peer.id != peer.id)
            {
                // The host itself registers again after a missed heartbeat, from the
                // endpoint it joined with. Anyone else under a joined name holds a
                // token copied off that host.
                Err("this name is already joined from another endpoint".to_owned())
            } else if state.stopping {
                Err("this machine is stopping".to_owned())
            } else if state.connected.len() >= ceiling && !state.connected.contains_key(&name) {
                Err(format!(
                    "this machine is already carrying its {ceiling} isolation workers"
                ))
            } else {
                if !state.connected.contains_key(&name) {
                    tracing::info!(
                        worker = %name,
                        cpus = capacity.cpus,
                        memory_mib = capacity.memory_mib,
                        addrs = peer.addrs.len(),
                        "an isolation worker joined"
                    );
                }
                state.connected.insert(
                    name,
                    ConnectedWorker {
                        peer,
                        capacity,
                        last_seen: Instant::now(),
                    },
                );
                Ok(())
            }
        };
        self.changed.notify_waiters();
        Box::pin(async move { answer })
    }

    fn is_joined_host(&self, peer: EndpointId, token: &str) -> bool {
        self.joined_name(peer, token).is_some()
    }

    fn may_carry_channel(&self, peer: EndpointId, token: &str, socket: &Path) -> bool {
        let Some(name) = self.joined_name(peer, token) else {
            return false;
        };
        self.state
            .lock()
            .expect("worker fleet lock poisoned")
            .channels
            .get(&name)
            .is_some_and(|sockets| sockets.contains(socket))
    }

    fn worker_heartbeat(&self, peer: EndpointId, name: String) -> BoxFuture<Result<(), String>> {
        let answer = {
            let mut state = self.state.lock().expect("worker fleet lock poisoned");
            match state.connected.get_mut(&name) {
                Some(worker) if worker.peer.id == peer => {
                    worker.last_seen = Instant::now();
                    Ok(())
                }
                _ => Err("this worker is not registered here".to_owned()),
            }
        };
        Box::pin(async move { answer })
    }
}

fn provision_backoff(attempt: usize) -> Duration {
    Duration::from_secs(5 * attempt as u64)
}

// A host's token is keyed on its name, so the secret stays on this machine and a token
// read off one host is good for that host and no other.
fn host_token(secret: &str, name: &str) -> blake3::Hash {
    blake3::keyed_hash(blake3::hash(secret.as_bytes()).as_bytes(), name.as_bytes())
}

// What `altitude serve worker-token` prints: the token a host made outside this
// process, by the pool or by hand, has to be made from the running remote's secret.
pub(crate) fn token_for_host(data_dir: &Path, name: &str) -> io::Result<String> {
    let path = data_dir.join(SECRET_FILE);
    let secret = fs::read_to_string(&path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "{}: {error}; a remote that takes workers writes it when it starts",
                path.display()
            ),
        )
    })?;
    Ok(host_token(secret.trim(), name).to_hex().to_string())
}

pub(super) fn https_worker_secret(data_dir: &Path, mint: bool) -> io::Result<String> {
    let path = data_dir.join(SECRET_FILE);
    if mint {
        return load_or_create_secret(&path);
    }
    let secret = fs::read_to_string(path)?;
    if secret.trim().is_empty() {
        return Err(io::Error::other("the worker secret file is empty"));
    }
    Ok(secret)
}

fn read_removed_hosts(path: &Path) -> io::Result<HashSet<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text
            .lines()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(HashSet::new()),
        Err(error) => Err(error),
    }
}

// The secret every host's per-name token is made from. It is read from disk when it
// is there, so a host a previous process handed a token to still answers to it after
// a restart; only a machine that has never made one gets a new secret. Two UUIDs are
// 256 bits of randomness without a second source of it.
fn load_or_create_secret(path: &Path) -> io::Result<String> {
    match fs::read_to_string(path) {
        Ok(text) if !text.trim().is_empty() => Ok(text.trim().to_owned()),
        Ok(_) => Err(io::Error::other("the worker secret file is empty")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let secret = format!(
                "{}{}",
                uuid::Uuid::new_v4().simple(),
                uuid::Uuid::new_v4().simple()
            );
            write_private(path, &format!("{secret}\n")).map_err(io::Error::other)?;
            Ok(secret)
        }
        Err(error) => Err(error),
    }
}

pub(super) async fn run_script(
    command: &str,
    env: &[(String, String)],
    limit: Duration,
) -> Result<(), String> {
    let mut process = Command::new("sh");
    process.arg("-c").arg(command);
    for (key, value) in env {
        process.env(key, value);
    }
    process
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = process
        .spawn()
        .map_err(|error| format!("could not run {command:?}: {error}"))?;
    let output = time::timeout(limit, child.wait_with_output())
        .await
        .map_err(|_| format!("{command:?} did not finish within {}s", limit.as_secs()))?
        .map_err(|error| format!("could not wait for {command:?}: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = stderr.trim();
    if stderr.is_empty() {
        Err(format!("{command:?} exited {}", output.status))
    } else {
        Err(format!("{command:?} exited {}: {stderr}", output.status))
    }
}
