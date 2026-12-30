use std::{
    fmt,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::future::BoxFuture;
use google_cloud_auth::credentials::{AccessTokenCredentials, Builder};
use md5::{Digest as _, Md5};
use reqwest::{Body, Method, StatusCode, redirect::Policy};
use serde::Deserialize;
use tokio::{
    fs::{File, create_dir_all, remove_file, rename},
    io::AsyncReadExt,
    sync::RwLock,
};
use url::Host;

use super::gcs_sign::{AdcSigner, BlobSigner, SignRequest, sign_v4};
use super::{
    CapsuleCodec, CheckpointChecksum, CheckpointRef, CheckpointStore, CheckpointStoreError,
    CheckpointTransfer, ChecksumAlgorithm, CommittedCheckpoint, TransferArtifact,
    TransferDirection, TransferMethod, verify_file, write_body,
};
use crate::vcs::now_ms;

const READ_WRITE_SCOPE: &str = "https://www.googleapis.com/auth/devstorage.read_write";

const TOKEN_UNAVAILABLE: &str =
    "the GCS access token could not be obtained from Application Default Credentials";

#[derive(Clone)]
pub(crate) struct GcsConfig {
    pub endpoint: String,
    pub bucket: String,
    pub prefix: Option<String>,
    pub reference_label: Option<String>,
    // Out-of-band transfer needs a signer that can mint single-object V4 URLs
    // through the coordinator's workload identity.
    pub out_of_band: bool,
}

/// A short-lived OAuth access token. It is a bearer secret until it expires, so
/// it is never rendered.
pub(crate) struct AccessToken {
    pub(crate) secret: String,
}

impl fmt::Debug for AccessToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AccessToken")
            .field("secret", &"<redacted>")
            .finish()
    }
}

/// Where a store gets the short-lived token it sends as `Authorization: Bearer`.
/// Production wraps Application Default Credentials — including the metadata
/// server a GKE or Cloud Run workload identity reads — while a test supplies
/// its own so expiry and rotation can be exercised without a live cloud. A
/// `force_refresh` asks for a token that is not the one already rejected, even
/// when the underlying SDK would otherwise return its cache.
pub(crate) trait AccessTokenProvider: Send + Sync + 'static {
    fn access_token(
        &self,
        force_refresh: bool,
    ) -> BoxFuture<'static, Result<AccessToken, CheckpointStoreError>>;
}

/// One SDK credential. Fetching a token from it is the only thing the store
/// needs, so a test can stand in for the Application Default Credentials type.
pub(super) trait Credential: Clone + Send + Sync + 'static {
    fn fetch(&self) -> BoxFuture<'static, Result<String, CheckpointStoreError>>;
}

impl Credential for AccessTokenCredentials {
    fn fetch(&self) -> BoxFuture<'static, Result<String, CheckpointStoreError>> {
        let credentials = self.clone();
        Box::pin(async move {
            credentials
                .access_token()
                .await
                .map(|token| token.token)
                .map_err(|_| CheckpointStoreError::new(TOKEN_UNAVAILABLE))
        })
    }
}

/// A credential kept in one shared slot. The SDK caches a token inside it, so a
/// rejected token is only replaced by rebuilding the credential; the rebuild
/// swaps the slot every later ordinary call reads. The lock covers the
/// synchronous swap only, never the token request, so an await holds no lock.
pub(super) struct RefreshingCredential<C: Credential> {
    slot: RwLock<C>,
    rebuild: Arc<dyn Fn() -> Result<C, CheckpointStoreError> + Send + Sync>,
}

impl<C: Credential> RefreshingCredential<C> {
    pub(super) fn new(
        initial: C,
        rebuild: Arc<dyn Fn() -> Result<C, CheckpointStoreError> + Send + Sync>,
    ) -> Arc<Self> {
        Arc::new(Self {
            slot: RwLock::new(initial),
            rebuild,
        })
    }

