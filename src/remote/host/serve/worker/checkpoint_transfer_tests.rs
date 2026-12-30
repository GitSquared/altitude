//! Out-of-band checkpoint transfer, exercised end to end against a local
//! S3-shaped server: the coordinator protocol, the S3 capability, and the
//! worker's streamed upload and download all run for real. What is not
//! verified here is a SigV4-checking provider (the fixture accepts any
//! presigned URL), and the whole multi-GB claim: the fixture moves a
//! deterministic 20 MiB workspace, which is above the old 16 MiB inline cap.

use std::{
    collections::HashMap,
    env,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Path as AxumPath, State},
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::any,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use iroh::{EndpointId, SecretKey};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::{fs, net::TcpListener, spawn, task::JoinHandle};
use uuid::Uuid;

use crate::{
    agent::AgentKind,
    config::Config,
    project::Project,
    task::{
        TaskDraft, TaskExecutionStatus, TaskState,
        checkpoint::{
            CapsuleCodec, CheckpointRef, CheckpointStore as _, CheckpointTransfer,
            ChecksumAlgorithm, S3Config, S3Store, TransferArtifact, TransferDirection,
            TransferMethod,
        },
        store::{WorkerOutput, WorkerTurnBinding},
    },
};

use super::super::{
    run,
    settings::{CheckpointKind, CheckpointSettings, ServeSettings, WorkersSettings},
    worker_https::{self, Operation, Request, signing_bytes},
    worker_turn::{self, Completion, OutOfBandCapsule, TransferClaim, encode_capsule},
};

const BUCKET: &str = "altitude-fixture";
const ACCESS_ENV: &str = "ALT110_FIXTURE_ACCESS_KEY";
const SECRET_ENV: &str = "ALT110_FIXTURE_SECRET";

#[derive(Clone)]
struct Object {
    bytes: Vec<u8>,
    // The provider-enforced checksum, present only when the writer supplied one.
    checksum: Option<String>,
}

#[derive(Clone, Default)]
struct FakeStore {
    objects: Arc<Mutex<HashMap<String, Object>>>,
}

impl FakeStore {
    fn remove(&self, key: &str) {
        self.objects.lock().unwrap().remove(key);
    }

    fn object_keys(&self) -> Vec<String> {
        self.objects.lock().unwrap().keys().cloned().collect()
    }

    /// Put a different, itself-valid object at a key, as a provider would if the
    /// artifact behind a reference were replaced.
    fn replace(&self, key: &str, bytes: Vec<u8>) {
        let checksum = STANDARD.encode(Sha256::digest(&bytes));
        self.objects.lock().unwrap().insert(
            key.to_owned(),
            Object {
                bytes,
                checksum: Some(checksum),
            },
        );
    }

    /// Serve bytes under an unchanged checksum, as a lying or corrupted provider
    /// would: the metadata still says the original, the body does not.
    fn overwrite(&self, key: &str, bytes: Vec<u8>, checksum: Option<String>) {
        self.objects
            .lock()
            .unwrap()
            .insert(key.to_owned(), Object { bytes, checksum });
    }
}

async fn fake_store_request(
    State(store): State<FakeStore>,
    method: Method,
    AxumPath(path): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some((bucket, key)) = path.split_once('/') else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    if bucket != BUCKET {
        return StatusCode::NOT_FOUND.into_response();
    }
    let key = key.to_owned();
    match method {
        Method::PUT => {
            if headers.contains_key("if-none-match")
                && store.objects.lock().unwrap().contains_key(&key)
            {
                return StatusCode::PRECONDITION_FAILED.into_response();
            }
            // Arbitrary custom metadata is accepted and ignored; only the
            // provider-computed checksum is authoritative.
            let checksum = match headers
                .get("x-amz-checksum-sha256")
                .and_then(|value| value.to_str().ok())
            {
                Some(claimed) => {
                    let computed = STANDARD.encode(Sha256::digest(&body));
                    if claimed != computed {
                        return StatusCode::BAD_REQUEST.into_response();
                    }
                    Some(computed)
                }
                None => None,
            };
            store.objects.lock().unwrap().insert(
                key,
                Object {
                    bytes: body.to_vec(),
                    checksum,
                },
            );
            StatusCode::OK.into_response()
        }
        Method::GET | Method::HEAD => {
            let object = store.objects.lock().unwrap().get(&key).cloned();
            let Some(object) = object else {
                return StatusCode::NOT_FOUND.into_response();
            };
            let mut response = Response::new(if method == Method::GET {
                Body::from(object.bytes.clone())
            } else {
                Body::empty()
            });
            response.headers_mut().insert(
                "content-length",
                object.bytes.len().to_string().parse().unwrap(),
            );
            if let Some(checksum) = object.checksum {
                response
                    .headers_mut()
                    .insert("x-amz-checksum-sha256", checksum.parse().unwrap());
            }
            response
        }
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

async fn start_fake_store() -> (FakeStore, String, JoinHandle<()>) {
    let store = FakeStore::default();
    let router = Router::new()
        .route("/{*path}", any(fake_store_request))
        .layer(DefaultBodyLimit::max(64 * 1024 * 1024))
        .with_state(store.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address: SocketAddr = listener.local_addr().unwrap();
    let server = spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (store, format!("http://{address}"), server)
}

fn settings(endpoint: String, out_of_band: bool) -> ServeSettings {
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
            kind: CheckpointKind::S3,
            endpoint: Some(endpoint),
            bucket: BUCKET.into(),
            region: Some("us-east-1".into()),
            access_key_id_env: ACCESS_ENV.into(),
            secret_access_key_env: SECRET_ENV.into(),
            path_style: true,
            prefix: Some("altitude".into()),
            reference_label: None,
            out_of_band,
            compression: false,
            max_checkpoint_bytes: 64 * 1024 * 1024,
            transfer_lifetime_secs: 300,
        }),
        ..ServeSettings::default()
    }
}

