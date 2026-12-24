use std::{
    error::Error,
    io::{self, Read},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{cli::ServeArgs, logging};

use super::{
    intake::{IntakeOutcome, IntakeRefusal, LinearIntake, MAX_BODY_BYTES},
    once::{self, Report},
    operator, operator_status,
    run::{base_config, settings_path},
    settings::ServeSettings,
    worker_https,
    worker_turn::MAX_FINISH_ENVELOPE_BYTES,
};
use crate::remote::operator_proof::{Action, ActionProof, StatusProof};

const VERSION: u32 = 1;
const MAX_LINEAR_ENVELOPE_BYTES: usize = 4 * MAX_BODY_BYTES.div_ceil(3) + 4096;
const MAX_ENVELOPE_BYTES: usize = MAX_FINISH_ENVELOPE_BYTES;
// An operator payload carries human text: an intent or a reply body. Sixty-four KiB of
// text can double under JSON escaping, so the envelope bound is four times that, still
// far below the worker's one-megabyte-plus data path.
const MAX_OPERATOR_BYTES: usize = 256 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    version: u32,
    request: Request,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    // The v1 status route: the proof and the response are unchanged from v1, and the
    // bound stays the original 4 KiB.
    OperatorStatus {
        proof: StatusProof,
    },
    // The v2 operator actions, each on its own route with an action-bound proof.
    OperatorTask {
        proof: ActionProof,
    },
    OperatorSubmit {
        proof: ActionProof,
    },
    OperatorReply {
        proof: ActionProof,
    },
    OperatorAccept {
        proof: ActionProof,
    },
    Tick {},
    Worker {
        grant: String,
        request: worker_https::Request,
    },
    Linear {
        body_base64: String,
        signature: String,
        delivery_id: String,
    },
}

enum Command {
    OperatorStatus {
        proof: StatusProof,
    },
    // The action the route names, checked against the action the signed proof carries,
    // so a proof for one operator operation cannot be presented on another route.
    Operator {
        expected: Action,
        proof: ActionProof,
    },
    Tick,
    Worker {
        grant: String,
        request: worker_https::Request,
    },
    Linear {
        body: Vec<u8>,
        signature: String,
        delivery_id: String,
    },
}

fn read(input: impl Read) -> Result<Command, &'static str> {
    let mut buffer = Vec::new();
    input
        .take(MAX_ENVELOPE_BYTES as u64 + 1)
        .read_to_end(&mut buffer)
        .map_err(|_| "could not read stdin")?;
    if buffer.len() > MAX_ENVELOPE_BYTES {
        return Err("stdin envelope is too large");
    }
    let envelope: Envelope =
        serde_json::from_slice(&buffer).map_err(|_| "invalid stdin envelope")?;
    if envelope.version != VERSION {
        return Err("unsupported stdin envelope version");
    }
    match envelope.request {
        Request::OperatorStatus { proof } => {
            if buffer.len() > 4096 {
                return Err("operator status envelope is too large");
            }
            Ok(Command::OperatorStatus { proof })
        }
        Request::OperatorTask { proof } => {
            if buffer.len() > 4096 {
                return Err("operator task envelope is too large");
            }
            Ok(Command::Operator {
                expected: Action::Task,
                proof,
            })
        }
        Request::OperatorSubmit { proof } => {
            if buffer.len() > MAX_OPERATOR_BYTES {
                return Err("operator envelope is too large");
            }
            Ok(Command::Operator {
                expected: Action::Submit,
                proof,
            })
        }
        Request::OperatorReply { proof } => {
            if buffer.len() > MAX_OPERATOR_BYTES {
                return Err("operator envelope is too large");
            }
            Ok(Command::Operator {
                expected: Action::Reply,
                proof,
            })
        }
        Request::OperatorAccept { proof } => {
            if buffer.len() > MAX_OPERATOR_BYTES {
                return Err("operator envelope is too large");
            }
            Ok(Command::Operator {
                expected: Action::Accept,
                proof,
            })
        }
        Request::Tick {} => {
            if buffer.len() > 4096 {
                return Err("tick envelope is too large");
            }
            Ok(Command::Tick)
        }
        Request::Worker { grant, request } => {
            if buffer.len() > 4096 && !matches!(&request, worker_https::Request::Finish { .. }) {
                return Err("worker envelope is too large");
            }
            Ok(Command::Worker { grant, request })
        }
        Request::Linear {
            body_base64,
            signature,
            delivery_id,
        } => {
            if buffer.len() > MAX_LINEAR_ENVELOPE_BYTES {
                return Err("Linear envelope is too large");
            }
            if signature.len() != 64 || !signature.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err("invalid Linear signature header");
            }
            if delivery_id.is_empty()
                || delivery_id.len() > 256
                || delivery_id.trim() != delivery_id
                || !delivery_id.bytes().all(|byte| byte.is_ascii_graphic())
            {
                return Err("invalid Linear delivery id");
            }
            let body = STANDARD
                .decode(body_base64)
                .map_err(|_| "invalid base64 in Linear body")?;
            if body.len() > MAX_BODY_BYTES {
                return Err("Linear body is too large");
            }
            Ok(Command::Linear {
                body,
                signature,
                delivery_id,
            })
        }
    }
}

