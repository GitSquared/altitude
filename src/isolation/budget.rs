use std::{
    collections::{HashMap, HashSet},
    env, fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, OnceLock},
    time::SystemTime,
};

use super::capacity::{DISK_FLOOR_MIB, PROJECT_CACHE_QUOTA_MIB, available_bytes};
use crate::config::{Config, is_safe_project_id};

const MIB: u64 = 1024 * 1024;

// What one project's cache may hold on this machine, whatever the sandbox's own
// incremental allowance is. That allowance is spent afresh on every turn, so without
// an absolute ceiling the same host cache grows across turns until the disk fills.
const DEFAULT_PROJECT_MIB: u64 = 24 * 1024;

// What every project's cache together may hold. It sits below the disk's own size so
// a machine that runs many projects reclaims before the last byte rather than after.
const DEFAULT_HOST_MIB: u64 = 48 * 1024;

// The one absolute budget a persistent cache is held to. The per-project ceiling
// bounds one project's growth; the host ceiling bounds all of them; the floor keeps
// the machine's own filesystem from filling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CacheBudgets {
    pub project_bytes: u64,
    pub host_bytes: u64,
    pub disk_floor_bytes: u64,
}

impl CacheBudgets {
    pub(crate) fn from_parts(project_mib: u64, host_mib: u64, disk_floor_mib: u64) -> Self {
        Self {
            project_bytes: project_mib.saturating_mul(MIB),
            host_bytes: host_mib.saturating_mul(MIB),
            disk_floor_bytes: disk_floor_mib.saturating_mul(MIB),
        }
    }

    // The environment is the one place every path can set a budget, including a
    // worker the operator spawns on a machine whose serve.toml this process never
    // reads. Absent or unreadable, the defaults above are the answer.
    pub(crate) fn from_environment() -> Self {
        let project_mib = env_u64("ALTITUDE_CACHE_PROJECT_BUDGET_MIB", DEFAULT_PROJECT_MIB);
        let host_mib = env_u64("ALTITUDE_CACHE_HOST_BUDGET_MIB", DEFAULT_HOST_MIB);
        let disk_floor_mib = env_u64("ALTITUDE_CACHE_DISK_FLOOR_MIB", DISK_FLOOR_MIB);
        Self::from_parts(project_mib, host_mib, disk_floor_mib)
    }

    // One process has one answer to "how much cache may this machine hold", set once
    // where the process starts (from serve.toml when there is one, the environment
    // otherwise) and read wherever a cache is about to be mounted. A second process
    // on the same machine is a second answer, which is what a worker is.
    pub(crate) fn install(budgets: CacheBudgets) {
        let _ = GLOBAL_BUDGETS.set(budgets);
    }

    pub(crate) fn global() -> CacheBudgets {
        *GLOBAL_BUDGETS.get_or_init(Self::from_environment)
    }

    // What one mount may add on top of what the cache already holds, never more than
    // the runtime's own incremental allowance.
    fn guest_increment(&self) -> u64 {
        u64::from(PROJECT_CACHE_QUOTA_MIB).saturating_mul(MIB)
    }
}

static GLOBAL_BUDGETS: OnceLock<CacheBudgets> = OnceLock::new();

fn env_u64(name: &str, fallback: u64) -> u64 {
    env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(fallback)
}

// One holder of a project's cache: a mounted sandbox, or a restore or upload in
// flight. `reserved_bytes` is the most it may still add beyond what the cache holds
// now, so the sum of reservations is what has to stay inside the ceilings — the
// runtime's per-mount allowance is what would otherwise be spent afresh every turn.
struct Lease {
    project: String,
    reserved_bytes: u64,
}

#[derive(Default)]
struct Ledger {
    leases: HashMap<String, Lease>,
}

impl Ledger {
    fn reserved_total(&self) -> u64 {
        self.leases.values().map(|lease| lease.reserved_bytes).sum()
    }

    fn reserved_for(&self, project: &str) -> u64 {
        self.leases
            .values()
            .filter(|lease| lease.project == project)
            .map(|lease| lease.reserved_bytes)
            .sum()
    }

    fn projects(&self) -> HashSet<String> {
        self.leases
            .values()
            .map(|lease| lease.project.clone())
            .collect()
    }
}

fn ledger() -> MutexGuard<'static, Ledger> {
    static LEDGER: OnceLock<Mutex<Ledger>> = OnceLock::new();
    LEDGER
        .get_or_init(|| Mutex::new(Ledger::default()))
        .lock()
        .expect("cache ledger poisoned")
}

// A restore or upload that must not be evicted while it runs. It is replaced by the
// mount's own lease when the sandbox opens, and released if the sandbox never does.
pub(crate) fn hold(name: &str, project: &str, reserved_bytes: u64) {
    ledger().leases.insert(
        name.to_owned(),
        Lease {
            project: project.to_owned(),
            reserved_bytes,
        },
    );
}

