use std::{collections::HashSet, future::Future, path::PathBuf};

use tokio::sync::watch;

use crate::{
    isolation::{
        BaseSandboxRecipe, CredentialSandbox, EnvironmentDescription, EnvironmentProgressSink,
        FileTally, FileTransferSink, IsolationEngine, IsolationError, IsolationStatus, LayerImage,
        LayerView, MicrosandboxIsolation, Pressure, ProfileRecipe, RunningCommand, SandboxKind,
        SandboxLiveness, SandboxOptions, SandboxRoom, TaskCapsule, VsockRoute,
    },
    project::Project,
};

use super::workers_isolation::WorkersIsolation;

// The isolation engine a remote serves with: its own microVMs, or the disposable
// hosts it provisions across a network. One enum so `OwnTasks` and the task runner
// do not have to be generic; every method hands the call to the chosen engine.
#[derive(Clone)]
pub(crate) enum ServeIsolation {
    Microsandbox(MicrosandboxIsolation),
    Workers(WorkersIsolation),
}

// An `async fn` in the impl cannot carry the trait's `+ Send`, so the bodies stay
// `impl Future` returning one `async move` per method.
#[allow(clippy::manual_async_fn)]
impl IsolationEngine for ServeIsolation {
    fn pressure(&self) -> Option<Pressure> {
        match self {
            Self::Microsandbox(engine) => engine.pressure(),
            Self::Workers(engine) => engine.pressure(),
        }
    }

    fn observe_pressure(&self) -> Option<Pressure> {
        match self {
            Self::Microsandbox(engine) => engine.observe_pressure(),
            Self::Workers(engine) => engine.observe_pressure(),
        }
    }

    fn sandbox_room(&self) -> SandboxRoom {
        match self {
            Self::Microsandbox(engine) => engine.sandbox_room(),
            Self::Workers(engine) => engine.sandbox_room(),
        }
    }

    fn start_landings(&self) -> usize {
        match self {
            Self::Microsandbox(engine) => engine.start_landings(),
            Self::Workers(engine) => engine.start_landings(),
        }
    }

    fn project_memory_dir(&self, project_id: &str) -> PathBuf {
        match self {
            Self::Microsandbox(engine) => engine.project_memory_dir(project_id),
            Self::Workers(engine) => engine.project_memory_dir(project_id),
        }
    }

    fn mounted_cache_projects(&self) -> Option<HashSet<String>> {
        match self {
            Self::Microsandbox(engine) => engine.mounted_cache_projects(),
            Self::Workers(engine) => engine.mounted_cache_projects(),
        }
    }

    fn mounts_project_caches(&self) -> bool {
        match self {
            Self::Microsandbox(engine) => engine.mounts_project_caches(),
            Self::Workers(engine) => engine.mounts_project_caches(),
        }
    }

    fn provision(
        &self,
        id: String,
        capsule: Option<TaskCapsule>,
        project: Project,
        recipes: Vec<ProfileRecipe>,
        vsock: Vec<VsockRoute>,
        progress: &dyn EnvironmentProgressSink,
    ) -> impl Future<Output = Result<(), IsolationError>> + Send {
        async move {
            match self {
                Self::Microsandbox(engine) => {
                    engine
                        .provision(id, capsule, project, recipes, vsock, progress)
                        .await
                }
                Self::Workers(engine) => {
                    engine
                        .provision(id, capsule, project, recipes, vsock, progress)
                        .await
                }
            }
        }
    }

    fn for_operator(&self, owner: &str) -> Result<Self, IsolationError> {
        Ok(match self {
            Self::Microsandbox(engine) => Self::Microsandbox(engine.for_operator(owner)?),
            Self::Workers(engine) => Self::Workers(engine.for_operator(owner)?),
        })
    }

    fn shares_host_paths(&self) -> bool {
        match self {
            Self::Microsandbox(engine) => engine.shares_host_paths(),
            Self::Workers(engine) => engine.shares_host_paths(),
        }
    }

    fn capsule_is_portable(&self) -> bool {
        match self {
            Self::Microsandbox(engine) => engine.capsule_is_portable(),
            Self::Workers(engine) => engine.capsule_is_portable(),
        }
    }

