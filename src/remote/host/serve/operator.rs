use std::{
    error::Error,
    io,
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};

use crate::{
    config::Config,
    remote::{
        identity::InstallationKey,
        operator_proof::{ActionProof, Payload, StatusProof},
    },
};

use super::{
    operator_accept, operator_reply, operator_submit, operator_task, settings::ServeSettings,
};

// The authenticated operator surface. Two proof families: the v1 status proof, kept
// byte-for-byte so an existing adapter is not migrated by surprise, and the v2 action
// proof that binds one action and its whole payload. Authentication happens before the
// settings or the store are touched, so an invalid write request cannot create state.

// The operator the v1 status proof authenticates, or nothing. The installation key is
// read, never created: an unconfigured coordinator refuses rather than writing one.
pub(super) fn authenticate_status(
    config: &Config,
    proof: &StatusProof,
) -> Result<Option<iroh::EndpointId>, Box<dyn Error>> {
    let key = InstallationKey::load_existing(&config.data_dir().join("identity.key"))
        .map_err(|error| io::Error::other(error.to_string()))?;
    Ok(proof.authenticate(key.id(), now()?))
}

pub(super) fn authenticate_action(
    config: &Config,
    proof: &ActionProof,
) -> Result<Option<iroh::EndpointId>, Box<dyn Error>> {
    let key = InstallationKey::load_existing(&config.data_dir().join("identity.key"))
        .map_err(|error| io::Error::other(error.to_string()))?;
    Ok(proof.authenticate(key.id(), now()?))
}

fn now() -> Result<u64, Box<dyn Error>> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

// Run one authenticated v2 action. The owner comes from the proof, not the body, and
// every handler checks it against the task's owner through the store.
pub(super) async fn execute_action(
    config: &Config,
    settings: &ServeSettings,
    owner: &str,
    proof: &ActionProof,
) -> Result<(Value, bool), Box<dyn Error>> {
    match proof.payload() {
        Payload::Task(task) => operator_task::execute(config, settings, owner, &task.task_id).await,
        Payload::Submit(submit) => operator_submit::execute(config, settings, owner, submit).await,
        Payload::Reply(reply) => operator_reply::execute(config, settings, owner, reply).await,
        Payload::Accept(accept) => operator_accept::execute(config, settings, owner, accept).await,
    }
}

pub(super) fn refused(reason: &'static str) -> (Value, bool) {
    (json!({"status":"input_refused","reason":reason}), false)
}

#[cfg(test)]
mod tests_support {
    use super::Config;
    use crate::project::Project;
    use crate::task::{
        Task, TaskDraft, TaskExecutionPauseReason, TaskExecutionStatus, TaskHistoryEvent,
        TaskState, ThreadKind,
    };
    use std::{fs, path::Path};

    pub(super) fn serve_config(root: &Path) -> Config {
        Config::at(root.join("config"), root.join("data"), root.join("cache")).serve()
    }

    pub(super) fn write_operator_project(config: &Config, owner: &str, project: &str) {
        let path = config.for_operator(owner).unwrap().settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            format!("[[projects]]\nid = \"{project}\"\nname = \"{project}\"\nagent = \"pi\"\n"),
        )
        .unwrap();
    }

    pub(super) async fn create_owned_task(state: &TaskState, owner: &str, project: &str) -> Task {
        state
            .create(
                TaskDraft {
                    intent: project.into(),
                    project: Project::new(project),
                    operator_id: owner.into(),
                    operator_label: "owner".into(),
                    host: "test-host".into(),
                    agent_kind: None,
                    agent_conversation_id: None,
                },
                None,
                &[],
            )
            .await
            .unwrap()
    }

    pub(super) async fn pause_with_review(
        state: &TaskState,
        task_id: &str,
        kind: ThreadKind,
    ) -> String {
        let (_, thread_id) = state
            .open_thread(task_id, kind, "A thread", "Look at this", None)
            .await
            .unwrap();
        state
            .append_events(
                task_id,
                &[TaskHistoryEvent::ExecutionPaused {
                    execution_status: TaskExecutionStatus::Paused,
                    has_sandbox: false,
                    has_capsule: true,
                    execution_pause_reason: TaskExecutionPauseReason::AwaitingOperator,
                    capsule_path: String::new(),
                }],
            )
            .await
            .unwrap();
        thread_id
    }
}