pub(crate) fn release(name: &str) {
    ledger().leases.remove(name);
}

// Admit a sandbox's cache mount. It reclaims idle caches to make room, then hands
// back the most this mount may add beyond what the cache holds now, bounded by the
// project's, the host's and the filesystem's remaining budget and by the runtime's
// own incremental allowance. A cache already at its ceiling starts cold rather than
// being handed an allowance that would carry it past it; where nothing may be
// dropped because the holder is unknown, the answer is zero additions, which the
// runtime turns into a refused write rather than a risky drop.
pub(crate) fn admit(
    sandbox: &str,
    project: &str,
    cache_root: &Path,
    mount_count: usize,
    config: &Config,
    active: Option<&HashSet<String>>,
) -> u64 {
    admit_with(
        &CacheBudgets::global(),
        &MountRequest {
            sandbox,
            project,
            cache_root,
            mount_count,
        },
        config,
        active,
        &mut ledger(),
    )
}

struct MountRequest<'a> {
    sandbox: &'a str,
    project: &'a str,
    cache_root: &'a Path,
    mount_count: usize,
}

fn admit_with(
    budgets: &CacheBudgets,
    request: &MountRequest,
    config: &Config,
    active: Option<&HashSet<String>>,
    ledger: &mut Ledger,
) -> u64 {
    let MountRequest {
        sandbox,
        project,
        cache_root,
        mount_count,
    } = *request;
    // A hold from a restore this sandbox has finished is superseded by the mount.
    ledger.leases.remove(sandbox);
    let held = held_projects(active, ledger);
    // Never drop while a cache's holder is unknown: a machine that cannot say which
    // sandboxes run does not get to guess, so it only admits by the arithmetic below.
    if active.is_some() {
        reclaim_held(budgets, config, &held, ledger);
    }
    let mut grant = grant_for(budgets, config, project, ledger, active);
    // A cache already past its ceiling would give this sandbox an allowance that has
    // nowhere to go. Drop it and let the sandbox start cold, unless a running sandbox
    // holds it, its size cannot be read, or its holder is unknown.
    if active.is_some()
        && grant < MIB
        && physical_bytes(cache_root).is_some_and(|bytes| bytes > 0)
        && !held.contains(project)
    {
        tracing::info!(
            project,
            "starting a sandbox with a cold cache to hold the budget"
        );
        let _ = fs::remove_dir_all(cache_root);
        grant = grant_for(budgets, config, project, ledger, active);
    }
    let mounts = mount_count.max(1) as u64;
    let per_mount = (grant / mounts) & !(MIB - 1);
    // A mount keeps a lease even when it may add nothing: a reader's cache is still
    // held against a sweep.
    ledger.leases.insert(
        sandbox.to_owned(),
        Lease {
            project: project.to_owned(),
            reserved_bytes: per_mount.saturating_mul(mounts),
        },
    );
    per_mount
}

// Whether `name` still holds `project` and no one else does, so a restore may replace
// the cache rather than write through a running sandbox's mount.
fn may_replace_with(ledger: &Ledger, name: &str, project: &str) -> bool {
    let ours = ledger
        .leases
        .get(name)
        .is_some_and(|lease| lease.project == project);
    let others = ledger
        .leases
        .iter()
        .any(|(id, lease)| id != name && lease.project == project);
    ours && !others
}

// Put a staged cache in place of the persistent one, all under the ledger lock, and
// only while `name` still holds `project` and no one else does. Holding the lock across
// the rename is what makes it atomic: a mount admitted in the meantime would have added
// a lease, and this refuses rather than deleting a cache a sandbox is reading.
pub(crate) fn adopt_staged(name: &str, project: &str, staging: &Path, destination: &Path) -> bool {
    adopt_staged_with(&ledger(), name, project, staging, destination)
}

fn adopt_staged_with(
    ledger: &Ledger,
    name: &str,
    project: &str,
    staging: &Path,
    destination: &Path,
) -> bool {
    if !may_replace_with(ledger, name, project) {
        return false;
    }
    let _ = fs::remove_dir_all(destination);
    fs::rename(staging, destination).is_ok()
}

// Enforce the absolute budget on this machine's persistent project caches. Only a
// project's `cache` directory is ever removed: its memory sits beside it, and task
// checkpoints and credentials live elsewhere entirely, so none of them can be
// touched from here. A cache named by the engine or held by a lease is left alone;
// when the engine cannot name the running sandboxes, nothing is dropped.
pub(crate) fn reclaim(config: &Config, active: Option<&HashSet<String>>) -> Reclaim {
    let Some(active) = active else {
        tracing::debug!("cache holders are unknown; leaving every project cache in place");
        return Reclaim::default();
    };
    reclaim_with(&CacheBudgets::global(), config, Some(active), &ledger())
}

fn reclaim_with(
    budgets: &CacheBudgets,
    config: &Config,
    active: Option<&HashSet<String>>,
    ledger: &Ledger,
) -> Reclaim {
    let held = held_projects(active, ledger);
    reclaim_held(budgets, config, &held, ledger)
}