struct Fixture {
    _root: tempfile::TempDir,
    config: Config,
    settings: ServeSettings,
    state: TaskState,
    task: String,
    turn: String,
    worker: String,
    grant: String,
    key: SecretKey,
    audience: String,
    store: FakeStore,
    server: JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn binding<'a>(
    task: &'a str,
    claim: &'a str,
    worker: &'a str,
    audience: &'a str,
    key: &'a str,
) -> WorkerTurnBinding<'a> {
    WorkerTurnBinding {
        task,
        claim,
        claim_owner: worker,
        coordinator: audience,
        worker,
        worker_key: key,
        sandbox: worker,
    }
}

async fn fixture() -> Fixture {
    fixture_with(true).await
}

async fn fixture_with(out_of_band: bool) -> Fixture {
    unsafe {
        env::set_var(ACCESS_ENV, "altitude-fixture-access");
        env::set_var(SECRET_ENV, "altitude-fixture-secret");
    }
    let root = tempfile::tempdir().unwrap();
    let config = Config::at(
        root.path().join("config"),
        root.path().join("data"),
        root.path().join("cache"),
    )
    .serve();
    let (store, endpoint, server) = start_fake_store().await;
    let settings = settings(endpoint, out_of_band);
    let state = TaskState::open(&config, None).await.unwrap();
    let task = state
        .create(
            TaskDraft {
                intent: "park a large workspace".into(),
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
    let grant = worker_https::mint_grant(config.data_dir(), &worker).unwrap();
    let key = SecretKey::generate();
    // The coordinator audience is stable for the deployed secret. Registering
    // proves the worker's key and earns the admission lease every later
    // operation's challenge needs.
    let audience = register(&config, &settings, &grant, &worker, &key)
        .await
        .to_string();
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
    let worker_key = key.public().to_string();
    let call = binding(&task.id, &claim, &worker, &audience, &worker_key);
    let revision = call.prelaunch_revision(&state).await.unwrap().unwrap();
    assert!(call.accept(&state, Some(revision)).await.unwrap());
    let turn = call.turn_id();
    Fixture {
        _root: root,
        config,
        settings,
        state,
        task: task.id,
        turn,
        worker,
        grant,
        key,
        audience,
        store,
        server,
    }
}

async fn challenge(
    config: &Config,
    settings: &ServeSettings,
    grant: &str,
    worker: &str,
    operation: Operation,
) -> (Uuid, EndpointId) {
    let (response, ok) = worker_https::execute(
        config,
        settings,
        grant,
        Request::Challenge {
            worker: worker.into(),
            operation,
        },
    )
    .await
    .unwrap();
    assert!(ok, "challenge refused: {response}");
    (
        serde_json::from_value(response["id"].clone()).unwrap(),
        response["coordinator"].as_str().unwrap().parse().unwrap(),
    )
}

async fn register(
    config: &Config,
    settings: &ServeSettings,
    grant: &str,
    worker: &str,
    key: &SecretKey,
) -> EndpointId {
    let (id, audience) = challenge(config, settings, grant, worker, Operation::Register).await;
    let signature = key.sign(&signing_bytes(
        id,
        audience,
        worker,
        Operation::Register,
        key.public(),
    ));
    let (response, ok) = worker_https::execute(
        config,
        settings,
        grant,
        Request::Prove {
            worker: worker.into(),
            operation: Operation::Register,
            id,
            key: key.public(),
            signature,
            receipt: None,
        },
    )
    .await
    .unwrap();
    assert!(ok, "register refused: {response}");
    audience
}

async fn transfer_grant(
    config: &Config,
    settings: &ServeSettings,
    worker: &str,
    grant: &str,
    key: &SecretKey,
    claim: TransferClaim,
) -> Option<CheckpointTransfer> {
    let operation = claim.operation();
    let (id, audience) = challenge(config, settings, grant, worker, operation).await;
    let signature = key.sign(
        &claim
            .signing_bytes(id, audience, worker, key.public())
            .unwrap(),
    );
    let (response, ok) = worker_https::execute(
        config,
        settings,
        grant,
        Request::Transfer {
            worker: worker.into(),
            id,
            key: key.public(),
            signature,
            claim,
        },
    )
    .await
    .unwrap();
    if !ok || response["status"] != "worker_transfer" {
        return None;
    }
    serde_json::from_value(response["transfer"].clone()).ok()
}

async fn finish(
    config: &Config,
    settings: &ServeSettings,
    worker: &str,
    grant: &str,
    key: &SecretKey,
    completion: &Completion,
) -> (Value, bool) {
    let (id, audience) = challenge(config, settings, grant, worker, Operation::Finish).await;
    let signature = key.sign(
        &completion
            .signing_bytes(id, audience, worker, key.public())
            .unwrap(),
    );
    worker_https::execute(
        config,
        settings,
        grant,
        Request::Finish {
            worker: worker.into(),
            id,
            key: key.public(),
            signature,
            completion: Box::new(completion.clone()),
        },
    )
    .await
    .unwrap()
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
    let (length, blake3, sha256) = super::https::capsule_digest(&path, ChecksumAlgorithm::Sha256)
        .await
        .unwrap();
    (path, length, blake3, sha256)
}

fn upload_claim(
    fixture: &Fixture,
    length: u64,
    blake3: String,
    sha256: String,
    output_digest: String,
) -> TransferClaim {
    TransferClaim {
        task: fixture.task.clone(),
        turn: fixture.turn.clone(),
        direction: TransferDirection::Upload,
        length,
        checksum: sha256,
        algorithm: ChecksumAlgorithm::Sha256,
        digest: Some(blake3),
        output_digest: Some(output_digest),
    }
}

fn download_claim(fixture: &Fixture, turn: &str, length: u64, sha256: String) -> TransferClaim {
    TransferClaim {
        task: fixture.task.clone(),
        turn: turn.to_owned(),
        direction: TransferDirection::Download,
        length,
        checksum: sha256,
        algorithm: ChecksumAlgorithm::Sha256,
        digest: None,
        output_digest: None,
    }
}

#[tokio::test]
async fn an_out_of_band_checkpoint_round_trips_a_large_workspace() {
    let fixture = fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let (source, length, blake3, sha256) =
        write_capsule(directory.path(), 0x5a, b"tracked-and-untracked-markers").await;
    assert!(length > 16 * 1024 * 1024);

    let output = resumable_output();
    let output_digest = output_digest(&output);
    let transfer = transfer_grant(
        &fixture.config,
        &fixture.settings,
        &fixture.worker,
        &fixture.grant,
        &fixture.key,
        upload_claim(
            &fixture,
            length,
            blake3.clone(),
            sha256.clone(),
            output_digest.clone(),
        ),
    )
    .await
    .expect("the coordinator grants an upload capability");
    assert_eq!(transfer.length, length);
    assert_eq!(transfer.checksum, sha256);

    let client = reqwest::Client::builder().build().unwrap();
    super::https::upload_transfer(&client, &transfer, &source)
        .await
        .unwrap();
    assert_eq!(
        fixture.store.object_keys().len(),
        1,
        "exactly one object committed"
    );

    let completion = Completion {
        task: fixture.task.clone(),
        output,
        capsule_base64: String::new(),
        capsule_zstd: false,
        capsule_out_of_band: Some(OutOfBandCapsule {
            length,
            blake3: blake3.clone(),
            sha256: Some(sha256.clone()),
            md5: None,
            codec: CapsuleCodec::Raw,
            expanded_length: None,
            output_digest,
        }),
    };
    let envelope = serde_json::to_vec(&completion).unwrap().len();
    assert!(envelope < 4096, "finish envelope was {envelope} bytes");
    let (response, ok) = finish(
        &fixture.config,
        &fixture.settings,
        &fixture.worker,
        &fixture.grant,
        &fixture.key,
        &completion,
    )
    .await;
    assert!(ok, "finish refused: {response}");

    let task = fixture.state.get(&fixture.task).await.unwrap().unwrap();
    let reference = task
        .facts
        .capsule_path
        .clone()
        .expect("a recorded reference");
    assert!(reference.starts_with("s3:"), "reference was {reference}");
    assert_eq!(task.facts.execution_status, TaskExecutionStatus::Pending);

    // Cold restart: a fresh store handle and a fresh worker claim see the same
    // reference, and the offer carries only the bounded handle.
    let reopened = TaskState::open(&fixture.config, None).await.unwrap();
    let claim = Uuid::new_v4().to_string();
    let worker = format!("https-{claim}");
    reopened
        .claim_start(&fixture.task, &claim, &worker)
        .await
        .unwrap()
        .unwrap();
    assert!(
        WorkerTurnBinding::launch(&reopened, &fixture.task, &claim, &worker)
            .await
            .unwrap()
    );
    let key = SecretKey::generate();
    let grant = worker_https::mint_grant(fixture.config.data_dir(), &worker).unwrap();
    register(&fixture.config, &fixture.settings, &grant, &worker, &key).await;
    let stores = run::checkpoint_stores(&fixture.config, &fixture.settings).unwrap();
    let offer = worker_turn::offer(
        &fixture.settings,
        &reopened,
        &worker,
        &fixture.audience,
        &key.public().to_string(),
        &stores,
    )
    .await
    .unwrap()
    .expect("a continuation offer");
    let handle = offer.checkpoint.clone().expect("a checkpoint handle");
    assert!(handle.out_of_band);
    assert_eq!(handle.length, length);
    assert!(handle.digest.is_empty());
    assert_eq!(handle.sha256.as_deref(), Some(sha256.as_str()));

    let download = transfer_grant(
        &fixture.config,
        &fixture.settings,
        &worker,
        &grant,
        &key,
        download_claim(&fixture, &offer.turn, length, sha256.clone()),
    )
    .await
    .expect("the coordinator grants a download capability");
    let restored = directory.path().join("restored.capsule");
    super::https::download_transfer(&client, &download, &restored, None)
        .await
        .unwrap();
    assert_eq!(
        fs::read(&restored).await.unwrap(),
        fs::read(&source).await.unwrap()
    );
}

#[tokio::test]
async fn a_compressed_checkpoint_round_trips_through_the_https_endpoint() {
    let mut fixture = fixture().await;
    let max = 64 * 1024 * 1024;
    fixture.settings.checkpoints.as_mut().unwrap().compression = true;
    let directory = tempfile::tempdir().unwrap();
    let (source, raw_len, _, _) = write_capsule(directory.path(), 0x42, b"compressed-marker").await;
    assert!(raw_len > 16 * 1024 * 1024);
    let prepared = super::https::prepare_out_of_band_upload(
        &source,
        ChecksumAlgorithm::Sha256,
        Some(worker_turn::CheckpointCompression {
            encode: true,
            max_bytes: max,
        }),
    )
    .await
    .unwrap();
    assert_eq!(prepared.codec, CapsuleCodec::Zstd);
    assert_eq!(prepared.expanded_length, Some(raw_len));
    assert!(prepared.length < raw_len);
    let length = prepared.length;
    let blake3 = prepared.blake3.clone();
    let sha256 = prepared.checksum.clone();
    let output = resumable_output();
    let output_digest = output_digest(&output);
    let transfer = transfer_grant(
        &fixture.config,
        &fixture.settings,
        &fixture.worker,
        &fixture.grant,
        &fixture.key,
        upload_claim(
            &fixture,
            length,
            blake3.clone(),
            sha256.clone(),
            output_digest.clone(),
        ),
    )
    .await
    .expect("the coordinator grants an upload capability through the HTTPS endpoint");
    let client = reqwest::Client::builder().build().unwrap();
    super::https::upload_transfer(&client, &transfer, &prepared.path)
        .await
        .unwrap();
    drop(prepared);
    let completion = Completion {
        task: fixture.task.clone(),
        output,
        capsule_base64: String::new(),
        capsule_zstd: false,
        capsule_out_of_band: Some(OutOfBandCapsule {
            length,
            blake3,
            sha256: Some(sha256.clone()),
            md5: None,
            codec: CapsuleCodec::Zstd,
            expanded_length: Some(raw_len),
            output_digest,
        }),
    };
    let (response, ok) = finish(
        &fixture.config,
        &fixture.settings,
        &fixture.worker,
        &fixture.grant,
        &fixture.key,
        &completion,
    )
    .await;
    assert!(ok, "finish refused: {response}");
    let task = fixture.state.get(&fixture.task).await.unwrap().unwrap();
    let reference = task
        .facts
        .capsule_path
        .clone()
        .expect("a durable reference");
    assert!(reference.contains("codec=zstd&expanded="), "{reference}");

    let reopened = TaskState::open(&fixture.config, None).await.unwrap();
    let claim = Uuid::new_v4().to_string();
    let worker = format!("https-{claim}");
    reopened
        .claim_start(&fixture.task, &claim, &worker)
        .await
        .unwrap()
        .unwrap();
    assert!(
        WorkerTurnBinding::launch(&reopened, &fixture.task, &claim, &worker)
            .await
            .unwrap()
    );
    let key = SecretKey::generate();
    let grant = worker_https::mint_grant(fixture.config.data_dir(), &worker).unwrap();
    register(&fixture.config, &fixture.settings, &grant, &worker, &key).await;
    let stores = run::checkpoint_stores(&fixture.config, &fixture.settings).unwrap();
    let offer = worker_turn::offer(
        &fixture.settings,
        &reopened,
        &worker,
        &fixture.audience,
        &key.public().to_string(),
        &stores,
    )
    .await
    .unwrap()
    .expect("a continuation offer");
    let handle = offer.checkpoint.clone().expect("a checkpoint handle");
    assert_eq!(handle.codec, CapsuleCodec::Zstd);
    assert_eq!(handle.expanded_length, Some(raw_len));
    assert!(!handle.digest.is_empty());
    assert!(offer.compression.is_some());
    let download = transfer_grant(
        &fixture.config,
        &fixture.settings,
        &worker,
        &grant,
        &key,
        download_claim(&fixture, &offer.turn, length, sha256),
    )
    .await
    .expect("the coordinator grants a download capability through the HTTPS endpoint");
    let restored = directory.path().join("restored.capsule");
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
        fs::read(&restored).await.unwrap(),
        fs::read(&source).await.unwrap()
    );
}

#[tokio::test]
async fn a_worker_cannot_commit_an_object_the_store_never_took() {
    let fixture = fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let (_, length, blake3, sha256) = write_capsule(directory.path(), 0x11, b"missing").await;
    let output = resumable_output();
    let completion = Completion {
        task: fixture.task.clone(),
        output: output.clone(),
        capsule_base64: String::new(),
        capsule_zstd: false,
        capsule_out_of_band: Some(OutOfBandCapsule {
            length,
            blake3: blake3.clone(),
            sha256: Some(sha256.clone()),
            md5: None,
            codec: CapsuleCodec::Raw,
            expanded_length: None,
            output_digest: output_digest(&output),
        }),
    };
    let (_, ok) = finish(
        &fixture.config,
        &fixture.settings,
        &fixture.worker,
        &fixture.grant,
        &fixture.key,
        &completion,
    )
    .await;
    assert!(!ok);
    let task = fixture.state.get(&fixture.task).await.unwrap().unwrap();
    assert!(task.facts.capsule_path.is_none());
    assert!(!task.facts.has_capsule);

    // A stale turn cannot be granted a capability at all.
    let mut stale = upload_claim(&fixture, length, blake3, sha256, output_digest(&output));
    stale.turn = format!("worker-{}", "0".repeat(64));
    assert!(
        transfer_grant(
            &fixture.config,
            &fixture.settings,
            &fixture.worker,
            &fixture.grant,
            &fixture.key,
            stale,
        )
        .await
        .is_none()
    );
}

#[tokio::test]
async fn a_provider_checksum_decides_commit_not_user_metadata() {
    let fixture = fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let (source, length, blake3, sha256) = write_capsule(directory.path(), 0x22, b"marker").await;
    let output = resumable_output();
    let capability = transfer_grant(
        &fixture.config,
        &fixture.settings,
        &fixture.worker,
        &fixture.grant,
        &fixture.key,
        upload_claim(
            &fixture,
            length,
            blake3,
            sha256.clone(),
            output_digest(&output),
        ),
    )
    .await
    .unwrap();
    let client = reqwest::Client::builder().build().unwrap();
    let body = fs::read(&source).await.unwrap();

    // The provider accepts arbitrary custom metadata but rejects a body that
    // does not match the actual checksum it was told to enforce.
    let raw = |checksum: &str| {
        client
            .put(&capability.url)
            .header("x-amz-meta-altitude-blake3", "arbitrary-user-metadata")
            .header("x-amz-meta-anything", "not-authenticated")
            .header("x-amz-checksum-sha256", checksum.to_owned())
            .body(body.clone())
    };
    assert_eq!(
        raw(&STANDARD.encode([0u8; 32]))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert!(fixture.store.object_keys().is_empty());
    assert_eq!(raw(&sha256).send().await.unwrap().status(), StatusCode::OK);
    assert_eq!(fixture.store.object_keys().len(), 1);
}

#[tokio::test]
async fn an_object_without_a_provider_checksum_is_never_settled() {
    let fixture = fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let (source, length, blake3, sha256) =
        write_capsule(directory.path(), 0x23, b"unchecked").await;
    let output = resumable_output();
    let capability = transfer_grant(
        &fixture.config,
        &fixture.settings,
        &fixture.worker,
        &fixture.grant,
        &fixture.key,
        upload_claim(
            &fixture,
            length,
            blake3.clone(),
            sha256.clone(),
            output_digest(&output),
        ),
    )
    .await
    .unwrap();
    let client = reqwest::Client::builder().build().unwrap();
    // A store that took the object without enforcing a checksum (an older
    // object, a provider without checksum support) is not proof of the bytes.
    assert_eq!(
        client
            .put(&capability.url)
            .body(fs::read(&source).await.unwrap())
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let completion = Completion {
        task: fixture.task.clone(),
        output: output.clone(),
        capsule_base64: String::new(),
        capsule_zstd: false,
        capsule_out_of_band: Some(OutOfBandCapsule {
            length,
            blake3,
            sha256: Some(sha256),
            md5: None,
            codec: CapsuleCodec::Raw,
            expanded_length: None,
            output_digest: output_digest(&output),
        }),
    };
    let (_, ok) = finish(
        &fixture.config,
        &fixture.settings,
        &fixture.worker,
        &fixture.grant,
        &fixture.key,
        &completion,
    )
    .await;
    assert!(!ok);
    let task = fixture.state.get(&fixture.task).await.unwrap().unwrap();
    assert!(task.facts.capsule_path.is_none());
    assert!(!task.facts.has_capsule);
}

#[tokio::test]
async fn a_capability_url_never_reaches_an_error_or_a_trace() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("capsule");
    fs::write(&source, b"payload").await.unwrap();
    let transfer = CheckpointTransfer {
        method: TransferMethod::Put,
        url: "http://127.0.0.1:1/CANARY-SYNTHETIC-CAPABILITY-TOKEN".into(),
        headers: Vec::new(),
        length: 7,
        checksum: STANDARD.encode([0u8; 32]),
        algorithm: ChecksumAlgorithm::Sha256,
        expires_at_ms: 0,
    };
    let client = reqwest::Client::builder().build().unwrap();
    let error = super::https::upload_transfer(&client, &transfer, &source)
        .await
        .unwrap_err();
    for rendered in [
        error.to_string(),
        format!("{error:?}"),
        format!("{transfer:?}"),
    ] {
        assert!(
            !rendered.contains("CANARY-SYNTHETIC-CAPABILITY-TOKEN"),
            "a capability URL leaked: {rendered}"
        );
    }
}

#[tokio::test]
async fn direct_transfer_is_off_by_default_and_keeps_the_inline_path() {
    let fixture = fixture_with(false).await;
    let directory = tempfile::tempdir().unwrap();
    let (_, length, blake3, sha256) = write_capsule(directory.path(), 0x33, b"inline").await;
    let output = resumable_output();
    // A deployment whose store is only reachable through the coordinator
    // (the Vercel loopback bridge) is refused a direct capability.
    assert!(
        transfer_grant(
            &fixture.config,
            &fixture.settings,
            &fixture.worker,
            &fixture.grant,
            &fixture.key,
            upload_claim(
                &fixture,
                length,
                blake3.clone(),
                sha256.clone(),
                output_digest(&output),
            ),
        )
        .await
        .is_none()
    );

    // The inline path still moves the capsule through the coordinator.
    let capsule = vec![b'i'; 32 * 1024];
    let (capsule_base64, capsule_zstd) = encode_capsule(&capsule[..]).await.unwrap();
    let completion = Completion {
        task: fixture.task.clone(),
        output,
        capsule_base64,
        capsule_zstd,
        capsule_out_of_band: None,
    };
    let (response, ok) = finish(
        &fixture.config,
        &fixture.settings,
        &fixture.worker,
        &fixture.grant,
        &fixture.key,
        &completion,
    )
    .await;
    assert!(ok, "inline finish refused: {response}");
    assert_eq!(fixture.store.object_keys().len(), 1);

    // A resume of that object is inline too, because it carries no checksum.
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
    let grant = worker_https::mint_grant(fixture.config.data_dir(), &worker).unwrap();
    register(&fixture.config, &fixture.settings, &grant, &worker, &key).await;
    let stores = run::checkpoint_stores(&fixture.config, &fixture.settings).unwrap();
    let offer = worker_turn::offer(
        &fixture.settings,
        &reopened,
        &worker,
        &fixture.audience,
        &key.public().to_string(),
        &stores,
    )
    .await
    .unwrap()
    .expect("an offer");
    let handle = offer.checkpoint.as_ref().unwrap();
    assert!(!handle.out_of_band);
    assert!(handle.sha256.is_none());
    assert_eq!(handle.digest, blake3::hash(&capsule).to_hex().to_string());
}

#[tokio::test]
async fn a_duplicate_completion_is_idempotent() {
    let fixture = fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let (source, length, blake3, sha256) =
        write_capsule(directory.path(), 0x44, b"duplicate").await;
    let output = resumable_output();
    let output_digest = output_digest(&output);
    let transfer = transfer_grant(
        &fixture.config,
        &fixture.settings,
        &fixture.worker,
        &fixture.grant,
        &fixture.key,
        upload_claim(
            &fixture,
            length,
            blake3.clone(),
            sha256.clone(),
            output_digest.clone(),
        ),
    )
    .await
    .unwrap();
    let client = reqwest::Client::builder().build().unwrap();
    super::https::upload_transfer(&client, &transfer, &source)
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
            sha256: Some(sha256),
            md5: None,
            codec: CapsuleCodec::Raw,
            expanded_length: None,
            output_digest,
        }),
    };
    let (_, first) = finish(
        &fixture.config,
        &fixture.settings,
        &fixture.worker,
        &fixture.grant,
        &fixture.key,
        &completion,
    )
    .await;
    assert!(first);
    let before = fixture.state.events(&fixture.task).await.unwrap().len();
    let (_, second) = finish(
        &fixture.config,
        &fixture.settings,
        &fixture.worker,
        &fixture.grant,
        &fixture.key,
        &completion,
    )
    .await;
    assert!(second, "an exact replay is acknowledged");
    assert_eq!(
        fixture.state.events(&fixture.task).await.unwrap().len(),
        before,
        "an exact replay records no second settle"
    );
}