    pub(super) async fn fetch(&self, force_refresh: bool) -> Result<String, CheckpointStoreError> {
        let credential = if force_refresh {
            let fresh = (self.rebuild)()?;
            *self.slot.write().await = fresh.clone();
            fresh
        } else {
            self.slot.read().await.clone()
        };
        credential.fetch().await
    }
}

fn build_application_default_credentials() -> Result<AccessTokenCredentials, CheckpointStoreError> {
    Builder::default()
        .with_scopes([READ_WRITE_SCOPE])
        .build_access_token_credentials()
        .map_err(|_| CheckpointStoreError::new(TOKEN_UNAVAILABLE))
}

struct ApplicationDefaultCredentials {
    credential: Arc<RefreshingCredential<AccessTokenCredentials>>,
}

impl ApplicationDefaultCredentials {
    fn new() -> Result<Self, CheckpointStoreError> {
        let initial = build_application_default_credentials()?;
        Ok(Self {
            credential: RefreshingCredential::new(
                initial,
                Arc::new(build_application_default_credentials),
            ),
        })
    }
}

impl AccessTokenProvider for ApplicationDefaultCredentials {
    fn access_token(
        &self,
        force_refresh: bool,
    ) -> BoxFuture<'static, Result<AccessToken, CheckpointStoreError>> {
        let credential = self.credential.clone();
        Box::pin(async move {
            let secret = credential.fetch(force_refresh).await?;
            Ok(AccessToken { secret })
        })
    }
}

#[derive(Clone)]
pub(crate) struct GcsStore {
    config: GcsConfig,
    client: reqwest::Client,
    tokens: Arc<dyn AccessTokenProvider>,
    // Present only when out-of-band transfer is enabled: the coordinator signs
    // a capability with its keyless workload identity instead of handing the
    // worker any credential.
    signer: Option<Arc<dyn BlobSigner>>,
    // Where a capture is staged before it is uploaded and where a fetched blob
    // lands. It is the local store's directory, so the provider that captures is
    // unchanged.
    staging: PathBuf,
    fingerprint: String,
}

impl GcsStore {
    pub(crate) fn new(config: GcsConfig, staging: PathBuf) -> Result<Self, CheckpointStoreError> {
        let tokens: Arc<dyn AccessTokenProvider> = Arc::new(ApplicationDefaultCredentials::new()?);
        let signer: Option<Arc<dyn BlobSigner>> = if config.out_of_band {
            Some(Arc::new(AdcSigner::new()?))
        } else {
            None
        };
        Self::with_transport(config, staging, tokens, signer)
    }

