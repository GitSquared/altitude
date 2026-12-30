use std::{
    error::Error,
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncWriteExt},
};

mod gcs;
mod local;
mod s3;

#[cfg(test)]
mod gcs_tests;

pub(crate) use gcs::{GcsConfig, GcsStore};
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
    /// The provider's immutable version token for the object (a GCS object
    /// generation), when it gives one. A read or delete names it so a replaced
    /// object is refused rather than served or destroyed. Absent for stores
    /// that have only one version of a name, such as the S3 path as written.
    pub version: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CheckpointRef {
    Local(PathBuf),
    Blob {
        store: String,
        key: String,
        checksum: Option<CheckpointChecksum>,
    },
    /// A fragment that named our manifest but did not decode. It is a distinct
    /// variant so every integrity path fails closed rather than silently reading
    /// it as a legacy, unverified reference.
    Malformed {
        store: String,
        key: String,
        fragment: String,
    },
}

/// Whether a `#` fragment is one of ours. The encoder always writes `blake3`
/// first, so any pair named `blake3` is a manifest attempt that must decode or
/// be refused; anything else is part of a legacy object name.
fn looks_like_manifest(fragment: &str) -> bool {
    fragment == "blake3" || fragment.starts_with("blake3=") || fragment.contains("&blake3=")
}

impl CheckpointChecksum {
    fn encode(&self) -> String {
        let mut fragment = format!("blake3={}&length={}", self.blake3, self.length);
        if let Some(sha256) = &self.sha256 {
            fragment.push_str("&sha256=");
            fragment.push_str(sha256);
        }
        if let Some(version) = &self.version {
            fragment.push_str("&version=");
            fragment.push_str(version);
        }
        fragment
    }

