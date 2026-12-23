use std::{
    collections::HashSet,
    fs, io,
    io::ErrorKind,
    os::unix::fs::FileTypeExt,
    path::{Component, Path, PathBuf},
    process,
    time::Duration,
};

use tempfile::NamedTempFile;
use tokio::{
    sync::watch,
    task::spawn_blocking,
    time::{self, MissedTickBehavior, sleep},
};

use crate::{
    agent::mcp::AGENT_CHANNEL_PORT,
    isolation::{
        BaseSandboxRecipe, CredentialSandbox, EnvironmentDescription, EnvironmentProgressSink,
        FileTally, FileTransferSink, IsolationEngine, IsolationError, IsolationStatus,
        LAYER_MARKER, LayerImage, LayerView, Pressure, ProfileRecipe, RunningCommand, SandboxKind,
        SandboxMount, SandboxOptions, SandboxRoom, TaskCapsule, VsockRoute, cache_project_of,
        capacity::{DISK_FLOOR_MIB, available_bytes},
        enforcement, physical_bytes, private_directory, reclaim, release,
        sandbox::{self, ProvisionRequest},
    },
    project::Project,
};

use super::{MountRecord, SandboxRecord, TestbedIsolation, check_environment, files, machine};

// Two seconds of patience for a graceful stop, then the harder signal, then time for the
// kernel to settle it.
const TERM_ATTEMPTS: usize = 20;
const TERM_STEP: Duration = Duration::from_millis(100);
const KILL_SETTLE: Duration = Duration::from_millis(200);

// How often the host engine samples a mounted cache while a command runs. Short
// enough that a runaway build is stopped after a few hundred megabytes rather than a
// disk; the runtime quota on a provider that has one is exact and needs no sampling.
const CACHE_WATCH: Duration = Duration::from_millis(500);

const AGENT_SOCKET_GUEST: &str = "/run/altitude-task-mcp.sock";
const AGENT_SOCKET_ENV: &str = "ALTITUDE_MCP_UNIX_SOCKET";

fn attach_task_agent_socket(
    options: &mut SandboxOptions,
    channel_dir: &Path,
) -> Result<(), IsolationError> {
    let mut routes = options
        .vsock
        .iter()
        .filter(|route| route.guest_port == AGENT_CHANNEL_PORT);
    let Some(route) = routes.next() else {
        return Ok(());
    };
    let source = &route.host_socket;
    if routes.next().is_some()
        || source.parent() != Some(channel_dir)
        || source.extension().and_then(|ext| ext.to_str()) != Some("sock")
        || !fs::symlink_metadata(source).is_ok_and(|entry| entry.file_type().is_socket())
        || options
            .env_vars
            .iter()
            .any(|(key, _)| key == AGENT_SOCKET_ENV)
        || options
            .mounts
            .iter()
            .any(|mount| mount.guest_path == AGENT_SOCKET_GUEST)
        || options
            .binds
            .iter()
            .any(|bind| bind.target == AGENT_SOCKET_GUEST)
    {
        return Err(IsolationError::new(
            "invalid testbed task agent socket route",
        ));
    }
    options.mounts.push(SandboxMount {
        host_path: source.clone(),
        guest_path: AGENT_SOCKET_GUEST.into(),
        readonly: true,
        noexec: true,
        quota_mib: 0,
    });
    options
        .env_vars
        .push((AGENT_SOCKET_ENV.into(), AGENT_SOCKET_GUEST.into()));
    Ok(())
}

impl IsolationEngine for TestbedIsolation {
    fn pressure(&self) -> Option<Pressure> {
        self.host_pressure
            .lock()
            .expect("pressure lock poisoned")
            .pressure()
    }

    fn observe_pressure(&self) -> Option<Pressure> {
        self.host_pressure
            .lock()
            .expect("pressure lock poisoned")
            .observe()
    }

