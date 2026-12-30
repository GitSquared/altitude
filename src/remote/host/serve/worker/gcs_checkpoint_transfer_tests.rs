//! Out-of-band checkpoint transfer against GCS, exercised end to end with a
//! local server that verifies the V4 signed capability with a real RSA key: the
//! native worker offer, claim, finish and cold restore all run, and the worker
//! moves a large workspace through authenticated requests. The signer is
//! injected, so no Application Default Credentials and no live cloud exist in
//! this sandbox; what is not verified here is Google's own server, its IAM
//! signBlob API and a multi-GB object.

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::any,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::future::BoxFuture;
use iroh::SecretKey;
use md5::{Digest as _, Md5};
use ring::rand::SystemRandom;
use ring::signature::{
    RSA_PKCS1_2048_8192_SHA256, RSA_PKCS1_SHA256, RsaKeyPair, UnparsedPublicKey,
};
use serde_json::{Value, json};
use sha2::Sha256;
use tokio::{fs, net::TcpListener, spawn, task::JoinHandle};
use uuid::Uuid;

use crate::{
    agent::AgentKind,
    config::Config,
    project::Project,
    task::{
        TaskDraft, TaskState,
        checkpoint::{
            AccessToken, AccessTokenProvider, BlobSigner, CheckpointRef, CheckpointStoreError,
            CheckpointTransfer, Checkpoints, ChecksumAlgorithm, GcsConfig, GcsStore,
            TransferDirection,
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

#[derive(Clone)]
struct GcsObject {
    bytes: Vec<u8>,
    md5: String,
    generation: u64,
}

#[derive(Clone)]
struct FakeGcs {
    objects: Arc<Mutex<HashMap<String, GcsObject>>>,
    generations: Arc<AtomicU64>,
    key: Arc<RsaKeyPair>,
}

impl FakeGcs {
    fn new() -> Self {
        let der = STANDARD.decode(RSA_DER).expect("the embedded test key");
        let key = RsaKeyPair::from_pkcs8(&der).expect("a valid PKCS#8 key");
        Self {
            objects: Arc::new(Mutex::new(HashMap::new())),
            generations: Arc::new(AtomicU64::new(1)),
            key: Arc::new(key),
        }
    }

    fn object_keys(&self) -> Vec<String> {
        self.objects.lock().unwrap().keys().cloned().collect()
    }

    fn replace(&self, key: &str, bytes: Vec<u8>) {
        let generation = self.generations.fetch_add(1, Ordering::SeqCst);
        let md5 = STANDARD.encode(Md5::digest(&bytes));
        self.objects.lock().unwrap().insert(
            key.to_owned(),
            GcsObject {
                bytes,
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

async fn dispatch(
    State(gcs): State<FakeGcs>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri.path().to_owned();
    if let Some(rest) = path.strip_prefix("/storage/v1/b/") {
        return json_api(&gcs, &method, rest, &uri, &headers).await;
    }
    if let Some(rest) = path.strip_prefix("/upload/storage/v1/b/") {
        return upload_api(&gcs, rest, &uri, &headers, &body).await;
    }
    signed_api(&gcs, &method, &uri, &headers, &body).await
}

/// The JSON API media upload the inline (coordinator-side) path uses: a bearer
/// token, a provider-validated Content-MD5 and a create-only precondition.
async fn upload_api(
    gcs: &FakeGcs,
    rest: &str,
    uri: &Uri,
    headers: &HeaderMap,
    body: &[u8],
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
    let computed = STANDARD.encode(Md5::digest(body));
    if let Some(supplied) = headers
        .get("content-md5")
        .and_then(|value| value.to_str().ok())
        && supplied != computed
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if query
        .iter()
        .any(|(key, value)| key == "ifGenerationMatch" && value == "0")
        && gcs.objects.lock().unwrap().contains_key(&name)
    {
        return StatusCode::PRECONDITION_FAILED.into_response();
    }
    let generation = gcs.generations.fetch_add(1, Ordering::SeqCst);
    gcs.objects.lock().unwrap().insert(
        name.clone(),
        GcsObject {
            bytes: body.to_vec(),
            md5: computed.clone(),
            generation,
        },
    );
    json_response(json!({
        "name": name,
        "bucket": BUCKET,
        "generation": generation.to_string(),
        "size": body.len().to_string(),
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
                return ([("content-type", "application/octet-stream")], stored.bytes)
                    .into_response();
            }
            json_response(json!({
                "name": object,
                "bucket": BUCKET,
                "generation": stored.generation.to_string(),
                "size": stored.bytes.len().to_string(),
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
    body: &[u8],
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
            // signature bound.
            let computed = STANDARD.encode(Md5::digest(body));
            let signed_md5 = headers
                .get("content-md5")
                .and_then(|value| value.to_str().ok());
            if signed_md5 != Some(computed.as_str()) {
                return StatusCode::BAD_REQUEST.into_response();
            }
            if headers
                .get("x-goog-if-generation-match")
                .and_then(|value| value.to_str().ok())
                != Some("0")
            {
                return StatusCode::FORBIDDEN.into_response();
            }
            if gcs.objects.lock().unwrap().contains_key(&object) {
                return StatusCode::PRECONDITION_FAILED.into_response();
            }
            let generation = gcs.generations.fetch_add(1, Ordering::SeqCst);
            gcs.objects.lock().unwrap().insert(
                object,
                GcsObject {
                    bytes: body.to_vec(),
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
            ([("content-type", "application/octet-stream")], stored.bytes).into_response()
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

fn settings(out_of_band: bool) -> ServeSettings {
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
            max_checkpoint_bytes: 64 * 1024 * 1024,
            transfer_lifetime_secs: 300,
        }),
        ..ServeSettings::default()
    }
}

fn checkpoints(endpoint: &str, staging: &Path, out_of_band: bool) -> Checkpoints {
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
}

async fn fixture() -> Fixture {
    fixture_with(true).await
}

async fn fixture_with(out_of_band: bool) -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let config = Config::at(
        root.path().join("config"),
        root.path().join("data"),
        root.path().join("cache"),
    )
    .serve();
    let (gcs, endpoint, server) = start_fake_gcs().await;
    let settings = settings(out_of_band);
    let checkpoints = checkpoints(&endpoint, &config.capsules_dir(), out_of_band);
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
    super::https::restore_out_of_band(&client, &download, &handle, &restored)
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
        .replace(&object, b"a different but valid object".to_vec());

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
        super::https::restore_out_of_band(&client, &download, &handle, &destination)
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