    fn decode(fragment: &str) -> Option<Self> {
        let (mut blake3, mut length, mut sha256, mut version) = (None, None, None, None);
        for pair in fragment.split('&') {
            let (name, value) = pair.split_once('=')?;
            match name {
                "blake3" => {
                    if blake3.is_some()
                        || value.len() != 64
                        || !value.bytes().all(|byte| byte.is_ascii_hexdigit())
                    {
                        return None;
                    }
                    blake3 = Some(value.to_owned());
                }
                "length" => {
                    if length.is_some() {
                        return None;
                    }
                    let parsed = value.parse::<u64>().ok()?;
                    if parsed == 0 {
                        return None;
                    }
                    length = Some(parsed);
                }
                "sha256" => {
                    if sha256.is_some()
                        || STANDARD
                            .decode(value)
                            .map(|bytes| bytes.len() != 32)
                            .unwrap_or(true)
                    {
                        return None;
                    }
                    sha256 = Some(value.to_owned());
                }
                "version" => {
                    if version.is_some()
                        || value.is_empty()
                        || !value.bytes().all(|byte| {
                            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
                        })
                    {
                        return None;
                    }
                    version = Some(value.to_owned());
                }
                _ => return None,
            }
        }
        Some(Self {
            blake3: blake3?,
            length: length?,
            sha256,
            version,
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
            let store = scheme.to_owned();
            if let Some((key, fragment)) = rest.split_once('#')
                && looks_like_manifest(fragment)
            {
                return match CheckpointChecksum::decode(fragment) {
                    Some(checksum) => Self::Blob {
                        store,
                        key: key.to_owned(),
                        checksum: Some(checksum),
                    },
                    None => Self::Malformed {
                        store,
                        key: key.to_owned(),
                        fragment: fragment.to_owned(),
                    },
                };
            }
            return Self::Blob {
                store,
                key: rest.to_owned(),
                checksum: None,
            };
        }
        Self::Local(PathBuf::from(reference))
    }

    pub(crate) fn checksum(&self) -> Option<&CheckpointChecksum> {
        match self {
            Self::Blob { checksum, .. } => checksum.as_ref(),
            Self::Local(_) | Self::Malformed { .. } => None,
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
            other => other,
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
            Self::Malformed { .. } => None,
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
            Self::Malformed {
                store,
                key,
                fragment,
            } => write!(formatter, "{store}:{key}#{fragment}"),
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

/// Check a file against a durable manifest by streaming it: the length, the
/// blake3 identity and, when recorded, the provider SHA-256. It allocates only a
/// fixed buffer, so a several-GB artifact costs no more than a small one.
async fn verify_file(
    path: &Path,
    checksum: &CheckpointChecksum,
) -> Result<(), CheckpointStoreError> {
    let mismatch = || {
        CheckpointStoreError::new(format!(
            "{} did not match its recorded checksum",
            path.display()
        ))
    };
    let mut file = File::open(path)
        .await
        .map_err(|error| CheckpointStoreError::new(format!("{}: {error}", path.display())))?;
    if file
        .metadata()
        .await
        .map_err(|error| CheckpointStoreError::new(format!("{}: {error}", path.display())))?
        .len()
        != checksum.length
    {
        return Err(mismatch());
    }
    let mut blake3 = blake3::Hasher::new();
    let mut sha256 = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let read = file
            .read(&mut buffer)
            .await
            .map_err(|error| CheckpointStoreError::new(format!("{}: {error}", path.display())))?;
        if read == 0 {
            break;
        }
        blake3.update(&buffer[..read]);
        if checksum.sha256.is_some() {
            sha256.update(&buffer[..read]);
        }
    }
    if blake3.finalize().to_hex().to_string() != checksum.blake3 {
        return Err(mismatch());
    }
    if let Some(expected) = &checksum.sha256
        && STANDARD.encode(sha256.finalize()) != *expected
    {
        return Err(mismatch());
    }
    Ok(())
}

async fn write_body(
    mut response: reqwest::Response,
    partial: &Path,
) -> Result<(), CheckpointStoreError> {
    let mut file = File::create(partial)
        .await
        .map_err(|error| CheckpointStoreError::new(format!("{}: {error}", partial.display())))?;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| CheckpointStoreError::new(format!("{}: {error}", partial.display())))?
    {
        AsyncWriteExt::write_all(&mut file, &chunk)
            .await
            .map_err(|error| {
                CheckpointStoreError::new(format!("{}: {error}", partial.display()))
            })?;
    }
    AsyncWriteExt::flush(&mut file)
        .await
        .map_err(|error| CheckpointStoreError::new(format!("{}: {error}", partial.display())))?;
    Ok(())
}

/// The origin and path of an endpoint, without a trailing slash, so two
/// spellings of the same endpoint fingerprint alike.
fn canonical_endpoint(endpoint: &str) -> Result<String, CheckpointStoreError> {
    let url = url::Url::parse(endpoint)
        .map_err(|error| CheckpointStoreError::new(format!("{endpoint}: {error}")))?;
    let origin = url.origin().ascii_serialization();
    let path = url.path().trim_end_matches('/');
    Ok(format!("{origin}{path}"))
}

/// A short, stable name for the store a reference belongs to, so repointing at
/// another endpoint or bucket is refused rather than read against the wrong one.
fn store_fingerprint(endpoint: &str, bucket: &str) -> Result<String, CheckpointStoreError> {
    let canonical = canonical_endpoint(endpoint)?;
    let digest = blake3::hash(format!("{canonical}\n{bucket}").as_bytes()).to_hex();
    Ok(digest[..12].to_owned())
}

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
        let store = match reference {
            CheckpointRef::Blob { store, .. } => store,
            CheckpointRef::Malformed { .. } => {
                return Err(CheckpointStoreError::new(format!(
                    "{reference} is a malformed checkpoint reference"
                )));
            }
            CheckpointRef::Local(_) => return Ok(None),
        };
        match &self.blob {
            Some(blob) if blob.name() == store => Ok(Some(blob)),
            _ => Err(CheckpointStoreError::new(format!(
                "no configured checkpoint store holds {reference}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    use super::{CheckpointChecksum, CheckpointRef};

    fn checksum(sha256: Option<String>, version: Option<String>) -> CheckpointChecksum {
        CheckpointChecksum {
            blake3: "a".repeat(64),
            sha256,
            length: 7,
            version,
        }
    }

    #[test]
    fn a_valid_manifest_round_trips() {
        for sha256 in [None, Some(STANDARD.encode([0u8; 32]))] {
            for version in [None, Some("1723837424093123".to_owned())] {
                let reference = CheckpointRef::Blob {
                    store: "s3".into(),
                    key: "identity/task-1".into(),
                    checksum: Some(checksum(sha256.clone(), version)),
                };
                let rendered = reference.to_string();
                assert_eq!(CheckpointRef::parse(&rendered), reference);
                assert_eq!(
                    CheckpointRef::parse(&rendered).file_name().as_deref(),
                    Some("task-1")
                );
            }
        }
    }

    #[test]
    fn a_recognized_but_malformed_manifest_fails_closed() {
        let hex = "a".repeat(64);
        let cases = [
            format!("s3:identity/task-1#blake3={}&length=7", "zz".repeat(32)),
            format!("s3:identity/task-1#blake3={}", &hex[..63]),
            format!("s3:identity/task-1#blake3={hex}&length=0"),
            format!("s3:identity/task-1#blake3={hex}"),
            format!("s3:identity/task-1#blake3={hex}&length=7&blake3={hex}"),
            format!("s3:identity/task-1#blake3={hex}&length=7&unknown=1"),
            format!("s3:identity/task-1#blake3={hex}&length=7&sha256=not-base64"),
            format!("s3:identity/task-1#blake3={hex}&length=7&version="),
            format!("s3:identity/task-1#blake3={hex}&length=7&version=a&b"),
            format!("s3:identity/task-1#blake3={hex}&length=7&version=ok&version=again"),
        ];
        for case in cases {
            let reference = CheckpointRef::parse(&case);
            assert!(
                matches!(reference, CheckpointRef::Malformed { .. }),
                "{case} parsed as {reference:?}"
            );
            assert!(reference.checksum().is_none());
            assert!(reference.file_name().is_none());
            // The original string survives so a refusal names what it refused.
            assert_eq!(reference.to_string(), case);
        }
    }

    #[test]
    fn a_legacy_hash_in_an_object_name_is_preserved() {
        let reference = CheckpointRef::parse("s3:identity/name#revision");
        match &reference {
            CheckpointRef::Blob { key, checksum, .. } => {
                assert_eq!(key, "identity/name#revision");
                assert!(checksum.is_none());
            }
            other => panic!("expected a blob, got {other:?}"),
        }
        assert_eq!(reference.to_string(), "s3:identity/name#revision");
        assert_eq!(CheckpointRef::parse(&reference.to_string()), reference);
    }
}