    fn sandbox_room(&self) -> SandboxRoom {
        self.host_pressure
            .lock()
            .expect("pressure lock poisoned")
            .room()
    }

    fn project_memory_dir(&self, project_id: &str) -> PathBuf {
        self.config.project_memory_dir(project_id)
    }

    // Every sandbox keeps its mounts in its record, so a task host can say which
    // project caches are held without keeping a second list in memory. A record that
    // will not read is a sandbox whose mounts cannot be named, and a sweep that cannot
    // name the holders must not drop anything, so the whole answer is withheld.
    fn mounted_cache_projects(&self) -> Option<HashSet<String>> {
        let entries = fs::read_dir(self.sandboxes_dir()).ok()?;
        let mut projects = HashSet::new();
        for entry in entries.flatten() {
            if !entry.file_type().ok()?.is_dir() {
                continue;
            }
            let text = fs::read(entry.path().join("sandbox.json")).ok()?;
            let record: SandboxRecord = serde_json::from_slice(&text).ok()?;
            for mount in &record.mounts {
                if let Some(project) = cache_project_of(&self.config, &mount.host_path) {
                    projects.insert(project);
                }
            }
        }
        Some(projects)
    }

    // The capture is one tar this host writes, so a blob store can hold it and another
    // host can restore it.
    fn capsule_is_portable(&self) -> bool {
        true
    }

    async fn prepare(
        &self,
        _status: &watch::Sender<IsolationStatus>,
    ) -> Result<(), IsolationError> {
        check_environment()?;
        private_directory(&self.config.isolation_data_dir())?;
        private_directory(&self.sandboxes_dir())?;
        // Nothing was running before `prepare`, so every sandbox directory is a
        // previous process's and can go.
        self.remove_leftover_sandboxes().await;
        // With the leftovers gone, nothing holds a cache: the sweep's holders are
        // known to be none, so it is safe to reclaim down to the budget.
        reclaim(&self.config, Some(&HashSet::new()));
        tracing::warn!(
            "testbed isolation is active: sandboxes are chroots over this machine, not microVMs"
        );
        Ok(())
    }

    async fn create(
        &self,
        id: String,
        mut options: SandboxOptions,
        kind: SandboxKind,
    ) -> Result<(), IsolationError> {
        // A disposable HTTPS worker owns its native tool handler in this
        // process. Expose one socket inode, never a socket directory or a TCP
        // listener. Other routes still belong to their own isolation engines.
        if self.is_worker_host && kind == SandboxKind::Task {
            attach_task_agent_socket(&mut options, &self.config.agent_channel_dir())?;
        }
        let directory = self.sandbox_dir(&id);
        private_directory(&directory)?;
        let root = self.sandbox_root(&id);
        if root.exists() {
            fs::remove_dir_all(&root).map_err(io_error)?;
        }
        machine::prepare_root(&root)?;
        let mounts = options
            .mounts
            .into_iter()
            .map(|mount| MountRecord {
                host_path: mount.host_path,
                guest_path: mount.guest_path,
                readonly: mount.readonly,
            })
            .collect();
        let mut record = SandboxRecord {
            mounts,
            env_vars: options.env_vars,
            caches: options.caches,
            checkout: None,
        };
        // A task-local bind's source is a guest path on the sandbox's own disk, so it
        // is resolved once here and stored beside the host mounts. Every command's
        // namespace then re-applies it, which is what keeps the agent's transcript in
        // the tree the checkpoint archives.
        for bind in options.binds {
            let source = self.host_path(&id, &record, &bind.source);
            private_directory(&source)?;
            record.mounts.push(MountRecord {
                host_path: source,
                guest_path: bind.target,
                readonly: false,
            });
        }
        self.write_record(&id, &record)
    }