// The projects a reclaim must leave alone: the engine's running sandboxes plus every
// holder with a lease, which is the part the engine cannot see between a make and a
// mount.
fn held_projects(active: Option<&HashSet<String>>, ledger: &Ledger) -> HashSet<String> {
    let mut held = ledger.projects();
    if let Some(active) = active {
        held.extend(active.iter().cloned());
    }
    held
}

fn reclaim_held(
    budgets: &CacheBudgets,
    config: &Config,
    held: &HashSet<String>,
    ledger: &Ledger,
) -> Reclaim {
    let Some(caches) = all_caches(config) else {
        tracing::warn!("a project cache could not be measured; leaving every cache in place");
        return Reclaim::default();
    };
    let reserved_total = ledger.reserved_total();
    let mut report = Reclaim::default();

    let mut total: u64 = caches.iter().map(|cache| cache.bytes).sum();
    let mut order: Vec<usize> = (0..caches.len()).collect();
    order.sort_by_key(|&index| caches[index].last_written);
    let mut gone = vec![false; caches.len()];

    for &index in &order {
        let cache = &caches[index];
        if cache.bytes <= budgets.project_bytes {
            continue;
        }
        if held.contains(&cache.project) {
            report.deferred.push(cache.project.clone());
            continue;
        }
        if drop_cache(cache, &mut report) {
            total = total.saturating_sub(cache.bytes);
            gone[index] = true;
        }
    }

    // Then the host ceiling — which counts what active mounts may still add — and the
    // disk floor. Both are read again after the drops above.
    let mut free = available_bytes(config.data_dir());
    for &index in &order {
        if gone[index] {
            continue;
        }
        let cache = &caches[index];
        let over_host = total.saturating_add(reserved_total) > budgets.host_bytes;
        let under_floor = free.is_some_and(|free| free < budgets.disk_floor_bytes);
        if !over_host && !under_floor {
            break;
        }
        if held.contains(&cache.project) {
            report.deferred.push(cache.project.clone());
            continue;
        }
        if drop_cache(cache, &mut report) {
            total = total.saturating_sub(cache.bytes);
            gone[index] = true;
            free = available_bytes(config.data_dir());
        }
    }

    report.held_bytes = total;
    report.free_bytes = free;
    if !report.deferred.is_empty() {
        tracing::debug!(
            deferred = ?report.deferred,
            held_bytes = report.held_bytes,
            free_bytes = report.free_bytes,
            "project caches stayed over budget because a running sandbox holds them"
        );
    }
    report
}

// What this project's next mount may still add. The host's and the filesystem's
// answers subtract everything every holder may add, so two mounts admitted at once
// cannot both spend the same room; a cache the engine names as held but has no lease
// for is charged its whole remaining budget, because that is what it could grow by.
fn grant_for(
    budgets: &CacheBudgets,
    config: &Config,
    project: &str,
    ledger: &Ledger,
    active: Option<&HashSet<String>>,
) -> u64 {
    grant_for_free(
        budgets,
        config,
        project,
        ledger,
        active,
        available_bytes(config.data_dir()),
    )
}

// Unknown free space is no room at all: a machine that cannot say how much disk is
// left does not get to hand out an allowance against it.
fn grant_for_free(
    budgets: &CacheBudgets,
    config: &Config,
    project: &str,
    ledger: &Ledger,
    active: Option<&HashSet<String>>,
    free: Option<u64>,
) -> u64 {
    let Some(free) = free else {
        return 0;
    };
    // A cache that cannot be measured is not a cache that fits: nothing is granted
    // while any part of the tree is unknown.
    let Some(caches) = all_caches(config) else {
        tracing::warn!("a project cache could not be measured; granting no writable quota");
        return 0;
    };
    let total: u64 = caches.iter().map(|cache| cache.bytes).sum();
    let project_current: u64 = caches
        .iter()
        .filter(|cache| cache.project == project)
        .map(|cache| cache.bytes)
        .sum();
    let leased = ledger.projects();

    let mut reserved_total = ledger.reserved_total();
    for cache in &caches {
        if cache.project == project || leased.contains(&cache.project) {
            continue;
        }
        // A cache the engine calls held — or every cache when the engine cannot say —
        // may still grow by its whole remaining budget, so that is what is reserved.
        let could_grow = active.is_none_or(|active| active.contains(&cache.project));
        if could_grow {
            reserved_total += budgets.project_bytes.saturating_sub(cache.bytes);
        }
    }

    let host_available = budgets
        .host_bytes
        .saturating_sub(total)
        .saturating_sub(reserved_total);
    let disk_available = free
        .saturating_sub(budgets.disk_floor_bytes)
        .saturating_sub(reserved_total);
    // A holder this process does not know about would make the project's own room a
    // guess, so an unknown holder means this mount adds nothing.
    let unknown_holder =
        !leased.contains(project) && active.is_none_or(|active| active.contains(project));
    let project_available = if unknown_holder {
        0
    } else {
        budgets
            .project_bytes
            .saturating_sub(project_current)
            .saturating_sub(ledger.reserved_for(project))
    };

    budgets
        .guest_increment()
        .min(host_available)
        .min(disk_available)
        .min(project_available)
}

