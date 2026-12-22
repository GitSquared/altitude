use std::{
    collections::HashSet,
    env, fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::OnceLock,
    time::{Duration, SystemTime},
};

use super::capacity::{DISK_FLOOR_MIB, available_bytes};
use crate::config::{Config, is_safe_project_id};

const MIB: u64 = 1024 * 1024;

// What one project's cache may hold on this machine, whatever the sandbox's own
// incremental allowance is. That allowance is spent afresh on every turn, so without
// an absolute ceiling the same host cache grows across turns until the disk fills.
const DEFAULT_PROJECT_MIB: u64 = 24 * 1024;

// What every project's cache together may hold. It sits below the disk's own size so
// a machine that runs many projects reclaims before the last byte rather than after.
const DEFAULT_HOST_MIB: u64 = 48 * 1024;

// A cache nothing has written for this long is idle even where a machine cannot say
// which sandboxes are running: a live build touches its tree far more often than this.
const DEFAULT_IDLE_SECS: u64 = 15 * 60;

// The one absolute budget a persistent cache is held to. The per-project ceiling
// bounds one project's growth; the host ceiling bounds all of them; the floor keeps
// the machine's own filesystem from filling; and idleness is what makes a drop safe
// when the engine cannot name the sandboxes that hold a cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CacheBudgets {
    pub project_bytes: u64,
    pub host_bytes: u64,
    pub disk_floor_bytes: u64,
    pub idle_for: Duration,
}

impl CacheBudgets {
    pub(crate) fn from_parts(
        project_mib: u64,
        host_mib: u64,
        disk_floor_mib: u64,
        idle_secs: u64,
    ) -> Self {
        Self {
            project_bytes: project_mib.saturating_mul(MIB),
            host_bytes: host_mib.saturating_mul(MIB),
            disk_floor_bytes: disk_floor_mib.saturating_mul(MIB),
            idle_for: Duration::from_secs(idle_secs),
        }
    }

    // The environment is the one place every path can set a budget, including a
    // worker the operator spawns on a machine whose serve.toml this process never
    // reads. Absent or unreadable, the defaults above are the answer.
    pub(crate) fn from_environment() -> Self {
        let project_mib = env_u64("ALTITUDE_CACHE_PROJECT_BUDGET_MIB", DEFAULT_PROJECT_MIB);
        let host_mib = env_u64("ALTITUDE_CACHE_HOST_BUDGET_MIB", DEFAULT_HOST_MIB);
        let disk_floor_mib = env_u64("ALTITUDE_CACHE_DISK_FLOOR_MIB", DISK_FLOOR_MIB);
        let idle_secs = env_u64("ALTITUDE_CACHE_IDLE_SECS", DEFAULT_IDLE_SECS);
        Self::from_parts(project_mib, host_mib, disk_floor_mib, idle_secs)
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
}

static GLOBAL_BUDGETS: OnceLock<CacheBudgets> = OnceLock::new();

fn env_u64(name: &str, fallback: u64) -> u64 {
    env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(fallback)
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

// Enforce the absolute budgets on this machine's persistent project caches. Only a
// project's `cache` directory is ever removed: its memory sits beside it, and task
// checkpoints and credentials live elsewhere entirely, so none of them can be
// touched from here. A cache named in `active` is a running sandbox's and is left
// alone; when the engine cannot name them, only a cache nothing has written for
// `idle_for` is dropped, so a live build is not pulled out from under its reader.
pub(crate) fn reclaim(
    config: &Config,
    active: Option<&HashSet<String>>,
    now: SystemTime,
) -> Reclaim {
    reclaim_with(config, active, now, CacheBudgets::global())
}

fn reclaim_with(
    config: &Config,
    active: Option<&HashSet<String>>,
    now: SystemTime,
    budgets: CacheBudgets,
) -> Reclaim {
    let mut held = Vec::new();
    for root in cache_roots(config) {
        held.extend(held_caches(&root));
    }
    let mut report = Reclaim::default();

    let mut total: u64 = held.iter().map(|cache| cache.bytes).sum();
    // Least recently written first, so the cache nobody has reached for longest is the
    // one that goes first.
    let mut order: Vec<usize> = (0..held.len()).collect();
    order.sort_by_key(|&index| held[index].last_written);
    let mut gone = vec![false; held.len()];

    for &index in &order {
        let cache = &held[index];
        if cache.bytes <= budgets.project_bytes {
            continue;
        }
        if !may_drop(cache, &budgets, active, now) {
            report.deferred.push(cache.project.clone());
            continue;
        }
        if drop_cache(cache, &mut report) {
            total = total.saturating_sub(cache.bytes);
            gone[index] = true;
        }
    }

    // Then the host ceiling and the disk floor. Both are read again after the drops
    // above: an evicted project may already have brought the machine back in bounds.
    let mut free = available_bytes(config.data_dir());
    for &index in &order {
        if gone[index] {
            continue;
        }
        let cache = &held[index];
        let over_host = total > budgets.host_bytes;
        let under_floor = free.is_some_and(|free| free < budgets.disk_floor_bytes);
        if !over_host && !under_floor {
            break;
        }
        if !may_drop(cache, &budgets, active, now) {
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

// A drop is safe when no running sandbox holds the cache. Where the engine named the
// held ones, that answer is enough; where it could not, the cache must also have
// been idle long enough that nothing is writing it.
fn may_drop(
    cache: &HeldCache,
    budgets: &CacheBudgets,
    active: Option<&HashSet<String>>,
    now: SystemTime,
) -> bool {
    if let Some(active) = active {
        // The engine named the caches a running sandbox holds, so anything it did not
        // name is free to go: no guess about idleness is needed, and a cache that has
        // just been written is reclaimed rather than left to grow across turns.
        return !active.contains(&cache.project);
    }
    let quiet_since = now
        .checked_sub(budgets.idle_for)
        .unwrap_or(SystemTime::UNIX_EPOCH);
    cache.last_written <= quiet_since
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
// operator's.
fn cache_roots(config: &Config) -> Vec<PathBuf> {
    let mut roots = vec![config.projects_dir()];
    let operators = config.data_dir().join("operators");
    if let Ok(entries) = fs::read_dir(&operators) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                roots.push(entry.path().join("projects"));
            }
        }
    }
    roots.sort();
    roots.dedup();
    roots
}

// Every project directory that has a cache. A project directory without one is not
// this module's business, which is also why a memory or checkpoint directory can
// never be reached: they are not named `cache`.
fn held_caches(root: &Path) -> Vec<HeldCache> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut caches = Vec::new();
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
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
        if !path.is_dir() {
            continue;
        }
        let (bytes, last_written) = measure(&path);
        caches.push(HeldCache {
            project,
            path,
            bytes,
            last_written,
        });
    }
    caches
}

// What a tree actually occupies on disk, rather than the sum of its files' lengths: a
// sparse or preallocated file costs its blocks, and counting its apparent size either
// overstates a sparse cache or understates a preallocated one. The newest moment any
// entry was written is what says whether the tree is still in use.
fn measure(path: &Path) -> (u64, SystemTime) {
    let mut bytes: u64 = 0;
    let mut last_written = modified(fs::symlink_metadata(path).ok());
    let mut pending = vec![path.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(metadata) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            last_written = last_written.max(metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH));
            if metadata.is_dir() {
                pending.push(entry.path());
            } else {
                bytes = bytes.saturating_add(metadata.blocks().saturating_mul(512));
            }
        }
    }
    (bytes, last_written)
}

