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
use reqwest::{Body, Method, StatusCode};
use serde::Deserialize;
use tokio::{
    fs::{File, create_dir_all, metadata, remove_file, rename},
    io::AsyncReadExt,
};

use super::{CheckpointRef, CheckpointStore, CheckpointStoreError, verify_file, write_body};

const READ_WRITE_SCOPE: &str = "https://www.googleapis.com/auth/devstorage.read_write";

#[derive(Clone)]
pub(crate) struct GcsConfig {
    pub endpoint: String,
    pub bucket: String,
    pub prefix: Option<String>,
    pub reference_label: Option<String>,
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
/// its own so expiry and rotation can be exercised without a live cloud.
pub(crate) trait AccessTokenProvider: Send + Sync + 'static {
    fn access_token(&self) -> BoxFuture<'static, Result<AccessToken, CheckpointStoreError>>;
}

struct ApplicationDefaultCredentials {
    credentials: AccessTokenCredentials,
}

impl ApplicationDefaultCredentials {
    fn new() -> Result<Self, CheckpointStoreError> {
        let credentials = Builder::default()
            .with_scopes([READ_WRITE_SCOPE])
            .build_access_token_credentials()
            .map_err(|error| {
                CheckpointStoreError::new(format!(
                    "the GCS application default credentials could not be configured: {error}"
                ))
            })?;
        Ok(Self { credentials })
    }
}

impl AccessTokenProvider for ApplicationDefaultCredentials {
    fn access_token(&self) -> BoxFuture<'static, Result<AccessToken, CheckpointStoreError>> {
        let credentials = self.credentials.clone();
        Box::pin(async move {
            let token = credentials.access_token().await.map_err(|error| {
                CheckpointStoreError::new(format!(
                    "the GCS access token could not be obtained from application default \
                     credentials: {error}"
                ))
            })?;
            Ok(AccessToken {
                secret: token.token,
            })
        })
    }
}

#[derive(Clone)]
pub(crate) struct GcsStore {
    config: GcsConfig,
    client: reqwest::Client,
    tokens: Arc<dyn AccessTokenProvider>,
    // Where a capture is staged before it is uploaded and where a fetched blob
    // lands. It is the local store's directory, so the provider that captures is
    // unchanged.
    staging: PathBuf,
    fingerprint: String,
}

impl GcsStore {
    pub(crate) fn new(config: GcsConfig, staging: PathBuf) -> Result<Self, CheckpointStoreError> {
        Self::with_token_provider(
            config,
            staging,
            Arc::new(ApplicationDefaultCredentials::new()?),
        )
    }