// One project's cache as this machine holds it: what it costs on disk, and the newest
// moment anything in it was written.
#[derive(Debug)]
struct HeldCache {
    project: String,
    path: PathBuf,
    bytes: u64,
    last_written: SystemTime,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Reclaim {
    pub dropped: Vec<String>,
    pub freed_bytes: u64,
    pub held_bytes: u64,
    pub free_bytes: Option<u64>,
    // A cache over budget that a running sandbox holds cannot be dropped now, so the
    // truth is said rather than the budget being reported as met.
    pub deferred: Vec<String>,
}

impl Reclaim {
    pub(crate) fn dropped_anything(&self) -> bool {
        !self.dropped.is_empty()
    }
}

fn drop_cache(cache: &HeldCache, report: &mut Reclaim) -> bool {
    match fs::remove_dir_all(&cache.path) {
        Ok(()) => {
            tracing::info!(
                project = %cache.project,
                bytes = cache.bytes,
                "dropped a project's cache to stay inside the cache budget"
            );
            report.dropped.push(cache.project.clone());
            report.freed_bytes = report.freed_bytes.saturating_add(cache.bytes);
            true
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        Err(error) => {
            tracing::warn!(project = %cache.project, %error, "could not drop a project's cache");
            false
        }
    }
}

// Where this machine keeps project cache trees. A remote scopes a project per
// operator, so one machine's caches are not all under one directory; the base
// directory and every operator's are. A scoped config reads its own and the rest of
// the machine's, because the disk the budget protects is the machine's, not one
// operator's. None when a root exists but cannot be read, so an unreadable operator
// cannot vanish from the host total.
fn cache_roots(config: &Config) -> Option<Vec<PathBuf>> {
    let mut roots = vec![config.projects_dir()];
    let operators = config.data_dir().join("operators");
    let entries = match fs::read_dir(&operators) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Some(roots),
        Err(error) => {
            tracing::warn!(path = %operators.display(), %error, "operator cache roots could not be read");
            return None;
        }
    };
    for entry in entries {
        let entry = entry.ok()?;
        let file_type = entry.file_type().ok()?;
        if !file_type.is_dir() {
            continue;
        }
        roots.push(entry.path().join("projects"));
    }
    roots.sort();
    roots.dedup();
    Some(roots)
}

fn all_caches(config: &Config) -> Option<Vec<HeldCache>> {
    let mut caches = Vec::new();
    for root in cache_roots(config)? {
        caches.extend(held_caches(&root)?);
    }
    Some(caches)
}

// Every project directory that has a cache. A project directory without one is not
// this module's business, which is also why a memory or checkpoint directory can
// never be reached: they are not named `cache`. None when any part of the tree cannot
// be read, so a caller can tell a partial scan from a complete one.
fn held_caches(root: &Path) -> Option<Vec<HeldCache>> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(error) => {
            tracing::warn!(path = %root.display(), %error, "a cache root could not be read");
            return None;
        }
    };
    let mut caches = Vec::new();
    for entry in entries {
        let entry = entry.ok()?;
        let file_type = entry.file_type().ok()?;
        if !file_type.is_dir() {
            continue;
        }
        let Some(project) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !is_safe_project_id(&project) {
            continue;
        }
        let path = entry.path().join("cache");
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "a project cache could not be read");
                return None;
            }
            Ok(metadata) if !metadata.is_dir() => continue,
            Ok(_) => {}
        }
        let (bytes, last_written) = measure(&path)?;
        caches.push(HeldCache {
            project,
            path,
            bytes,
            last_written,
        });
    }
    Some(caches)
}

// The physical bytes a cache tree holds, or none when it cannot be read. A restore
// treats an unreadable tree as over budget, and admission grants nothing for it.
pub(crate) fn physical_bytes(path: &Path) -> Option<u64> {
    measure(path).map(|(bytes, _)| bytes)
}