    pub(crate) fn with_transport(
        config: GcsConfig,
        staging: PathBuf,
        tokens: Arc<dyn AccessTokenProvider>,
        signer: Option<Arc<dyn BlobSigner>>,
    ) -> Result<Self, CheckpointStoreError> {
        if config.out_of_band && signer.is_none() {
            return Err(CheckpointStoreError::new(
                "GCS out-of-band transfer needs a URL signer",
            ));
        }
        if config
            .reference_label
            .as_deref()
            .is_some_and(|label| label.contains('/'))
        {
            return Err(CheckpointStoreError::new(
                "a checkpoint store name cannot contain '/'",
            ));
        }
        // A bearer token must not cross a plaintext link: allow HTTP only for a
        // loopback fixture, which is the one place this crate is tested.
        let endpoint = url::Url::parse(&config.endpoint)
            .map_err(|_| CheckpointStoreError::new("the GCS checkpoint endpoint is not a URL"))?;
        match endpoint.scheme() {
            "https" => {}
            "http" if is_loopback(&endpoint) => {}
            "http" => {
                return Err(CheckpointStoreError::new(
                    "a GCS checkpoint endpoint must be HTTPS; plaintext is allowed only on loopback",
                ));
            }
            _ => {
                return Err(CheckpointStoreError::new(
                    "a GCS checkpoint endpoint must be an HTTP or HTTPS URL",
                ));
            }
        }
        let fingerprint = super::store_fingerprint(&config.endpoint, &config.bucket)?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60 * 60))
            // A capability is not replayed to another origin; nothing the store
            // talks to may redirect the bearer token somewhere else.
            .redirect(Policy::none())
            .build()
            .map_err(|_| CheckpointStoreError::new("the GCS HTTP client could not be built"))?;
        Ok(Self {
            config,
            client,
            tokens,
            signer,
            staging,
            fingerprint,
        })
    }

    pub(crate) fn identity(&self) -> String {
        let label = self
            .config
            .reference_label
            .as_deref()
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .unwrap_or(&self.config.bucket);
        format!("{label}-{}", self.fingerprint)
    }

    fn endpoint(&self) -> &str {
        self.config.endpoint.trim_end_matches('/')
    }

    fn object_address(&self, object_key: &str) -> String {
        format!(
            "{}/storage/v1/b/{}/o/{}",
            self.endpoint(),
            self.config.bucket,
            gcs_encode(object_key)
        )
    }

    fn upload_address(&self) -> String {
        format!(
            "{}/upload/storage/v1/b/{}/o",
            self.endpoint(),
            self.config.bucket
        )
    }

    fn object_key(&self, key: &str) -> String {
        match &self.config.prefix {
            Some(prefix) if !prefix.is_empty() => {
                format!("{}/{}", prefix.trim_end_matches('/'), key)
            }
            _ => key.to_owned(),
        }
    }

    fn reference_key(&self, object_key: &str) -> String {
        format!("{}/{object_key}", self.identity())
    }

    fn object_key_of<'a>(
        &self,
        reference: &'a CheckpointRef,
    ) -> Result<&'a str, CheckpointStoreError> {
        let CheckpointRef::Blob { key, .. } = reference else {
            return Err(CheckpointStoreError::new(
                "the gcs store does not hold a local reference",
            ));
        };
        let (identity, object_key) = key.split_once('/').ok_or_else(|| {
            CheckpointStoreError::new(format!("a checkpoint reference names no object: {key}"))
        })?;
        // Old references included a configurable label. The endpoint and bucket
        // still have to match, even when that label has since changed.
        if identity
            .rsplit_once('-')
            .map(|(_, fingerprint)| fingerprint)
            != Some(self.fingerprint.as_str())
        {
            return Err(CheckpointStoreError::new(format!(
                "this checkpoint belongs to the store {identity:?}, not {:?}",
                self.identity()
            )));
        }
        if object_key.is_empty() {
            return Err(CheckpointStoreError::new(format!(
                "a checkpoint reference names no object: {key}"
            )));
        }
        Ok(object_key)
    }

    /// The manifest plus the object generation a read or delete must still find.
    /// A GCS reference this store did not write carries neither, and every
    /// integrity path refuses it rather than reading an unverified object.
    fn pinned(
        &self,
        reference: &CheckpointRef,
    ) -> Result<(CheckpointChecksum, String), CheckpointStoreError> {
        let checksum = reference.checksum().cloned().ok_or_else(|| {
            CheckpointStoreError::new(format!("{reference} names no checksummed GCS checkpoint"))
        })?;
        // A GCS generation is a positive decimal; anything else is refused before
        // it reaches a URL, and the value is never echoed back into an error.
        let version = checksum.version.as_deref().ok_or_else(|| {
            CheckpointStoreError::new("the checkpoint reference names no GCS object generation")
        })?;
        let generation = positive_generation(version).ok_or_else(|| {
            CheckpointStoreError::new(
                "the checkpoint reference names an invalid GCS object generation",
            )
        })?;
        Ok((checksum, generation))
    }

    fn local_path(&self, reference: &CheckpointRef) -> Result<PathBuf, CheckpointStoreError> {
        let name = reference
            .file_name()
            .ok_or_else(|| CheckpointStoreError::new(format!("{reference} names no object")))?;
        Ok(self.staging.join(name))
    }

    async fn bearer(&self, force_refresh: bool) -> Result<String, CheckpointStoreError> {
        Ok(self.tokens.access_token(force_refresh).await?.secret)
    }

    /// A request without a body, retried once with a forced-fresh token when the
    /// store rejects the current one, so a rotation during a cold boot does not
    /// fail the checkpoint. A redirect is never followed.
    async fn send_bodyless(
        &self,
        method: Method,
        url: &str,
    ) -> Result<reqwest::Response, CheckpointStoreError> {
        let mut attempt = 0;
        loop {
            let token = self.bearer(attempt > 0).await?;
            let response = self
                .client
                .request(method.clone(), url)
                .bearer_auth(&token)
                .send()
                .await
                .map_err(|error| {
                    CheckpointStoreError::new(format!("{url}: {}", error.without_url()))
                })?;
            if response.status() == StatusCode::UNAUTHORIZED && attempt == 0 {
                attempt = 1;
                continue;
            }
            return Ok(response);
        }
    }

    async fn object_metadata(
        &self,
        object_key: &str,
    ) -> Result<ObjectMetadata, CheckpointStoreError> {
        let url = self.object_address(object_key);
        let response = self.send_bodyless(Method::GET, &url).await?;
        let status = response.status();
        if !status.is_success() {
            return Err(CheckpointStoreError::new(format!(
                "the store answered a checkpoint metadata read with {status}"
            )));
        }
        // The provider's body is a small object resource; a decoding failure
        // names no bytes from it.
        response
            .json()
            .await
            .map_err(|_| CheckpointStoreError::new("the checkpoint metadata could not be read"))
    }
}

