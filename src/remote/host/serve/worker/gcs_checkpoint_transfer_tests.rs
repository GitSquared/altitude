//! Out-of-band checkpoint transfer against GCS, exercised end to end with a
//! local server that verifies the V4 signed capability with a real RSA key: the
//! native worker offer, claim, finish and cold restore all run, and the worker
//! moves a large workspace through authenticated requests. The signer is
//! injected, so no Application Default Credentials and no live cloud exist in
//! this sandbox; what is not verified here is Google's own server and its IAM
//! signBlob API. The opt-in `a_multi_gigabyte_checkpoint_transfers_and_restores`
//! moves a real >=2 GiB native capsule archive through the same fixture, restores
//! it cold and checks the restored files, and is skipped by default CI.
use std::{
    collections::HashMap,
    env, fs as std_fs, io,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{any, get},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::{StreamExt, future::BoxFuture, stream};
use iroh::SecretKey;
use md5::{Digest as _, Md5};
use ring::rand::SystemRandom;
use ring::signature::{
    RSA_PKCS1_2048_8192_SHA256, RSA_PKCS1_SHA256, RsaKeyPair, UnparsedPublicKey,
};
use serde_json::{Value, json};
use sha2::Sha256;
use tar::{Archive, Builder};
use tokio::{
    fs,
    fs::File,
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    spawn,
    task::{JoinHandle, spawn_blocking},
    time::sleep,
};
use uuid::Uuid;

use crate::{
    agent::AgentKind,
    config::Config,
    project::Project,
    task::{
        TaskDraft, TaskHistoryEvent, TaskState,
        checkpoint::{
            AccessToken, AccessTokenProvider, BlobSigner, CapsuleCodec, CheckpointRef,
            CheckpointStoreError, CheckpointTransfer, Checkpoints, ChecksumAlgorithm, GcsConfig,
            GcsStore, TransferDirection, TransferMethod,
        },
        store::{WorkerOutput, WorkerTurnBinding},
    },
};

use super::super::{
    settings::{CheckpointKind, CheckpointSettings, ServeSettings, WorkersSettings},
    worker_turn::{self, Completion, OutOfBandCapsule, TransferClaim, encode_capsule},
};

const BUCKET: &str = "altitude-fixture";
const EMAIL: &str = "altitude-fixture@fixture.iam.gserviceaccount.com";
const TOKEN: &str = "fixture-bearer-token";
/// A test-only 2048-bit RSA key in PKCS#8, so the fixture signs and verifies for
/// real without a service-account key or a live IAM call.
const RSA_DER: &str = "\
MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQCottincDa08stm2DhWIT97XxhT\
lb/R9tK9u25p4KuM+qv7CgHqkpgzbU0oSmz/KJkO6Pwp+xpoNvM194c2c1t/TaEMg9WjAMVyGB4G\
b6B62q5UlGnIVUdykVYTkca0sfcHhxGUS7vRJD2O91LCrEu3xhYG71ab1WPsA2YYUn2Mr5fRDlbh\
NSdsSFhY5PWwGZ1bwAH/WeCZw9cBEhuyXJpyDzO61JXVJ0mW0ydnlA5hnj/qrgPsrRCUtfjqGNDM\
gI1gDroBnMda951H9D8JpHs/l9a3h8FpX/MOSJVKClNAG4z9SByioXMbKRQFehJVRWzXpU/eamQp\
wM9Pf9VVwYQlAgMBAAECggEAIvBaxbITYj21qcK1SADyqJX077pfUxgOZIRgRUTlwfhXjVFxPCbH\
pj7Ib8OZ9u1tZQ0Sy47Y1SQsEc0FD12sYRyucW0L3QnX2dzsuuB7F3YaDCIAFiCy/yLh9IOH5vvD\
8KckGNXmO1WJ+gV1+iK8O36mKSF/ih4S51l81ySeI3gTNLwIoKcGLPNv8pG3oTwdIkBIvPBg3JMw\
SZ9T1juPEUm+SuXPN4eNeKOx7F+lus7vkgop3go91/U5wNekhdO9aw0I44fr6MxSEuV5HoLTqSmE\
2gqCf0NGkQp/i4g20jpwMdnmIMnyC5L2Mtk+OhtSTGpMM0/+4fU0suIW/jiVsQKBgQDlcYLUHD7x\
c5Q8Y3OcyXUdEbIFT6jCu9qvIQmONhuJIIDDI2Rdh7CBWLR9cH4pYFoneN8NovNwDQjwDu/PE6Ut\
cmZZC7y2uohF47365J/9M7qKCejIVpAPzzDRXNim3CLlvb9AEN7jWPle2NRMHnEuiZujg1iLa0WF\
8kYAOVi99wKBgQC8PeiqSr1+tIrSSEE+lr8XEXDYS+03RnuWPgz6BxeyYx7u9RG3otIOoiTNbNUe\
hsyJ5vLgtKKKrwCs/r75eGsLcqD8YCsSf9Yf82xwSGeEO8Cqi65HbpnBg7tUJckhqxiscuBO0xkM\
cqTFlpbQo3J0B6HX3BWnNl59f4C4NT13wwKBgB5xyWJLvS5cn7bDm3uaX6fTyUNbJpFwS7whLhto\
oo63eV5rO84NSyZeltRuMM9csZm7OB2fGZ4snJr94GQhvzEglOQL4qZ8acicR4EbBP+b9YyLdA/h\
LIxseZXONBEv9JF3dAEUO/7+t1gWfVT8VRhPug8gRod5XGhBlXhCI7xRAoGACAxVkEJVy78IWGlC\
cNydGu1h9713TO+0hP3uLBp1huj5/5l2wnUxqfKAxE+s5Ps6b4LyS20treRBkSPrIltlqD2kaGXs\
MYRJsWAE+N//nQW4/RGvx9oQtNdfAQAEk23vRiA7OuOHpKKaLOB9Xjo+wHs7DjGYs2d9rrvu0vFj\
yWUCgYEAkOIbF9nyDsG3R47/7lIg9tLZ98RVLCkhctkiOK+BUbh/A4Dkm1VkLajMkv3Ka7ArMv3S\
NxDIYhi8WaSLe8qnSUZ+Ff3av19FsgZSgSG2bH/p3bjZBmxbED7XDT1msnTUQlxm7c6v3fF7eajD\
uxQP53ZGeqzUcPjSS7Dncon6TYc=";

/// One stored object: its bytes live in a file under the fixture's directory, so
/// a multi-gigabyte checkpoint never sits in memory.
#[derive(Clone)]
struct GcsObject {
    path: PathBuf,
    length: u64,
    md5: String,
    generation: u64,
}

#[derive(Clone)]
struct FakeGcs {
    objects: Arc<Mutex<HashMap<String, GcsObject>>>,
    generations: Arc<AtomicU64>,
    key: Arc<RsaKeyPair>,
    objects_dir: Arc<tempfile::TempDir>,
    throttle_bps: Arc<AtomicU64>,
    latency_ms: Arc<AtomicU64>,
}

impl FakeGcs {
    fn new() -> Self {
        let der = STANDARD.decode(RSA_DER).expect("the embedded test key");
        let key = RsaKeyPair::from_pkcs8(&der).expect("a valid PKCS#8 key");
        Self {
            objects: Arc::new(Mutex::new(HashMap::new())),
            generations: Arc::new(AtomicU64::new(1)),
            key: Arc::new(key),
            objects_dir: Arc::new(tempfile::tempdir().unwrap()),
            throttle_bps: Arc::new(AtomicU64::new(0)),
            latency_ms: Arc::new(AtomicU64::new(0)),
        }
    }

    fn set_throttle(&self, bytes_per_second: u64, latency_ms: u64) {
        self.throttle_bps.store(bytes_per_second, Ordering::Relaxed);
        self.latency_ms.store(latency_ms, Ordering::Relaxed);
    }

    fn object_keys(&self) -> Vec<String> {
        self.objects.lock().unwrap().keys().cloned().collect()
    }

    /// A fresh file under the fixture directory to hold one object's bytes.
    fn object_path(&self) -> PathBuf {
        self.objects_dir.path().join(Uuid::new_v4().to_string())
    }

    fn replace(&self, key: &str, bytes: &[u8]) {
        let generation = self.generations.fetch_add(1, Ordering::SeqCst);
        let md5 = STANDARD.encode(Md5::digest(bytes));
        let path = self.object_path();
        std_fs::write(&path, bytes).unwrap();
        self.objects.lock().unwrap().insert(
            key.to_owned(),
            GcsObject {
                path,
                length: bytes.len() as u64,
                md5,
                generation,
            },
        );
    }
}

/// A signer over the fixture's RSA key that produces exactly what the
/// production Application Default Credentials signer would: an RSA-SHA256
/// signature over the string to sign.
struct TestSigner {
    key: RsaKeyPair,
}

impl TestSigner {
    fn new() -> Self {
        let der = STANDARD.decode(RSA_DER).expect("the embedded test key");
        Self {
            key: RsaKeyPair::from_pkcs8(&der).expect("a valid PKCS#8 key"),
        }
    }
}

impl BlobSigner for TestSigner {
    fn client_email(&self) -> BoxFuture<'static, Result<String, CheckpointStoreError>> {
        Box::pin(async { Ok(EMAIL.to_owned()) })
    }

    fn sign(&self, payload: Vec<u8>) -> BoxFuture<'static, Result<Vec<u8>, CheckpointStoreError>> {
        let mut signature = vec![0u8; self.key.public().modulus_len()];
        let result = self
            .key
            .sign(
                &RSA_PKCS1_SHA256,
                &SystemRandom::new(),
                &payload,
                &mut signature,
            )
            .map(|()| signature)
            .map_err(|_| CheckpointStoreError::new("the fixture could not sign"));
        Box::pin(async move { result })
    }
}

struct StaticTokens;

impl AccessTokenProvider for StaticTokens {
    fn access_token(
        &self,
        _force_refresh: bool,
    ) -> BoxFuture<'static, Result<AccessToken, CheckpointStoreError>> {
        Box::pin(async {
            Ok(AccessToken {
                secret: TOKEN.into(),
            })
        })
    }
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&value[index + 1..index + 3], 16)
        {
            out.push(byte);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_pairs(uri: &Uri) -> Vec<(String, String)> {
    let Some(query) = uri.query() else {
        return Vec::new();
    };
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(name), percent_decode(value))
        })
        .collect()
}

fn rfc3986(value: &str) -> String {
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

fn authorized(headers: &HeaderMap) -> bool {
    headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        == Some(&format!("Bearer {TOKEN}"))
}

/// Rebuild the canonical request from the received HTTP request and verify the
/// V4 signature over it, exactly as GCS would.
fn verify_signature(
    gcs: &FakeGcs,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
) -> Result<(), StatusCode> {
    let query = query_pairs(uri);
    let param = |name: &str| {
        query
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    let (
        Some(algorithm),
        Some(credential),
        Some(date),
        Some(expires),
        Some(signed_headers),
        Some(signature),
    ) = (
        param("X-Goog-Algorithm"),
        param("X-Goog-Credential"),
        param("X-Goog-Date"),
        param("X-Goog-Expires"),
        param("X-Goog-SignedHeaders"),
        param("X-Goog-Signature"),
    )
    else {
        return Err(StatusCode::FORBIDDEN);
    };
    if algorithm != "GOOG4-RSA-SHA256" {
        return Err(StatusCode::FORBIDDEN);
    }
    let Some(scope) = credential.strip_prefix(&format!("{EMAIL}/")) else {
        return Err(StatusCode::FORBIDDEN);
    };
    let Some(scope_date) = scope.split('/').next() else {
        return Err(StatusCode::FORBIDDEN);
    };
    if scope_date != date.get(..8).unwrap_or_default() {
        return Err(StatusCode::FORBIDDEN);
    }
    let Ok(expires) = expires.parse::<u64>() else {
        return Err(StatusCode::FORBIDDEN);
    };
    if expires == 0 || expires > 604800 {
        return Err(StatusCode::FORBIDDEN);
    }
    let Ok(issued) = chrono::NaiveDateTime::parse_from_str(date, "%Y%m%dT%H%M%SZ") else {
        return Err(StatusCode::FORBIDDEN);
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    if now > issued.and_utc().timestamp() + expires as i64 {
        return Err(StatusCode::FORBIDDEN);
    }
    // Google's canonical query is every unsigned query parameter, the X-Goog-*
    // auth parameters included, excluding only X-Goog-Signature. Filtering out
    // the auth params here would verify a signature GCS would reject.
    let mut canonical_params: Vec<(&str, &str)> = query
        .iter()
        .filter(|(name, _)| name != "X-Goog-Signature")
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    canonical_params.sort();
    let canonical_query = canonical_params
        .iter()
        .map(|(name, value)| format!("{}={}", rfc3986(name), rfc3986(value)))
        .collect::<Vec<_>>()
        .join("&");
    let mut canonical_headers = String::new();
    for name in signed_headers.split(';') {
        let value = headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .trim();
        canonical_headers.push_str(name);
        canonical_headers.push(':');
        canonical_headers.push_str(value);
        canonical_headers.push('\n');
    }
    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\nUNSIGNED-PAYLOAD",
        method.as_str(),
        uri.path(),
        canonical_query,
        canonical_headers,
        signed_headers
    );
    let hashed = hex::encode(Sha256::digest(canonical_request.as_bytes()));
    let string_to_sign = format!("GOOG4-RSA-SHA256\n{date}\n{scope}\n{hashed}");
    let Ok(signature) = hex::decode(signature) else {
        return Err(StatusCode::FORBIDDEN);
    };
    UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, gcs.key.public().as_ref())
        .verify(string_to_sign.as_bytes(), &signature)
        .map_err(|_| StatusCode::FORBIDDEN)
}

async fn pace(started: Instant, bytes: u64, bytes_per_second: u64) {
    if bytes_per_second == 0 {
        return;
    }
    let expected = Duration::from_secs_f64(bytes as f64 / bytes_per_second as f64);
    if let Some(remaining) = expected.checked_sub(started.elapsed()) {
        sleep(remaining).await;
    }
}

/// Write a request body to `path` while hashing it, so a multi-gigabyte upload
/// costs one fixed buffer rather than the whole object in memory.
async fn stream_body_to_file(
    body: Body,
    path: &Path,
    bytes_per_second: u64,
) -> Result<(u64, String), StatusCode> {
    let started = Instant::now();
    let mut file = File::create(path)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut md5 = Md5::new();
    let mut length = 0u64;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| StatusCode::BAD_REQUEST)?;
        length += chunk.len() as u64;
        md5.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        pace(started, length, bytes_per_second).await;
    }
    file.flush()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok((length, STANDARD.encode(md5.finalize())))
}