// What a tree actually occupies on disk, rather than the sum of its files' lengths: a
// sparse or preallocated file costs its blocks, and counting its apparent size either
// overstates a sparse cache or understates a preallocated one. Directories are counted
// too, for their own blocks. `None` when any part of the tree cannot be read, so a
// partial sum is never mistaken for a complete one. The newest moment an entry was
// written says whether the tree is still in use.
fn measure(path: &Path) -> Option<(u64, SystemTime)> {
    let root = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        // A cache that is not there is empty rather than unknown.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Some((0, SystemTime::UNIX_EPOCH));
        }
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "a cache could not be measured");
            return None;
        }
    };
    let mut bytes = allocated(&root);
    let mut last_written = root.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    let mut pending = vec![path.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) => {
                tracing::warn!(path = %directory.display(), %error, "a cache directory could not be read");
                return None;
            }
        };
        for entry in entries {
            let entry = entry.ok()?;
            let metadata = match fs::symlink_metadata(entry.path()) {
                Ok(metadata) => metadata,
                Err(error) => {
                    tracing::warn!(path = %entry.path().display(), %error, "a cache entry could not be measured");
                    return None;
                }
            };
            bytes = bytes.saturating_add(allocated(&metadata));
            if let Ok(modified) = metadata.modified() {
                last_written = last_written.max(modified);
            }
            if metadata.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    Some((bytes, last_written))
}

fn allocated(metadata: &fs::Metadata) -> u64 {
    metadata.blocks().saturating_mul(512)
}

// The project a mount's host path belongs to, when that path is inside this machine's
// cache tree. A cache mount is exactly `projects/<id>/cache/...`, so this is how a
// sandbox's options name the caches it is about to hold.
pub(crate) fn cache_project_of(config: &Config, host_path: &Path) -> Option<String> {
    let relative = host_path.strip_prefix(config.projects_dir()).ok()?;
    let mut components = relative.components();
    let project = components.next()?.as_os_str().to_str()?;
    let section = components.next()?.as_os_str().to_str()?;
    if section != "cache" {
        return None;
    }
    is_safe_project_id(project).then(|| project.to_owned())
}