#[derive(Deserialize)]
struct ObjectMetadata {
    #[serde(default)]
    size: Option<String>,
    #[serde(default, rename = "md5Hash")]
    md5_hash: Option<String>,
    #[serde(default)]
    generation: Option<String>,
}

impl CheckpointStore for GcsStore {
    fn staging_dir(&self) -> &Path {
        &self.staging
    }

    fn name(&self) -> &str {
        "gcs"
    }

    fn checksum_algorithm(&self) -> ChecksumAlgorithm {
        ChecksumAlgorithm::Md5
    }

    fn reference_for(&self, key: &str) -> Result<CheckpointRef, CheckpointStoreError> {
        Ok(CheckpointRef::Blob {
            store: "gcs".to_owned(),
            key: self.reference_key(&self.object_key(key)),
            checksum: None,
        })
    }

    fn authorize_transfer(
        &self,
        direction: TransferDirection,
        reference: &CheckpointRef,
        artifact: &TransferArtifact,
        lifetime_secs: u64,
    ) -> BoxFuture<'static, Result<Option<CheckpointTransfer>, CheckpointStoreError>> {
        let store = self.clone();
        let reference = reference.clone();
        let artifact = artifact.clone();
        Box::pin(async move {
            let Some(signer) = store.signer.clone() else {
                return Ok(None);
            };
            // GCS enforces MD5 and nothing else; a claim naming another
            // algorithm is not one this store can prove.
            if artifact.algorithm != ChecksumAlgorithm::Md5
                || !ChecksumAlgorithm::Md5.accepts(&artifact.checksum)
            {
                return Ok(None);
            }
            let object_key = store.object_key_of(&reference)?.to_owned();
            let (method, http_method, headers, query) = match direction {
                TransferDirection::Upload => (
                    TransferMethod::Put,
                    "PUT",
                    vec![
                        // The provider validates the body against this, so a
                        // worker cannot store bytes its own claim does not name.
                        ("content-md5".to_owned(), artifact.checksum.clone()),
                        // The signed length is what the provider enforces, so a
                        // body larger or smaller than the checkpoint is refused
                        // at the store rather than only at finish.
                        ("content-length".to_owned(), artifact.length.to_string()),
                        // Create-only: a retry or replay cannot replace an
                        // object another attempt already committed.
                        ("x-goog-if-generation-match".to_owned(), "0".to_owned()),
                    ],
                    Vec::new(),
                ),
                TransferDirection::Download => {
                    // The URL pins the object's generation, so a
                    // delete-and-recreate is refused rather than served.
                    let (_, generation) = store.pinned(&reference)?;
                    (
                        TransferMethod::Get,
                        "GET",
                        Vec::new(),
                        vec![("generation".to_owned(), generation)],
                    )
                }
            };
            let signed = sign_v4(
                signer.as_ref(),
                SignRequest {
                    endpoint: store.endpoint(),
                    bucket: &store.config.bucket,
                    object: &object_key,
                    method: http_method,
                    headers: &headers,
                    query: &query,
                    lifetime_secs,
                    now_ms: now_ms(),
                },
            )
            .await?;
            Ok(Some(CheckpointTransfer {
                method,
                url: signed.url,
                headers: signed.headers,
                length: artifact.length,
                checksum: artifact.checksum.clone(),
                algorithm: ChecksumAlgorithm::Md5,
                expires_at_ms: signed.expires_at_ms,
            }))
        })
    }

    fn committed(
        &self,
        reference: &CheckpointRef,
    ) -> BoxFuture<'static, Result<Option<CommittedCheckpoint>, CheckpointStoreError>> {
        let store = self.clone();
        let reference = reference.clone();
        Box::pin(async move {
            let object_key = store.object_key_of(&reference)?.to_owned();
            let url = store.object_address(&object_key);
            let response = store.send_bodyless(Method::GET, &url).await?;
            let status = response.status();
            if status == StatusCode::NOT_FOUND {
                return Ok(None);
            }
            if !status.is_success() {
                return Err(CheckpointStoreError::new(format!(
                    "the store answered a checkpoint metadata read with {status}"
                )));
            }
            let metadata: ObjectMetadata = response.json().await.map_err(|_| {
                CheckpointStoreError::new("the checkpoint metadata could not be read")
            })?;
            // Only the provider's own fields count: its size, its MD5 and its
            // generation. Anything missing is refused rather than guessed.
            let (Some(length), Some(checksum), Some(version)) = (
                metadata
                    .size
                    .as_deref()
                    .and_then(|size| size.parse::<u64>().ok()),
                metadata.md5_hash.clone(),
                metadata.generation.as_deref().and_then(positive_generation),
            ) else {
                return Ok(None);
            };
            Ok(Some(CommittedCheckpoint {
                length,
                checksum,
                algorithm: ChecksumAlgorithm::Md5,
                version: Some(version),
            }))
        })
    }

    fn put(
        &self,
        staged: PathBuf,
        key: &str,
    ) -> BoxFuture<'static, Result<CheckpointRef, CheckpointStoreError>> {
        let store = self.clone();
        let key = key.to_owned();
        Box::pin(async move {
            let object_key = store.object_key(&key);
            let url = store.upload_address();
            // The durable manifest is derived from the bytes this store sends,
            // by streaming the staged file, so the caller does not have to
            // attach one and a cold boot restores against what was uploaded.
            let digests = file_digests(&staged).await?;
            let mut attempt = 0;
            let response = loop {
                let file = File::open(&staged).await.map_err(|error| {
                    CheckpointStoreError::new(format!("{}: {error}", staged.display()))
                })?;
                let token = store.bearer(attempt > 0).await?;
                let response = store
                    .client
                    .post(&url)
                    .query(&[
                        ("uploadType", "media"),
                        ("name", object_key.as_str()),
                        // Create-only: a retry of the same capture cannot
                        // replace an object another attempt already committed.
                        ("ifGenerationMatch", "0"),
                    ])
                    .bearer_auth(&token)
                    .header("content-length", digests.length.to_string())
                    .header("content-type", "application/octet-stream")
                    .header("content-md5", digests.md5.as_str())
                    .body(Body::from(file))
                    .send()
                    .await
                    .map_err(|error| {
                        CheckpointStoreError::new(format!("{url}: {}", error.without_url()))
                    })?;
                if response.status() == StatusCode::UNAUTHORIZED && attempt == 0 {
                    attempt = 1;
                    continue;
                }
                break response;
            };
            let status = response.status();
            let committed = match status {
                status if status.is_success() => {
                    // A provider body is never echoed into an error; only its
                    // decoded fields are read.
                    response.json().await.map_err(|_| {
                        CheckpointStoreError::new("the checkpoint metadata could not be read")
                    })?
                }
                StatusCode::PRECONDITION_FAILED => {
                    // An earlier attempt already created this immutable object.
                    // It may be treated as stored only when it is exactly this
                    // capture; anything else fails closed.
                    store.object_metadata(&object_key).await?
                }
                _ => {
                    return Err(CheckpointStoreError::new(format!(
                        "the store refused an upload with {status}"
                    )));
                }
            };
            let generation = committed_generation(&committed, digests.length, &digests.md5)?;
            // The object is the durable copy now, and the staged file only takes
            // disk from the machine. Deleting it here is what makes an external
            // store free a machine's disk; a failed upload above leaves it.
            if let Err(error) = remove_file(&staged).await {
                tracing::warn!(path = %staged.display(), %error, "could not remove a stored checkpoint's staged copy");
            }
            Ok(CheckpointRef::Blob {
                store: "gcs".to_owned(),
                key: store.reference_key(&object_key),
                checksum: Some(CheckpointChecksum {
                    blake3: digests.blake3,
                    sha256: None,
                    md5: None,
                    length: digests.length,
                    codec: CapsuleCodec::Raw,
                    expanded_length: None,
                    version: Some(generation),
                }),
            })
        })
    }

    fn get(
        &self,
        reference: &CheckpointRef,
    ) -> BoxFuture<'static, Result<PathBuf, CheckpointStoreError>> {
        let store = self.clone();
        let reference = reference.clone();
        Box::pin(async move {
            let object_key = store.object_key_of(&reference)?.to_owned();
            let (checksum, version) = store.pinned(&reference)?;
            let destination = store.local_path(&reference)?;
            if destination.exists() {
                // A checksum-bearing cached copy is verified before it is
                // trusted; a stale or corrupted one is dropped and fetched
                // again rather than returned as if it were the checkpoint.
                if verify_file(&destination, &checksum).await.is_ok() {
                    return Ok(destination);
                }
                tracing::warn!(path = %destination.display(), "a cached checkpoint did not match its recorded checksum; fetching it again");
                let _ = remove_file(&destination).await;
            }
            // The generation is a precondition: a delete-and-recreate under the
            // same name is refused rather than served.
            let url = format!(
                "{}?alt=media&ifGenerationMatch={}",
                store.object_address(&object_key),
                gcs_encode(&version)
            );
            let response = store.send_bodyless(Method::GET, &url).await?;
            let status = response.status();
            if status == StatusCode::PRECONDITION_FAILED {
                return Err(CheckpointStoreError::new(
                    "the checkpoint object was replaced since it was recorded",
                ));
            }
            if !status.is_success() {
                return Err(CheckpointStoreError::new(format!(
                    "the store answered a checkpoint read with {status}"
                )));
            }
            // Download under a temporary name the sweep knows, and take the real
            // name only once it is whole, so a transfer that stops halfway is not
            // a checkpoint a resume would trust.
            let name = reference.file_name().unwrap_or_default();
            let partial = store.staging.join(format!(".tmp-{name}"));
            // A machine that has never staged a capture has no local staging
            // directory yet, and a resume on it must not depend on a prior put.
            create_dir_all(&store.staging).await.map_err(|error| {
                CheckpointStoreError::new(format!("{}: {error}", store.staging.display()))
            })?;
            write_body(response, &partial).await?;
            if let Err(error) = verify_file(&partial, &checksum).await {
                let _ = remove_file(&partial).await;
                return Err(error);
            }
            if let Err(error) = rename(&partial, &destination).await {
                let _ = remove_file(&partial).await;
                return Err(CheckpointStoreError::new(format!(
                    "{}: {error}",
                    destination.display()
                )));
            }
            Ok(destination)
        })
    }

    fn remove(
        &self,
        reference: &CheckpointRef,
    ) -> BoxFuture<'static, Result<(), CheckpointStoreError>> {
        let store = self.clone();
        let reference = reference.clone();
        Box::pin(async move {
            let object_key = store.object_key_of(&reference)?.to_owned();
            let (_, version) = store.pinned(&reference)?;
            // The delete names the generation, so a replaced object is not
            // destroyed by a reference that no longer describes it.
            let url = format!(
                "{}?ifGenerationMatch={}",
                store.object_address(&object_key),
                gcs_encode(&version)
            );
            let response = store.send_bodyless(Method::DELETE, &url).await?;
            let status = response.status();
            if status == StatusCode::PRECONDITION_FAILED {
                return Err(CheckpointStoreError::new(
                    "the checkpoint object was replaced since it was recorded",
                ));
            }
            // A missing object is the state the caller wanted, so it is not a failure.
            if !status.is_success() && status != StatusCode::NOT_FOUND {
                return Err(CheckpointStoreError::new(format!(
                    "the store refused to forget a checkpoint with {status}"
                )));
            }
            let local = store.local_path(&reference)?;
            if let Err(error) = remove_file(&local).await
                && error.kind() != ErrorKind::NotFound
            {
                tracing::warn!(path = %local.display(), %error, "could not remove a fetched checkpoint's local copy");
            }
            Ok(())
        })
    }
}

