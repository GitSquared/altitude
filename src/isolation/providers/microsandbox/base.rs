use std::time::{Duration, Instant};

use microsandbox::sandbox::PullPolicy;
use tokio::time;

use crate::isolation::{
    BaseSandboxRecipe, CommandEvent, EnvironmentProgress, EnvironmentProgressSink, IsolationEngine,
    IsolationError, LayerImage, PackageInstallSink, SandboxOptions, SetupStep,
};

use super::image_store::{LayerImageStore, artifact_name, build_namespace, now_ms};
use super::packages::Packages;
use super::{MicrosandboxIsolation, output_tail};
use microsandbox::snapshot::Snapshot;

// The official Node image rather than a bare distribution, so Node 22 and npm come
// prebuilt rather than from a third-party repository. Its slim variant: the full one
// is about 380 MB to download, mostly development headers and version-control tools
// no task was promised (PostgreSQL, MySQL, ImageMagick, Mercurial, Subversion), where
// this is about 76 MB and everything a task may rely on is in the list below.
pub(super) const BASE_IMAGE: &str = "node:22-bookworm-slim";

// What a task may rely on in the workspace, and what the environment reports; apt
// installs whichever the image does not already carry. gcc is the C compiler; clang
// is not here, because it brings LLVM (about 220 MB unpacked) for the few builds that
// need libclang, and a project that does installs it in its own setup command. Node and npm come from the image
// rather than a distribution package, so they are not in this list and the
// description asks them for their versions separately. `gh` is here because the
// GitHub profile used to install its own tools, which a setup step on a worker host
// cannot do: there the sandbox is an ordinary account and `/usr` is the machine's.
const WORKSPACE_PACKAGES: &[&str] = &[
    "bash",
    "ca-certificates",
    "curl",
    "git",
    "gh",
    "openssh-client",
    "gnupg",
    "python3",
    "python3-pip",
    "jq",
    "coreutils",
    "findutils",
    "sed",
    "grep",
    "ripgrep",
    "libgcc-s1",
    "libstdc++6",
    "build-essential",
    "pkg-config",
    "libssl-dev",
    "cmake",
    "perl",
    // A headless browser, so an agent can look at the pages it changes. With
    // libatk-bridge, its libraries are all a browser Playwright downloads needs too, and
    // the fonts are what either renders text with.
    "chromium-headless-shell",
    "libatk-bridge2.0-0",
    "fonts-liberation",
    "fonts-noto-color-emoji",
];

fn workspace_setup() -> String {
    format!(
        "# on {}: a different base image is a different build\n\
         set -eu\n\
         export DEBIAN_FRONTEND=noninteractive\n\
         apt-get -o Acquire::Retries=3 update\n\
         apt-get -o Acquire::Retries=3 install -y --no-install-recommends {}\n\
         npm install -g --no-fund --no-audit --no-progress \
             --fetch-retries=5 --fetch-retry-mintimeout=2000 --fetch-retry-maxtimeout=120000 \
             @tobilu/qmd@2\n\
         command -v qmd >/dev/null\n\
         mkdir -p /altitude\n\
         cat > /root/README.md <<'ALTITUDE_WORKSPACE_README'\n\
         {}ALTITUDE_WORKSPACE_README\n",
        BASE_IMAGE,
        WORKSPACE_PACKAGES.join(" "),
        include_str!("../assets/workspace.md"),
    )
}

pub(super) const PREPARATION_SANDBOX: &str = "altitude-base-image-setup";

// A build step installs toolchains — rustup, apt, a package manager — so this is
// generous on purpose. It is not there to keep a slow build short; it is there so
// a step that will never return is a failure with its output attached rather than
// a machine that says it is installing tools forever.
const BUILD_STEP_TIMEOUT: Duration = Duration::from_secs(30 * 60);

// A build sandbox is named for its composition and ends here, so a name with this
// ending is a build that was in progress and cannot be one that is still going.
pub(super) const SETUP_SUFFIX: &str = "-setup";