    fn credential_shell(
        &self,
        sandbox: CredentialSandbox,
        profile: &str,
        progress: &dyn EnvironmentProgressSink,
    ) -> impl Future<Output = Result<String, IsolationError>> + Send {
        async move {
            match self {
                Self::Microsandbox(engine) => {
                    engine.credential_shell(sandbox, profile, progress).await
                }
                Self::Workers(engine) => engine.credential_shell(sandbox, profile, progress).await,
            }
        }
    }

    fn watcher(
        &self,
        id: String,
        project: Project,
        recipes: Vec<ProfileRecipe>,
        progress: &dyn EnvironmentProgressSink,
    ) -> impl Future<Output = Result<(), IsolationError>> + Send {
        async move {
            match self {
                Self::Microsandbox(engine) => engine.watcher(id, project, recipes, progress).await,
                Self::Workers(engine) => engine.watcher(id, project, recipes, progress).await,
            }
        }
    }

    fn prepare(
        &self,
        status: &watch::Sender<IsolationStatus>,
    ) -> impl Future<Output = Result<(), IsolationError>> + Send {
        async move {
            match self {
                Self::Microsandbox(engine) => engine.prepare(status).await,
                Self::Workers(engine) => engine.prepare(status).await,
            }
        }
    }

    fn create(
        &self,
        id: String,
        options: SandboxOptions,
        kind: SandboxKind,
    ) -> impl Future<Output = Result<(), IsolationError>> + Send {
        async move {
            match self {
                Self::Microsandbox(engine) => engine.create(id, options, kind).await,
                Self::Workers(engine) => engine.create(id, options, kind).await,
            }
        }
    }

    fn ensure_project(
        &self,
        project: Project,
        recipes: Vec<ProfileRecipe>,
        progress: &dyn EnvironmentProgressSink,
    ) -> impl Future<Output = Result<LayerImage, IsolationError>> + Send {
        async move {
            match self {
                Self::Microsandbox(engine) => {
                    engine.ensure_project(project, recipes, progress).await
                }
                Self::Workers(engine) => engine.ensure_project(project, recipes, progress).await,
            }
        }
    }

    fn ensure_base(
        &self,
        layers: Vec<BaseSandboxRecipe>,
        view: LayerView,
        progress: &dyn EnvironmentProgressSink,
    ) -> impl Future<Output = Result<LayerImage, IsolationError>> + Send {
        async move {
            match self {
                Self::Microsandbox(engine) => engine.ensure_base(layers, view, progress).await,
                Self::Workers(engine) => engine.ensure_base(layers, view, progress).await,
            }
        }
    }

    fn base_description(&self) -> Option<EnvironmentDescription> {
        match self {
            Self::Microsandbox(engine) => engine.base_description(),
            Self::Workers(engine) => engine.base_description(),
        }
    }

    fn run_command(
        &self,
        id: String,
        command: String,
    ) -> impl Future<Output = Result<RunningCommand, IsolationError>> + Send {
        async move {
            match self {
                Self::Microsandbox(engine) => engine.run_command(id, command).await,
                Self::Workers(engine) => engine.run_command(id, command).await,
            }
        }
    }

    // Each variant's engine answers this: a worker from its own account's processes, a
    // microVM inside its guest.
    fn stop_work(&self, id: String) -> impl Future<Output = Result<(), IsolationError>> + Send {
        async move {
            match self {
                Self::Microsandbox(engine) => engine.stop_work(id).await,
                Self::Workers(engine) => engine.stop_work(id).await,
            }
        }
    }

    fn project_layer_image(&self, project: Project, recipes: Vec<ProfileRecipe>) -> Option<String> {
        match self {
            Self::Microsandbox(engine) => engine.project_layer_image(project, recipes),
            Self::Workers(engine) => engine.project_layer_image(project, recipes),
        }
    }

    fn remove_leftover_sandboxes(&self) -> impl Future<Output = ()> + Send {
        async move {
            match self {
                Self::Microsandbox(engine) => engine.remove_leftover_sandboxes().await,
                Self::Workers(engine) => engine.remove_leftover_sandboxes().await,
            }
        }
    }

    fn remove(&self, id: String) -> impl Future<Output = Result<(), IsolationError>> + Send {
        async move {
            match self {
                Self::Microsandbox(engine) => engine.remove(id).await,
                Self::Workers(engine) => engine.remove(id).await,
            }
        }
    }

