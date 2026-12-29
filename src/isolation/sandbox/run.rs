use std::collections::{HashMap, HashSet};
use std::path::Path;

use tokio::task::spawn_blocking;
use tokio::time;

use super::guest::{opener_script, project_scripts, project_setup, run_setup, run_to_end};
use super::*;
use crate::isolation::{
    SandboxBind, SandboxMount, admit, cache_project_of, install_script, release, with_port_relay,
};

use crate::{
    config::Config,
    project::{GitIdentity, Project},
};

use std::path::PathBuf;

use super::{
    CredentialSandbox, EnvironmentProgressSink, IsolationEngine, IsolationError, LayerImage,
    PORT_RELAY_GUEST_PORT,
};

pub async fn ensure_project(
    engine: &impl IsolationEngine,
    config: &Config,
    project: Project,
    recipes: Vec<ProfileRecipe>,
    progress: &dyn EnvironmentProgressSink,
) -> Result<LayerImage, IsolationError> {
    let mut plan = SandboxPlan::compose(config, project, recipes)?;
    plan.initialize(config)?;
    let view = plan.layer_view();
    engine.ensure_base(plan.layers, view, progress).await
}

pub(crate) async fn stop_work(
    engine: &impl IsolationEngine,
    id: String,
) -> Result<(), IsolationError> {
    let _ = run_to_end(
        engine,
        id.clone(),
        "kill -TERM -1 2>/dev/null || true".to_owned(),
    )
    .await;
    time::sleep(Duration::from_secs(2)).await;
    Ok(())
}

