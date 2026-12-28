use std::{
    error::Error,
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
};

use futures_util::future::BoxFuture;

mod local;
mod s3;

pub(crate) use local::LocalStore;
pub(crate) use s3::{S3Config, S3Store};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CheckpointRef {
    Local(PathBuf),
    Blob { store: String, key: String },
}

impl CheckpointRef {
    pub(crate) fn parse(reference: &str) -> Self {
        // A scheme is a lowercase word before a colon; a Unix path has no colon at all
        // and a Windows drive is a single letter, so neither is mistaken for a store.
        if let Some((scheme, key)) = reference.split_once(':')
            && scheme.len() > 1
            && !key.is_empty()
            && scheme.chars().all(|letter| {
                letter.is_ascii_lowercase() || letter.is_ascii_digit() || letter == '-'
            })
        {
            return Self::Blob {
                store: scheme.to_owned(),
                key: key.to_owned(),
            };
        }
        Self::Local(PathBuf::from(reference))
    }

    pub(crate) fn file_name(&self) -> Option<String> {
        match self {
            Self::Local(path) => path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned()),
            Self::Blob { key, .. } => key
                .rsplit('/')
                .next()
                .filter(|name| !name.is_empty())
                .map(str::to_owned),
        }
    }
}

impl fmt::Display for CheckpointRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local(path) => formatter.write_str(&path.to_string_lossy()),
            Self::Blob { store, key } => write!(formatter, "{store}:{key}"),
        }
    }
}

pub(crate) trait CheckpointStore: Send + Sync + 'static {
    fn staging_dir(&self) -> &Path;

    // The scheme this store's references carry, so a reference written by an earlier
    // process is answered only by the store that names it.
    fn name(&self) -> &str;

    fn put(
        &self,
        staged: PathBuf,
        key: &str,
    ) -> BoxFuture<'static, Result<CheckpointRef, CheckpointStoreError>>;

    // Put a stored checkpoint back on this machine and answer the path it landed at.
    fn get(
        &self,
        reference: &CheckpointRef,
    ) -> BoxFuture<'static, Result<PathBuf, CheckpointStoreError>>;

    // Forget a stored checkpoint. This is called only for a reference the record no
    // longer holds, so a failure is reported and never loses an artifact a task names.
    fn remove(
        &self,
        reference: &CheckpointRef,
    ) -> BoxFuture<'static, Result<(), CheckpointStoreError>>;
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

pub(crate) struct Checkpoints {
    local: LocalStore,
    blob: Option<Arc<dyn CheckpointStore>>,
}

impl Checkpoints {
    pub(crate) fn local(directory: PathBuf) -> Self {
        Self {
            local: LocalStore::new(directory),
            blob: None,
        }
    }

    pub(crate) fn with_blob(mut self, store: Arc<dyn CheckpointStore>) -> Self {
        self.blob = Some(store);
        self
    }

    pub(crate) fn staging_dir(&self) -> &Path {
        self.local.staging_dir()
    }

    pub(crate) async fn put(
        &self,
        staged: PathBuf,
        key: &str,
        is_portable: bool,
    ) -> Result<CheckpointRef, CheckpointStoreError> {
        match (is_portable, &self.blob) {
            (true, Some(blob)) => blob.put(staged, key).await,
            _ => self.local.put(staged, key).await,
        }
    }

    pub(crate) async fn get(
        &self,
        reference: &CheckpointRef,
    ) -> Result<PathBuf, CheckpointStoreError> {
        match self.store_for(reference)? {
            Some(blob) => blob.get(reference).await,
            None => self.local.get(reference).await,
        }
    }

    pub(crate) async fn remove(
        &self,
        reference: &CheckpointRef,
    ) -> Result<(), CheckpointStoreError> {
        match self.store_for(reference)? {
            Some(blob) => blob.remove(reference).await,
            None => self.local.remove(reference).await,
        }
    }

    fn store_for(
        &self,
        reference: &CheckpointRef,
    ) -> Result<Option<&Arc<dyn CheckpointStore>>, CheckpointStoreError> {
        let CheckpointRef::Blob { store, .. } = reference else {
            return Ok(None);
        };
        match &self.blob {
            Some(blob) if blob.name() == store => Ok(Some(blob)),
            _ => Err(CheckpointStoreError::new(format!(
                "no configured checkpoint store holds {reference}"
            ))),
        }
    }
}
