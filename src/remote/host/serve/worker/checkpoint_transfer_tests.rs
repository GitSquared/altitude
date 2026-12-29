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
use iroh::{EndpointId, SecretKey};
use serde_json::Value;
use tokio::{fs, net::TcpListener, spawn, task::JoinHandle};
use uuid::Uuid;

use crate::{
    agent::AgentKind,
    config::Config,
    project::Project,
    task::{
        TaskDraft, TaskExecutionStatus, TaskState,
        checkpoint::{CheckpointTransfer, TransferDirection},
        store::{WorkerOutput, WorkerTurnBinding},
    },
};

use super::super::{
    settings::{CheckpointSettings, ServeSettings, WorkersSettings},
    worker_https::{self, Operation, Request, signing_bytes},
    worker_turn::{self, Completion, OutOfBandCapsule, TransferClaim},
};

const BUCKET: &str = "altitude-fixture";
const ACCESS_ENV: &str = "ALT110_FIXTURE_ACCESS_KEY";
const SECRET_ENV: &str = "ALT110_FIXTURE_SECRET";

#[derive(Clone)]
struct Object {
    bytes: Vec<u8>,
    digest: String,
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
            let claimed = headers
                .get("x-amz-meta-altitude-blake3")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            let digest = blake3::hash(&body).to_hex().to_string();
            if claimed != digest {
                return StatusCode::BAD_REQUEST.into_response();
            }
            store.objects.lock().unwrap().insert(
                key,
                Object {
                    bytes: body.to_vec(),
                    digest,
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
            response
                .headers_mut()
                .insert("x-amz-meta-altitude-blake3", object.digest.parse().unwrap());
            response.headers_mut().insert(
                "content-length",
                object.bytes.len().to_string().parse().unwrap(),
            );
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

fn settings(endpoint: String) -> ServeSettings {
    ServeSettings {
        workers: Some(WorkersSettings {
            https_url: Some("https://coordinator.example/worker".into()),
            provision: "true".into(),
            deprovision: "true".into(),
            max: 4,
            provision_timeout_secs: 10,
            deprovision_timeout_secs: 10,
        }),
        checkpoints: Some(CheckpointSettings {
            endpoint,
            bucket: BUCKET.into(),
            region: "us-east-1".into(),
            access_key_id_env: ACCESS_ENV.into(),
            secret_access_key_env: SECRET_ENV.into(),
            path_style: true,
            prefix: Some("altitude".into()),
            reference_label: None,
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
    let settings = settings(endpoint);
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

async fn write_capsule(directory: &Path, seed: u8, marker: &[u8]) -> (PathBuf, u64, String) {
    let path = directory.join(format!("resume-{seed}.capsule"));
    let mut body = vec![seed; 20 * 1024 * 1024];
    body.extend_from_slice(marker);
    fs::write(&path, &body).await.unwrap();
    let (length, digest) = super::https::capsule_digest(&path).await.unwrap();
    (path, length, digest)
}

fn upload_claim(
    fixture: &Fixture,
    length: u64,
    digest: String,
    output_digest: String,
) -> TransferClaim {
    TransferClaim {
        task: fixture.task.clone(),
        turn: fixture.turn.clone(),
        direction: TransferDirection::Upload,
        length,
        digest,
        output_digest: Some(output_digest),
    }
}

#[tokio::test]
async fn an_out_of_band_checkpoint_round_trips_a_large_workspace() {
    let fixture = fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let (source, length, digest) =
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
        upload_claim(&fixture, length, digest.clone(), output_digest.clone()),
    )
    .await
    .expect("the coordinator grants an upload capability");
    assert_eq!(transfer.length, length);
    assert_eq!(transfer.digest, digest);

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
            digest: digest.clone(),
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
    let offer = worker_turn::offer(
        &fixture.config,
        &fixture.settings,
        &reopened,
        &worker,
        &fixture.audience,
        &key.public().to_string(),
    )
    .await
    .unwrap()
    .expect("a continuation offer");
    let handle = offer.checkpoint.clone().expect("a checkpoint handle");
    assert!(handle.out_of_band);
    assert_eq!(handle.length, length);
    assert_eq!(handle.digest, digest);

    let download = transfer_grant(
        &fixture.config,
        &fixture.settings,
        &worker,
        &grant,
        &key,
        TransferClaim {
            task: fixture.task.clone(),
            turn: offer.turn.clone(),
            direction: TransferDirection::Download,
            length,
            digest: digest.clone(),
            output_digest: None,
        },
    )
    .await
    .expect("the coordinator grants a download capability");
    let restored = directory.path().join("restored.capsule");
    super::https::download_transfer(&client, &download, &restored)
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
    let (_, length, digest) = write_capsule(directory.path(), 0x11, b"missing").await;
    let output = resumable_output();
    let completion = Completion {
        task: fixture.task.clone(),
        output: output.clone(),
        capsule_base64: String::new(),
        capsule_zstd: false,
        capsule_out_of_band: Some(OutOfBandCapsule {
            length,
            digest: digest.clone(),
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

    // A stale turn cannot be granted a capability at all.
    let mut stale = upload_claim(&fixture, length, digest, output_digest(&output));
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
async fn the_store_rejects_a_body_that_does_not_match_its_checksum() {
    let fixture = fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let (source, length, digest) = write_capsule(directory.path(), 0x22, b"marker").await;
    let output = resumable_output();
    let capability = transfer_grant(
        &fixture.config,
        &fixture.settings,
        &fixture.worker,
        &fixture.grant,
        &fixture.key,
        upload_claim(&fixture, length, digest, output_digest(&output)),
    )
    .await
    .unwrap();
    let client = reqwest::Client::builder().build().unwrap();
    // The declared URL carries the real digest; a different body is refused and
    // nothing is committed.
    let tampered = directory.path().join("tampered.capsule");
    fs::write(&tampered, vec![0u8; length as usize])
        .await
        .unwrap();
    assert!(
        super::https::upload_transfer(&client, &capability, &tampered)
            .await
            .is_err()
    );
    assert!(fixture.store.object_keys().is_empty());
    let _ = source;
}

#[tokio::test]
async fn a_duplicate_completion_is_idempotent() {
    let fixture = fixture().await;
    let directory = tempfile::tempdir().unwrap();
    let (source, length, digest) = write_capsule(directory.path(), 0x33, b"duplicate").await;
    let output = resumable_output();
    let output_digest = output_digest(&output);
    let transfer = transfer_grant(
        &fixture.config,
        &fixture.settings,
        &fixture.worker,
        &fixture.grant,
        &fixture.key,
        upload_claim(&fixture, length, digest.clone(), output_digest.clone()),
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
            digest,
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
    let (source, length, digest) = write_capsule(directory.path(), 0x44, b"gone").await;
    let output = resumable_output();
    let output_digest = output_digest(&output);
    let transfer = transfer_grant(
        &fixture.config,
        &fixture.settings,
        &fixture.worker,
        &fixture.grant,
        &fixture.key,
        upload_claim(&fixture, length, digest.clone(), output_digest.clone()),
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
            digest: digest.clone(),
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
    let object_key = reference
        .split_once('/')
        .map(|(_, key)| key.to_owned())
        .unwrap();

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
    let offer = worker_turn::offer(
        &fixture.config,
        &fixture.settings,
        &fixture.state,
        &worker,
        &fixture.audience,
        &key.public().to_string(),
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
        TransferClaim {
            task: fixture.task.clone(),
            turn: offer.turn.clone(),
            direction: TransferDirection::Download,
            length,
            digest,
            output_digest: None,
        },
    )
    .await
    .unwrap();
    fixture.store.remove(&object_key);
    let destination = directory.path().join("failed.capsule");
    assert!(
        super::https::download_transfer(&client, &download, &destination)
            .await
            .is_err()
    );
    assert!(!destination.exists());
}