#[tokio::test]
async fn a_missing_object_fails_a_granted_download() {
    let fixture = fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let (source, length, blake3, sha256) = write_capsule(directory.path(), 0x55, b"gone").await;
    let output = resumable_output();
    let output_digest = output_digest(&output);
    let transfer = transfer_grant(
        &fixture.config,
        &fixture.settings,
        &fixture.worker,
        &fixture.grant,
        &fixture.key,
        upload_claim(
            &fixture,
            length,
            blake3.clone(),
            sha256.clone(),
            output_digest.clone(),
        ),
    )
    .await
    .unwrap();
    let client = reqwest::Client::builder().build().unwrap();
    super::https::upload_transfer(&client, &transfer, &source)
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
            sha256: Some(sha256.clone()),
            md5: None,
            codec: CapsuleCodec::Raw,
            expanded_length: None,
            output_digest,
        }),
    };
    let (_, ok) = finish(
        &fixture.config,
        &fixture.settings,
        &fixture.worker,
        &fixture.grant,
        &fixture.key,
        &completion,
    )
    .await;
    assert!(ok);

    let task = fixture.state.get(&fixture.task).await.unwrap().unwrap();
    let reference = task.facts.capsule_path.unwrap();
    assert!(
        reference.contains("sha256="),
        "the durable reference carries the provider checksum: {reference}"
    );
    let bare = reference.split('#').next().unwrap();
    let object_key = bare.split_once('/').map(|(_, key)| key.to_owned()).unwrap();

    let claim = Uuid::new_v4().to_string();
    let worker = format!("https-{claim}");
    fixture
        .state
        .claim_start(&fixture.task, &claim, &worker)
        .await
        .unwrap()
        .unwrap();
    WorkerTurnBinding::launch(&fixture.state, &fixture.task, &claim, &worker)
        .await
        .unwrap();
    let key = SecretKey::generate();
    let grant = worker_https::mint_grant(fixture.config.data_dir(), &worker).unwrap();
    register(&fixture.config, &fixture.settings, &grant, &worker, &key).await;
    let stores = run::checkpoint_stores(&fixture.config, &fixture.settings).unwrap();
    let offer = worker_turn::offer(
        &fixture.settings,
        &fixture.state,
        &worker,
        &fixture.audience,
        &key.public().to_string(),
        &stores,
    )
    .await
    .unwrap()
    .expect("an offer");
    assert!(offer.checkpoint.as_ref().unwrap().out_of_band);

    // The capability is granted, then the object disappears underneath it: the
    // streamed download fails and nothing is put in place.
    let download = transfer_grant(
        &fixture.config,
        &fixture.settings,
        &worker,
        &grant,
        &key,
        download_claim(&fixture, &offer.turn, length, sha256),
    )
    .await
    .unwrap();
    fixture.store.remove(&object_key);
    let destination = directory.path().join("failed.capsule");
    assert!(
        super::https::download_transfer(&client, &download, &destination, None)
            .await
            .is_err()
    );
    assert!(!destination.exists());
}

