use std::{
    error::Error,
    fmt, fs as std_fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use async_compression::{tokio::bufread::ZstdDecoder, zstd::DParameter};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::future::BoxFuture;
use md5::Md5;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
};

use crate::{
    isolation::{capacity::available_bytes, private_directory},
    vcs::now_ms,
};

mod gcs;
mod gcs_sign;
mod local;
mod s3;

#[cfg(test)]
mod gcs_tests;

pub(crate) use gcs::{GcsConfig, GcsStore};
// The token and signing seams are injected only by the GCS capability fixture.
#[cfg(test)]
pub(crate) use gcs::{AccessToken, AccessTokenProvider};
#[cfg(test)]
pub(crate) use gcs_sign::BlobSigner;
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

/// The hash a provider itself computes and enforces over an object's bytes. The
/// coordinator never trusts a checksum a worker merely claims: the value a
/// capability is bound to is the one the chosen provider reports back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ChecksumAlgorithm {
    /// base64 SHA-256, the checksum an S3-compatible store enforces.
    #[default]
    Sha256,
    /// base64 MD5, the checksum GCS computes and validates.
    Md5,
}

/// How a stored checkpoint object's bytes are encoded. Raw is the legacy
/// format and is never written into a reference, so old references stay
/// byte-identical; a compressed object names its codec and expanded length
/// explicitly so restore never guesses from a name.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CapsuleCodec {
    #[default]
    Raw,
    Zstd,
}

impl CapsuleCodec {
    pub(crate) fn is_raw(&self) -> bool {
        matches!(self, Self::Raw)
    }
}

impl ChecksumAlgorithm {
    /// Whether `value` is a well-formed base64 checksum of this algorithm, so a
    /// malformed claim is refused before it reaches a request or a manifest.
    pub(crate) fn accepts(&self, value: &str) -> bool {
        let width = match self {
            Self::Sha256 => 32,
            Self::Md5 => 16,
        };
        STANDARD
            .decode(value)
            .map(|bytes| bytes.len() == width)
            .unwrap_or(false)
    }
}

/// A provider-computed checksum together with the algorithm that produced it.
/// It is what a durable manifest records and what a commit compares, so the
/// same provider value can never be replayed under the wrong algorithm.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProviderChecksum {
    pub algorithm: ChecksumAlgorithm,
    pub value: String,
}

impl ProviderChecksum {
    /// The one provider checksum a wire message names, from the two algorithm
    /// fields that stay source-compatible with the S3-only protocol. Exactly one
    /// must be present and well-formed; anything else is refused.
    pub(crate) fn from_fields(sha256: Option<&str>, md5: Option<&str>) -> Option<Self> {
        let checksum = match (sha256, md5) {
            (Some(value), None) => Self {
                algorithm: ChecksumAlgorithm::Sha256,
                value: value.to_owned(),
            },
            (None, Some(value)) => Self {
                algorithm: ChecksumAlgorithm::Md5,
                value: value.to_owned(),
            },
            _ => return None,
        };
        checksum
            .algorithm
            .accepts(&checksum.value)
            .then_some(checksum)
    }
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
    /// The provider-enforced checksum of the artifact (base64), which a PUT must
    /// match and a GET must verify.
    pub checksum: String,
    #[serde(default, skip_serializing_if = "is_sha256")]
    pub algorithm: ChecksumAlgorithm,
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
            .field("algorithm", &self.algorithm)
            .field("expires_at_ms", &self.expires_at_ms)
            .finish()
    }
}

/// What the provider itself committed for an object, read without downloading
/// the bytes, so a coordinator can validate a worker's claim of what it stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CommittedCheckpoint {
    pub length: u64,
    /// The provider-computed, provider-enforced checksum (base64).
    pub checksum: String,
    pub algorithm: ChecksumAlgorithm,
    /// The provider's immutable version token (a GCS object generation), when it
    /// gives one, so the durable manifest can pin later reads and deletes.
    pub version: Option<String>,
}

/// The artifact a transfer is scoped to.
#[derive(Clone, Debug)]
pub(crate) struct TransferArtifact {
    pub length: u64,
    pub checksum: String,
    pub algorithm: ChecksumAlgorithm,
}