fn description_command() -> String {
    // Asked package by package, because the list is the answer: scanning every
    // installed package would include the image's plumbing, and matching names
    // with a regex would lose ones like `libstdc++6`. Node and npm are not
    // distribution packages here, so they answer for themselves.
    format!(
        "printf 'os\\t%s\\n' \"$(. /etc/os-release && printf '%s %s' \"$NAME\" \"$VERSION_ID\")\"\nprintf 'packages\\t%s\\n' \"$(for package in {}; do version=$(dpkg-query -W -f='${{Version}}' \"$package\" 2>/dev/null) || continue; [ -n \"$version\" ] || continue; printf '%s-%s\\n' \"$package\" \"$version\"; done | tr '\\n' ' ')\"\nprintf 'node\\t%s\\n' \"$(node --version 2>/dev/null | sed 's/^v//')\"\nprintf 'npm\\t%s\\n' \"$(npm --version 2>/dev/null)\"\n",
        WORKSPACE_PACKAGES.join(" "),
    )
}

impl MicrosandboxIsolation {
    pub(super) async fn ensure_workspace(
        &self,
        installs: Option<&dyn PackageInstallSink>,
    ) -> Result<LayerImage, IsolationError> {
        self.ensure_image(
            BaseSandboxRecipe::new(
                "workspace",
                self.config.workspace_images_dir(),
                Duration::from_secs(72 * 60 * 60),
                vec![SetupStep::new("preparing base packages", workspace_setup())],
            ),
            None,
            None,
            installs,
        )
        .await
    }

    pub(super) async fn ensure_image(
        &self,
        recipe: BaseSandboxRecipe,
        parent: Option<LayerImage>,
        progress: Option<&dyn EnvironmentProgressSink>,
        installs: Option<&dyn PackageInstallSink>,
    ) -> Result<LayerImage, IsolationError> {
        let store = LayerImageStore::new(&recipe);
        let current = store.current()?;
        // A cached child must be rebuilt when its workspace base is newer.
        let parent_refreshed = parent.as_ref().is_some_and(|parent| {
            current
                .as_ref()
                .is_some_and(|current| parent.created_at_ms > current.created_at_ms)
        });
        if !parent_refreshed && !store.needs_refresh(current.as_ref(), &recipe.setup_command()) {
            return Ok(current.expect("a layer image was present"));
        }

        let steps: Vec<&SetupStep> = recipe
            .steps
            .iter()
            .filter(|step| !step.command.trim().is_empty())
            .collect();
        let sandbox_id = format!(
            "altitude-{}-{}{SETUP_SUFFIX}",
            build_namespace(&recipe.images_dir),
            artifact_name(&recipe.name)
        );
        let created_at_ms = now_ms();
        let began = Instant::now();
        tracing::info!(environment = %recipe.name, steps = steps.len(), "building environment");
        self.remove_leftover(&sandbox_id).await;
        let mut options =
            SandboxOptions::isolated(parent.map(|image| image.path.to_string_lossy().into_owned()));
        options.network_enabled = true;
        // An environment build is a sandbox like any other, so it takes the same
        // ceiling: it runs apt and a package manager, which is exactly the work
        // that wants the room.
        let ceiling = self.sandbox_room().offered;
        self.create_sandbox(sandbox_id.clone(), options, ceiling, PullPolicy::Always)
            .await?;
        let result = async {
            for (completed, step) in steps.iter().enumerate() {
                if let Some(progress) = progress {
                    progress.report(EnvironmentProgress {
                        label: step.label.clone(),
                        completed,
                        total: steps.len(),
                    });
                }
                self.run_setup_step(&sandbox_id, step, installs).await?;
            }
            // Asked while the sandbox is still running, and before the image
            // is taken, because it can only be asked of a live machine.
            let (os_release, packages) = self.describe_image(&sandbox_id).await;
            let path = self
                .stage_capsule(
                    sandbox_id.clone(),
                    format!("base-{created_at_ms}"),
                    recipe.images_dir.clone(),
                )
                .await?;
            let image = LayerImage {
                path,
                created_at_ms,
                os_release,
                packages,
                setup_command: recipe.setup_command(),
            };
            store.publish(&image)?;
            // The image is durable now, so the build sandbox is released. A failure to
            // release costs the room it holds and nothing else, and must not fail a build
            // whose artifact is already stored.
            if let Err(error) = self.remove(sandbox_id.clone()).await {
                tracing::warn!(environment = %recipe.name, %error, "could not remove a built environment's sandbox");
            }
            for stale_image in store.stale_images().await? {
                tracing::debug!(image = %stale_image.display(), "removing a stale layer image");
                if let Err(error) = Snapshot::remove(&stale_image.to_string_lossy(), true).await {
                    tracing::warn!(%error, "could not remove a stale layer image");
                }
            }
            Ok(image)
        }
        .await;
        if let Err(error) = &result {
            tracing::warn!(environment = %recipe.name, error = %error, "environment base sandbox setup failed");
            if let Err(remove_error) = self.remove(sandbox_id).await {
                tracing::warn!(environment = %recipe.name, error = %remove_error, "could not remove failed environment setup sandbox");
            }
        }
        let image = result?;
        tracing::info!(
            environment = %recipe.name,
            elapsed_s = began.elapsed().as_secs(),
            image = %image.path.display(),
            "environment built"
        );
        Ok(image)
    }

