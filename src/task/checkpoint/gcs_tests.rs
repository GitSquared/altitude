//! The GCS checkpoint store against a local HTTP server that enforces the media
//! upload's `Content-MD5`, returns a create-only precondition, and checks the
//! bearer token. The token source is injected, so expiry, rotation and the
//! absence of a live cloud are exercised for real. What is not verified here is
//! Google's own server or the metadata server: no corporate credential and no
//! live call exist in this sandbox.

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{
    Router,
    body::Bytes,
    extract::{Path as AxumPath, Query, State},
    http::{
        HeaderMap, Method, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
    response::{IntoResponse, Response},
    routing::{any, post},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::future::BoxFuture;
use md5::{Digest as _, Md5};
use serde_json::{Value, json};
use tokio::{fs, net::TcpListener, task::JoinHandle};

use super::{
    CheckpointChecksum, CheckpointRef, CheckpointStore as _, CheckpointStoreError, GcsConfig,
    GcsStore,
    gcs::{AccessToken, AccessTokenProvider},
};

const BUCKET: &str = "altitude-fixture";
const EXPIRED_TOKEN: &str = "expired-fixture-token";

#[derive(Clone)]
struct Object {
    bytes: Vec<u8>,
    md5: String,
}

#[derive(Clone, Default)]
struct FakeGcs {
    objects: Arc<Mutex<HashMap<String, Object>>>,
    // When set, an upload answers with metadata whose checksum cannot match the
    // body, as a provider that stored something else would.
    lie_on_upload: Arc<Mutex<bool>>,
}

impl FakeGcs {
    fn contains(&self, key: &str) -> bool {
        self.objects.lock().unwrap().contains_key(key)
    }

    fn bytes(&self, key: &str) -> Option<Vec<u8>> {
        self.objects
            .lock()
            .unwrap()
            .get(key)
            .map(|object| object.bytes.clone())
    }

    /// Keep the metadata a reference was recorded with, and serve different
    /// bytes underneath it, as a lying or corrupted provider would.
    fn replace(&self, key: &str, bytes: Vec<u8>) {
        if let Some(object) = self.objects.lock().unwrap().get_mut(key) {
            object.bytes = bytes;
        }
    }

    fn set_lie(&self, lie: bool) {
        *self.lie_on_upload.lock().unwrap() = lie;
    }
}

struct FakeTokens {
    secrets: Vec<String>,
    calls: Arc<AtomicUsize>,
}

impl FakeTokens {
    fn new(secrets: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            secrets: secrets.iter().map(|secret| secret.to_string()).collect(),
            calls: Arc::new(AtomicUsize::new(0)),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl AccessTokenProvider for FakeTokens {
    fn access_token(&self) -> BoxFuture<'static, Result<AccessToken, CheckpointStoreError>> {
        let index = self.calls.fetch_add(1, Ordering::SeqCst);
        let secret = self
            .secrets
            .get(index)
            .or_else(|| self.secrets.last())
            .cloned()
            .unwrap_or_default();
        Box::pin(async move { Ok(AccessToken { secret }) })
    }
}

fn authorize(headers: &HeaderMap) -> Option<Response> {
    let token = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    match token {
        Some(token) if token != EXPIRED_TOKEN => None,
        _ => Some(StatusCode::UNAUTHORIZED.into_response()),
    }
}

fn json_response(value: Value) -> Response {
    let body = serde_json::to_vec(&value).expect("a JSON body");
    ([(CONTENT_TYPE, "application/json")], body).into_response()
}

async fn upload(
    State(state): State<FakeGcs>,
    AxumPath(bucket): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(response) = authorize(&headers) {
        return response;
    }
    if bucket != BUCKET {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(name) = query.get("name") else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let md5 = STANDARD.encode(Md5::digest(&body));
    // The provider validates a supplied Content-MD5 against the body it received.
    if let Some(supplied) = headers
        .get("content-md5")
        .and_then(|value| value.to_str().ok())
        && supplied != md5
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if query.get("ifGenerationMatch").map(String::as_str) == Some("0") && state.contains(name) {
        return StatusCode::PRECONDITION_FAILED.into_response();
    }
    let committed = if *state.lie_on_upload.lock().unwrap() {
        STANDARD.encode([0u8; 16])
    } else {
        md5.clone()
    };
    state.objects.lock().unwrap().insert(
        name.clone(),
        Object {
            bytes: body.to_vec(),
            md5,
        },
    );
    json_response(json!({
        "name": name,
        "bucket": BUCKET,
        "generation": "1",
        "size": body.len().to_string(),
        "md5Hash": committed,
    }))
}

async fn object(
    State(state): State<FakeGcs>,
    method: Method,
    AxumPath((bucket, object)): AxumPath<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if let Some(response) = authorize(&headers) {
        return response;
    }
    if bucket != BUCKET {
        return StatusCode::NOT_FOUND.into_response();
    }
    match method {
        Method::GET => {
            let Some(stored) = state.objects.lock().unwrap().get(&object).cloned() else {
                return StatusCode::NOT_FOUND.into_response();
            };
            if query.get("alt").map(String::as_str) == Some("media") {
                return ([(CONTENT_TYPE, "application/octet-stream")], stored.bytes)
                    .into_response();
            }
            json_response(json!({
                "name": object,
                "bucket": BUCKET,
                "generation": "1",
                "size": stored.bytes.len().to_string(),
                "md5Hash": stored.md5,
            }))
        }
        Method::DELETE => {
            state.objects.lock().unwrap().remove(&object);
            StatusCode::NO_CONTENT.into_response()
        }
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

async fn start_fake_gcs() -> (FakeGcs, String, JoinHandle<()>) {
    let state = FakeGcs::default();
    let router = Router::new()
        .route("/upload/storage/v1/b/{bucket}/o", post(upload))
        .route("/storage/v1/b/{bucket}/o/{*object}", any(object))
        .with_state(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address: SocketAddr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (state, format!("http://{address}"), server)
}

fn store(endpoint: &str, staging: &Path, tokens: Arc<dyn AccessTokenProvider>) -> GcsStore {
    GcsStore::with_token_provider(
        GcsConfig {
            endpoint: endpoint.to_owned(),
            bucket: BUCKET.to_owned(),
            prefix: Some("altitude".into()),
            reference_label: None,
        },
        staging.to_owned(),
        tokens,
    )
    .unwrap()
}

fn manifest(bytes: &[u8]) -> CheckpointChecksum {
    CheckpointChecksum {
        blake3: blake3::hash(bytes).to_hex().to_string(),
        sha256: None,
        length: bytes.len() as u64,
    }
}

async fn stage(directory: &Path, body: &[u8]) -> PathBuf {
    let staged = directory.join("capture");
    fs::write(&staged, body).await.unwrap();
    staged
}

fn object_key(reference: &CheckpointRef) -> String {
    reference
        .to_string()
        .split_once('/')
        .map(|(_, key)| key.split('#').next().unwrap().to_owned())
        .unwrap()
}

#[tokio::test]
async fn a_gcs_checkpoint_round_trips_across_cold_boots() {
    let (state, endpoint, server) = start_fake_gcs().await;
    let root = tempfile::tempdir().unwrap();
    let body = b"a checkpoint that a later cold boot restores byte for byte".to_vec();
    let reference = store(&endpoint, root.path(), FakeTokens::new(&["fixture-token"]))
        .put(stage(root.path(), &body).await, "task-fixture")
        .await
        .unwrap();
    assert_eq!(
        reference.to_string(),
        CheckpointRef::parse(&reference.to_string()).to_string()
    );
    assert!(reference.to_string().starts_with("gcs:"));
    // The object is the durable copy; the staged file is gone.
    assert!(!root.path().join("capture").exists());
    assert_eq!(
        state.bytes(&object_key(&reference)).as_deref(),
        Some(body.as_slice())
    );

    // A fresh store on the same machine is a cold boot: it holds no state beyond
    // the durable reference, and it verifies the provider's bytes against it.
    let reference = reference.with_checksum(manifest(&body));
    let restored = store(&endpoint, root.path(), FakeTokens::new(&["fixture-token"]))
        .get(&reference)
        .await
        .unwrap();
    assert_eq!(fs::read(&restored).await.unwrap(), body);

    // A corrupted local cache is dropped and fetched again, not trusted.
    fs::write(&restored, b"corrupted cache").await.unwrap();
    let again = store(&endpoint, root.path(), FakeTokens::new(&["fixture-token"]))
        .get(&reference)
        .await
        .unwrap();
    assert_eq!(fs::read(&again).await.unwrap(), body);

    server.abort();
}

#[tokio::test]
async fn a_retried_capture_is_idempotent_and_immutable() {
    let (_, endpoint, server) = start_fake_gcs().await;
    let root = tempfile::tempdir().unwrap();
    let body = b"the one immutable capture".to_vec();
    let first = store(&endpoint, root.path(), FakeTokens::new(&["fixture-token"]))
        .put(stage(root.path(), &body).await, "task-retry")
        .await
        .unwrap();

    // A retry of the same capture across a cold boot is not a second object.
    let replay = store(&endpoint, root.path(), FakeTokens::new(&["fixture-token"]))
        .put(stage(root.path(), &body).await, "task-retry")
        .await
        .unwrap();
    assert_eq!(replay, first);

    // A different artifact under the same key fails closed rather than replacing
    // the object the durable reference already names.
    let error = store(&endpoint, root.path(), FakeTokens::new(&["fixture-token"]))
        .put(
            stage(root.path(), b"a different capture").await,
            "task-retry",
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("different"), "{error}");

    server.abort();
}

#[tokio::test]
async fn an_expired_token_is_refreshed_once() {
    let (_, endpoint, server) = start_fake_gcs().await;
    let root = tempfile::tempdir().unwrap();
    let tokens = FakeTokens::new(&[EXPIRED_TOKEN, "fresh-token"]);
    let body = b"a capture stored across a token rotation".to_vec();
    let reference = store(&endpoint, root.path(), tokens.clone())
        .put(stage(root.path(), &body).await, "task-token")
        .await
        .unwrap();
    // The first token was refused and a second was asked for, then accepted.
    assert_eq!(tokens.calls(), 2);
    assert!(reference.to_string().starts_with("gcs:"));
    server.abort();
}

#[tokio::test]
async fn a_token_is_never_disclosed() {
    let token = AccessToken {
        secret: "canary-access-token".into(),
    };
    assert!(!format!("{token:?}").contains("canary-access-token"));

    let (_, endpoint, server) = start_fake_gcs().await;
    let root = tempfile::tempdir().unwrap();
    let store = store(
        &endpoint,
        root.path(),
        FakeTokens::new(&["canary-access-token"]),
    );
    // A reference for an object the provider does not hold: the refusal names the
    // object and the store, never the bearer token that authorized the attempt.
    let reference = store.reference_for("task-missing").unwrap();
    let error = store.get(&reference).await.unwrap_err();
    assert!(
        !error.to_string().contains("canary-access-token"),
        "{error}"
    );
    assert!(!format!("{error:?}").contains("canary-access-token"));
    server.abort();
}

#[tokio::test]
async fn a_lying_provider_is_refused() {
    let (state, endpoint, server) = start_fake_gcs().await;
    let root = tempfile::tempdir().unwrap();
    state.set_lie(true);
    let staged = stage(root.path(), b"a capture the provider misreports").await;
    let error = store(&endpoint, root.path(), FakeTokens::new(&["fixture-token"]))
        .put(staged.clone(), "task-lie")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("checksum"), "{error}");
    // A refused upload leaves the only copy where it is.
    assert!(staged.exists());

    // A provider that serves bytes other than the durable reference names is
    // refused on get, and no half-written checkpoint is left in place.
    state.set_lie(false);
    let body = b"the capture the reference names".to_vec();
    let reference = store(&endpoint, root.path(), FakeTokens::new(&["fixture-token"]))
        .put(stage(root.path(), &body).await, "task-lying-get")
        .await
        .unwrap()
        .with_checksum(manifest(&body));
    state.replace(&object_key(&reference), b"malicious replacement".to_vec());
    let error = store(&endpoint, root.path(), FakeTokens::new(&["fixture-token"]))
        .get(&reference)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("checksum"), "{error}");
    server.abort();
}

#[tokio::test]
async fn a_reference_to_another_store_is_refused() {
    let (_, endpoint, server) = start_fake_gcs().await;
    let root = tempfile::tempdir().unwrap();
    let store = store(&endpoint, root.path(), FakeTokens::new(&["fixture-token"]));
    let foreign = CheckpointRef::Blob {
        store: "gcs".into(),
        key: "some-other-bucket-000000000000/altitude/task".into(),
        checksum: None,
    };
    assert!(store.get(&foreign).await.is_err());
    server.abort();
}

#[tokio::test]
async fn remove_forgets_the_object_and_the_local_copy() {
    let (state, endpoint, server) = start_fake_gcs().await;
    let root = tempfile::tempdir().unwrap();
    let body = b"a capture that is later released".to_vec();
    let reference = store(&endpoint, root.path(), FakeTokens::new(&["fixture-token"]))
        .put(stage(root.path(), &body).await, "task-remove")
        .await
        .unwrap()
        .with_checksum(manifest(&body));
    let cached = store(&endpoint, root.path(), FakeTokens::new(&["fixture-token"]))
        .get(&reference)
        .await
        .unwrap();
    assert!(cached.exists());
    store(&endpoint, root.path(), FakeTokens::new(&["fixture-token"]))
        .remove(&reference)
        .await
        .unwrap();
    assert!(!cached.exists());
    assert!(!state.contains(&object_key(&reference)));
    assert!(
        store(&endpoint, root.path(), FakeTokens::new(&["fixture-token"]))
            .get(&reference)
            .await
            .is_err()
    );
    server.abort();
}
