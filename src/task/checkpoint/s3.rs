use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use aws_credential_types::Credentials;
use aws_sigv4::{
    http_request::{
        PayloadChecksumKind, PercentEncodingMode, SignableBody, SignableRequest, SigningSettings,
        UriPathNormalizationMode, sign,
    },
    sign::v4,
};
use futures_util::future::BoxFuture;
use reqwest::{Body, StatusCode};
use sha2::{Digest, Sha256};
use tokio::{
    fs::{File, create_dir_all, remove_file, rename},
    io::{AsyncReadExt, AsyncWriteExt},
};

use super::{CheckpointRef, CheckpointStore, CheckpointStoreError};

// Everything an operator has to say to park checkpoints in an S3-compatible bucket.
// The endpoint is the service root; `path_style` addresses a bucket as a path rather
// than a subdomain, which is what MinIO and most local fixtures need. `prefix`
// namespaces objects when the bucket is shared with other writers. `name` is a
// friendly label in the identity written into every reference; the identity always
// also binds the canonical endpoint and the bucket, so a configuration pointed at a
// different store refuses the old reference instead of reading or deleting there.
#[derive(Clone, Debug)]
pub(crate) struct S3Config {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub path_style: bool,
    pub prefix: Option<String>,
    pub name: Option<String>,
}

#[derive(Clone)]
pub(crate) struct S3Store {
    config: S3Config,
    client: reqwest::Client,
    // Where a capture is staged before it is uploaded and where a fetched blob lands.
    // It is the local store's directory, so the provider that captures is unchanged.
    staging: PathBuf,
    identity: String,
}

impl S3Store {
    pub(crate) fn new(config: S3Config, staging: PathBuf) -> Result<Self, CheckpointStoreError> {
        let identity = store_identity(&config)?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60 * 60))
            .build()
            .map_err(|error| CheckpointStoreError::new(error.to_string()))?;
        Ok(Self {
            config,
            client,
            staging,
            identity,
        })
    }

    // The store this one is, as it appears in every reference it writes. Two
    // configurations with the same identity are the same store; a different endpoint
    // or bucket is a different one, even if the name reads the same.
    pub(crate) fn identity(&self) -> &str {
        &self.identity
    }

    // The URL a request uses. AWS Signature Version 4 signs the URL the client sends,
    // and the signer derives the canonical path from it, so there is one encoded value.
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

    // The key a reference carries: this store's identity, then the object's key inside
    // the bucket. Reading or forgetting it checks the identity first, so an operator
    // who repoints the configuration at another bucket is told rather than served the
    // wrong store's object.
    fn reference_key(&self, object_key: &str) -> String {
        format!("{}/{}", self.identity, object_key)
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
        if identity != self.identity {
            return Err(CheckpointStoreError::new(format!(
                "this checkpoint belongs to the store {identity:?}, not {:?}",
                self.identity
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

    // The headers that carry a signature, computed by the AWS SDK's SigV4 signer. The
    // S3 settings are the ones the AWS SDK uses: encode the path once, send the payload
    // checksum header, and leave the path as written.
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
            None,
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
            if destination.exists() {
                return Ok(destination);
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

// The identity a reference carries: a friendly label, then a fingerprint of the
// canonical endpoint and the bucket. The fingerprint is what actually binds the
// reference to a store, so changing the endpoint while the bucket name stays is a
// different store. `name` only chooses the label.
fn store_identity(config: &S3Config) -> Result<String, CheckpointStoreError> {
    let label = match config.name.as_deref().map(str::trim) {
        Some("") | None => config.bucket.clone(),
        Some(name) => {
            if name.contains('/') {
                return Err(CheckpointStoreError::new(format!(
                    "a checkpoint store name cannot contain '/': {name:?}"
                )));
            }
            name.to_owned()
        }
    };
    let canonical = canonical_endpoint(&config.endpoint)?;
    let digest = blake3::hash(format!("{canonical}\n{}", config.bucket).as_bytes()).to_hex();
    Ok(format!("{label}-{}", &digest[..12]))
}

// The endpoint as it means, not as it is spelled: scheme and host in lower case, a
// default port left out, and a trailing slash ignored. Two spellings of one endpoint
// fingerprint the same, and a genuinely different one does not.
fn canonical_endpoint(endpoint: &str) -> Result<String, CheckpointStoreError> {
    let url = url::Url::parse(endpoint)
        .map_err(|error| CheckpointStoreError::new(format!("{endpoint}: {error}")))?;
    let origin = url.origin().ascii_serialization();
    let path = url.path().trim_end_matches('/');
    Ok(format!("{origin}{path}"))
}

// Percent-encode every byte SigV4 does not leave alone, keeping the separators that
// are part of the path. Keys altitude writes are already unreserved, so this exists
// for an operator's prefix rather than for the object name itself.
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
