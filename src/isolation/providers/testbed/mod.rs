use std::{
    cmp::Reverse,
    collections::HashSet,
    env, fs, io,
    os::unix::fs::PermissionsExt,
    path::{Component, Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
};

use serde::{Deserialize, Serialize};
use tar::{Archive, Builder};
// `tokio`'s, not `std`'s, because it is held across running a step.
use tokio::sync::Mutex as LayerBuild;

use crate::task::picture;
use crate::{
    config::Config,
    isolation::{
        BaseSandboxRecipe, EnvironmentProgress, EnvironmentProgressSink, IsolationError,
        LAYER_MARKER, LayerImage, LayerView, SetupStep, capacity::HostPressure, private_directory,
    },
};

mod engine;
mod files;
mod machine;

// The sandbox directory a layer's steps run in: the view, without a task in it.
const LAYER_SANDBOX: &str = "layer";

// The directories every sandbox is given over the machine rather than from its own
// disk. A command resolves paths against these, so the same absolute path means the
// machine's file here and now.
const SYSTEM_ROOTS: [&str; 6] = ["/usr", "/etc", "/dev", "/sys", "/proc", "/run"];

// A weaker isolation primitive for running altitude inside one of its own sandboxes,
// where a nested microVM has no `/dev/kvm` to boot against. Each sandbox is a
// directory used as a `chroot` root, and every command runs in a private user and
// mount namespace that binds the machine's system trees and the plan's mounts over
// it. It is not a boundary: a testbed task shares the machine's `/usr`, and its
// home is the account's own, which it can write. That is the point — the machine is
// already a disposable sandbox, and none of it needs root.
#[derive(Clone)]
pub struct TestbedIsolation {
    config: Config,
    // The account's home, which stands in for the guest's `/root`: on a disposable
    // host the agent's home is the worker account's, so it can write it without root.
    home: PathBuf,
    // Shared rather than per view, like the microVM provider's: how much this
    // machine can take is the same answer for every operator on it.
    host_pressure: Arc<Mutex<HostPressure>>,
    // A layer's steps run in a sandbox directory of their own, so two layers
    // building at once would share one view and each see the other's work.
    layer_build: Arc<LayerBuild<()>>,
    // Whether the machine is a disposable worker's own: only then is the account's home
    // the workspace's, rather than a person's.
    is_worker_host: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct MountRecord {
    pub host_path: PathBuf,
    pub guest_path: String,
    pub readonly: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct SandboxRecord {
    pub mounts: Vec<MountRecord>,
    pub env_vars: Vec<(String, String)>,
    // The guest paths of the mounts that are project caches, which a checkpoint carries
    // under their own keys because their contents live outside the sandbox's tree.
    pub caches: Vec<String>,
    // The project's checkout, relative to the home, which a checkpoint carries as its own
    // section. Set once the sandbox is provisioned; a project without a repository has none.
    #[serde(default)]
    pub checkout: Option<String>,
}

impl TestbedIsolation {
    pub fn new(config: &Config) -> Self {
        Self {
            config: config.clone(),
            home: env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/root")),
            host_pressure: Arc::new(Mutex::new(HostPressure::new(&config.isolation_data_dir()))),
            layer_build: Arc::new(LayerBuild::new(())),
            is_worker_host: false,
        }
    }

    pub fn into_worker_host(mut self) -> Self {
        self.is_worker_host = true;
        self
    }

    fn sandboxes_dir(&self) -> PathBuf {
        self.config.isolation_data_dir().join("testbed")
    }

    fn sandbox_dir(&self, id: &str) -> PathBuf {
        self.sandboxes_dir().join(id)
    }

    pub(super) fn sandbox_root(&self, id: &str) -> PathBuf {
        self.sandbox_dir(id).join("root")
    }

    fn record_path(&self, id: &str) -> PathBuf {
        self.sandbox_dir(id).join("sandbox.json")
    }

    fn write_record(&self, id: &str, record: &SandboxRecord) -> Result<(), IsolationError> {
        let encoded =
            serde_json::to_vec(record).map_err(|error| IsolationError::new(error.to_string()))?;
        fs::write(self.record_path(id), encoded)
            .map_err(|error| IsolationError::new(error.to_string()))
    }

    pub(super) fn read_record(&self, id: &str) -> Result<SandboxRecord, IsolationError> {
        let path = self.record_path(id);
        let text = fs::read(&path).map_err(|error| {
            IsolationError::missing_sandbox(format!(
                "this testbed sandbox has no record at {}: {error}",
                path.display()
            ))
        })?;
        serde_json::from_slice(&text).map_err(|error| IsolationError::new(error.to_string()))
    }

    pub(super) fn exists(&self, id: &str) -> bool {
        self.sandbox_root(id).is_dir()
    }

    // Where a guest path is on the machine. A mount wins if it names the path or a
    // parent of it; the system trees are the machine's own; anything else is inside
    // the sandbox's directory.
    pub(super) fn host_path(&self, id: &str, record: &SandboxRecord, guest: &str) -> PathBuf {
        let guest = guest.trim_end_matches('/');
        if let Some(mount) = record
            .mounts
            .iter()
            .filter(|mount| names(guest, &mount.guest_path))
            .max_by_key(|mount| mount.guest_path.trim_end_matches('/').len())
        {
            let base = mount.guest_path.trim_end_matches('/');
            return match guest.strip_prefix(base) {
                None | Some("") => mount.host_path.clone(),
                Some(suffix) => mount.host_path.join(suffix.trim_start_matches('/')),
            };
        }
        for root in SYSTEM_ROOTS {
            if guest == root {
                return PathBuf::from(root);
            }
            if let Some(suffix) = guest.strip_prefix(&format!("{root}/")) {
                return Path::new(root).join(suffix);
            }
        }
        // The guest's home is the account's own: on a disposable host there is no
        // separate root-owned `/root` to bind, and the agent has to be able to write.
        if guest == "/root" {
            return self.home.clone();
        }
        if let Some(suffix) = guest.strip_prefix("/root/") {
            return self.home.join(suffix);
        }
        self.sandbox_root(id).join(guest.trim_start_matches('/'))
    }

    fn host_base_image(&self) -> LayerImage {
        LayerImage {
            path: self.sandboxes_dir().join("base"),
            created_at_ms: now_ms(),
            os_release: os_release(),
            packages: String::new(),
            setup_command: String::new(),
        }
    }

    // The machine is the base, so a layer is "built" once its commands have run
    // here. The marker is written only after they have, so a build killed part-way
    // runs again.
    async fn ensure_layer(
        &self,
        layer: BaseSandboxRecipe,
        view: &LayerView,
        progress: &dyn EnvironmentProgressSink,
    ) -> Result<LayerImage, IsolationError> {
        let marker = layer.images_dir.join(LAYER_MARKER);
        if marker.is_file() {
            return Ok(Self::layer_image(marker, &layer));
        }
        private_directory(&layer.images_dir)?;
        let steps: Vec<&SetupStep> = layer
            .steps
            .iter()
            .filter(|step| !step.command.trim().is_empty())
            .collect();
        // One build at a time: the steps of two layers would share the sandbox
        // directory they run in and each see the other's work.
        {
            let _build = self.layer_build.lock().await;
            self.run_layer(view, &steps, progress).await?;
        }
        fs::write(&marker, b"built\n").map_err(|error| IsolationError::new(error.to_string()))?;
        Ok(Self::layer_image(marker, &layer))
    }

    // A layer's steps, in a sandbox directory of their own and in the view the
    // sandbox's own commands will have: a step that writes its config into $HOME has
    // to write it where the task will read it.
    async fn run_layer(
        &self,
        view: &LayerView,
        steps: &[&SetupStep],
        progress: &dyn EnvironmentProgressSink,
    ) -> Result<(), IsolationError> {
        let root = self.sandboxes_dir().join(LAYER_SANDBOX);
        machine::prepare_root(&root)?;
        let record = SandboxRecord {
            caches: Vec::new(),
            checkout: None,
            mounts: view
                .mounts
                .iter()
                .map(|mount| MountRecord {
                    host_path: mount.host_path.clone(),
                    guest_path: mount.guest_path.clone(),
                    readonly: mount.readonly,
                })
                .collect(),
            env_vars: view.env_vars.clone(),
        };
        for (completed, step) in steps.iter().enumerate() {
            tracing::info!(
                step = %step.label,
                completed,
                total = steps.len(),
                "building an installs layer"
            );
            progress.report(EnvironmentProgress {
                label: step.label.clone(),
                completed,
                total: steps.len(),
            });
            machine::run_step(&root, &record, &step.command, &self.home)
                .await
                .map_err(|error| IsolationError::new(format!("{}: {error}", step.label)))?;
        }
        if let Err(error) = fs::remove_dir_all(&root) {
            tracing::warn!(
                %error,
                path = %root.display(),
                "could not remove the layer build's sandbox directory"
            );
        }
        Ok(())
    }

    // The machine is the base, so a layer's image is the note that its steps ran:
    // there is no image altitude built, only a marker in the layer's own directory.
    fn layer_image(marker: PathBuf, layer: &BaseSandboxRecipe) -> LayerImage {
        LayerImage {
            path: marker,
            created_at_ms: now_ms(),
            os_release: os_release(),
            packages: String::new(),
            setup_command: layer.setup_command(),
        }
    }

    // A host that is about to be destroyed has no machine to come back to, so a
    // capsule is the workspace, and a resume neither clones nor runs setup. It has three
    // kinds of section: `root/`, the sandbox's own tree (task-local state, the
    // transcript); `checkout/`, the project's checkout directory; `pictures/`, the
    // pictures anywhere else in the account's home, since a turn may show one a turn
    // before it took and the rest of the home is what the installs layer builds first;
    // and `caches/<guest path>/`, the contents of each project cache mount. Credentials, memory
    // and altitude's own state are the machine's, not the workspace's, and are left out.
    // Everything is carried or the archive is not made: the caller keeps the sandbox when
    // this fails, and a checkout that is absent is a failure.
    pub(crate) fn archive_sandbox(
        &self,
        id: &str,
        destination: &Path,
    ) -> Result<(), IsolationError> {
        let home = self.workspace_home()?;
        let root = self.sandbox_root(id);
        if !root.is_dir() {
            return Err(IsolationError::missing_sandbox(format!(
                "this testbed sandbox is not on disk: {id}"
            )));
        }
        let record = self.read_record(id)?;
        // The checkout is the account's, minus what is mounted over it or is altitude's
        // own, and minus the archive being written.
        let mut skipped = self.altitude_dirs();
        skipped.push(destination.to_path_buf());
        skipped.extend(
            record
                .mounts
                .iter()
                .filter(|mount| mount.host_path.starts_with(home))
                .map(|mount| mount.host_path.clone()),
        );
        let file = fs::File::create(destination).map_err(io_error)?;
        let mut builder = Builder::new(file);
        archive_whole_tree(&mut builder, "root", &root, &[]).map_err(IsolationError::new)?;
        // A project with a repository has a checkout, and a checkpoint without it would
        // restore a workspace that lost the work, so its absence fails the archive.
        if let Some(checkout) = &record.checkout {
            let directory = home.join(checkout);
            if !fs::symlink_metadata(&directory).is_ok_and(|found| found.is_dir()) {
                return Err(IsolationError::new(format!(
                    "the project checkout is not a directory, so there is nothing to checkpoint: {}",
                    directory.display()
                )));
            }
            archive_whole_tree(&mut builder, "checkout", &directory, &skipped)
                .map_err(IsolationError::new)?;
        }
        let mut outside_checkout = skipped.clone();
        if let Some(checkout) = &record.checkout {
            outside_checkout.push(home.join(checkout));
        }
        archive_pictures(&mut builder, home, &outside_checkout).map_err(IsolationError::new)?;
        for guest in &record.caches {
            let host = self.host_path(id, &record, guest);
            archive_whole_tree(&mut builder, &format!("caches{guest}"), &host, &[])
                .map_err(IsolationError::new)?;
        }
        let file = builder.into_inner().map_err(io_error)?;
        file.sync_all().map_err(io_error)
    }

    // Each entry goes back to the destination it came from. The entry's name is not
    // trusted: it may climb out of its section, or lie beneath a directory that is a link
    // pointing elsewhere, so the destination is worked out and checked before anything is
    // written through it. `root/` and `checkout/` overlay what is there. A cache is only
    // filled where it is missing, so what the host already holds there is never
    // overwritten.
    pub(crate) fn restore_sandbox(&self, id: &str, source: &Path) -> Result<(), IsolationError> {
        let home = self.workspace_home()?;
        let root = self.sandbox_root(id);
        let record = self.read_record(id)?;
        let file = fs::File::open(source)
            .map_err(|error| IsolationError::new(format!("{}: {error}", source.display())))?;
        let mut archive = Archive::new(file);
        let mut modes: Vec<(PathBuf, u32)> = Vec::new();
        let mut undeclared: HashSet<String> = HashSet::new();
        for entry in archive.entries().map_err(io_error)? {
            let mut entry = entry.map_err(io_error)?;
            let path = entry.path().map_err(io_error)?.into_owned();
            let mut components = path.components();
            let Some(Component::Normal(section)) = components.next() else {
                return Err(IsolationError::new(format!(
                    "a checkpoint entry names no section: {}",
                    path.display()
                )));
            };
            let rest = components.as_path();
            let is_pictures = section.to_str() == Some("pictures");
            let (base, rest, overwrite) = match section.to_str() {
                Some("root") => (root.clone(), rest, true),
                Some("checkout") => {
                    let Some(checkout) = &record.checkout else {
                        return Err(IsolationError::new(
                            "a checkpoint carries a checkout, and this sandbox has none",
                        ));
                    };
                    let base = home.join(checkout);
                    // A link at the checkout's own place would redirect everything
                    // restored beneath it.
                    if fs::symlink_metadata(&base).is_ok_and(|found| found.file_type().is_symlink())
                    {
                        return Err(IsolationError::new(format!(
                            "the checkout's destination is a link: {}",
                            base.display()
                        )));
                    }
                    (base, rest, true)
                }
                Some("pictures") => (home.to_path_buf(), rest, true),
                Some("caches") => match self.cache_destination(id, &record, rest) {
                    Some((base, rest)) => (base, rest, false),
                    None => {
                        // A cache the project no longer declares has nowhere to go, and
                        // is derived data.
                        if undeclared.insert(rest.to_string_lossy().into_owned()) {
                            tracing::warn!(entry = %path.display(), "a checkpointed cache is not declared by this sandbox; leaving it out");
                        }
                        continue;
                    }
                },
                _ => {
                    return Err(IsolationError::new(format!(
                        "a checkpoint entry is in a section this host does not know: {}",
                        path.display()
                    )));
                }
            };
            // A hard link is unpacked by its link target, which `Entry::unpack` does not
            // resolve against the destination, so it could name a file outside the
            // section. `archive_whole_tree` writes files and symlinks and never one of
            // these, so refuse it before any filesystem change.
            if entry.header().entry_type().is_hard_link() {
                return Err(IsolationError::new(format!(
                    "a checkpoint entry is a hard link, which a restore does not carry: {}",
                    path.display()
                )));
            }
            // What is carried is a tree, so an entry that climbs out of it is not one.
            // The handover archive is read by the same rule.
            let climbs_out = rest.components().any(|part| {
                matches!(
                    part,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            });
            if climbs_out {
                return Err(IsolationError::new(format!(
                    "a checkpoint entry escapes its destination: {}",
                    path.display()
                )));
            }
            // The section's own directory is already there; no entry names it.
            if rest.as_os_str().is_empty() {
                continue;
            }
            // A picture is worth a resume only as much as a turn could use it: one that
            // has no place on this host, because a link or a file now stands where its
            // directory was, is dropped rather than refusing the whole workspace. The
            // section carries files only.
            if is_pictures {
                let target = base.join(rest);
                let placed = if entry.header().entry_type().is_file() {
                    ensure_parent_within(&base, &target)
                        .and_then(|()| clear_other_kind(&target, false))
                        .and_then(|()| entry.unpack(&target).map(|_| ()).map_err(io_error))
                } else {
                    Err(IsolationError::new("a picture entry is not a file"))
                };
                if let Err(error) = placed {
                    tracing::warn!(entry = %path.display(), %error, "a kept picture could not be restored; leaving it out");
                }
                continue;
            }
            let target = base.join(rest);
            ensure_parent_within(&base, &target)?;
            let is_directory = entry.header().entry_type().is_dir();
            let existing = fs::symlink_metadata(&target).ok();
            if !overwrite
                && existing
                    .as_ref()
                    .is_some_and(|found| !(is_directory && found.is_dir()))
            {
                continue;
            }
            clear_other_kind(&target, is_directory)?;
            // A directory is made, not unpacked: unpacking applies its recorded mode, and
            // a read-only one would refuse the entries restored into it next. Its mode is
            // applied once everything beneath it is in place.
            if is_directory {
                fs::create_dir_all(&target).map_err(io_error)?;
                if overwrite || existing.is_none() {
                    modes.push((target, entry.header().mode().map_err(io_error)? & 0o7777));
                }
                continue;
            }
            entry.unpack(&target).map_err(io_error)?;
        }
        modes.sort_by_key(|(path, _)| Reverse(path.components().count()));
        for (path, mode) in modes {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).map_err(io_error)?;
        }
        Ok(())
    }

    // The home is the workspace's only where the machine is a worker's own: on any other
    // machine it is a person's account, shared with every other task of the project, and
    // archiving or restoring it would read or overwrite what they work on.
    fn workspace_home(&self) -> Result<&Path, IsolationError> {
        if !self.is_worker_host {
            return Err(IsolationError::new(
                "a testbed sandbox's home is this machine's own account unless the machine is a worker, \
                 so its workspace is neither checkpointed nor restored here",
            ));
        }
        Ok(&self.home)
    }

    // altitude's own state, which is the machine's rather than any task's: its identity,
    // the sandboxes' trees, the profiles and caches mounted into them.
    fn altitude_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = vec![
            self.config.data_dir().to_path_buf(),
            self.config.cache_dir().to_path_buf(),
        ];
        let resolved: Vec<PathBuf> = dirs
            .iter()
            .filter_map(|dir| dir.canonicalize().ok())
            .collect();
        dirs.extend(resolved);
        dirs
    }

    // Which declared cache an archive path beneath `caches/` belongs to, and the rest of
    // the path inside it. The longest declared path wins.
    fn cache_destination<'a>(
        &self,
        id: &str,
        record: &SandboxRecord,
        rest: &'a Path,
    ) -> Option<(PathBuf, &'a Path)> {
        record
            .caches
            .iter()
            .filter_map(|guest| {
                let key = Path::new(guest.trim_start_matches('/'));
                let inner = rest.strip_prefix(key).ok()?;
                Some((key.components().count(), guest, inner))
            })
            .max_by_key(|(depth, _, _)| *depth)
            .map(|(_, guest, inner)| (self.host_path(id, record, guest), inner))
    }
}

// The chain of directories a restored entry lives beneath. A section's base may not
// exist yet (a cache directory on a fresh host), and an archive names a directory before
// what is in it, so each missing step is created shallowest first. A step's parent is
// canonicalized — which follows a link — and checked before anything is made, and the
// entry's parent is checked once more before it is written through, so a link the
// checkpoint carried cannot redirect a restore out of its destination.
fn ensure_parent_within(base: &Path, target: &Path) -> Result<(), IsolationError> {
    if !base.exists() {
        fs::create_dir_all(base).map_err(io_error)?;
    }
    let base = base.canonicalize().map_err(io_error)?;
    let parent = target.parent().ok_or_else(|| {
        IsolationError::new(format!(
            "a checkpoint entry has no destination to restore into: {}",
            target.display()
        ))
    })?;
    let mut missing = Vec::new();
    let mut ancestor = parent;
    while ancestor.symlink_metadata().is_err() {
        missing.push(ancestor.to_path_buf());
        ancestor = ancestor.parent().ok_or_else(|| {
            IsolationError::new(format!(
                "a checkpoint entry reaches outside its destination: {}",
                target.display()
            ))
        })?;
    }
    for directory in missing.iter().rev() {
        if let Some(parent) = directory.parent() {
            ensure_inside(&base, parent)?;
        }
        fs::create_dir(directory).map_err(io_error)?;
    }
    ensure_inside(&base, parent)
}

// Whatever is at the destination already is replaced by what the checkpoint carries:
// a file, link or directory of another kind than the entry would otherwise fail the
// unpack with `File exists`, or, for a link, be written through. A directory that meets
// a directory is kept, since its contents are restored entry by entry.
fn clear_other_kind(target: &Path, entry_is_directory: bool) -> Result<(), IsolationError> {
    let Ok(existing) = fs::symlink_metadata(target) else {
        return Ok(());
    };
    if existing.is_dir() {
        if entry_is_directory {
            return Ok(());
        }
        return fs::remove_dir_all(target).map_err(io_error);
    }
    fs::remove_file(target).map_err(io_error)
}

// Whether a path a restore is about to write through still resolves inside its
// destination. Canonicalizing follows a link, so an entry beneath one the checkpoint
// carried is refused instead of followed out of the tree.
fn ensure_inside(base: &Path, path: &Path) -> Result<(), IsolationError> {
    let resolved = path.canonicalize().map_err(io_error)?;
    if !resolved.starts_with(base) {
        return Err(IsolationError::new(format!(
            "a checkpoint entry would restore outside its destination: {}",
            path.display()
        )));
    }
    Ok(())
}

// Every entry of the tree goes into the archive, or the pack fails and says which one
// did not, except what the caller names as not part of it. Two things are not content and are left out: an entry that vanished while the
// tree was walked, which is gone from the workspace too, and a socket, pipe or device,
// which a process holds and an archive cannot carry. Anything else the account cannot
// read is workspace content that a restore would silently lose.
fn archive_whole_tree(
    builder: &mut Builder<fs::File>,
    entry: &str,
    root: &Path,
    skipped: &[PathBuf],
) -> Result<(), String> {
    // A link is archived as a link: followed, a link to a directory becomes a bare
    // directory entry and a link out of the tree copies what it points at into the
    // archive.
    builder.follow_symlinks(false);
    let mut pending = vec![(root.to_path_buf(), entry.to_owned())];
    while let Some((path, name)) = pending.pop() {
        let read = match fs::read_dir(&path) {
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(unreadable(&path, &error)),
        };
        for child in read {
            let child = match child {
                Ok(child) => child,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(unreadable(&path, &error)),
            };
            let child_name = format!("{name}/{}", child.file_name().to_string_lossy());
            let child_path = child.path();
            if skipped.iter().any(|skip| child_path.starts_with(skip)) {
                continue;
            }
            let file_type = match fs::symlink_metadata(&child_path) {
                Ok(metadata) => metadata.file_type(),
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(unreadable(&child_path, &error)),
            };
            if file_type.is_dir() {
                // The directory's own entry, so that an empty one is restored too.
                match builder.append_path_with_name(&child_path, &child_name) {
                    Ok(()) => pending.push((child_path, child_name)),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(unreadable(&child_path, &error)),
                }
            } else if file_type.is_file() || file_type.is_symlink() {
                match builder.append_path_with_name(&child_path, &child_name) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(unreadable(&child_path, &error)),
                }
            } else {
                tracing::debug!(path = %child_path.display(), "not archiving a socket, pipe or device");
            }
        }
    }
    Ok(())
}

