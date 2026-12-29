use std::{
    error::Error,
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
};

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};

mod local;
mod s3;

pub(crate) use local::LocalStore;
pub(crate) use s3::{S3Config, S3Store};

/// Which way a remote worker moves one artifact. A capability is issued for
/// exactly one direction and one object, never for the store at large.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TransferDirection {
    Upload,
    Download,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TransferMethod {
    Put,
    Get,
}

/// A provider-neutral, short-lived capability for a remote worker to move
/// exactly one checkpoint object directly to or from the configured store. The
/// coordinator carries none of the bytes and never hands out a credential that
/// reaches beyond this one object and operation.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CheckpointTransfer {
    pub method: TransferMethod,
    pub url: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<(String, String)>,
    pub length: u64,
    /// The provider-enforced checksum of the artifact (base64 SHA-256), which a
    /// PUT must match and a GET must verify.
    pub checksum: String,
    pub expires_at_ms: i64,
}

// A capability URL is a bearer secret for one object until it expires, so it is
// never rendered in a log, a trace or a persisted error.
impl fmt::Debug for CheckpointTransfer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CheckpointTransfer")
            .field("method", &self.method)
            .field("url", &"<redacted>")
            .field("headers", &self.headers)
            .field("length", &self.length)
            .field("checksum", &self.checksum)
            .field("expires_at_ms", &self.expires_at_ms)
            .finish()
    }
}

/// What the provider itself committed for an object, read without downloading
/// the bytes, so a coordinator can validate a worker's claim of what it stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CommittedCheckpoint {
    pub length: u64,
    /// The provider-computed, provider-enforced checksum (base64 SHA-256).
    pub checksum: String,
}

/// The artifact a transfer is scoped to.
#[derive(Clone, Debug)]
pub(crate) struct TransferArtifact {
    pub length: u64,
    pub checksum: String,
}

/// The durable proof that a checkpoint reference names the artifact it was
/// recorded with. It travels inside the reference string, so the existing
/// event log and its projection persist it without a schema change; a reference
/// written before it existed parses with no checksum and keeps the old path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CheckpointChecksum {
    /// blake3 hex, the identity used for the object key and an inline restore.
    pub blake3: String,
    /// base64url SHA-256 the provider committed and enforces, for out-of-band.
    pub sha256: Option<String>,
    pub length: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CheckpointRef {
    Local(PathBuf),
    Blob {
        store: String,
        key: String,
        checksum: Option<CheckpointChecksum>,
    },
}

impl CheckpointChecksum {
    fn encode(&self) -> String {
        let mut fragment = format!("blake3={}&length={}", self.blake3, self.length);
        if let Some(sha256) = &self.sha256 {
            fragment.push_str("&sha256=");
            fragment.push_str(sha256);
        }
        fragment
    }

    fn decode(fragment: &str) -> Option<Self> {
        let (mut blake3, mut length, mut sha256) = (None, None, None);
        for pair in fragment.split('&') {
            let (name, value) = pair.split_once('=')?;
            match name {
                "blake3" => blake3 = Some(value.to_owned()),
                "length" => length = value.parse::<u64>().ok(),
                "sha256" => sha256 = Some(value.to_owned()),
                _ => return None,
            }
        }
        Some(Self {
            blake3: blake3?,
            length: length?,
            sha256,
        })
    }
}

impl CheckpointRef {
    pub(crate) fn parse(reference: &str) -> Self {
        // A scheme is a lowercase word before a colon; a Unix path has no colon at all
        // and a Windows drive is a single letter, so neither is mistaken for a store.
        if let Some((scheme, rest)) = reference.split_once(':')
            && scheme.len() > 1
            && !rest.is_empty()
            && scheme.chars().all(|letter| {
                letter.is_ascii_lowercase() || letter.is_ascii_digit() || letter == '-'
            })
        {
            let (key, checksum) = match rest.split_once('#') {
                Some((key, fragment)) => (key, CheckpointChecksum::decode(fragment)),
                None => (rest, None),
            };
            return Self::Blob {
                store: scheme.to_owned(),
                key: key.to_owned(),
                checksum,
            };
        }
        Self::Local(PathBuf::from(reference))
    }

    pub(crate) fn checksum(&self) -> Option<&CheckpointChecksum> {
        match self {
            Self::Blob { checksum, .. } => checksum.as_ref(),
            Self::Local(_) => None,
        }
    }

