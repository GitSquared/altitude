use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use futures_util::future::BoxFuture;

use super::{CheckpointRef, CheckpointStore, CheckpointStoreError};

// The checkpoint store every installation has: a directory on this machine. An engine
// writes a capture into it and names it atomically, so storing one is confirming it
// landed. A microVM snapshot is a directory its runtime indexes in place, which is why
// the directory, and not a moved copy, is what a resume reads.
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

    fn name(&self) -> &str {
        "local"
    }

    fn put(
        &self,
        staged: PathBuf,
        _key: &str,
    ) -> BoxFuture<'static, Result<CheckpointRef, CheckpointStoreError>> {
        let directory = self.directory.clone();
        Box::pin(async move {
            if !staged.starts_with(&directory) || !staged.exists() {
                return Err(CheckpointStoreError::new(format!(
                    "the staged checkpoint is not in the store: {}",
                    staged.display()
                )));
            }
            Ok(CheckpointRef::Local(staged))
        })
    }

    fn get(
        &self,
        reference: &CheckpointRef,
    ) -> BoxFuture<'static, Result<PathBuf, CheckpointStoreError>> {
        let reference = reference.clone();
        Box::pin(async move {
            let CheckpointRef::Local(path) = reference else {
                return Err(CheckpointStoreError::new(
                    "the local store does not hold a blob reference",
                ));
            };
            Ok(path)
        })
    }

    // The recorder removes a local checkpoint through the engine that captured it,
    // because a microVM snapshot needs the runtime's own removal. This is the plain
    // filesystem answer for a local file, kept so a store always owns its artifacts.
    fn remove(
        &self,
        reference: &CheckpointRef,
    ) -> BoxFuture<'static, Result<(), CheckpointStoreError>> {
        let reference = reference.clone();
        Box::pin(async move {
            let CheckpointRef::Local(path) = reference else {
                return Err(CheckpointStoreError::new(
                    "the local store does not hold a blob reference",
                ));
            };
            match fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    match fs::remove_dir_all(&path) {
                        Ok(()) => Ok(()),
                        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
                        Err(error) => Err(CheckpointStoreError::new(format!(
                            "{}: {error}",
                            path.display()
                        ))),
                    }
                }
                Err(error) if error.kind() == ErrorKind::IsADirectory => fs::remove_dir_all(&path)
                    .map_err(|error| {
                        CheckpointStoreError::new(format!("{}: {error}", path.display()))
                    }),
                Err(error) => Err(CheckpointStoreError::new(format!(
                    "{}: {error}",
                    path.display()
                ))),
            }
        })
    }
}
