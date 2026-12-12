use std::{error::Error, io, path::Path};

use iroh::{EndpointId, SecretKey, Signature};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    config::Config,
    task::{
        TaskState,
        store::{WorkerAdmission, WorkerProbeScope},
    },
    vcs::now_ms,
};

use super::{settings::ServeSettings, workers::https_worker_secret};

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Operation {
    Register,
    Heartbeat,
    ProbePoll,
    ProbeFinish,
}

impl Operation {
    fn tag(self) -> &'static str {
        match self {
            Self::Register => "register",
            Self::Heartbeat => "heartbeat",
            Self::ProbePoll => "probe_poll",
            Self::ProbeFinish => "probe_finish",
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Request {
    Challenge {
        worker: String,
        operation: Operation,
    },
    Prove {
        worker: String,
        operation: Operation,
        id: Uuid,
        key: EndpointId,
        signature: Signature,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        receipt: Option<ProbeReceipt>,
    },
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProbeReceipt {
    pub(super) probe_id: Uuid,
    pub(super) delivery_id: Uuid,
    pub(super) present: bool,
}

impl ProbeReceipt {
    pub(super) fn signing_bytes(
        self,
        id: Uuid,
        audience: EndpointId,
        worker: &str,
        key: EndpointId,
    ) -> Vec<u8> {
        let mut bytes = signing_bytes(id, audience, worker, Operation::ProbeFinish, key);
        bytes.push(b'\n');
        bytes.extend(self.probe_id.as_bytes());
        bytes.extend(self.delivery_id.as_bytes());
        bytes.push(u8::from(self.present));
        bytes
    }
}

pub(super) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 96
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

fn grant_for(secret: &str, worker: &str) -> blake3::Hash {
    let key = blake3::derive_key(
        "altitude https worker grant version 1",
        secret.trim().as_bytes(),
    );
    blake3::keyed_hash(&key, worker.as_bytes())
}

fn coordinator_id(secret: &str) -> EndpointId {
    // All invocations backed by the same deployed secret must use the same
    // audience even when their local disks and installation keys differ.
    let key = blake3::derive_key(
        "altitude https coordinator audience version 1",
        secret.trim().as_bytes(),
    );
    SecretKey::from_bytes(&key).public()
}

pub(super) fn mint_grant(data_dir: &Path, worker: &str) -> io::Result<String> {
    if !valid_name(worker) {
        return Err(io::Error::other("invalid worker name"));
    }
    let secret = https_worker_secret(data_dir, true)?;
    Ok(grant_for(&secret, worker).to_hex().to_string())
}

pub(super) fn signing_bytes(
    id: Uuid,
    audience: EndpointId,
    worker: &str,
    operation: Operation,
    key: EndpointId,
) -> Vec<u8> {
    format!(
        "altitude-https-worker:v1\n{}\n{id}\n{audience}\n{key}\n{worker}",
        operation.tag()
    )
    .into_bytes()
}

pub(super) async fn execute(
    config: &Config,
    settings: &ServeSettings,
    grant: &str,
    request: Request,
) -> Result<(Value, bool), Box<dyn Error>> {
    let (worker, operation) = match &request {
        Request::Challenge { worker, operation }
        | Request::Prove {
            worker, operation, ..
        } => (worker, *operation),
    };
    let refused = || (json!({"status": "worker_refused"}), false);
    if !valid_name(worker) || grant.len() != 64 {
        return Ok(refused());
    }
    let Ok(supplied) = blake3::Hash::from_hex(grant) else {
        return Ok(refused());
    };
    let Ok(secret) = https_worker_secret(config.data_dir(), false) else {
        return Ok(refused());
    };
    if supplied != grant_for(&secret, worker) {
        return Ok(refused());
    }

    let coordinator = coordinator_id(&secret);
    let audience = coordinator.to_string();
    let scope = WorkerAdmission {
        worker,
        operation: operation.tag(),
        coordinator: &audience,
        now_ms: now_ms(),
    };
    Ok(match &request {
        Request::Challenge { .. } => {
            let state = TaskState::open(config, settings.store.as_ref()).await?;
            match state.issue_worker_challenge(&scope).await? {
                Some(id) => (
                    json!({"status": "worker_challenge", "id": id, "coordinator": coordinator}),
                    true,
                ),
                None => refused(),
            }
        }
        Request::Prove {
            id,
            key,
            signature,
            receipt,
            ..
        } => {
            if id.is_nil() {
                return Ok(refused());
            }
            let signed = match (operation, receipt) {
                (Operation::ProbeFinish, Some(receipt))
                    if !receipt.probe_id.is_nil() && !receipt.delivery_id.is_nil() =>
                {
                    receipt.signing_bytes(*id, coordinator, worker, *key)
                }
                (Operation::ProbeFinish, _) | (_, Some(_)) => return Ok(refused()),
                (_, None) => signing_bytes(*id, coordinator, worker, operation, *key),
            };
            if key.verify(&signed, signature).is_err() {
                return Ok(refused());
            }
            let state = TaskState::open(config, settings.store.as_ref()).await?;
            let endpoint = key.to_string();
            if !state
                .prove_worker_challenge(&scope, &id.to_string(), &endpoint)
                .await?
            {
                return Ok(refused());
            }
            let probe_scope = WorkerProbeScope {
                worker,
                coordinator: &audience,
                key: &endpoint,
                now: now_ms(),
            };
            match (operation, receipt) {
                (Operation::ProbePoll, None) => {
                    match state.claim_worker_probe(&probe_scope).await? {
                        Some((probe_id, sandbox_id, delivery_id)) => (
                            json!({"status": "worker_probe", "probe_id": probe_id,
                                   "sandbox_id": sandbox_id, "delivery_id": delivery_id}),
                            true,
                        ),
                        None => (json!({"status": "worker_probe_idle"}), true),
                    }
                }
                (Operation::ProbeFinish, Some(receipt)) => {
                    let probe_id = receipt.probe_id.to_string();
                    let delivery_id = receipt.delivery_id.to_string();
                    if state
                        .finish_worker_probe(&probe_scope, &probe_id, &delivery_id, receipt.present)
                        .await?
                    {
                        (
                            json!({"status": "worker_probe_recorded", "receipt": receipt}),
                            true,
                        )
                    } else {
                        refused()
                    }
                }
                (Operation::Register | Operation::Heartbeat, None) => {
                    let pending = state.worker_probe_pending(&probe_scope).await?;
                    (
                        json!({"status": "worker_admitted", "probe_pending": pending}),
                        true,
                    )
                }
                _ => refused(),
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use std::{
        env,
        io::Write,
        path::PathBuf,
        process::{Command, Stdio},
    };

    use super::{Operation, ProbeReceipt, signing_bytes};
    use iroh::{EndpointId, SecretKey};
    use serde_json::{Value, json};
    use uuid::Uuid;

    #[test]
    fn probe_receipt_signature_binds_the_delivery_and_result() {
        let worker_key = SecretKey::generate();
        let key = worker_key.public();
        let audience = SecretKey::generate().public();
        let nonce = Uuid::new_v4();
        let receipt = ProbeReceipt {
            probe_id: Uuid::new_v4(),
            delivery_id: Uuid::new_v4(),
            present: false,
        };
        let signed = |receipt: ProbeReceipt| receipt.signing_bytes(nonce, audience, "fixture", key);
        let signature = worker_key.sign(&signed(receipt));
        assert!(key.verify(&signed(receipt), &signature).is_ok());
        for changed in [
            ProbeReceipt {
                present: true,
                ..receipt
            },
            ProbeReceipt {
                probe_id: Uuid::new_v4(),
                ..receipt
            },
            ProbeReceipt {
                delivery_id: Uuid::new_v4(),
                ..receipt
            },
        ] {
            assert!(key.verify(&signed(changed), &signature).is_err());
        }
        let poll = signing_bytes(nonce, audience, "fixture", Operation::ProbePoll, key);
        assert!(key.verify(&poll, &signature).is_err());
    }

    #[test]
    #[ignore = "requires a separately built native altitude binary"]
    fn native_one_shot_worker_admission_preserves_scope_across_processes() {
        let binary = PathBuf::from(env::var_os("ALTITUDE_WORKER_CLI_PROOF").unwrap());
        assert_eq!(binary.file_name().unwrap(), "altitude");
        let dir = tempfile::tempdir().unwrap();
        let base = || {
            let mut cmd = Command::new(&binary);
            cmd.arg("serve").arg("--data-dir").arg(dir.path());
            cmd
        };
        let request = |grant: &str, body: Value| {
            let mut cli = base()
                .args(["once", "--json"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let envelope = json!({"version": 1, "request": {"type": "worker", "grant": grant, "request": body}});
            cli.stdin
                .take()
                .unwrap()
                .write_all(envelope.to_string().as_bytes())
                .unwrap();
            let output = cli.wait_with_output().unwrap();
            let response = serde_json::from_slice::<Value>(&output.stdout).unwrap_or_else(|e| {
                panic!(
                    "unreadable CLI result: {e}; {}",
                    String::from_utf8_lossy(&output.stderr)
                )
            });
            assert_eq!(response["version"], 1);
            assert!(!String::from_utf8_lossy(&output.stdout).contains(grant));
            (output.status.success(), response)
        };

        let new_token = base()
            .args(["worker-token", "--https", "--name", "fixture"])
            .output()
            .unwrap();
        assert!(new_token.status.success());
        let grant = String::from_utf8(new_token.stdout)
            .unwrap()
            .trim()
            .to_owned();
        assert_eq!(grant.len(), 64);
        let native_token = base()
            .args(["worker-token", "--name", "fixture"])
            .output()
            .unwrap();
        assert!(native_token.status.success());
        let native_token = String::from_utf8(native_token.stdout)
            .unwrap()
            .trim()
            .to_owned();
        assert_ne!(grant, native_token);
        let make_challenge = |worker: &str, operation: &str| json!({"action":"challenge","worker":worker,"operation":operation});
        assert_eq!(
            request(&native_token, make_challenge("fixture", "register")).1["status"],
            "worker_refused"
        );
        assert_eq!(
            request(&grant, make_challenge("other", "register")).1["status"],
            "worker_refused"
        );

        let key = SecretKey::generate();
        let prove = |r: &Value, operation: Operation, tag: &str| {
            let id: Uuid = serde_json::from_value(r["id"].clone()).unwrap();
            let coordinator: EndpointId = serde_json::from_value(r["coordinator"].clone()).unwrap();
            let signature = key.sign(&signing_bytes(
                id,
                coordinator,
                "fixture",
                operation,
                key.public(),
            ));
            json!({"action":"prove","worker":"fixture","operation":tag,"id":id,"key":key.public(),"signature":signature})
        };
        let (success, challenge) = request(&grant, make_challenge("fixture", "register"));
        assert!(success);
        assert_eq!(challenge["status"], "worker_challenge");
        let proof = prove(&challenge, Operation::Register, "register");
        assert_eq!(
            request(&grant, proof.clone()).1["status"],
            "worker_admitted"
        );
        assert_eq!(request(&grant, proof).1["status"], "worker_refused");
        let (success, challenge) = request(&grant, make_challenge("fixture", "heartbeat"));
        assert!(success);
        assert_eq!(
            request(&grant, prove(&challenge, Operation::Heartbeat, "heartbeat")).1["status"],
            "worker_admitted"
        );
    }
}