#[cfg(test)]
mod tests {
    use super::tests_support::*;
    use super::*;
    use crate::remote::InstallationKey;
    use crate::remote::operator_proof::{Accept, Action, Reply as ReplyPayload, Submit};
    use crate::task::{TaskState, ThreadKind};
    use iroh::SecretKey;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    async fn run(config: &Config, settings: &ServeSettings, proof: ActionProof) -> (Value, bool) {
        let owner = authenticate_action(config, &proof)
            .unwrap()
            .expect("the proof authenticates");
        execute_action(config, settings, &owner.to_string(), &proof)
            .await
            .unwrap()
    }

    fn submit_proof(
        key: &SecretKey,
        coordinator: iroh::EndpointId,
        delivery_id: &str,
    ) -> ActionProof {
        ActionProof::sign(
            key,
            coordinator,
            Payload::Submit(Submit {
                project: "fixture-project".into(),
                intent: "do the thing".into(),
                agent: Some("pi".into()),
                delivery_id: delivery_id.into(),
            }),
            now(),
        )
        .unwrap()
    }

    async fn paused_review(state: &TaskState, task_id: &str) -> String {
        pause_with_review(state, task_id, ThreadKind::ReadyForReview).await
    }

    #[tokio::test]
    async fn submit_admits_once_for_the_operators_own_project_and_refuses_reuse() {
        let dir = tempfile::tempdir().unwrap();
        let config = serve_config(dir.path());
        let coordinator = InstallationKey::load_or_create(config.data_dir().join("identity.key"))
            .unwrap()
            .id();
        let settings = ServeSettings::load_or_create(&config.serve_settings_path()).unwrap();
        let owner = SecretKey::generate();
        let stranger = SecretKey::generate();
        write_operator_project(&config, &owner.public().to_string(), "fixture-project");
        write_operator_project(&config, &stranger.public().to_string(), "fixture-project");

        let proof = submit_proof(&owner, coordinator, "delivery-1");
        let (first, ok) = run(&config, &settings, proof.clone()).await;
        assert!(ok, "{first}");
        assert_eq!(first["status"], "task_submitted");
        assert_eq!(first["created"], true);
        let task_id = first["task_id"].as_str().unwrap().to_owned();

        let (replay, ok) = run(&config, &settings, proof).await;
        assert!(ok, "{replay}");
        assert_eq!(replay["task_id"], task_id);
        assert_eq!(replay["created"], false);

        let mismatch = ActionProof::sign(
            &owner,
            coordinator,
            Payload::Submit(Submit {
                intent: "something else".into(),
                ..match submit_proof(&owner, coordinator, "delivery-1").payload() {
                    Payload::Submit(submit) => submit.clone(),
                    _ => unreachable!(),
                }
            }),
            now(),
        )
        .unwrap();
        assert_eq!(
            run(&config, &settings, mismatch).await,
            refused("invalid_delivery")
        );

        let (stranger_task, ok) = run(
            &config,
            &settings,
            submit_proof(&stranger, coordinator, "delivery-1"),
        )
        .await;
        assert!(ok, "{stranger_task}");
        assert_ne!(stranger_task["task_id"], task_id);
    }
    #[tokio::test]
    async fn reply_resumes_once_and_answers_a_foreign_or_missing_task_alike() {
        let dir = tempfile::tempdir().unwrap();
        let config = serve_config(dir.path());
        let coordinator = InstallationKey::load_or_create(config.data_dir().join("identity.key"))
            .unwrap()
            .id();
        let settings = ServeSettings::load_or_create(&config.serve_settings_path()).unwrap();
        let owner = SecretKey::generate();
        let stranger = SecretKey::generate();
        let state = TaskState::open(&config, None).await.unwrap();
        let task = create_owned_task(&state, &owner.public().to_string(), "reply-fixture").await;
        let thread_id = pause_with_review(&state, &task.id, ThreadKind::BlockingQuestion).await;
        let reply = |key: &SecretKey, reply_id: &str, body: &str| {
            ActionProof::sign(
                key,
                coordinator,
                Payload::Reply(ReplyPayload {
                    task_id: task.id.clone(),
                    thread_id: thread_id.clone(),
                    reply_id: reply_id.into(),
                    body: body.into(),
                }),
                now(),
            )
            .unwrap()
        };
        let (first, ok) = run(&config, &settings, reply(&owner, "reply-1", "blue")).await;
        assert!(ok, "{first}");
        assert_eq!(first["status"], "task_replied");
        assert_eq!(first["reply_id"], "reply-1");
        assert_eq!(first["continuation"], "queued");

        let (replay, ok) = run(&config, &settings, reply(&owner, "reply-1", "blue")).await;
        assert!(ok, "{replay}");
        assert_eq!(replay, first);

        assert_eq!(
            run(&config, &settings, reply(&owner, "reply-1", "red")).await,
            refused("forbidden")
        );

        assert_eq!(
            run(&config, &settings, reply(&stranger, "reply-2", "green")).await,
            (json!({"status": "not_found"}), true)
        );
        let absent = ActionProof::sign(
            &owner,
            coordinator,
            Payload::Reply(ReplyPayload {
                task_id: "task-absent".into(),
                thread_id: thread_id.clone(),
                reply_id: "reply-3".into(),
                body: "hello".into(),
            }),
            now(),
        )
        .unwrap();
        assert_eq!(
            run(&config, &settings, absent).await,
            (json!({"status": "not_found"}), true)
        );
    }