struct Digests {
    blake3: String,
    md5: String,
    length: u64,
}

async fn file_digests(path: &Path) -> Result<Digests, CheckpointStoreError> {
    let mut file = File::open(path)
        .await
        .map_err(|error| CheckpointStoreError::new(format!("{}: {error}", path.display())))?;
    let mut blake3 = blake3::Hasher::new();
    let mut md5 = Md5::new();
    let mut length = 0u64;
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .await
            .map_err(|error| CheckpointStoreError::new(format!("{}: {error}", path.display())))?;
        if read == 0 {
            break;
        }
        blake3.update(&buffer[..read]);
        md5.update(&buffer[..read]);
        length += read as u64;
    }
    Ok(Digests {
        blake3: blake3.finalize().to_hex().to_string(),
        md5: STANDARD.encode(md5.finalize()),
        length,
    })
}

/// The generation a committed object must carry: the provider's own immutable
/// version token, without which a later read cannot be pinned. A response whose
/// size or checksum differs from what was sent is refused.
fn committed_generation(
    committed: &ObjectMetadata,
    length: u64,
    md5: &str,
) -> Result<String, CheckpointStoreError> {
    let size = committed
        .size
        .as_deref()
        .and_then(|size| size.parse::<u64>().ok());
    if size != Some(length) {
        return Err(CheckpointStoreError::new(
            "the store committed a different size for the checkpoint",
        ));
    }
    if committed.md5_hash.as_deref() != Some(md5) {
        return Err(CheckpointStoreError::new(
            "the store committed a different checksum for the checkpoint",
        ));
    }
    let generation = committed.generation.as_deref().ok_or_else(|| {
        CheckpointStoreError::new("the store committed no object generation for the checkpoint")
    })?;
    positive_generation(generation).ok_or_else(|| {
        CheckpointStoreError::new(
            "the store committed an invalid object generation for the checkpoint",
        )
    })
}

/// A GCS object generation is a positive decimal uint64. Canonicalize it so no
/// other shape — a zero, a reflected string, a leading zero — reaches a request
/// or the durable manifest.
fn positive_generation(value: &str) -> Option<String> {
    let generation = value.parse::<u64>().ok()?;
    (generation > 0).then(|| generation.to_string())
}

fn is_loopback(url: &url::Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(address)) => address.is_loopback(),
        Some(Host::Ipv6(address)) => address.is_loopback(),
        Some(Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

/// Percent-encode one object name for the JSON API path. Unlike a URI path, a
/// `/` in the name is encoded so the object stays one path segment.
fn gcs_encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(byte as char)
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}
