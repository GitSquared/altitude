use std::error::Error;

use serde_json::{Value, json};

use crate::{
    config::Config,
    remote::{
        HandoverDraft, HandoverRecord, RecordedEvent,
        operator_proof::{Takeover, TakeoverCheckpoint},
    },
    task::{
        TaskState,
        checkpoint::{self, CapsuleCodec, TransferArtifact, TransferDirection},
        store::{HandoffInspection, HandoffStage},
    },
};

use super::{operator::refused, run::checkpoint_stores, settings::ServeSettings};

const MAX_TAKEOVER_RECORD_BYTES: usize = 1024 * 1024;

async fn prepare_checkpoint(
    config: &Config,
    settings: &ServeSettings,
    reference: &str,
) -> Option<TakeoverCheckpoint> {
    let checkpoints = settings.checkpoints.as_ref()?;
    if !checkpoints.out_of_band {
        return None;
    }
    let stores = checkpoint_stores(config, settings).ok()?;
    if !stores.has_blob() {
        return None;
    }
    let (parsed, checksum, provider) = checkpoint::portable_checkpoint_manifest(reference).ok()?;
    if checksum.length == 0 || checksum.length > checkpoints.max_checkpoint_bytes {
        return None;
    }
    if let CapsuleCodec::Zstd = checksum.codec {
        let expanded = checksum.expanded_length?;
        if expanded <= checksum.length || expanded > checkpoints.max_checkpoint_bytes {
            return None;
        }
    }
    let committed = stores.committed(&parsed).await.ok()??;
    if committed.length != checksum.length
        || committed.checksum != provider.value
        || committed.algorithm != provider.algorithm
        || committed.version != checksum.version
    {
        return None;
    }
    let artifact = TransferArtifact {
        length: checksum.length,
        checksum: provider.value,
        algorithm: provider.algorithm,
    };
    let transfer = stores
        .authorize_transfer(
            TransferDirection::Download,
            &parsed,
            &artifact,
            checkpoints.transfer_lifetime_secs,
        )
        .await
        .ok()??;
    Some(TakeoverCheckpoint {
        reference: parsed.to_string(),
        max_expanded_bytes: checkpoints.max_checkpoint_bytes,
        transfer,
    })
}

pub(super) async fn execute(
    config: &Config,
    settings: &ServeSettings,
    owner: &str,
    takeover: &Takeover,
) -> Result<(Value, bool), Box<dyn Error>> {
    let state = TaskState::open(config, settings.store.as_ref()).await?;
    let candidate = match state
        .inspect_handoff(owner, &takeover.task_id, &takeover.transfer_id)
        .await?
    {
        HandoffInspection::Missing | HandoffInspection::Foreign => {
            return Ok((json!({"status": "not_found"}), true));
        }
        HandoffInspection::NotPaused => return Ok(refused("not_paused")),
        HandoffInspection::NoCheckpoint => return Ok(refused("no_portable_checkpoint")),
        HandoffInspection::Conflict => return Ok(refused("conflict")),
        HandoffInspection::Collision => return Ok(refused("transfer_id_in_use")),
        HandoffInspection::Committed => {
            return Ok((
                json!({
                    "status": "takeover_committed",
                    "task_id": takeover.task_id,
                    "transfer_id": takeover.transfer_id,
                    "created": false,
                }),
                true,
            ));
        }
        HandoffInspection::Candidate(candidate) => candidate,
    };
    let Some(checkpoint) = prepare_checkpoint(config, settings, &candidate.checkpoint_path).await
    else {
        return Ok(refused("no_portable_checkpoint"));
    };
    let events = candidate
        .events
        .iter()
        .filter(|(_, event)| !event.is_machine_local())
        .map(|(recorded_at_ms, event)| RecordedEvent {
            recorded_at_ms: *recorded_at_ms,
            event: event.clone(),
        })
        .collect::<Vec<_>>();
    let record = HandoverRecord {
        draft: HandoverDraft {
            intent: candidate.task.facts.intent.clone(),
            project: match candidate.task.project() {
                Some(project) => project.clone(),
                None => return Ok(refused("conflict")),
            },
            agent: candidate.task.agent_kind.unwrap_or_default(),
            agent_conversation_id: candidate.task.facts.agent_conversation_id.clone(),
        },
        events,
    };
    if serde_json::to_vec(&record)?.len() > MAX_TAKEOVER_RECORD_BYTES {
        return Ok(refused("too_large"));
    }
    let created = if candidate.already_staged {
        false
    } else {
        match state
            .stage_handoff(&candidate, owner, &takeover.transfer_id)
            .await?
        {
            HandoffStage::Staged { created } => created,
            HandoffStage::AlreadyStaged => false,
            HandoffStage::Contended => return Ok(refused("conflict")),
            HandoffStage::Collision => return Ok(refused("transfer_id_in_use")),
        }
    };
    Ok((
        json!({
            "status": "task_takeover",
            "task_id": takeover.task_id,
            "transfer_id": takeover.transfer_id,
            "created": created,
            "execution_mode": candidate.task.facts.execution_mode,
            "handover": record,
            "checkpoint": checkpoint,
        }),
        true,
    ))
}
