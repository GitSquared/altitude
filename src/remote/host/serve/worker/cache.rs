use std::{
    fs,
    path::{Path, PathBuf},
    time::{Instant, SystemTime},
};

use tar::{Archive, Builder};
use tempfile::NamedTempFile;
use tokio::{task::spawn_blocking, time};

use crate::isolation::{IsolationEngine, admit, hold, may_replace, reclaim, release};
use crate::remote::caches::{CACHE_MAX_BYTES, CACHE_PATIENCE};

use super::WorkerService;

// A cache lease's name while its owner is being removed and its cache uploaded.
fn transfer_name(sandbox: &str) -> String {
    format!("{sandbox}:transfer")
}

// Beside the cache it will replace, so adopting it is a rename on one filesystem.
fn restore_staging(directory: &Path) -> PathBuf {
    directory.with_file_name(format!("cache.restore-{}", uuid::Uuid::new_v4()))
}

// A cache is restored at provision and handed back when the sandbox ends, whether it is
// removed or parked. Both are best-effort: a cache that cannot be had costs time and
// nothing else, so every failure here is a line in the log and never an answer to the
// master.
pub(super) struct CacheLease {
    pub(super) project: String,
    // The moment the restore finished, before the sandbox's setup ran: whatever is newer
    // than this was written by setup or the task, and a restored file keeps the time it
    // had when it was packed.
    pub(super) restored_at: SystemTime,
}

impl WorkerService {
    // Enforce the absolute cache budget on this host. A disposable host is swept
    // before it restores a cache and after it hands one back, so a project whose build
    // grows without bound is cold-started on the turn after it breaks its ceiling
    // instead of carrying the excess into the next one.
    pub(super) async fn reclaim_caches(&self) {
        let active = self.engine.mounted_cache_projects();
        let config = self.config.clone();
        let report = spawn_blocking(move || reclaim(&config, active.as_ref()))
            .await
            .unwrap_or_default();
        if report.dropped_anything() {
            tracing::info!(
                dropped = report.dropped.len(),
                freed_bytes = report.freed_bytes,
                "reclaimed project caches on this host"
            );
        }
    }