pub(super) async fn run(args: &ServeArgs) -> Result<(), Box<dyn Error>> {
    let (result, success) = match read(io::stdin().lock()) {
        Err(reason) => (json!({"status": "input_refused", "reason": reason}), false),
        Ok(command) => match execute(args, command).await {
            Ok(outcome) => outcome,
            Err(_) => (json!({"status": "unavailable"}), false),
        },
    };
    let mut result = result;
    result["version"] = json!(VERSION);
    println!("{result}");
    if success {
        Ok(())
    } else {
        Err("the JSON invocation did not finish; see the result status".into())
    }
}

async fn execute(args: &ServeArgs, command: Command) -> Result<(Value, bool), Box<dyn Error>> {
    let config = base_config(args)?.serve();
    let path = settings_path(args, &config);
    // Operator routes authenticate before anything is loaded or created. The identity
    // key is read, never written, and the settings must already exist, so a request with
    // a wrong audience, signature, action or expiry and no configured state leaves no
    // settings, key or store file behind. Reading is also served against existing state
    // only, so a network route cannot create it either.
    match command {
        Command::OperatorStatus { proof } => {
            let Some(owner) = operator::authenticate_status(&config, &proof)? else {
                return Ok(operator::refused("invalid_proof"));
            };
            let owner = owner.to_string();
            let settings = ServeSettings::load_existing(&path)?;
            return operator_status::execute(&config, &settings, &owner, proof.task_id()).await;
        }
        Command::Operator { expected, proof } => {
            if proof.payload().action() != expected {
                return Ok(operator::refused("invalid_proof"));
            }
            let Some(owner) = operator::authenticate_action(&config, &proof)? else {
                return Ok(operator::refused("invalid_proof"));
            };
            let owner = owner.to_string();
            let settings = ServeSettings::load_existing(&path)?;
            return operator::execute_action(&config, &settings, &owner, &proof).await;
        }
        command => {
            let settings = ServeSettings::load_or_create(&path)?;
            let _log = logging::init(&config).ok();
            Ok(match command {
                Command::OperatorStatus { .. } | Command::Operator { .. } => {
                    unreachable!("operator commands handled before initialization")
                }
                Command::Tick => {
                    report(once::tick(&config, &settings, args.listen.as_deref()).await?)
                }
                Command::Worker { grant, request } => {
                    worker_https::execute(&config, &settings, &grant, request).await?
                }
                Command::Linear {
                    body,
                    signature,
                    delivery_id,
                } => {
                    let intake = LinearIntake::open(&config, &settings).await?;
                    match intake.commit(&delivery_id, &signature, &body).await {
                        Ok(IntakeOutcome::Committed { task_id }) => {
                            (json!({"status": "admitted", "task_id": task_id}), true)
                        }
                        Ok(IntakeOutcome::Replayed { task_id }) => {
                            (json!({"status": "duplicate", "task_id": task_id}), true)
                        }
                        Ok(IntakeOutcome::Ignored { reason }) => {
                            (json!({"status": "ignored", "reason": reason}), true)
                        }
                        Err(IntakeRefusal::Unauthorized(_)) => refused("invalid_signature"),
                        Err(IntakeRefusal::Forbidden(_)) => refused("forbidden"),
                        Err(IntakeRefusal::Rejected(_)) => refused("invalid_delivery"),
                        Err(IntakeRefusal::Unavailable(_)) => {
                            (json!({"status": "unavailable"}), false)
                        }
                    }
                }
            })
        }
    }
}

fn refused(reason: &'static str) -> (Value, bool) {
    (json!({"status": "input_refused", "reason": reason}), false)
}