#[tokio::test]
async fn a_lost_upload_acknowledgement_is_a_safe_replay() {
    let fixture = fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let (source, length, blake3, sha256) = write_capsule(directory.path(), 0x66, b"replay").await;
    let output = resumable_output();
    let capability = transfer_grant(
        &fixture.config,
        &fixture.settings,
        &fixture.worker,
        &fixture.grant,
        &fixture.key,
        upload_claim(&fixture, length, blake3, sha256, output_digest(&output)),
    )
    .await
    .unwrap();
    let client = reqwest::Client::builder().build().unwrap();
    super::https::upload_transfer(&client, &capability, &source)
        .await
        .unwrap();
    let before = fixture.store.object_keys();
    assert_eq!(before.len(), 1);
    // A retry after the acknowledgement was lost finds the object already there.
    // The provider refuses to overwrite, and that is treated as an already-stored
    // replay rather than a failure.
    super::https::upload_transfer(&client, &capability, &source)
        .await
        .unwrap();
    assert_eq!(fixture.store.object_keys(), before);
}

#[tokio::test]
async fn a_conflicting_replay_is_refused_and_keeps_the_recorded_checkpoint() {
    let fixture = fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let output = resumable_output();
    let output_digest = output_digest(&output);
    let client = reqwest::Client::builder().build().unwrap();

    let (source, length, blake3, sha256) = write_capsule(directory.path(), 0x77, b"first").await;
    let capability = transfer_grant(
        &fixture.config,
        &fixture.settings,
        &fixture.worker,
        &fixture.grant,
        &fixture.key,
        upload_claim(
            &fixture,
            length,
            blake3.clone(),
            sha256.clone(),
            output_digest.clone(),
        ),
    )
    .await
    .unwrap();
    super::https::upload_transfer(&client, &capability, &source)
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
            sha256: Some(sha256),
            md5: None,
            codec: CapsuleCodec::Raw,
            expanded_length: None,
            output_digest: output_digest.clone(),
        }),
    };
    assert!(
        finish(
            &fixture.config,
            &fixture.settings,
            &fixture.worker,
            &fixture.grant,
            &fixture.key,
            &completion,
        )
        .await
        .1
    );
    let recorded = fixture
        .state
        .get(&fixture.task)
        .await
        .unwrap()
        .unwrap()
        .facts
        .capsule_path
        .clone()
        .unwrap();
    let events = fixture.state.events(&fixture.task).await.unwrap().len();

    // A different capture of the same turn cannot be granted, and a completion
    // claiming it is refused: the recorded checkpoint is not replaced.
    let (_, other_length, other_blake3, other_sha256) =
        write_capsule(directory.path(), 0x78, b"second").await;
    assert!(
        transfer_grant(
            &fixture.config,
            &fixture.settings,
            &fixture.worker,
            &fixture.grant,
            &fixture.key,
            upload_claim(
                &fixture,
                other_length,
                other_blake3.clone(),
                other_sha256.clone(),
                output_digest.clone(),
            ),
        )
        .await
        .is_none()
    );
    let conflicting = Completion {
        task: fixture.task.clone(),
        output: resumable_output(),
        capsule_base64: String::new(),
        capsule_zstd: false,
        capsule_out_of_band: Some(OutOfBandCapsule {
            length: other_length,
            blake3: other_blake3,
            sha256: Some(other_sha256),
            md5: None,
            codec: CapsuleCodec::Raw,
            expanded_length: None,
            output_digest,
        }),
    };
    assert!(
        !finish(
            &fixture.config,
            &fixture.settings,
            &fixture.worker,
            &fixture.grant,
            &fixture.key,
            &conflicting,
        )
        .await
        .1
    );
    assert_eq!(
        fixture.state.events(&fixture.task).await.unwrap().len(),
        events
    );
    assert_eq!(
        fixture
            .state
            .get(&fixture.task)
            .await
            .unwrap()
            .unwrap()
            .facts
            .capsule_path
            .as_deref(),
        Some(recorded.as_str())
    );
}

