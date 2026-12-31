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
use crate::tracker::providers::linear::host::DeliveryAck;

const VERSION: u32 = 1;
const MAX_LINEAR_ENVELOPE_BYTES: usize = 4 * MAX_BODY_BYTES.div_ceil(3) + 4096;
const MAX_ENVELOPE_BYTES: usize = MAX_FINISH_ENVELOPE_BYTES;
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
    OperatorList {
        proof: ActionProof,
    },
    OperatorTask {
        proof: ActionProof,
    },
    OperatorThreads {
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
    OperatorTakeover {
        proof: ActionProof,
    },
    OperatorTakeoverConfirm {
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
        Request::OperatorList { proof } => {
            if buffer.len() > 4096 {
                return Err("operator list envelope is too large");
            }
            Ok(Command::Operator {
                expected: Action::List,
                proof,
            })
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
        Request::OperatorThreads { proof } => {
            if buffer.len() > 4096 {
                return Err("operator threads envelope is too large");
            }
            Ok(Command::Operator {
                expected: Action::Threads,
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
        Request::OperatorTakeover { proof } => {
            if buffer.len() > MAX_OPERATOR_BYTES {
                return Err("operator envelope is too large");
            }
            Ok(Command::Operator {
                expected: Action::Takeover,
                proof,
            })
        }
        Request::OperatorTakeoverConfirm { proof } => {
            if buffer.len() > MAX_OPERATOR_BYTES {
                return Err("operator envelope is too large");
            }
            Ok(Command::Operator {
                expected: Action::TakeoverConfirm,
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
                    let (outcome, retry) =
                        once::tick(&config, &settings, args.listen.as_deref()).await?;
                    let (mut value, success) = report(outcome);
                    // The caller owns the wake: a one-shot never sleeps itself. A
                    // deferred delivery or a refused report says how long to wait
                    // before the next pass, so the queue can schedule it instead of
                    // spinning on an idle tick.
                    if let Some(retry) = retry {
                        value["retry_after_ms"] = json!(retry.as_millis() as u64);
                    }
                    (value, success)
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
                        // A webhook that is not a delegation-create is the resident
                        // tracker's to record: a reply or an issue move is queued in
                        // the durable ledger, and the bounded pass that follows the
                        // wake is what answers it. The intake has already verified
                        // the signature, so this records rather than trusts.
                        Ok(IntakeOutcome::Ignored { reason }) => {
                            match intake.coordinator_tracker(false).await? {
                                Some(tracker) => {
                                    match tracker.accept_delivery(Some(&signature), &body) {
                                        // The delivery is in memory until it is flushed:
                                        // a wake is a separate invocation, so the durable
                                        // ledger has to hold it before this one returns.
                                        DeliveryAck::Recorded { new } => {
                                            match tracker.flush().await {
                                                Ok(()) => (
                                                    json!({
                                                        "status": if new { "recorded" } else { "duplicate" },
                                                        "reason": reason
                                                    }),
                                                    true,
                                                ),
                                                Err(error) => {
                                                    tracing::warn!(%error, "the Linear delivery could not be persisted");
                                                    (json!({"status": "unavailable"}), false)
                                                }
                                            }
                                        }
                                        DeliveryAck::Ignored(tracker_reason) => (
                                            json!({"status": "ignored", "reason": tracker_reason}),
                                            true,
                                        ),
                                        DeliveryAck::Unauthorized => refused("invalid_signature"),
                                        DeliveryAck::Rejected(reason) => {
                                            tracing::warn!(%reason, "the Linear delivery was refused");
                                            refused("invalid_delivery")
                                        }
                                        DeliveryAck::Unavailable(error) => {
                                            tracing::warn!(%error, "the Linear delivery could not be recorded");
                                            (json!({"status": "unavailable"}), false)
                                        }
                                    }
                                }
                                None => (json!({"status": "ignored", "reason": reason}), true),
                            }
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
        Report::Provisioning { task_id } => {
            (json!({"status": "provisioning", "task_id": task_id}), true)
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
        assert!(execute(&args, command()).await.is_err());
        assert!(!root.join("serve.toml").exists());
        assert!(!root.join("serve").exists());

        InstallationKey::load_or_create(root.join("serve/identity.key")).unwrap();
        assert_eq!(
            execute(&args, command()).await.unwrap(),
            super::operator::refused("invalid_proof")
        );
        assert!(!root.join("serve.toml").exists());
        assert!(!root.join("serve/altitude.db").exists());
    }

    // The real tick entry point must return `provisioning` with a retry deadline
    // instead of waiting for a slow provision, and it must have run the idempotent
    // enqueue hook. This is the cold-coordinator deadline contract at the boundary a
    // deployment's adapter reads.
    #[tokio::test]
    async fn a_cold_tick_records_an_async_provision_and_returns_a_retry() {
        use crate::agent::AgentKind;
        use crate::cli::{OnceArgs, ServeArgs, ServeCommand};
        use crate::project::Project;
        use crate::task::{TaskDraft, TaskState};
        use std::fs;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let marker = root.join("enqueued");
        fs::write(
            root.join("serve.toml"),
            format!(
                "listen = \"127.0.0.1:0\"\n[workers]\n\
                 https_url = \"https://coordinator.example/worker\"\n\
                 provision = \"true\"\ndeprovision = \"true\"\n\
                 enqueue = \"touch {}\"\n",
                marker.display()
            ),
        )
        .unwrap();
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
        let config = base_config(&args).unwrap().serve();
        let state = TaskState::open(&config, None).await.unwrap();
        let task = state
            .create(
                TaskDraft {
                    intent: "provision me later".into(),
                    project: Project::new("fixture"),
                    operator_id: "operator".into(),
                    operator_label: "Operator".into(),
                    host: "fixture".into(),
                    agent_kind: Some(AgentKind::Pi),
                    agent_conversation_id: Some("conversation".into()),
                },
                None,
                &[],
            )
            .await
            .unwrap();
        drop(state);

        let (value, success) = execute(&args, Command::Tick).await.unwrap();
        assert!(success);
        assert_eq!(value["status"], "provisioning");
        assert_eq!(value["task_id"], json!(task.id));
        assert!(value["retry_after_ms"].as_u64().unwrap() > 0);
        assert!(marker.exists(), "the enqueue hook did not run");
    }

    #[tokio::test]
    async fn a_cold_tick_refreshes_a_claude_credential_through_the_bounded_hook() {
        use crate::cli::{OnceArgs, ServeArgs, ServeCommand};
        use crate::credentials::freshness;
        use serde_json::json;
        use std::fs;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let profile = root.join("serve/agents/claude/profile");
        fs::create_dir_all(&profile).unwrap();
        let now = freshness::now_ms();
        let sentinel = "sentinel-hook-secret";
        let credential = |expires_at: i64, refresh_until: i64, refresh: &str| {
            json!({
                "claudeAiOauth": {
                    "accessToken": "old-access",
                    "refreshToken": refresh,
                    "expiresAt": expires_at,
                    "refreshTokenExpiresAt": refresh_until,
                }
            })
            .to_string()
        };
        let write = |expires_at: i64, refresh: &str| {
            fs::write(
                profile.join(".credentials.json"),
                credential(expires_at, now + 7_200_000, refresh),
            )
            .unwrap();
        };
        write(now + 60_000, sentinel);
        let marker = root.join("hook-attempts");
        let transient = root.join("transient");
        let terminal = root.join("terminal");
        let fresh = credential(now + 3_600_000, now + 7_200_000, "hook-refresh");
        let hook = root.join("renew-hook.sh");
        fs::write(
            &hook,
            format!(
                "#!/bin/sh\nprintf 'x\\n' >> '{marker}'\n                 if [ -f '{terminal}' ]; then printf '%s' '{sentinel}' >&2; exit 77; fi\n                 if [ -f '{transient}' ]; then printf '%s' '{sentinel}' >&2; exit 75; fi\n                 printf '%s' '{fresh}' > \"$ALTITUDE_CREDENTIAL_PROFILE/.credentials.json\"\n",
                marker = marker.display(),
                terminal = terminal.display(),
                transient = transient.display(),
            ),
        )
        .unwrap();
        fs::write(
            root.join("serve.toml"),
            format!(
                "listen = \"127.0.0.1:0\"\n[workers]\n\
                 https_url = \"https://coordinator.example/worker\"\n\
                 provision = \"true\"\ndeprovision = \"true\"\n\
                 [credentials]\nrenew = \"sh {}\"\n\
                 renew_timeout_secs = 5\n",
                hook.display()
            ),
        )
        .unwrap();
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
        let attempts = || {
            fs::read_to_string(&marker)
                .unwrap_or_default()
                .lines()
                .count()
        };
        let (value, success) = execute(&args, Command::Tick).await.unwrap();
        assert!(success);
        assert_eq!(value["status"], "idle");
        assert!(
            value["retry_after_ms"].as_u64().unwrap() > 0,
            "the renewed credential did not arrange its next wake"
        );
        assert_eq!(attempts(), 1, "the tick did not call the renewal hook once");
        let updated = fs::read_to_string(profile.join(".credentials.json")).unwrap();
        assert!(updated.contains("hook-refresh"));
        assert!(!updated.contains(sentinel));
        let (value, success) = execute(&args, Command::Tick).await.unwrap();
        assert!(success);
        assert_eq!(value["status"], "idle");
        assert_eq!(attempts(), 1, "a second tick refreshed a fresh credential");
        assert!(
            value["retry_after_ms"].as_u64().unwrap() > 0,
            "a not-due credential did not arrange its next wake"
        );

        write(now + 60_000, "transient-secret");
        fs::write(&transient, "1").unwrap();
        let (value, success) = execute(&args, Command::Tick).await.unwrap();
        assert!(success);
        assert!(value["retry_after_ms"].as_u64().unwrap() > 0);
        assert!(!value.to_string().contains(sentinel));
        assert!(
            !fs::read_to_string(profile.join(".credentials.json"))
                .unwrap()
                .contains("hook-refresh")
        );
        let after_transient = attempts();
        let (value, success) = execute(&args, Command::Tick).await.unwrap();
        assert!(success);
        assert!(value["retry_after_ms"].as_u64().unwrap() > 0);
        assert_eq!(
            attempts(),
            after_transient,
            "durable backoff did not survive the cold tick"
        );

        fs::remove_file(&transient).unwrap();
        fs::write(&terminal, "1").unwrap();
        write(now + 60_000, "terminal-secret");
        let (value, success) = execute(&args, Command::Tick).await.unwrap();
        assert!(success);
        assert_eq!(value["status"], "idle");
        assert!(
            value.get("retry_after_ms").is_none(),
            "terminal refusal scheduled a retry"
        );
        let after_terminal = attempts();
        let (value, success) = execute(&args, Command::Tick).await.unwrap();
        assert!(success);
        assert!(value.get("retry_after_ms").is_none());
        assert_eq!(attempts(), after_terminal, "terminal refusal was retried");
    }
}