    /// Carry the durable proof of the artifact with the reference.
    pub(crate) fn with_checksum(self, checksum: CheckpointChecksum) -> Self {
        match self {
            Self::Blob { store, key, .. } => Self::Blob {
                store,
                key,
                checksum: Some(checksum),
            },
            local => local,
        }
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
            Self::Blob {
                store,
                key,
                checksum,
            } => {
                write!(formatter, "{store}:{key}")?;
                if let Some(checksum) = checksum {
                    write!(formatter, "#{}", checksum.encode())?;
                }
                Ok(())
            }
        }
    }
}

pub(crate) trait CheckpointStore: Send + Sync + 'static {
    fn staging_dir(&self) -> &Path;

    fn name(&self) -> &str;

    /// A short-lived capability for a remote worker to move exactly the artifact
    /// named by `reference` and `artifact`. A store that has no out-of-band
    /// transport answers `None` and the caller carries the bytes itself.
    fn authorize_transfer(
        &self,
        direction: TransferDirection,
        reference: &CheckpointRef,
        artifact: &TransferArtifact,
        lifetime_secs: u64,
    ) -> BoxFuture<'static, Result<Option<CheckpointTransfer>, CheckpointStoreError>> {
        let _ = (direction, reference, artifact, lifetime_secs);
        Box::pin(async { Ok(None) })
    }

    /// The reference this store would record for `key`, without moving bytes.
    fn reference_for(&self, key: &str) -> Result<CheckpointRef, CheckpointStoreError> {
        let _ = key;
        Err(CheckpointStoreError::new(
            "this store has no out-of-band object keys",
        ))
    }

    /// What the provider committed for an object, without downloading it. A
    /// store that cannot answer (or has not committed the object) answers `None`.
    fn committed(
        &self,
        reference: &CheckpointRef,
    ) -> BoxFuture<'static, Result<Option<CommittedCheckpoint>, CheckpointStoreError>> {
        let _ = reference;
        Box::pin(async { Ok(None) })
    }

    fn put(
        &self,
        staged: PathBuf,
        key: &str,
    ) -> BoxFuture<'static, Result<CheckpointRef, CheckpointStoreError>>;

    fn get(
        &self,
        reference: &CheckpointRef,
    ) -> BoxFuture<'static, Result<PathBuf, CheckpointStoreError>>;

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
    // Out-of-band transfer is opt-in: a deployment whose store is only reachable
    // through the coordinator (a loopback bridge, a local mount) keeps the
    // bounded inline path.
    out_of_band: bool,
}

impl Checkpoints {
    pub(crate) fn local(directory: PathBuf) -> Self {
        Self {
            local: LocalStore::new(directory),
            blob: None,
            out_of_band: false,
        }
    }

    pub(crate) fn with_blob(mut self, store: Arc<dyn CheckpointStore>) -> Self {
        self.blob = Some(store);
        self
    }

    pub(crate) fn with_out_of_band(mut self, out_of_band: bool) -> Self {
        self.out_of_band = out_of_band;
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

    /// Only the configured blob store can move a checkpoint out of band; a
    /// local checkpoint is already wherever the coordinator is. The capability is
    /// issued only when the deployment has explicitly opted in.
    pub(crate) async fn authorize_transfer(
        &self,
        direction: TransferDirection,
        reference: &CheckpointRef,
        artifact: &TransferArtifact,
        lifetime_secs: u64,
    ) -> Result<Option<CheckpointTransfer>, CheckpointStoreError> {
        if !self.out_of_band {
            return Ok(None);
        }
        match self.store_for(reference)? {
            Some(blob) => {
                blob.authorize_transfer(direction, reference, artifact, lifetime_secs)
                    .await
            }
            None => Ok(None),
        }
    }

    pub(crate) async fn committed(
        &self,
        reference: &CheckpointRef,
    ) -> Result<Option<CommittedCheckpoint>, CheckpointStoreError> {
        match self.store_for(reference)? {
            Some(blob) => blob.committed(reference).await,
            None => Ok(None),
        }
    }

    /// The reference a blob key would have, without moving the bytes.
    pub(crate) fn reference_for(&self, key: &str) -> Result<CheckpointRef, CheckpointStoreError> {
        match &self.blob {
            Some(blob) => blob.reference_for(key),
            None => Err(CheckpointStoreError::new(
                "no configured checkpoint store holds an out-of-band object",
            )),
        }
    }

    pub(crate) fn has_blob(&self) -> bool {
        self.blob.is_some()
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
