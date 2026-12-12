// Local proof for the HTTPS admission boundary. This does not register a
// dispatchable worker, start a listener, or change the native worker fleet.
use std::time::{Duration, Instant};

use iroh::{EndpointId, Signature};
use uuid::Uuid;

const PROOF_WINDOW: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum Operation {
    Register,
    Heartbeat,
}

impl Operation {
    fn tag(self) -> &'static str {
        match self {
            Self::Register => "register",
            Self::Heartbeat => "heartbeat",
        }
    }
}

struct Challenge {
    id: Uuid,
    expires: Instant,
    worker: String,
    coordinator: EndpointId,
    operation: Operation,
    consumed: bool,
}

impl Challenge {
    fn new(worker: &str, coordinator: EndpointId, operation: Operation, now: Instant) -> Self {
        Self {
            id: Uuid::new_v4(),
            expires: now + PROOF_WINDOW,
            worker: worker.into(),
            coordinator,
            operation,
            consumed: false,
        }
    }

    fn signing_bytes(&self, key: EndpointId) -> Vec<u8> {
        // The variable-length, operator-supplied worker name is the final field.
        format!(
            "altitude-https-worker:v1\n{}\n{}\n{}\n{}\n{}",
            self.operation.tag(),
            self.id,
            self.coordinator,
            key,
            self.worker
        )
        .into_bytes()
    }

    // Only the independently authorized worker can complete a challenge.
    // The caller must hold exclusive access to this challenge through consume.
    fn consume(
        &mut self,
        required_operation: Operation,
        credential_worker: &str,
        enrolled_key: Option<EndpointId>,
        key: EndpointId,
        signature: &Signature,
        now: Instant,
    ) -> bool {
        if self.consumed
            || now >= self.expires
            || self.operation != required_operation
            || self.worker != credential_worker
            || enrolled_key.is_some_and(|known| known != key)
            || (required_operation == Operation::Heartbeat && enrolled_key != Some(key))
            || key.verify(&self.signing_bytes(key), signature).is_err()
        {
            return false;
        }
        self.consumed = true;
        true
    }
}

#[test]
fn https_worker_proof_is_bound_to_worker_key_operation_and_coordinator() {
    let now = Instant::now();
    let worker = iroh::SecretKey::generate();
    let another = iroh::SecretKey::generate();
    let audience = iroh::SecretKey::generate().public();
    let key = worker.public();
    let mut challenge = Challenge::new("one", audience, Operation::Register, now);
    let valid = worker.sign(&challenge.signing_bytes(key));
    let wrong_key = another.sign(&challenge.signing_bytes(key));
    let wrong_audience = Challenge {
        coordinator: another.public(),
        ..challenge
    };
    let wrong_audience_proof = worker.sign(&wrong_audience.signing_bytes(key));
    challenge = Challenge {
        coordinator: audience,
        ..wrong_audience
    };

    assert!(!challenge.consume(Operation::Heartbeat, "one", Some(key), key, &valid, now));
    assert!(!challenge.consume(Operation::Register, "two", None, key, &valid, now));
    assert!(!challenge.consume(
        Operation::Register,
        "one",
        Some(another.public()),
        key,
        &valid,
        now
    ));
    assert!(!challenge.consume(Operation::Register, "one", None, key, &wrong_key, now));
    assert!(!challenge.consume(
        Operation::Register,
        "one",
        None,
        key,
        &wrong_audience_proof,
        now
    ));
    assert!(challenge.consume(Operation::Register, "one", None, key, &valid, now));
    assert!(!challenge.consume(Operation::Register, "one", None, key, &valid, now));
}

#[test]
fn https_worker_heartbeat_requires_enrollment_and_an_unexpired_proof() {
    let now = Instant::now();
    let worker = iroh::SecretKey::generate();
    let key = worker.public();
    let mut challenge = Challenge::new("one", key, Operation::Heartbeat, now);
    let valid = worker.sign(&challenge.signing_bytes(key));
    assert!(!challenge.consume(Operation::Heartbeat, "one", None, key, &valid, now));
    assert!(!challenge.consume(
        Operation::Heartbeat,
        "one",
        Some(key),
        key,
        &valid,
        now + PROOF_WINDOW
    ));
    assert!(challenge.consume(Operation::Heartbeat, "one", Some(key), key, &valid, now));
}