    async fn run_command(
        &self,
        id: String,
        command: String,
    ) -> Result<RunningCommand, IsolationError> {
        let root = self.sandbox_root(&id);
        if !root.is_dir() {
            return Err(IsolationError::missing_sandbox(format!(
                "this testbed sandbox is not on disk: {id}"
            )));
        }
        let record = self.read_record(&id)?;
        let running = machine::run_command(root.clone(), record, command, self.home.clone())?;
        self.watch_cache(&id, root);
        Ok(running)
    }

    async fn ensure_project(
        &self,
        project: Project,
        recipes: Vec<ProfileRecipe>,
        progress: &dyn EnvironmentProgressSink,
    ) -> Result<LayerImage, IsolationError> {
        sandbox::ensure_project(self, &self.config, project, recipes, progress).await
    }

    async fn ensure_base(
        &self,
        layers: Vec<BaseSandboxRecipe>,
        view: LayerView,
        progress: &dyn EnvironmentProgressSink,
    ) -> Result<LayerImage, IsolationError> {
        // The machine is the base, so there is no workspace image to build: a layer
        // is only its commands, run once here.
        let mut image = self.host_base_image();
        for layer in layers {
            image = self.ensure_layer(layer, &view, progress).await?;
        }
        Ok(image)
    }

    async fn provision(
        &self,
        id: String,
        capsule: Option<TaskCapsule>,
        project: Project,
        recipes: Vec<ProfileRecipe>,
        vsock: Vec<VsockRoute>,
        progress: &dyn EnvironmentProgressSink,
    ) -> Result<(), IsolationError> {
        let resumed_from = match &capsule {
            Some(TaskCapsule::File(path)) => Some(PathBuf::from(path)),
            Some(TaskCapsule::Awaited) | None => None,
        };
        // Refused before anything is made: a machine whose home is a person's cannot
        // restore a workspace into it.
        if resumed_from.is_some() {
            self.workspace_home()?;
        }
        // The checkout is a directory under the home, named after the repository.
        let checkout = project
            .checkout_path()
            .and_then(|path| path.strip_prefix("~/").map(str::to_owned))
            .filter(|rest| {
                Path::new(rest)
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
            });
        sandbox::provision(
            self,
            &self.config,
            ProvisionRequest {
                id: id.clone(),
                capsule,
                project,
                recipes,
                vsock,
            },
            progress,
        )
        .await?;
        if checkout.is_some() {
            let mut record = self.read_record(&id)?;
            record.checkout = checkout;
            self.write_record(&id, &record)?;
        }
        // The same restore a worker host does when the master delivers the archive: the
        // sandbox is made without cloning or running setup, then the workspace is put back.
        if let Some(archive) = resumed_from
            && let Err(error) = self.restore_sandbox(&id, &archive)
        {
            if let Err(cleanup_error) = self.remove(id).await {
                tracing::warn!(%cleanup_error, "could not remove a sandbox whose workspace would not restore");
            }
            return Err(IsolationError::new(format!(
                "restoring the parked workspace: {error}"
            )));
        }
        Ok(())
    }

    async fn credential_shell(
        &self,
        sandbox: CredentialSandbox,
        profile: &str,
        progress: &dyn EnvironmentProgressSink,
    ) -> Result<String, IsolationError> {
        sandbox::credential_shell(self, &self.config, sandbox, profile, progress).await
    }

    async fn watcher(
        &self,
        id: String,
        project: Project,
        recipes: Vec<ProfileRecipe>,
        progress: &dyn EnvironmentProgressSink,
    ) -> Result<(), IsolationError> {
        sandbox::watcher(self, &self.config, id, project, recipes, progress).await
    }

    fn project_layer_image(&self, project: Project, recipes: Vec<ProfileRecipe>) -> Option<String> {
        let recipe = sandbox::environment_top_layer(&self.config, project, recipes).ok()??;
        let marker = recipe.images_dir.join(LAYER_MARKER);
        marker
            .is_file()
            .then(|| marker.to_string_lossy().into_owned())
    }