#[tokio::test]
async fn a_replaced_provider_object_is_refused_after_cold_boot() {
    let fixture = fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let (source, length, blake3, sha256) = write_capsule(directory.path(), 0x88, b"original").await;
    let output = resumable_output();
    let output_digest = output_digest(&output);
    let capability = transfer_grant(
        &fixture.config,
        &fixture.settings,
        &fixture.worker,
        &fixture.grant,
        &fixture.key,
        upload_claim(
            &fixture,
            length,
            blake3.clone(),
            sha256.clone(),
            output_digest.clone(),
        ),
    )
    .await
    .unwrap();
    let client = reqwest::Client::builder().build().unwrap();
    super::https::upload_transfer(&client, &capability, &source)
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
            sha256: Some(sha256.clone()),
            md5: None,
            codec: CapsuleCodec::Raw,
            expanded_length: None,
            output_digest,
        }),
    };
    assert!(
        finish(
            &fixture.config,
            &fixture.settings,
            &fixture.worker,
            &fixture.grant,
            &fixture.key,
            &completion,
        )
        .await
        .1
    );

    let reference = fixture
        .state
        .get(&fixture.task)
        .await
        .unwrap()
        .unwrap()
        .facts
        .capsule_path
        .unwrap();
    assert!(
        reference.contains(&sha256),
        "the durable reference carries the checked sha256: {reference}"
    );
    let bare = reference.split('#').next().unwrap();
    let object_key = bare.split_once('/').map(|(_, key)| key.to_owned()).unwrap();
    // A different, itself-valid object now sits behind the recorded reference.
    fixture.store.replace(
        &object_key,
        b"a different but valid provider object".to_vec(),
    );

    // Cold boot. The offer compares the provider's metadata against the durable
    // checksum and refuses, rather than trusting whatever the object now holds.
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
    let grant = worker_https::mint_grant(fixture.config.data_dir(), &worker).unwrap();
    register(&fixture.config, &fixture.settings, &grant, &worker, &key).await;
    let stores = run::checkpoint_stores(&fixture.config, &fixture.settings).unwrap();
    let offer = worker_turn::offer(
        &fixture.settings,
        &reopened,
        &worker,
        &fixture.audience,
        &key.public().to_string(),
        &stores,
    )
    .await
    .unwrap();
    assert!(offer.is_none(), "a replaced object must not be offered");
}