    pub(crate) fn with_token_provider(
        config: GcsConfig,
        staging: PathBuf,
        tokens: Arc<dyn AccessTokenProvider>,
    ) -> Result<Self, CheckpointStoreError> {
        if config
            .reference_label
            .as_deref()
            .is_some_and(|label| label.contains('/'))
        {
            return Err(CheckpointStoreError::new(
                "a checkpoint store name cannot contain '/'",
            ));
        }
        let fingerprint = super::store_fingerprint(&config.endpoint, &config.bucket)?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60 * 60))
            .build()
            .map_err(|error| CheckpointStoreError::new(error.to_string()))?;
        Ok(Self {
            config,
            client,
            tokens,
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

    fn local_path(&self, reference: &CheckpointRef) -> Result<PathBuf, CheckpointStoreError> {
        let name = reference
            .file_name()
            .ok_or_else(|| CheckpointStoreError::new(format!("{reference} names no object")))?;
        Ok(self.staging.join(name))
    }

    async fn bearer(&self) -> Result<String, CheckpointStoreError> {
        Ok(self.tokens.access_token().await?.secret)
    }

    /// A request without a body, retried once with a fresh token when the store
    /// says the current one is expired, so a rotation during a cold boot does
    /// not fail the checkpoint.
    async fn send_bodyless(
        &self,
        method: Method,
        url: &str,
    ) -> Result<reqwest::Response, CheckpointStoreError> {
        let mut attempt = 0;
        loop {
            let token = self.bearer().await?;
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
                attempt += 1;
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
        response.json().await.map_err(|error| {
            CheckpointStoreError::new(format!(
                "the checkpoint metadata could not be read: {error}"
            ))
        })
    }
}

#[derive(Deserialize)]
struct ObjectMetadata {
    #[serde(default)]
    size: Option<String>,
    #[serde(default, rename = "md5Hash")]
    md5_hash: Option<String>,
}

impl CheckpointStore for GcsStore {
    fn staging_dir(&self) -> &Path {
        &self.staging
    }

    fn name(&self) -> &str {
        "gcs"
    }

    fn reference_for(&self, key: &str) -> Result<CheckpointRef, CheckpointStoreError> {
        Ok(CheckpointRef::Blob {
            store: "gcs".to_owned(),
            key: self.reference_key(&self.object_key(key)),
            checksum: None,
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
            let length = metadata(&staged)
                .await
                .map_err(|error| {
                    CheckpointStoreError::new(format!("{}: {error}", staged.display()))
                })?
                .len();
            // The provider validates a media upload against Content-MD5 and
            // returns its own md5Hash, so the bytes are proven on both sides of
            // the wire rather than trusted from a local read.
            let md5 = file_md5(&staged).await?;
            let mut attempt = 0;
            let response = loop {
                let file = File::open(&staged).await.map_err(|error| {
                    CheckpointStoreError::new(format!("{}: {error}", staged.display()))
                })?;
                let token = store.bearer().await?;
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
                    .header("content-length", length.to_string())
                    .header("content-type", "application/octet-stream")
                    .header("content-md5", &md5)
                    .body(Body::from(file))
                    .send()
                    .await
                    .map_err(|error| {
                        CheckpointStoreError::new(format!("{url}: {}", error.without_url()))
                    })?;
                if response.status() == StatusCode::UNAUTHORIZED && attempt == 0 {
                    attempt += 1;
                    continue;
                }
                break response;
            };
            let status = response.status();
            match status {
                status if status.is_success() => {
                    let committed: ObjectMetadata = response.json().await.map_err(|error| {
                        CheckpointStoreError::new(format!(
                            "the checkpoint metadata could not be read: {error}"
                        ))
                    })?;
                    verify_committed(&committed, length, &md5, &object_key)?;
                }
                StatusCode::PRECONDITION_FAILED => {
                    // An earlier attempt already created this immutable object.
                    // It may be treated as stored only when it is exactly this
                    // capture; anything else fails closed.
                    let committed = store.object_metadata(&object_key).await?;
                    verify_committed(&committed, length, &md5, &object_key)?;
                }
                _ => {
                    let body = response.text().await.unwrap_or_default();
                    return Err(CheckpointStoreError::new(format!(
                        "the store refused {url} with {status}: {body}"
                    )));
                }
            }
            // The object is the durable copy now, and the staged file only takes
            // disk from the machine. Deleting it here is what makes an external
            // store free a machine's disk; a failed upload above leaves it.
            if let Err(error) = remove_file(&staged).await {
                tracing::warn!(path = %staged.display(), %error, "could not remove a stored checkpoint's staged copy");
            }
            Ok(CheckpointRef::Blob {
                store: "gcs".to_owned(),
                key: store.reference_key(&object_key),
                checksum: None,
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
            let destination = store.local_path(&reference)?;
            let checksum = reference.checksum().cloned();
            if destination.exists() {
                match &checksum {
                    Some(checksum) => {
                        // A checksum-bearing cached copy is verified before it is
                        // trusted; a stale or corrupted one is dropped and fetched
                        // again rather than returned as if it were the checkpoint.
                        if verify_file(&destination, checksum).await.is_ok() {
                            return Ok(destination);
                        }
                        tracing::warn!(path = %destination.display(), "a cached checkpoint did not match its recorded checksum; fetching it again");
                        let _ = remove_file(&destination).await;
                    }
                    None => return Ok(destination),
                }
            }
            let url = format!("{}?alt=media", store.object_address(&object_key));
            let response = store.send_bodyless(Method::GET, &url).await?;
            let status = response.status();
            if !status.is_success() {
                let body = response.text().await.unwrap_or_default();
                return Err(CheckpointStoreError::new(format!(
                    "the store answered {url} with {status}: {body}"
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
            if let Some(checksum) = &checksum
                && let Err(error) = verify_file(&partial, checksum).await
            {
                let _ = remove_file(&partial).await;
                return Err(error);
            }
            rename(&partial, &destination).await.map_err(|error| {
                CheckpointStoreError::new(format!("{}: {error}", destination.display()))
            })?;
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
            let url = store.object_address(&object_key);
            let response = store.send_bodyless(Method::DELETE, &url).await?;
            // A missing object is the state the caller wanted, so it is not a failure.
            if !response.status().is_success() && response.status() != StatusCode::NOT_FOUND {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                return Err(CheckpointStoreError::new(format!(
                    "the store refused to forget {url} with {status}: {body}"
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

fn verify_committed(
    committed: &ObjectMetadata,
    length: u64,
    md5: &str,
    object_key: &str,
) -> Result<(), CheckpointStoreError> {
    let size = committed
        .size
        .as_deref()
        .and_then(|size| size.parse::<u64>().ok());
    if size != Some(length) {
        return Err(CheckpointStoreError::new(format!(
            "the store committed a different size for {object_key}"
        )));
    }
    if committed.md5_hash.as_deref() != Some(md5) {
        return Err(CheckpointStoreError::new(format!(
            "the store committed a different checksum for {object_key}"
        )));
    }
    Ok(())
}

async fn file_md5(path: &Path) -> Result<String, CheckpointStoreError> {
    let mut file = File::open(path)
        .await
        .map_err(|error| CheckpointStoreError::new(format!("{}: {error}", path.display())))?;
    let mut hasher = Md5::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .await
            .map_err(|error| CheckpointStoreError::new(format!("{}: {error}", path.display())))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(STANDARD.encode(hasher.finalize()))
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