    fn has_sandbox(&self, id: String) -> impl Future<Output = bool> + Send {
        async move {
            match self {
                Self::Microsandbox(engine) => engine.has_sandbox(id).await,
                Self::Workers(engine) => engine.has_sandbox(id).await,
            }
        }
    }

    fn sandbox_liveness(&self, id: String) -> impl Future<Output = SandboxLiveness> + Send {
        async move {
            match self {
                Self::Microsandbox(engine) => engine.sandbox_liveness(id).await,
                Self::Workers(engine) => engine.sandbox_liveness(id).await,
            }
        }
    }

    fn await_reconnect(&self, sandbox_ids: &[String]) -> impl Future<Output = ()> + Send {
        async move {
            match self {
                Self::Microsandbox(engine) => engine.await_reconnect(sandbox_ids).await,
                Self::Workers(engine) => engine.await_reconnect(sandbox_ids).await,
            }
        }
    }

    fn abandon_launch(
        &self,
        id: String,
    ) -> impl Future<Output = Result<(), IsolationError>> + Send {
        async move {
            match self {
                Self::Microsandbox(engine) => engine.abandon_launch(id).await,
                Self::Workers(engine) => engine.abandon_launch(id).await,
            }
        }
    }

    fn stage_capsule(
        &self,
        id: String,
        capsule_name: String,
        capsules_dir: PathBuf,
    ) -> impl Future<Output = Result<PathBuf, IsolationError>> + Send {
        async move {
            match self {
                Self::Microsandbox(engine) => {
                    engine.stage_capsule(id, capsule_name, capsules_dir).await
                }
                Self::Workers(engine) => engine.stage_capsule(id, capsule_name, capsules_dir).await,
            }
        }
    }

    fn remove_capsule(
        &self,
        path: PathBuf,
    ) -> impl Future<Output = Result<(), IsolationError>> + Send {
        async move {
            match self {
                Self::Microsandbox(engine) => engine.remove_capsule(path).await,
                Self::Workers(engine) => engine.remove_capsule(path).await,
            }
        }
    }

    fn guest_regular_file_exists(
        &self,
        id: String,
        path: String,
    ) -> impl Future<Output = Result<bool, IsolationError>> + Send {
        async move {
            match self {
                Self::Microsandbox(engine) => engine.guest_regular_file_exists(id, path).await,
                Self::Workers(engine) => engine.guest_regular_file_exists(id, path).await,
            }
        }
    }

    fn collect_files(
        &self,
        id: String,
        root: String,
        excluded: Vec<String>,
        destination: PathBuf,
        progress: &dyn FileTransferSink,
    ) -> impl Future<Output = Result<FileTally, IsolationError>> + Send {
        async move {
            match self {
                Self::Microsandbox(engine) => {
                    engine
                        .collect_files(id, root, excluded, destination, progress)
                        .await
                }
                Self::Workers(engine) => {
                    engine
                        .collect_files(id, root, excluded, destination, progress)
                        .await
                }
            }
        }
    }

    fn collect_file(
        &self,
        id: String,
        guest_path: String,
        host_path: PathBuf,
    ) -> impl Future<Output = Result<u64, IsolationError>> + Send {
        async move {
            match self {
                Self::Microsandbox(engine) => engine.collect_file(id, guest_path, host_path).await,
                Self::Workers(engine) => engine.collect_file(id, guest_path, host_path).await,
            }
        }
    }

    fn deliver_file(
        &self,
        id: String,
        host_path: PathBuf,
        guest_path: String,
    ) -> impl Future<Output = Result<(), IsolationError>> + Send {
        async move {
            match self {
                Self::Microsandbox(engine) => engine.deliver_file(id, host_path, guest_path).await,
                Self::Workers(engine) => engine.deliver_file(id, host_path, guest_path).await,
            }
        }
    }

    fn deliver_files(
        &self,
        id: String,
        source: PathBuf,
        root: String,
        progress: &dyn FileTransferSink,
    ) -> impl Future<Output = Result<FileTally, IsolationError>> + Send {
        async move {
            match self {
                Self::Microsandbox(engine) => {
                    engine.deliver_files(id, source, root, progress).await
                }
                Self::Workers(engine) => engine.deliver_files(id, source, root, progress).await,
            }
        }
    }
}