fn report(report: Report) -> (Value, bool) {
    match report {
        Report::Idle => (json!({"status": "idle"}), true),
        Report::Dispatched { task_id } => {
            (json!({"status": "dispatched", "task_id": task_id}), true)
        }
        Report::LocalBusy { .. } | Report::StoreBusy { .. } => {
            (json!({"status": "store_busy"}), false)
        }
        Report::Rested {
            task_id,
            state,
            reason,
        } => {
            let mut result = json!({"status": state, "task_id": task_id});
            if let Some(reason) = reason {
                result["reason"] = json!(reason);
            }
            (result, true)
        }
        Report::Queued { task_id } => (json!({"status": "queued", "task_id": task_id}), true),
        Report::Settled { task_id } => (json!({"status": "settled", "task_id": task_id}), true),
        Report::RecoveryFailed { failed } => {
            (json!({"status": "recovery_failed", "tasks": failed}), false)
        }
        Report::Reconnecting { deferred } => {
            (json!({"status": "reconnecting", "tasks": deferred}), false)
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::task::store::WorkerOutput;

    use super::*;

    #[test]
    fn bounded_single_envelope_distinguishes_tick_and_exact_signed_bytes() {
        let tick = br#"{"version":1,"request":{"type":"tick"}}"#;
        assert!(matches!(read(tick.as_slice()), Ok(Command::Tick)));
        let body = b"{ \"signed\" : true }\n";
        let input = json!({
            "version": 1,
            "request": {
                "type": "linear",
                "body_base64": STANDARD.encode(body),
                "signature": "a".repeat(64),
                "delivery_id": "test-delivery"
            }
        })
        .to_string();
        let Command::Linear {
            body: decoded,
            signature,
            delivery_id,
        } = read(input.as_bytes()).unwrap()
        else {
            panic!("expected Linear admission");
        };
        assert_eq!(decoded, body);
        assert_eq!(signature, "a".repeat(64));
        assert_eq!(delivery_id, "test-delivery");
    }

    #[test]
    fn larger_worker_finish_does_not_expand_other_request_limits() {
        let key = iroh::SecretKey::generate();
        let request = worker_https::Request::Finish {
            worker: "https-fixture".into(),
            id: uuid::Uuid::new_v4(),
            key: key.public(),
            // Parsing is independent of signature authentication, tested at
            // the worker endpoint. Use a structurally valid synthetic signature.
            signature: key.sign(b"not a live grant"),
            completion: Box::new(super::super::worker_turn::Completion {
                task: "task_test".into(),
                output: WorkerOutput::default(),
                capsule_base64: STANDARD.encode(vec![0u8; 1400 * 1024]),
                capsule_zstd: true,
            }),
        };
        let input = json!({"version":1,"request":{"type":"worker","grant":"a".repeat(64),"request":request}}).to_string();
        assert!(input.len() > MAX_LINEAR_ENVELOPE_BYTES);
        assert!(matches!(read(input.as_bytes()), Ok(Command::Worker { .. })));
        let linear = json!({"version":1,"request":{"type":"linear","body_base64":STANDARD.encode(vec![0u8; 1400*1024]),"signature":"a".repeat(64),"delivery_id":"oversized"}}).to_string();
        assert!(matches!(
            read(linear.as_bytes()),
            Err("Linear envelope is too large")
        ));
        let challenge = json!({"version":1,"request":{"type":"worker","grant":"a".repeat(64),"request":{"action":"challenge","worker":"a".repeat(4096),"operation":"register"}}}).to_string();
        assert!(matches!(
            read(challenge.as_bytes()),
            Err("worker envelope is too large")
        ));
    }

    #[test]
    fn malformed_concatenated_and_oversized_input_is_refused() {
        let input = [
            r#"{"version":2,"request":{"type":"tick"}}"#,
            r#"{"version":1,"request":{"type":"tick","unrecognized":true}}"#,
            r#"{"version":1,"request":{"type":"tick"}}{}"#,
        ];
        for item in input {
            assert!(read(item.as_bytes()).is_err(), "{item}");
        }
        let oversized = io::repeat(b'x').take(MAX_ENVELOPE_BYTES as u64 + 1);
        assert!(matches!(
            read(oversized),
            Err("stdin envelope is too large")
        ));
    }

    #[test]
    fn operator_envelopes_carry_their_signed_action() {
        use crate::remote::operator_proof::{ActionProof, Payload, Submit};

        let key = iroh::SecretKey::generate();
        let proof = ActionProof::sign(
            &key,
            key.public(),
            Payload::Submit(Submit {
                project: "fixture".into(),
                intent: "do the thing".into(),
                agent: None,
                delivery_id: "delivery-1".into(),
            }),
            1,
        )
        .unwrap();
        let input =
            json!({"version":1,"request":{"type":"operator_submit","proof":proof}}).to_string();
        match read(input.as_bytes()).unwrap() {
            Command::Operator { expected, proof } => {
                assert_eq!(expected, Action::Submit);
                assert_eq!(proof.payload().action(), Action::Submit);
            }
            _ => panic!("expected an operator command"),
        }
    }

    #[test]
    fn the_v1_status_envelope_keeps_its_own_shape_and_bound() {
        use crate::remote::operator_proof::StatusProof;

        let key = iroh::SecretKey::generate();
        let proof = StatusProof::sign(&key, key.public(), "task-1", 1).unwrap();
        let input =
            json!({"version":1,"request":{"type":"operator_status","proof":proof}}).to_string();
        match read(input.as_bytes()).unwrap() {
            Command::OperatorStatus { proof } => assert_eq!(proof.task_id(), "task-1"),
            _ => panic!("expected a status command"),
        }
        // The v1 status bound stays 4 KiB; a larger status envelope is refused.
        let mut value =
            serde_json::to_value(StatusProof::sign(&key, key.public(), "task-1", 1).unwrap())
                .unwrap();
        value["task_id"] = json!("x".repeat(4096));
        let input =
            json!({"version":1,"request":{"type":"operator_status","proof":value}}).to_string();
        assert!(input.len() > 4096);
        assert!(matches!(
            read(input.as_bytes()),
            Err("operator status envelope is too large")
        ));
    }

    #[test]
    fn an_oversized_operator_envelope_is_refused_before_any_work() {
        use crate::remote::operator_proof::{ActionProof, Payload, Submit};

        let key = iroh::SecretKey::generate();
        let proof = ActionProof::sign(
            &key,
            key.public(),
            Payload::Submit(Submit {
                project: "fixture".into(),
                intent: "x".into(),
                agent: None,
                delivery_id: "delivery-1".into(),
            }),
            1,
        )
        .unwrap();
        // Deserialization does not verify the signature, so the format is well formed
        // while the envelope is deliberately larger than any action may carry.
        let mut value = serde_json::to_value(proof).unwrap();
        value["payload"]["intent"] = json!("x".repeat(MAX_OPERATOR_BYTES));
        let input =
            json!({"version":1,"request":{"type":"operator_submit","proof":value}}).to_string();
        assert!(input.len() > MAX_OPERATOR_BYTES);
        assert!(matches!(
            read(input.as_bytes()),
            Err("operator envelope is too large")
        ));
    }

    #[tokio::test]
    async fn an_unauthenticated_operator_write_creates_no_state() {
        use crate::cli::{OnceArgs, ServeArgs, ServeCommand};
        use crate::remote::InstallationKey;
        use crate::remote::operator_proof::{ActionProof, Payload, Submit};
        use std::time::{SystemTime, UNIX_EPOCH};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let args = ServeArgs {
            config: Some(root.join("serve.toml")),
            listen: None,
            data_dir: Some(root.to_owned()),
            command: Some(ServeCommand::Once(OnceArgs {
                json: true,
                linear_request: None,
                linear_signature: None,
                linear_delivery: None,
            })),
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let key = iroh::SecretKey::generate();
        let proof = ActionProof::sign(
            &key,
            iroh::SecretKey::generate().public(),
            Payload::Submit(Submit {
                project: "fixture".into(),
                intent: "do the thing".into(),
                agent: None,
                delivery_id: "delivery-1".into(),
            }),
            now,
        )
        .unwrap();
        let command = || Command::Operator {
            expected: Action::Submit,
            proof: proof.clone(),
        };
        // No identity key exists, so authentication cannot even be attempted; the
        // invocation errors and nothing is written.
        assert!(execute(&args, command()).await.is_err());
        assert!(!root.join("serve.toml").exists());
        assert!(!root.join("serve").exists());

        // With an identity key but the wrong audience, the proof is refused before the
        // settings are loaded, so still nothing is created.
        InstallationKey::load_or_create(root.join("serve/identity.key")).unwrap();
        assert_eq!(
            execute(&args, command()).await.unwrap(),
            super::operator::refused("invalid_proof")
        );
        assert!(!root.join("serve.toml").exists());
        assert!(!root.join("serve/altitude.db").exists());
    }
}