    pub(super) async fn run_setup_step(
        &self,
        sandbox_id: &str,
        step: &SetupStep,
        installs: Option<&dyn PackageInstallSink>,
    ) -> Result<(), IsolationError> {
        let mut output = String::new();
        let mut packages = Packages::default();
        let streamed = async {
            self.stream_to_end(sandbox_id, &step.command, |chunk| {
                output.push_str(chunk);
                let Some(installs) = installs else { return };
                if let Some(install) = packages.observe(chunk) {
                    installs.installing(install);
                }
            })
            .await
        };
        let status = match time::timeout(BUILD_STEP_TIMEOUT, streamed).await {
            Ok(Ok(status)) => status,
            Ok(Err(error)) => {
                return Err(IsolationError::new(format!("{}: {error}", step.label)));
            }
            Err(_) => {
                return Err(IsolationError::new(format!(
                    "{} did not finish within {} minutes: {}",
                    step.label,
                    BUILD_STEP_TIMEOUT.as_secs() / 60,
                    output_tail(&output)
                )));
            }
        };
        match status {
            0 => Ok(()),
            code => Err(IsolationError::new(format!(
                "{} exited with code {code}: {}",
                step.label,
                output_tail(&output)
            ))),
        }
    }

    pub(super) async fn run_to_end(
        &self,
        sandbox_id: &str,
        command: &str,
    ) -> Result<(i32, String), IsolationError> {
        let mut output = String::new();
        let status = self
            .stream_to_end(sandbox_id, command, |chunk| output.push_str(chunk))
            .await?;
        Ok((status, output))
    }

    async fn stream_to_end(
        &self,
        sandbox_id: &str,
        command: &str,
        mut on_output: impl FnMut(&str),
    ) -> Result<i32, IsolationError> {
        // Every command here is one-shot: nothing writes its stdin, so a step that
        // asks a question waits on a pipe that will never be written — corepack's
        // A step has no one to answer it: closed stdin turns any prompt into the end of
        // the file the command already has to handle.
        let mut running = self
            .run_command(
                sandbox_id.to_owned(),
                format!("set -eu\nexec < /dev/null\nexport CI=true\n{command}"),
            )
            .await?;
        loop {
            let Some(event) = running.events.recv().await else {
                return Err(IsolationError::new(
                    "a command stopped without an exit status",
                ));
            };
            match event {
                CommandEvent::Output { bytes, .. } => on_output(&String::from_utf8_lossy(&bytes)),
                CommandEvent::Exited(status) => return Ok(status),
                CommandEvent::Failed(error) => return Err(IsolationError::new(error)),
            }
        }
    }

    pub(super) async fn describe_image(&self, sandbox_id: &str) -> (String, String) {
        let unreadable = || {
            tracing::warn!("the sandbox would not describe itself");
            (String::new(), String::new())
        };
        let command = description_command();
        let Ok((0, output)) = self.run_to_end(sandbox_id, &command).await else {
            return unreadable();
        };
        let mut os = String::new();
        let mut packages = String::new();
        let mut node = String::new();
        let mut npm = String::new();
        for line in output.lines() {
            match line.split_once('\t') {
                Some(("os", value)) => os = value.trim().to_owned(),
                Some(("packages", value)) => packages = value.trim().to_owned(),
                Some(("node", value)) => node = value.trim().to_owned(),
                Some(("npm", value)) => npm = value.trim().to_owned(),
                _ => {}
            }
        }
        for (name, version) in [("node", node), ("npm", npm)] {
            if !version.is_empty() {
                if !packages.is_empty() {
                    packages.push(' ');
                }
                packages.push_str(&format!("{name}-{version}"));
            }
        }
        if os.is_empty() && packages.is_empty() {
            return unreadable();
        }
        (os, packages)
    }
}