// The project caches a set of sandbox mounts names, deduplicated.
pub(crate) fn cache_projects_of<'a>(
    config: &Config,
    paths: impl Iterator<Item = &'a PathBuf>,
) -> HashSet<String> {
    paths
        .filter_map(|path| cache_project_of(config, path))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::{self, File},
        io::Write,
        time::Duration,
    };
    use tempfile::TempDir;

    fn scratch() -> (TempDir, Config) {
        let directory = TempDir::new().unwrap();
        let data = directory.path().join("data");
        // Real, so free space can be read: admission fails closed on a path it cannot
        // measure.
        fs::create_dir_all(&data).unwrap();
        let config = Config::at(
            directory.path().join("config"),
            data,
            directory.path().join("cache"),
        );
        (directory, config)
    }

    fn budgets(project_mib: u64, host_mib: u64, floor_mib: u64) -> CacheBudgets {
        CacheBudgets::from_parts(project_mib, host_mib, floor_mib)
    }

    // A real file, so the tree costs blocks and carries the moment it was written.
    fn grow(config: &Config, project: &str, bytes: u64, written: SystemTime) {
        let directory = config.project_cache_dir(project);
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("blob");
        let mut file = File::create(&path).unwrap();
        file.write_all(&vec![0x5a; bytes as usize]).unwrap();
        file.sync_all().unwrap();
        file.set_modified(written).unwrap();
    }

    fn now() -> SystemTime {
        SystemTime::now()
    }

    fn nothing_held() -> HashSet<String> {
        HashSet::new()
    }

    // Repeat-turn growth: a cache that is already over the project's ceiling starts
    // the next turn cold rather than carrying the excess forward.
    #[test]
    fn a_cache_over_its_project_budget_is_dropped() {
        let (_directory, config) = scratch();
        grow(&config, "project", 2 * MIB, now());

        let report = reclaim_with(
            &budgets(1, 64, 0),
            &config,
            Some(&nothing_held()),
            &Ledger::default(),
        );

        assert!(report.dropped.contains(&"project".to_owned()));
        assert!(!config.project_cache_dir("project").exists());
    }

    // Fail closed: a machine that cannot name the running sandboxes drops nothing,
    // even a cache well over its ceiling.
    #[test]
    fn an_unknown_holder_fails_closed() {
        let (_directory, config) = scratch();
        grow(&config, "project", 2 * MIB, now());

        let report = reclaim(&config, None);

        assert!(report.dropped.is_empty());
        assert!(config.project_cache_dir("project").exists());
    }

    // Concurrent leases: a cache a running sandbox holds is never dropped, even when
    // it is over its ceiling, and the report says so rather than claiming the budget
    // was met.
    #[test]
    fn a_held_cache_is_left_alone() {
        let (_directory, config) = scratch();
        grow(&config, "project", 2 * MIB, now());
        let held: HashSet<String> = ["project".to_owned()].into();

        let report = reclaim_with(&budgets(1, 64, 0), &config, Some(&held), &Ledger::default());

        assert!(report.dropped.is_empty());
        assert!(report.deferred.contains(&"project".to_owned()));
        assert!(config.project_cache_dir("project").exists());
    }

    // A restore or upload lease is a holder too, and blocks eviction just as a mount
    // does.
    #[test]
    fn a_leased_cache_is_not_evicted() {
        let (_directory, config) = scratch();
        grow(&config, "project", 2 * MIB, now());
        let mut ledger = Ledger::default();
        ledger.leases.insert("restore".to_owned(), lease("project"));

        let report = reclaim_with(&budgets(1, 64, 0), &config, Some(&nothing_held()), &ledger);

        assert!(report.dropped.is_empty(), "a lease must block eviction");
        assert!(config.project_cache_dir("project").exists());
    }

    // A sparse file costs its blocks, not the length it appears to have.
    #[test]
    fn a_sparse_cache_counts_its_blocks() {
        let (_directory, config) = scratch();
        let directory = config.project_cache_dir("sparse");
        fs::create_dir_all(&directory).unwrap();
        let hole = directory.join("hole");
        let file = File::create(&hole).unwrap();
        file.set_len(64 * MIB).unwrap();
        file.set_modified(now()).unwrap();

        let report = reclaim_with(
            &budgets(1, 64, 0),
            &config,
            Some(&nothing_held()),
            &Ledger::default(),
        );

        assert!(
            report.dropped.is_empty(),
            "a sparse file is not 64 MiB of disk"
        );
        assert!(hole.exists());
    }

    // The host ceiling drops the least recently written cache first.
    #[test]
    fn the_host_ceiling_evicts_the_oldest_cache() {
        let (_directory, config) = scratch();
        grow(&config, "old", 2 * MIB, now() - Duration::from_secs(3_600));
        grow(&config, "new", 2 * MIB, now());

        let report = reclaim_with(
            &budgets(64, 3, 0),
            &config,
            Some(&nothing_held()),
            &Ledger::default(),
        );

        assert!(report.dropped.contains(&"old".to_owned()));
        assert!(!report.dropped.contains(&"new".to_owned()));
        assert!(config.project_cache_dir("new").exists());
    }

    // The disk floor reclaims even when no cache is over a size budget.
    #[test]
    fn the_disk_floor_reclaims_idle_caches() {
        let (_directory, config) = scratch();
        grow(&config, "project", MIB, now());

        let report = reclaim_with(
            &budgets(64, 64, u64::MAX / MIB),
            &config,
            Some(&nothing_held()),
            &Ledger::default(),
        );

        assert_eq!(report.dropped, vec!["project".to_owned()]);
    }

    // Only a project's `cache` section is ever a candidate, so memory beside it is
    // not.
    #[test]
    fn a_memory_directory_is_not_a_cache() {
        let (_directory, config) = scratch();
        let memory = config.project_memory_dir("project").join("note.md");
        assert_eq!(cache_project_of(&config, &memory), None);
        let cache = config.project_cache_dir("project").join("home/target");
        assert_eq!(
            cache_project_of(&config, &cache),
            Some("project".to_owned())
        );
    }

    // Admission hands a mount only the project's remaining budget, never the whole
    // fixed increment, so one turn cannot carry a cache past its absolute ceiling.
    #[test]
    fn admission_bounds_a_mount_by_the_projects_remaining_budget() {
        let (_directory, config) = scratch();
        grow(&config, "project", 20 * MIB, now());
        let root = config.project_cache_dir("project");

        let grant = admit_with(
            &budgets(24, 48, 0),
            &MountRequest {
                sandbox: "sandbox",
                project: "project",
                cache_root: &root,
                mount_count: 1,
            },
            &config,
            Some(&nothing_held()),
            &mut Ledger::default(),
        );

        // 24 MiB ceiling, 20 MiB already there: at most 4 MiB may be added.
        assert!(
            grant <= 4 * MIB,
            "grant {grant} exceeded the remaining budget"
        );
    }

    // The fixed incremental allowance is the other ceiling: an empty cache does not
    // get more than the runtime's own increment even with bigger absolute budgets.
    #[test]
    fn admission_never_exceeds_the_guest_increment() {
        let (_directory, config) = scratch();
        let root = config.project_cache_dir("project");

        let grant = admit_with(
            &budgets(200_000, 400_000, 0),
            &MountRequest {
                sandbox: "sandbox",
                project: "project",
                cache_root: &root,
                mount_count: 1,
            },
            &config,
            Some(&nothing_held()),
            &mut Ledger::default(),
        );

        assert!(grant <= budgets(200_000, 400_000, 0).guest_increment());
        assert!(grant > 0);
    }

    // Concurrent mounts share the host budget: the second admission sees the first's
    // reservation and gets only what is left.
    #[test]
    fn concurrent_admissions_share_the_remaining_room() {
        let (_directory, config) = scratch();
        let one = config.project_cache_dir("one");
        let two = config.project_cache_dir("two");
        let mut ledger = Ledger::default();

        let first = admit_with(
            &budgets(8, 10, 0),
            &MountRequest {
                sandbox: "sandbox-one",
                project: "one",
                cache_root: &one,
                mount_count: 1,
            },
            &config,
            Some(&nothing_held()),
            &mut ledger,
        );
        let second = admit_with(
            &budgets(8, 10, 0),
            &MountRequest {
                sandbox: "sandbox-two",
                project: "two",
                cache_root: &two,
                mount_count: 1,
            },
            &config,
            Some(&nothing_held()),
            &mut ledger,
        );

        assert_eq!(first, 8 * MIB);
        // Ten MiB host, eight already reserved by the first mount: two MiB left.
        assert_eq!(
            second,
            2 * MIB,
            "second admission ignored the first reservation"
        );
    }

    // A project's own concurrent mounts cannot both spend its whole budget.
    #[test]
    fn a_projects_second_mount_sees_the_first_reservation() {
        let (_directory, config) = scratch();
        let root = config.project_cache_dir("project");
        let mut ledger = Ledger::default();

        let first = admit_with(
            &budgets(8, 64, 0),
            &MountRequest {
                sandbox: "sandbox-one",
                project: "project",
                cache_root: &root,
                mount_count: 1,
            },
            &config,
            Some(&nothing_held()),
            &mut ledger,
        );
        let second = admit_with(
            &budgets(8, 64, 0),
            &MountRequest {
                sandbox: "sandbox-two",
                project: "project",
                cache_root: &root,
                mount_count: 1,
            },
            &config,
            Some(&nothing_held()),
            &mut ledger,
        );

        assert_eq!(first, 8 * MIB);
        assert_eq!(
            second, 0,
            "a second mount may not add past the project ceiling"
        );
    }

    // A nearly-full cache is cold-started so the sandbox has room to work, and the
    // grant is the project's budget rather than the excess.
    #[test]
    fn a_nearly_full_cache_is_cold_started_for_the_new_mount() {
        let (_directory, config) = scratch();
        let root = config.project_cache_dir("project");
        grow(&config, "project", 24 * MIB, now());

        let grant = admit_with(
            &budgets(24, 48, 0),
            &MountRequest {
                sandbox: "sandbox",
                project: "project",
                cache_root: &root,
                mount_count: 1,
            },
            &config,
            Some(&nothing_held()),
            &mut Ledger::default(),
        );

        assert!(!root.exists(), "an over-budget cache should start cold");
        assert_eq!(grant, 24 * MIB);
    }

    // An unknown holder means this mount adds nothing, which the runtime turns into a
    // refused write rather than a risky drop.
    #[test]
    fn admission_fails_closed_when_the_holder_is_unknown() {
        let (_directory, config) = scratch();
        let root = config.project_cache_dir("project");
        grow(&config, "project", MIB, now());

        let grant = admit_with(
            &budgets(24, 48, 0),
            &MountRequest {
                sandbox: "sandbox",
                project: "project",
                cache_root: &root,
                mount_count: 1,
            },
            &config,
            None,
            &mut Ledger::default(),
        );

        assert_eq!(grant, 0);
        assert!(root.exists(), "an unknown holder must not be dropped");
    }

    // Restart: leases start empty, so the first admission after one has only the
    // cache on disk to count.
    #[test]
    fn admission_after_a_restart_sees_an_empty_ledger() {
        let (_directory, config) = scratch();
        let root = config.project_cache_dir("project");
        grow(&config, "project", 4 * MIB, now());

        let grant = admit_with(
            &budgets(24, 48, 0),
            &MountRequest {
                sandbox: "sandbox",
                project: "project",
                cache_root: &root,
                mount_count: 1,
            },
            &config,
            Some(&nothing_held()),
            &mut Ledger::default(),
        );

        assert!(
            (19 * MIB..=20 * MIB).contains(&grant),
            "the cache on disk still counts after a restart, allowing for its directory blocks"
        );
    }

    // A project with more than one cache mount shares its one allowance between them.
    #[test]
    fn a_projects_allowance_is_split_across_its_mounts() {
        let (_directory, config) = scratch();
        let root = config.project_cache_dir("project");

        let grant = admit_with(
            &budgets(8, 64, 0),
            &MountRequest {
                sandbox: "sandbox",
                project: "project",
                cache_root: &root,
                mount_count: 2,
            },
            &config,
            Some(&nothing_held()),
            &mut Ledger::default(),
        );

        assert_eq!(grant, 4 * MIB);
    }

    fn lease(project: &str) -> Lease {
        Lease {
            project: project.to_owned(),
            reserved_bytes: 0,
        }
    }

    // A machine that cannot read its free space hands out no allowance against it.
    #[test]
    fn unknown_free_space_grants_nothing() {
        let (_directory, config) = scratch();
        let root = config.project_cache_dir("project");

        let grant = grant_for_free(
            &budgets(24, 48, 0),
            &config,
            "project",
            &Ledger::default(),
            Some(&nothing_held()),
            None,
        );

        assert_eq!(grant, 0);
        assert!(!root.exists());
    }

    // A restore does not replace a cache another sandbox is holding.
    #[test]
    fn a_restore_refuses_to_replace_a_held_cache() {
        let mut ledger = Ledger::default();
        ledger.leases.insert("restore".to_owned(), lease("project"));
        ledger.leases.insert("mount".to_owned(), lease("project"));

        assert!(!may_replace_with(&ledger, "restore", "project"));
        // With no one else holding it, the restore may adopt.
        let mut alone = Ledger::default();
        alone.leases.insert("restore".to_owned(), lease("project"));
        assert!(may_replace_with(&alone, "restore", "project"));
    }

    // A mount granted nothing is still a holder: a reader's cache is not swept out
    // from under it.
    #[test]
    fn a_zero_grant_reader_still_holds_its_cache() {
        let (_directory, config) = scratch();
        let root = config.project_cache_dir("project");
        grow(&config, "project", MIB, now());
        let mut ledger = Ledger::default();
        ledger.leases.insert("other".to_owned(), lease("project"));

        let grant = admit_with(
            &budgets(1, 64, 0),
            &MountRequest {
                sandbox: "reader",
                project: "project",
                cache_root: &root,
                mount_count: 1,
            },
            &config,
            Some(&nothing_held()),
            &mut ledger,
        );

        assert_eq!(grant, 0);
        let report = reclaim_with(&budgets(1, 64, 0), &config, Some(&nothing_held()), &ledger);
        assert!(
            report.dropped.is_empty(),
            "a reader's cache must survive a sweep"
        );
        assert!(root.exists());
    }

    // The transfer lease covers the gap between a sandbox's removal and its upload.
    #[test]
    fn a_transfer_lease_covers_the_gap_a_mount_lease_leaves() {
        let (_directory, config) = scratch();
        grow(&config, "project", 2 * MIB, now());
        let mut ledger = Ledger::default();
        ledger
            .leases
            .insert("sandbox:transfer".to_owned(), lease("project"));

        let report = reclaim_with(&budgets(1, 64, 0), &config, Some(&nothing_held()), &ledger);

        assert!(report.dropped.is_empty(), "an upload must not race a sweep");
        assert!(config.project_cache_dir("project").exists());
    }

    // Adoption is one ledger-locked step: a mount that arrived while the archive was
    // unpacking turns it into a refusal, and the live cache is left untouched.
    #[test]
    fn an_adoption_yields_to_a_mount_that_arrived_first() {
        let (_directory, config) = scratch();
        let destination = config.project_cache_dir("project");
        fs::create_dir_all(&destination).unwrap();
        fs::write(destination.join("old"), b"old").unwrap();
        let staging = config.data_dir().join("staging");
        fs::create_dir_all(&staging).unwrap();

        let mut alone = Ledger::default();
        alone.leases.insert("restore".to_owned(), lease("project"));
        assert!(adopt_staged_with(
            &alone,
            "restore",
            "project",
            &staging,
            &destination
        ));
        assert!(!staging.exists());

        // A second restore, with a mount now holding the project, is refused and the
        // live cache survives.
        let live = destination.join("live");
        fs::write(&live, b"live").unwrap();
        let staging = config.data_dir().join("staging-again");
        fs::create_dir_all(&staging).unwrap();
        let mut held = Ledger::default();
        held.leases.insert("restore".to_owned(), lease("project"));
        held.leases.insert("mount".to_owned(), lease("project"));
        assert!(!adopt_staged_with(
            &held,
            "restore",
            "project",
            &staging,
            &destination
        ));
        assert!(live.exists(), "a live cache must not be replaced");
        assert!(
            staging.exists(),
            "a refused staging tree is the caller's to drop"
        );
    }

    // A partial scan is unknown, not small: reclaim drops nothing and admission
    // grants nothing until the whole tree can be read.
    #[test]
    fn an_unreadable_cache_scan_fails_closed() {
        let (_directory, config) = scratch();
        // A projects directory that is a file cannot be scanned.
        fs::write(config.projects_dir(), b"not a directory").unwrap();

        assert!(all_caches(&config).is_none());
        let report = reclaim_with(
            &budgets(1, 64, 0),
            &config,
            Some(&nothing_held()),
            &Ledger::default(),
        );
        assert!(report.dropped.is_empty());
        let grant = grant_for_free(
            &budgets(24, 48, 0),
            &config,
            "project",
            &Ledger::default(),
            Some(&nothing_held()),
            Some(u64::MAX),
        );
        assert_eq!(grant, 0, "an unreadable scan grants nothing");
    }

    // A cache that is not there is empty rather than unknown.
    #[test]
    fn an_absent_cache_measures_as_empty() {
        let (_directory, config) = scratch();
        assert_eq!(physical_bytes(&config.project_cache_dir("absent")), Some(0));
    }

    // An operators directory that exists but cannot be read is unknown, not absent: a
    // root must not vanish from the host total.
    #[test]
    fn an_unreadable_operators_root_fails_closed() {
        let (_directory, config) = scratch();
        fs::write(config.data_dir().join("operators"), b"not a directory").unwrap();

        assert!(cache_roots(&config).is_none());
        assert!(all_caches(&config).is_none());
    }
}