    pub(super) async fn restore_cache(&self, sandbox: &str, project: &str) {
        let directory = self.config.project_cache_dir(project);
        let Some(archive) = self.master_caches.fetch(project).await else {
            return;
        };
        // Admit the restore against the absolute budget: it reserves the bytes the
        // unpack may write and cold-starts a cache already past its ceiling. The
        // unpack below is capped at the grant, so a restore cannot outgrow the budget
        // even before a mount exists to enforce one.
        let active = self.engine.mounted_cache_projects();
        let grant = {
            let (sandbox, project, directory, config) = (
                sandbox.to_owned(),
                project.to_owned(),
                directory.clone(),
                self.config.clone(),
            );
            spawn_blocking(move || {
                admit(&sandbox, &project, &directory, 1, &config, active.as_ref())
            })
            .await
            .unwrap_or(0)
        };
        let staging = restore_staging(&directory);
        if grant == 0 {
            // Nothing may be added: keep the cache that is already there, which the
            // mount will read, and leave the stored archive for a host with room.
            let _ = fs::remove_file(&archive);
            tracing::warn!(
                project,
                "no room to restore this project's cache; reading it cold"
            );
            return;
        }
        let began = Instant::now();
        let unpacked = {
            let (archive, staging) = (archive.clone(), staging.clone());
            spawn_blocking(move || unpack_capped(&archive, &staging, grant))
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result)
        };
        let _ = fs::remove_file(&archive);
        match unpacked {
            Ok(()) => {
                // Adopt only while this sandbox is still the holder: a restore must
                // never write through another sandbox's mount.
                let ours = sandbox.to_owned();
                let checked = project.to_owned();
                let adopt = spawn_blocking(move || may_replace(&ours, &checked))
                    .await
                    .unwrap_or(false);
                if !adopt {
                    tracing::info!(project, "another sandbox holds this cache; starting cold");
                    let _ = fs::remove_dir_all(&staging);
                    return;
                }
                let directory = directory.clone();
                let staged = staging.clone();
                match spawn_blocking(move || {
                    let _ = fs::remove_dir_all(&directory);
                    fs::rename(&staged, &directory)
                })
                .await
                {
                    Ok(Ok(())) => tracing::info!(
                        project,
                        elapsed_ms = began.elapsed().as_millis() as u64,
                        "restored this project's cache from the master"
                    ),
                    Ok(Err(error)) => {
                        tracing::warn!(%error, project, "a restored cache could not be put in place");
                        let _ = fs::remove_dir_all(&staging);
                    }
                    Err(error) => {
                        tracing::warn!(%error, project, "a restored cache could not be put in place");
                        let _ = fs::remove_dir_all(&staging);
                    }
                }
            }
            // Half a cache is worse than none, so the partial staging tree is dropped
            // and whatever cache was already there is left as it stood.
            Err(error) => {
                tracing::warn!(%error, project, "a stored project cache would not restore");
                let _ = fs::remove_dir_all(&staging);
            }
        }
    }

    // The lease that spans a sandbox's removal and the upload that follows it, so a
    // cache is never unprotected in the gap the mount's own lease leaves.
    pub(super) fn begin_cache_transfer(&self, sandbox: &str) {
        let project = self
            .caches
            .lock()
            .ok()
            .and_then(|caches| caches.get(sandbox).map(|lease| lease.project.clone()));
        if let Some(project) = project {
            hold(&transfer_name(sandbox), &project, CACHE_MAX_BYTES);
        }
    }

    pub(super) fn end_cache_transfer(&self, sandbox: &str) {
        release(&transfer_name(sandbox));
    }

    // Called once the sandbox is gone, because nothing is writing the cache after that.
    // Packing and sending share one bound, the master's own for a cache, so the host is
    // never held longer than that for it, and the master destroys the host when this
    // returns.
    pub(super) async fn leave_cache(&self, sandbox: &str) {
        let Some(lease) = self
            .caches
            .lock()
            .ok()
            .and_then(|mut caches| caches.remove(sandbox))
        else {
            return;
        };
        let project = lease.project.clone();
        let bound = CACHE_PATIENCE;
        if time::timeout(bound, self.upload_cache(lease, Instant::now() + bound))
            .await
            .is_err()
        {
            tracing::warn!(?bound, %project, "leaving this project's cache took too long; giving up");
        }
        release(&transfer_name(sandbox));
        // The sandbox is gone and the cache, if it was worth keeping, is on the master,
        // so what this host still holds is only a copy it can afford to lose.
        self.reclaim_caches().await;
    }

    async fn upload_cache(&self, lease: CacheLease, deadline: Instant) {
        let directory = self.config.project_cache_dir(&lease.project);
        let restored_at = lease.restored_at;
        let packed =
            spawn_blocking(move || pack_if_changed(&directory, restored_at, deadline)).await;
        match packed {
            Ok(Ok(Some(archive))) => {
                self.master_caches
                    .send(&lease.project, archive.path())
                    .await;
            }
            Ok(Ok(None)) => tracing::info!(
                project = %lease.project,
                "this project's cache is as the master has it; nothing to leave"
            ),
            Ok(Err(error)) => {
                tracing::warn!(%error, project = %lease.project, "could not pack this project's cache")
            }
            Err(error) => {
                tracing::warn!(%error, project = %lease.project, "packing this project's cache stopped")
            }
        }
    }
}