/// A `#` fragment this encoder writes is byte-stable for the S3-only protocol: a
/// reference with no provider checksum is unchanged, and S3's `sha256` pair
/// keeps its exact spelling. Only a new algorithm adds a pair.
fn is_sha256(algorithm: &ChecksumAlgorithm) -> bool {
    matches!(algorithm, ChecksumAlgorithm::Sha256)
}

/// The durable proof that a checkpoint reference names the artifact it was
/// recorded with. It travels inside the reference string, so the existing
/// event log and its projection persist it without a schema change; a reference
/// written before it existed parses with no checksum and keeps the old path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CheckpointChecksum {
    /// blake3 hex, the identity used for the object key and an inline restore.
    pub blake3: String,
    /// base64 SHA-256 the provider committed and enforces, for an S3 out-of-band
    /// reference. At most one of `sha256`/`md5` is ever set.
    pub sha256: Option<String>,
    /// base64 MD5 the provider committed and enforces, for a GCS out-of-band
    /// reference. It is the provider's own checksum, never user metadata.
    pub md5: Option<String>,
    pub length: u64,
    /// How the stored object's bytes are encoded. Raw omits both this and
    /// `expanded_length` from the fragment, keeping legacy references stable.
    pub codec: CapsuleCodec,
    /// The uncompressed size of a compressed object, bounded separately at
    /// restore so a decompression bomb cannot expand past the configured limit.
    pub expanded_length: Option<u64>,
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
        if let Some(md5) = &self.md5 {
            fragment.push_str("&md5=");
            fragment.push_str(md5);
        }
        if self.codec == CapsuleCodec::Zstd {
            let expanded = self
                .expanded_length
                .expect("a zstd manifest carries its expanded length");
            fragment.push_str("&codec=zstd&expanded=");
            fragment.push_str(&expanded.to_string());
        }
        if let Some(version) = &self.version {
            fragment.push_str("&version=");
            fragment.push_str(version);
        }
        fragment
    }

    /// The one provider checksum this manifest records, if any. A manifest with
    /// both fields set did not come from this encoder and is treated as absent.
    pub(crate) fn provider_checksum(&self) -> Option<ProviderChecksum> {
        ProviderChecksum::from_fields(self.sha256.as_deref(), self.md5.as_deref())
    }

    /// Record a provider checksum the coordinator itself validated, preserving
    /// the immutable version (generation) the provider reported.
    pub(crate) fn with_provider(
        mut self,
        provider: &ProviderChecksum,
        version: Option<String>,
    ) -> Self {
        self.sha256 = None;
        self.md5 = None;
        match provider.algorithm {
            ChecksumAlgorithm::Sha256 => self.sha256 = Some(provider.value.clone()),
            ChecksumAlgorithm::Md5 => self.md5 = Some(provider.value.clone()),
        }
        self.version = version;
        self
    }

    fn decode(fragment: &str) -> Option<Self> {
        let (mut blake3, mut length, mut sha256, mut md5, mut version) =
            (None, None, None, None, None);
        let (mut codec, mut expanded) = (None, None);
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
                "md5" => {
                    if md5.is_some()
                        || STANDARD
                            .decode(value)
                            .map(|bytes| bytes.len() != 16)
                            .unwrap_or(true)
                    {
                        return None;
                    }
                    md5 = Some(value.to_owned());
                }
                "codec" => {
                    if codec.is_some() {
                        return None;
                    }
                    codec = Some(match value {
                        "raw" => CapsuleCodec::Raw,
                        "zstd" => CapsuleCodec::Zstd,
                        _ => return None,
                    });
                }
                "expanded" => {
                    if expanded.is_some() {
                        return None;
                    }
                    let parsed = value.parse::<u64>().ok()?;
                    if parsed == 0 {
                        return None;
                    }
                    expanded = Some(parsed);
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
        // The two provider checksums are mutually exclusive: a manifest naming
        // both, or neither value being well-formed, is not one this encoder wrote.
        if sha256.is_some() && md5.is_some() {
            return None;
        }
        let length = length?;
        let codec = codec.unwrap_or(CapsuleCodec::Raw);
        match codec {
            CapsuleCodec::Raw => {
                if expanded.is_some() {
                    return None;
                }
            }
            CapsuleCodec::Zstd => {
                if expanded.is_none_or(|expanded| expanded < length) {
                    return None;
                }
            }
        }
        Some(Self {
            blake3: blake3?,
            length,
            sha256,
            md5,
            codec,
            expanded_length: expanded,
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

    /// The provider checksum algorithm out-of-band capabilities for this store
    /// are bound to. A store that cannot answer keeps the default.
    fn checksum_algorithm(&self) -> ChecksumAlgorithm {
        ChecksumAlgorithm::Sha256
    }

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

pub(crate) const CHECKPOINT_ZSTD_WINDOW_LOG: u32 = 23;

pub(crate) fn ensure_disk_space(path: &Path, needed: u64) -> Result<(), CheckpointStoreError> {
    let mut directory = path.parent().unwrap_or(path);
    while !directory.exists() {
        let Some(parent) = directory.parent() else {
            return Err(CheckpointStoreError::new(
                "could not determine free disk space for the checkpoint",
            ));
        };
        directory = parent;
    }
    let available = available_bytes(directory).ok_or_else(|| {
        CheckpointStoreError::new("could not determine free disk space for the checkpoint")
    })?;
    if available < needed {
        return Err(CheckpointStoreError::new(
            "not enough free disk space to restore the checkpoint",
        ));
    }
    Ok(())
}

/// Stream-decompress a verified stored checkpoint into `destination`, enforcing
/// the declared expanded length exactly and failing closed on corruption,
/// truncation, trailing data, an out-of-bound length, or insufficient disk.
/// The caller has already verified the stored bytes against their checksum.
pub(crate) async fn decompress_checkpoint(
    source: &Path,
    destination: &Path,
    expanded_length: u64,
    max_expanded: u64,
) -> Result<(), CheckpointStoreError> {
    if expanded_length == 0 || expanded_length > max_expanded {
        return Err(CheckpointStoreError::new(
            "the checkpoint's expanded length is outside its bound",
        ));
    }
    ensure_disk_space(destination, expanded_length)?;
    let mut partial = PartialFile::new(destination);
    let input =
        BufReader::new(File::open(source).await.map_err(|error| {
            CheckpointStoreError::new(format!("{}: {error}", source.display()))
        })?);
    let decoder = ZstdDecoder::with_params(
        input,
        &[DParameter::window_log_max(CHECKPOINT_ZSTD_WINDOW_LOG)],
    );
    let mut bounded = decoder.take(expanded_length.saturating_add(1));
    let mut output = File::create(destination).await.map_err(|error| {
        CheckpointStoreError::new(format!("{}: {error}", destination.display()))
    })?;
    let mut written = 0u64;
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let read = bounded
            .read(&mut buffer)
            .await
            .map_err(|error| CheckpointStoreError::new(format!("{}: {error}", source.display())))?;
        if read == 0 {
            break;
        }
        written += read as u64;
        if written > expanded_length {
            return Err(CheckpointStoreError::new(
                "the restored checkpoint expanded beyond its recorded length",
            ));
        }
        output.write_all(&buffer[..read]).await.map_err(|error| {
            CheckpointStoreError::new(format!("{}: {error}", destination.display()))
        })?;
    }
    output.flush().await.map_err(|error| {
        CheckpointStoreError::new(format!("{}: {error}", destination.display()))
    })?;
    drop(output);
    if written != expanded_length {
        return Err(CheckpointStoreError::new(
            "the restored checkpoint did not expand to its recorded length",
        ));
    }
    let mut input = bounded.into_inner().into_inner();
    if !input.buffer().is_empty() {
        return Err(CheckpointStoreError::new(
            "the restored checkpoint has trailing data after its zstd frame",
        ));
    }
    let mut probe = [0u8; 1];
    if input
        .read(&mut probe)
        .await
        .map_err(|error| CheckpointStoreError::new(format!("{}: {error}", source.display())))?
        > 0
    {
        return Err(CheckpointStoreError::new(
            "the restored checkpoint has trailing data after its zstd frame",
        ));
    }
    partial.keep();
    Ok(())
}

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
    let mut md5 = Md5::new();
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
        if checksum.md5.is_some() {
            md5.update(&buffer[..read]);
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
    if let Some(expected) = &checksum.md5
        && STANDARD.encode(md5.finalize()) != *expected
    {
        return Err(mismatch());
    }
    Ok(())
}

/// Removes a half-written staging file unless the write disarms it, so a stream
/// or IO failure never leaves a partial a later read could trust.
struct PartialFile {
    path: PathBuf,
    keep: bool,
}

impl PartialFile {
    fn new(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
            keep: false,
        }
    }

    fn keep(&mut self) {
        self.keep = true;
    }
}

impl Drop for PartialFile {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std_fs::remove_file(&self.path);
        }
    }
}

