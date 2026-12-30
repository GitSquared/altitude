use std::{error::Error, io, path::Path};

use iroh::{EndpointId, SecretKey, Signature};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    config::Config,
    task::{
        TaskState,
        checkpoint::CheckpointRef,
        store::{WorkerAdmission, WorkerProbeScope, WorkerTurnBinding},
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
    Checkpoint,
    CheckpointUpload,
    CheckpointDownload,
    TurnStatus,
    Profile,
    Finish,
    Accept,
    Decline,
}

impl Operation {
    fn tag(self) -> &'static str {
        match self {
            Self::Register => "register",
            Self::Heartbeat => "heartbeat",
            Self::ProbePoll => "probe_poll",
            Self::ProbeFinish => "probe_finish",
            Self::Checkpoint => "checkpoint",
            Self::CheckpointUpload => "checkpoint_upload",
            Self::CheckpointDownload => "checkpoint_download",
            Self::TurnStatus => "turn_status",
            Self::Profile => "profile",
            Self::Finish => "finish",
            Self::Accept => "accept",
            Self::Decline => "decline",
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
    Finish {
        worker: String,
        id: Uuid,
        key: EndpointId,
        signature: Signature,
        completion: Box<super::worker_turn::Completion>,
    },
    Decide {
        worker: String,
        id: Uuid,
        key: EndpointId,
        signature: Signature,
        decision: super::worker_turn::Decision,
    },
    TurnStatusProof {
        worker: String,
        id: Uuid,
        key: EndpointId,
        signature: Signature,
        subject: TurnSubject,
    },
    Profile {
        worker: String,
        id: Uuid,
        key: EndpointId,
        signature: Signature,
        subject: ProfileSubject,
    },
    Transfer {
        worker: String,
        id: Uuid,
        key: EndpointId,
        signature: Signature,
        claim: super::worker_turn::TransferClaim,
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

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TurnSubject {
    task: String,
    claim: Uuid,
    claim_owner: String,
    sandbox: String,
}

impl TurnSubject {
    fn signing_bytes(
        &self,
        id: Uuid,
        audience: EndpointId,
        worker: &str,
        key: EndpointId,
    ) -> Vec<u8> {
        let mut bytes = signing_bytes(id, audience, worker, Operation::TurnStatus, key);
        for value in [
            &self.task,
            &self.claim.to_string(),
            &self.claim_owner,
            &self.sandbox,
        ] {
            bytes.extend_from_slice(&(value.len() as u64).to_le_bytes());
            bytes.extend_from_slice(value.as_bytes());
        }
        bytes
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProfileSubject {
    pub(super) task: String,
    pub(super) turn: String,
}

impl ProfileSubject {
    pub(super) fn signing_bytes(
        &self,
        id: Uuid,
        audience: EndpointId,
        worker: &str,
        key: EndpointId,
    ) -> Vec<u8> {
        let mut bytes = signing_bytes(id, audience, worker, Operation::Profile, key);
        for value in [&self.task, &self.turn] {
            bytes.extend_from_slice(&(value.len() as u64).to_le_bytes());
            bytes.extend_from_slice(value.as_bytes());
        }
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
        Request::Finish { worker, .. } => (worker, Operation::Finish),
        Request::Decide {
            worker, decision, ..
        } => (worker, decision.operation()),
        Request::TurnStatusProof { worker, .. } => (worker, Operation::TurnStatus),
        Request::Profile { worker, .. } => (worker, Operation::Profile),
        Request::Transfer { worker, claim, .. } => (worker, claim.operation()),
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
        Request::Decide {
            id,
            key,
            signature,
            decision,
            ..
        } => {
            if id.is_nil()
                || settings
                    .workers
                    .as_ref()
                    .and_then(|w| w.https_url.as_ref())
                    .is_none()
                || key
                    .verify(
                        &decision.signing_bytes(*id, coordinator, worker, *key)?,
                        signature,
                    )
                    .is_err()
            {
                return Ok(refused());
            }
            let state = TaskState::open(config, settings.store.as_ref()).await?;
            let endpoint = key.to_string();
            if state
                .prove_worker_challenge(&scope, &id.to_string(), &endpoint)
                .await?
                && super::worker_turn::decide(&state, worker, &audience, &endpoint, decision)
                    .await?
            {
                (
                    json!({
                        "status": if decision.accept {"worker_turn_started"} else {"worker_turn_declined"},
                        "turn": decision.turn,
                    }),
                    true,
                )
            } else {
                refused()
            }
        }
        Request::Finish {
            id,
            key,
            signature,
            completion,
            ..
        } => {
            if id.is_nil()
                || settings
                    .workers
                    .as_ref()
                    .and_then(|w| w.https_url.as_ref())
                    .is_none()
                || key
                    .verify(
                        &completion.signing_bytes(*id, coordinator, worker, *key)?,
                        signature,
                    )
                    .is_err()
            {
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
            let stores = super::run::checkpoint_stores(config, settings)?;
            match super::worker_turn::finish(
                settings, &state, worker, &audience, &endpoint, completion, &stores,
            )
            .await?
            {
                Some(turn) => (json!({"status":"worker_recorded","turn":turn}), true),
                None => refused(),
            }
        }
        Request::TurnStatusProof {
            id,
            key,
            signature,
            subject,
            ..
        } => {
            if id.is_nil()
                || subject.claim.is_nil()
                || !valid_name(&subject.task)
                || !valid_name(&subject.claim_owner)
                || !valid_name(&subject.sandbox)
                || key
                    .verify(
                        &subject.signing_bytes(*id, coordinator, worker, *key),
                        signature,
                    )
                    .is_err()
            {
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
            let binding = WorkerTurnBinding {
                task: &subject.task,
                claim: &subject.claim.to_string(),
                claim_owner: &subject.claim_owner,
                coordinator: &audience,
                worker,
                worker_key: &endpoint,
                sandbox: &subject.sandbox,
            };
            if binding.is_current(&state).await? {
                (json!({"status": "worker_turn_current"}), true)
            } else {
                refused()
            }
        }
        Request::Profile {
            id,
            key,
            signature,
            subject,
            ..
        } => {
            if id.is_nil()
                || !valid_name(&subject.task)
                || !valid_name(&subject.turn)
                || settings
                    .workers
                    .as_ref()
                    .and_then(|w| w.https_url.as_ref())
                    .is_none()
                || key
                    .verify(
                        &subject.signing_bytes(*id, coordinator, worker, *key),
                        signature,
                    )
                    .is_err()
            {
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
            match super::worker_turn::profile(
                config, settings, &state, worker, &audience, &endpoint, subject,
            )
            .await?
            {
                Some(super::worker_turn::ProfileReply::Delivered(delivery)) => (
                    json!({"status": "worker_profile", "profile": delivery}),
                    true,
                ),
                Some(super::worker_turn::ProfileReply::Absent) => {
                    (json!({"status": "worker_profile_absent"}), true)
                }
                None => refused(),
            }
        }
        Request::Transfer {
            id,
            key,
            signature,
            claim,
            ..
        } => {
            if id.is_nil()
                || claim.length == 0
                || settings
                    .workers
                    .as_ref()
                    .and_then(|w| w.https_url.as_ref())
                    .is_none()
                || claim
                    .digest
                    .as_deref()
                    .is_some_and(|digest| digest.len() != 64)
                || claim
                    .output_digest
                    .as_deref()
                    .is_some_and(|digest| digest.len() != 64)
                || key
                    .verify(
                        &claim.signing_bytes(*id, coordinator, worker, *key)?,
                        signature,
                    )
                    .is_err()
            {
                return Ok(refused());
            }
            if let Some(maximum) = settings
                .checkpoints
                .as_ref()
                .map(|c| c.max_checkpoint_bytes)
                && claim.length > maximum
            {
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
            let stores = super::run::checkpoint_stores(config, settings)?;
            match super::worker_turn::transfer(
                settings, &state, worker, &audience, &endpoint, claim, &stores,
            )
            .await?
            {
                Some(transfer) => (
                    json!({"status": "worker_transfer", "transfer": transfer}),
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
            if id.is_nil()
                || matches!(
                    operation,
                    Operation::TurnStatus
                        | Operation::Finish
                        | Operation::Accept
                        | Operation::Decline
                )
            {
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
                (Operation::Checkpoint, None) => {
                    let Some(task) = state
                        .in_play()
                        .await?
                        .into_iter()
                        .find(|task| task.facts.sandbox_id.as_deref() == Some(worker))
                    else {
                        return Ok(refused());
                    };
                    let Some(reference) = task.facts.capsule_path.as_deref() else {
                        return Ok(refused());
                    };
                    let stores = super::run::checkpoint_stores(config, settings)?;
                    let Ok(path) = stores.get(&CheckpointRef::parse(reference)).await else {
                        return Ok(refused());
                    };
                    let data = super::worker_turn::read_checkpoint(&path).await?;
                    let (capsule_base64, capsule_zstd) =
                        super::worker_turn::encode_capsule(&data[..]).await?;
                    (
                        json!({
                            "status": "worker_checkpoint",
                            "capsule_base64": capsule_base64,
                            "capsule_zstd": capsule_zstd,
                            "digest": blake3::hash(&data).to_hex().to_string(),
                            "length": data.len(),
                        }),
                        true,
                    )
                }
                (Operation::Register | Operation::Heartbeat, None) => {
                    let pending = state.worker_probe_pending(&probe_scope).await?;
                    let mut reply = json!({"status":"worker_admitted","probe_pending":pending});
                    if matches!(operation, Operation::Register)
                        && settings
                            .workers
                            .as_ref()
                            .and_then(|w| w.https_url.as_ref())
                            .is_some()
                    {
                        let stores = super::run::checkpoint_stores(config, settings)?;
                        if let Some(offer) = super::worker_turn::offer(
                            settings, &state, worker, &audience, &endpoint, &stores,
                        )
                        .await?
                        {
                            reply["offer"] = serde_json::to_value(offer)?;
                        }
                    }
                    (reply, true)
                }
                _ => refused(),
            }
        }
    })
}

#[cfg(test)]
mod tests {

    use super::{Operation, ProbeReceipt, signing_bytes};
    use iroh::{EndpointId, SecretKey};

    use uuid::Uuid;

    #[tokio::test]
    async fn signed_turn_status_requires_current_bound_turn() {
        use super::{Request, TurnSubject, WorkerTurnBinding, execute, mint_grant};
        use crate::{
            config::Config,
            project::Project,
            task::{TaskDraft, TaskHistoryEvent, TaskState},
        };
        let root = tempfile::tempdir().unwrap();
        let config = Config::at(
            root.path().join("config"),
            root.path().join("data"),
            root.path().join("cache"),
        )
        .serve();
        let settings = super::ServeSettings::default();
        let grant = mint_grant(config.data_dir(), "fixture").unwrap();
        let key = SecretKey::generate();
        let worker = "fixture".to_owned();
        let state = TaskState::open(&config, None).await.unwrap();

        let challenge = |operation| {
            execute(
                &config,
                &settings,
                &grant,
                Request::Challenge {
                    worker: worker.clone(),
                    operation,
                },
            )
        };
        let (response, ok) = challenge(Operation::Register).await.unwrap();
        assert!(ok);
        let id = Uuid::parse_str(response["id"].as_str().unwrap()).unwrap();
        let audience: EndpointId = response["coordinator"].as_str().unwrap().parse().unwrap();
        let signature = key.sign(&signing_bytes(
            id,
            audience,
            &worker,
            Operation::Register,
            key.public(),
        ));
        assert!(
            execute(
                &config,
                &settings,
                &grant,
                Request::Prove {
                    worker: worker.clone(),
                    operation: Operation::Register,
                    id,
                    key: key.public(),
                    signature,
                    receipt: None,
                }
            )
            .await
            .unwrap()
            .1
        );

        let task = state
            .create(
                TaskDraft {
                    intent: "scoped turn".into(),
                    project: Project::new("scope"),
                    operator_id: "operator".into(),
                    operator_label: "Operator".into(),
                    host: "fixture".into(),
                    agent_kind: None,
                    agent_conversation_id: None,
                },
                None,
                &[],
            )
            .await
            .unwrap();
        let claim = Uuid::new_v4();
        let subject = TurnSubject {
            task: task.id.clone(),
            claim,
            claim_owner: "invocation".into(),
            sandbox: "sandbox".into(),
        };
        state
            .claim_start(&task.id, &claim.to_string(), &subject.claim_owner)
            .await
            .unwrap()
            .unwrap();
        state
            .append_events(
                &task.id,
                &[TaskHistoryEvent::SandboxProvisioning {
                    sandbox_id: subject.sandbox.clone(),
                }],
            )
            .await
            .unwrap();
        let binding = WorkerTurnBinding {
            task: &task.id,
            claim: &claim.to_string(),
            claim_owner: &subject.claim_owner,
            coordinator: &audience.to_string(),
            worker: &worker,
            worker_key: &key.public().to_string(),
            sandbox: &subject.sandbox,
        };
        let revision = binding.prelaunch_revision(&state).await.unwrap();
        assert!(revision.is_some());
        assert!(binding.accept(&state, revision).await.unwrap());

        for (tamper, replay, expected) in [(true, false, false), (false, true, true)] {
            let (response, accepted) = challenge(Operation::TurnStatus).await.unwrap();
            assert!(accepted);
            let id = Uuid::parse_str(response["id"].as_str().unwrap()).unwrap();
            let signature = key.sign(&subject.signing_bytes(id, audience, &worker, key.public()));
            let check = || {
                execute(
                    &config,
                    &settings,
                    &grant,
                    Request::TurnStatusProof {
                        worker: worker.clone(),
                        id,
                        key: key.public(),
                        signature,
                        subject: TurnSubject {
                            task: subject.task.clone(),
                            claim,
                            claim_owner: subject.claim_owner.clone(),
                            sandbox: if tamper {
                                "other".into()
                            } else {
                                subject.sandbox.clone()
                            },
                        },
                    },
                )
            };
            assert_eq!(check().await.unwrap().1, expected);
            if replay {
                assert!(!check().await.unwrap().1);
            }
        }
    }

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
}
