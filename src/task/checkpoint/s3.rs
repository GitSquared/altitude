use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use aws_credential_types::Credentials;
use aws_sigv4::{
    http_request::{
        PayloadChecksumKind, PercentEncodingMode, SignableBody, SignableRequest, SignatureLocation,
        SigningSettings, UriPathNormalizationMode, sign,
    },
    sign::v4,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::future::BoxFuture;
use reqwest::{Body, StatusCode};
use sha2::{Digest, Sha256};
use tokio::{
    fs::{File, create_dir_all, remove_file, rename},
    io::{AsyncReadExt, AsyncWriteExt},
};

use super::{
    CheckpointChecksum, CheckpointRef, CheckpointStore, CheckpointStoreError, CheckpointTransfer,
    CommittedCheckpoint, TransferArtifact, TransferDirection, TransferMethod,
};
use crate::vcs::now_ms;

#[derive(Clone)]
pub(crate) struct S3Config {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
    pub path_style: bool,
    pub prefix: Option<String>,
    pub reference_label: Option<String>,
}

#[derive(Clone)]
pub(crate) struct S3Store {
    config: S3Config,
    client: reqwest::Client,
    // Where a capture is staged before it is uploaded and where a fetched blob lands.
    // It is the local store's directory, so the provider that captures is unchanged.
    staging: PathBuf,
    fingerprint: String,
}

impl S3Store {
    pub(crate) fn new(config: S3Config, staging: PathBuf) -> Result<Self, CheckpointStoreError> {
        if config
            .reference_label
            .as_deref()
            .is_some_and(|label| label.contains('/'))
        {
            return Err(CheckpointStoreError::new(
                "a checkpoint store name cannot contain '/'",
            ));
        }
        let fingerprint = store_fingerprint(&config)?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60 * 60))
            .build()
            .map_err(|error| CheckpointStoreError::new(error.to_string()))?;
        Ok(Self {
            config,
            client,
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

    fn address(&self, key: &str) -> Result<S3Address, CheckpointStoreError> {
        let endpoint = url::Url::parse(&self.config.endpoint).map_err(|error| {
            CheckpointStoreError::new(format!("{}: {error}", self.config.endpoint))
        })?;
        let scheme = endpoint.scheme();
        let host = endpoint
            .host_str()
            .ok_or_else(|| CheckpointStoreError::new("the checkpoint endpoint names no host"))?;
        let port = endpoint
            .port()
            .map(|port| format!(":{port}"))
            .unwrap_or_default();
        let encoded_key = uri_encode(key);
        let (authority, canonical_path) = if self.config.path_style {
            (
                format!("{host}{port}"),
                format!("/{}/{}", self.config.bucket, encoded_key),
            )
        } else {
            (
                format!("{}.{host}{port}", self.config.bucket),
                format!("/{encoded_key}"),
            )
        };
        Ok(S3Address {
            url: format!("{scheme}://{authority}{canonical_path}"),
        })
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
                "the s3 store does not hold a local reference",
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

    fn signed_headers(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: SignableBody<'_>,
    ) -> Result<Vec<(String, String)>, CheckpointStoreError> {
        let identity = Credentials::new(
            self.config.access_key_id.clone(),
            self.config.secret_access_key.clone(),
            self.config.session_token.clone(),
            None,
            "altitude",
        )
        .into();
        let mut settings = SigningSettings::default();
        settings.percent_encoding_mode = PercentEncodingMode::Single;
        settings.payload_checksum_kind = PayloadChecksumKind::XAmzSha256;
        settings.uri_path_normalization_mode = UriPathNormalizationMode::Disabled;
        let params = v4::SigningParams::builder()
            .identity(&identity)
            .region(&self.config.region)
            .name("s3")
            .time(SystemTime::now())
            .settings(settings)
            .build()
            .map_err(|error| CheckpointStoreError::new(error.to_string()))?;
        let signable = SignableRequest::new(method, url, headers.iter().copied(), body)
            .map_err(|error| CheckpointStoreError::new(error.to_string()))?;
        let (instructions, _signature) = sign(signable, &params.into())
            .map_err(|error| CheckpointStoreError::new(error.to_string()))?
            .into_parts();
        Ok(instructions
            .headers()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect())
    }

    /// A presigned URL for exactly one object and operation. The signature is
    /// scoped to the method, key, expiry and the headers the worker must send,
    /// so the capability cannot be replayed against another object or widened.
    fn presign(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        lifetime_secs: u64,
    ) -> Result<String, CheckpointStoreError> {
        let identity = Credentials::new(
            self.config.access_key_id.clone(),
            self.config.secret_access_key.clone(),
            self.config.session_token.clone(),
            None,
            "altitude",
        )
        .into();
        let mut settings = SigningSettings::default();
        settings.percent_encoding_mode = PercentEncodingMode::Single;
        settings.payload_checksum_kind = PayloadChecksumKind::NoHeader;
        settings.uri_path_normalization_mode = UriPathNormalizationMode::Disabled;
        settings.signature_location = SignatureLocation::QueryParams;
        settings.expires_in = Some(Duration::from_secs(lifetime_secs));
        let params = v4::SigningParams::builder()
            .identity(&identity)
            .region(&self.config.region)
            .name("s3")
            .time(SystemTime::now())
            .settings(settings)
            .build()
            .map_err(|error| CheckpointStoreError::new(error.to_string()))?;
        let signable = SignableRequest::new(
            method,
            url,
            headers.iter().copied(),
            SignableBody::UnsignedPayload,
        )
        .map_err(|error| CheckpointStoreError::new(error.to_string()))?;
        let (instructions, _signature) = sign(signable, &params.into())
            .map_err(|error| CheckpointStoreError::new(error.to_string()))?
            .into_parts();
        let mut presigned = url::Url::parse(url)
            .map_err(|error| CheckpointStoreError::new(format!("{url}: {error}")))?;
        {
            let mut query = presigned.query_pairs_mut();
            for (name, value) in instructions.params() {
                query.append_pair(name, value);
            }
        }
        Ok(presigned.to_string())
    }

    fn request(
        &self,
        method: &str,
        url: &str,
        headers: Vec<(String, String)>,
    ) -> reqwest::RequestBuilder {
        let mut builder = self.client.request(
            reqwest::Method::from_bytes(method.as_bytes()).expect("a method"),
            url,
        );
        for (name, value) in headers {
            builder = builder.header(name, value);
        }
        builder
    }
}

struct S3Address {
    url: String,
}

impl CheckpointStore for S3Store {
    fn staging_dir(&self) -> &Path {
        &self.staging
    }

    fn name(&self) -> &str {
        "s3"
    }

    fn reference_for(&self, key: &str) -> Result<CheckpointRef, CheckpointStoreError> {
        Ok(CheckpointRef::Blob {
            store: "s3".to_owned(),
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
            if lifetime_secs == 0 {
                return Ok(None);
            }
            let object_key = store.object_key_of(&reference)?.to_owned();
            let address = store.address(&object_key)?.url;
            let (method, http_method, headers): (TransferMethod, &str, Vec<(String, String)>) =
                match direction {
                    TransferDirection::Upload => {
                        (
                            TransferMethod::Put,
                            "PUT",
                            vec![
                                ("if-none-match".to_owned(), "*".to_owned()),
                                // The provider rejects a body whose SHA-256 does
                                // not match this; it is validated, not stored
                                // metadata.
                                (
                                    "x-amz-checksum-sha256".to_owned(),
                                    artifact.checksum.clone(),
                                ),
                            ],
                        )
                    }
                    TransferDirection::Download => (TransferMethod::Get, "GET", Vec::new()),
                };
            let signed: Vec<(&str, &str)> = headers
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str()))
                .collect();
            let url = store.presign(http_method, &address, &signed, lifetime_secs)?;
            Ok(Some(CheckpointTransfer {
                method,
                url,
                headers,
                length: artifact.length,
                checksum: artifact.checksum.clone(),
                expires_at_ms: now_ms() + lifetime_secs as i64 * 1000,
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
            let address = store.address(&object_key)?;
            let signed = store.signed_headers(
                "HEAD",
                &address.url,
                &[("x-amz-checksum-mode", "ENABLED")],
                SignableBody::empty(),
            )?;
            let response = store
                .request("HEAD", &address.url, signed)
                .header("x-amz-checksum-mode", "ENABLED")
                .send()
                .await
                .map_err(|error| CheckpointStoreError::new(format!("{}: {error}", address.url)))?;
            let status = response.status();
            if status == StatusCode::NOT_FOUND {
                return Ok(None);
            }
            if !status.is_success() {
                return Err(CheckpointStoreError::new(format!(
                    "the store answered a checkpoint HEAD with {status}"
                )));
            }
            let header = |name: &str| -> Option<String> {
                response
                    .headers()
                    .get(name)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned)
            };
            let Some(length) = header("content-length").and_then(|value| value.parse::<u64>().ok())
            else {
                return Ok(None);
            };
            // An object stored before out-of-band existed, or by a provider that
            // does not enforce a checksum, carries none: the caller falls back to
            // reading it inline rather than trusting user metadata.
            let Some(checksum) = header("x-amz-checksum-sha256") else {
                return Ok(None);
            };
            Ok(Some(CommittedCheckpoint { length, checksum }))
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
            // One signed PUT for the whole artifact. A capsule is at most a few
            // gigabytes and S3 accepts up to five in a request, so multipart upload is
            // a size this slice does not meet yet; a larger workspace gets the store's
            // own refusal rather than a silent truncation.
            let object_key = store.object_key(&key);
            let address = store.address(&object_key)?;
            let payload_hash = file_sha256(&staged).await?;
            let file = File::open(&staged).await.map_err(|error| {
                CheckpointStoreError::new(format!("{}: {error}", staged.display()))
            })?;
            let length = file
                .metadata()
                .await
                .map(|metadata| metadata.len())
                .map_err(|error| {
                    CheckpointStoreError::new(format!("{}: {error}", staged.display()))
                })?;
            let length = length.to_string();
            let signed = store.signed_headers(
                "PUT",
                &address.url,
                &[
                    ("content-length", length.as_str()),
                    ("content-type", "application/octet-stream"),
                ],
                SignableBody::Precomputed(payload_hash),
            )?;
            let response = store
                .request("PUT", &address.url, signed)
                .header("content-length", length)
                .header("content-type", "application/octet-stream")
                .body(Body::from(file))
                .send()
                .await
                .map_err(|error| CheckpointStoreError::new(format!("{}: {error}", address.url)))?;
            let status = response.status();
            if !status.is_success() {
                let body = response.text().await.unwrap_or_default();
                return Err(CheckpointStoreError::new(format!(
                    "the store refused {} with {status}: {body}",
                    address.url
                )));
            }
            // The object is the durable copy now, and the staged file only takes disk
            // from the machine. Deleting it here is what makes an external store free
            // a machine's disk; a failed upload above leaves it where it is.
            if let Err(error) = remove_file(&staged).await {
                tracing::warn!(path = %staged.display(), %error, "could not remove a stored checkpoint's staged copy");
            }
            Ok(CheckpointRef::Blob {
                store: "s3".to_owned(),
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
            let address = store.address(&object_key)?;
            let signed = store.signed_headers("GET", &address.url, &[], SignableBody::empty())?;
            let response = store
                .request("GET", &address.url, signed)
                .send()
                .await
                .map_err(|error| CheckpointStoreError::new(format!("{}: {error}", address.url)))?;
            let status = response.status();
            if !status.is_success() {
                let body = response.text().await.unwrap_or_default();
                return Err(CheckpointStoreError::new(format!(
                    "the store answered {} with {status}: {body}",
                    address.url
                )));
            }
            // Download under a temporary name the sweep knows, and take the real
            // name only once it is whole, so a transfer that stops halfway is not a
            // checkpoint a resume would trust.
            let name = reference.file_name().unwrap_or_default();
            let partial = store.staging.join(format!(".tmp-{name}"));
            // A machine that has never staged a capture has no local staging directory
            // yet, and a resume on it must not depend on a prior put having made one.
            create_dir_all(&store.staging).await.map_err(|error| {
                CheckpointStoreError::new(format!("{}: {error}", store.staging.display()))
            })?;
            write_body(response, &partial).await?;
            // A checksum-bearing reference is verified here too, so the resident and
            // any shared reader see the same integrity the HTTPS worker does.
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
            let address = store.address(&object_key)?;
            let signed =
                store.signed_headers("DELETE", &address.url, &[], SignableBody::empty())?;
            let response = store
                .request("DELETE", &address.url, signed)
                .send()
                .await
                .map_err(|error| CheckpointStoreError::new(format!("{}: {error}", address.url)))?;
            // A missing object is the state the caller wanted, so it is not a failure.
            if !response.status().is_success() && response.status() != StatusCode::NOT_FOUND {
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                return Err(CheckpointStoreError::new(format!(
                    "the store refused to forget {} with {status}: {body}",
                    address.url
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

async fn file_sha256(path: &Path) -> Result<String, CheckpointStoreError> {
    let mut file = File::open(path)
        .await
        .map_err(|error| CheckpointStoreError::new(format!("{}: {error}", path.display())))?;
    let mut hasher = Sha256::new();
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
    Ok(hex::encode(hasher.finalize()))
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

fn store_fingerprint(config: &S3Config) -> Result<String, CheckpointStoreError> {
    let canonical = canonical_endpoint(&config.endpoint)?;
    let digest = blake3::hash(format!("{canonical}\n{}", config.bucket).as_bytes()).to_hex();
    Ok(digest[..12].to_owned())
}

fn canonical_endpoint(endpoint: &str) -> Result<String, CheckpointStoreError> {
    let url = url::Url::parse(endpoint)
        .map_err(|error| CheckpointStoreError::new(format!("{endpoint}: {error}")))?;
    let origin = url.origin().ascii_serialization();
    let path = url.path().trim_end_matches('/');
    Ok(format!("{origin}{path}"))
}

fn uri_encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                encoded.push(byte as char)
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}
