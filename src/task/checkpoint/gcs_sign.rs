//! V4 signed URLs for a GCS object, created through a keyless signer: the
//! capability names one object, one method and one expiry, and no credential
//! reaches the worker. Production signs through Application Default Credentials.

use futures_util::future::BoxFuture;
use google_cloud_auth::{credentials::Builder, signer::Signer};
use sha2::{Digest, Sha256};

use super::CheckpointStoreError;

const ALGORITHM: &str = "GOOG4-RSA-SHA256";
const SCOPE_TAIL: &str = "storage/goog4_request";
/// The credential scope's location. `auto` is Google's documented placeholder
/// when the bucket's location is not known to the signer.
const LOCATION: &str = "auto";
const CLOUD_PLATFORM_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
const UNSIGNED_PAYLOAD: &str = "UNSIGNED-PAYLOAD";
const SIGNER_UNAVAILABLE: &str =
    "the GCS URL signer could not be obtained from Application Default Credentials";
/// A capability may not outlive a week, GCS's own ceiling for a signed URL.
pub(crate) const MAX_LIFETIME_SECS: u64 = 7 * 24 * 60 * 60;

/// Signs one canonical request with the coordinator's workload identity. The
/// two calls are separate so the credential that owns the signature is only
/// asked for its email when a capability is actually issued.
pub(crate) trait BlobSigner: Send + Sync + 'static {
    fn client_email(&self) -> BoxFuture<'static, Result<String, CheckpointStoreError>>;
    fn sign(&self, payload: Vec<u8>) -> BoxFuture<'static, Result<Vec<u8>, CheckpointStoreError>>;
}

/// The production signer: Application Default Credentials, which never hands
/// altitude a private key or an HMAC secret.
pub(crate) struct AdcSigner {
    signer: Signer,
}

impl AdcSigner {
    pub(crate) fn new() -> Result<Self, CheckpointStoreError> {
        let signer = Builder::default()
            .with_scopes([CLOUD_PLATFORM_SCOPE])
            .build_signer()
            .map_err(|_| CheckpointStoreError::new(SIGNER_UNAVAILABLE))?;
        Ok(Self { signer })
    }
}

impl BlobSigner for AdcSigner {
    fn client_email(&self) -> BoxFuture<'static, Result<String, CheckpointStoreError>> {
        let signer = self.signer.clone();
        Box::pin(async move {
            signer
                .client_email()
                .await
                .map_err(|_| CheckpointStoreError::new(SIGNER_UNAVAILABLE))
        })
    }

    fn sign(&self, payload: Vec<u8>) -> BoxFuture<'static, Result<Vec<u8>, CheckpointStoreError>> {
        let signer = self.signer.clone();
        Box::pin(async move {
            signer
                .sign(payload)
                .await
                .map(|signature| signature.to_vec())
                .map_err(|_| CheckpointStoreError::new(SIGNER_UNAVAILABLE))
        })
    }
}

/// The one capability a worker is given. The URL is the secret; the headers are
/// the ones the signature binds and the worker must send.
pub(crate) struct SignedRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub expires_at_ms: i64,
}

/// One request to sign: the endpoint and object, the method, the headers and
/// resource query the signature binds, and the lifetime it is good for.
pub(crate) struct SignRequest<'a> {
    pub endpoint: &'a str,
    pub bucket: &'a str,
    pub object: &'a str,
    pub method: &'a str,
    pub headers: &'a [(String, String)],
    pub query: &'a [(String, String)],
    pub lifetime_secs: u64,
    pub now_ms: i64,
}

