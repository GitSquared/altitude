use std::{
    error::Error,
    fs,
    io::{self, Write},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use iroh::EndpointId;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use uuid::Uuid;

use super::{
    once::Report,
    run::checkpoint_stores,
    settings::{ServeSettings, WorkersSettings},
    worker::https::endpoint,
    worker_https::{self, Operation, valid_name},
    workers::{MASTER_TICKET_ENV, WORKER_NAME_ENV, WORKER_TOKEN_ENV, run_script},
};
use crate::{
    agent::AgentKind,
    config::Config,
    task::{
        Task, TaskExecutionMode, TaskHistoryEvent, TaskState,
        store::{SettleOutcome, WorkerCheckpointReceipt, WorkerOutput, WorkerTurnBinding},
        tasks_waiting_for_room,
    },
};

pub(super) const MAX_CAPSULE: usize = 900 * 1024;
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
}
impl Offer {
    fn new(task: &Task, worker: &str, fresh: bool) -> Option<Self> {
        let facts = &task.facts;
        if fresh
            && (facts.has_capsule
                || facts.execution_mode != TaskExecutionMode::Autopilot
                || !facts.pending_inputs.is_empty()
                || !facts.pending_replies.is_empty()
                || facts.opening.is_some()
                || facts.leading_thread.is_some())
        {
            return None;
        }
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
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Completion {
    pub task: String,
    pub output: WorkerOutput,
    pub capsule_base64: String,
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
    run_script(
        &workers.provision,
        &[
            (MASTER_TICKET_ENV.into(), url.into()),
            (WORKER_NAME_ENV.into(), name),
            (WORKER_TOKEN_ENV.into(), grant),
        ],
        Duration::from_secs(workers.provision_timeout_secs),
    )
    .await?;
    Ok(Report::Dispatched { task_id: task.id })
}

pub(super) async fn offer(
    state: &TaskState,
    worker: &str,
    audience: &str,
    key: &str,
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
    Ok(Some(offer))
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
    config: &Config,
    settings: &ServeSettings,
    state: &TaskState,
    worker: &str,
    audience: &str,
    key: &str,
    completion: &Completion,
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
    let binding = WorkerTurnBinding {
        task: &completion.task,
        claim,
        claim_owner: worker,
        coordinator: audience,
        worker,
        worker_key: key,
        sandbox: worker,
    };
    let Ok(data) = STANDARD.decode(&completion.capsule_base64) else {
        return Ok(None);
    };
    if data.is_empty() || data.len() > MAX_CAPSULE {
        return Ok(None);
    }
    let receipt = WorkerCheckpointReceipt {
        digest: blake3::hash(&data),
        length: data.len() as u64,
        output_digest: blake3::hash(&serde_json::to_vec(&completion.output)?),
    };
    if binding.checkpoint_committed(state, &receipt).await? {
        return Ok(Some(binding.turn_id()));
    }
    if !binding.is_current(state).await? {
        return Ok(None);
    }
    let stores = checkpoint_stores(config, settings)?;
    fs::create_dir_all(stores.staging_dir())?;
    let mut staged = NamedTempFile::new_in(stores.staging_dir())?;
    staged.write_all(&data)?;
    let outcome = binding
        .stage_and_commit(state, &stores, staged, &receipt, &completion.output)
        .await
        .map_err(io::Error::other)?;
    Ok(matches!(
        outcome,
        SettleOutcome::Settled | SettleOutcome::AlreadySettled
    )
    .then(|| binding.turn_id()))
}

#[cfg(test)]
mod tests {
    use crate::{
        project::Project,
        task::{TaskDraft, TaskExecutionStatus},
    };

    use super::*;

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
        let first = offer(&state, &worker, "audience", "key")
            .await
            .unwrap()
            .unwrap();
        let retry = offer(&restarted, &worker, "audience", "key")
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
        let redelivery = offer(&restarted, &worker, "audience", "key")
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
    }
}