async fn write_body(
    mut response: reqwest::Response,
    partial: &Path,
) -> Result<(), CheckpointStoreError> {
    let mut partial_guard = PartialFile::new(partial);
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
    partial_guard.keep();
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

fn raw_checkpoint_path(stored: &Path) -> Option<PathBuf> {
    let name = stored.file_name()?.to_str()?;
    Some(stored.with_file_name(format!(".tmp-{name}.raw")))
}

/// Validate a durable checkpoint reference as one a remote operator may fetch
/// through a signed, single-object capability. Only a blob reference carrying a
/// provider checksum and a well-formed codec manifest qualifies; a local path,
/// an inline manifest, or a malformed reference is refused.
pub(crate) fn portable_checkpoint_manifest(
    reference: &str,
) -> Result<(CheckpointRef, CheckpointChecksum, ProviderChecksum), CheckpointStoreError> {
    let parsed = CheckpointRef::parse(reference);
    let CheckpointRef::Blob {
        checksum: Some(checksum),
        ..
    } = &parsed
    else {
        return Err(CheckpointStoreError::new(
            "the task's checkpoint is not a portable blob reference",
        ));
    };
    if checksum.length == 0 {
        return Err(CheckpointStoreError::new(
            "the task's checkpoint names an empty object",
        ));
    }
    match checksum.codec {
        CapsuleCodec::Raw => {
            if checksum.expanded_length.is_some() {
                return Err(CheckpointStoreError::new(
                    "the task's checkpoint is uncompressed but names an expanded length",
                ));
            }
        }
        CapsuleCodec::Zstd => {
            let Some(expanded) = checksum.expanded_length else {
                return Err(CheckpointStoreError::new(
                    "the task's checkpoint is compressed but names no expanded length",
                ));
            };
            if expanded <= checksum.length {
                return Err(CheckpointStoreError::new(
                    "the task's checkpoint has an invalid expanded length",
                ));
            }
        }
    }
    let provider = checksum.provider_checksum().ok_or_else(|| {
        CheckpointStoreError::new("the task's checkpoint names no provider checksum")
    })?;
    let checksum = checksum.clone();
    Ok((parsed, checksum, provider))
}

/// Fetch one portable checkpoint directly from the deployment's object store
/// through a signed capability, verify its provider checksum, length and durable
/// BLAKE3 identity, expand an opt-in zstd object under its bound, and atomically
/// place the raw archive at `destination`. A failure leaves no partial behind and
/// never includes the capability URL in an error.
pub(crate) async fn download_portable_checkpoint(
    client: &reqwest::Client,
    reference: &str,
    transfer: &CheckpointTransfer,
    destination: &Path,
    max_expanded: Option<u64>,
) -> Result<(), CheckpointStoreError> {
    let (_, checksum, provider) = portable_checkpoint_manifest(reference)?;
    if transfer.method != TransferMethod::Get
        || transfer.length != checksum.length
        || transfer.checksum != provider.value
        || transfer.algorithm != provider.algorithm
    {
        return Err(CheckpointStoreError::new(
            "the checkpoint capability does not match the task's durable checkpoint",
        ));
    }
    if transfer.expires_at_ms <= now_ms() {
        return Err(CheckpointStoreError::new(
            "the checkpoint capability has expired",
        ));
    }
    let expanded = match checksum.codec {
        CapsuleCodec::Raw => None,
        CapsuleCodec::Zstd => {
            let Some(expanded) = checksum.expanded_length else {
                return Err(CheckpointStoreError::new(
                    "the checkpoint is compressed but names no expanded length",
                ));
            };
            let Some(limit) = max_expanded else {
                return Err(CheckpointStoreError::new(
                    "no bound is available to expand the compressed checkpoint",
                ));
            };
            if expanded == 0 || expanded > limit || expanded <= checksum.length {
                return Err(CheckpointStoreError::new(
                    "the checkpoint's expanded length is outside its bound",
                ));
            }
            Some((expanded, limit))
        }
    };
    let parent = destination.parent().ok_or_else(|| {
        CheckpointStoreError::new("the checkpoint destination has no parent directory")
    })?;
    private_directory(parent).map_err(|error| CheckpointStoreError::new(error.to_string()))?;
    let stored = tempfile::Builder::new()
        .prefix(".tmp-takeover-")
        .tempfile_in(parent)
        .map_err(|error| CheckpointStoreError::new(error.to_string()))?;
    let mut request = client.get(&transfer.url);
    for (name, value) in &transfer.headers {
        request = request.header(name, value);
    }
    let mut response = request.send().await.map_err(|error| {
        CheckpointStoreError::new(format!(
            "could not download the checkpoint: {}",
            error.without_url()
        ))
    })?;
    let status = response.status();
    if !status.is_success() {
        return Err(CheckpointStoreError::new(format!(
            "the checkpoint store refused the download with {status}"
        )));
    }
    let mut file = File::create(stored.path())
        .await
        .map_err(|error| CheckpointStoreError::new(error.to_string()))?;
    let mut sha256 = Sha256::new();
    let mut md5 = Md5::new();
    let mut blake3 = blake3::Hasher::new();
    let mut length = 0u64;
    let mut overlong = false;
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        CheckpointStoreError::new(format!(
            "the checkpoint download was interrupted: {}",
            error.without_url()
        ))
    })? {
        length += chunk.len() as u64;
        if length > checksum.length {
            overlong = true;
            break;
        }
        match transfer.algorithm {
            ChecksumAlgorithm::Sha256 => sha256.update(&chunk),
            ChecksumAlgorithm::Md5 => md5.update(&chunk),
        }
        blake3.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|error| CheckpointStoreError::new(error.to_string()))?;
    }
    file.flush()
        .await
        .map_err(|error| CheckpointStoreError::new(error.to_string()))?;
    drop(file);
    let computed = match transfer.algorithm {
        ChecksumAlgorithm::Sha256 => STANDARD.encode(sha256.finalize()),
        ChecksumAlgorithm::Md5 => STANDARD.encode(md5.finalize()),
    };
    if overlong
        || length != checksum.length
        || computed != provider.value
        || blake3.finalize().to_hex().to_string() != checksum.blake3
    {
        return Err(CheckpointStoreError::new(
            "the downloaded checkpoint did not match its durable manifest",
        ));
    }
    let Some((expanded_length, max_expanded)) = expanded else {
        stored.persist(destination).map_err(|error| {
            CheckpointStoreError::new(format!("could not place the checkpoint: {}", error.error))
        })?;
        return Ok(());
    };
    let raw = tempfile::Builder::new()
        .prefix(".tmp-takeover-raw-")
        .tempfile_in(parent)
        .map_err(|error| CheckpointStoreError::new(error.to_string()))?;
    decompress_checkpoint(stored.path(), raw.path(), expanded_length, max_expanded).await?;
    raw.persist(destination).map_err(|error| {
        CheckpointStoreError::new(format!("could not place the checkpoint: {}", error.error))
    })?;
    Ok(())
}

