use crate::{agent::TaskUsage, id, vcs::now_ms};
use std::{
    error::Error,
    fs::File,
    io::{self, ErrorKind, Read},
};
use tempfile::NamedTempFile;
use tokio::task::spawn_blocking;
use uuid::Uuid;

use crate::task::{
    NewThread, TaskError, TaskExecutionMode, TaskExecutionPauseReason, TaskExecutionStatus,
    TaskHistoryEvent, ThreadKind, TurnOutcome,
    checkpoint::{CapsuleCodec, CheckpointChecksum, CheckpointRef, Checkpoints, ProviderChecksum},
};

use super::{
    ClaimBackend, JOURNEY_ATTEMPTS, JourneyBackend, SettleOutcome, StartDraft, TaskRevision,
    TaskState, record_settle_on,
};

#[derive(Clone, Copy)]
pub(crate) struct WorkerTurnBinding<'a> {
    pub task: &'a str,
    pub claim: &'a str,
    pub claim_owner: &'a str,
    pub coordinator: &'a str,
    pub worker: &'a str,
    pub worker_key: &'a str,
    pub sandbox: &'a str,
}

#[derive(Clone, Copy)]
pub(crate) struct WorkerCheckpointReceipt {
    pub digest: blake3::Hash,
    pub length: u64,
    pub output_digest: blake3::Hash,
    pub codec: CapsuleCodec,
    pub expanded_length: Option<u64>,
}

/// Whether a durable manifest records exactly the provider checksum a commit
/// names, and nothing else. An inline record carries no provider checksum, so a
/// claim that names one can never match it.
fn provider_matches(checksum: &CheckpointChecksum, provider: Option<&ProviderChecksum>) -> bool {
    match provider {
        Some(provider) => checksum.provider_checksum().as_ref() == Some(provider),
        None => checksum.sha256.is_none() && checksum.md5.is_none(),
    }
}

#[derive(Clone, Default, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkerOutput {
    pub model: Option<String>,
    pub usage: TaskUsage,
    pub questions: Vec<WorkerQuestion>,
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkerQuestion {
    pub kind: ThreadKind,
    pub title: String,
    pub body: String,
}

impl WorkerCheckpointReceipt {
    fn verify(&self, mut file: &File) -> io::Result<bool> {
        if self.length == 0 || file.metadata()?.len() != self.length {
            return Ok(false);
        }
        let mut hash = blake3::Hasher::new();
        let copied = io::copy(&mut file.by_ref().take(self.length), &mut hash)?;
        Ok(copied == self.length && hash.finalize() == self.digest)
    }
}

