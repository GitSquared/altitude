//! The GCS checkpoint store against a local HTTP server that enforces the media
//! upload's `Content-MD5`, returns a create-only precondition, honours object
//! generations, and checks the bearer token. The token source is injected, so
//! expiry, rotation and the absence of a live cloud are exercised for real.
//! What is not verified here is Google's own server or the metadata server: no
//! corporate credential and no live call exist in this sandbox.

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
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
    CheckpointRef, CheckpointStore as _, CheckpointStoreError, GcsConfig, GcsStore,
    gcs::{AccessToken, AccessTokenProvider, Credential, RefreshingCredential},
};

const BUCKET: &str = "altitude-fixture";
const EXPIRED_TOKEN: &str = "expired-fixture-token";
const GENERATION_CANARY: &str = "canary-generation-secret";

#[derive(Clone)]
struct Object {
    bytes: Vec<u8>,
    md5: String,
    generation: u64,
}

#[derive(Clone, Default)]
struct FakeGcs {
    objects: Arc<Mutex<HashMap<String, Object>>>,
    generations: Arc<AtomicU64>,
    // When set, an upload answers with metadata whose checksum cannot match the
    // body, as a provider that stored something else would.
    lie_on_upload: Arc<Mutex<bool>>,
    // When set, the generation an upload reports, whatever was actually stored.
    generation_override: Arc<Mutex<Option<String>>>,
    // When set, every request answers 500 with the received bearer token as its
    // body, as an endpoint that echoes a credential would.
    echo_bearer: Arc<Mutex<bool>>,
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

    /// Delete and recreate under the same name, as a provider that lost the
    /// create-only race would: the bytes and the generation both change.
    fn recreate(&self, key: &str, bytes: Vec<u8>) {
        let generation = self.generations.fetch_add(1, Ordering::SeqCst);
        self.objects.lock().unwrap().insert(
            key.to_owned(),
            Object {
                md5: STANDARD.encode(Md5::digest(&bytes)),
                bytes,
                generation,
            },
        );
    }

    /// Change the bytes while keeping the generation, as a lying provider would.
    fn overwrite(&self, key: &str, bytes: Vec<u8>) {
        if let Some(object) = self.objects.lock().unwrap().get_mut(key) {
            object.bytes = bytes;
        }
    }

    fn set_lie(&self, lie: bool) {
        *self.lie_on_upload.lock().unwrap() = lie;
    }

    fn set_generation(&self, generation: Option<&str>) {
        *self.generation_override.lock().unwrap() = generation.map(str::to_owned);
    }

    fn set_echo(&self, echo: bool) {
        *self.echo_bearer.lock().unwrap() = echo;
    }

    fn generation(&self, key: &str) -> Option<u64> {
        self.objects
            .lock()
            .unwrap()
            .get(key)
            .map(|object| object.generation)
    }
}

#[derive(Clone)]
struct FakeCredential {
    secret: String,
}

impl Credential for FakeCredential {
    fn fetch(&self) -> BoxFuture<'static, Result<String, CheckpointStoreError>> {
        let secret = self.secret.clone();
        Box::pin(async move { Ok(secret) })
    }
}

/// A credential source that shares the production [`RefreshingCredential`], so a
/// forced refresh replaces the slot later ordinary calls read, and a test can
/// assert that a second request needs no second force.
struct FakeTokens {
    credential: Arc<RefreshingCredential<FakeCredential>>,
    calls: AtomicUsize,
    forced: AtomicUsize,
}