pub(crate) async fn credential_shell(
    engine: &impl IsolationEngine,
    config: &Config,
    sandbox: CredentialSandbox,
    profile: &str,
    progress: &dyn EnvironmentProgressSink,
) -> Result<String, IsolationError> {
    let CredentialSandbox {
        id,
        recipes,
        layer_image,
        vsock,
        sign_in_copy: _,
    } = sandbox;
    let command = recipes
        .iter()
        .find(|recipe| recipe.profile == profile)
        .map(|recipe| recipe.sign_in_command.command())
        .ok_or_else(|| IsolationError::new(format!("no recipe for the {profile} profile")))?;
    let mut plan = SandboxPlan::compose(config, Project::profile_build(), recipes)?;
    let relay = vsock
        .iter()
        .any(|route| route.guest_port == PORT_RELAY_GUEST_PORT);
    plan.options.vsock = vsock;
    create(
        engine,
        config,
        id,
        plan,
        SandboxKind::Shell,
        layer_image.map(SandboxOrigin::LayerImage),
        progress,
    )
    .await?;
    if !relay {
        return Ok(command.to_owned());
    }
    Ok(with_port_relay(command))
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum HarnessRun {
    Exited(i32),
    CouldNotRun,
}

pub(crate) async fn renew_sign_in(
    engine: &impl IsolationEngine,
    sandbox: CredentialSandbox,
    command: String,
    take_back: Vec<(String, PathBuf)>,
    progress: &dyn EnvironmentProgressSink,
) -> Result<HarnessRun, IsolationError> {
    let id = sandbox.id.clone();
    let profile = sandbox
        .recipes
        .first()
        .map(|recipe| recipe.profile.to_owned())
        .ok_or_else(|| IsolationError::new("a renewal needs a profile recipe".to_owned()))?;
    engine.credential_shell(sandbox, &profile, progress).await?;
    let used = match run_to_end(engine, id.clone(), command).await {
        Ok((status, _)) => HarnessRun::Exited(status),
        Err(error) => {
            tracing::warn!(%id, %error, "the harness could not be used to renew its sign-in");
            HarnessRun::CouldNotRun
        }
    };
    // A provider that mounts this machine's profile has already written the renewal
    // through it; collecting the file back would open the file it is copying from as
    // the file it copies to. Only a provider that keeps its own copy needs the files
    // carried out.
    if !engine.shares_host_paths() {
        for (guest, host) in take_back {
            if let Err(error) = engine.collect_file(id.clone(), guest, host.clone()).await {
                tracing::warn!(%error, path = %host.display(), "a sign-in file did not come back out");
            }
        }
    }
    engine.remove(id).await?;
    Ok(used)
}

pub(crate) async fn watcher(
    engine: &impl IsolationEngine,
    config: &Config,
    id: String,
    project: Project,
    recipes: Vec<ProfileRecipe>,
    progress: &dyn EnvironmentProgressSink,
) -> Result<(), IsolationError> {
    let plan = SandboxPlan::compose(config, project, recipes)?;
    // This sandbox runs a provider's read command and nothing else, so it is
    // sized for one command rather than for an agent.
    create(engine, config, id, plan, SandboxKind::Shell, None, progress).await
}

pub(crate) async fn create(
    engine: &impl IsolationEngine,
    config: &Config,
    id: String,
    mut plan: SandboxPlan,
    kind: SandboxKind,
    origin: Option<SandboxOrigin>,
    progress: &dyn EnvironmentProgressSink,
) -> Result<(), IsolationError> {
    // A backend that cannot hold a writable cache mount to the budget is given none:
    // the project's cache paths fall inside the sandbox's own disposable tree, cold
    // rather than a shared cache that could grow unbounded.
    if !engine.mounts_project_caches() {
        drop_persistent_cache_mounts(&mut plan, config);
    }
    // The sandbox's own files include the mounts it will see, and one of those can be a
    // filesystem this machine answers for over the link: a write to it is a network call
    // that needs this runtime to be free, so it cannot be made from the runtime's thread.
    // The mounts' incremental allowance is admitted against the absolute budget in the
    // same blocking step, before any directory the sandbox mounts is prepared: the
    // runtime would otherwise spend that allowance afresh every turn. A sandbox with no
    // cache mounts nothing to admit.
    let admit_caches = !plan.options.caches.is_empty();
    let active = admit_caches
        .then(|| engine.mounted_cache_projects())
        .flatten();
    let sandbox_id = id.clone();
    let prepared = config.clone();
    let mut prepared_plan = plan;
    plan = spawn_blocking(move || {
        if admit_caches {
            admit_plan_caches(&mut prepared_plan, &sandbox_id, &prepared, active.as_ref());
        }
        if let Err(error) = prepared_plan.initialize(&prepared) {
            if admit_caches {
                release(&sandbox_id);
            }
            return Err(error);
        }
        Ok::<_, IsolationError>(prepared_plan)
    })
    .await
    .map_err(|error| IsolationError::new(error.to_string()))??;
    tracing::info!(sandbox = %id, "the sandbox's directories are prepared");
    let is_resume = matches!(
        origin,
        Some(SandboxOrigin::Capsule(_) | SandboxOrigin::AwaitedCapsule)
    );
    let path = match origin {
        Some(SandboxOrigin::Capsule(path)) => path,
        Some(SandboxOrigin::LayerImage(path)) => path,
        Some(SandboxOrigin::AwaitedCapsule) | None => {
            let view = plan.layer_view();
            tracing::info!(sandbox = %id, "ensuring the installs layer");
            let base = match engine.ensure_base(plan.layers, view, progress).await {
                Ok(base) => base,
                Err(error) => {
                    if admit_caches {
                        release(&id);
                    }
                    return Err(error);
                }
            };
            tracing::info!(sandbox = %id, "the installs layer is there");
            base.path.to_string_lossy().into_owned()
        }
    };
    let relay = plan
        .options
        .vsock
        .iter()
        .any(|route| route.guest_port == PORT_RELAY_GUEST_PORT);
    plan.options.restore_from = Some(path);
    // The task-local binds travel with the sandbox's options, so a provider whose
    // commands each run in a fresh mount namespace can re-apply them: the setup
    // command runs once and its mounts are gone by the agent's first command. They
    // are kept out of `mounts` because their source is a guest path, not a host one.
    let state_root = kind.state_root();
    let mut local_mounts = String::new();
    for (source, target) in plan.local_mounts {
        let source = Path::new(state_root).join(source);
        plan.options.binds.push(SandboxBind {
            source: source.to_string_lossy().into_owned(),
            target: target.clone(),
        });
        let source = shell_quote(&source.to_string_lossy());
        let target = shell_quote(&target);
        local_mounts.push_str(&format!(
            "mkdir -p {source} {target}\nmount --bind {source} {target}\n"
        ));
    }
    tracing::info!(sandbox = %id, "opening the sandbox");
    if let Err(error) = engine.create(id.clone(), plan.options, kind).await {
        if admit_caches {
            release(&id);
        }
        return Err(error);
    }
    tracing::info!(sandbox = %id, "the sandbox is open");
    // Nobody is here to answer anything: a closed stdin ends a prompt at once instead of
    // letting it wait out the setup's patience.
    let mut command = String::from("set -eu\nexec < /dev/null\nexport CI=true\n");
    command.push_str(&opener_script());
    if relay {
        command.push_str(&install_script());
    }
    command.push_str(&local_mounts);
    command.push_str(&project_commands(&plan.project, kind, is_resume)?);
    tracing::info!(sandbox = %id, "setting up the sandbox's mounts and project");
    if let Err(error) = run_setup(engine, id.clone(), command).await {
        if let Err(cleanup_error) = engine.remove(id).await {
            tracing::warn!(%cleanup_error, "could not remove sandbox after its directory setup failed");
        }
        return Err(error);
    }
    Ok(())
}

fn drop_persistent_cache_mounts(plan: &mut SandboxPlan, config: &Config) {
    plan.options
        .mounts
        .retain(|mount| cache_project_of(config, &mount.host_path).is_none());
    plan.managed_files
        .retain(|(path, _)| cache_project_of(config, path).is_none());
    // A cache's note is overmounted from the file dropped above.
    plan.read_only_files
        .retain(|mount| cache_project_of(config, &mount.host_path).is_none());
    plan.options.caches.clear();
}

fn admit_plan_caches(
    plan: &mut SandboxPlan,
    sandbox: &str,
    config: &Config,
    active: Option<&HashSet<String>>,
) {
    let mut by_project: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, mount) in plan.options.mounts.iter().enumerate() {
        if let Some(project) = cache_project_of(config, &mount.host_path) {
            by_project.entry(project).or_default().push(index);
        }
    }
    for (project, indices) in by_project {
        let root = config.project_cache_dir(&project);
        let per_mount = admit(sandbox, &project, &root, indices.len(), config, active);
        let quota_mib = u32::try_from(per_mount / (1024 * 1024)).unwrap_or(u32::MAX);
        for index in indices {
            apply_cache_quota(&mut plan.options.mounts[index], quota_mib);
        }
    }
}