// The fixture owns its state and TLS socket. No native fleet or admin route is
// mounted on this listener.
mod outbound_tls {
    use reqwest::redirect::Policy;
    use std::{
        collections::HashMap,
        sync::Arc,
        time::{Duration, Instant},
    };
    use tokio::io::copy_bidirectional;
    use tokio_rustls::rustls::crypto::aws_lc_rs::default_provider;

    use axum::{
        Json, Router,
        extract::State,
        http::{HeaderMap, StatusCode},
        routing::post,
    };
    use iroh::{EndpointId, SecretKey, Signature};
    use serde::{Deserialize, Serialize};
    use tokio::{
        net::{TcpListener, TcpStream},
        sync::Mutex,
    };
    use tokio_rustls::{
        TlsAcceptor,
        rustls::{
            ServerConfig,
            pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
        },
    };

    use super::{Challenge, Operation, Uuid};

    #[derive(Serialize, Deserialize)]
    struct Request {
        worker: String,
        operation: Operation,
    }

    #[derive(Serialize, Deserialize)]
    struct Response {
        id: Uuid,
        coordinator: EndpointId,
    }

    #[derive(Serialize, Deserialize)]
    struct Proof {
        id: Uuid,
        request: Request,
        key: EndpointId,
        signature: Signature,
    }

    struct Grants {
        coordinator: EndpointId,
        // Fixture-only credentials; no credential storage scheme is under test.
        worker: String,
        token: Uuid,
        pending: HashMap<Uuid, Challenge>,
        enrolled: Option<EndpointId>,
    }

    impl Grants {
        fn authorizes(&self, headers: &HeaderMap, worker: &str) -> bool {
            worker == self.worker
                && headers.get("authorization").and_then(|v| v.to_str().ok())
                    == Some(format!("Bearer {}", self.token).as_str())
        }
    }

    type FixtureState = Arc<Mutex<Grants>>;

    async fn challenge(
        State(state): State<FixtureState>,
        headers: HeaderMap,
        Json(request): Json<Request>,
    ) -> Result<Json<Response>, StatusCode> {
        let mut grants = state.lock().await;
        if !grants.authorizes(&headers, &request.worker) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        let now = Instant::now();
        grants
            .pending
            .retain(|_, entry| !entry.consumed && entry.expires > now);
        if grants.pending.len() >= 16 {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        let entry = Challenge::new(&request.worker, grants.coordinator, request.operation, now);
        let response = Response {
            id: entry.id,
            coordinator: entry.coordinator,
        };
        grants.pending.insert(entry.id, entry);
        Ok(Json(response))
    }

    async fn authenticate(
        State(state): State<FixtureState>,
        headers: HeaderMap,
        Json(proof): Json<Proof>,
    ) -> StatusCode {
        let mut grants = state.lock().await;
        if !grants.authorizes(&headers, &proof.request.worker) {
            return StatusCode::UNAUTHORIZED;
        }
        let enrolled = grants.enrolled;
        if !grants.pending.get_mut(&proof.id).is_some_and(|entry| {
            entry.consume(
                proof.request.operation,
                &proof.request.worker,
                enrolled,
                proof.key,
                &proof.signature,
                Instant::now(),
            )
        }) {
            return StatusCode::UNAUTHORIZED;
        }
        grants.pending.remove(&proof.id);
        if proof.request.operation == Operation::Register {
            grants.enrolled = Some(proof.key);
        }
        StatusCode::NO_CONTENT
    }

    fn tls_fixture() -> (Vec<u8>, Vec<u8>) {
        use std::{fs, process::Command, process::Stdio};
        let certs = tempfile::tempdir().unwrap();
        let generate = |args: &[&str]| {
            let result = Command::new("openssl")
                .current_dir(certs.path())
                .args(args)
                .stdin(Stdio::null())
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "fixture cert: {}",
                String::from_utf8_lossy(&result.stderr)
            );
        };
        generate(&[
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "1",
            "-subj",
            "/CN=127.0.0.1",
            "-addext",
            "subjectAltName=IP:127.0.0.1",
            "-addext",
            "basicConstraints=critical,CA:FALSE",
            "-keyout",
            "server.key",
            "-out",
            "server.pem",
        ]);
        generate(&[
            "x509",
            "-in",
            "server.pem",
            "-outform",
            "DER",
            "-out",
            "server.der",
        ]);
        generate(&[
            "pkcs8",
            "-topk8",
            "-nocrypt",
            "-in",
            "server.key",
            "-outform",
            "DER",
            "-out",
            "key.der",
        ]);
        (
            fs::read(certs.path().join("server.der")).unwrap(),
            fs::read(certs.path().join("key.der")).unwrap(),
        )
    }

