use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    time::Duration,
};

use chrono::Utc;
use futures_util::future::BoxFuture;
use hmac::{Hmac, KeyInit, Mac};
use reqwest::{Body, StatusCode};
use sha2::{Digest, Sha256};
use tokio::{
    fs::{File, remove_file, rename},
    io::{AsyncReadExt, AsyncWriteExt},
};

use super::{CheckpointRef, CheckpointStore, CheckpointStoreError};

// Everything an operator has to say to park checkpoints in an S3-compatible bucket.
// The endpoint is the service root; `path_style` addresses a bucket as a path rather
// than a subdomain, which is what MinIO and most local fixtures need. `prefix`
// namespaces objects when the bucket is shared with other writers.
#[derive(Clone, Debug)]
pub(crate) struct S3Config {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub path_style: bool,
    pub prefix: Option<String>,
}

#[derive(Clone)]
pub(crate) struct S3Store {
    config: S3Config,
    client: reqwest::Client,
    // Where a capture is staged before it is uploaded and where a fetched blob lands.
    // It is the local store's directory, so the provider that captures is unchanged.
    staging: PathBuf,
}

impl S3Store {
    pub(crate) fn new(config: S3Config, staging: PathBuf) -> Result<Self, CheckpointStoreError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60 * 60))
            .build()
            .map_err(|error| CheckpointStoreError::new(error.to_string()))?;
        Ok(Self {
            config,
            client,
            staging,
        })
    }

    // The URL and canonical path a request uses, signed and sent from the same
    // values so a store that re-encodes cannot disagree with the signature.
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
            authority,
            canonical_path,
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

    fn local_path(&self, reference: &CheckpointRef) -> Result<PathBuf, CheckpointStoreError> {
        let name = reference
            .file_name()
            .ok_or_else(|| CheckpointStoreError::new(format!("{reference} names no object")))?;
        Ok(self.staging.join(name))
    }

    fn signed_request(
        &self,
        method: &str,
        address: &S3Address,
        payload_hash: &str,
    ) -> reqwest::RequestBuilder {
        let now = Utc::now();
        let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let date = now.format("%Y%m%d").to_string();
        let authorization = sign(
            &self.config,
            method,
            address,
            payload_hash,
            &date,
            &amz_date,
        );
        self.client
            .request(
                reqwest::Method::from_bytes(method.as_bytes()).expect("a method"),
                &address.url,
            )
            .header("x-amz-date", amz_date)
            .header("x-amz-content-sha256", payload_hash)
            .header("authorization", authorization)
    }
}

struct S3Address {
    url: String,
    authority: String,
    canonical_path: String,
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
            let response = store
                .signed_request("PUT", &address, &payload_hash)
                // A streamed body has no length of its own, and S3 hashes a plain
                // request's payload by its length; without this the client chunks the
                // request and the signature no longer describes what the store reads.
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
                key: object_key,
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
            let destination = store.local_path(&reference)?;
            if destination.exists() {
                return Ok(destination);
            }
            let CheckpointRef::Blob { key, .. } = &reference else {
                return Err(CheckpointStoreError::new(
                    "the s3 store does not hold a local reference",
                ));
            };
            let address = store.address(key)?;
            let empty_hash = hex::encode(Sha256::digest([]));
            let response = store
                .signed_request("GET", &address, &empty_hash)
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
            let CheckpointRef::Blob { key, .. } = &reference else {
                return Err(CheckpointStoreError::new(
                    "the s3 store does not hold a local reference",
                ));
            };
            let address = store.address(key)?;
            let empty_hash = hex::encode(Sha256::digest([]));
            let response = store
                .signed_request("DELETE", &address, &empty_hash)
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

// AWS Signature Version 4 for a header-signed S3 request. The service is always s3
// and the query string is always empty, so only the parts altitude sends are built.
fn sign(
    config: &S3Config,
    method: &str,
    address: &S3Address,
    payload_hash: &str,
    date: &str,
    amz_date: &str,
) -> String {
    let canonical_headers = format!(
        "host:{}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{amz_date}\n",
        address.authority
    );
    let signed_headers = "host;x-amz-content-sha256;x-amz-date";
    let canonical_request = format!(
        "{method}\n{}\n\n{canonical_headers}\n{signed_headers}\n{payload_hash}",
        address.canonical_path
    );
    let scope = format!("{date}/{}/s3/aws4_request", config.region);
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        hex::encode(Sha256::digest(canonical_request.as_bytes()))
    );
    let signing_key = signing_key(&config.secret_access_key, date, &config.region);
    let signature = hex::encode(hmac(&signing_key, string_to_sign.as_bytes()));
    format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
        config.access_key_id
    )
}

fn signing_key(secret: &str, date: &str, region: &str) -> [u8; 32] {
    let date_key = hmac(format!("AWS4{secret}").as_bytes(), date.as_bytes());
    let region_key = hmac(&date_key, region.as_bytes());
    let service_key = hmac(&region_key, b"s3");
    hmac(&service_key, b"aws4_request")
}

fn hmac(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("an HMAC key of any length");
    mac.update(message);
    mac.finalize().into_bytes().into()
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