pub(crate) struct Checkpoints {
    local: LocalStore,
    blob: Option<Arc<dyn CheckpointStore>>,
    // Out-of-band transfer is opt-in: a deployment whose store is only reachable
    // through the coordinator (a loopback bridge, a local mount) keeps the
    // bounded inline path.
    out_of_band: bool,
    // The configured bound on a decompressed checkpoint read through `get`.
    max_expanded_bytes: Option<u64>,
}

impl Checkpoints {
    pub(crate) fn local(directory: PathBuf) -> Self {
        Self {
            local: LocalStore::new(directory),
            blob: None,
            out_of_band: false,
            max_expanded_bytes: None,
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

    pub(crate) fn with_max_expanded_bytes(mut self, max_expanded_bytes: u64) -> Self {
        self.max_expanded_bytes = Some(max_expanded_bytes);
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

    /// Read a checkpoint as the raw archive every local consumer expects. A
    /// verified compressed stored object is streamed back to the expanded archive
    /// under a bounded temporary name and returned; raw and local references are
    /// returned as they are.
    pub(crate) async fn get(
        &self,
        reference: &CheckpointRef,
    ) -> Result<PathBuf, CheckpointStoreError> {
        let compressed = match reference.checksum() {
            Some(checksum) if checksum.codec == CapsuleCodec::Zstd => {
                let Some(expanded) = checksum.expanded_length else {
                    return Err(CheckpointStoreError::new(format!(
                        "{reference} is compressed but names no expanded length"
                    )));
                };
                let Some(max_expanded) = self.max_expanded_bytes else {
                    return Err(CheckpointStoreError::new(
                        "no configured expanded checkpoint bound is available to read a compressed checkpoint",
                    ));
                };
                if expanded <= checksum.length || expanded > max_expanded {
                    return Err(CheckpointStoreError::new(format!(
                        "{reference} has an invalid expanded length"
                    )));
                }
                ensure_disk_space(self.staging_dir(), checksum.length.saturating_add(expanded))?;
                Some((expanded, max_expanded))
            }
            Some(checksum) => {
                if checksum.expanded_length.is_some() {
                    return Err(CheckpointStoreError::new(format!(
                        "{reference} is uncompressed but names an expanded length"
                    )));
                }
                None
            }
            None => None,
        };
        let stored = match self.store_for(reference)? {
            Some(blob) => blob.get(reference).await?,
            None => self.local.get(reference).await?,
        };
        let Some((expanded, max_expanded)) = compressed else {
            return Ok(stored);
        };
        let Some(raw) = raw_checkpoint_path(&stored) else {
            return Err(CheckpointStoreError::new(format!(
                "{} names no raw checkpoint path",
                stored.display()
            )));
        };
        let Some(directory) = raw.parent() else {
            return Err(CheckpointStoreError::new(format!(
                "{} has no directory",
                raw.display()
            )));
        };
        let staged = tempfile::Builder::new()
            .prefix(".tmp-raw-")
            .tempfile_in(directory)
            .map_err(|error| {
                CheckpointStoreError::new(format!("{}: {error}", directory.display()))
            })?;
        decompress_checkpoint(&stored, staged.path(), expanded, max_expanded).await?;
        staged.persist(&raw).map_err(|error| {
            CheckpointStoreError::new(format!("{}: {}", raw.display(), error.error))
        })?;
        Ok(raw)
    }

    pub(crate) async fn remove(
        &self,
        reference: &CheckpointRef,
    ) -> Result<(), CheckpointStoreError> {
        let removed = match self.store_for(reference)? {
            Some(blob) => blob.remove(reference).await,
            None => self.local.remove(reference).await,
        };
        if let Some(name) = reference.file_name() {
            let raw = self.staging_dir().join(format!(".tmp-{name}.raw"));
            let _ = std_fs::remove_file(raw);
        }
        removed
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

    /// The provider checksum algorithm an out-of-band transfer for this
    /// deployment uses, or `None` when no direct store is configured. It is
    /// carried to the worker so it computes the checksum the store enforces.
    pub(crate) fn transfer_algorithm(&self) -> Option<ChecksumAlgorithm> {
        if !self.out_of_band {
            return None;
        }
        self.blob.as_ref().map(|blob| blob.checksum_algorithm())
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

    use super::{
        CapsuleCodec, CheckpointChecksum, CheckpointRef, ChecksumAlgorithm, ProviderChecksum,
    };

    fn checksum(
        sha256: Option<String>,
        md5: Option<String>,
        version: Option<String>,
    ) -> CheckpointChecksum {
        CheckpointChecksum {
            blake3: "a".repeat(64),
            sha256,
            md5,
            length: 7,
            codec: CapsuleCodec::Raw,
            expanded_length: None,
            version,
        }
    }

    #[test]
    fn a_valid_manifest_round_trips() {
        for sha256 in [None, Some(STANDARD.encode([0u8; 32]))] {
            for md5 in [None, Some(STANDARD.encode([0u8; 16]))] {
                // The two provider checksums are mutually exclusive.
                if sha256.is_some() && md5.is_some() {
                    continue;
                }
                for version in [None, Some("1723837424093123".to_owned())] {
                    let reference = CheckpointRef::Blob {
                        store: "s3".into(),
                        key: "identity/task-1".into(),
                        checksum: Some(checksum(sha256.clone(), md5.clone(), version)),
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
    }

    #[test]
    fn a_provider_checksum_carries_its_algorithm() {
        let sha256 = STANDARD.encode([0u8; 32]);
        let md5 = STANDARD.encode([0u8; 16]);
        assert_eq!(
            checksum(Some(sha256.clone()), None, None).provider_checksum(),
            Some(ProviderChecksum {
                algorithm: ChecksumAlgorithm::Sha256,
                value: sha256,
            })
        );
        assert_eq!(
            checksum(None, Some(md5.clone()), None).provider_checksum(),
            Some(ProviderChecksum {
                algorithm: ChecksumAlgorithm::Md5,
                value: md5,
            })
        );
        assert!(checksum(None, None, None).provider_checksum().is_none());
    }

    #[test]
    fn an_s3_manifest_is_byte_stable() {
        let sha256 = STANDARD.encode([7u8; 32]);
        let reference = CheckpointRef::Blob {
            store: "s3".into(),
            key: "identity/task-1".into(),
            checksum: Some(checksum(Some(sha256.clone()), None, None)),
        };
        assert_eq!(
            reference.to_string(),
            format!(
                "s3:identity/task-1#blake3={}&length=7&sha256={sha256}",
                "a".repeat(64)
            )
        );
    }

    #[test]
    fn a_zstd_manifest_records_codec_and_expanded_length() {
        let mut zstd = checksum(None, Some(STANDARD.encode([0u8; 16])), None);
        zstd.codec = CapsuleCodec::Zstd;
        zstd.expanded_length = Some(21);
        let reference = CheckpointRef::Blob {
            store: "gcs".into(),
            key: "identity/task-1".into(),
            checksum: Some(zstd),
        };
        let rendered = reference.to_string();
        assert!(rendered.contains("&codec=zstd&expanded=21"));
        assert_eq!(CheckpointRef::parse(&rendered), reference);
    }

    #[test]
    fn a_recognized_but_malformed_manifest_fails_closed() {
        let hex = "a".repeat(64);
        let md5 = STANDARD.encode([0u8; 16]);
        let sha256 = STANDARD.encode([0u8; 32]);
        let cases = [
            format!("s3:identity/task-1#blake3={}&length=7", "zz".repeat(32)),
            format!("s3:identity/task-1#blake3={}", &hex[..63]),
            format!("s3:identity/task-1#blake3={hex}&length=0"),
            format!("s3:identity/task-1#blake3={hex}"),
            format!("s3:identity/task-1#blake3={hex}&length=7&blake3={hex}"),
            format!("s3:identity/task-1#blake3={hex}&length=7&unknown=1"),
            format!("s3:identity/task-1#blake3={hex}&length=7&sha256=not-base64"),
            format!("s3:identity/task-1#blake3={hex}&length=7&md5=not-base64"),
            format!("s3:identity/task-1#blake3={hex}&length=7&md5={sha256}"),
            format!("s3:identity/task-1#blake3={hex}&length=7&sha256={sha256}&md5={md5}"),
            format!("s3:identity/task-1#blake3={hex}&length=7&version="),
            format!("s3:identity/task-1#blake3={hex}&length=7&version=a&b"),
            format!("s3:identity/task-1#blake3={hex}&length=7&version=ok&version=again"),
            format!("s3:identity/task-1#blake3={hex}&length=7&codec=lz4"),
            format!("s3:identity/task-1#blake3={hex}&length=7&codec=zstd"),
            format!("s3:identity/task-1#blake3={hex}&length=7&expanded=21"),
            format!("s3:identity/task-1#blake3={hex}&length=7&codec=raw&expanded=21"),
            format!("s3:identity/task-1#blake3={hex}&length=7&codec=zstd&expanded=0"),
            format!("s3:identity/task-1#blake3={hex}&length=7&codec=zstd&expanded=6"),
            format!("s3:identity/task-1#blake3={hex}&length=7&codec=zstd&expanded=21&codec=zstd"),
            format!("s3:identity/task-1#blake3={hex}&length=7&codec=zstd&expanded=21&expanded=22"),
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