    fn base_description(&self) -> Option<EnvironmentDescription> {
        // There is no base image: the machine is the base. Reporting one would
        // claim it was built, and there is nothing altitude built to describe.
        None
    }

    async fn remove(&self, id: String) -> Result<(), IsolationError> {
        let directory = self.sandbox_dir(&id);
        // The cache lease lives until the sandbox is confirmed gone: a removal that
        // failed may have left the sandbox holding its cache, so releasing first would
        // let a sweep drop what it is still writing.
        match fs::remove_dir_all(&directory) {
            Ok(()) => {
                release(&id);
                Ok(())
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                release(&id);
                Ok(())
            }
            Err(error) => Err(io_error(error)),
        }
    }

    async fn has_sandbox(&self, id: String) -> bool {
        self.exists(&id)
    }

    // The generic rule signals every process this sandbox's uid may signal, which here is
    // the worker running it: the stop would take the host down before the archive. What the
    // sandbox is on this host is the processes rooted in its root, and a stop is confirmed by
    // their absence rather than asserted.
    async fn stop_work(&self, id: String) -> Result<(), IsolationError> {
        let root =
            fs::canonicalize(self.sandbox_root(&id)).unwrap_or_else(|_| self.sandbox_root(&id));
        let left = self.stop_sandbox_processes(root).await?;
        if left.is_empty() {
            return Ok(());
        }
        Err(IsolationError::new(format!(
            "the sandbox's processes did not stop: {left:?}"
        )))
    }

    async fn remove_leftover_sandboxes(&self) {
        let entries = match fs::read_dir(self.sandboxes_dir()) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return,
            Err(error) => {
                tracing::warn!(%error, "could not read the testbed sandboxes");
                return;
            }
        };
        for entry in entries.flatten() {
            tracing::debug!(sandbox = %entry.file_name().to_string_lossy(), "removing a testbed sandbox left behind");
            if let Err(error) = fs::remove_dir_all(entry.path()) {
                tracing::warn!(%error, path = %entry.path().display(), "could not remove a testbed sandbox left behind");
            }
        }
    }

    async fn stage_capsule(
        &self,
        id: String,
        name: String,
        directory: PathBuf,
    ) -> Result<PathBuf, IsolationError> {
        if !self.exists(&id) {
            return Err(IsolationError::missing_sandbox(format!(
                "this testbed sandbox is not on disk: {id}"
            )));
        }
        private_directory(&directory)?;
        let path = directory.join(name);
        if let Some(parent) = path.parent() {
            private_directory(parent)?;
        }
        // The archive takes its name only once it is whole. The sandbox is left for
        // the caller to remove once the record names the archive: a capture this
        // process cannot name is one a crash would lose.
        let partial = NamedTempFile::new_in(&directory).map_err(io_error)?;
        self.archive_sandbox(&id, partial.path())?;
        partial
            .persist(&path)
            .map_err(|error| io_error(error.error))?;
        Ok(path)
    }

    async fn remove_capsule(&self, path: PathBuf) -> Result<(), IsolationError> {
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => match fs::remove_dir_all(&path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
                Err(error) => Err(io_error(error)),
            },
            Err(error) if error.kind() == ErrorKind::IsADirectory => {
                fs::remove_dir_all(&path).map_err(io_error)
            }
            Err(error) => Err(io_error(error)),
        }
    }

    async fn guest_regular_file_exists(
        &self,
        id: String,
        path: String,
    ) -> Result<bool, IsolationError> {
        let record = self.read_record(&id)?;
        let host = self.host_path(&id, &record, &path);
        Ok(files::regular_file(&host))
    }

    async fn collect_files(
        &self,
        id: String,
        root: String,
        excluded: Vec<String>,
        destination: PathBuf,
        progress: &dyn FileTransferSink,
    ) -> Result<FileTally, IsolationError> {
        let record = self.read_record(&id)?;
        let source = self.host_path(&id, &record, &root);
        files::copy_out(&source, &root, &excluded, &destination, progress)
    }

    async fn collect_file(
        &self,
        id: String,
        guest_path: String,
        host_path: PathBuf,
    ) -> Result<u64, IsolationError> {
        let record = self.read_record(&id)?;
        let source = self.host_path(&id, &record, &guest_path);
        files::copy_file(&source, &host_path)
    }

    async fn deliver_file(
        &self,
        id: String,
        host_path: PathBuf,
        guest_path: String,
    ) -> Result<(), IsolationError> {
        let record = self.read_record(&id)?;
        let target = self.host_path(&id, &record, &guest_path);
        files::copy_file(&host_path, &target)?;
        Ok(())
    }

    async fn deliver_files(
        &self,
        id: String,
        source: PathBuf,
        root: String,
        progress: &dyn FileTransferSink,
    ) -> Result<FileTally, IsolationError> {
        let record = self.read_record(&id)?;
        let target = self.host_path(&id, &record, &root);
        files::copy_in(&source, &target, progress)
    }
}