/// Sign a single-object V4 URL for `method`, binding the caller's `headers`
/// (beyond `host`) and resource `query` such as a pinned `generation`.
pub(crate) async fn sign_v4(
    signer: &dyn BlobSigner,
    request: SignRequest<'_>,
) -> Result<SignedRequest, CheckpointStoreError> {
    let SignRequest {
        endpoint,
        bucket,
        object,
        method,
        headers,
        query,
        lifetime_secs,
        now_ms,
    } = request;
    if lifetime_secs == 0 || lifetime_secs > MAX_LIFETIME_SECS {
        return Err(CheckpointStoreError::new(
            "the GCS capability lifetime is out of range",
        ));
    }
    let endpoint = url::Url::parse(endpoint)
        .map_err(|_| CheckpointStoreError::new("the GCS checkpoint endpoint is not a URL"))?;
    let authority = endpoint
        .host_str()
        .map(|host| match endpoint.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        })
        .ok_or_else(|| CheckpointStoreError::new("the GCS checkpoint endpoint names no host"))?;
    let origin = format!("{}://{authority}", endpoint.scheme());
    let path = format!("/{bucket}/{}", uri_encode_path(object));

    // Canonical headers are the signed set, lowercased and sorted by name; the
    // canonical request's payload is always `UNSIGNED-PAYLOAD`.
    let mut signed: Vec<(String, String)> = Vec::with_capacity(headers.len() + 1);
    signed.push(("host".to_owned(), authority.clone()));
    for (name, value) in headers {
        signed.push((name.to_ascii_lowercase(), value.clone()));
    }
    signed.sort_by(|left, right| left.0.cmp(&right.0));
    signed.dedup_by(|left, right| left.0 == right.0);
    let mut canonical_headers = String::new();
    for (name, value) in &signed {
        canonical_headers.push_str(name);
        canonical_headers.push(':');
        canonical_headers.push_str(value.trim());
        canonical_headers.push('\n');
    }
    let signed_headers = signed
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(";");

    let mut canonical_query: Vec<(String, String)> = Vec::with_capacity(query.len() + 5);
    canonical_query.extend(query.iter().cloned());
    let timestamp = timestamp(now_ms);
    let date = &timestamp[..8];
    // The string to sign names the credential *scope* (date/location/service),
    // not the full credential: the URL carries the email but the signature does
    // not, exactly as the V4 process specifies.
    let scope = format!("{date}/{LOCATION}/{SCOPE_TAIL}");
    let credential = format!("{}/{scope}", signer.client_email().await?);
    // Google's canonical request includes every query parameter that will be in
    // the URL, the X-Goog-* auth parameters among them, excluding only
    // X-Goog-Signature. Build the complete unsigned query first, then hash it.
    canonical_query.extend([
        ("X-Goog-Algorithm".to_owned(), ALGORITHM.to_owned()),
        ("X-Goog-Credential".to_owned(), credential),
        ("X-Goog-Date".to_owned(), timestamp.clone()),
        ("X-Goog-Expires".to_owned(), lifetime_secs.to_string()),
        ("X-Goog-SignedHeaders".to_owned(), signed_headers.clone()),
    ]);
    canonical_query.sort_by(|left, right| left.0.cmp(&right.0));
    let canonical_query_string = canonical_query
        .iter()
        .map(|(name, value)| format!("{}={}", query_encode(name), query_encode(value)))
        .collect::<Vec<_>>()
        .join("&");
    let canonical_request = format!(
        "{method}\n{path}\n{canonical_query_string}\n{canonical_headers}\n{signed_headers}\n{UNSIGNED_PAYLOAD}"
    );
    let hashed = hex::encode(Sha256::digest(canonical_request.as_bytes()));
    let string_to_sign = format!("{ALGORITHM}\n{timestamp}\n{scope}\n{hashed}");
    let signature = hex::encode(signer.sign(string_to_sign.into_bytes()).await?);

    Ok(SignedRequest {
        url: format!(
            "{origin}{path}?{canonical_query_string}&X-Goog-Signature={}",
            query_encode(&signature)
        ),
        headers: signed
            .into_iter()
            .filter(|(name, _)| name != "host")
            .collect(),
        expires_at_ms: now_ms + lifetime_secs as i64 * 1000,
    })
}

/// `%Y%m%dT%H%M%SZ` in UTC, the request timestamp both the URL and the string
/// to sign name.
fn timestamp(now_ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(now_ms)
        .unwrap_or_else(chrono::Utc::now)
        .format("%Y%m%dT%H%M%SZ")
        .to_string()
}