    #[tokio::test]
    async fn https_worker_registers_and_reconnects_without_an_inbound_worker_port() {
        let (cert, key) = tls_fixture();
        let server_config = ServerConfig::builder_with_provider(Arc::new(default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(cert.clone())],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)),
            )
            .unwrap();

        let worker = SecretKey::generate();
        let another = SecretKey::generate();
        let coordinator = SecretKey::generate().public();
        let token = Uuid::new_v4();
        let grants = Arc::new(Mutex::new(Grants {
            coordinator,
            worker: "one".into(),
            token,
            pending: HashMap::new(),
            enrolled: None,
        }));
        let router = Router::new()
            .route("/v1/worker/challenge", post(challenge))
            .route("/v1/worker/proof", post(authenticate))
            .with_state(grants);
        let private = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let private_address = private.local_addr().unwrap();
        let app = tokio::spawn(async move { axum::serve(private, router).await.unwrap() });

        let tls = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("https://{}", tls.local_addr().unwrap());
        let proxy = tokio::spawn(async move {
            let acceptor = TlsAcceptor::from(Arc::new(server_config));
            while let Ok((stream, _)) = tls.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    if let Ok(mut inbound) = acceptor.accept(stream).await {
                        let mut backend = TcpStream::connect(private_address).await.unwrap();
                        let _ = copy_bidirectional(&mut inbound, &mut backend).await;
                    }
                });
            }
        });

        let endpoint = format!("{url}/v1/worker/challenge");
        let proof_endpoint = format!("{url}/v1/worker/proof");
        let client_builder = || {
            reqwest::Client::builder()
                .https_only(true)
                .no_proxy()
                .redirect(Policy::none())
                .timeout(Duration::from_secs(5))
        };
        assert!(
            client_builder()
                .build()
                .unwrap()
                .get(&endpoint)
                .send()
                .await
                .is_err()
        );
        let client = || {
            client_builder()
                .tls_certs_only([reqwest::Certificate::from_der(&cert).unwrap()])
                .build()
                .unwrap()
        };
        let register = Request {
            worker: "one".into(),
            operation: Operation::Register,
        };
        let connector = client();
        assert_eq!(
            connector
                .post(&endpoint)
                .bearer_auth(Uuid::new_v4())
                .json(&register)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let other_worker = Request {
            worker: "two".into(),
            operation: Operation::Register,
        };
        assert_eq!(
            connector
                .post(&endpoint)
                .bearer_auth(token)
                .json(&other_worker)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );

        let signed_proof = |response: Response, request: Request, key: &SecretKey| {
            assert_eq!(response.coordinator, coordinator);
            let statement = Challenge {
                id: response.id,
                expires: Instant::now(),
                worker: request.worker.clone(),
                coordinator,
                operation: request.operation,
                consumed: false,
            };
            Proof {
                id: response.id,
                request,
                key: key.public(),
                signature: key.sign(&statement.signing_bytes(key.public())),
            }
        };
        let response = connector
            .post(&endpoint)
            .bearer_auth(token)
            .json(&register)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Response>()
            .await
            .unwrap();
        let proof = signed_proof(response, register, &worker);
        assert_eq!(
            connector
                .post(&proof_endpoint)
                .bearer_auth(token)
                .json(&proof)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            connector
                .post(&proof_endpoint)
                .bearer_auth(token)
                .json(&proof)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        drop(connector);

        let reconnect = client();
        let heartbeat = || Request {
            worker: "one".into(),
            operation: Operation::Heartbeat,
        };
        let response: Response = reconnect
            .post(&endpoint)
            .bearer_auth(token)
            .json(&heartbeat())
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let wrong_key = signed_proof(
            Response {
                id: response.id,
                coordinator,
            },
            heartbeat(),
            &another,
        );
        assert_eq!(
            reconnect
                .post(&proof_endpoint)
                .bearer_auth(token)
                .json(&wrong_key)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let proof = signed_proof(response, heartbeat(), &worker);
        assert_eq!(
            reconnect
                .post(&proof_endpoint)
                .bearer_auth(token)
                .json(&proof)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
        proxy.abort();
        app.abort();
    }
}

mod durable;