fn io_error(error: io::Error) -> IsolationError {
    IsolationError::new(error.to_string())
}

impl TestbedIsolation {
    async fn stop_sandbox_processes(&self, root: PathBuf) -> Result<Vec<u32>, IsolationError> {
        let mut left = self.sandbox_processes(root.clone()).await?;
        if left.is_empty() {
            return Ok(left);
        }
        self.signal(&left, "-TERM").await?;
        for _ in 0..TERM_ATTEMPTS {
            sleep(TERM_STEP).await;
            left = self.sandbox_processes(root.clone()).await?;
            if left.is_empty() {
                return Ok(left);
            }
        }
        self.signal(&left, "-KILL").await?;
        sleep(KILL_SETTLE).await;
        self.sandbox_processes(root).await
    }

    async fn sandbox_processes(&self, root: PathBuf) -> Result<Vec<u32>, IsolationError> {
        spawn_blocking(move || {
            let host = process::id();
            let Ok(processes) = fs::read_dir("/proc") else {
                return Vec::new();
            };
            let mut pids = Vec::new();
            for entry in processes.flatten() {
                let name = entry.file_name();
                let Ok(pid) = name.to_string_lossy().parse::<u32>() else {
                    continue;
                };
                if pid == host {
                    continue;
                }
                let in_sandbox = fs::read_link(entry.path().join("root"))
                    .is_ok_and(|process_root| process_root == root);
                if in_sandbox {
                    pids.push(pid);
                }
            }
            pids
        })
        .await
        .map_err(|error| {
            IsolationError::new(format!("listing a sandbox's processes failed: {error}"))
        })
    }

    async fn signal(&self, pids: &[u32], signal: &str) -> Result<(), IsolationError> {
        let pids = pids.to_vec();
        let signal = signal.to_owned();
        spawn_blocking(move || {
            for pid in pids {
                let _ = process::Command::new("kill")
                    .args([&signal, &pid.to_string()])
                    .status();
            }
        })
        .await
        .map_err(|error| IsolationError::new(format!("signalling a sandbox failed: {error}")))
    }