/// Percent-encode one object name for the XML API path, keeping `/` so a
/// multi-segment name stays addressable and `~` because it is unreserved.
pub(crate) fn uri_encode_path(value: &str) -> String {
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

/// Percent-encode one query name or value per RFC 3986, so the canonical
/// request and the delivered URL spell it the same way.
fn query_encode(value: &str) -> String {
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

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    struct RecordingSigner {
        signed: Arc<Mutex<Vec<u8>>>,
    }

    impl BlobSigner for RecordingSigner {
        fn client_email(&self) -> BoxFuture<'static, Result<String, CheckpointStoreError>> {
            Box::pin(async { Ok("sa@example.iam.gserviceaccount.com".to_owned()) })
        }

        fn sign(
            &self,
            payload: Vec<u8>,
        ) -> BoxFuture<'static, Result<Vec<u8>, CheckpointStoreError>> {
            *self.signed.lock().unwrap() = payload;
            Box::pin(async { Ok(vec![0u8; 256]) })
        }
    }

    // A reference vector written from Google's canonical-request spec: the
    // canonical query is every unsigned parameter, the X-Goog-* auth parameters
    // included, sorted and encoded; only X-Goog-Signature is appended afterwards.
    #[tokio::test]
    async fn the_string_to_sign_matches_a_documented_canonical_request() {
        let signed = Arc::new(Mutex::new(Vec::new()));
        let signer = RecordingSigner {
            signed: signed.clone(),
        };
        let request = sign_v4(
            &signer,
            SignRequest {
                endpoint: "https://storage.googleapis.com",
                bucket: "bucket",
                object: "prefix/task-1",
                method: "PUT",
                headers: &[
                    (
                        "content-md5".to_owned(),
                        "AAAAAAAAAAAAAAAAAAAAAA==".to_owned(),
                    ),
                    ("content-length".to_owned(), "7".to_owned()),
                    ("x-goog-if-generation-match".to_owned(), "0".to_owned()),
                ],
                query: &[],
                lifetime_secs: 300,
                now_ms: 1_700_000_000_000,
            },
        )
        .await
        .unwrap();
        let credential =
            "sa%40example.iam.gserviceaccount.com%2F20231114%2Fauto%2Fstorage%2Fgoog4_request";
        let signed_headers = "content-length;content-md5;host;x-goog-if-generation-match";
        let canonical_query = format!(
            "X-Goog-Algorithm=GOOG4-RSA-SHA256&X-Goog-Credential={credential}\
             &X-Goog-Date=20231114T221320Z&X-Goog-Expires=300\
             &X-Goog-SignedHeaders=content-length%3Bcontent-md5%3Bhost%3Bx-goog-if-generation-match"
        );
        let canonical_request = format!(
            "PUT\n/bucket/prefix/task-1\n{canonical_query}\n\
             content-length:7\ncontent-md5:AAAAAAAAAAAAAAAAAAAAAA==\n\
             host:storage.googleapis.com\nx-goog-if-generation-match:0\n\n\
             {signed_headers}\nUNSIGNED-PAYLOAD"
        );
        let expected = format!(
            "GOOG4-RSA-SHA256\n20231114T221320Z\n20231114/auto/storage/goog4_request\n{}",
            hex::encode(Sha256::digest(canonical_request.as_bytes()))
        );
        assert_eq!(
            String::from_utf8(signed.lock().unwrap().clone()).unwrap(),
            expected
        );
        assert!(request.url.starts_with(
            "https://storage.googleapis.com/bucket/prefix/task-1?X-Goog-Algorithm=GOOG4-RSA-SHA256"
        ));
        assert!(!request.url.contains("sa@example"));
        assert_eq!(request.headers.len(), 3);
    }

    // A resource parameter is part of the canonical query too, and the scope
    // never carries the email.
    #[tokio::test]
    async fn a_resource_parameter_is_part_of_the_canonical_query() {
        let signed = Arc::new(Mutex::new(Vec::new()));
        let signer = RecordingSigner {
            signed: signed.clone(),
        };
        let request = sign_v4(
            &signer,
            SignRequest {
                endpoint: "https://storage.googleapis.com",
                bucket: "bucket",
                object: "object",
                method: "GET",
                headers: &[],
                query: &[("generation".to_owned(), "1712345678901234".to_owned())],
                lifetime_secs: 60,
                now_ms: 1_700_000_000_000,
            },
        )
        .await
        .unwrap();
        assert!(request.url.contains("generation=1712345678901234"));
        assert!(request.url.contains("X-Goog-Algorithm=GOOG4-RSA-SHA256"));
        let string = String::from_utf8(signed.lock().unwrap().clone()).unwrap();
        let scope = string.lines().nth(2).unwrap();
        assert_eq!(scope, "20231114/auto/storage/goog4_request");
        assert!(!scope.contains('@'));
    }
}