impl FakeTokens {
    fn new(secrets: &[&str]) -> Arc<Self> {
        let secrets: Arc<Vec<String>> = Arc::new(secrets.iter().map(|s| s.to_string()).collect());
        let source = secrets.clone();
        let index = Arc::new(AtomicUsize::new(0));
        let counter = index.clone();
        let rebuild: Arc<dyn Fn() -> Result<FakeCredential, CheckpointStoreError> + Send + Sync> =
            Arc::new(move || {
                let position = counter.fetch_add(1, Ordering::SeqCst);
                let secret = source
                    .get(position)
                    .or_else(|| source.last())
                    .cloned()
                    .unwrap_or_default();
                Ok(FakeCredential { secret })
            });
        // Building the credentials takes the first source value, as ADC does.
        let initial = rebuild().unwrap();
        Arc::new(Self {
            credential: RefreshingCredential::new(initial, rebuild),
            calls: AtomicUsize::new(0),
            forced: AtomicUsize::new(0),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn forced(&self) -> usize {
        self.forced.load(Ordering::SeqCst)
    }
}

impl AccessTokenProvider for FakeTokens {
    fn access_token(
        &self,
        force_refresh: bool,
    ) -> BoxFuture<'static, Result<AccessToken, CheckpointStoreError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if force_refresh {
            self.forced.fetch_add(1, Ordering::SeqCst);
        }
        let credential = self.credential.clone();
        Box::pin(async move {
            let secret = credential.fetch(force_refresh).await?;
            Ok(AccessToken { secret })
        })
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

fn bearer(headers: &HeaderMap) -> String {
    headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

fn echo(state: &FakeGcs, headers: &HeaderMap) -> Option<Response> {
    if *state.echo_bearer.lock().unwrap() {
        return Some((StatusCode::INTERNAL_SERVER_ERROR, bearer(headers)).into_response());
    }
    None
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
    if let Some(response) = echo(&state, &headers) {
        return response;
    }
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
    let generation = state.generations.fetch_add(1, Ordering::SeqCst);
    state.objects.lock().unwrap().insert(
        name.clone(),
        Object {
            bytes: body.to_vec(),
            md5,
            generation,
        },
    );
    let reported = state
        .generation_override
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(|| generation.to_string());
    json_response(json!({
        "name": name,
        "bucket": BUCKET,
        "generation": reported,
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
    if let Some(response) = echo(&state, &headers) {
        return response;
    }
    if let Some(response) = authorize(&headers) {
        return response;
    }
    if bucket != BUCKET {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(generation) = state.generation(&object) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // A generation precondition names the exact version; a mismatch is refused.
    if let Some(required) = query
        .get("ifGenerationMatch")
        .and_then(|v| v.parse::<u64>().ok())
        && generation != required
    {
        return StatusCode::PRECONDITION_FAILED.into_response();
    }
    match method {
        Method::GET => {
            let stored = state.objects.lock().unwrap().get(&object).cloned().unwrap();
            if query.get("alt").map(String::as_str) == Some("media") {
                return ([(CONTENT_TYPE, "application/octet-stream")], stored.bytes)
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
        Method::DELETE => {
            state.objects.lock().unwrap().remove(&object);
            StatusCode::NO_CONTENT.into_response()
        }
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

async fn start_fake_gcs() -> (FakeGcs, String, JoinHandle<()>) {
    let state = FakeGcs::default();
    // Real generations are non-zero; keep the fixture's away from the upload
    // precondition's "must not exist" value of 0.
    state.generations.store(1, Ordering::SeqCst);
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
    GcsStore::with_transport(
        GcsConfig {
            endpoint: endpoint.to_owned(),
            bucket: BUCKET.to_owned(),
            prefix: Some("altitude".into()),
            reference_label: None,
            out_of_band: false,
        },
        staging.to_owned(),
        tokens,
        None,
    )
    .unwrap()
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

/// The same reference with its recorded generation replaced, for the pinned-read
/// cases.
fn with_version(reference: &CheckpointRef, version: &str) -> CheckpointRef {
    let key = reference
        .to_string()
        .split_once(':')
        .unwrap()
        .1
        .split('#')
        .next()
        .unwrap()
        .to_owned();
    CheckpointRef::parse(&format!(
        "gcs:{key}#blake3={}&length=1&version={version}",
        "a".repeat(64)
    ))
}

#[tokio::test]
async fn a_gcs_checkpoint_round_trips_across_cold_boots() {
    let (state, endpoint, server) = start_fake_gcs().await;
    let root = tempfile::tempdir().unwrap();
    let body = b"a checkpoint that a later cold boot restores byte for byte".to_vec();
    let origin = store(&endpoint, root.path(), FakeTokens::new(&["fixture-token"]));
    let reference = origin
        .put(stage(root.path(), &body).await, "task-fixture")
        .await
        .unwrap();
    // The store itself produced the durable manifest; it must name the bytes,
    // their length and the provider's generation, and survive serialization.
    let checksum = reference.checksum().expect("a durable manifest");
    assert_eq!(checksum.blake3, blake3::hash(&body).to_hex().to_string());
    assert_eq!(checksum.length, body.len() as u64);
    let generation = state
        .generation(&object_key(&reference))
        .unwrap()
        .to_string();
    assert_eq!(checksum.version.as_deref(), Some(generation.as_str()));
    assert_eq!(
        CheckpointRef::parse(&reference.to_string()),
        reference,
        "the manifest must survive serialization"
    );
    // The object is the durable copy; the staged file is gone.
    assert!(!root.path().join("capture").exists());
    assert_eq!(
        state.bytes(&object_key(&reference)).as_deref(),
        Some(body.as_slice())
    );

    // A fresh store on the same machine is a cold boot: it holds no state beyond
    // the durable reference, and it verifies the provider's bytes against it.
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
async fn a_replaced_object_is_refused_on_read_and_delete() {
    let (state, endpoint, server) = start_fake_gcs().await;
    let root = tempfile::tempdir().unwrap();
    let body = b"the capture a reference pins".to_vec();
    let reference = store(&endpoint, root.path(), FakeTokens::new(&["fixture-token"]))
        .put(stage(root.path(), &body).await, "task-replaced")
        .await
        .unwrap();

    // Delete and recreate under the same name: the generation moves on.
    state.recreate(&object_key(&reference), b"a replacement capture".to_vec());
    let read = store(&endpoint, root.path(), FakeTokens::new(&["fixture-token"]))
        .get(&reference)
        .await
        .unwrap_err();
    assert!(read.to_string().contains("replaced"), "{read}");

    // The delete is refused too, so the replacement is not destroyed by a
    // reference that no longer describes it.
    let remove = store(&endpoint, root.path(), FakeTokens::new(&["fixture-token"]))
        .remove(&reference)
        .await
        .unwrap_err();
    assert!(remove.to_string().contains("replaced"), "{remove}");
    assert!(state.contains(&object_key(&reference)));

    server.abort();
}

#[tokio::test]
async fn bytes_that_do_not_match_the_manifest_are_refused() {
    let (state, endpoint, server) = start_fake_gcs().await;
    let root = tempfile::tempdir().unwrap();
    let body = b"the capture the reference names".to_vec();
    let reference = store(&endpoint, root.path(), FakeTokens::new(&["fixture-token"]))
        .put(stage(root.path(), &body).await, "task-lying-get")
        .await
        .unwrap();
    // Same generation, different bytes: only the durable blake3 can catch it.
    state.overwrite(&object_key(&reference), b"malicious replacement".to_vec());
    let error = store(&endpoint, root.path(), FakeTokens::new(&["fixture-token"]))
        .get(&reference)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("checksum"), "{error}");
    server.abort();
}

#[tokio::test]
async fn a_rejected_token_is_replaced_so_a_later_request_needs_no_second_force() {
    let (_, endpoint, server) = start_fake_gcs().await;
    let root = tempfile::tempdir().unwrap();
    let tokens = FakeTokens::new(&[EXPIRED_TOKEN, "fresh-token"]);
    let body = b"a capture stored across a token rotation".to_vec();
    let store = store(&endpoint, root.path(), tokens.clone());
    let reference = store
        .put(stage(root.path(), &body).await, "task-token")
        .await
        .unwrap();
    // The first token was refused and the store asked for a forced refresh, not
    // the same cached token again; the retry is bounded to one.
    assert_eq!(tokens.forced(), 1);

    // The forced refresh replaced the shared credential, so a later request on
    // the same store is served from the fresh one without forcing again.
    let restored = store.get(&reference).await.unwrap();
    assert_eq!(fs::read(&restored).await.unwrap(), body);
    assert_eq!(tokens.forced(), 1);
    assert!(tokens.calls() >= 3);
    server.abort();
}

#[tokio::test]
async fn a_valid_token_needs_no_forced_refresh() {
    let (_, endpoint, server) = start_fake_gcs().await;
    let root = tempfile::tempdir().unwrap();
    let tokens = FakeTokens::new(&["fixture-token"]);
    let store = store(&endpoint, root.path(), tokens.clone());
    let body = b"an ordinary capture".to_vec();
    let reference = store
        .put(stage(root.path(), &body).await, "task-ordinary")
        .await
        .unwrap();
    let _ = store.get(&reference).await.unwrap();
    assert_eq!(tokens.forced(), 0);
    server.abort();
}

#[tokio::test]
async fn a_malformed_committed_generation_is_refused_without_losing_the_source() {
    let (state, endpoint, server) = start_fake_gcs().await;
    let root = tempfile::tempdir().unwrap();
    let store = store(&endpoint, root.path(), FakeTokens::new(&["fixture-token"]));
    for (index, generation) in ["0", "not-a-number", "", GENERATION_CANARY]
        .iter()
        .enumerate()
    {
        state.set_generation(Some(generation));
        let staged = stage(root.path(), b"a capture").await;
        let key = format!("task-bad-generation-{index}");
        let error = store.put(staged.clone(), &key).await.unwrap_err();
        if !generation.is_empty() {
            assert!(
                !error.to_string().contains(generation),
                "a refused generation must not echo its value: {error}"
            );
        }
        // A refused upload leaves the only copy where it is.
        assert!(staged.exists(), "a refused generation must keep the source");
    }
    server.abort();
}

#[tokio::test]
async fn a_reference_with_a_bad_generation_is_refused_without_disclosure() {
    let (_, endpoint, server) = start_fake_gcs().await;
    let root = tempfile::tempdir().unwrap();
    let store = store(&endpoint, root.path(), FakeTokens::new(&["fixture-token"]));
    let reference = store
        .put(
            stage(root.path(), b"a pinned capture").await,
            "task-bad-pin",
        )
        .await
        .unwrap();
    for version in ["0", "not-a-number", GENERATION_CANARY, "12&34"] {
        let bad = with_version(&reference, version);
        let read = store.get(&bad).await.unwrap_err();
        assert!(
            !read.to_string().contains(GENERATION_CANARY),
            "a refused generation must not disclose its value: {read}"
        );
        let remove = store.remove(&bad).await.unwrap_err();
        assert!(
            !remove.to_string().contains(GENERATION_CANARY),
            "a refused generation must not disclose its value: {remove}"
        );
    }
    server.abort();
}

#[tokio::test]
async fn a_provider_that_echoes_a_bearer_never_leaks_it() {
    let (state, endpoint, server) = start_fake_gcs().await;
    let root = tempfile::tempdir().unwrap();
    let secret = "canary-bearer-secret";
    let tokens = FakeTokens::new(&[secret]);
    let store = store(&endpoint, root.path(), tokens.clone());

    state.set_echo(true);
    let upload = store
        .put(stage(root.path(), b"a capture").await, "task-canary")
        .await
        .unwrap_err();
    assert!(!format!("{upload}").contains(secret), "{upload}");
    assert!(!format!("{upload:?}").contains(secret));

    // Store one object for real, then fail the read and the delete with an echo.
    state.set_echo(false);
    let reference = store
        .put(stage(root.path(), b"a capture").await, "task-canary")
        .await
        .unwrap();
    state.set_echo(true);
    let read = store.get(&reference).await.unwrap_err();
    assert!(!format!("{read}").contains(secret), "{read}");
    assert!(!format!("{read:?}").contains(secret));
    let remove = store.remove(&reference).await.unwrap_err();
    assert!(!format!("{remove}").contains(secret), "{remove}");
    assert!(!format!("{remove:?}").contains(secret));

    // The token itself is redacted wherever it is rendered.
    assert!(
        !format!(
            "{:?}",
            AccessToken {
                secret: secret.into()
            }
        )
        .contains(secret),
        "a token must never render"
    );
    server.abort();
}

#[tokio::test]
async fn a_lying_upload_metadata_is_refused() {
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
    server.abort();
}

#[tokio::test]
async fn a_reference_to_another_store_or_a_plaintext_remote_is_refused() {
    let (_, endpoint, server) = start_fake_gcs().await;
    let root = tempfile::tempdir().unwrap();
    let store = store(&endpoint, root.path(), FakeTokens::new(&["fixture-token"]));
    let foreign = CheckpointRef::Blob {
        store: "gcs".into(),
        key: "some-other-bucket-000000000000/altitude/task".into(),
        checksum: None,
    };
    assert!(store.get(&foreign).await.is_err());

    // A non-loopback plaintext endpoint would send the bearer over HTTP.
    let plaintext = GcsStore::with_transport(
        GcsConfig {
            endpoint: "http://storage.example.com".into(),
            bucket: BUCKET.to_owned(),
            prefix: None,
            reference_label: None,
            out_of_band: false,
        },
        root.path().to_owned(),
        FakeTokens::new(&["fixture-token"]),
        None,
    );
    assert!(plaintext.is_err());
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
        .unwrap();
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