fn modified(metadata: Option<fs::Metadata>) -> SystemTime {
    metadata
        .and_then(|metadata| metadata.modified().ok())
        .unwrap_or(SystemTime::UNIX_EPOCH)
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
    };
    use tempfile::TempDir;

    fn scratch() -> (TempDir, Config) {
        let directory = TempDir::new().unwrap();
        let config = Config::at(
            directory.path().join("config"),
            directory.path().join("data"),
            directory.path().join("cache"),
        );
        (directory, config)
    }

    fn budgets(project_mib: u64, host_mib: u64, floor_mib: u64, idle_secs: u64) -> CacheBudgets {
        CacheBudgets::from_parts(project_mib, host_mib, floor_mib, idle_secs)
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

        let report = reclaim_with(&config, Some(&nothing_held()), now(), budgets(1, 64, 0, 0));

        assert!(report.dropped.contains(&"project".to_owned()));
        assert!(!config.project_cache_dir("project").exists());
    }

    // Concurrent leases: a cache a running sandbox holds is never dropped, even when
    // it is over its ceiling, and the report says so rather than claiming the budget
    // was met.
    #[test]
    fn a_held_cache_is_left_alone() {
        let (_directory, config) = scratch();
        grow(&config, "project", 2 * MIB, now());
        let held: HashSet<String> = ["project".to_owned()].into();

        let report = reclaim_with(&config, Some(&held), now(), budgets(1, 64, 0, 0));

        assert!(report.dropped.is_empty());
        assert!(report.deferred.contains(&"project".to_owned()));
        assert!(config.project_cache_dir("project").exists());
    }

    // Restart: where the engine cannot name the held caches, only one nothing has
    // written for the idle time is dropped.
    #[test]
    fn an_unknown_holder_keeps_a_recent_cache_until_it_goes_idle() {
        let (_directory, config) = scratch();
        let written = now();
        grow(&config, "project", 2 * MIB, written);

        let fresh = reclaim_with(&config, None, written, budgets(1, 64, 0, 3_600));
        assert!(fresh.dropped.is_empty());

        let later = written + Duration::from_secs(7_200);
        let idle = reclaim_with(&config, None, later, budgets(1, 64, 0, 3_600));
        assert!(idle.dropped.contains(&"project".to_owned()));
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

        let report = reclaim_with(&config, Some(&nothing_held()), now(), budgets(1, 64, 0, 0));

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

        let report = reclaim_with(&config, Some(&nothing_held()), now(), budgets(64, 3, 0, 0));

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
            &config,
            Some(&nothing_held()),
            now(),
            budgets(64, 64, u64::MAX / MIB, 0),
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
}