#[tokio::test]
async fn a_duplicate_finish_with_a_conflicting_sha_is_refused() {
    let fixture = fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let (source, length, blake3, sha256) = write_capsule(directory.path(), 0x99, b"conflict").await;
    let output = resumable_output();
    let output_digest = output_digest(&output);
    let capability = transfer_grant(
        &fixture.config,
        &fixture.settings,
        &fixture.worker,
        &fixture.grant,
        &fixture.key,
        upload_claim(
            &fixture,
            length,
            blake3.clone(),
            sha256.clone(),
            output_digest.clone(),
        ),
    )
    .await
    .unwrap();
    let client = reqwest::Client::builder().build().unwrap();
    super::https::upload_transfer(&client, &capability, &source)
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
            sha256: Some(sha256),
            md5: None,
            codec: CapsuleCodec::Raw,
            expanded_length: None,
            output_digest: output_digest.clone(),
        }),
    };
    assert!(
        finish(
            &fixture.config,
            &fixture.settings,
            &fixture.worker,
            &fixture.grant,
            &fixture.key,
            &completion,
        )
        .await
        .1
    );
    let events = fixture.state.events(&fixture.task).await.unwrap().len();

    // Same receipt (same blake3, length and output digest, so the same recorded
    // key) but a different provider SHA: the durable manifest does not match, so
    // the duplicate is refused instead of acknowledged.
    let conflicting = Completion {
        task: fixture.task.clone(),
        output: resumable_output(),
        capsule_base64: String::new(),
        capsule_zstd: false,
        capsule_out_of_band: Some(OutOfBandCapsule {
            length,
            blake3,
            sha256: Some(STANDARD.encode([0xAB; 32])),
            md5: None,
            codec: CapsuleCodec::Raw,
            expanded_length: None,
            output_digest,
        }),
    };
    assert!(
        !finish(
            &fixture.config,
            &fixture.settings,
            &fixture.worker,
            &fixture.grant,
            &fixture.key,
            &conflicting,
        )
        .await
        .1
    );
    assert_eq!(
        fixture.state.events(&fixture.task).await.unwrap().len(),
        events
    );
    let reference = fixture
        .state
        .get(&fixture.task)
        .await
        .unwrap()
        .unwrap()
        .facts
        .capsule_path
        .unwrap();
    assert!(reference.contains("sha256="));
}