// The pictures in the account's home, under their paths there: the formats a thread
// can carry, each no larger than a thread takes one, and no more of them in all than
// a checkpoint should grow by. Hidden directories and node_modules are not walked:
// they hold what tools installed, not what a turn made. A picture that does not fit,
// or cannot be opened, is left out and said aloud. A directory that is a link is not
// followed.
fn archive_pictures(
    builder: &mut Builder<fs::File>,
    home: &Path,
    skipped: &[PathBuf],
) -> Result<(), String> {
    const EXTENSIONS: [&str; 6] = ["png", "jpg", "jpeg", "gif", "webp", "bmp"];
    const ALL_PICTURES: u64 = 64 * 1024 * 1024;
    let mut total = 0;
    let mut left_out = 0;
    let mut pending = vec![(home.to_path_buf(), String::from("pictures"))];
    while let Some((path, name)) = pending.pop() {
        let Ok(read) = fs::read_dir(&path) else {
            continue;
        };
        for child in read.flatten() {
            let child_path = child.path();
            if skipped.iter().any(|skip| child_path.starts_with(skip)) {
                continue;
            }
            let child_name = format!("{name}/{}", child.file_name().to_string_lossy());
            let Ok(metadata) = fs::symlink_metadata(&child_path) else {
                continue;
            };
            if metadata.is_dir() {
                // What a tool installed lives in a hidden directory or a node_modules,
                // and a picture of its own carried to a fresh host would leave a
                // directory there that says the tool is installed when it is not.
                let file_name = child.file_name();
                let file_name = file_name.to_string_lossy();
                if !file_name.starts_with('.') && file_name != "node_modules" {
                    pending.push((child_path, child_name));
                }
                continue;
            }
            let is_picture = metadata.is_file()
                && child_path
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| {
                        EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
                    });
            if !is_picture {
                continue;
            }
            if metadata.len() > picture::LARGEST || total + metadata.len() > ALL_PICTURES {
                left_out += 1;
                continue;
            }
            // A file that cannot be opened fails before anything is written for it, so
            // leaving it out keeps the archive whole.
            match builder.append_path_with_name(&child_path, &child_name) {
                Ok(()) => total += metadata.len(),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                    tracing::warn!(path = %child_path.display(), %error, "a picture could not be read to keep between turns");
                }
                Err(error) => return Err(unreadable(&child_path, &error)),
            }
        }
    }
    if left_out > 0 {
        tracing::warn!(
            left_out,
            "pictures too large to keep between turns were left out"
        );
    }
    Ok(())
}