impl WorkerTurnBinding<'_> {
    pub(crate) fn turn_id(&self) -> String {
        let mut hash = blake3::Hasher::new_derive_key("altitude worker-owned task turn v1");
        for value in [
            self.task,
            self.claim,
            self.claim_owner,
            self.coordinator,
            self.worker,
            self.worker_key,
            self.sandbox,
        ] {
            hash.update(&(value.len() as u64).to_le_bytes());
            hash.update(value.as_bytes());
        }
        format!("worker-{}", hash.finalize().to_hex())
    }

    pub(crate) async fn is_current(&self, state: &TaskState) -> Result<bool, TaskError> {
        let turn_id = self.turn_id();
        for _ in 0..JOURNEY_ATTEMPTS {
            let Some(turn) = state.read_settle(self.task, &turn_id).await? else {
                return Ok(false);
            };
            let Some(sandbox) = state.read_start(self.task, &turn_id).await? else {
                return Ok(false);
            };
            if turn.revision != sandbox.revision {
                continue;
            }
            return Ok(turn.kept
                && sandbox.kept
                && turn.newest_turn_id.as_deref() == Some(turn_id.as_str())
                && !turn.already_ended
                && !turn.ended_in_tracker
                && sandbox.bound_sandbox_id.as_deref() == Some(self.sandbox));
        }
        Ok(false)
    }

    pub(crate) async fn launch(
        state: &TaskState,
        task: &str,
        claim_id: &str,
        name: &str,
    ) -> Result<bool, TaskError> {
        let Some(read) = state.read_claim(task, claim_id).await? else {
            return Ok(false);
        };
        if read.facts.accepted
            || read.facts.borrowed
            || !read
                .facts
                .active_claim()
                .is_some_and(|claim| claim.id == claim_id && claim.owner == name)
        {
            return Ok(false);
        }
        JourneyBackend::append_guarded(
            state,
            task,
            read.revision,
            &[TaskHistoryEvent::SandboxProvisioning {
                sandbox_id: name.into(),
            }],
        )
        .await
    }

    pub(crate) async fn prelaunch_revision(
        &self,
        state: &TaskState,
    ) -> Result<Option<i64>, TaskError> {
        let Some(read) = state.read_start(self.task, &self.turn_id()).await? else {
            return Ok(None);
        };
        if !read.kept
            || read.turn_recorded
            || read.bound_sandbox_id.as_deref() != Some(self.sandbox)
        {
            return Ok(None);
        }
        let Some(task) = state.read_task(self.task).await? else {
            return Ok(None);
        };
        if task.has_sandbox || task.launching_sandbox_id.as_deref() != Some(self.sandbox) {
            return Ok(None);
        }
        let Some(claim) = state.read_claim(self.task, self.claim).await? else {
            return Ok(None);
        };
        Ok((read.revision == claim.revision
            && !claim.facts.accepted
            && !claim.facts.borrowed
            && claim
                .facts
                .active_claim()
                .is_some_and(|claim| claim.id == self.claim && claim.owner == self.claim_owner))
        .then_some(read.revision.0))
    }

    pub(crate) async fn accept(
        &self,
        state: &TaskState,
        revision: Option<i64>,
    ) -> Result<bool, TaskError> {
        if let Some(revision) = revision
            && self.prelaunch_revision(state).await? == Some(revision)
        {
            let draft = StartDraft {
                turn_id: self.turn_id(),
                sandbox_id: self.sandbox.into(),
                execution_mode: TaskExecutionMode::Autopilot,
                answering_thread_id: None,
            };
            if JourneyBackend::append_guarded(
                state,
                self.task,
                TaskRevision(revision),
                &[
                    TaskHistoryEvent::SandboxProvisioned {
                        has_sandbox: true,
                        sandbox_id: self.sandbox.into(),
                    },
                    draft.event(),
                ],
            )
            .await?
            {
                return Ok(true);
            }
        }
        // An authenticated retry may attest an already accepted turn; only
        // the worker's own locked journal can authorize local execution.
        self.is_current(state).await
    }

    pub(crate) async fn decline(
        &self,
        state: &TaskState,
        revision: i64,
    ) -> Result<bool, TaskError> {
        if self.prelaunch_revision(state).await? != Some(revision) {
            return Ok(false);
        }
        JourneyBackend::append_guarded(
            state,
            self.task,
            TaskRevision(revision),
            &[
                TaskHistoryEvent::StartRelinquished {
                    claim_id: self.claim.into(),
                },
                TaskHistoryEvent::SandboxRemoved { has_sandbox: false },
                TaskHistoryEvent::ExecutionFailed {
                    execution_status: TaskExecutionStatus::Failed,
                    error: "the HTTPS worker could not prepare this task".into(),
                },
                TaskHistoryEvent::SandboxReleasing {
                    sandbox_id: self.sandbox.into(),
                },
            ],
        )
        .await
    }

    #[cfg(test)]
    async fn stage_and_pause(
        &self,
        state: &TaskState,
        checkpoints: &Checkpoints,
        staged: NamedTempFile,
        receipt: &WorkerCheckpointReceipt,
    ) -> Result<SettleOutcome, Box<dyn Error + Send + Sync>> {
        self.stage_and_commit(
            state,
            checkpoints,
            staged,
            receipt,
            &WorkerOutput {
                questions: vec![WorkerQuestion {
                    kind: ThreadKind::BlockingQuestion,
                    title: "Next step".into(),
                    body: "Which change should I make?".into(),
                }],
                ..WorkerOutput::default()
            },
        )
        .await
    }

    pub(crate) async fn stage_and_commit(
        &self,
        state: &TaskState,
        checkpoints: &Checkpoints,
        staged: NamedTempFile,
        receipt: &WorkerCheckpointReceipt,
        output: &WorkerOutput,
    ) -> Result<SettleOutcome, Box<dyn Error + Send + Sync>> {
        let turn_id = self.turn_id();
        let key = self.checkpoint_key(&turn_id, receipt);
        if !self.is_current(state).await? {
            return Ok(if self.checkpoint_committed(state, receipt, None).await? {
                SettleOutcome::AlreadySettled
            } else {
                SettleOutcome::Refused
            });
        }
        let directory = checkpoints.staging_dir().to_owned();
        if staged.path().parent() != Some(directory.as_path()) {
            return Ok(SettleOutcome::Refused);
        }
        let destination = directory.join(&key);
        let receipt = *receipt;
        let artifact = spawn_blocking(move || -> io::Result<Option<_>> {
            // Reopen at offset zero. The file object used to receive the upload
            // may still be positioned at its end.
            let file = staged.reopen()?;
            if !receipt.verify(&file)? {
                return Ok(None);
            }
            file.sync_all()?;
            match staged.persist_noclobber(&destination) {
                Ok(_) => File::open(directory)?.sync_all()?,
                Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {
                    let existing = File::open(&destination)?;
                    if !receipt.verify(&existing)? {
                        return Ok(None);
                    }
                }
                Err(error) => return Err(error.error),
            }
            Ok(Some(destination))
        })
        .await??;
        let Some(artifact) = artifact else {
            return Ok(SettleOutcome::Refused);
        };
        let reference = checkpoints.put(artifact, &key, true).await?;
        // A store that produces the durable manifest from the bytes it stored
        // (GCS) is recorded exactly as returned; one that does not (S3) gets the
        // verified inline manifest. Either way a later cold boot restores against
        // what was checked here and not against a fresh read.
        let reference = if reference.checksum().is_some() {
            reference
        } else {
            reference.with_checksum(CheckpointChecksum {
                blake3: receipt.digest.to_hex().to_string(),
                sha256: None,
                md5: None,
                length: receipt.length,
                codec: CapsuleCodec::Raw,
                expanded_length: None,
                version: None,
            })
        };
        // Never remove the artifact here after a refused/ambiguous append: an
        // overlapping exact replay may have committed the same reference.
        let batch = self.settle_events(&turn_id, &reference, output);
        let outcome = self.settle(state, &batch).await?;
        self.normalize_settle(state, &receipt, None, outcome).await
    }

    /// Commit a checkpoint the worker already stored out of band. The bytes are
    /// the provider's responsibility now; the coordinator records only the
    /// reference, together with the provider checksum it verified, after
    /// validating the provider's committed metadata itself.
    pub(crate) async fn commit_out_of_band(
        &self,
        state: &TaskState,
        reference: &CheckpointRef,
        receipt: &WorkerCheckpointReceipt,
        provider: &ProviderChecksum,
        version: Option<String>,
        output: &WorkerOutput,
    ) -> Result<SettleOutcome, Box<dyn Error + Send + Sync>> {
        if !self.is_current(state).await? {
            return Ok(
                if self
                    .checkpoint_committed(state, receipt, Some(provider))
                    .await?
                {
                    SettleOutcome::AlreadySettled
                } else {
                    SettleOutcome::Refused
                },
            );
        }
        let turn_id = self.turn_id();
        // The durable manifest keeps the blob's identity plus the provider
        // checksum and generation the coordinator itself validated.
        let reference = reference.clone().with_checksum(
            CheckpointChecksum {
                blake3: receipt.digest.to_hex().to_string(),
                sha256: None,
                md5: None,
                length: receipt.length,
                codec: receipt.codec,
                expanded_length: receipt.expanded_length,
                version: None,
            }
            .with_provider(provider, version),
        );
        let batch = self.settle_events(&turn_id, &reference, output);
        let outcome = self.settle(state, &batch).await?;
        self.normalize_settle(state, receipt, Some(provider), outcome)
            .await
    }

    fn settle_events(
        &self,
        turn_id: &str,
        reference: &CheckpointRef,
        output: &WorkerOutput,
    ) -> Vec<TaskHistoryEvent> {
        let mut batch = Vec::new();
        if let Some(model) = &output.model {
            batch.push(TaskHistoryEvent::AgentModelObserved {
                model: model.clone(),
            });
        }
        batch.push(TaskHistoryEvent::AgentUsageReported {
            cost_usd_micros: output.usage.cost_usd_micros,
            has_provider_cost: output.usage.has_provider_cost,
            is_charged: output.usage.is_charged,
        });
        for question in &output.questions {
            batch.push(TaskHistoryEvent::ThreadOpened {
                thread: NewThread {
                    id: id::thread(),
                    kind: question.kind,
                    title: question.title.clone(),
                    body: question.body.clone(),
                    raised_at_ms: now_ms(),
                    proposal: None,
                },
            });
        }
        let waiting = !output.questions.is_empty();
        batch.push(TaskHistoryEvent::TurnEnded {
            turn_id: turn_id.to_owned(),
            outcome: if waiting {
                TurnOutcome::AwaitingOperator
            } else {
                TurnOutcome::Continued
            },
            exit_code: Some(0),
        });
        if waiting {
            batch.push(TaskHistoryEvent::ExecutionPaused {
                execution_status: TaskExecutionStatus::Paused,
                has_sandbox: false,
                has_capsule: true,
                execution_pause_reason: TaskExecutionPauseReason::AwaitingOperator,
                capsule_path: reference.to_string(),
            });
        } else {
            batch.push(TaskHistoryEvent::CapsuleSaved {
                has_sandbox: false,
                has_capsule: true,
                capsule_path: reference.to_string(),
            });
            batch.push(TaskHistoryEvent::ExecutionQueued {
                execution_status: TaskExecutionStatus::Pending,
                opening: None,
            });
        }
        batch.push(TaskHistoryEvent::SandboxReleasing {
            sandbox_id: self.sandbox.into(),
        });
        batch
    }

    async fn normalize_settle(
        &self,
        state: &TaskState,
        receipt: &WorkerCheckpointReceipt,
        provider: Option<&ProviderChecksum>,
        outcome: SettleOutcome,
    ) -> Result<SettleOutcome, Box<dyn Error + Send + Sync>> {
        if matches!(
            outcome,
            SettleOutcome::AlreadySettled | SettleOutcome::Refused
        ) && self.checkpoint_committed(state, receipt, provider).await?
        {
            return Ok(SettleOutcome::AlreadySettled);
        }
        Ok(if matches!(outcome, SettleOutcome::AlreadySettled) {
            SettleOutcome::Refused
        } else {
            outcome
        })
    }

    pub(crate) fn checkpoint_key(
        &self,
        turn_id: &str,
        receipt: &WorkerCheckpointReceipt,
    ) -> String {
        let mut key_hash = blake3::Hasher::new_derive_key("altitude worker checkpoint key v1");
        key_hash.update(turn_id.as_bytes());
        key_hash.update(receipt.digest.as_bytes());
        key_hash.update(receipt.output_digest.as_bytes());
        key_hash.update(&receipt.length.to_le_bytes());
        let hash = key_hash.finalize();
        format!(
            "task-{}-{}",
            self.task,
            Uuid::from_bytes(
                hash.as_bytes()[..16]
                    .try_into()
                    .expect("fixed length digest")
            )
        )
    }

    pub(crate) async fn checkpoint_committed(
        &self,
        state: &TaskState,
        receipt: &WorkerCheckpointReceipt,
        provider: Option<&ProviderChecksum>,
    ) -> Result<bool, TaskError> {
        if receipt.length == 0 {
            return Ok(false);
        }
        let turn_id = self.turn_id();
        let key = self.checkpoint_key(&turn_id, receipt);
        let blake3 = receipt.digest.to_hex().to_string();
        let events = state.events(self.task).await?;
        Ok(events.windows(2).any(|pair| {
            let ended = matches!(
                &pair[0].1,
                TaskHistoryEvent::TurnEnded {
                    turn_id: ended,
                    outcome: TurnOutcome::AwaitingOperator | TurnOutcome::Continued,
                    exit_code: Some(0),
                } if ended == &turn_id
            );
            if !ended {
                return false;
            }
            let capsule_path = match &pair[1].1 {
                TaskHistoryEvent::ExecutionPaused {
                    execution_status: TaskExecutionStatus::Paused,
                    has_sandbox: false,
                    has_capsule: true,
                    execution_pause_reason: TaskExecutionPauseReason::AwaitingOperator,
                    capsule_path,
                }
                | TaskHistoryEvent::CapsuleSaved {
                    has_sandbox: false,
                    has_capsule: true,
                    capsule_path,
                } => capsule_path,
                _ => return false,
            };
            let reference = CheckpointRef::parse(capsule_path);
            if reference.file_name().as_deref() != Some(key.as_str()) {
                return false;
            }
            match reference.checksum() {
                Some(checksum) => {
                    checksum.blake3 == blake3
                        && checksum.length == receipt.length
                        && checksum.codec == receipt.codec
                        && checksum.expanded_length == receipt.expanded_length
                        && provider_matches(checksum, provider)
                }
                // A record written before the checksum existed: the key match is
                // all there is, and only an inline claim has no provider checksum.
                None => {
                    provider.is_none()
                        && receipt.codec == CapsuleCodec::Raw
                        && receipt.expanded_length.is_none()
                }
            }
        }))
    }

    pub(crate) async fn settle(
        &self,
        state: &TaskState,
        rendered: &[TaskHistoryEvent],
    ) -> Result<SettleOutcome, TaskError> {
        let turn_id = self.turn_id();
        let mut endings = rendered.iter().filter_map(|event| match event {
            TaskHistoryEvent::TurnEnded { turn_id, .. } => Some(turn_id.as_str()),
            _ => None,
        });
        if endings.next() != Some(turn_id.as_str()) || endings.next().is_some() {
            return Ok(SettleOutcome::Refused);
        }
        record_settle_on(state, self.task, &turn_id, Some(self.sandbox), rendered).await
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        config::Config,
        project::Project,
        task::{TaskDraft, TurnOutcome},
    };
    use std::fs;

    use super::*;

    #[tokio::test]
    async fn worker_turn_accepts_only_the_current_exact_binding() {
        check_binding(false).await;
        check_binding(true).await;
    }

    #[tokio::test]
    async fn stopped_https_worker_failure_is_guarded_and_idempotent() {
        for already_finished in [false, true] {
            check_stopped_worker(already_finished).await;
        }
    }

    async fn check_stopped_worker(already_finished: bool) {
        let root = tempfile::tempdir().unwrap();
        let config = Config::at(
            root.path().join("config"),
            root.path().join("data"),
            root.path().join("cache"),
        );
        let state = TaskState::open(&config, None).await.unwrap();
        let task = state
            .create(
                TaskDraft {
                    intent: "run a single task".into(),
                    project: Project::new("worker-failure"),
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
        let claim = Uuid::new_v4().to_string();
        let worker = format!("https-{claim}");
        let other = format!("https-{}", Uuid::new_v4());
        let binding = WorkerTurnBinding {
            task: &task.id,
            claim: &claim,
            claim_owner: &worker,
            coordinator: "coordinator",
            worker: &worker,
            worker_key: "key",
            sandbox: &worker,
        };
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
        let revision = binding.prelaunch_revision(&state).await.unwrap().unwrap();
        assert!(binding.accept(&state, Some(revision)).await.unwrap());
        let turn = binding.turn_id();
        let wrong_turn = format!("worker-{}", "0".repeat(64));
        for (t, w) in [(&turn, &other), (&wrong_turn, &worker)] {
            assert!(matches!(
                state
                    .fail_stopped_https_worker(&task.id, t, w)
                    .await
                    .unwrap(),
                SettleOutcome::Refused
            ));
        }
        assert!(binding.is_current(&state).await.unwrap());
        let restarted = TaskState::open(&config, None).await.unwrap();

        // A genuine checkpoint won the race. Recovery cannot replace a result with
        // a failure, even when the caller identifies the old turn exactly.
        if already_finished {
            use std::io::Write;
            let checkpoint_dir = tempfile::tempdir().unwrap();
            let checkpoints = Checkpoints::local(checkpoint_dir.path().to_owned());
            let contents = b"checkpoint of this specific turn";
            let mut staged = NamedTempFile::new_in(checkpoint_dir.path()).unwrap();
            staged.write_all(contents).unwrap();
            let receipt = WorkerCheckpointReceipt {
                digest: blake3::hash(contents),
                output_digest: blake3::hash(b"result"),
                length: contents.len() as u64,
                codec: CapsuleCodec::Raw,
                expanded_length: None,
            };
            assert!(matches!(
                binding
                    .stage_and_pause(&state, &checkpoints, staged, &receipt)
                    .await
                    .unwrap(),
                SettleOutcome::Settled
            ));
            let before = state.events(&task.id).await.unwrap().len();
            assert!(matches!(
                restarted
                    .fail_stopped_https_worker(&task.id, &turn, &worker)
                    .await
                    .unwrap(),
                SettleOutcome::Refused
            ));
            assert_eq!(state.events(&task.id).await.unwrap().len(), before);
            let facts = state.get(&task.id).await.unwrap().unwrap().facts;
            assert_eq!(facts.execution_status, TaskExecutionStatus::Paused);
            assert!(facts.has_capsule);
            return;
        }
        let (one, two) = tokio::join!(
            state.fail_stopped_https_worker(&task.id, &turn, &worker),
            restarted.fail_stopped_https_worker(&task.id, &turn, &worker),
        );
        let (one, two) = (one.unwrap(), two.unwrap());
        assert_ne!(
            matches!(one, SettleOutcome::Settled),
            matches!(two, SettleOutcome::Settled)
        );
        assert!(matches!(
            restarted
                .fail_stopped_https_worker(&task.id, &turn, &worker)
                .await
                .unwrap(),
            SettleOutcome::AlreadySettled
        ));
        assert!(matches!(
            restarted
                .fail_stopped_https_worker(&task.id, &turn, &other)
                .await
                .unwrap(),
            SettleOutcome::Refused
        ));
        let facts = restarted.get(&task.id).await.unwrap().unwrap().facts;
        assert_eq!(facts.execution_status, TaskExecutionStatus::Failed);
        assert!(!facts.has_sandbox && !facts.has_capsule);
        assert_eq!(facts.releasing_sandbox_id.as_deref(), Some(worker.as_str()));
        assert!(!binding.is_current(&restarted).await.unwrap());
        let history = restarted.events(&task.id).await.unwrap();
        assert_eq!(
            history
                .iter()
                .filter(|(_, event)| matches!(event, TaskHistoryEvent::TurnEnded { .. }))
                .count(),
            1
        );
    }

    async fn check_binding(remove_sandbox: bool) {
        let root = tempfile::tempdir().unwrap();
        let config = Config::at(
            root.path().join("config"),
            root.path().join("data"),
            root.path().join("cache"),
        );
        let state = TaskState::open(&config, None).await.unwrap();
        let retry = TaskState::open(&config, None).await.unwrap();
        let task = state
            .create(
                TaskDraft {
                    intent: "run a single task".into(),
                    project: Project::new("worker-turn"),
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
        let scope = WorkerTurnBinding {
            task: &task.id,
            claim: "current",
            claim_owner: "owner",
            coordinator: "coordinator",
            worker: "worker",
            worker_key: "key",
            sandbox: "sandbox",
        };
        let old = WorkerTurnBinding {
            claim: "old",
            ..scope
        };
        state
            .claim_start(&task.id, "old", scope.claim_owner)
            .await
            .unwrap()
            .unwrap();
        state
            .append_events(
                &task.id,
                &[TaskHistoryEvent::SandboxProvisioning {
                    sandbox_id: scope.sandbox.into(),
                }],
            )
            .await
            .unwrap();
        state
            .relinquish_start(&task.id, "old")
            .await
            .unwrap()
            .unwrap();
        retry
            .claim_start(&task.id, scope.claim, scope.claim_owner)
            .await
            .unwrap()
            .unwrap();
        let revision = scope.prelaunch_revision(&state).await.unwrap().unwrap();
        assert_eq!(old.prelaunch_revision(&state).await.unwrap(), None);
        assert!(!old.accept(&state, Some(revision)).await.unwrap());
        assert!(!old.decline(&state, revision).await.unwrap());
        let wrong_worker = WorkerTurnBinding {
            worker_key: "other-key",
            ..scope
        };
        let wrong_sandbox = WorkerTurnBinding {
            sandbox: "elsewhere",
            ..scope
        };
        let wrong_owner = WorkerTurnBinding {
            claim_owner: "other-owner",
            ..scope
        };
        assert!(!wrong_owner.accept(&state, Some(revision)).await.unwrap());
        assert!(!wrong_sandbox.accept(&state, Some(revision)).await.unwrap());
        let (one, two) = tokio::join!(
            scope.accept(&state, Some(revision)),
            scope.accept(&retry, Some(revision)),
        );
        assert!(one.unwrap() && two.unwrap());
        assert_eq!(
            state
                .events(&task.id)
                .await
                .unwrap()
                .iter()
                .filter(|(_, event)| { matches!(event, TaskHistoryEvent::TurnStarted { .. }) })
                .count(),
            1,
        );
        assert!(scope.accept(&retry, None).await.unwrap());
        assert!(!scope.decline(&retry, revision).await.unwrap());
        let declined = state
            .create(
                TaskDraft {
                    intent: "task with an unavailable worker runtime".into(),
                    project: Project::new("worker-turn"),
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
        let rejected = WorkerTurnBinding {
            task: &declined.id,
            claim: "rejected-claim",
            claim_owner: "rejected-worker",
            worker: "rejected-worker",
            sandbox: "rejected-worker",
            ..scope
        };
        state
            .claim_start(&declined.id, rejected.claim, rejected.claim_owner)
            .await
            .unwrap()
            .unwrap();
        assert!(
            WorkerTurnBinding::launch(&state, &declined.id, rejected.claim, rejected.sandbox)
                .await
                .unwrap()
        );
        let revision = rejected.prelaunch_revision(&state).await.unwrap().unwrap();
        assert_eq!(
            rejected.prelaunch_revision(&retry).await.unwrap(),
            Some(revision)
        );
        assert_eq!(
            state
                .get(&declined.id)
                .await
                .unwrap()
                .unwrap()
                .facts
                .execution_status,
            TaskExecutionStatus::Pending
        );
        assert!(rejected.decline(&retry, revision).await.unwrap());
        assert!(!rejected.accept(&state, Some(revision)).await.unwrap());
        assert!(!rejected.decline(&state, revision).await.unwrap());
        let facts = state.get(&declined.id).await.unwrap().unwrap().facts;
        assert_eq!(facts.execution_status, TaskExecutionStatus::Failed);
        assert!(!facts.has_sandbox && facts.active_start_claim().is_none());
        assert_eq!(
            facts.releasing_sandbox_id.as_deref(),
            Some(rejected.sandbox)
        );
        let ending = |scope: &WorkerTurnBinding| {
            [TaskHistoryEvent::TurnEnded {
                turn_id: scope.turn_id(),
                outcome: TurnOutcome::Continued,
                exit_code: Some(0),
            }]
        };
        assert!(matches!(
            wrong_worker
                .settle(&retry, &ending(&wrong_worker))
                .await
                .unwrap(),
            SettleOutcome::Refused
        ));
        assert!(matches!(
            wrong_worker.settle(&retry, &ending(&scope)).await.unwrap(),
            SettleOutcome::Refused
        ));
        assert!(matches!(
            old.settle(&state, &ending(&old)).await.unwrap(),
            SettleOutcome::Refused
        ));
        if remove_sandbox {
            state
                .append_events(
                    &task.id,
                    &[TaskHistoryEvent::SandboxRemoved { has_sandbox: false }],
                )
                .await
                .unwrap();
            assert!(matches!(
                scope.settle(&retry, &ending(&scope)).await.unwrap(),
                SettleOutcome::Refused
            ));
            assert!(
                !state
                    .events(&task.id)
                    .await
                    .unwrap()
                    .iter()
                    .any(|(_, event)| { matches!(event, TaskHistoryEvent::TurnEnded { .. }) })
            );
            return;
        }
        use std::io::Write;
        let checkpoint_dir = tempfile::tempdir().unwrap();
        let checkpoints = Checkpoints::local(checkpoint_dir.path().to_owned());
        let contents = b"checkpoint of this specific turn";
        let stage = || {
            let mut file = NamedTempFile::new_in(checkpoint_dir.path()).unwrap();
            file.write_all(contents).unwrap();
            file
        };
        let receipt = WorkerCheckpointReceipt {
            digest: blake3::hash(contents),
            output_digest: blake3::hash(b"result"),
            length: contents.len() as u64,
            codec: CapsuleCodec::Raw,
            expanded_length: None,
        };
        let wrong_digest = WorkerCheckpointReceipt {
            digest: blake3::hash(b"preceding checkpoint"),
            ..receipt
        };
        assert!(matches!(
            scope
                .stage_and_pause(&retry, &checkpoints, stage(), &wrong_digest)
                .await
                .unwrap(),
            SettleOutcome::Refused
        ));
        assert_eq!(fs::read_dir(checkpoint_dir.path()).unwrap().count(), 0);
        let TaskState::Sqlite(sqlite) = &state else {
            unreachable!()
        };
        sqlx::query(
            "CREATE TRIGGER refuse_checkpoint_receipt BEFORE INSERT ON task_event_logs
            WHEN json_extract(NEW.payload, '$.type') = 'turn_ended'
            BEGIN SELECT RAISE(ABORT, 'fixture append refusal'); END",
        )
        .execute(&sqlite.pool)
        .await
        .unwrap();
        let interrupted = scope
            .stage_and_pause(&retry, &checkpoints, stage(), &receipt)
            .await;
        sqlx::query("DROP TRIGGER refuse_checkpoint_receipt")
            .execute(&sqlite.pool)
            .await
            .unwrap();
        assert!(interrupted.is_err());
        assert!(scope.is_current(&state).await.unwrap());
        assert_eq!(fs::read_dir(checkpoint_dir.path()).unwrap().count(), 1);
        let competing_contents = b"another independently valid capture for the same turn";
        let competing = WorkerCheckpointReceipt {
            digest: blake3::hash(competing_contents),
            output_digest: blake3::hash(b"result"),
            length: competing_contents.len() as u64,
            codec: CapsuleCodec::Raw,
            expanded_length: None,
        };
        let mut competing_stage = NamedTempFile::new_in(checkpoint_dir.path()).unwrap();
        competing_stage.write_all(competing_contents).unwrap();
        let (one, two) = tokio::join!(
            scope.stage_and_pause(&retry, &checkpoints, stage(), &receipt),
            scope.stage_and_pause(&state, &checkpoints, competing_stage, &competing),
        );
        let one_won = matches!(one.unwrap(), SettleOutcome::Settled);
        assert_ne!(one_won, matches!(two.unwrap(), SettleOutcome::Settled));

        let reopened = TaskState::open(&config, None).await.unwrap();
        let kept = reopened.get(&task.id).await.unwrap().unwrap();
        assert_eq!(kept.facts.execution_status, TaskExecutionStatus::Paused);
        let path = kept.facts.capsule_path.unwrap();
        let expected = if one_won {
            contents.as_slice()
        } else {
            competing_contents.as_slice()
        };
        assert_eq!(fs::read(&path).unwrap(), expected);
        let after_commit = fs::read_dir(checkpoint_dir.path()).unwrap().count();
        let winner = if one_won { receipt } else { competing };
        let loser = if one_won { competing } else { receipt };
        assert!(
            scope
                .checkpoint_committed(&reopened, &winner, None)
                .await
                .unwrap()
        );
        assert!(
            !scope
                .checkpoint_committed(&reopened, &loser, None)
                .await
                .unwrap()
        );
        assert!(
            !wrong_worker
                .checkpoint_committed(&reopened, &winner, None)
                .await
                .unwrap()
        );
        assert!(
            !wrong_sandbox
                .checkpoint_committed(&reopened, &winner, None)
                .await
                .unwrap()
        );
        assert!(matches!(
            scope
                .stage_and_pause(&reopened, &checkpoints, stage(), &winner)
                .await
                .unwrap(),
            SettleOutcome::AlreadySettled
        ));
        assert!(matches!(
            scope
                .stage_and_pause(&reopened, &checkpoints, stage(), &loser)
                .await
                .unwrap(),
            SettleOutcome::Refused
        ));
        assert_eq!(
            fs::read_dir(checkpoint_dir.path()).unwrap().count(),
            after_commit
        );
        assert_eq!(fs::read(&path).unwrap(), expected);
        assert!(matches!(
            scope.settle(&state, &ending(&scope)).await.unwrap(),
            SettleOutcome::AlreadySettled
        ));
        let history = state.events(&task.id).await.unwrap();
        assert_eq!(
            history
                .iter()
                .filter(|(_, event)| matches!(event, TaskHistoryEvent::TurnStarted { .. }))
                .count(),
            1
        );
        assert_eq!(
            history
                .iter()
                .filter(|(_, event)| matches!(event, TaskHistoryEvent::TurnEnded { .. }))
                .count(),
            1
        );
    }
}