// A real SigV4-checking endpoint (versitygw) reached only when the environment
// names one, so CI needs nothing installed. It proves the presigned URL and the
// signed checksum header are accepted by a verifier rather than only by the
// in-tree fake, which does not check the signature.
#[tokio::test]
async fn a_sigv4_checking_endpoint_accepts_a_presigned_transfer() {
    let Ok(endpoint) = env::var("ALTITUDE_TEST_S3_ENDPOINT") else {
        return;
    };
    let bucket = env::var("ALTITUDE_TEST_S3_BUCKET").unwrap_or_else(|_| "altitude-fixture".into());
    let region = env::var("ALTITUDE_TEST_S3_REGION").unwrap_or_else(|_| "us-east-1".into());
    let access_key_id = env::var("ALTITUDE_TEST_S3_ACCESS_KEY").unwrap();
    let secret_access_key = env::var("ALTITUDE_TEST_S3_SECRET_KEY").unwrap();
    let directory = tempfile::tempdir().unwrap();
    let store = S3Store::new(
        S3Config {
            endpoint,
            bucket,
            region,
            access_key_id,
            secret_access_key,
            session_token: None,
            path_style: true,
            prefix: Some("altitude".into()),
            reference_label: None,
        },
        directory.path().to_owned(),
    )
    .unwrap();
    let source = directory.path().join("capsule");
    let body = b"a signed capability proof payload".to_vec();
    fs::write(&source, &body).await.unwrap();
    let checksum = STANDARD.encode(Sha256::digest(&body));
    let reference = store.reference_for("sigv4-proof").unwrap();
    let artifact = TransferArtifact {
        length: body.len() as u64,
        checksum: checksum.clone(),
        algorithm: ChecksumAlgorithm::Sha256,
    };
    let client = reqwest::Client::builder().build().unwrap();
    let upload = store
        .authorize_transfer(TransferDirection::Upload, &reference, &artifact, 300)
        .await
        .unwrap()
        .expect("an upload capability");
    super::https::upload_transfer(&client, &upload, &source)
        .await
        .unwrap();
    let committed = store
        .committed(&reference)
        .await
        .unwrap()
        .expect("the provider committed metadata");
    assert_eq!(committed.length, body.len() as u64);
    assert_eq!(committed.checksum, checksum);
    let download = store
        .authorize_transfer(TransferDirection::Download, &reference, &artifact, 300)
        .await
        .unwrap()
        .expect("a download capability");
    let restored = directory.path().join("restored");
    super::https::download_transfer(&client, &download, &restored, None)
        .await
        .unwrap();
    assert_eq!(fs::read(&restored).await.unwrap(), body);
}

