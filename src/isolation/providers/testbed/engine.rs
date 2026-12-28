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
use tokio::{sync::watch, task::spawn_blocking, time::sleep};

use crate::{
    agent::mcp::AGENT_CHANNEL_PORT,
    isolation::{
        BaseSandboxRecipe, CredentialSandbox, EnvironmentDescription, EnvironmentProgressSink,
        FileTally, FileTransferSink, IsolationEngine, IsolationError, IsolationStatus,
        LAYER_MARKER, LayerImage, LayerView, Pressure, ProfileRecipe, RunningCommand, SandboxKind,
        SandboxMount, SandboxOptions, SandboxRoom, TaskCapsule, VsockRoute, cache_project_of,
        private_directory, reclaim, release,
        sandbox::{self, ProvisionRequest},
    },
    project::Project,
};

use super::{MountRecord, SandboxRecord, TestbedIsolation, check_environment, files, machine};

const TERM_ATTEMPTS: usize = 20;
const TERM_STEP: Duration = Duration::from_millis(100);
const KILL_SETTLE: Duration = Duration::from_millis(200);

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

    fn mounts_project_caches(&self) -> bool {
        false
    }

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
        let allowed = machine::command_environment(&record);
        machine::run_command(root, record, command, self.home.clone(), &allowed)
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
}

#[cfg(test)]
mod agent_socket_tests {
    use super::*;

    use std::os::unix::net::UnixListener;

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
}

#[cfg(all(test, target_os = "linux"))]
mod environment_tests {
    use super::*;

    use std::collections::BTreeSet;
    use std::process::Command;

    use crate::isolation::{CommandEvent, GUEST_PATH, GUEST_TERM};

    // A multiline value standing in for a private key. The probe must list the name
    // and never the continuation, whichever shell asks for the names.
    const CANARY: &str = "ALTITUDE_FIXTURE_CANARY";
    const CANARY_CONTINUATION: &str = "ALTITUDE_FIXTURE_CONTINUATION";

    // The guest's own environment, as the sandbox plan composes it. PATH is set
    // again by the provider, so it is listed here too.
    fn managed() -> Vec<(String, String)> {
        vec![
            ("PATH".into(), GUEST_PATH.into()),
            ("HOME".into(), "/root".into()),
            ("SHELL".into(), "/bin/bash".into()),
            ("TERM".into(), GUEST_TERM.into()),
            ("BROWSER".into(), "/usr/local/bin/xdg-open".into()),
            (
                CANARY.into(),
                format!("-----BEGIN FAKE KEY-----\n{CANARY_CONTINUATION}\n-----END FAKE KEY-----"),
            ),
        ]
    }

    fn record() -> SandboxRecord {
        SandboxRecord {
            mounts: Vec::new(),
            env_vars: managed(),
            caches: Vec::new(),
            checkout: None,
        }
    }

    fn allowed() -> Vec<(String, String)> {
        vec![(
            "ALTITUDE_FIXTURE_ALLOWED".to_owned(),
            "fixture-value".to_owned(),
        )]
    }

    // The probe never prints a value. A child that inherited the host environment
    // would print the names it carries, never the secrets those names hold, and a
    // non-shell-safe name is never embedded in the command. The names come from a
    // names-only builtin, so a multiline value cannot print its continuation lines
    // the way `env` parsed by `cut` would.
    fn environment_probe() -> String {
        format!(
            "if [ \"${{ALTITUDE_FIXTURE_ALLOWED-}}\" = \"fixture-value\" ]; then printf 'allowed=ok\\n'; else printf 'allowed=bad\\n'; fi\n\
             if [ \"$TERM\" = '{term}' ]; then printf 'term=ok\\n'; else printf 'term=bad\\n'; fi\n\
             if [ \"$PATH\" = '{path}' ]; then printf 'path=ok\\n'; else printf 'path=bad\\n'; fi\n\
             printf 'names: '\n\
             bash -c 'compgen -e' | sort | tr '\\n' ' '\n\
             printf '\\n'\n",
            term = GUEST_TERM,
            path = GUEST_PATH,
        )
    }