// An unchanged cache is not packed at all, which is the only saving available without a
// protocol that exchanges differences: the next host would restore the same bytes, and
// the upload is the slow part. Anything the task wrote, deleted or created moves a
// modification time past the moment the restore finished. The walk stops at the deadline
// and at the size the master keeps, so a cache too big to cross the link in time is not
// packed to be refused.
fn pack_if_changed(
    directory: &Path,
    restored_at: SystemTime,
    deadline: Instant,
) -> Result<Option<NamedTempFile>, String> {
    if !changed_since(directory, restored_at) {
        return Ok(None);
    }
    let archive = NamedTempFile::new().map_err(|error| error.to_string())?;
    let file = archive.reopen().map_err(|error| error.to_string())?;
    let mut builder = Builder::new(file);
    // A link is stored as a link: following it would copy what it points at, which may
    // be outside the cache, and would turn a store of links into a store of copies.
    builder.follow_symlinks(false);
    // An entry that cannot be packed (a socket, a file nobody may read) is left out and
    // said aloud: one of them is not a reason for every host after this one to start cold.
    let limit = CACHE_MAX_BYTES;
    let mut total = 0;
    let mut pending = vec![(directory.to_path_buf(), String::from("."))];
    while let Some((path, name)) = pending.pop() {
        if Instant::now() >= deadline {
            return Err("ran out of time packing it".into());
        }
        let Ok(entries) = fs::read_dir(&path) else {
            tracing::warn!(path = %path.display(), "leaving a directory out of a cache");
            continue;
        };
        for entry in entries.flatten() {
            let child = entry.path();
            let child_name = format!("{name}/{}", entry.file_name().to_string_lossy());
            let Ok(metadata) = fs::symlink_metadata(&child) else {
                continue;
            };
            let packed = if metadata.is_dir() {
                pending.push((child.clone(), child_name.clone()));
                builder.append_dir(&child_name, &child)
            } else if metadata.is_file() || metadata.is_symlink() {
                total += metadata.len();
                if total > limit {
                    return Err(format!(
                        "it is larger than the {limit} bytes the master keeps"
                    ));
                }
                builder.append_path_with_name(&child, &child_name)
            } else {
                continue;
            };
            if let Err(error) = packed {
                tracing::warn!(path = %child.display(), %error, "leaving an entry out of a cache");
            }
        }
    }
    builder.finish().map_err(|error| error.to_string())?;
    Ok(Some(archive))
}

// Unpack a stored cache into `staging`, refusing the moment the entries would add up
// to more than the bytes admission granted. It unpacks off to the side, so a restore
// that is too large or cut short leaves the cache that was already there untouched.
fn unpack_capped(archive: &Path, staging: &Path, cap: u64) -> Result<(), String> {
    fs::create_dir_all(staging).map_err(|error| error.to_string())?;
    let file = fs::File::open(archive).map_err(|error| error.to_string())?;
    let mut archive = Archive::new(file);
    let mut total = 0u64;
    for entry in archive.entries().map_err(|error| error.to_string())? {
        let mut entry = entry.map_err(|error| error.to_string())?;
        total = total.saturating_add(entry.size());
        if total > cap {
            return Err(format!(
                "the cache is larger than the {cap} bytes it was granted"
            ));
        }
        entry
            .unpack_in(staging)
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn changed_since(directory: &Path, restored_at: SystemTime) -> bool {
    // The directory's own time too: removing a top-level entry changes only that.
    if fs::symlink_metadata(directory)
        .and_then(|metadata| metadata.modified())
        .is_ok_and(|written| written > restored_at)
    {
        return true;
    }
    let mut pending = vec![directory.to_path_buf()];
    while let Some(path) = pending.pop() {
        let Ok(entries) = fs::read_dir(&path) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(metadata) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if metadata
                .modified()
                .is_ok_and(|written| written > restored_at)
            {
                return true;
            }
            if metadata.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packed(directory: &Path, bytes: usize) -> PathBuf {
        let archive = directory.join("cache.tar");
        let file = fs::File::create(&archive).unwrap();
        let mut builder = Builder::new(file);
        let payload = directory.join("payload");
        fs::write(&payload, vec![0x5a; bytes]).unwrap();
        builder.append_path_with_name(&payload, "payload").unwrap();
        builder.finish().unwrap();
        archive
    }

    // A restore larger than what admission granted is refused rather than unpacked, so
    // it cannot outgrow the budget before a mount exists to enforce one.
    #[test]
    fn a_restore_over_its_grant_is_refused() {
        let directory = tempfile::TempDir::new().unwrap();
        let archive = packed(directory.path(), 2 * 1024 * 1024);

        let refused = directory.path().join("refused");
        assert!(unpack_capped(&archive, &refused, 1024 * 1024).is_err());

        let allowed = directory.path().join("allowed");
        assert!(unpack_capped(&archive, &allowed, 4 * 1024 * 1024).is_ok());
        assert!(allowed.join("payload").is_file());
    }
}