#[tokio::test]
async fn a_checksum_bearing_reference_is_verified_on_get() {
    let fixture = fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let (source, length, blake3, sha256) = write_capsule(directory.path(), 0xab, b"verified").await;
    let output = resumable_output();
    let output_digest = output_digest(&output);
    let capability = transfer_grant(
        &fixture.config,
        &fixture.settings,
        &fixture.worker,
        &fixture.grant,
        &fixture.key,
        upload_claim(
            &fixture,
            length,
            blake3.clone(),
            sha256.clone(),
            output_digest.clone(),
        ),
    )
    .await
    .unwrap();
    let client = reqwest::Client::builder().build().unwrap();
    super::https::upload_transfer(&client, &capability, &source)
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
            sha256: Some(sha256.clone()),
            md5: None,
            codec: CapsuleCodec::Raw,
            expanded_length: None,
            output_digest,
        }),
    };
    assert!(
        finish(
            &fixture.config,
            &fixture.settings,
            &fixture.worker,
            &fixture.grant,
            &fixture.key,
            &completion,
        )
        .await
        .1
    );
    let reference = fixture
        .state
        .get(&fixture.task)
        .await
        .unwrap()
        .unwrap()
        .facts
        .capsule_path
        .unwrap();
    let parsed = CheckpointRef::parse(&reference);
    assert!(parsed.checksum().is_some());
    let stores = run::checkpoint_stores(&fixture.config, &fixture.settings).unwrap();

    // A clean get verifies and returns the artifact.
    let first = stores.get(&parsed).await.unwrap();
    assert_eq!(
        fs::read(&first).await.unwrap(),
        fs::read(&source).await.unwrap()
    );

    // A corrupted cached copy is dropped and fetched again, not trusted.
    fs::write(&first, b"corrupted cache").await.unwrap();
    let second = stores.get(&parsed).await.unwrap();
    assert_eq!(
        fs::read(&second).await.unwrap(),
        fs::read(&source).await.unwrap()
    );

    // A provider that serves bytes which do not match the durable manifest is
    // refused, even when its own metadata still claims the original checksum.
    let bare = reference.split('#').next().unwrap();
    let object_key = bare.split_once('/').map(|(_, key)| key.to_owned()).unwrap();
    fixture
        .store
        .overwrite(&object_key, b"a different object".to_vec(), Some(sha256));
    let _ = fs::remove_file(&second).await;
    assert!(stores.get(&parsed).await.is_err());
}
