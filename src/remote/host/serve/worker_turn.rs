use std::{
    error::Error,
    fs,
    io::{self, Write},
    path::Path,
    time::Duration,
};

use async_compression::{
    Level,
    tokio::{bufread::ZstdDecoder, write::ZstdEncoder},
    zstd::{CParameter, DParameter},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use iroh::EndpointId;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use tokio::fs as tokio_fs;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

use super::{
    once::Report,
    settings::{ServeSettings, WorkersSettings},
    worker::https::endpoint,
    worker_https::{self, Operation, valid_name},
    workers::{MASTER_TICKET_ENV, WORKER_NAME_ENV, WORKER_TOKEN_ENV, run_script},
};
use crate::{
    agent::AgentKind,
    config::Config,
    credentials::renewal::{self, AccessOnlyOutcome},
    task::{
        Task, TaskExecutionMode, TaskHistoryEvent, TaskState,
        checkpoint::{
            CapsuleCodec, CheckpointRef, CheckpointTransfer, Checkpoints, ChecksumAlgorithm,
            ProviderChecksum, TransferArtifact, TransferDirection,
        },
        store::{SettleOutcome, WorkerCheckpointReceipt, WorkerOutput, WorkerTurnBinding},
        tasks_waiting_for_room,
    },
};

const LEGACY_UNCOMPRESSED_WIRE: usize = 900 * 1024;
const MAX_CAPSULE_WIRE: usize = 5 * 1024 * 1024 / 2;
pub(super) const MAX_FINISH_ENVELOPE_BYTES: usize = 4 * MAX_CAPSULE_WIRE.div_ceil(3) + 64 * 1024;
const MAX_CAPSULE_EXPANDED: usize = 16 * 1024 * 1024;
const CAPSULE_WINDOW_LOG: u32 = 23;
const MAX_PROMPT: usize = 24 * 1024;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Offer {
    pub task: String,
    pub project: String,
    pub intent: String,
    pub agent: AgentKind,
    pub conversation: String,
    pub operator: String,
    pub worker: String,
    pub turn: String,
    pub revision: Option<i64>,
    // A continuation carries the operator's words so the worker's turn opens with them,
    // and a handle to the checkpoint the worker must restore before it runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opening: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<CheckpointHandle>,
    // The provider checksum algorithm this deployment's out-of-band store
    // enforces, so the worker computes the exact value the store will validate.
    // Absent means SHA-256, which is the whole existing protocol, so an S3 or
    // inline deployment serializes no new field and an older worker is
    // unaffected; only a non-SHA-256 store (GCS) adds it.
    #[serde(default, skip_serializing_if = "skip_default_algorithm")]
    pub transfer_algorithm: Option<ChecksumAlgorithm>,
    // Opt-in compression permission and the configured byte ceiling for both
    // stored and expanded checkpoint bytes. Absent keeps the raw legacy path,
    // so an uncompressed offer stays byte-identical for older workers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compression: Option<CheckpointCompression>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProfileDelivery {
    pub profile: String,
    pub files: Vec<ProfileDeliveryFile>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProfileDeliveryFile {
    pub path: String,
    // Base64, like the Iroh worker profile frame. Only the provider's main
    // sign-in file, rendered without renewal material, may be present.
    pub contents: String,
}

pub(super) enum ProfileReply {
    Delivered(ProfileDelivery),
    Absent,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CheckpointCompression {
    // Whether the worker may encode a new checkpoint; decode of an existing
    // compressed checkpoint is permitted whenever this is present.
    pub encode: bool,
    pub max_bytes: u64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CheckpointHandle {
    // blake3, hex; empty for legacy S3 out-of-band handles.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub digest: String,
    pub length: u64,
    // The provider-enforced SHA-256 (base64) the worker verifies on an
    // out-of-band fetch. Never user metadata. Exactly one of sha256/md5 is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    // The provider-enforced MD5 (base64) a GCS out-of-band fetch verifies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub md5: Option<String>,
    // True when the worker should fetch the bytes straight from the configured
    // store through a capability instead of the inline bounded path.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub out_of_band: bool,
    // How the stored object is encoded and, for zstd, its uncompressed size.
    #[serde(default, skip_serializing_if = "CapsuleCodec::is_raw")]
    pub codec: CapsuleCodec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expanded_length: Option<u64>,
}
impl Offer {
    fn new(task: &Task, worker: &str, fresh: bool) -> Option<Self> {
        let facts = &task.facts;
        // Fresh work must be a clean start. A task that holds a checkpoint and no sandbox
        // is a continuation: the worker restores that workspace and runs on the operator's
        // opening. A continuation carries only one reply as its opening, so anything else
        // it could not deliver -- more messages, a plain input, a borrowed mode -- is
        // refused rather than silently dropped.
        if fresh {
            let clean = !facts.has_capsule
                && facts.execution_mode == TaskExecutionMode::Autopilot
                && facts.pending_inputs.is_empty()
                && facts.pending_replies.is_empty()
                && facts.opening.is_none()
                && facts.leading_thread.is_none();
            let continuation = facts.has_capsule
                && facts.capsule_path.is_some()
                && facts.execution_mode == TaskExecutionMode::Autopilot
                && facts.pending_inputs.is_empty()
                && facts.pending_replies.len() <= 1;
            if !clean && !continuation {
                return None;
            }
        }
        let continuation = facts.has_capsule && facts.capsule_path.is_some();
        let offer = Self {
            task: task.id.clone(),
            project: facts.project.as_ref()?.id.clone(),
            intent: facts.intent.clone(),
            agent: task.agent_kind?,
            conversation: facts.agent_conversation_id.clone()?,
            operator: facts.operator_id.clone()?,
            worker: worker.into(),
            turn: String::new(),
            revision: None,
            opening: continuation.then(|| facts.opening.clone()).flatten(),
            checkpoint: None,
            transfer_algorithm: None,
            compression: None,
        };
        offer.valid_for(worker).then_some(offer)
    }
    pub(super) fn valid_for(&self, worker: &str) -> bool {
        self.worker == worker
            && valid_name(&self.task)
            && valid_name(&self.conversation)
            && valid_name(&self.project)
            && valid_name(&self.operator)
            && !self.intent.is_empty()
            && self.intent.len() <= MAX_PROMPT
            && self
                .opening
                .as_deref()
                .is_none_or(|opening| opening.len() <= MAX_PROMPT)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Completion {
    pub task: String,
    pub output: WorkerOutput,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub capsule_base64: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub capsule_zstd: bool,
    // Set instead of the inline bytes when the worker moved the checkpoint
    // straight to the configured store. The coordinator validates the store's
    // committed metadata against these, then records only the reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capsule_out_of_band: Option<OutOfBandCapsule>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OutOfBandCapsule {
    pub length: u64,
    // blake3, hex: the object's identity in the event log.
    pub blake3: String,
    // Base64 SHA-256 the provider committed and enforces over the bytes. Exactly
    // one of sha256/md5 is present; the S3 spelling is unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    // Base64 MD5 the GCS provider committed and enforces over the bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub md5: Option<String>,
    // How the stored object is encoded and, for zstd, its uncompressed size.
    #[serde(default, skip_serializing_if = "CapsuleCodec::is_raw")]
    pub codec: CapsuleCodec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expanded_length: Option<u64>,
    pub output_digest: String,
}

impl OutOfBandCapsule {
    /// The one provider checksum this completion names, with its algorithm. It
    /// must be well-formed: a malformed or ambiguous claim is never settled.
    pub(super) fn provider_checksum(&self) -> Option<ProviderChecksum> {
        ProviderChecksum::from_fields(self.sha256.as_deref(), self.md5.as_deref())
    }
}

/// One direction of a checkpoint transfer, signed by the worker so the
/// coordinator can bind the capability to the exact turn and artifact.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TransferClaim {
    pub task: String,
    pub turn: String,
    pub direction: TransferDirection,
    pub length: u64,
    // The provider checksum the transfer is bound to (base64), together with the
    // algorithm that produced it.
    pub checksum: String,
    #[serde(default, skip_serializing_if = "is_sha256")]
    pub algorithm: ChecksumAlgorithm,
    // blake3, hex: the upload's object identity; absent on a download.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_digest: Option<String>,
}

/// A checksum algorithm keeps the S3-only spelling when it is the default, so a
/// claim or capability for the existing path serializes no new field.
fn is_sha256(algorithm: &ChecksumAlgorithm) -> bool {
    matches!(algorithm, ChecksumAlgorithm::Sha256)
}

/// The offer's optional algorithm is only serialized when it is not SHA-256, so
/// an S3 or inline offer is byte-identical to the pre-GCS protocol.
fn skip_default_algorithm(algorithm: &Option<ChecksumAlgorithm>) -> bool {
    algorithm.is_none_or(|algorithm| matches!(algorithm, ChecksumAlgorithm::Sha256))
}

impl TransferClaim {
    pub(super) fn operation(&self) -> super::worker_https::Operation {
        match self.direction {
            TransferDirection::Upload => super::worker_https::Operation::CheckpointUpload,
            TransferDirection::Download => super::worker_https::Operation::CheckpointDownload,
        }
    }

    pub(super) fn signing_bytes(
        &self,
        id: Uuid,
        audience: EndpointId,
        worker: &str,
        key: EndpointId,
    ) -> io::Result<Vec<u8>> {
        let mut bytes = worker_https::signing_bytes(id, audience, worker, self.operation(), key);
        bytes.extend_from_slice(blake3::hash(&serde_json::to_vec(self)?).as_bytes());
        Ok(bytes)
    }
}
impl Completion {
    pub(super) fn signing_bytes(
        &self,
        id: Uuid,
        audience: EndpointId,
        worker: &str,
        key: EndpointId,
    ) -> io::Result<Vec<u8>> {
        let mut bytes = worker_https::signing_bytes(id, audience, worker, Operation::Finish, key);
        bytes.extend_from_slice(blake3::hash(&serde_json::to_vec(self)?).as_bytes());
        Ok(bytes)
    }
}

pub(super) async fn read_checkpoint(path: &Path) -> io::Result<Vec<u8>> {
    let file = tokio_fs::File::open(path).await?;
    let mut raw = Vec::new();
    file.take((MAX_CAPSULE_EXPANDED + 1) as u64)
        .read_to_end(&mut raw)
        .await?;
    if raw.is_empty() || raw.len() > MAX_CAPSULE_EXPANDED {
        return Err(io::Error::other("the checkpoint is oversized or empty"));
    }
    Ok(raw)
}

pub(super) async fn encode_capsule(source: impl AsyncRead + Unpin) -> io::Result<(String, bool)> {
    let mut raw = Vec::new();
    source
        .take((MAX_CAPSULE_EXPANDED + 1) as u64)
        .read_to_end(&mut raw)
        .await?;
    if raw.is_empty() || raw.len() > MAX_CAPSULE_EXPANDED {
        return Err(io::Error::other(
            "the worker retained an oversized or empty checkpoint",
        ));
    }
    if raw.len() <= LEGACY_UNCOMPRESSED_WIRE {
        return Ok((STANDARD.encode(raw), false));
    }
    let mut encoder = ZstdEncoder::with_quality_and_params(
        Vec::new(),
        Level::Default,
        &[
            CParameter::window_log(CAPSULE_WINDOW_LOG),
            CParameter::checksum_flag(true),
        ],
    );
    encoder.write_all(&raw).await?;
    encoder.shutdown().await?;
    let packed = encoder.into_inner();
    if packed.len() > MAX_CAPSULE_WIRE {
        return Err(io::Error::other(
            "compressed worker checkpoint exceeds the HTTPS size limit",
        ));
    }
    Ok((STANDARD.encode(packed), true))
}

pub(super) async fn decode_capsule(encoded: &str, compressed: bool) -> Option<Vec<u8>> {
    if encoded.len() > MAX_CAPSULE_WIRE.div_ceil(3) * 4 {
        return None;
    }
    let wire = STANDARD.decode(encoded).ok()?;
    if wire.is_empty() || wire.len() > MAX_CAPSULE_WIRE {
        return None;
    }
    if !compressed {
        return Some(wire);
    }
    if !wire.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        return None;
    }
    let decoder = ZstdDecoder::with_params(
        wire.as_slice(),
        &[DParameter::window_log_max(CAPSULE_WINDOW_LOG)],
    );
    let mut bounded = decoder.take((MAX_CAPSULE_EXPANDED + 1) as u64);
    let mut raw = Vec::new();
    bounded.read_to_end(&mut raw).await.ok()?;
    let trailing = bounded.into_inner().into_inner();
    (!raw.is_empty() && raw.len() <= MAX_CAPSULE_EXPANDED && trailing.is_empty()).then_some(raw)
}

fn claim_id(name: &str) -> Option<&str> {
    let claim = name.strip_prefix("https-")?;
    let id = Uuid::parse_str(claim).ok()?;
    (!id.is_nil() && id.to_string() == claim).then_some(claim)
}

pub(super) async fn dispatch(
    config: &Config,
    state: &TaskState,
    workers: &WorkersSettings,
    url: &str,
) -> Result<Report, Box<dyn Error>> {
    endpoint(url)?;
    // A worker is only reaped after both its result and release obligation
    // are durable. A retry addresses the same host by its recorded name.
    for task in state.list().await? {
        if let Some(name) = task.facts.releasing_sandbox_id.as_deref() {
            claim_id(name).ok_or("a non-HTTPS sandbox still needs release")?;
            run_script(
                &workers.deprovision,
                &[(WORKER_NAME_ENV.into(), name.into())],
                Duration::from_secs(workers.deprovision_timeout_secs),
            )
            .await?;
            state
                .append_events(
                    &task.id,
                    &[TaskHistoryEvent::SandboxReleased {
                        sandbox_id: name.into(),
                    }],
                )
                .await?;
        }
    }
    let tasks = state.in_play().await?;
    let busy = tasks
        .iter()
        .filter(|t| t.facts.has_sandbox || t.facts.active_start_claim().is_some())
        .count();
    // Recover a failed spawn without ever minting a second grant for the same start.
    let waiting = tasks_waiting_for_room(&tasks);
    let retry = waiting.iter().copied().find(|t| {
        t.facts
            .active_start_claim()
            .is_some_and(|c| claim_id(&c.owner) == Some(c.id.as_str()))
    });
    let (task, name) = if let Some(task) = retry {
        let claim = task.facts.active_start_claim().expect("a held start");
        (task.clone(), claim.owner.clone())
    } else {
        if busy >= workers.ceiling() {
            return Ok(Report::Reconnecting { deferred: busy });
        }
        let id = Uuid::new_v4().to_string();
        let name = format!("https-{id}");
        let Some(task) = waiting.iter().find(|t| {
            t.facts.active_start_claim().is_none()
                && t.facts.launching_sandbox_id.is_none()
                && Offer::new(t, &name, true).is_some()
        }) else {
            if waiting
                .iter()
                .any(|t| t.facts.active_start_claim().is_none())
            {
                return Err(
                    "the queued work needs a continuation or input this HTTPS worker cannot serve"
                        .into(),
                );
            }
            return Ok(if busy > 0 {
                Report::Reconnecting { deferred: busy }
            } else {
                Report::Idle
            });
        };
        let Some(claimed) = state.claim_start(&task.id, &id, &name).await? else {
            return Ok(Report::Idle);
        };
        (claimed, name)
    };
    if task.facts.launching_sandbox_id.is_none() {
        let claim = claim_id(&name).ok_or("invalid worker claim")?;
        if !WorkerTurnBinding::launch(state, &task.id, claim, &name).await? {
            return Ok(Report::Idle);
        }
    } else if task.facts.launching_sandbox_id.as_ref() != Some(&name) {
        return Err("the task's launch changed".into());
    }
    let grant = worker_https::mint_grant(config.data_dir(), &name)?;
    let env = [
        (MASTER_TICKET_ENV.to_owned(), url.to_owned()),
        (WORKER_NAME_ENV.to_owned(), name.clone()),
        (WORKER_TOKEN_ENV.to_owned(), grant),
    ];
    // An opt-in deployment hands the request to its own durable queue and returns;
    // the worker's own authenticated callbacks later drive the turn, so a VM slower
    // than the invocation deadline never holds the cold invocation open or strands
    // the task. A task that has only a request recorded is reported as provisioning,
    // never as an active worker, and a later tick re-runs the idempotent hook.
    if let Some(enqueue) = &workers.enqueue {
        run_script(
            enqueue,
            &env,
            Duration::from_secs(workers.enqueue_timeout_secs),
        )
        .await?;
        return Ok(Report::Provisioning { task_id: task.id });
    }
    run_script(
        &workers.provision,
        &env,
        Duration::from_secs(workers.provision_timeout_secs),
    )
    .await?;
    Ok(Report::Dispatched { task_id: task.id })
}

pub(super) async fn offer(
    settings: &ServeSettings,
    state: &TaskState,
    worker: &str,
    audience: &str,
    key: &str,
    stores: &Checkpoints,
) -> Result<Option<Offer>, Box<dyn Error>> {
    let Some(claim) = claim_id(worker) else {
        return Ok(None);
    };
    let Some(task) = state
        .in_play()
        .await?
        .into_iter()
        .find(|task| task.facts.sandbox_id.as_deref() == Some(worker))
    else {
        return Ok(None);
    };
    let binding = WorkerTurnBinding {
        task: &task.id,
        claim,
        claim_owner: worker,
        coordinator: audience,
        worker,
        worker_key: key,
        sandbox: worker,
    };
    let revision = binding.prelaunch_revision(state).await?;
    let Some(current) = state.get(&task.id).await? else {
        return Ok(None);
    };
    match revision {
        Some(_) if binding.prelaunch_revision(state).await? == revision => {}
        None if binding.is_current(state).await? => {}
        _ => return Ok(None),
    }
    let Some(mut offer) = Offer::new(&current, worker, revision.is_some()) else {
        return Ok(None);
    };
    offer.revision = revision;
    offer.turn = binding.turn_id();
    // The worker computes the exact provider checksum the configured store will
    // enforce, so a capability is never granted for a value the store cannot prove.
    offer.transfer_algorithm = stores.transfer_algorithm();
    let compressed_checkpoint = current
        .facts
        .capsule_path
        .as_deref()
        .map(CheckpointRef::parse)
        .and_then(|reference| reference.checksum().map(|checksum| checksum.codec))
        .is_some_and(|codec| codec == CapsuleCodec::Zstd);
    offer.compression = settings
        .checkpoints
        .as_ref()
        .filter(|checkpoints| checkpoints.out_of_band)
        .filter(|checkpoints| checkpoints.compression || compressed_checkpoint)
        .map(|checkpoints| CheckpointCompression {
            encode: checkpoints.compression,
            max_bytes: checkpoints.max_checkpoint_bytes,
        });
    if current.facts.has_capsule {
        let Some(reference) = current.facts.capsule_path.as_deref() else {
            return Ok(None);
        };
        // The handle is the checkpoint's identity: the worker fetches the bytes under its
        // own grant and refuses anything that does not hash and measure to this.
        let Some(handle) = checkpoint_handle(stores, settings, reference).await? else {
            return Ok(None);
        };
        offer.checkpoint = Some(handle);
    }
    Ok(Some(offer))
}

pub(super) async fn profile(
    config: &Config,
    settings: &ServeSettings,
    state: &TaskState,
    worker: &str,
    audience: &str,
    key: &str,
    subject: &worker_https::ProfileSubject,
) -> Result<Option<ProfileReply>, Box<dyn Error>> {
    let Some(claim) = claim_id(worker) else {
        return Ok(None);
    };
    if !valid_name(&subject.task) || !valid_name(&subject.turn) {
        return Ok(None);
    }
    let binding = WorkerTurnBinding {
        task: &subject.task,
        claim,
        claim_owner: worker,
        coordinator: audience,
        worker,
        worker_key: key,
        sandbox: worker,
    };
    if binding.turn_id() != subject.turn {
        return Ok(None);
    }
    if !binding.is_current(state).await? && binding.prelaunch_revision(state).await?.is_none() {
        return Ok(None);
    }
    let Some(task) = state.get(&subject.task).await? else {
        return Ok(None);
    };
    let bound = task.facts.sandbox_id.as_deref() == Some(worker)
        || task.facts.launching_sandbox_id.as_deref() == Some(worker);
    if !bound {
        return Ok(None);
    }
    let (Some(agent), Some(project), Some(owner)) = (
        task.agent_kind,
        task.project(),
        task.facts.operator_id.as_deref(),
    ) else {
        return Ok(None);
    };
    let profile = project
        .agent_credential
        .clone()
        .unwrap_or_else(|| agent.profile().to_owned());
    let scoped = match config.for_operator(owner) {
        Ok(scoped) => scoped,
        Err(_) => return Ok(None),
    };
    match renewal::access_only_profile(&scoped, settings, &profile).await? {
        AccessOnlyOutcome::Unsupported => Ok(Some(ProfileReply::Absent)),
        AccessOnlyOutcome::Missing => {
            tracing::warn!(%profile, scope = owner, "refused to deliver a missing credential profile");
            Ok(settings
                .credentials
                .is_none()
                .then_some(ProfileReply::Absent))
        }
        AccessOnlyOutcome::Expired => {
            tracing::warn!(%profile, scope = owner, "refused to deliver an expired credential profile");
            Ok(None)
        }
        AccessOnlyOutcome::Revoked => {
            tracing::warn!(%profile, scope = owner, "refused to deliver a revoked credential profile");
            Ok(None)
        }
        AccessOnlyOutcome::Uncertain => {
            tracing::warn!(%profile, scope = owner, "refused to deliver an uncertain credential profile");
            Ok(None)
        }
        AccessOnlyOutcome::Delivered {
            profile,
            file,
            contents,
        } => {
            if contents.len() > renewal::MAX_ACCESS_ONLY_BYTES {
                return Ok(None);
            }
            Ok(Some(ProfileReply::Delivered(ProfileDelivery {
                profile,
                files: vec![ProfileDeliveryFile {
                    path: file,
                    contents: STANDARD.encode(contents.as_bytes()),
                }],
            })))
        }
    }
}

async fn checkpoint_handle(
    stores: &Checkpoints,
    settings: &ServeSettings,
    reference: &str,
) -> Result<Option<CheckpointHandle>, Box<dyn Error>> {
    let reference = CheckpointRef::parse(reference);
    let out_of_band = settings
        .checkpoints
        .as_ref()
        .is_some_and(|checkpoints| checkpoints.out_of_band);
    let lifetime_secs = settings
        .checkpoints
        .as_ref()
        .map(|checkpoints| checkpoints.transfer_lifetime_secs)
        .unwrap_or(0);
    // The durable record is the expected value. A fresh read can only confirm it;
    // it never becomes the thing a restore trusts.
    if let Some(checksum) = reference.checksum() {
        if let Some(provider) = checksum.provider_checksum() {
            // Out of band: the provider's committed metadata must still match the
            // durable checksum and generation, and a capability must be issuable.
            // There is no inline fallback, because an inline restore would trust a
            // fresh read.
            if !out_of_band {
                return Ok(None);
            }
            let (codec, expanded_length) = match checksum.codec {
                CapsuleCodec::Raw => {
                    if checksum.expanded_length.is_some() {
                        return Ok(None);
                    }
                    (CapsuleCodec::Raw, None)
                }
                CapsuleCodec::Zstd => {
                    let Some(expanded) = checksum.expanded_length else {
                        return Ok(None);
                    };
                    if expanded <= checksum.length || expanded > max_checkpoint_bytes(settings) {
                        return Ok(None);
                    }
                    (CapsuleCodec::Zstd, Some(expanded))
                }
            };
            if checksum.length == 0 || checksum.length > max_checkpoint_bytes(settings) {
                return Ok(None);
            }
            let committed = match stores.committed(&reference).await {
                Ok(Some(committed)) => committed,
                Ok(None) => return Ok(None),
                Err(error) => {
                    tracing::warn!(%error, "a durable checkpoint's provider metadata could not be read");
                    return Ok(None);
                }
            };
            if committed.length != checksum.length
                || committed.checksum != provider.value
                || committed.algorithm != provider.algorithm
                || committed.version != checksum.version
            {
                return Ok(None);
            }
            let artifact = TransferArtifact {
                length: checksum.length,
                checksum: provider.value.clone(),
                algorithm: provider.algorithm,
            };
            if stores
                .authorize_transfer(
                    TransferDirection::Download,
                    &reference,
                    &artifact,
                    lifetime_secs,
                )
                .await
                .ok()
                .flatten()
                .is_none()
            {
                return Ok(None);
            }
            let (sha256, md5) = match provider.algorithm {
                ChecksumAlgorithm::Sha256 => (Some(provider.value), None),
                ChecksumAlgorithm::Md5 => (None, Some(provider.value)),
            };
            // GCS carries the durable blake3 so a restore checks the bytes end
            // to end; an S3 out-of-band handle keeps its legacy empty digest for
            // uncompressed references, and carries it for compressed ones.
            let digest = match provider.algorithm {
                ChecksumAlgorithm::Md5 => checksum.blake3.clone(),
                ChecksumAlgorithm::Sha256 if codec == CapsuleCodec::Zstd => checksum.blake3.clone(),
                ChecksumAlgorithm::Sha256 => String::new(),
            };
            return Ok(Some(CheckpointHandle {
                digest,
                length: checksum.length,
                sha256,
                md5,
                out_of_band: true,
                codec,
                expanded_length,
            }));
        }
        // Inline: the durable blake3 is what the worker verifies its restored
        // bytes against, not a hash this offer computed. An inline checkpoint is
        // always raw; a compressed manifest here is refused rather than guessed.
        if checksum.codec != CapsuleCodec::Raw || checksum.expanded_length.is_some() {
            return Ok(None);
        }
        return Ok(Some(CheckpointHandle {
            digest: checksum.blake3.clone(),
            length: checksum.length,
            sha256: None,
            md5: None,
            out_of_band: false,
            codec: CapsuleCodec::Raw,
            expanded_length: None,
        }));
    }
    // A record written before the checksum existed: read it and take its hash.
    let path = match stores.get(&reference).await {
        Ok(path) => path,
        Err(error) => {
            tracing::warn!(%error, %reference, "a checkpoint could not be read for an offer");
            return Ok(None);
        }
    };
    let data = read_checkpoint(&path).await?;
    Ok(Some(CheckpointHandle {
        digest: blake3::hash(&data).to_hex().to_string(),
        length: data.len() as u64,
        sha256: None,
        md5: None,
        out_of_band: false,
        codec: CapsuleCodec::Raw,
        expanded_length: None,
    }))
}

pub(super) async fn decide(
    state: &TaskState,
    worker: &str,
    audience: &str,
    key: &str,
    decision: &Decision,
) -> Result<bool, Box<dyn Error>> {
    let Some(claim) = claim_id(worker) else {
        return Ok(false);
    };
    let binding = WorkerTurnBinding {
        task: &decision.task,
        claim,
        claim_owner: worker,
        coordinator: audience,
        worker,
        worker_key: key,
        sandbox: worker,
    };
    if !valid_name(&decision.task) || binding.turn_id() != decision.turn {
        return Ok(false);
    }
    Ok(if decision.accept {
        binding.accept(state, decision.revision).await?
    } else if let Some(revision) = decision.revision {
        binding.decline(state, revision).await?
    } else {
        false
    })
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Decision {
    pub task: String,
    pub turn: String,
    pub revision: Option<i64>,
    pub accept: bool,
}

impl Decision {
    pub(super) fn operation(&self) -> Operation {
        if self.accept {
            Operation::Accept
        } else {
            Operation::Decline
        }
    }
    pub(super) fn signing_bytes(
        &self,
        id: Uuid,
        audience: EndpointId,
        worker: &str,
        key: EndpointId,
    ) -> io::Result<Vec<u8>> {
        let mut bytes = worker_https::signing_bytes(id, audience, worker, self.operation(), key);
        bytes.extend_from_slice(blake3::hash(&serde_json::to_vec(self)?).as_bytes());
        Ok(bytes)
    }
}

pub(super) async fn finish(
    settings: &ServeSettings,
    state: &TaskState,
    worker: &str,
    audience: &str,
    key: &str,
    completion: &Completion,
    stores: &Checkpoints,
) -> Result<Option<String>, Box<dyn Error>> {
    let Some(claim) = claim_id(worker) else {
        return Ok(None);
    };
    if completion.output.usage.cost_usd_micros < 0
        || !valid_name(&completion.task)
        || completion.output.questions.len() > 16
        || serde_json::to_vec(&completion.output)?.len() > 32 * 1024
    {
        return Ok(None);
    }
    let inline = !completion.capsule_base64.is_empty();
    if inline == completion.capsule_out_of_band.is_some() {
        return Ok(None);
    }
    // An out-of-band completion is only a deployment that explicitly enabled it.
    if completion.capsule_out_of_band.is_some()
        && !settings
            .checkpoints
            .as_ref()
            .is_some_and(|checkpoints| checkpoints.out_of_band)
    {
        return Ok(None);
    }
    let binding = WorkerTurnBinding {
        task: &completion.task,
        claim,
        claim_owner: worker,
        coordinator: audience,
        worker,
        worker_key: key,
        sandbox: worker,
    };
    let output_digest = blake3::hash(&serde_json::to_vec(&completion.output)?);
    let (receipt, inline_data) = if let Some(out_of_band) = &completion.capsule_out_of_band {
        let Some(digest) = blake3::Hash::from_hex(&out_of_band.blake3).ok() else {
            return Ok(None);
        };
        // The provider checksum must name exactly one well-formed algorithm; a
        // malformed, missing or ambiguous one is never settled.
        if out_of_band.provider_checksum().is_none() {
            return Ok(None);
        }
        if out_of_band.length == 0
            || out_of_band.output_digest != output_digest.to_hex().to_string()
            || out_of_band.length > max_checkpoint_bytes(settings)
        {
            return Ok(None);
        }
        match out_of_band.codec {
            CapsuleCodec::Raw => {
                if out_of_band.expanded_length.is_some() {
                    return Ok(None);
                }
            }
            CapsuleCodec::Zstd => {
                let Some(expanded) = out_of_band.expanded_length else {
                    return Ok(None);
                };
                if expanded <= out_of_band.length || expanded > max_checkpoint_bytes(settings) {
                    return Ok(None);
                }
            }
        }
        (
            WorkerCheckpointReceipt {
                digest,
                length: out_of_band.length,
                output_digest,
                codec: out_of_band.codec,
                expanded_length: out_of_band.expanded_length,
            },
            None,
        )
    } else {
        let Some(data) = decode_capsule(&completion.capsule_base64, completion.capsule_zstd).await
        else {
            return Ok(None);
        };
        (
            WorkerCheckpointReceipt {
                digest: blake3::hash(&data),
                length: data.len() as u64,
                output_digest,
                codec: CapsuleCodec::Raw,
                expanded_length: None,
            },
            Some(data),
        )
    };
    let recorded_provider = completion
        .capsule_out_of_band
        .as_ref()
        .and_then(|out_of_band| out_of_band.provider_checksum());
    if binding
        .checkpoint_committed(state, &receipt, recorded_provider.as_ref())
        .await?
    {
        return Ok(Some(binding.turn_id()));
    }
    // An exact replay of a committed compressed checkpoint is acknowledged
    // above even when compression was switched off; only a new compressed commit
    // needs the opt-in.
    if receipt.codec == CapsuleCodec::Zstd && !compression_enabled(settings) {
        return Ok(None);
    }
    if !binding.is_current(state).await? {
        return Ok(None);
    }
    let outcome = match &completion.capsule_out_of_band {
        Some(out_of_band) => {
            let Some(provider) = out_of_band.provider_checksum() else {
                return Ok(None);
            };
            let turn = binding.turn_id();
            let reference = stores.reference_for(&binding.checkpoint_key(&turn, &receipt))?;
            // The provider's own provider-enforced checksum is the proof the
            // bytes are there; a worker's word, or its user metadata, is not.
            let Some(committed) = stores.committed(&reference).await? else {
                return Ok(None);
            };
            if committed.length != out_of_band.length
                || committed.checksum != provider.value
                || committed.algorithm != provider.algorithm
            {
                return Ok(None);
            }
            // Record exactly what the provider reported, with the generation the
            // coordinator just read, so a later cold boot pins the same object.
            let provider = ProviderChecksum {
                algorithm: committed.algorithm,
                value: committed.checksum,
            };
            binding
                .commit_out_of_band(
                    state,
                    &reference,
                    &receipt,
                    &provider,
                    committed.version,
                    &completion.output,
                )
                .await
                .map_err(io::Error::other)?
        }
        None => {
            let Some(data) = inline_data else {
                return Ok(None);
            };
            fs::create_dir_all(stores.staging_dir())?;
            let mut staged = NamedTempFile::new_in(stores.staging_dir())?;
            staged.write_all(&data)?;
            binding
                .stage_and_commit(state, stores, staged, &receipt, &completion.output)
                .await
                .map_err(io::Error::other)?
        }
    };
    Ok(matches!(
        outcome,
        SettleOutcome::Settled | SettleOutcome::AlreadySettled
    )
    .then(|| binding.turn_id()))
}

fn max_checkpoint_bytes(settings: &ServeSettings) -> u64 {
    settings
        .checkpoints
        .as_ref()
        .map(|checkpoints| checkpoints.max_checkpoint_bytes)
        .unwrap_or(u64::MAX)
}

fn compression_enabled(settings: &ServeSettings) -> bool {
    settings
        .checkpoints
        .as_ref()
        .is_some_and(|checkpoints| checkpoints.out_of_band && checkpoints.compression)
}

pub(super) async fn transfer(
    settings: &ServeSettings,
    state: &TaskState,
    worker: &str,
    audience: &str,
    key: &str,
    claim: &TransferClaim,
    stores: &Checkpoints,
) -> Result<Option<CheckpointTransfer>, Box<dyn Error>> {
    let Some(claim_id) = claim_id(worker) else {
        return Ok(None);
    };
    if !valid_name(&claim.task)
        || claim.length == 0
        || claim.length > max_checkpoint_bytes(settings)
    {
        return Ok(None);
    }
    let binding = WorkerTurnBinding {
        task: &claim.task,
        claim: claim_id,
        claim_owner: worker,
        coordinator: audience,
        worker,
        worker_key: key,
        sandbox: worker,
    };
    if binding.turn_id() != claim.turn {
        return Ok(None);
    }
    // An upload happens while the turn runs; a restore happens before the
    // worker accepts it, so a valid pre-launch revision is enough to grant a
    // download. Neither is a foreign caller choosing an object.
    let authorized = binding.is_current(state).await?
        || (matches!(claim.direction, TransferDirection::Download)
            && binding.prelaunch_revision(state).await?.is_some());
    if !authorized {
        return Ok(None);
    }
    // Without a configured blob store a worker falls back to the bounded inline
    // path rather than failing the turn.
    if !stores.has_blob() {
        return Ok(None);
    }
    // The claim's checksum must be well-formed for the algorithm it names, and
    // that algorithm must be the one the configured store enforces.
    if !claim.algorithm.accepts(&claim.checksum)
        || stores.transfer_algorithm() != Some(claim.algorithm)
    {
        return Ok(None);
    }
    let lifetime_secs = settings
        .checkpoints
        .as_ref()
        .map(|checkpoints| checkpoints.transfer_lifetime_secs)
        .unwrap_or(0);
    match claim.direction {
        TransferDirection::Upload => {
            let (Some(digest), Some(output_digest)) =
                (claim.digest.as_deref(), claim.output_digest.as_deref())
            else {
                return Ok(None);
            };
            let (Ok(digest), Ok(output_digest)) = (
                blake3::Hash::from_hex(digest),
                blake3::Hash::from_hex(output_digest),
            ) else {
                return Ok(None);
            };
            let receipt = WorkerCheckpointReceipt {
                digest,
                length: claim.length,
                output_digest,
                codec: CapsuleCodec::Raw,
                expanded_length: None,
            };
            let turn = binding.turn_id();
            let reference = stores.reference_for(&binding.checkpoint_key(&turn, &receipt))?;
            let artifact = TransferArtifact {
                length: claim.length,
                checksum: claim.checksum.clone(),
                algorithm: claim.algorithm,
            };
            Ok(stores
                .authorize_transfer(
                    TransferDirection::Upload,
                    &reference,
                    &artifact,
                    lifetime_secs,
                )
                .await?)
        }
        TransferDirection::Download => {
            // The coordinator resolves the object from the task's own recorded
            // checkpoint, never from the caller.
            let Some(task) = state.in_play().await?.into_iter().find(|task| {
                task.id == claim.task && task.facts.sandbox_id.as_deref() == Some(worker)
            }) else {
                return Ok(None);
            };
            let Some(reference) = task.facts.capsule_path.as_deref() else {
                return Ok(None);
            };
            let reference = CheckpointRef::parse(reference);
            // The capability is signed for the durable manifest, never for the
            // caller's numbers: a download claim whose size or provider checksum
            // differs is refused rather than granted a capability for another
            // object.
            let Some(durable) = reference.checksum().cloned() else {
                return Ok(None);
            };
            let Some(provider) = durable.provider_checksum() else {
                return Ok(None);
            };
            if claim.length != durable.length
                || claim.checksum != provider.value
                || claim.algorithm != provider.algorithm
            {
                return Ok(None);
            }
            let artifact = TransferArtifact {
                length: durable.length,
                checksum: provider.value,
                algorithm: provider.algorithm,
            };
            Ok(stores
                .authorize_transfer(
                    TransferDirection::Download,
                    &reference,
                    &artifact,
                    lifetime_secs,
                )
                .await?)
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        project::Project,
        task::{TaskDraft, TaskExecutionStatus},
    };

    use super::*;

    // An S3 or inline offer must stay byte-identical to the pre-GCS protocol, so
    // an older worker's `deny_unknown_fields` still accepts it; only a GCS offer
    // names its algorithm.
    #[test]
    fn an_offer_only_names_a_non_default_algorithm() {
        let offer = Offer {
            task: "task".into(),
            project: "project".into(),
            intent: "intent".into(),
            agent: AgentKind::Pi,
            conversation: "conversation".into(),
            operator: "operator".into(),
            worker: "worker".into(),
            turn: "turn".into(),
            revision: None,
            opening: None,
            checkpoint: None,
            transfer_algorithm: Some(ChecksumAlgorithm::Sha256),
            compression: None,
        };
        assert!(
            serde_json::to_value(&offer)
                .unwrap()
                .get("transfer_algorithm")
                .is_none()
        );
        let mut gcs = offer;
        gcs.transfer_algorithm = Some(ChecksumAlgorithm::Md5);
        assert_eq!(
            serde_json::to_value(&gcs).unwrap()["transfer_algorithm"],
            "md5"
        );
    }
    #[tokio::test]
    async fn checkpoint_transport_handles_realistic_mixed_content_above_old_wire_cap() {
        let mut state = 0x1234_5678u32;
        let mut raw = Vec::with_capacity(5 * 1024 * 1024);
        for _ in 0..(1400 * 1024) {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            raw.push(state as u8);
        }
        raw.resize(5 * 1024 * 1024, b'x');
        let (encoded, compressed) = encode_capsule(&raw[..]).await.unwrap();
        assert!(compressed);
        let packed = STANDARD.decode(&encoded).unwrap();
        assert!(packed.len() > LEGACY_UNCOMPRESSED_WIRE);
        assert!(packed.len() <= MAX_CAPSULE_WIRE);
        assert!(encoded.len() + 32 * 1024 < MAX_FINISH_ENVELOPE_BYTES);
        assert_eq!(decode_capsule(&encoded, compressed).await.unwrap(), raw);
        assert!(
            decode_capsule(&STANDARD.encode(vec![0; MAX_CAPSULE_WIRE + 1]), false)
                .await
                .is_none()
        );
        const { assert!(MAX_FINISH_ENVELOPE_BYTES < 4_500_000) };
    }

    #[tokio::test]
    async fn a_lost_offer_or_acceptance_does_not_spend_a_second_start() {
        let temp = tempfile::tempdir().unwrap();
        let config = Config::at(
            temp.path().join("config"),
            temp.path().join("data"),
            temp.path().join("cache"),
        );
        let state = TaskState::open(&config, None).await.unwrap();
        let restarted = TaskState::open(&config, None).await.unwrap();
        let task = state
            .create(
                TaskDraft {
                    intent: "check the workspace".into(),
                    project: Project::new("fixture"),
                    operator_id: "fixture-operator".into(),
                    operator_label: "Operator".into(),
                    host: "test".into(),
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
        let stores =
            super::super::run::checkpoint_stores(&config, &ServeSettings::default()).unwrap();
        let first = offer(
            &ServeSettings::default(),
            &state,
            &worker,
            "audience",
            "key",
            &stores,
        )
        .await
        .unwrap()
        .unwrap();
        let retry = offer(
            &ServeSettings::default(),
            &restarted,
            &worker,
            "audience",
            "key",
            &stores,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(first.revision, retry.revision);
        assert_eq!(first.turn, retry.turn);
        assert!(first.revision.is_some());
        assert_eq!(
            state
                .get(&task.id)
                .await
                .unwrap()
                .unwrap()
                .facts
                .execution_status,
            TaskExecutionStatus::Pending
        );
        let mut decision = Decision {
            task: retry.task,
            turn: retry.turn,
            revision: retry.revision,
            accept: true,
        };
        assert!(
            decide(&state, &worker, "audience", "key", &decision)
                .await
                .unwrap()
        );
        let redelivery = offer(
            &ServeSettings::default(),
            &restarted,
            &worker,
            "audience",
            "key",
            &stores,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(redelivery.turn, decision.turn);
        assert_eq!(redelivery.revision, None);
        assert!(
            decide(&restarted, &worker, "audience", "key", &decision)
                .await
                .unwrap()
        );
        assert!(
            !decide(&restarted, &worker, "audience", "wrong-key", &decision)
                .await
                .unwrap()
        );
        decision.accept = false;
        assert!(
            !decide(&restarted, &worker, "audience", "key", &decision)
                .await
                .unwrap()
        );
        let events = restarted.events(&task.id).await.unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|(_, event)| matches!(event, TaskHistoryEvent::TurnStarted { .. }))
                .count(),
            1
        );
        assert!(
            state
                .get(&task.id)
                .await
                .unwrap()
                .unwrap()
                .facts
                .has_sandbox
        );
        let archive = vec![b'x'; 2_963_456];
        let (capsule_base64, capsule_zstd) = encode_capsule(&archive[..]).await.unwrap();
        assert!(capsule_zstd);
        let completion = Completion {
            task: task.id.clone(),
            output: WorkerOutput::default(),
            capsule_base64,
            capsule_zstd,
            capsule_out_of_band: None,
        };
        let settings = ServeSettings::default();
        assert_eq!(
            finish(
                &settings,
                &state,
                &worker,
                "audience",
                "key",
                &completion,
                &stores,
            )
            .await
            .unwrap(),
            Some(decision.turn.clone())
        );
        drop(restarted);
        drop(state);
        let reopened = TaskState::open(&config, None).await.unwrap();
        let recovered = reopened.get(&task.id).await.unwrap().unwrap();
        assert_eq!(
            fs::read(recovered.facts.capsule_path.unwrap()).unwrap(),
            archive
        );
        let events = reopened.events(&task.id).await.unwrap().len();
        assert_eq!(
            finish(
                &settings,
                &reopened,
                &worker,
                "audience",
                "key",
                &completion,
                &stores,
            )
            .await
            .unwrap(),
            Some(decision.turn)
        );
        assert_eq!(reopened.events(&task.id).await.unwrap().len(), events);
    }

    // The contract is a delayed provision, not a log line: the hook records the exact
    // worker name, grant and endpoint and loses its first acknowledgement; a cold tick
    // retries with the same values as one logical request; the delayed consumer then
    // starts the worker through the authenticated native request boundary; the turn
    // completes and releases once; and a stale delivery after completion cannot start
    // a second turn.
    #[tokio::test]
    async fn a_delayed_async_provision_resumes_through_the_authenticated_worker_boundary() {
        use crate::task::{ThreadKind, store::WorkerQuestion};
        use iroh::SecretKey;

        let root = tempfile::tempdir().unwrap();
        let config = Config::at(
            root.path().join("config"),
            root.path().join("data"),
            root.path().join("cache"),
        );
        let (record, marker) = (root.path().join("requests"), root.path().join("acked"));
        let script = root.path().join("enqueue.sh");
        fs::write(
            &script,
            format!(
                "printf '%s %s %s\\n' \"$ALTITUDE_WORKER_NAME\" \"$ALTITUDE_WORKER_TOKEN\" \
                 \"$ALTITUDE_MASTER_TICKET\" >> '{record}'\n\
                 if test -e '{marker}'; then exit 0; fi\n\
                 touch '{marker}'\n\
                 exit 1\n",
                record = record.display(),
                marker = marker.display(),
            ),
        )
        .unwrap();
        let (provisioned, deprovisioned) = (
            root.path().join("provisioned"),
            root.path().join("deprovisioned"),
        );
        let workers = WorkersSettings {
            https_url: Some("https://coordinator.example/worker".into()),
            provision: format!("printf 'provision\\n' >> '{}'", provisioned.display()),
            deprovision: format!("printf 'deprovision\\n' >> '{}'", deprovisioned.display()),
            max: 2,
            provision_timeout_secs: 5,
            deprovision_timeout_secs: 5,
            enqueue: Some(format!("sh {}", script.display())),
            enqueue_timeout_secs: 5,
        };
        let settings = ServeSettings {
            workers: Some(workers.clone()),
            ..ServeSettings::default()
        };
        let url = workers.https_url.clone().unwrap();
        let state = TaskState::open(&config, None).await.unwrap();
        let task = state
            .create(
                TaskDraft {
                    intent: "run one turn".into(),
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

        // The first tick records the exact request but loses the acknowledgement, so
        // the durable claim is left with no active worker and the tick reports it.
        assert!(dispatch(&config, &state, &workers, &url).await.is_err());
        let first = fs::read_to_string(&record).unwrap();
        let (name, grant, ticket) = request_line(&first);
        let launched = state.get(&task.id).await.unwrap().unwrap().facts;
        assert_eq!(
            launched.launching_sandbox_id.as_deref(),
            Some(name.as_str())
        );
        assert!(!launched.has_sandbox);
        assert_eq!(turn_starts(&state, &task.id).await, 0);

        // A cold tick retries the idempotent hook with the exact same values: two
        // attempts, one logical request, one worker name.
        let cold = TaskState::open(&config, None).await.unwrap();
        assert!(matches!(
            dispatch(&config, &cold, &workers, &url).await.unwrap(),
            Report::Provisioning { .. }
        ));
        let written = fs::read_to_string(&record).unwrap();
        let attempts: Vec<&str> = written.lines().collect();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0], attempts[1]);
        assert_eq!(
            request_line(&written),
            (name.clone(), grant.clone(), ticket.clone())
        );
        assert!(
            !provisioned.exists(),
            "the slow provision ran inside the invocation"
        );

        // The delayed consumer starts the mock worker and presents the grant the
        // recorded request carried, all through the authenticated request boundary.
        let worker_key = SecretKey::generate();
        let (id, audience) =
            challenge(&config, &settings, &grant, &name, Operation::Register).await;
        let signature = worker_key.sign(&worker_https::signing_bytes(
            id,
            audience,
            &name,
            Operation::Register,
            worker_key.public(),
        ));
        let (admitted, accepted) = https(
            &config,
            &settings,
            &grant,
            worker_https::Request::Prove {
                worker: name.clone(),
                operation: Operation::Register,
                id,
                key: worker_key.public(),
                signature,
                receipt: None,
            },
        )
        .await;
        assert!(accepted);
        let offer: Offer = serde_json::from_value(admitted["offer"].clone()).unwrap();
        assert_eq!(offer.worker, name);
        assert!(offer.revision.is_some());

        let (id, _) = challenge(&config, &settings, &grant, &name, Operation::Accept).await;
        let accepted_decision = Decision {
            task: offer.task.clone(),
            turn: offer.turn.clone(),
            revision: offer.revision,
            accept: true,
        };
        let signature = worker_key.sign(
            &accepted_decision
                .signing_bytes(id, audience, &name, worker_key.public())
                .unwrap(),
        );
        let (started, accepted) = https(
            &config,
            &settings,
            &grant,
            worker_https::Request::Decide {
                worker: name.clone(),
                id,
                key: worker_key.public(),
                signature,
                decision: accepted_decision,
            },
        )
        .await;
        assert!(accepted);
        assert_eq!(started["status"], "worker_turn_started");
        assert_eq!(turn_starts(&cold, &task.id).await, 1);

        let (id, _) = challenge(&config, &settings, &grant, &name, Operation::Finish).await;
        let completion = Completion {
            task: offer.task.clone(),
            output: WorkerOutput {
                questions: vec![WorkerQuestion {
                    kind: ThreadKind::BlockingQuestion,
                    title: "Which way?".into(),
                    body: "Tell me which way to go.".into(),
                }],
                ..WorkerOutput::default()
            },
            capsule_base64: STANDARD.encode(b"the worker's checkpoint"),
            capsule_zstd: false,
            capsule_out_of_band: None,
        };
        let signature = worker_key.sign(
            &completion
                .signing_bytes(id, audience, &name, worker_key.public())
                .unwrap(),
        );
        let (finished, accepted) = https(
            &config,
            &settings,
            &grant,
            worker_https::Request::Finish {
                worker: name.clone(),
                id,
                key: worker_key.public(),
                signature,
                completion: Box::new(completion),
            },
        )
        .await;
        assert!(accepted);
        assert_eq!(finished["status"], "worker_recorded");
        let settled = cold.get(&task.id).await.unwrap().unwrap().facts;
        assert!(!settled.has_sandbox && settled.has_capsule);
        assert_eq!(settled.releasing_sandbox_id.as_deref(), Some(name.as_str()));
        assert_eq!(turn_starts(&cold, &task.id).await, 1);
        assert_eq!(turn_ends(&cold, &task.id).await, 1);

        // A delivery that arrives after completion cannot start a second turn: a new
        // registration is admitted but offered nothing, and a stale acceptance is
        // refused.
        let (id, _) = challenge(&config, &settings, &grant, &name, Operation::Register).await;
        let signature = worker_key.sign(&worker_https::signing_bytes(
            id,
            audience,
            &name,
            Operation::Register,
            worker_key.public(),
        ));
        let (stale, accepted) = https(
            &config,
            &settings,
            &grant,
            worker_https::Request::Prove {
                worker: name.clone(),
                operation: Operation::Register,
                id,
                key: worker_key.public(),
                signature,
                receipt: None,
            },
        )
        .await;
        assert!(accepted);
        assert!(
            stale.get("offer").is_none(),
            "a finished worker was offered a second turn"
        );
        let (id, _) = challenge(&config, &settings, &grant, &name, Operation::Accept).await;
        let stale_decision = Decision {
            task: offer.task.clone(),
            turn: offer.turn.clone(),
            revision: None,
            accept: true,
        };
        let signature = worker_key.sign(
            &stale_decision
                .signing_bytes(id, audience, &name, worker_key.public())
                .unwrap(),
        );
        let (_, accepted) = https(
            &config,
            &settings,
            &grant,
            worker_https::Request::Decide {
                worker: name.clone(),
                id,
                key: worker_key.public(),
                signature,
                decision: stale_decision,
            },
        )
        .await;
        assert!(!accepted, "a stale acceptance started a second turn");
        assert_eq!(turn_starts(&cold, &task.id).await, 1);

        // Verified cleanup: the next tick runs the release hook once and records the
        // sandbox released, discharging the durable obligation.
        dispatch(&config, &cold, &workers, &url).await.unwrap();
        assert_eq!(fs::read_to_string(&deprovisioned).unwrap(), "deprovision\n");
        assert_eq!(
            cold.get(&task.id)
                .await
                .unwrap()
                .unwrap()
                .facts
                .releasing_sandbox_id,
            None
        );
        assert!(cold.events(&task.id).await.unwrap().iter().any(
            |(_, event)| matches!(event, TaskHistoryEvent::SandboxReleased { sandbox_id } if sandbox_id == &name)
        ));
        // Once released, a late registration is admitted and still offered nothing.
        let (id, _) = challenge(&config, &settings, &grant, &name, Operation::Register).await;
        let signature = worker_key.sign(&worker_https::signing_bytes(
            id,
            audience,
            &name,
            Operation::Register,
            worker_key.public(),
        ));
        let (released, _) = https(
            &config,
            &settings,
            &grant,
            worker_https::Request::Prove {
                worker: name.clone(),
                operation: Operation::Register,
                id,
                key: worker_key.public(),
                signature,
                receipt: None,
            },
        )
        .await;
        assert!(released.get("offer").is_none());
        assert_eq!(turn_starts(&cold, &task.id).await, 1);
        assert_eq!(turn_ends(&cold, &task.id).await, 1);

        // A task stopped (removed) while its worker was delayed is a request the
        // store no longer names: the late worker is admitted and offered nothing.
        let stopped = cold
            .create(
                TaskDraft {
                    intent: "stop before the worker arrives".into(),
                    project: Project::new("fixture"),
                    operator_id: "operator".into(),
                    operator_label: "Operator".into(),
                    host: "fixture".into(),
                    agent_kind: Some(AgentKind::Pi),
                    agent_conversation_id: Some("stopped-conversation".into()),
                },
                None,
                &[],
            )
            .await
            .unwrap();
        assert!(matches!(
            dispatch(&config, &cold, &workers, &url).await.unwrap(),
            Report::Provisioning { .. }
        ));
        let written = fs::read_to_string(&record).unwrap();
        let mut stopped_parts = written.lines().last().unwrap().split(' ');
        let stopped_name = stopped_parts.next().unwrap().to_owned();
        let stopped_grant = stopped_parts.next().unwrap().to_owned();
        cold.remove(&stopped.id).await.unwrap();
        let (id, _) = challenge(
            &config,
            &settings,
            &stopped_grant,
            &stopped_name,
            Operation::Register,
        )
        .await;
        let signature = worker_key.sign(&worker_https::signing_bytes(
            id,
            audience,
            &stopped_name,
            Operation::Register,
            worker_key.public(),
        ));
        let (delivered, accepted) = https(
            &config,
            &settings,
            &stopped_grant,
            worker_https::Request::Prove {
                worker: stopped_name.clone(),
                operation: Operation::Register,
                id,
                key: worker_key.public(),
                signature,
                receipt: None,
            },
        )
        .await;
        assert!(accepted);
        assert!(
            delivered.get("offer").is_none(),
            "a stopped task was offered a worker"
        );
    }

    #[tokio::test]
    async fn renewed_access_only_claude_profile_is_delivered_only_to_the_bound_turn() {
        use crate::credentials::{
            freshness,
            renewal::{self, RenewalOutcome},
        };
        use crate::remote::host::serve::settings::CredentialSettings;
        use iroh::SecretKey;
        use std::fs;

        let root = tempfile::tempdir().unwrap();
        let config = Config::at(
            root.path().join("config"),
            root.path().join("data"),
            root.path().join("cache"),
        )
        .serve();
        let operator = SecretKey::generate().public().to_string();
        let profile_dir = config
            .for_operator(&operator)
            .unwrap()
            .profile_dir("agents/claude");
        fs::create_dir_all(&profile_dir).unwrap();
        let now = freshness::now_ms();
        let credential = |expires_at: i64, refresh_until: i64, access: &str, refresh: &str| {
            serde_json::json!({
                "claudeAiOauth": {
                    "accessToken": access,
                    "refreshToken": refresh,
                    "expiresAt": expires_at,
                    "refreshTokenExpiresAt": refresh_until,
                    "scopes": ["user:inference"],
                }
            })
            .to_string()
        };
        fs::write(
            profile_dir.join(".credentials.json"),
            credential(
                now + 60_000,
                now + 7_200_000,
                "old-access-token",
                "old-refresh-secret",
            ),
        )
        .unwrap();
        fs::write(
            profile_dir.join(".claude.json"),
            r#"{"unrelated":"unrelated-profile-secret"}"#,
        )
        .unwrap();
        fs::write(profile_dir.join("unrelated.txt"), "unrelated-file-secret").unwrap();
        let rotated_file = root.path().join("rotated.json");
        fs::write(
            &rotated_file,
            credential(
                now + 3_600_000,
                now + 7_200_000,
                "renewed-access-token",
                "renewed-refresh-secret",
            ),
        )
        .unwrap();
        let hook = root.path().join("rotate.sh");
        fs::write(
            &hook,
            format!(
                "#!/bin/sh\ncat '{}' > \"$ALTITUDE_CREDENTIAL_PROFILE/.credentials.json\"\nprintf '%s' 'renewed-refresh-secret' >&2\n",
                rotated_file.display()
            ),
        )
        .unwrap();
        let settings = ServeSettings {
            workers: Some(WorkersSettings {
                https_url: Some("https://coordinator.example/worker".into()),
                provision: "true".into(),
                deprovision: "true".into(),
                max: 2,
                provision_timeout_secs: 5,
                deprovision_timeout_secs: 5,
                enqueue: None,
                enqueue_timeout_secs: 30,
            }),
            credentials: Some(CredentialSettings {
                renew: Some(format!("sh {}", hook.display())),
                renew_timeout_secs: 5,
                pass_timeout_secs: 10,
            }),
            ..ServeSettings::default()
        };
        let pass = renewal::run_once(&config, &settings).await.unwrap();
        assert!(pass.outcomes.iter().any(|(profile, outcome)| {
            profile == "agents/claude" && matches!(outcome, RenewalOutcome::Renewed { .. })
        }));

        // A distinct cold coordinator instance reads the rotated durable profile
        // (the coordinator keeps the refresh token; workers never receive it).
        let cold = Config::at(
            root.path().join("config"),
            root.path().join("data"),
            root.path().join("cache"),
        )
        .serve();
        assert!(
            fs::read_to_string(profile_dir.join(".credentials.json"))
                .unwrap()
                .contains("renewed-refresh-secret")
        );
        let state = TaskState::open(&cold, None).await.unwrap();
        let mut project = Project::new("fixture");
        project.agent = Some(AgentKind::Claude);
        let task = state
            .create(
                TaskDraft {
                    intent: "run one claude turn".into(),
                    project,
                    operator_id: operator.clone(),
                    operator_label: "Operator".into(),
                    host: "fixture".into(),
                    agent_kind: Some(AgentKind::Claude),
                    agent_conversation_id: Some("conversation".into()),
                },
                None,
                &[],
            )
            .await
            .unwrap();
        let claim = Uuid::new_v4().to_string();
        let worker = format!("https-{claim}");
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
        let grant = worker_https::mint_grant(cold.data_dir(), &worker).unwrap();
        let worker_key = SecretKey::generate();
        let (id, audience) =
            challenge(&cold, &settings, &grant, &worker, Operation::Register).await;
        let signature = worker_key.sign(&worker_https::signing_bytes(
            id,
            audience,
            &worker,
            Operation::Register,
            worker_key.public(),
        ));
        let (admitted, accepted) = https(
            &cold,
            &settings,
            &grant,
            worker_https::Request::Prove {
                worker: worker.clone(),
                operation: Operation::Register,
                id,
                key: worker_key.public(),
                signature,
                receipt: None,
            },
        )
        .await;
        assert!(accepted);
        let offer: Offer = serde_json::from_value(admitted["offer"].clone()).unwrap();
        assert_eq!(offer.agent, AgentKind::Claude);
        assert!(!admitted.to_string().contains("renewed-access-token"));
        assert!(!admitted.to_string().contains("renewed-refresh-secret"));

        let subject = worker_https::ProfileSubject {
            task: offer.task.clone(),
            turn: offer.turn.clone(),
        };
        let (value, accepted) = profile_request(
            &cold,
            &settings,
            &grant,
            &worker,
            &worker_key,
            subject.clone(),
        )
        .await;
        assert!(accepted);
        assert_eq!(value["status"], "worker_profile");
        let delivery: ProfileDelivery = serde_json::from_value(value["profile"].clone()).unwrap();
        assert_eq!(delivery.profile, "agents/claude");
        assert_eq!(delivery.files.len(), 1);
        assert_eq!(delivery.files[0].path, ".credentials.json");
        let decoded = STANDARD.decode(&delivery.files[0].contents).unwrap();
        let delivered = String::from_utf8(decoded).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&delivered).unwrap();
        assert_eq!(
            parsed["claudeAiOauth"]["accessToken"],
            "renewed-access-token"
        );
        assert!(parsed["claudeAiOauth"].get("refreshToken").is_none());
        assert!(
            parsed["claudeAiOauth"]
                .get("refreshTokenExpiresAt")
                .is_none()
        );
        for secret in [
            "old-access-token",
            "old-refresh-secret",
            "renewed-refresh-secret",
            "unrelated-profile-secret",
            "unrelated-file-secret",
        ] {
            assert!(!value.to_string().contains(secret));
            assert!(!delivered.contains(secret));
        }
        let worker_secret = fs::read_to_string(cold.data_dir().join("workers.secret")).unwrap();
        assert!(!value.to_string().contains(worker_secret.trim()));
        let history = serde_json::to_string(&state.events(&offer.task).await.unwrap()).unwrap();
        assert!(!history.contains("renewed-access-token"));
        assert!(!history.contains("renewed-refresh-token"));
        assert!(!history.contains("renewed-refresh-secret"));

        // A wrong turn, a foreign worker and a wrong key are refused.
        let (wrong_turn, accepted) = profile_request(
            &cold,
            &settings,
            &grant,
            &worker,
            &worker_key,
            worker_https::ProfileSubject {
                task: offer.task.clone(),
                turn: "worker-wrong".into(),
            },
        )
        .await;
        assert!(!accepted);
        assert_eq!(wrong_turn["status"], "worker_refused");

        let other_worker = format!("https-{}", Uuid::new_v4());
        let other_grant = worker_https::mint_grant(cold.data_dir(), &other_worker).unwrap();
        let other_key = SecretKey::generate();
        let (id, audience) = challenge(
            &cold,
            &settings,
            &other_grant,
            &other_worker,
            Operation::Register,
        )
        .await;
        let signature = other_key.sign(&worker_https::signing_bytes(
            id,
            audience,
            &other_worker,
            Operation::Register,
            other_key.public(),
        ));
        let (_, accepted) = https(
            &cold,
            &settings,
            &other_grant,
            worker_https::Request::Prove {
                worker: other_worker.clone(),
                operation: Operation::Register,
                id,
                key: other_key.public(),
                signature,
                receipt: None,
            },
        )
        .await;
        assert!(accepted);
        let (other_preflight, accepted) = profile_request(
            &cold,
            &settings,
            &other_grant,
            &other_worker,
            &other_key,
            subject.clone(),
        )
        .await;
        assert!(!accepted);
        assert_eq!(other_preflight["status"], "worker_refused");

        let (id, audience) = challenge(&cold, &settings, &grant, &worker, Operation::Profile).await;
        let wrong_key = SecretKey::generate();
        let signature =
            wrong_key.sign(&subject.signing_bytes(id, audience, &worker, wrong_key.public()));
        let (_, accepted) = https(
            &cold,
            &settings,
            &grant,
            worker_https::Request::Profile {
                worker: worker.clone(),
                id,
                key: wrong_key.public(),
                signature,
                subject: subject.clone(),
            },
        )
        .await;
        assert!(!accepted);

        // A fresh challenge works as an idempotent retry while the bound turn is
        // live, but replaying the exact signed challenge is refused.
        let (id, audience) = challenge(&cold, &settings, &grant, &worker, Operation::Profile).await;
        let signature =
            worker_key.sign(&subject.signing_bytes(id, audience, &worker, worker_key.public()));
        let request = worker_https::Request::Profile {
            worker: worker.clone(),
            id,
            key: worker_key.public(),
            signature,
            subject: subject.clone(),
        };
        let encoded = serde_json::to_value(&request).unwrap();
        let (_, accepted) = https(&cold, &settings, &grant, request).await;
        assert!(accepted);
        let replay: worker_https::Request = serde_json::from_value(encoded).unwrap();
        let (replayed, accepted) = https(&cold, &settings, &grant, replay).await;
        assert!(!accepted);
        assert_eq!(replayed["status"], "worker_refused");

        // The turn's bindings are accepted and then settled; replaying or asking
        // again after settlement cannot fetch a credential for an old turn.
        let (id, audience) = challenge(&cold, &settings, &grant, &worker, Operation::Accept).await;
        let decision = Decision {
            task: offer.task.clone(),
            turn: offer.turn.clone(),
            revision: offer.revision,
            accept: true,
        };
        let signature = worker_key.sign(
            &decision
                .signing_bytes(id, audience, &worker, worker_key.public())
                .unwrap(),
        );
        let (started, accepted) = https(
            &cold,
            &settings,
            &grant,
            worker_https::Request::Decide {
                worker: worker.clone(),
                id,
                key: worker_key.public(),
                signature,
                decision,
            },
        )
        .await;
        assert!(accepted);
        assert_eq!(started["status"], "worker_turn_started");
        let (_, accepted) = profile_request(
            &cold,
            &settings,
            &grant,
            &worker,
            &worker_key,
            subject.clone(),
        )
        .await;
        assert!(accepted, "the current bound turn lost its profile on retry");

        let (id, audience) = challenge(&cold, &settings, &grant, &worker, Operation::Finish).await;
        let completion = Completion {
            task: offer.task.clone(),
            output: WorkerOutput::default(),
            capsule_base64: STANDARD.encode(b"the worker's checkpoint"),
            capsule_zstd: false,
            capsule_out_of_band: None,
        };
        let signature = worker_key.sign(
            &completion
                .signing_bytes(id, audience, &worker, worker_key.public())
                .unwrap(),
        );
        let (finished, accepted) = https(
            &cold,
            &settings,
            &grant,
            worker_https::Request::Finish {
                worker: worker.clone(),
                id,
                key: worker_key.public(),
                signature,
                completion: Box::new(completion),
            },
        )
        .await;
        assert!(accepted);
        assert_eq!(finished["status"], "worker_recorded");
        let (_, accepted) =
            profile_request(&cold, &settings, &grant, &worker, &worker_key, subject).await;
        assert!(
            !accepted,
            "a settled turn could still fetch its coordinator profile"
        );
    }

    #[tokio::test]
    async fn profile_delivery_refuses_missing_coordinator_auth_and_preserves_deployment_profiles() {
        use crate::credentials::freshness;
        use crate::remote::host::serve::settings::CredentialSettings;
        use iroh::SecretKey;
        use std::fs;

        let root = tempfile::tempdir().unwrap();
        let config = Config::at(
            root.path().join("config"),
            root.path().join("data"),
            root.path().join("cache"),
        )
        .serve();
        let worker_key = SecretKey::generate();
        let operator = worker_key.public().to_string();
        let now = freshness::now_ms();
        let profile_dir = config
            .for_operator(&operator)
            .unwrap()
            .profile_dir("agents/claude");
        fs::create_dir_all(&profile_dir).unwrap();
        fs::write(
            profile_dir.join(".credentials.json"),
            serde_json::json!({
                "claudeAiOauth": {
                    "accessToken": "expired-access",
                    "refreshToken": "expired-refresh",
                    "expiresAt": now - 60_000,
                    "refreshTokenExpiresAt": now + 60_000,
                }
            })
            .to_string(),
        )
        .unwrap();
        let settings = ServeSettings {
            workers: Some(WorkersSettings {
                https_url: Some("https://coordinator.example/worker".into()),
                provision: "true".into(),
                deprovision: "true".into(),
                max: 2,
                provision_timeout_secs: 5,
                deprovision_timeout_secs: 5,
                enqueue: None,
                enqueue_timeout_secs: 30,
            }),
            credentials: Some(CredentialSettings {
                renew: Some("true".into()),
                renew_timeout_secs: 5,
                pass_timeout_secs: 10,
            }),
            ..ServeSettings::default()
        };
        let state = TaskState::open(&config, None).await.unwrap();
        let mut project = Project::new("fixture");
        project.agent = Some(AgentKind::Claude);
        let task = state
            .create(
                TaskDraft {
                    intent: "run one claude turn".into(),
                    project,
                    operator_id: operator.clone(),
                    operator_label: "Operator".into(),
                    host: "fixture".into(),
                    agent_kind: Some(AgentKind::Claude),
                    agent_conversation_id: Some("conversation".into()),
                },
                None,
                &[],
            )
            .await
            .unwrap();
        let claim = Uuid::new_v4().to_string();
        let worker = format!("https-{claim}");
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
        let grant = worker_https::mint_grant(config.data_dir(), &worker).unwrap();
        let (id, audience) =
            challenge(&config, &settings, &grant, &worker, Operation::Register).await;
        let signature = worker_key.sign(&worker_https::signing_bytes(
            id,
            audience,
            &worker,
            Operation::Register,
            worker_key.public(),
        ));
        let (admitted, accepted) = https(
            &config,
            &settings,
            &grant,
            worker_https::Request::Prove {
                worker: worker.clone(),
                operation: Operation::Register,
                id,
                key: worker_key.public(),
                signature,
                receipt: None,
            },
        )
        .await;
        assert!(accepted);
        let offer: Offer = serde_json::from_value(admitted["offer"].clone()).unwrap();
        let subject = worker_https::ProfileSubject {
            task: offer.task.clone(),
            turn: offer.turn.clone(),
        };
        let (expired, accepted) = profile_request(
            &config,
            &settings,
            &grant,
            &worker,
            &worker_key,
            subject.clone(),
        )
        .await;
        assert!(!accepted, "an expired sign-in was delivered");
        assert_eq!(expired["status"], "worker_refused");

        fs::remove_file(profile_dir.join(".credentials.json")).unwrap();
        let (missing, accepted) = profile_request(
            &config,
            &settings,
            &grant,
            &worker,
            &worker_key,
            subject.clone(),
        )
        .await;
        assert!(
            !accepted,
            "coordinator renewal configured but its sign-in is missing"
        );
        assert_eq!(missing["status"], "worker_refused");

        // Without coordinator renewal configured, a missing coordinator profile
        // leaves the deployment-owned/worker-provided profile authoritative.
        let mut deployment_owned = settings.clone();
        deployment_owned.credentials = None;
        let (absent, accepted) = profile_request(
            &config,
            &deployment_owned,
            &grant,
            &worker,
            &worker_key,
            subject,
        )
        .await;
        assert!(accepted);
        assert_eq!(absent["status"], "worker_profile_absent");
    }

    async fn profile_request(
        config: &Config,
        settings: &ServeSettings,
        grant: &str,
        worker: &str,
        key: &iroh::SecretKey,
        subject: worker_https::ProfileSubject,
    ) -> (serde_json::Value, bool) {
        let (id, audience) = challenge(config, settings, grant, worker, Operation::Profile).await;
        let signature = key.sign(&subject.signing_bytes(id, audience, worker, key.public()));
        https(
            config,
            settings,
            grant,
            worker_https::Request::Profile {
                worker: worker.to_owned(),
                id,
                key: key.public(),
                signature,
                subject,
            },
        )
        .await
    }

    async fn https(
        config: &Config,
        settings: &ServeSettings,
        grant: &str,
        request: worker_https::Request,
    ) -> (serde_json::Value, bool) {
        worker_https::execute(config, settings, grant, request)
            .await
            .unwrap()
    }

    async fn challenge(
        config: &Config,
        settings: &ServeSettings,
        grant: &str,
        worker: &str,
        operation: Operation,
    ) -> (Uuid, iroh::EndpointId) {
        let (value, accepted) = https(
            config,
            settings,
            grant,
            worker_https::Request::Challenge {
                worker: worker.to_owned(),
                operation,
            },
        )
        .await;
        assert!(accepted);
        (
            Uuid::parse_str(value["id"].as_str().unwrap()).unwrap(),
            value["coordinator"].as_str().unwrap().parse().unwrap(),
        )
    }

    fn request_line(written: &str) -> (String, String, String) {
        let line = written.lines().next().expect("a recorded request");
        let mut parts = line.split(' ');
        (
            parts.next().unwrap().to_owned(),
            parts.next().unwrap().to_owned(),
            parts.next().unwrap().to_owned(),
        )
    }

    async fn turn_starts(state: &TaskState, task: &str) -> usize {
        state
            .events(task)
            .await
            .unwrap()
            .iter()
            .filter(|(_, event)| matches!(event, TaskHistoryEvent::TurnStarted { .. }))
            .count()
    }

    async fn turn_ends(state: &TaskState, task: &str) -> usize {
        state
            .events(task)
            .await
            .unwrap()
            .iter()
            .filter(|(_, event)| matches!(event, TaskHistoryEvent::TurnEnded { .. }))
            .count()
    }
}