    #[tokio::test]
    async fn accept_completes_the_review_once_and_answers_foreign_or_missing_alike() {
        let dir = tempfile::tempdir().unwrap();
        let config = serve_config(dir.path());
        let coordinator = InstallationKey::load_or_create(config.data_dir().join("identity.key"))
            .unwrap()
            .id();
        let settings = ServeSettings::load_or_create(&config.serve_settings_path()).unwrap();
        let owner = SecretKey::generate();
        let stranger = SecretKey::generate();
        let state = TaskState::open(&config, None).await.unwrap();
        let task = create_owned_task(&state, &owner.public().to_string(), "accept-fixture").await;
        let thread_id = paused_review(&state, &task.id).await;
        let accept = |key: &SecretKey| {
            ActionProof::sign(
                key,
                coordinator,
                Payload::Accept(Accept {
                    task_id: task.id.clone(),
                    thread_id: thread_id.clone(),
                }),
                now(),
            )
            .unwrap()
        };
        let (accepted, ok) = run(&config, &settings, accept(&owner)).await;
        assert!(ok, "{accepted}");
        assert_eq!(accepted["status"], "task_accepted");
        assert_eq!(accepted["created"], true);

        let (again, ok) = run(&config, &settings, accept(&owner)).await;
        assert!(ok, "{again}");
        assert_eq!(again["created"], false);

        assert_eq!(
            run(&config, &settings, accept(&stranger)).await,
            (json!({"status": "not_found"}), true)
        );
        let absent = ActionProof::sign(
            &owner,
            coordinator,
            Payload::Accept(Accept {
                task_id: "task-absent".into(),
                thread_id: thread_id.clone(),
            }),
            now(),
        )
        .unwrap();
        assert_eq!(
            run(&config, &settings, absent).await,
            (json!({"status": "not_found"}), true)
        );
    }

    #[tokio::test]
    async fn wrong_role_audience_action_and_expired_proofs_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let config = serve_config(dir.path());
        let coordinator = InstallationKey::load_or_create(config.data_dir().join("identity.key"))
            .unwrap()
            .id();
        let settings = ServeSettings::load_or_create(&config.serve_settings_path()).unwrap();
        let owner = SecretKey::generate();

        let mut worker = serde_json::to_value(submit_proof(&owner, coordinator, "d")).unwrap();
        worker["signature"] =
            serde_json::to_value(owner.sign(b"altitude-https-worker:v1\nregister")).unwrap();
        let worker: ActionProof = serde_json::from_value(worker).unwrap();
        assert!(authenticate_action(&config, &worker).unwrap().is_none());

        let elsewhere = SecretKey::generate().public();
        assert!(
            authenticate_action(&config, &submit_proof(&owner, elsewhere, "delivery-1"))
                .unwrap()
                .is_none()
        );

        let expired = ActionProof::sign(
            &owner,
            coordinator,
            Payload::Submit(Submit {
                project: "fixture-project".into(),
                intent: "late".into(),
                agent: None,
                delivery_id: "delivery-1".into(),
            }),
            0,
        )
        .unwrap();
        assert!(authenticate_action(&config, &expired).unwrap().is_none());

        assert_eq!(
            submit_proof(&owner, coordinator, "delivery-1")
                .payload()
                .action(),
            Action::Submit
        );

        assert_eq!(
            run(
                &config,
                &settings,
                submit_proof(&owner, coordinator, "delivery-1")
            )
            .await,
            refused("forbidden")
        );
    }
}

#[cfg(test)]
mod postgres_tests {}
