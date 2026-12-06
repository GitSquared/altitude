use std::{
    error::Error,
    fmt,
    path::{Path, PathBuf},
};

use futures_util::future::BoxFuture;

// A checkpoint store owns where a task's checkpoint artifacts live and answers the
// reference a resume reads from. `staging_dir` is the one directory an engine writes
// a capture into; `put` makes that capture durable and returns the path the record
// carries. The local store is a directory on this machine, so a capture written
// there is already stored; a remote store will upload the same staged artifact and
// answer with the object it became.
pub(crate) trait CheckpointStore: Send + Sync + 'static {
    fn staging_dir(&self) -> &Path;

    // Called after a capture is staged and before the task's record names it. A
    // failure here means the artifact is not the task's yet, so the caller keeps the
    // source it was taken from. The staged artifact is left where it is either way.
    fn put(
        &self,
        staged: PathBuf,
        key: &str,
    ) -> BoxFuture<'static, Result<PathBuf, CheckpointStoreError>>;
}

#[derive(Debug)]
pub(crate) struct CheckpointStoreError(String);

impl CheckpointStoreError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for CheckpointStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Error for CheckpointStoreError {}

#[derive(Clone)]
pub(crate) struct LocalStore {
    directory: PathBuf,
}

impl LocalStore {
    pub(crate) fn new(directory: PathBuf) -> Self {
        Self { directory }
    }
}

impl CheckpointStore for LocalStore {
    fn staging_dir(&self) -> &Path {
        &self.directory
    }

    fn put(
        &self,
        staged: PathBuf,
        _key: &str,
    ) -> BoxFuture<'static, Result<PathBuf, CheckpointStoreError>> {
        let directory = self.directory.clone();
        Box::pin(async move {
            // An engine writes a capture into the store's own directory and names it
            // atomically: a local checkpoint is a file, or a microVM snapshot directory
            // its runtime indexes and would not follow to a new path. So storing one is
            // confirming it landed, and the directory that holds the name is where a
            // resume reads it.
            if !staged.starts_with(&directory) || !staged.exists() {
                return Err(CheckpointStoreError::new(format!(
                    "the staged checkpoint is not in the store: {}",
                    staged.display()
                )));
            }
            Ok(staged)
        })
    }
}