/// Stream a stored object back in fixed buffers, never holding it in memory.
fn file_body(file: File, bytes_per_second: u64) -> Body {
    let started = Instant::now();
    let stream = stream::try_unfold((file, 0u64), move |(mut file, sent)| async move {
        let mut buffer = vec![0u8; 64 * 1024];
        let read = file.read(&mut buffer).await?;
        if read == 0 {
            return Ok::<_, io::Error>(None);
        }
        let sent = sent + read as u64;
        pace(started, sent, bytes_per_second).await;
        buffer.truncate(read);
        Ok(Some((Bytes::from(buffer), (file, sent))))
    });
    Body::from_stream(stream)
}

async fn dispatch(
    State(gcs): State<FakeGcs>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let latency = gcs.latency_ms.load(Ordering::Relaxed);
    if latency > 0 {
        sleep(Duration::from_millis(latency)).await;
    }
    let path = uri.path().to_owned();
    if let Some(rest) = path.strip_prefix("/storage/v1/b/") {
        return json_api(&gcs, &method, rest, &uri, &headers).await;
    }
    if let Some(rest) = path.strip_prefix("/upload/storage/v1/b/") {
        return upload_api(&gcs, rest, &uri, &headers, body).await;
    }
    signed_api(&gcs, &method, &uri, &headers, body).await
}