fn unreadable(path: &Path, error: &io::Error) -> String {
    format!(
        "{} cannot be archived, and an archive without it would lose it: {error}",
        path.display()
    )
}

fn io_error(error: io::Error) -> IsolationError {
    IsolationError::new(error.to_string())
}

fn names(path: &str, mount: &str) -> bool {
    let mount = mount.trim_end_matches('/');
    path == mount || path.starts_with(&format!("{mount}/"))
}

pub(super) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub(super) fn os_release() -> String {
    fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("PRETTY_NAME="))
                .map(|value| value.trim_matches('"').to_owned())
        })
        .unwrap_or_default()
}

pub(super) fn check_environment() -> Result<(), IsolationError> {
    for binary in ["/usr/bin/unshare", "/usr/sbin/chroot", "/usr/bin/mount"] {
        if !Path::new(binary).is_file() {
            return Err(IsolationError::new(format!(
                "the testbed isolation needs {binary}, which this machine does not have"
            )));
        }
    }
    match Command::new("/usr/bin/unshare")
        .args(["--user", "--map-root-user", "--mount", "true"])
        .output()
    {
        Ok(output) if output.status.success() => Ok(()),
        Ok(_) => Err(IsolationError::new(
            "the testbed isolation cannot create a user and mount namespace on this machine",
        )),
        Err(error) => Err(IsolationError::new(format!(
            "the testbed isolation could not run unshare: {error}"
        ))),
    }
}