    // A host engine binds a cache straight onto the machine, and a bind mount is given
    // no quota by the runtime. So the bound is kept by watching: while a command runs, a
    // cache that passes what admission granted it — or one that cannot be measured, or a
    // disk past its floor — stops the sandbox, which fails the turn rather than filling
    // the machine. The check is sampled, so it bounds growth to the grant plus one
    // interval's writes; a provider with a runtime quota needs none of this.
    fn watch_cache(&self, id: &str, root: PathBuf) {
        let Some((project, allowed)) = enforcement(id) else {
            return;
        };
        let engine = self.clone();
        let cache = self.config.project_cache_dir(&project);
        let data_dir = self.config.data_dir().to_path_buf();
        let sandbox = id.to_owned();
        tokio::spawn(async move {
            let mut ticker = time::interval(CACHE_WATCH);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
            let mut seen = false;
            let mut idle = 0u32;
            loop {
                ticker.tick().await;
                if !engine.exists(&sandbox) {
                    return;
                }
                let processes = engine
                    .sandbox_processes(root.clone())
                    .await
                    .unwrap_or_default();
                if processes.is_empty() {
                    if seen {
                        return;
                    }
                    // A command that never showed a process is one that failed to
                    // start; a minute of waiting is more than it needs.
                    idle += 1;
                    if idle > 120 {
                        return;
                    }
                    continue;
                }
                seen = true;
                let (cache, data_dir) = (cache.clone(), data_dir.clone());
                let measured =
                    spawn_blocking(move || (physical_bytes(&cache), available_bytes(&data_dir)))
                        .await
                        .ok();
                let over = match measured {
                    Some((Some(bytes), Some(free))) => {
                        bytes > allowed || free < DISK_FLOOR_MIB * 1024 * 1024
                    }
                    // A cache or a disk that cannot be read is over budget: the
                    // machine cannot vouch for the bound, so the sandbox stops.
                    _ => true,
                };
                if over {
                    tracing::error!(
                        sandbox = %sandbox,
                        project = %project,
                        allowed,
                        "a sandbox's cache passed its budget; stopping it"
                    );
                    let _ = engine.stop_sandbox_processes(root.clone()).await;
                    return;
                }
            }
        });
    }
}

#[cfg(test)]
mod agent_socket_tests {
    use super::*;
    use std::os::unix::{fs::symlink, net::UnixListener};

    fn options(routes: Vec<VsockRoute>) -> SandboxOptions {
        SandboxOptions {
            restore_from: None,
            network_enabled: false,
            mounts: Vec::new(),
            binds: Vec::new(),
            caches: Vec::new(),
            env_vars: Vec::new(),
            vsock: routes,
        }
    }

    fn route(host_socket: PathBuf, guest_port: u32) -> VsockRoute {
        VsockRoute {
            host_socket,
            guest_port,
        }
    }

    #[test]
    fn only_task_agent_socket_is_mounted() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("task.sock");
        let _listener = UnixListener::bind(&path).unwrap();
        let mut options = options(vec![
            route(path.clone(), AGENT_CHANNEL_PORT),
            route(path.clone(), AGENT_CHANNEL_PORT + 1),
        ]);
        attach_task_agent_socket(&mut options, temp.path()).unwrap();
        assert_eq!(options.mounts.len(), 1);
        assert_eq!(options.mounts[0].host_path, path);
        assert_eq!(options.mounts[0].guest_path, AGENT_SOCKET_GUEST);
        assert!(options.mounts[0].readonly);
        assert!(!options.network_enabled);
        assert_eq!(
            options.env_vars,
            [(AGENT_SOCKET_ENV.into(), AGENT_SOCKET_GUEST.into())]
        );
    }

    #[test]
    fn refuses_ambiguous_or_misdirected_agent_socket() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("task.sock");
        let _listener = UnixListener::bind(&path).unwrap();
        let alias = temp.path().join("alias.sock");
        symlink(&path, &alias).unwrap();
        let plain = temp.path().join("plain.sock");
        fs::write(&plain, b"not a socket").unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let other_socket = elsewhere.path().join("other.sock");
        let _other_listener = UnixListener::bind(&other_socket).unwrap();
        for sockets in [
            vec![alias],
            vec![plain],
            vec![other_socket],
            vec![path.clone(), path],
        ] {
            let mut options = options(
                sockets
                    .into_iter()
                    .map(|socket| route(socket, AGENT_CHANNEL_PORT))
                    .collect(),
            );
            assert!(attach_task_agent_socket(&mut options, temp.path()).is_err());
            assert!(options.mounts.is_empty());
            assert!(options.env_vars.is_empty());
        }
    }
}