fn apply_cache_quota(mount: &mut SandboxMount, quota_mib: u32) {
    mount.quota_mib = quota_mib;
    if quota_mib == 0 {
        mount.readonly = true;
    }
}

fn project_commands(
    project: &Project,
    kind: SandboxKind,
    is_resume: bool,
) -> Result<String, IsolationError> {
    if kind != SandboxKind::Task || is_resume {
        return Ok(String::new());
    }
    Ok(project_scripts(project)? + &project_setup(project)?)
}

pub(crate) fn add_git_identity_env(
    environment: &mut Vec<(String, String)>,
    git_identity: &GitIdentity,
) {
    let name = git_identity.name.trim();
    let email = git_identity.email.trim();
    if name.is_empty() || email.is_empty() {
        return;
    }
    for variable in ["GIT_AUTHOR_NAME", "GIT_COMMITTER_NAME"] {
        environment.push((variable.to_owned(), name.to_owned()));
    }
    for variable in ["GIT_AUTHOR_EMAIL", "GIT_COMMITTER_EMAIL"] {
        environment.push((variable.to_owned(), email.to_owned()));
    }
    let mut pairs = vec![("user.name", name), ("user.email", email)];
    if let Some(key) = git_identity
        .signing_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
    {
        pairs.push(("user.signingkey", key));
        pairs.push(("commit.gpgsign", "true"));
    } else {
        // A project that names its own git identity and no key does not inherit the
        // credential's signing setting by accident.
        pairs.push(("commit.gpgsign", "false"));
    }
    // Profiles contribute Git settings first; project settings append to that same list.
    let count = environment
        .iter_mut()
        .find(|(name, _)| name == "GIT_CONFIG_COUNT");
    let offset = if let Some((_, value)) = count {
        let offset: usize = value
            .parse()
            .expect("profile Git configuration count must be valid");
        *value = (offset + pairs.len()).to_string();
        offset
    } else {
        environment.push(("GIT_CONFIG_COUNT".to_owned(), pairs.len().to_string()));
        0
    };
    for (index, (key, value)) in pairs.into_iter().enumerate() {
        environment.push((format!("GIT_CONFIG_KEY_{}", offset + index), key.to_owned()));
        environment.push((
            format!("GIT_CONFIG_VALUE_{}", offset + index),
            value.to_owned(),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit;

    #[test]
    fn a_plan_without_its_project_caches_still_prepares() {
        let temp = tempfile::tempdir().unwrap();
        let config = testkit::config(temp.path());
        let mut project = Project::profile_build();
        project.caches = vec!["~/.cache/pnpm".to_owned()];
        let mut plan = SandboxPlan::compose(&config, project, Vec::new()).unwrap();

        drop_persistent_cache_mounts(&mut plan, &config);

        plan.initialize(&config).unwrap();
        assert!(plan.options.mounts.is_empty());
    }

    #[test]
    fn a_zero_grant_mount_is_read_only() {
        let mut mount = SandboxMount {
            host_path: PathBuf::from("/tmp/cache"),
            guest_path: "/root/target".to_owned(),
            readonly: false,
            noexec: false,
            quota_mib: 50 * 1024,
        };
        apply_cache_quota(&mut mount, 0);
        assert!(mount.readonly);
        assert_eq!(mount.quota_mib, 0);

        let mut live = SandboxMount {
            host_path: PathBuf::from("/tmp/cache"),
            guest_path: "/root/target".to_owned(),
            readonly: false,
            noexec: false,
            quota_mib: 0,
        };
        apply_cache_quota(&mut live, 1024);
        assert!(!live.readonly);
        assert_eq!(live.quota_mib, 1024);
    }
}
