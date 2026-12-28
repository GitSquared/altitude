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

const DEFAULT_PROJECT_MIB: u64 = 24 * 1024;

const DEFAULT_HOST_MIB: u64 = 48 * 1024;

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

    pub(crate) fn from_environment() -> Self {
        let project_mib = env_u64("ALTITUDE_CACHE_PROJECT_BUDGET_MIB", DEFAULT_PROJECT_MIB);
        let host_mib = env_u64("ALTITUDE_CACHE_HOST_BUDGET_MIB", DEFAULT_HOST_MIB);
        let disk_floor_mib = env_u64("ALTITUDE_CACHE_DISK_FLOOR_MIB", DISK_FLOOR_MIB);
        Self::from_parts(project_mib, host_mib, disk_floor_mib)
    }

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

    #[test]
    fn an_unknown_holder_fails_closed() {
        let (_directory, config) = scratch();
        grow(&config, "project", 2 * MIB, now());

        let report = reclaim(&config, None);

        assert!(report.dropped.is_empty());
        assert!(config.project_cache_dir("project").exists());
    }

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

        assert!(
            grant <= 4 * MIB,
            "grant {grant} exceeded the remaining budget"
        );
    }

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
        assert_eq!(
            second,
            2 * MIB,
            "second admission ignored the first reservation"
        );
    }
    #[test]
    fn an_unreadable_cache_scan_fails_closed() {
        let (_directory, config) = scratch();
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
}