    fn guest_names(output: &str) -> BTreeSet<String> {
        output
            .lines()
            .find_map(|line| line.strip_prefix("names: "))
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_owned)
            .collect()
    }

    // The names the guest shell or the provider adds of their own accord, which are
    // not inherited from the execution host.
    fn expected_names() -> BTreeSet<String> {
        let mut names: BTreeSet<String> = managed().into_iter().map(|(name, _)| name).collect();
        names.insert("ALTITUDE_FIXTURE_ALLOWED".to_owned());
        for shell in ["PWD", "OLDPWD", "SHLVL", "_", "CI"] {
            names.insert(shell.to_owned());
        }
        names
    }

    fn assert_policy(output: &str) {
        for verdict in ["allowed=ok", "term=ok", "path=ok"] {
            assert!(
                output.contains(&format!("{verdict}\n")),
                "the guest did not report {verdict}"
            );
        }
        // The message never carries the output: a regression here is exactly what
        // could put a multiline value into it.
        assert!(
            !output.contains(CANARY_CONTINUATION),
            "a multiline value's continuation reached the output"
        );
        let observed = guest_names(output);
        for name in [
            CANARY,
            "ALTITUDE_FIXTURE_ALLOWED",
            "PATH",
            "HOME",
            "SHELL",
            "TERM",
            "BROWSER",
        ] {
            assert!(
                observed.contains(name),
                "the guest is missing {name}: {observed:?}"
            );
        }
        assert!(
            observed.is_subset(&expected_names()),
            "the guest saw variables beyond the managed set: {observed:?}"
        );
    }

    #[test]
    fn the_probe_never_prints_a_multiline_value() {
        let output = Command::new("bash")
            .env_clear()
            .env("PATH", GUEST_PATH)
            .env("HOME", "/root")
            .env("SHELL", "/bin/bash")
            .env("TERM", GUEST_TERM)
            .env(
                CANARY,
                format!("-----BEGIN FAKE KEY-----\n{CANARY_CONTINUATION}\n-----END FAKE KEY-----"),
            )
            .arg("-c")
            .arg(environment_probe())
            .output()
            .expect("bash runs the probe");
        assert!(output.status.success(), "the probe did not exit cleanly");
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            guest_names(&text).contains(CANARY),
            "the probe did not list {CANARY}"
        );
        assert!(
            !text.contains(CANARY_CONTINUATION),
            "a multiline value's continuation reached the probe output"
        );
    }

    async fn run_to_end(
        root: PathBuf,
        record: SandboxRecord,
        command: String,
        home: PathBuf,
        allowed: Vec<(String, String)>,
    ) -> (i32, String) {
        let mut running = machine::run_command(root, record, command, home, &allowed).unwrap();
        let mut output = String::new();
        loop {
            match running.events.recv().await {
                Some(CommandEvent::Output { bytes, .. }) => {
                    output.push_str(&String::from_utf8_lossy(&bytes));
                }
                Some(CommandEvent::Exited(code)) => {
                    return (code, output.replace("\r\n", "\n"));
                }
                Some(CommandEvent::Failed(error)) => panic!("the command failed: {error}"),
                None => panic!("the command closed without an exit"),
            }
        }
    }

    #[tokio::test]
    async fn an_agent_command_sees_only_the_named_host_environment() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let home = temp.path().join("home");
        machine::prepare_root(&root).unwrap();
        fs::create_dir_all(&home).unwrap();

        let record = record();
        // The record is what a resume reads back. The deployment's value is resolved
        // when a command runs, so it never reaches the record on disk.
        let encoded = serde_json::to_string(&record).unwrap();
        assert!(!encoded.contains("fixture-value"));

        let (status, output) = run_to_end(root, record, environment_probe(), home, allowed()).await;
        assert_eq!(status, 0, "status={status}");
        assert_policy(&output);
    }

    #[tokio::test]
    async fn a_setup_step_sees_only_the_named_host_environment() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let home = temp.path().join("home");
        machine::prepare_root(&root).unwrap();
        fs::create_dir_all(&home).unwrap();

        let record = record();
        let command = format!("(\n{}) > /root/step.out", environment_probe());
        machine::run_step(&root, &record, &command, &home, &allowed())
            .await
            .unwrap();
        let written = fs::read_to_string(home.join("step.out")).unwrap();
        assert_policy(&written);
    }
}