/// The JSON API media upload the inline (coordinator-side) path uses: a bearer
/// token, a provider-validated Content-MD5 and a create-only precondition.
async fn upload_api(
    gcs: &FakeGcs,
    rest: &str,
    uri: &Uri,
    headers: &HeaderMap,
    body: Body,
) -> Response {
    if !authorized(headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some((bucket, _)) = rest.split_once("/o") else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if bucket != BUCKET {
        return StatusCode::NOT_FOUND.into_response();
    }
    let query = query_pairs(uri);
    let Some(name) = query
        .iter()
        .find(|(key, _)| key == "name")
        .map(|(_, value)| value.clone())
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let path = gcs.object_path();
    let throttle = gcs.throttle_bps.load(Ordering::Relaxed);
    let (length, computed) = match stream_body_to_file(body, &path, throttle).await {
        Ok(written) => written,
        Err(status) => return status.into_response(),
    };
    if let Some(supplied) = headers
        .get("content-md5")
        .and_then(|value| value.to_str().ok())
        && supplied != computed
    {
        let _ = fs::remove_file(&path).await;
        return StatusCode::BAD_REQUEST.into_response();
    }
    if query
        .iter()
        .any(|(key, value)| key == "ifGenerationMatch" && value == "0")
        && gcs.objects.lock().unwrap().contains_key(&name)
    {
        let _ = fs::remove_file(&path).await;
        return StatusCode::PRECONDITION_FAILED.into_response();
    }
    let generation = gcs.generations.fetch_add(1, Ordering::SeqCst);
    gcs.objects.lock().unwrap().insert(
        name.clone(),
        GcsObject {
            path,
            length,
            md5: computed.clone(),
            generation,
        },
    );
    json_response(json!({
        "name": name,
        "bucket": BUCKET,
        "generation": generation.to_string(),
        "size": length.to_string(),
        "md5Hash": computed,
    }))
}

async fn json_api(
    gcs: &FakeGcs,
    method: &Method,
    rest: &str,
    uri: &Uri,
    headers: &HeaderMap,
) -> Response {
    if !authorized(headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some((bucket, object)) = rest.split_once("/o/") else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if bucket != BUCKET {
        return StatusCode::NOT_FOUND.into_response();
    }
    let object = percent_decode(object);
    let query = query_pairs(uri);
    match method.as_str() {
        "GET" => {
            let stored = gcs.objects.lock().unwrap().get(&object).cloned();
            let Some(stored) = stored else {
                return StatusCode::NOT_FOUND.into_response();
            };
            if let Some(required) = query
                .iter()
                .find(|(name, _)| name == "ifGenerationMatch")
                .and_then(|(_, value)| value.parse::<u64>().ok())
                && stored.generation != required
            {
                return StatusCode::PRECONDITION_FAILED.into_response();
            }
            if query
                .iter()
                .any(|(name, value)| name == "alt" && value == "media")
            {
                let Ok(file) = File::open(&stored.path).await else {
                    return StatusCode::NOT_FOUND.into_response();
                };
                let throttle = gcs.throttle_bps.load(Ordering::Relaxed);
                return (
                    [("content-type", "application/octet-stream")],
                    file_body(file, throttle),
                )
                    .into_response();
            }
            json_response(json!({
                "name": object,
                "bucket": BUCKET,
                "generation": stored.generation.to_string(),
                "size": stored.length.to_string(),
                "md5Hash": stored.md5,
            }))
        }
        "DELETE" => {
            gcs.objects.lock().unwrap().remove(&object);
            StatusCode::NO_CONTENT.into_response()
        }
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

async fn signed_api(
    gcs: &FakeGcs,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: Body,
) -> Response {
    if let Err(status) = verify_signature(gcs, method, uri, headers) {
        return status.into_response();
    }
    let path = uri.path();
    let Some((bucket, object)) = path.trim_start_matches('/').split_once('/') else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if bucket != BUCKET {
        return StatusCode::NOT_FOUND.into_response();
    }
    let object = percent_decode(object);
    match method.as_str() {
        "PUT" => {
            // The provider validates the body against the Content-MD5 the
            // signature bound, streaming it so the checkpoint is never held.
            let file = gcs.object_path();
            let throttle = gcs.throttle_bps.load(Ordering::Relaxed);
            let (_, computed) = match stream_body_to_file(body, &file, throttle).await {
                Ok(written) => written,
                Err(status) => return status.into_response(),
            };
            let signed_md5 = headers
                .get("content-md5")
                .and_then(|value| value.to_str().ok());
            if signed_md5 != Some(computed.as_str()) {
                let _ = fs::remove_file(&file).await;
                return StatusCode::BAD_REQUEST.into_response();
            }
            if headers
                .get("x-goog-if-generation-match")
                .and_then(|value| value.to_str().ok())
                != Some("0")
            {
                let _ = fs::remove_file(&file).await;
                return StatusCode::FORBIDDEN.into_response();
            }
            if gcs.objects.lock().unwrap().contains_key(&object) {
                let _ = fs::remove_file(&file).await;
                return StatusCode::PRECONDITION_FAILED.into_response();
            }
            let length = std_fs::metadata(&file)
                .map(|value| value.len())
                .unwrap_or(0);
            let generation = gcs.generations.fetch_add(1, Ordering::SeqCst);
            gcs.objects.lock().unwrap().insert(
                object,
                GcsObject {
                    path: file,
                    length,
                    md5: computed,
                    generation,
                },
            );
            StatusCode::OK.into_response()
        }
        "GET" => {
            let required = query_pairs(uri)
                .iter()
                .find(|(name, _)| name == "generation")
                .and_then(|(_, value)| value.parse::<u64>().ok());
            let stored = gcs.objects.lock().unwrap().get(&object).cloned();
            let Some(stored) = stored else {
                return StatusCode::NOT_FOUND.into_response();
            };
            if required != Some(stored.generation) {
                return StatusCode::PRECONDITION_FAILED.into_response();
            }
            let Ok(file) = File::open(&stored.path).await else {
                return StatusCode::NOT_FOUND.into_response();
            };
            let throttle = gcs.throttle_bps.load(Ordering::Relaxed);
            (
                [("content-type", "application/octet-stream")],
                file_body(file, throttle),
            )
                .into_response()
        }
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

fn json_response(value: Value) -> Response {
    let body = serde_json::to_vec(&value).expect("a JSON body");
    ([("content-type", "application/json")], body).into_response()
}

async fn start_fake_gcs() -> (FakeGcs, String, JoinHandle<()>) {
    let gcs = FakeGcs::new();
    let router = Router::new()
        .fallback(any(dispatch))
        .layer(DefaultBodyLimit::max(64 * 1024 * 1024))
        .with_state(gcs.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address: SocketAddr = listener.local_addr().unwrap();
    let server = spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (gcs, format!("http://{address}"), server)
}

struct Fixture {
    _root: tempfile::TempDir,
    config: Config,
    settings: ServeSettings,
    state: TaskState,
    task: String,
    turn: String,
    worker: String,
    audience: String,
    key: SecretKey,
    checkpoints: Checkpoints,
    gcs: FakeGcs,
    server: JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn settings_with(out_of_band: bool, max_checkpoint_bytes: u64, compression: bool) -> ServeSettings {
    ServeSettings {
        workers: Some(WorkersSettings {
            https_url: Some("https://coordinator.example/worker".into()),
            provision: "true".into(),
            deprovision: "true".into(),
            max: 4,
            provision_timeout_secs: 10,
            deprovision_timeout_secs: 10,
            enqueue: None,
            enqueue_timeout_secs: 30,
        }),
        checkpoints: Some(CheckpointSettings {
            kind: CheckpointKind::Gcs,
            endpoint: None,
            bucket: BUCKET.into(),
            region: None,
            access_key_id_env: "AWS_ACCESS_KEY_ID".into(),
            secret_access_key_env: "AWS_SECRET_ACCESS_KEY".into(),
            path_style: false,
            prefix: Some("altitude".into()),
            reference_label: None,
            out_of_band,
            compression,
            max_checkpoint_bytes,
            transfer_lifetime_secs: 300,
        }),
        ..ServeSettings::default()
    }
}

fn checkpoints(
    endpoint: &str,
    staging: &Path,
    out_of_band: bool,
    max_expanded: u64,
) -> Checkpoints {
    let store = GcsStore::with_transport(
        GcsConfig {
            endpoint: endpoint.to_owned(),
            bucket: BUCKET.to_owned(),
            prefix: Some("altitude".into()),
            reference_label: None,
            out_of_band,
        },
        staging.to_owned(),
        Arc::new(StaticTokens),
        out_of_band.then(|| Arc::new(TestSigner::new()) as Arc<dyn BlobSigner>),
    )
    .unwrap();
    Checkpoints::local(staging.to_owned())
        .with_blob(Arc::new(store))
        .with_out_of_band(out_of_band)
        .with_max_expanded_bytes(max_expanded)
}

async fn fixture() -> Fixture {
    fixture_with(true).await
}

async fn fixture_with(out_of_band: bool) -> Fixture {
    fixture_with_max(out_of_band, 64 * 1024 * 1024).await
}

async fn fixture_with_max(out_of_band: bool, max_checkpoint_bytes: u64) -> Fixture {
    fixture_with_options(out_of_band, max_checkpoint_bytes, false).await
}

async fn fixture_with_options(
    out_of_band: bool,
    max_checkpoint_bytes: u64,
    compression: bool,
) -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let config = Config::at(
        root.path().join("config"),
        root.path().join("data"),
        root.path().join("cache"),
    )
    .serve();
    let (gcs, endpoint, server) = start_fake_gcs().await;
    let settings = settings_with(out_of_band, max_checkpoint_bytes, compression);
    let checkpoints = checkpoints(
        &endpoint,
        &config.capsules_dir(),
        out_of_band,
        max_checkpoint_bytes,
    );
    let state = TaskState::open(&config, None).await.unwrap();
    let task = state
        .create(
            TaskDraft {
                intent: "park a large workspace in GCS".into(),
                project: Project::new("fixture"),
                operator_id: "operator".into(),
                operator_label: "Operator".into(),
                host: "fixture".into(),
                agent_kind: Some(AgentKind::Pi),
                agent_conversation_id: Some("fixture-conversation".into()),
            },
            None,
            &[],
        )
        .await
        .unwrap();
    let claim = Uuid::new_v4().to_string();
    let worker = format!("https-{claim}");
    // The store handles the turn's key, while the audience and worker key are
    // the binding the native protocol signs claims with.
    let audience = SecretKey::generate().public().to_string();
    let key = SecretKey::generate();
    state
        .claim_start(&task.id, &claim, &worker)
        .await
        .unwrap()
        .unwrap();
    assert!(
        WorkerTurnBinding::launch(&state, &task.id, &claim, &worker)
            .await
            .unwrap()
    );
    let binding = WorkerTurnBinding {
        task: &task.id,
        claim: &claim,
        claim_owner: &worker,
        coordinator: &audience,
        worker: &worker,
        worker_key: &key.public().to_string(),
        sandbox: &worker,
    };
    let revision = binding.prelaunch_revision(&state).await.unwrap().unwrap();
    assert!(binding.accept(&state, Some(revision)).await.unwrap());
    let turn = binding.turn_id();
    Fixture {
        _root: root,
        config,
        settings,
        state,
        task: task.id,
        turn,
        worker,
        audience,
        key,
        checkpoints,
        gcs,
        server,
    }
}

fn resumable_output() -> WorkerOutput {
    WorkerOutput {
        model: Some("fixture".into()),
        usage: Default::default(),
        questions: Vec::new(),
    }
}

fn output_digest(output: &WorkerOutput) -> String {
    blake3::hash(&serde_json::to_vec(output).unwrap())
        .to_hex()
        .to_string()
}

async fn write_capsule(
    directory: &Path,
    seed: u8,
    marker: &[u8],
) -> (PathBuf, u64, String, String) {
    let path = directory.join(format!("resume-{seed}.capsule"));
    let mut body = vec![seed; 20 * 1024 * 1024];
    body.extend_from_slice(marker);
    fs::write(&path, &body).await.unwrap();
    let (length, blake3, checksum) = super::https::capsule_digest(&path, ChecksumAlgorithm::Md5)
        .await
        .unwrap();
    (path, length, blake3, checksum)
}

fn upload_claim(
    fixture: &Fixture,
    length: u64,
    blake3: String,
    checksum: String,
    output_digest: String,
) -> TransferClaim {
    TransferClaim {
        task: fixture.task.clone(),
        turn: fixture.turn.clone(),
        direction: TransferDirection::Upload,
        length,
        checksum,
        algorithm: ChecksumAlgorithm::Md5,
        digest: Some(blake3),
        output_digest: Some(output_digest),
    }
}

fn download_claim(fixture: &Fixture, turn: &str, length: u64, checksum: String) -> TransferClaim {
    TransferClaim {
        task: fixture.task.clone(),
        turn: turn.to_owned(),
        direction: TransferDirection::Download,
        length,
        checksum,
        algorithm: ChecksumAlgorithm::Md5,
        digest: None,
        output_digest: None,
    }
}

async fn grant(fixture: &Fixture, claim: TransferClaim) -> Option<CheckpointTransfer> {
    worker_turn::transfer(
        &fixture.settings,
        &fixture.state,
        &fixture.worker,
        &fixture.audience,
        &fixture.key.public().to_string(),
        &claim,
        &fixture.checkpoints,
    )
    .await
    .unwrap()
}

async fn finish(fixture: &Fixture, completion: &Completion) -> Option<String> {
    worker_turn::finish(
        &fixture.settings,
        &fixture.state,
        &fixture.worker,
        &fixture.audience,
        &fixture.key.public().to_string(),
        completion,
        &fixture.checkpoints,
    )
    .await
    .unwrap()
}

/// Upload a capsule through a capability and settle it, leaving a durable
/// out-of-band checkpoint behind.
async fn recorded_checkpoint(
    fixture: &Fixture,
    directory: &Path,
    seed: u8,
    marker: &[u8],
) -> (PathBuf, u64, String, String) {
    let (source, length, blake3, checksum) = write_capsule(directory, seed, marker).await;
    let output = resumable_output();
    let output_digest = output_digest(&output);
    let upload = grant(
        fixture,
        upload_claim(
            fixture,
            length,
            blake3.clone(),
            checksum.clone(),
            output_digest.clone(),
        ),
    )
    .await
    .expect("an upload capability");
    let client = reqwest::Client::builder().build().unwrap();
    super::https::upload_transfer(&client, &upload, &source)
        .await
        .unwrap();
    let completion = Completion {
        task: fixture.task.clone(),
        output,
        capsule_base64: String::new(),
        capsule_zstd: false,
        capsule_out_of_band: Some(OutOfBandCapsule {
            length,
            blake3: blake3.clone(),
            sha256: None,
            md5: Some(checksum.clone()),
            codec: CapsuleCodec::Raw,
            expanded_length: None,
            output_digest,
        }),
    };
    assert_eq!(
        finish(fixture, &completion).await.as_deref(),
        Some(fixture.turn.as_str())
    );
    (source, length, blake3, checksum)
}

/// A fresh worker claim on the settled task, and the continuation it is offered.
async fn cold_offer(fixture: &Fixture) -> (TaskState, String, SecretKey, worker_turn::Offer) {
    let reopened = TaskState::open(&fixture.config, None).await.unwrap();
    let claim = Uuid::new_v4().to_string();
    let worker = format!("https-{claim}");
    reopened
        .claim_start(&fixture.task, &claim, &worker)
        .await
        .unwrap()
        .unwrap();
    WorkerTurnBinding::launch(&reopened, &fixture.task, &claim, &worker)
        .await
        .unwrap();
    let key = SecretKey::generate();
    let offer = worker_turn::offer(
        &fixture.settings,
        &reopened,
        &worker,
        &fixture.audience,
        &key.public().to_string(),
        &fixture.checkpoints,
    )
    .await
    .unwrap()
    .expect("a continuation offer");
    (reopened, worker, key, offer)
}

#[tokio::test]
async fn a_large_checkpoint_moves_through_an_authenticated_gcs_capability() {
    let fixture = fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let (source, length, blake3, checksum) =
        write_capsule(directory.path(), 0x5a, b"a tracked and untracked workspace").await;
    assert!(length > 16 * 1024 * 1024);

    let output = resumable_output();
    let output_digest = output_digest(&output);
    let upload = grant(
        &fixture,
        upload_claim(
            &fixture,
            length,
            blake3.clone(),
            checksum.clone(),
            output_digest.clone(),
        ),
    )
    .await
    .expect("the coordinator grants an upload capability");
    assert_eq!(upload.algorithm, ChecksumAlgorithm::Md5);
    assert_eq!(upload.checksum, checksum);
    assert!(
        upload
            .headers
            .contains(&("content-length".to_owned(), length.to_string())),
        "the capability binds the provider-enforced length: {:?}",
        upload.headers
    );
    let client = reqwest::Client::builder().build().unwrap();
    super::https::upload_transfer(&client, &upload, &source)
        .await
        .unwrap();
    assert_eq!(fixture.gcs.object_keys().len(), 1);

    // A lost acknowledgement is a safe replay: the create-only precondition
    // refuses the second write, which the worker treats as already stored.
    super::https::upload_transfer(&client, &upload, &source)
        .await
        .unwrap();
    assert_eq!(fixture.gcs.object_keys().len(), 1);

    let completion = Completion {
        task: fixture.task.clone(),
        output: output.clone(),
        capsule_base64: String::new(),
        capsule_zstd: false,
        capsule_out_of_band: Some(OutOfBandCapsule {
            length,
            blake3: blake3.clone(),
            sha256: None,
            md5: Some(checksum.clone()),
            codec: CapsuleCodec::Raw,
            expanded_length: None,
            output_digest: output_digest.clone(),
        }),
    };
    assert_eq!(
        finish(&fixture, &completion).await.as_deref(),
        Some(fixture.turn.as_str())
    );
    let recorded = fixture
        .state
        .get(&fixture.task)
        .await
        .unwrap()
        .unwrap()
        .facts
        .capsule_path
        .expect("a durable reference");
    assert!(recorded.starts_with("gcs:"), "{recorded}");
    assert!(recorded.contains("md5="), "{recorded}");
    assert!(
        recorded.contains("version="),
        "the generation is pinned: {recorded}"
    );

    // Cold restore: a fresh claim and worker get an out-of-band handle carrying
    // the provider checksum, fetch the object under a fresh capability and
    // verify it end to end.
    let reopened = TaskState::open(&fixture.config, None).await.unwrap();
    let claim = Uuid::new_v4().to_string();
    let worker = format!("https-{claim}");
    reopened
        .claim_start(&fixture.task, &claim, &worker)
        .await
        .unwrap()
        .unwrap();
    WorkerTurnBinding::launch(&reopened, &fixture.task, &claim, &worker)
        .await
        .unwrap();
    let key = SecretKey::generate();
    let offer = worker_turn::offer(
        &fixture.settings,
        &reopened,
        &worker,
        &fixture.audience,
        &key.public().to_string(),
        &fixture.checkpoints,
    )
    .await
    .unwrap()
    .expect("a continuation offer");
    assert_eq!(offer.transfer_algorithm, Some(ChecksumAlgorithm::Md5));
    let handle = offer.checkpoint.clone().expect("a checkpoint handle");
    assert!(handle.out_of_band);
    // The durable BLAKE3 travels in a GCS offer so the restore checks the bytes
    // end to end, not only against the provider's MD5.
    assert_eq!(handle.digest, blake3);
    assert_eq!(handle.sha256, None);
    assert_eq!(handle.md5.as_deref(), Some(checksum.as_str()));
    assert_eq!(handle.length, length);

    let download = worker_turn::transfer(
        &fixture.settings,
        &reopened,
        &worker,
        &fixture.audience,
        &key.public().to_string(),
        &download_claim(&fixture, &offer.turn, length, checksum.clone()),
        &fixture.checkpoints,
    )
    .await
    .unwrap()
    .expect("the coordinator grants a download capability");
    let restored = directory.path().join("restored.capsule");
    // The native restore helper, not a raw download: it validates the capability
    // against the offer and streams the durable BLAKE3 check while it writes.
    super::https::restore_out_of_band(&client, &download, &handle, &restored, None)
        .await
        .unwrap();
    assert_eq!(
        fs::read(&restored).await.unwrap(),
        fs::read(&source).await.unwrap()
    );
}

#[tokio::test]
async fn a_body_that_does_not_match_the_bound_checksum_is_refused() {
    let fixture = fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let (source, length, blake3, checksum) =
        write_capsule(directory.path(), 0x11, b"the only capture").await;
    let output = resumable_output();
    let upload = grant(
        &fixture,
        upload_claim(&fixture, length, blake3, checksum, output_digest(&output)),
    )
    .await
    .unwrap();
    let client = reqwest::Client::builder().build().unwrap();

    // The signed Content-MD5 names the capture; a different body is refused by
    // the provider and nothing is committed.
    let tampered = vec![0u8; length as usize];
    let mut request = client.put(&upload.url);
    for (name, value) in &upload.headers {
        request = request.header(name, value);
    }
    assert_eq!(
        request.body(tampered).send().await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    assert!(fixture.gcs.object_keys().is_empty());
    assert!(!source.metadata().map(|m| m.len() == 0).unwrap_or(true));
}

#[tokio::test]
async fn a_claim_the_store_cannot_prove_is_refused() {
    let fixture = fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let (_, length, blake3, checksum) = write_capsule(directory.path(), 0x22, b"claim").await;
    let output = resumable_output();
    let output_digest = output_digest(&output);

    // A checksum computed with the wrong algorithm is not one this store proves.
    let mut wrong_algorithm = upload_claim(
        &fixture,
        length,
        blake3.clone(),
        checksum.clone(),
        output_digest.clone(),
    );
    wrong_algorithm.algorithm = ChecksumAlgorithm::Sha256;
    assert!(grant(&fixture, wrong_algorithm).await.is_none());

    // A checksum that does not decode to the algorithm's width is refused too.
    let mut malformed = upload_claim(&fixture, length, blake3, checksum.clone(), output_digest);
    malformed.checksum = "not-base64".into();
    assert!(grant(&fixture, malformed).await.is_none());

    // A stale turn gets nothing.
    let mut stale = upload_claim(&fixture, length, "a".repeat(64), checksum, "b".repeat(64));
    stale.turn = format!("worker-{}", "0".repeat(64));
    assert!(grant(&fixture, stale).await.is_none());
}

#[tokio::test]
async fn a_download_claim_that_does_not_match_the_durable_manifest_is_refused() {
    let fixture = fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let (source, length, blake3, checksum) =
        write_capsule(directory.path(), 0x33, b"manifest").await;
    let output = resumable_output();
    let upload = grant(
        &fixture,
        upload_claim(
            &fixture,
            length,
            blake3.clone(),
            checksum.clone(),
            output_digest(&output),
        ),
    )
    .await
    .unwrap();
    let client = reqwest::Client::builder().build().unwrap();
    super::https::upload_transfer(&client, &upload, &source)
        .await
        .unwrap();
    let completion = Completion {
        task: fixture.task.clone(),
        output,
        capsule_base64: String::new(),
        capsule_zstd: false,
        capsule_out_of_band: Some(OutOfBandCapsule {
            length,
            blake3,
            sha256: None,
            md5: Some(checksum.clone()),
            codec: CapsuleCodec::Raw,
            expanded_length: None,
            output_digest: output_digest(&resumable_output()),
        }),
    };
    finish(&fixture, &completion).await.unwrap();

    // Cold boot.
    let reopened = TaskState::open(&fixture.config, None).await.unwrap();
    let claim = Uuid::new_v4().to_string();
    let worker = format!("https-{claim}");
    reopened
        .claim_start(&fixture.task, &claim, &worker)
        .await
        .unwrap()
        .unwrap();
    WorkerTurnBinding::launch(&reopened, &fixture.task, &claim, &worker)
        .await
        .unwrap();
    let key = SecretKey::generate();
    let offer = worker_turn::offer(
        &fixture.settings,
        &reopened,
        &worker,
        &fixture.audience,
        &key.public().to_string(),
        &fixture.checkpoints,
    )
    .await
    .unwrap()
    .unwrap();
    // A different checksum or length is not the object the manifest names.
    let other = STANDARD.encode([0xAB; 16]);
    assert!(
        worker_turn::transfer(
            &fixture.settings,
            &reopened,
            &worker,
            &fixture.audience,
            &key.public().to_string(),
            &download_claim(&fixture, &offer.turn, length, other),
            &fixture.checkpoints,
        )
        .await
        .unwrap()
        .is_none()
    );
}

#[tokio::test]
async fn a_replaced_object_is_refused_after_a_cold_boot() {
    let fixture = fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let (source, length, blake3, checksum) =
        write_capsule(directory.path(), 0x44, b"original").await;
    let output = resumable_output();
    let output_digest = output_digest(&output);
    let upload = grant(
        &fixture,
        upload_claim(
            &fixture,
            length,
            blake3.clone(),
            checksum.clone(),
            output_digest.clone(),
        ),
    )
    .await
    .unwrap();
    let client = reqwest::Client::builder().build().unwrap();
    super::https::upload_transfer(&client, &upload, &source)
        .await
        .unwrap();
    let completion = Completion {
        task: fixture.task.clone(),
        output,
        capsule_base64: String::new(),
        capsule_zstd: false,
        capsule_out_of_band: Some(OutOfBandCapsule {
            length,
            blake3,
            sha256: None,
            md5: Some(checksum),
            codec: CapsuleCodec::Raw,
            expanded_length: None,
            output_digest,
        }),
    };
    finish(&fixture, &completion).await.unwrap();
    let recorded = fixture
        .state
        .get(&fixture.task)
        .await
        .unwrap()
        .unwrap()
        .facts
        .capsule_path
        .unwrap();
    let bare = recorded.split('#').next().unwrap();
    let object = bare.split_once('/').map(|(_, key)| key.to_owned()).unwrap();
    // A different, itself-valid object now sits under the same name: a delete
    // and recreate moves the generation on.
    fixture
        .gcs
        .replace(&object, b"a different but valid object");

    let reopened = TaskState::open(&fixture.config, None).await.unwrap();
    let claim = Uuid::new_v4().to_string();
    let worker = format!("https-{claim}");
    reopened
        .claim_start(&fixture.task, &claim, &worker)
        .await
        .unwrap()
        .unwrap();
    WorkerTurnBinding::launch(&reopened, &fixture.task, &claim, &worker)
        .await
        .unwrap();
    let key = SecretKey::generate();
    let offer = worker_turn::offer(
        &fixture.settings,
        &reopened,
        &worker,
        &fixture.audience,
        &key.public().to_string(),
        &fixture.checkpoints,
    )
    .await
    .unwrap();
    assert!(offer.is_none(), "a replaced object must not be offered");
}

#[tokio::test]
async fn a_tampered_capability_is_refused() {
    let fixture = fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let (source, length, blake3, checksum) = write_capsule(directory.path(), 0x55, b"signed").await;
    let output = resumable_output();
    let mut upload = grant(
        &fixture,
        upload_claim(&fixture, length, blake3, checksum, output_digest(&output)),
    )
    .await
    .unwrap();
    // A capability whose signature is changed is refused and stores nothing.
    upload.url = upload
        .url
        .replace("X-Goog-Signature=", "X-Goog-Signature=00");
    let client = reqwest::Client::builder().build().unwrap();
    assert!(
        super::https::upload_transfer(&client, &upload, &source)
            .await
            .is_err()
    );
    assert!(fixture.gcs.object_keys().is_empty());
}

fn with_generation(url: &str, value: &str) -> String {
    let marker = "generation=";
    let start = url.find(marker).expect("a signed generation") + marker.len();
    let end = url[start..]
        .find('&')
        .map(|index| start + index)
        .unwrap_or(url.len());
    format!("{}{value}{}", &url[..start], &url[end..])
}

#[tokio::test]
async fn a_provider_valid_object_with_a_wrong_blake3_is_refused() {
    let fixture = fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let (_, length, _, checksum) =
        recorded_checkpoint(&fixture, directory.path(), 0x66, b"blake3").await;
    let (reopened, worker, key, offer) = cold_offer(&fixture).await;
    let mut handle = offer.checkpoint.clone().expect("a checkpoint handle");
    assert_eq!(handle.md5.as_deref(), Some(checksum.as_str()));
    // The provider MD5 and length are exactly right; only the durable BLAKE3 is
    // not the object's, as a corrupted manifest would be. The native restore
    // must refuse it and leave no partial behind.
    handle.digest = "0".repeat(64);
    let download = worker_turn::transfer(
        &fixture.settings,
        &reopened,
        &worker,
        &fixture.audience,
        &key.public().to_string(),
        &download_claim(&fixture, &offer.turn, length, checksum),
        &fixture.checkpoints,
    )
    .await
    .unwrap()
    .expect("a download capability");
    let destination = directory.path().join("wrong-blake3.capsule");
    let client = reqwest::Client::builder().build().unwrap();
    assert!(
        super::https::restore_out_of_band(&client, &download, &handle, &destination, None)
            .await
            .is_err()
    );
    assert!(!destination.exists(), "a blake3 mismatch leaves no partial");
}

#[tokio::test]
async fn a_tampered_expiry_or_credential_is_refused() {
    let fixture = fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let (source, length, blake3, checksum) =
        write_capsule(directory.path(), 0x88, b"tamper-params").await;
    let output = resumable_output();
    let upload = grant(
        &fixture,
        upload_claim(&fixture, length, blake3, checksum, output_digest(&output)),
    )
    .await
    .unwrap();
    let client = reqwest::Client::builder().build().unwrap();
    let body = fs::read(&source).await.unwrap();
    let tampered = [
        upload
            .url
            .replace("X-Goog-Expires=300", "X-Goog-Expires=600"),
        upload.url.replace(
            "altitude-fixture%40fixture.iam.gserviceaccount.com",
            "attacker%40example.com",
        ),
    ];
    for url in tampered {
        assert_ne!(url, upload.url);
        let mut request = client.put(&url);
        for (name, value) in &upload.headers {
            request = request.header(name, value);
        }
        assert_eq!(
            request.body(body.clone()).send().await.unwrap().status(),
            StatusCode::FORBIDDEN,
            "a changed signed parameter is not the one the signature covers"
        );
    }
    assert!(fixture.gcs.object_keys().is_empty());
}

#[tokio::test]
async fn a_tampered_download_generation_is_refused() {
    let fixture = fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let (_, length, _, checksum) =
        recorded_checkpoint(&fixture, directory.path(), 0x99, b"generation").await;
    let (reopened, worker, key, offer) = cold_offer(&fixture).await;
    let mut download = worker_turn::transfer(
        &fixture.settings,
        &reopened,
        &worker,
        &fixture.audience,
        &key.public().to_string(),
        &download_claim(&fixture, &offer.turn, length, checksum),
        &fixture.checkpoints,
    )
    .await
    .unwrap()
    .expect("a download capability");
    // The generation is part of the signed canonical query, so changing it is
    // not the capability the coordinator issued.
    download.url = with_generation(&download.url, "999999999");
    let destination = directory.path().join("tampered.capsule");
    let client = reqwest::Client::builder().build().unwrap();
    assert!(
        super::https::download_transfer(&client, &download, &destination, None)
            .await
            .is_err()
    );
    assert!(!destination.exists());
}

#[tokio::test]
async fn an_inline_gcs_checkpoint_restores_across_a_cold_boot() {
    // A deployment that leaves out_of_band off keeps the bounded inline path.
    let fixture = fixture_with(false).await;
    let capsule = vec![b'i'; 64 * 1024];
    let (capsule_base64, capsule_zstd) = encode_capsule(&capsule[..]).await.unwrap();
    let completion = Completion {
        task: fixture.task.clone(),
        output: resumable_output(),
        capsule_base64,
        capsule_zstd,
        capsule_out_of_band: None,
    };
    assert_eq!(
        finish(&fixture, &completion).await.as_deref(),
        Some(fixture.turn.as_str())
    );
    let recorded = fixture
        .state
        .get(&fixture.task)
        .await
        .unwrap()
        .unwrap()
        .facts
        .capsule_path
        .unwrap();
    assert!(recorded.starts_with("gcs:"), "{recorded}");
    assert!(
        recorded.contains("version="),
        "the inline capture pins its generation: {recorded}"
    );
    assert!(
        !recorded.contains("md5="),
        "an inline manifest carries no provider checksum: {recorded}"
    );

    // Cold boot: the continuation is offered inline, with the durable blake3 and
    // no provider checksum, and reads the object back under its pinned
    // generation.
    let (_, _, _, offer) = cold_offer(&fixture).await;
    let handle = offer.checkpoint.clone().expect("a checkpoint handle");
    assert!(!handle.out_of_band);
    assert_eq!(handle.digest, blake3::hash(&capsule).to_hex().to_string());
    assert_eq!(handle.sha256, None);
    assert_eq!(handle.md5, None);
    assert_eq!(handle.length, capsule.len() as u64);
    assert_eq!(offer.transfer_algorithm, None);
    let restored = fixture
        .checkpoints
        .get(&CheckpointRef::parse(&recorded))
        .await
        .unwrap();
    assert_eq!(fs::read(&restored).await.unwrap(), capsule);
}

#[tokio::test]
async fn an_md5_handle_without_a_durable_blake3_is_refused() {
    let fixture = fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let (_, length, _, checksum) =
        recorded_checkpoint(&fixture, directory.path(), 0x67, b"missing-blake3").await;
    let (reopened, worker, key, offer) = cold_offer(&fixture).await;
    let download = worker_turn::transfer(
        &fixture.settings,
        &reopened,
        &worker,
        &fixture.audience,
        &key.public().to_string(),
        &download_claim(&fixture, &offer.turn, length, checksum),
        &fixture.checkpoints,
    )
    .await
    .unwrap()
    .expect("a download capability");
    // A GCS (MD5) handle must carry the durable BLAKE3 identity. A missing or
    // malformed one is refused before anything is written, so a restore can
    // never be trusted on the provider checksum alone.
    let cases = [
        String::new(),
        "not-a-blake3-hash".to_owned(),
        "a".repeat(63),
        "g".repeat(64),
    ];
    let client = reqwest::Client::builder().build().unwrap();
    for (index, digest) in cases.into_iter().enumerate() {
        let mut handle = offer.checkpoint.clone().expect("a checkpoint handle");
        handle.digest = digest.clone();
        let destination = directory.path().join(format!("missing-{index}.capsule"));
        assert!(
            super::https::restore_out_of_band(&client, &download, &handle, &destination, None)
                .await
                .is_err(),
            "a durable BLAKE3 of {digest:?} must be refused"
        );
        assert!(!destination.exists(), "no partial is left behind");
    }
}

/// A server that sends one chunk and then fails the body stream, so the download
/// stops with an IO error rather than an integrity mismatch.
async fn start_aborting_server() -> (String, JoinHandle<()>) {
    let router = Router::new().route(
        "/abort",
        get(|| async {
            let chunks = stream::iter(vec![
                Ok::<_, io::Error>(Bytes::from_static(b"partial-bytes")),
                Err(io::Error::other("the stream failed")),
            ]);
            Response::new(Body::from_stream(chunks))
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address: SocketAddr = listener.local_addr().unwrap();
    let server = spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (format!("http://{address}/abort"), server)
}

#[tokio::test]
async fn a_stream_failure_removes_a_partial_download() {
    let (url, server) = start_aborting_server().await;
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("partial.capsule");
    let transfer = CheckpointTransfer {
        method: TransferMethod::Get,
        url,
        headers: Vec::new(),
        length: 1 << 30,
        checksum: STANDARD.encode([0x11; 16]),
        algorithm: ChecksumAlgorithm::Md5,
        expires_at_ms: 0,
    };
    let client = reqwest::Client::builder().build().unwrap();
    assert!(
        super::https::download_transfer(&client, &transfer, &destination, None)
            .await
            .is_err()
    );
    assert!(!destination.exists(), "an IO failure leaves no partial");
    server.abort();
}

/// The multi-gigabyte proof is opt-in and never runs in default CI. It asks for
/// the archive size in the environment, builds a real native capsule archive
/// (the uncompressed tar the testbed writes and restores), preflights every disk
/// it will write to and fails closed if it cannot, then moves the archive
/// through the native turn protocol and a streaming, disk-backed store.
const MIN_STRESS_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const STRESS_HEADROOM_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const STRESS_FIXTURE_BYTES: u64 = 256 * 1024 * 1024;
const STRESS_SMALL_BYTES: u64 = 64 * 1024 * 1024;

/// The representative files the archive carries beside the large inert payload.
const TRACKED_FILE: &[u8] = b"tracked file content\n";
const UNTRACKED_FILE: &[u8] = b"untracked file content\n";
const ROOT_STATE: &[u8] = b"{\"paused\":true,\"turn\":1}\n";

/// Write `size` deterministic inert bytes in fixed buffers, so generating the
/// payload costs no more than one buffer of memory. The native capsule is an
/// uncompressed tar, so these are archive bytes, not compressible filler.
async fn write_inert(path: &Path, size: u64) -> io::Result<()> {
    let mut file = File::create(path).await?;
    let mut buffer = vec![0u8; 1 << 20];
    for (index, byte) in buffer.iter_mut().enumerate() {
        *byte = (index.wrapping_mul(2_654_435_761) >> 13) as u8;
    }
    let mut remaining = size;
    let mut counter = 0u64;
    while remaining > 0 {
        let take = remaining.min(buffer.len() as u64) as usize;
        buffer[..8].copy_from_slice(&counter.to_le_bytes());
        file.write_all(&buffer[..take]).await?;
        counter += 1;
        remaining -= take as u64;
    }
    file.flush().await
}

/// Build a source tree in the native capsule's own sections: `root` for
/// altitude's workspace state, `checkout` for the project tree with tracked and
/// untracked files beside the large inert payload.
async fn build_source_tree(tree: &Path, large: u64) -> io::Result<()> {
    let root = tree.join("root");
    let checkout = tree.join("checkout");
    fs::create_dir_all(&root).await?;
    fs::create_dir_all(&checkout).await?;
    fs::write(root.join("state.json"), ROOT_STATE).await?;
    fs::write(checkout.join("tracked.txt"), TRACKED_FILE).await?;
    fs::write(checkout.join("untracked.txt"), UNTRACKED_FILE).await?;
    write_inert(&checkout.join("large.bin"), large).await
}

/// Create the native archive with the same uncompressed tar layout the testbed
/// archives and restores: a `root` section and a `checkout` section.
fn build_archive(tree: &Path, archive: &Path) -> io::Result<()> {
    let file = std_fs::File::create(archive)?;
    let mut builder = Builder::new(file);
    builder.follow_symlinks(false);
    builder.append_dir_all("root", tree.join("root"))?;
    builder.append_dir_all("checkout", tree.join("checkout"))?;
    let file = builder.into_inner()?;
    file.sync_all()
}

/// Unpack a native archive with the same tar primitive the testbed restores it.
fn unpack_archive(archive: &Path, destination: &Path) -> io::Result<()> {
    let file = std_fs::File::open(archive)?;
    let mut archive = Archive::new(file);
    archive.unpack(destination)
}

/// The BLAKE3 identity of a file, which is what the durable manifest records.
async fn file_blake3(path: &Path) -> String {
    super::https::capsule_digest(path, ChecksumAlgorithm::Md5)
        .await
        .unwrap()
        .1
}

/// Peak resident set size of this process, when the platform exposes it. The
/// streaming path must keep this far below the checkpoint's own size.
fn peak_rss_mib() -> Option<u64> {
    let status = std_fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            return rest
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
                .map(|kib| kib / 1024);
        }
    }
    None
}

/// The filesystem and free bytes that hold `path`. Panics when it cannot be
/// read, so a preflight that cannot account for a disk stops the proof instead
/// of running it into exhaustion.
fn filesystem_of(path: &Path) -> (PathBuf, u64) {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_owned());
    let disks = sysinfo::Disks::new_with_refreshed_list()
        .expect("the multi-gigabyte proof must read the disk list to fail closed");
    let disk = disks
        .iter()
        .filter(|disk| canonical.starts_with(disk.mount_point()))
        .max_by_key(|disk| disk.mount_point().as_os_str().len())
        .unwrap_or_else(|| panic!("no filesystem holds {}", path.display()));
    (disk.mount_point().to_owned(), disk.available_space())
}

/// Fail-closed preflight: each disk a copy will land on must hold every copy
/// that lands on it plus a fixed headroom. It never proceeds when a disk cannot
/// be read, so an exhausted machine stops the proof rather than filling up.
fn preflight(entries: &[(PathBuf, u64)]) {
    let mut disks: HashMap<PathBuf, (u64, u64)> = HashMap::new();
    for (path, need) in entries {
        let (mount, available) = filesystem_of(path);
        let entry = disks.entry(mount).or_insert((available, 0));
        entry.0 = entry.0.min(available);
        entry.1 = entry.1.saturating_add(*need);
    }
    for (mount, (available, need)) in disks {
        let required = need.saturating_add(STRESS_HEADROOM_BYTES);
        assert!(
            available >= required,
            "the proof must place {need} bytes on {} and keep {STRESS_HEADROOM_BYTES} bytes of headroom, but only {available} are free",
            mount.display()
        );
    }
}

/// How many checkpoints this task's journal has settled. The proof must settle
/// exactly once, even when the finish is replayed.
async fn settlements(fixture: &Fixture) -> usize {
    fixture
        .state
        .events(&fixture.task)
        .await
        .unwrap()
        .iter()
        .filter(|(_, event)| matches!(event, TaskHistoryEvent::CapsuleSaved { .. }))
        .count()
}

#[tokio::test]
#[ignore = "opt-in multi-gigabyte proof: set ALTITUDE_STRESS_CHECKPOINT_BYTES and run with --ignored"]
async fn a_multi_gigabyte_checkpoint_transfers_and_restores() {
    let Ok(requested) = env::var("ALTITUDE_STRESS_CHECKPOINT_BYTES") else {
        eprintln!(
            "skipping the multi-gigabyte proof; set ALTITUDE_STRESS_CHECKPOINT_BYTES to at least {MIN_STRESS_BYTES}"
        );
        return;
    };
    let target: u64 = requested.parse().unwrap_or_else(|_| {
        panic!("ALTITUDE_STRESS_CHECKPOINT_BYTES is not a byte count: {requested}")
    });
    assert!(
        target >= MIN_STRESS_BYTES,
        "a multi-gigabyte proof needs at least {MIN_STRESS_BYTES} archive bytes, not {target}"
    );

    let directory = tempfile::Builder::new()
        .prefix("altitude-stress-")
        .tempdir()
        .unwrap();
    // The fixture is cheap; its temporary directories are the store and the
    // journal the preflight must account for.
    let fixture = fixture_with_max(true, target.saturating_mul(2)).await;
    // Every live copy: the source tree, its archive, the store's object, the
    // restored archive and the tree unpacked from it. Nothing is written before
    // this proves the room exists, and a disk it cannot read stops the proof.
    preflight(&[
        (
            directory.path().to_owned(),
            target.saturating_mul(4).saturating_add(STRESS_SMALL_BYTES),
        ),
        (
            fixture.gcs.objects_dir.path().to_owned(),
            target.saturating_add(STRESS_SMALL_BYTES),
        ),
        (fixture.config.data_dir().to_owned(), STRESS_FIXTURE_BYTES),
    ]);

    let started = Instant::now();
    let peak_before = peak_rss_mib();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60 * 60))
        .build()
        .unwrap();

    // The artifact is a real native capsule: the uncompressed tar the testbed
    // writes, carrying altitude's `root` and the project's `checkout`.
    let tree = directory.path().join("tree");
    let pack_started = Instant::now();
    build_source_tree(&tree, target).await.unwrap();
    let archive = directory.path().join("checkpoint.capsule");
    let tree_for_archive = tree.clone();
    let archive_for_build = archive.clone();
    spawn_blocking(move || build_archive(&tree_for_archive, &archive_for_build))
        .await
        .unwrap()
        .unwrap();
    let pack_secs = pack_started.elapsed().as_secs_f64();
    let tree_bytes =
        target + TRACKED_FILE.len() as u64 + UNTRACKED_FILE.len() as u64 + ROOT_STATE.len() as u64;
    let archive_len = std_fs::metadata(&archive).unwrap().len();
    assert!(
        archive_len >= MIN_STRESS_BYTES,
        "the native archive is {archive_len} bytes"
    );

    let digest_started = Instant::now();
    let (length, blake3, checksum) = super::https::capsule_digest(&archive, ChecksumAlgorithm::Md5)
        .await
        .unwrap();
    let digest_secs = digest_started.elapsed().as_secs_f64();
    assert_eq!(length, archive_len);

    let output = resumable_output();
    let output_digest = output_digest(&output);
    let upload = grant(
        &fixture,
        upload_claim(
            &fixture,
            length,
            blake3.clone(),
            checksum.clone(),
            output_digest.clone(),
        ),
    )
    .await
    .expect("the coordinator grants an upload capability");
    assert_eq!(upload.length, archive_len);
    assert_eq!(upload.checksum, checksum);
    assert_eq!(upload.algorithm, ChecksumAlgorithm::Md5);

    let upload_started = Instant::now();
    super::https::upload_transfer(&client, &upload, &archive)
        .await
        .unwrap();
    let upload_secs = upload_started.elapsed().as_secs_f64();
    assert_eq!(fixture.gcs.object_keys().len(), 1);

    // The coordinator carries only the bounded completion: the archive never
    // passes through it.
    let completion = Completion {
        task: fixture.task.clone(),
        output,
        capsule_base64: String::new(),
        capsule_zstd: false,
        capsule_out_of_band: Some(OutOfBandCapsule {
            length,
            blake3: blake3.clone(),
            sha256: None,
            md5: Some(checksum.clone()),
            codec: CapsuleCodec::Raw,
            expanded_length: None,
            output_digest,
        }),
    };
    let envelope = serde_json::to_vec(&completion).unwrap().len();
    assert!(envelope < 4096, "the finish envelope was {envelope} bytes");
    assert_eq!(
        finish(&fixture, &completion).await.as_deref(),
        Some(fixture.turn.as_str())
    );
    let recorded = fixture
        .state
        .get(&fixture.task)
        .await
        .unwrap()
        .unwrap()
        .facts
        .capsule_path
        .expect("a durable reference");
    assert!(recorded.starts_with("gcs:"), "{recorded}");
    assert!(recorded.contains("md5="), "{recorded}");
    assert!(recorded.contains("version="), "{recorded}");
    assert_eq!(settlements(&fixture).await, 1, "one journal settlement");

    // Cold restart: a fresh state and claim are offered only the bounded handle.
    let (reopened, worker, key, offer) = cold_offer(&fixture).await;
    let handle = offer.checkpoint.clone().expect("a checkpoint handle");
    assert!(handle.out_of_band);
    assert_eq!(handle.length, archive_len);
    assert_eq!(handle.digest, blake3);
    assert_eq!(handle.md5.as_deref(), Some(checksum.as_str()));
    let offer_bytes = serde_json::to_vec(&offer).unwrap().len();
    assert!(offer_bytes < 4096, "the offer was {offer_bytes} bytes");

    let download = worker_turn::transfer(
        &fixture.settings,
        &reopened,
        &worker,
        &fixture.audience,
        &key.public().to_string(),
        &download_claim(&fixture, &offer.turn, length, checksum.clone()),
        &fixture.checkpoints,
    )
    .await
    .unwrap()
    .expect("the coordinator grants a download capability");
    let restored = directory.path().join("restored.capsule");
    let restore_started = Instant::now();
    super::https::restore_out_of_band(&client, &download, &handle, &restored, None)
        .await
        .unwrap();
    let restore_secs = restore_started.elapsed().as_secs_f64();

    // The restored archive hashes to the same identity, a fresh read of every
    // byte the restore already streamed past.
    let archive_verify_started = Instant::now();
    assert_eq!(std_fs::metadata(&restored).unwrap().len(), archive_len);
    assert_eq!(
        file_blake3(&restored).await,
        blake3,
        "the restored archive is byte-identical"
    );
    let archive_verify_secs = archive_verify_started.elapsed().as_secs_f64();

    // Restore it with the native tar primitive and check the representative files
    // themselves, not only the archive's hash.
    let restored_tree = directory.path().join("restored-tree");
    std_fs::create_dir_all(&restored_tree).unwrap();
    let restored_for_unpack = restored.clone();
    let restored_tree_for_unpack = restored_tree.clone();
    let extract_started = Instant::now();
    spawn_blocking(move || unpack_archive(&restored_for_unpack, &restored_tree_for_unpack))
        .await
        .unwrap()
        .unwrap();
    let extract_secs = extract_started.elapsed().as_secs_f64();

    let verify_started = Instant::now();
    assert_eq!(
        fs::read(restored_tree.join("root/state.json"))
            .await
            .unwrap(),
        ROOT_STATE
    );
    assert_eq!(
        fs::read(restored_tree.join("checkout/tracked.txt"))
            .await
            .unwrap(),
        TRACKED_FILE
    );
    assert_eq!(
        fs::read(restored_tree.join("checkout/untracked.txt"))
            .await
            .unwrap(),
        UNTRACKED_FILE
    );
    let source_large = file_blake3(&tree.join("checkout/large.bin")).await;
    let restored_large = file_blake3(&restored_tree.join("checkout/large.bin")).await;
    assert_eq!(
        restored_large, source_large,
        "the restored large file is byte-identical"
    );
    assert_eq!(
        std_fs::metadata(restored_tree.join("checkout/large.bin"))
            .unwrap()
            .len(),
        target
    );
    let verify_secs = verify_started.elapsed().as_secs_f64();

    // An exact replay is acknowledged and records no second settlement.
    assert_eq!(
        finish(&fixture, &completion).await.as_deref(),
        Some(fixture.turn.as_str())
    );
    assert_eq!(settlements(&fixture).await, 1, "still one settlement");

    let archived_overhead = archive_len.saturating_sub(tree_bytes);
    // Every copy alive at the peak: the source tree, the archive, the store's
    // object, the restored archive and the tree unpacked from it.
    let disk_peak_bytes = tree_bytes
        .saturating_mul(2)
        .saturating_add(archive_len.saturating_mul(3));
    println!(
        "ALTITUDE_STRESS archive_bytes={archive_len} tree_bytes={tree_bytes} overhead_bytes={archived_overhead} disk_peak_bytes={disk_peak_bytes} pack_secs={pack_secs:.1} digest_secs={digest_secs:.1} upload_secs={upload_secs:.1} restore_secs={restore_secs:.1} archive_verify_secs={archive_verify_secs:.1} extract_secs={extract_secs:.1} verify_secs={verify_secs:.1} elapsed_secs={elapsed:.1} finish_envelope_bytes={envelope} offer_bytes={offer_bytes} peak_rss_mib={peak:?} peak_rss_before_mib={peak_before:?}",
        elapsed = started.elapsed().as_secs_f64(),
        peak = peak_rss_mib(),
    );
}

fn leftover_temps(directory: &Path, prefix: &str) -> Vec<PathBuf> {
    std_fs::read_dir(directory)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(prefix))
        })
        .collect()
}

async fn write_native_archive(directory: &Path, large: u64) -> PathBuf {
    let tree = directory.join("tree");
    build_source_tree(&tree, large).await.unwrap();
    let archive = directory.join("checkpoint.capsule");
    let archive_for_build = archive.clone();
    spawn_blocking(move || build_archive(&tree, &archive_for_build))
        .await
        .unwrap()
        .unwrap();
    archive
}

fn compression(max_bytes: u64) -> Option<worker_turn::CheckpointCompression> {
    Some(worker_turn::CheckpointCompression {
        encode: true,
        max_bytes,
    })
}

async fn upload_prepared(
    fixture: &Fixture,
    prepared: &super::https::PreparedUpload,
) -> CheckpointTransfer {
    let output = resumable_output();
    let output_digest = output_digest(&output);
    let upload = grant(
        fixture,
        upload_claim(
            fixture,
            prepared.length,
            prepared.blake3.clone(),
            prepared.checksum.clone(),
            output_digest,
        ),
    )
    .await
    .expect("an upload capability");
    let client = reqwest::Client::builder().build().unwrap();
    super::https::upload_transfer(&client, &upload, &prepared.path)
        .await
        .unwrap();
    upload
}

fn out_of_band_completion(
    task: &str,
    output_digest: String,
    length: u64,
    blake3: String,
    checksum: String,
    codec: CapsuleCodec,
    expanded_length: Option<u64>,
) -> Completion {
    Completion {
        task: task.to_owned(),
        output: resumable_output(),
        capsule_base64: String::new(),
        capsule_zstd: false,
        capsule_out_of_band: Some(OutOfBandCapsule {
            length,
            blake3,
            sha256: None,
            md5: Some(checksum),
            codec,
            expanded_length,
            output_digest,
        }),
    }
}

#[tokio::test]
async fn a_compressed_checkpoint_round_trips_and_replays() {
    let max = 16 * 1024 * 1024;
    let fixture = fixture_with_options(true, max, true).await;
    let workdir = tempfile::tempdir().unwrap();
    let source = write_native_archive(workdir.path(), 4 * 1024 * 1024).await;
    let raw_len = std_fs::metadata(&source).unwrap().len();
    let prepared =
        super::https::prepare_out_of_band_upload(&source, ChecksumAlgorithm::Md5, compression(max))
            .await
            .unwrap();
    assert_eq!(prepared.codec, CapsuleCodec::Zstd);
    assert_eq!(prepared.expanded_length, Some(raw_len));
    assert!(prepared.length < raw_len);
    let length = prepared.length;
    let blake3 = prepared.blake3.clone();
    let checksum = prepared.checksum.clone();
    let output_digest = output_digest(&resumable_output());
    upload_prepared(&fixture, &prepared).await;
    drop(prepared);
    assert!(
        leftover_temps(workdir.path(), "checkpoint-zstd-").is_empty(),
        "compression temp is cleaned after upload"
    );
    let completion = out_of_band_completion(
        &fixture.task,
        output_digest,
        length,
        blake3,
        checksum.clone(),
        CapsuleCodec::Zstd,
        Some(raw_len),
    );
    assert_eq!(
        finish(&fixture, &completion).await.as_deref(),
        Some(fixture.turn.as_str())
    );
    let recorded = fixture
        .state
        .get(&fixture.task)
        .await
        .unwrap()
        .unwrap()
        .facts
        .capsule_path
        .expect("a durable reference");
    assert!(recorded.contains("codec=zstd&expanded="), "{recorded}");
    assert!(
        recorded.contains(&format!("expanded={raw_len}")),
        "{recorded}"
    );

    let (reopened, worker, key, offer) = cold_offer(&fixture).await;
    let handle = offer.checkpoint.clone().expect("a checkpoint handle");
    assert_eq!(handle.codec, CapsuleCodec::Zstd);
    assert_eq!(handle.expanded_length, Some(raw_len));
    assert!(offer.compression.is_some());
    let download = worker_turn::transfer(
        &fixture.settings,
        &reopened,
        &worker,
        &fixture.audience,
        &key.public().to_string(),
        &download_claim(&fixture, &offer.turn, length, checksum),
        &fixture.checkpoints,
    )
    .await
    .unwrap()
    .expect("a download capability");
    let restored_dir = tempfile::tempdir().unwrap();
    let restored = restored_dir.path().join("restored.capsule");
    let client = reqwest::Client::builder().build().unwrap();
    super::https::restore_out_of_band(
        &client,
        &download,
        &handle,
        &restored,
        offer.compression.map(|compression| compression.max_bytes),
    )
    .await
    .unwrap();
    assert_eq!(
        std_fs::read(&restored).unwrap(),
        std_fs::read(&source).unwrap()
    );
    assert!(
        leftover_temps(restored_dir.path(), "checkpoint-download-").is_empty(),
        "restore staged temp is cleaned"
    );
    let restored_tree = tempfile::tempdir().unwrap();
    unpack_archive(&restored, restored_tree.path()).unwrap();
    assert_eq!(
        std_fs::read(restored_tree.path().join("root/state.json")).unwrap(),
        ROOT_STATE
    );
    assert_eq!(
        std_fs::read(restored_tree.path().join("checkout/tracked.txt")).unwrap(),
        TRACKED_FILE
    );
    assert_eq!(
        std_fs::read(restored_tree.path().join("checkout/untracked.txt")).unwrap(),
        UNTRACKED_FILE
    );
    assert_eq!(
        file_blake3(&restored_tree.path().join("checkout/large.bin")).await,
        file_blake3(&workdir.path().join("tree/checkout/large.bin")).await
    );

    assert_eq!(
        finish(&fixture, &completion).await.as_deref(),
        Some(fixture.turn.as_str())
    );
    assert_eq!(settlements(&fixture).await, 1, "one settlement");
    let mut conflicting = completion.clone();
    conflicting
        .capsule_out_of_band
        .as_mut()
        .unwrap()
        .expanded_length = Some(raw_len + 1);
    assert!(finish(&fixture, &conflicting).await.is_none());
    assert_eq!(settlements(&fixture).await, 1, "still one settlement");
}

#[tokio::test]
async fn an_incompressible_checkpoint_stays_raw_and_restores_with_compression_on() {
    let max = 16 * 1024 * 1024;
    let fixture = fixture_with_options(true, max, true).await;
    let workdir = tempfile::tempdir().unwrap();
    let source = workdir.path().join("entropy.capsule");
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut body = vec![0u8; 2 * 1024 * 1024];
    for chunk in body.chunks_mut(8) {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        chunk.copy_from_slice(&z.to_le_bytes()[..chunk.len()]);
    }
    fs::write(&source, &body).await.unwrap();
    let prepared =
        super::https::prepare_out_of_band_upload(&source, ChecksumAlgorithm::Md5, compression(max))
            .await
            .unwrap();
    assert_eq!(prepared.codec, CapsuleCodec::Raw);
    assert_eq!(prepared.expanded_length, None);
    assert_eq!(prepared.length, body.len() as u64);
    let output_digest = output_digest(&resumable_output());
    let length = prepared.length;
    let blake3 = prepared.blake3.clone();
    let checksum = prepared.checksum.clone();
    upload_prepared(&fixture, &prepared).await;
    drop(prepared);
    let completion = out_of_band_completion(
        &fixture.task,
        output_digest,
        length,
        blake3,
        checksum.clone(),
        CapsuleCodec::Raw,
        None,
    );
    assert_eq!(
        finish(&fixture, &completion).await.as_deref(),
        Some(fixture.turn.as_str())
    );
    let recorded = fixture
        .state
        .get(&fixture.task)
        .await
        .unwrap()
        .unwrap()
        .facts
        .capsule_path
        .expect("a durable reference");
    assert!(!recorded.contains("codec="), "{recorded}");
    assert!(!recorded.contains("expanded="), "{recorded}");

    let (reopened, worker, key, offer) = cold_offer(&fixture).await;
    let handle = offer.checkpoint.clone().expect("a checkpoint handle");
    assert_eq!(handle.codec, CapsuleCodec::Raw);
    assert_eq!(handle.expanded_length, None);
    let download = worker_turn::transfer(
        &fixture.settings,
        &reopened,
        &worker,
        &fixture.audience,
        &key.public().to_string(),
        &download_claim(&fixture, &offer.turn, length, checksum),
        &fixture.checkpoints,
    )
    .await
    .unwrap()
    .expect("a download capability");
    let restored_dir = tempfile::tempdir().unwrap();
    let restored = restored_dir.path().join("restored.capsule");
    let client = reqwest::Client::builder().build().unwrap();
    super::https::restore_out_of_band(
        &client,
        &download,
        &handle,
        &restored,
        offer.compression.map(|compression| compression.max_bytes),
    )
    .await
    .unwrap();
    assert_eq!(std_fs::read(&restored).unwrap(), body);
}

#[tokio::test]
async fn finish_refuses_inconsistent_compression_metadata() {
    let max = 16 * 1024 * 1024;
    let mut fixture = fixture_with_options(true, max, true).await;
    let workdir = tempfile::tempdir().unwrap();
    let source = write_native_archive(workdir.path(), 4 * 1024 * 1024).await;
    let raw_len = std_fs::metadata(&source).unwrap().len();
    let prepared =
        super::https::prepare_out_of_band_upload(&source, ChecksumAlgorithm::Md5, compression(max))
            .await
            .unwrap();
    assert_eq!(prepared.codec, CapsuleCodec::Zstd);
    let length = prepared.length;
    let blake3 = prepared.blake3.clone();
    let checksum = prepared.checksum.clone();
    upload_prepared(&fixture, &prepared).await;
    drop(prepared);
    let make = |codec, expanded_length| {
        out_of_band_completion(
            &fixture.task,
            output_digest(&resumable_output()),
            length,
            blake3.clone(),
            checksum.clone(),
            codec,
            expanded_length,
        )
    };
    for (codec, expanded_length) in [
        (CapsuleCodec::Raw, Some(raw_len)),
        (CapsuleCodec::Zstd, None),
        (CapsuleCodec::Zstd, Some(length)),
        (CapsuleCodec::Zstd, Some(max + 1)),
    ] {
        assert!(
            finish(&fixture, &make(codec, expanded_length))
                .await
                .is_none(),
            "{codec:?} {expanded_length:?} must be refused"
        );
        assert_eq!(settlements(&fixture).await, 0);
    }
    let mut unknown = serde_json::to_value(make(CapsuleCodec::Zstd, Some(raw_len))).unwrap();
    unknown["capsule_out_of_band"]["codec"] = serde_json::json!("lz4");
    assert!(serde_json::from_value::<Completion>(unknown).is_err());
    fixture.settings.checkpoints.as_mut().unwrap().compression = false;
    assert!(
        finish(&fixture, &make(CapsuleCodec::Zstd, Some(raw_len)))
            .await
            .is_none(),
        "a zstd completion is refused unless compression is enabled"
    );
    assert_eq!(settlements(&fixture).await, 0);
    fixture.settings.checkpoints.as_mut().unwrap().compression = true;
    assert_eq!(
        finish(&fixture, &make(CapsuleCodec::Zstd, Some(raw_len)))
            .await
            .as_deref(),
        Some(fixture.turn.as_str())
    );
    assert_eq!(settlements(&fixture).await, 1);
}

async fn compressed_checkpoint_for(
    fixture: &Fixture,
    workdir: &Path,
) -> (Completion, u64, String, PathBuf) {
    let source = write_native_archive(workdir, 4 * 1024 * 1024).await;
    let raw_len = std_fs::metadata(&source).unwrap().len();
    let prepared = super::https::prepare_out_of_band_upload(
        &source,
        ChecksumAlgorithm::Md5,
        compression(16 * 1024 * 1024),
    )
    .await
    .unwrap();
    assert_eq!(prepared.codec, CapsuleCodec::Zstd);
    let length = prepared.length;
    let blake3 = prepared.blake3.clone();
    let checksum = prepared.checksum.clone();
    upload_prepared(fixture, &prepared).await;
    drop(prepared);
    let completion = out_of_band_completion(
        &fixture.task,
        output_digest(&resumable_output()),
        length,
        blake3,
        checksum.clone(),
        CapsuleCodec::Zstd,
        Some(raw_len),
    );
    assert_eq!(
        finish(fixture, &completion).await.as_deref(),
        Some(fixture.turn.as_str())
    );
    (completion, length, checksum, source)
}

#[tokio::test]
async fn compressed_restore_refuses_oversized_or_inconsistent_handles() {
    let fixture = fixture_with_options(true, 16 * 1024 * 1024, true).await;
    let workdir = tempfile::tempdir().unwrap();
    let (_, length, checksum, _) = compressed_checkpoint_for(&fixture, workdir.path()).await;
    let (reopened, worker, key, offer) = cold_offer(&fixture).await;
    let handle = offer.checkpoint.clone().expect("a checkpoint handle");
    let download = worker_turn::transfer(
        &fixture.settings,
        &reopened,
        &worker,
        &fixture.audience,
        &key.public().to_string(),
        &download_claim(&fixture, &offer.turn, length, checksum),
        &fixture.checkpoints,
    )
    .await
    .unwrap()
    .expect("a download capability");
    let client = reqwest::Client::builder().build().unwrap();
    for (label, bad_handle, max_expanded) in [
        (
            "oversized",
            {
                let mut bad = handle.clone();
                bad.expanded_length = Some(16 * 1024 * 1024 + 1);
                bad
            },
            Some(16 * 1024 * 1024),
        ),
        ("not offered", handle.clone(), None),
        (
            "raw with expanded length",
            {
                let mut bad = handle.clone();
                bad.codec = CapsuleCodec::Raw;
                bad
            },
            Some(16 * 1024 * 1024),
        ),
    ] {
        let restored_dir = tempfile::tempdir().unwrap();
        let restored = restored_dir.path().join("restored.capsule");
        assert!(
            super::https::restore_out_of_band(
                &client,
                &download,
                &bad_handle,
                &restored,
                max_expanded,
            )
            .await
            .is_err(),
            "{label} must be refused"
        );
        assert!(!restored.exists(), "{label} wrote a destination");
        assert!(leftover_temps(restored_dir.path(), "checkpoint-download-").is_empty());
    }
}

#[tokio::test]
async fn compressed_restore_enforces_the_declared_expanded_length() {
    let max = 16 * 1024 * 1024;
    let fixture = fixture_with_options(true, max, true).await;
    let workdir = tempfile::tempdir().unwrap();
    let source = write_native_archive(workdir.path(), 4 * 1024 * 1024).await;
    let raw_len = std_fs::metadata(&source).unwrap().len();
    let prepared =
        super::https::prepare_out_of_band_upload(&source, ChecksumAlgorithm::Md5, compression(max))
            .await
            .unwrap();
    assert_eq!(prepared.codec, CapsuleCodec::Zstd);
    let length = prepared.length;
    let claimed = length + 1;
    assert!(claimed < raw_len);
    let blake3 = prepared.blake3.clone();
    let checksum = prepared.checksum.clone();
    upload_prepared(&fixture, &prepared).await;
    drop(prepared);
    let completion = out_of_band_completion(
        &fixture.task,
        output_digest(&resumable_output()),
        length,
        blake3,
        checksum.clone(),
        CapsuleCodec::Zstd,
        Some(claimed),
    );
    assert_eq!(
        finish(&fixture, &completion).await.as_deref(),
        Some(fixture.turn.as_str())
    );
    let (reopened, worker, key, offer) = cold_offer(&fixture).await;
    let handle = offer.checkpoint.clone().expect("a checkpoint handle");
    assert_eq!(handle.expanded_length, Some(claimed));
    let download = worker_turn::transfer(
        &fixture.settings,
        &reopened,
        &worker,
        &fixture.audience,
        &key.public().to_string(),
        &download_claim(&fixture, &offer.turn, length, checksum),
        &fixture.checkpoints,
    )
    .await
    .unwrap()
    .expect("a download capability");
    let restored_dir = tempfile::tempdir().unwrap();
    let restored = restored_dir.path().join("restored.capsule");
    let client = reqwest::Client::builder().build().unwrap();
    assert!(
        super::https::restore_out_of_band(&client, &download, &handle, &restored, Some(max),)
            .await
            .is_err()
    );
    assert!(!restored.exists(), "no partial destination is left");
    assert!(leftover_temps(restored_dir.path(), "checkpoint-download-").is_empty());
}

#[tokio::test]
async fn a_truncated_or_corrupt_compressed_object_fails_closed_and_cleans_up() {
    let max = 16 * 1024 * 1024;
    for corrupt in [false, true] {
        let fixture = fixture_with_options(true, max, true).await;
        let workdir = tempfile::tempdir().unwrap();
        let source = write_native_archive(workdir.path(), 4 * 1024 * 1024).await;
        let raw_len = std_fs::metadata(&source).unwrap().len();
        let prepared = super::https::prepare_out_of_band_upload(
            &source,
            ChecksumAlgorithm::Md5,
            compression(max),
        )
        .await
        .unwrap();
        assert_eq!(prepared.codec, CapsuleCodec::Zstd);
        let mut bytes = std_fs::read(&prepared.path).unwrap();
        drop(prepared);
        if corrupt {
            let middle = bytes.len() / 2;
            bytes[middle] ^= 0xff;
        } else {
            bytes.truncate(bytes.len() / 2);
        }
        let stored = workdir.path().join("stored.bin");
        std_fs::write(&stored, &bytes).unwrap();
        let (length, blake3, checksum) =
            super::https::capsule_digest(&stored, ChecksumAlgorithm::Md5)
                .await
                .unwrap();
        let output_digest = output_digest(&resumable_output());
        let upload = grant(
            &fixture,
            upload_claim(
                &fixture,
                length,
                blake3.clone(),
                checksum.clone(),
                output_digest.clone(),
            ),
        )
        .await
        .expect("an upload capability");
        let client = reqwest::Client::builder().build().unwrap();
        super::https::upload_transfer(&client, &upload, &stored)
            .await
            .unwrap();
        let completion = out_of_band_completion(
            &fixture.task,
            output_digest,
            length,
            blake3,
            checksum.clone(),
            CapsuleCodec::Zstd,
            Some(raw_len),
        );
        assert_eq!(
            finish(&fixture, &completion).await.as_deref(),
            Some(fixture.turn.as_str())
        );
        let (reopened, worker, key, offer) = cold_offer(&fixture).await;
        let handle = offer.checkpoint.clone().expect("a checkpoint handle");
        let download = worker_turn::transfer(
            &fixture.settings,
            &reopened,
            &worker,
            &fixture.audience,
            &key.public().to_string(),
            &download_claim(&fixture, &offer.turn, length, checksum),
            &fixture.checkpoints,
        )
        .await
        .unwrap()
        .expect("a download capability");
        let restored_dir = tempfile::tempdir().unwrap();
        let restored = restored_dir.path().join("restored.capsule");
        assert!(
            super::https::restore_out_of_band(&client, &download, &handle, &restored, Some(max),)
                .await
                .is_err(),
            "corrupt={corrupt} must be refused"
        );
        assert!(!restored.exists(), "no partial destination is left");
        assert!(leftover_temps(restored_dir.path(), "checkpoint-download-").is_empty());
    }
}

#[tokio::test]
async fn a_compressed_checkpoint_restores_and_saves_raw_with_compression_off() {
    let max = 16 * 1024 * 1024;
    let mut fixture = fixture_with_options(true, max, true).await;
    let workdir = tempfile::tempdir().unwrap();
    let (completion, length, checksum, source) =
        compressed_checkpoint_for(&fixture, workdir.path()).await;
    let source_bytes = std_fs::read(&source).unwrap();
    fixture.settings.checkpoints.as_mut().unwrap().compression = false;

    // An exact replay of a checkpoint committed while compression was on is
    // still acknowledged after the toggle is switched off.
    assert_eq!(
        finish(&fixture, &completion).await.as_deref(),
        Some(fixture.turn.as_str())
    );
    assert_eq!(
        settlements(&fixture).await,
        1,
        "the replay adds no settlement"
    );

    let (reopened, worker, key, offer) = cold_offer(&fixture).await;
    let permission = offer
        .compression
        .expect("the old compressed checkpoint still permits a bounded decode");
    assert!(!permission.encode);
    assert_eq!(permission.max_bytes, max);
    let handle = offer.checkpoint.clone().expect("a checkpoint handle");
    assert_eq!(handle.codec, CapsuleCodec::Zstd);
    let worker_key = key.public().to_string();
    let download = worker_turn::transfer(
        &fixture.settings,
        &reopened,
        &worker,
        &fixture.audience,
        &worker_key,
        &download_claim(&fixture, &offer.turn, length, checksum),
        &fixture.checkpoints,
    )
    .await
    .unwrap()
    .expect("a download capability");
    let restored_dir = tempfile::tempdir().unwrap();
    let restored = restored_dir.path().join("restored.capsule");
    let client = reqwest::Client::builder().build().unwrap();
    super::https::restore_out_of_band(
        &client,
        &download,
        &handle,
        &restored,
        offer.compression.map(|compression| compression.max_bytes),
    )
    .await
    .unwrap();
    assert_eq!(std_fs::read(&restored).unwrap(), source_bytes);

    // Saving the continuation turn with the same offer must stay raw even though
    // the offer carries a decode bound.
    let prepared = super::https::prepare_out_of_band_upload(
        &source,
        ChecksumAlgorithm::Md5,
        offer.compression,
    )
    .await
    .unwrap();
    assert_eq!(prepared.codec, CapsuleCodec::Raw);
    assert_eq!(prepared.expanded_length, None);
    let claim = worker.strip_prefix("https-").unwrap().to_owned();
    let binding = WorkerTurnBinding {
        task: &fixture.task,
        claim: &claim,
        claim_owner: &worker,
        coordinator: &fixture.audience,
        worker: &worker,
        worker_key: &worker_key,
        sandbox: &worker,
    };
    let revision = offer.revision.expect("a prelaunch revision");
    assert!(binding.accept(&reopened, Some(revision)).await.unwrap());
    let output = resumable_output();
    let output_digest = output_digest(&output);
    let upload_claim = TransferClaim {
        task: fixture.task.clone(),
        turn: offer.turn.clone(),
        direction: TransferDirection::Upload,
        length: prepared.length,
        checksum: prepared.checksum.clone(),
        algorithm: ChecksumAlgorithm::Md5,
        digest: Some(prepared.blake3.clone()),
        output_digest: Some(output_digest.clone()),
    };
    let upload = worker_turn::transfer(
        &fixture.settings,
        &reopened,
        &worker,
        &fixture.audience,
        &worker_key,
        &upload_claim,
        &fixture.checkpoints,
    )
    .await
    .unwrap()
    .expect("an upload capability on the continuation turn");
    super::https::upload_transfer(&client, &upload, &prepared.path)
        .await
        .unwrap();
    let length = prepared.length;
    let blake3 = prepared.blake3.clone();
    let checksum = prepared.checksum.clone();
    drop(prepared);
    let raw_completion = out_of_band_completion(
        &fixture.task,
        output_digest,
        length,
        blake3,
        checksum,
        CapsuleCodec::Raw,
        None,
    );
    assert_eq!(
        worker_turn::finish(
            &fixture.settings,
            &reopened,
            &worker,
            &fixture.audience,
            &worker_key,
            &raw_completion,
            &fixture.checkpoints,
        )
        .await
        .unwrap()
        .as_deref(),
        Some(offer.turn.as_str())
    );
    assert_eq!(
        settlements(&fixture).await,
        2,
        "the new raw checkpoint settled"
    );
}

#[tokio::test]
async fn a_store_get_restores_a_compressed_reference_and_remove_cleans_it() {
    let fixture = fixture_with_options(true, 16 * 1024 * 1024, true).await;
    let workdir = tempfile::tempdir().unwrap();
    let (_, _, _, source) = compressed_checkpoint_for(&fixture, workdir.path()).await;
    let recorded = fixture
        .state
        .get(&fixture.task)
        .await
        .unwrap()
        .unwrap()
        .facts
        .capsule_path
        .expect("a durable reference");
    assert!(recorded.contains("codec=zstd&expanded="), "{recorded}");
    let reference = CheckpointRef::parse(&recorded);
    let raw = fixture.checkpoints.get(&reference).await.unwrap();
    assert_eq!(
        raw.file_name().and_then(|name| name.to_str()),
        Some(
            reference
                .file_name()
                .map(|name| format!(".tmp-{name}.raw"))
                .unwrap()
                .as_str()
        )
    );
    assert_eq!(std_fs::read(&raw).unwrap(), std_fs::read(&source).unwrap());
    fixture.checkpoints.remove(&reference).await.unwrap();
    assert!(!raw.exists(), "removing the reference cleans the raw copy");
}

/// A reproducible latency benchmark for the native checkpoint pipeline, opt-in
/// and never run by default CI. It builds one of three workspace fixtures
/// (compressible source-like text, incompressible seeded entropy, or the
/// repeating payload the multi-gigabyte proof uses), moves a real native capsule
/// archive through the same authenticated turn protocol and a disk-backed
/// streaming store, and prints each phase so before/after runs can be compared
/// under identical conditions.
///
/// Run it in release mode. Debug-mode hashing is about an order of magnitude
/// slower and overstates the digest phase; the earlier 2 GiB debug proof's 32.6s
/// digest was mainly that.
/// `cargo test --release --locked --bin altitude checkpoint_latency_benchmark -- --ignored --nocapture --test-threads=1`
/// with `ALTITUDE_BENCH_BYTES`, `ALTITUDE_BENCH_FIXTURE` (`mixed`, `entropy`,
/// `repeating`) and optional `ALTITUDE_BENCH_FILES`, `ALTITUDE_BENCH_COMPRESSION`
/// (`1`/`true` opts into the zstd path), `ALTITUDE_BENCH_BANDWIDTH` (bytes per
/// second) / `ALTITUDE_BENCH_LATENCY_MS` (per-request delay) to throttle the
/// local store fixture, and `ALTITUDE_BENCH_LABEL`.
/// `fixture_secs` is only tree preparation and `pack_secs` is only the tar build.
///
/// Release 512 MiB, 1 vCPU, 2026-12-30 (fixture_secs excluded from production
/// phases; seeded content is deterministic, tar mtimes are not):
/// - local loopback: mixed raw save+restore 5.90s / 536,909,312 B / RSS 40 MiB;
///   mixed zstd save+restore 7.16s / 215,912,219 B stored / RSS 50 MiB; entropy
///   raw 6.05s / 536,909,312 B / RSS 40 MiB; entropy zstd falls back raw 5.90s /
///   536,909,312 B / RSS 40 MiB.
/// - throttled store fixture at 16 MiB/s (16,777,216 B/s): mixed raw save+restore
///   65.33s (upload 32.01s, restore 32.00s) / 536,909,312 B / RSS 39 MiB; mixed
///   zstd save+restore 31.20s (compress+digest 4.09s, upload 12.88s, restore
///   14.22s) / 215,980,984 B / RSS 55 MiB (34.13s less and 59.8% fewer bytes);
///   entropy raw 65.34s / 536,909,312 B / RSS 40 MiB; entropy zstd falls back
///   raw 65.34s / same / RSS 39 MiB.
mod benchmark {
    use async_compression::{Level, tokio::write::ZstdEncoder};
    use std::{env, io, iter::repeat_n, path::Path, time::Instant};

    use tokio::{
        fs::File,
        io::{AsyncReadExt, AsyncWriteExt, copy},
        task::spawn_blocking,
    };

    use super::{super::https, *};

    const WORDS: &[&str] = &[
        "fn",
        "let",
        "mut",
        "impl",
        "struct",
        "enum",
        "pub",
        "use",
        "crate",
        "self",
        "match",
        "return",
        "if",
        "else",
        "for",
        "while",
        "task",
        "state",
        "worker",
        "checkpoint",
        "store",
        "transfer",
        "upload",
        "restore",
        "capsule",
        "event",
        "turn",
        "claim",
        "digest",
        "provider",
        "bucket",
        "object",
        "stream",
        "buffer",
        "error",
        "result",
        "option",
        "vector",
        "slice",
        "iter",
        "async",
        "await",
        "tokio",
        "spawn",
        "channel",
        "thread",
        "process",
        "memory",
        "disk",
        "network",
        "latency",
        "compression",
        "level",
        "window",
        "frame",
        "checksum",
        "manifest",
        "session",
        "delivery",
        "report",
        "journal",
        "settlement",
        "sandbox",
        "profile",
    ];

    struct SplitMix64(u64);

    impl SplitMix64 {
        fn new(seed: u64) -> Self {
            Self(seed)
        }

        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn fill(&mut self, buffer: &mut [u8]) {
            for chunk in buffer.chunks_mut(8) {
                let value = self.next().to_le_bytes();
                chunk.copy_from_slice(&value[..chunk.len()]);
            }
        }
    }

    fn push_u64(out: &mut Vec<u8>, mut value: u64) {
        let mut digits = [0u8; 20];
        let mut at = digits.len();
        loop {
            at -= 1;
            digits[at] = b'0' + (value % 10) as u8;
            value /= 10;
            if value == 0 {
                break;
            }
        }
        out.extend_from_slice(&digits[at..]);
    }

    /// Source-like text that varies line by line, so it compresses about
    /// threefold like a checkout of source files rather than to nothing.
    fn fill_text(rng: &mut SplitMix64, out: &mut Vec<u8>, target: usize) {
        out.clear();
        while out.len() < target {
            out.extend(repeat_n(b' ', (rng.next() % 5) as usize * 2));
            out.extend_from_slice(WORDS[(rng.next() as usize) % WORDS.len()].as_bytes());
            out.extend_from_slice(match rng.next() % 4 {
                0 => b" = ".as_slice(),
                1 => b".await; // ".as_slice(),
                2 => b"(".as_slice(),
                _ => b" => ".as_slice(),
            });
            push_u64(out, rng.next() & 0xffff);
            out.push(b'\n');
        }
        out.truncate(target);
    }

    async fn write_fixture_file(path: &Path, size: u64, kind: &str, seed: u64) -> io::Result<()> {
        let mut file = File::create(path).await?;
        let mut rng = SplitMix64::new(seed);
        let mut buffer = vec![0u8; 1 << 20];
        let mut text = Vec::with_capacity(1 << 20);
        let mut remaining = size;
        let mut block = 0u64;
        while remaining > 0 {
            let take = remaining.min(buffer.len() as u64) as usize;
            if kind == "entropy" || (kind == "mixed" && block % 5 == 4) {
                rng.fill(&mut buffer[..take]);
            } else if kind == "repeating" {
                for (index, byte) in buffer.iter_mut().enumerate() {
                    *byte = (index.wrapping_mul(2_654_435_761) >> 13) as u8;
                }
                buffer[..8].copy_from_slice(&block.to_le_bytes());
            } else {
                fill_text(&mut rng, &mut text, take);
                buffer[..take].copy_from_slice(&text[..take]);
            }
            file.write_all(&buffer[..take]).await?;
            block += 1;
            remaining -= take as u64;
        }
        file.flush().await
    }

    /// A native capsule tree: `root` state plus a `checkout` whose project
    /// directory holds the payload split into `files` regular files.
    async fn build_benchmark_tree(
        tree: &Path,
        kind: &str,
        target: u64,
        files: u64,
    ) -> io::Result<()> {
        let root = tree.join("root");
        let checkout = tree.join("checkout/project");
        fs::create_dir_all(&root).await?;
        fs::create_dir_all(&checkout).await?;
        fs::write(root.join("state.json"), ROOT_STATE).await?;
        fs::write(checkout.join("tracked.txt"), TRACKED_FILE).await?;
        fs::write(checkout.join("untracked.txt"), UNTRACKED_FILE).await?;
        let files = files.max(1);
        let per_file = (target / files).max(1);
        for index in 0..files {
            let size = if index + 1 == files {
                target - per_file * (files - 1)
            } else {
                per_file
            };
            let path = checkout.join(format!("blob-{index:04}.dat"));
            write_fixture_file(&path, size, kind, 0x51ed_0000_u64.wrapping_add(index)).await?;
        }
        Ok(())
    }

    async fn compress_file(input: &Path, output: &Path, level: Level) -> io::Result<u64> {
        let mut reader = File::open(input).await?;
        let writer = File::create(output).await?;
        let mut encoder = ZstdEncoder::with_quality(writer, level);
        copy(&mut reader, &mut encoder).await?;
        encoder.shutdown().await?;
        Ok(std_fs::metadata(output)?.len())
    }

    const MAX_BENCH_BYTES: u64 = 4 * 1024 * 1024 * 1024;
    const MAX_BENCH_FILES: u64 = 100_000;

    async fn file_blake3(path: &Path) -> io::Result<String> {
        let mut file = File::open(path).await?;
        let mut hasher = blake3::Hasher::new();
        let mut buffer = vec![0u8; 1 << 20];
        loop {
            let read = file.read(&mut buffer).await?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        Ok(hasher.finalize().to_hex().to_string())
    }

    fn env_u64(name: &str, default: u64) -> u64 {
        match env::var(name) {
            Ok(value) => value
                .parse()
                .unwrap_or_else(|_| panic!("{name} is not a number: {value}")),
            Err(_) => default,
        }
    }

    #[tokio::test]
    #[ignore = "opt-in latency benchmark: set ALTITUDE_BENCH_BYTES and run with --ignored"]
    async fn checkpoint_latency_benchmark() {
        let Ok(requested) = env::var("ALTITUDE_BENCH_BYTES") else {
            eprintln!("skipping the latency benchmark; set ALTITUDE_BENCH_BYTES");
            return;
        };
        let target: u64 = requested
            .parse()
            .unwrap_or_else(|_| panic!("ALTITUDE_BENCH_BYTES is not a byte count: {requested}"));
        assert!(
            (1..=MAX_BENCH_BYTES).contains(&target),
            "ALTITUDE_BENCH_BYTES must be between 1 and {MAX_BENCH_BYTES}, not {target}"
        );
        let kind = env::var("ALTITUDE_BENCH_FIXTURE").unwrap_or_else(|_| "mixed".to_owned());
        assert!(
            matches!(kind.as_str(), "mixed" | "entropy" | "repeating"),
            "ALTITUDE_BENCH_FIXTURE must be mixed, entropy or repeating, not {kind}"
        );
        let files = env_u64("ALTITUDE_BENCH_FILES", 64);
        assert!(
            (1..=target.min(MAX_BENCH_FILES)).contains(&files),
            "ALTITUDE_BENCH_FILES must be between 1 and min(bytes, {MAX_BENCH_FILES}), not {files}"
        );
        let compress = match env::var("ALTITUDE_BENCH_COMPRESSION") {
            Ok(value) => matches!(value.as_str(), "1" | "true"),
            Err(_) => false,
        };
        let bandwidth = env_u64("ALTITUDE_BENCH_BANDWIDTH", 0);
        let latency_ms = env_u64("ALTITUDE_BENCH_LATENCY_MS", 0);
        let label = env::var("ALTITUDE_BENCH_LABEL").unwrap_or_else(|_| kind.clone());

        let directory = tempfile::Builder::new()
            .prefix("altitude-bench-")
            .tempdir()
            .unwrap();
        let fixture = fixture_with_options(true, target.saturating_mul(4), compress).await;
        fixture.gcs.set_throttle(bandwidth, latency_ms);
        preflight(&[
            (
                directory.path().to_owned(),
                target.saturating_mul(5).saturating_add(STRESS_SMALL_BYTES),
            ),
            (
                fixture.gcs.objects_dir.path().to_owned(),
                target.saturating_mul(2).saturating_add(STRESS_SMALL_BYTES),
            ),
            (fixture.config.data_dir().to_owned(), STRESS_FIXTURE_BYTES),
        ]);

        let started = Instant::now();
        let peak_before = peak_rss_mib();
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60 * 60))
            .build()
            .unwrap();

        let tree = directory.path().join("tree");
        let fixture_started = Instant::now();
        build_benchmark_tree(&tree, &kind, target, files)
            .await
            .unwrap();
        let fixture_secs = fixture_started.elapsed().as_secs_f64();
        let archive = directory.path().join("checkpoint.capsule");
        let pack_started = Instant::now();
        let tree_for_archive = tree.clone();
        let archive_for_build = archive.clone();
        spawn_blocking(move || build_archive(&tree_for_archive, &archive_for_build))
            .await
            .unwrap()
            .unwrap();
        let pack_secs = pack_started.elapsed().as_secs_f64();
        let archive_len = std_fs::metadata(&archive).unwrap().len();
        let source_blake3 = file_blake3(&archive).await.unwrap();

        let compressed = directory.path().join("level.zst");
        let level1_started = Instant::now();
        let level1_bytes = compress_file(&archive, &compressed, Level::Fastest)
            .await
            .unwrap();
        let level1_secs = level1_started.elapsed().as_secs_f64();
        let level3_started = Instant::now();
        let level3_bytes = compress_file(&archive, &compressed, Level::Default)
            .await
            .unwrap();
        let level3_secs = level3_started.elapsed().as_secs_f64();
        let _ = std_fs::remove_file(&compressed);

        let compression_permission = if compress {
            fixture.settings.checkpoints.as_ref().map(|checkpoints| {
                worker_turn::CheckpointCompression {
                    encode: true,
                    max_bytes: checkpoints.max_checkpoint_bytes,
                }
            })
        } else {
            None
        };
        let digest_started = Instant::now();
        let prepared = https::prepare_out_of_band_upload(
            &archive,
            ChecksumAlgorithm::Md5,
            compression_permission,
        )
        .await
        .unwrap();
        let digest_secs = digest_started.elapsed().as_secs_f64();
        let length = prepared.length;
        let blake3 = prepared.blake3.clone();
        let checksum = prepared.checksum.clone();
        let codec = prepared.codec;
        let expanded_length = prepared.expanded_length;
        assert!(length > 0 && length <= archive_len);
        if compress && archive_len > 0 {
            assert_eq!(codec == CapsuleCodec::Zstd, expanded_length.is_some());
        }

        let output = resumable_output();
        let output_digest = output_digest(&output);
        let upload = grant(
            &fixture,
            upload_claim(
                &fixture,
                length,
                blake3.clone(),
                checksum.clone(),
                output_digest.clone(),
            ),
        )
        .await
        .expect("the coordinator grants an upload capability");
        let upload_started = Instant::now();
        https::upload_transfer(&client, &upload, &prepared.path)
            .await
            .unwrap();
        let upload_secs = upload_started.elapsed().as_secs_f64();
        drop(prepared);

        let completion = Completion {
            task: fixture.task.clone(),
            output,
            capsule_base64: String::new(),
            capsule_zstd: false,
            capsule_out_of_band: Some(OutOfBandCapsule {
                length,
                blake3: blake3.clone(),
                sha256: None,
                md5: Some(checksum.clone()),
                codec,
                expanded_length,
                output_digest,
            }),
        };
        let envelope = serde_json::to_vec(&completion).unwrap().len();
        let finish_started = Instant::now();
        assert_eq!(
            finish(&fixture, &completion).await.as_deref(),
            Some(fixture.turn.as_str())
        );
        let finish_secs = finish_started.elapsed().as_secs_f64();
        let recorded = fixture
            .state
            .get(&fixture.task)
            .await
            .unwrap()
            .unwrap()
            .facts
            .capsule_path
            .expect("a durable reference");
        assert_eq!(recorded.contains("codec=zstd"), codec == CapsuleCodec::Zstd);
        assert_eq!(recorded.contains("expanded="), codec == CapsuleCodec::Zstd);

        let (reopened, worker, key, offer) = cold_offer(&fixture).await;
        let handle = offer.checkpoint.clone().expect("a checkpoint handle");
        assert_eq!(handle.codec, codec);
        assert_eq!(handle.expanded_length, expanded_length);
        assert_eq!(
            offer.compression.is_some(),
            compress || codec == CapsuleCodec::Zstd
        );
        let download = worker_turn::transfer(
            &fixture.settings,
            &reopened,
            &worker,
            &fixture.audience,
            &key.public().to_string(),
            &download_claim(&fixture, &offer.turn, length, checksum.clone()),
            &fixture.checkpoints,
        )
        .await
        .unwrap()
        .expect("the coordinator grants a download capability");
        let restored = directory.path().join("restored.capsule");
        let restore_started = Instant::now();
        https::restore_out_of_band(
            &client,
            &download,
            &handle,
            &restored,
            offer.compression.map(|compression| compression.max_bytes),
        )
        .await
        .unwrap();
        let restore_secs = restore_started.elapsed().as_secs_f64();
        assert_eq!(std_fs::metadata(&restored).unwrap().len(), archive_len);
        assert_eq!(file_blake3(&restored).await.unwrap(), source_blake3);

        let restored_tree = directory.path().join("restored-tree");
        std_fs::create_dir_all(&restored_tree).unwrap();
        let restored_for_unpack = restored.clone();
        let restored_tree_for_unpack = restored_tree.clone();
        let extract_started = Instant::now();
        spawn_blocking(move || unpack_archive(&restored_for_unpack, &restored_tree_for_unpack))
            .await
            .unwrap()
            .unwrap();
        let extract_secs = extract_started.elapsed().as_secs_f64();
        let per_file = target / files;
        assert_eq!(
            std_fs::metadata(restored_tree.join("checkout/project/blob-0000.dat"))
                .unwrap()
                .len(),
            per_file
        );
        assert_eq!(
            file_blake3(&restored_tree.join("checkout/project/blob-0000.dat"))
                .await
                .unwrap(),
            file_blake3(&tree.join("checkout/project/blob-0000.dat"))
                .await
                .unwrap()
        );

        assert_eq!(
            finish(&fixture, &completion).await.as_deref(),
            Some(fixture.turn.as_str())
        );
        assert_eq!(settlements(&fixture).await, 1, "one settlement");

        let save_secs = digest_secs + upload_secs + finish_secs;
        let elapsed = started.elapsed().as_secs_f64();
        println!(
            "ALTITUDE_BENCH label={label} fixture={kind} files={files} compression={compress}              codec={codec:?} archive_bytes={archive_len} stored_bytes={length}              expanded_bytes={} fixture_secs={fixture_secs:.2} pack_secs={pack_secs:.2}              digest_secs={digest_secs:.2} upload_secs={upload_secs:.2} finish_secs={finish_secs:.2}              restore_secs={restore_secs:.2} extract_secs={extract_secs:.2}              save_restore_secs={:.2} elapsed_secs={elapsed:.2} bandwidth_bps={bandwidth}              latency_ms={latency_ms} level1_ratio={level1_ratio:.3} level1_secs={level1_secs:.2}              level3_ratio={level3_ratio:.3} level3_secs={level3_secs:.2}              envelope_bytes={envelope} peak_rss_mib={peak:?} peak_rss_before_mib={peak_before:?}",
            expanded_length.unwrap_or(archive_len),
            save_secs + restore_secs,
            level1_ratio = level1_bytes as f64 / archive_len as f64,
            level3_ratio = level3_bytes as f64 / archive_len as f64,
            peak = peak_rss_mib(),
        );
    }
}
