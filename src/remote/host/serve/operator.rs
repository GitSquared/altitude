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

// The operator the v2 action proof authenticates, or nothing. The action the route names
// is checked separately, before this, so a proof for one action cannot be presented on
// another route even before the signature is verified.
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

    // The operator's own settings on this machine say which projects exist. The proof
    // only names the operator; the project lookup is theirs.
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

    // Open one thread and stop the task on the operator, the state a worker turn leaves
    // behind when it hands the work back.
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
    use crate::task::{
        TaskExecutionPauseReason, TaskExecutionStatus, TaskHistoryEvent, TaskState, ThreadKind,
    };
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

        // A replay under the same id and request is the same task and writes nothing.
        let (replay, ok) = run(&config, &settings, proof).await;
        assert!(ok, "{replay}");
        assert_eq!(replay["task_id"], task_id);
        assert_eq!(replay["created"], false);

        // The same id naming different work is refused before any write.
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

        // The stranger's own settings hold the same project, but their delivery id is
        // their own: a different admission, not a replay.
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
    async fn submit_refuses_a_project_the_operator_does_not_hold() {
        let dir = tempfile::tempdir().unwrap();
        let config = serve_config(dir.path());
        let coordinator = InstallationKey::load_or_create(config.data_dir().join("identity.key"))
            .unwrap()
            .id();
        let settings = ServeSettings::load_or_create(&config.serve_settings_path()).unwrap();
        let owner = SecretKey::generate();
        let proof = ActionProof::sign(
            &owner,
            coordinator,
            Payload::Submit(Submit {
                project: "not-ours".into(),
                intent: "do the thing".into(),
                agent: None,
                delivery_id: "delivery-1".into(),
            }),
            now(),
        )
        .unwrap();
        assert_eq!(run(&config, &settings, proof).await, refused("forbidden"));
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
        // A stopped task is resumed by the reply.
        assert_eq!(first["continuation"], "queued");

        // A replay under the same id and body is the same message.
        let (replay, ok) = run(&config, &settings, reply(&owner, "reply-1", "blue")).await;
        assert!(ok, "{replay}");
        assert_eq!(replay, first);

        // The same id with different words is refused.
        assert_eq!(
            run(&config, &settings, reply(&owner, "reply-1", "red")).await,
            refused("forbidden")
        );

        // A foreign task and an absent one answer the same `not_found`.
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

        // A retry after the write is answered as already accepted and writes nothing.
        let (again, ok) = run(&config, &settings, accept(&owner)).await;
        assert!(ok, "{again}");
        assert_eq!(again["created"], false);

        // Another operator's task and an absent one answer the same `not_found`.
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

        // A worker signature is not an operator proof.
        let mut worker = serde_json::to_value(submit_proof(&owner, coordinator, "d")).unwrap();
        worker["signature"] =
            serde_json::to_value(owner.sign(b"altitude-https-worker:v1\nregister")).unwrap();
        let worker: ActionProof = serde_json::from_value(worker).unwrap();
        assert!(authenticate_action(&config, &worker).unwrap().is_none());

        // The v1 status context string is not a v2 action proof either; that binding is
        // proved beside the signing bytes in `operator_proof`, where both are signed.

        // Another coordinator's audience is refused.
        let elsewhere = SecretKey::generate().public();
        assert!(
            authenticate_action(&config, &submit_proof(&owner, elsewhere, "delivery-1"))
                .unwrap()
                .is_none()
        );

        // An expired proof has no second life.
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

        // The action is signed, so a submit cannot be presented on the accept route.
        assert_eq!(
            submit_proof(&owner, coordinator, "delivery-1")
                .payload()
                .action(),
            Action::Submit
        );

        // An authenticated action still reaches its handler (the project is missing, so
        // it is refused rather than accepted).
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

    #[tokio::test]
    async fn acceptance_refuses_a_changed_thread_a_transfer_and_a_foreign_removed_task() {
        let dir = tempfile::tempdir().unwrap();
        let config = serve_config(dir.path());
        let coordinator = InstallationKey::load_or_create(config.data_dir().join("identity.key"))
            .unwrap()
            .id();
        let settings = ServeSettings::load_or_create(&config.serve_settings_path()).unwrap();
        let owner = SecretKey::generate();
        let stranger = SecretKey::generate();
        let owner_id = owner.public().to_string();
        let state = TaskState::open(&config, None).await.unwrap();
        let accept = |task_id: &str, thread_id: &str, key: &SecretKey| {
            ActionProof::sign(
                key,
                coordinator,
                Payload::Accept(Accept {
                    task_id: task_id.into(),
                    thread_id: thread_id.into(),
                }),
                now(),
            )
            .unwrap()
        };

        // A task accepted for one review does not accept a different thread. The task is
        // already completed, so a replay with another thread must not report success.
        let task = create_owned_task(&state, &owner_id, "accept-changed").await;
        let thread = pause_with_review(&state, &task.id, ThreadKind::ReadyForReview).await;
        let (accepted, ok) = run(&config, &settings, accept(&task.id, &thread, &owner)).await;
        assert!(ok && accepted["created"] == true, "{accepted}");
        assert_eq!(
            run(&config, &settings, accept(&task.id, "t-other", &owner)).await,
            refused("forbidden")
        );

        // A task paused for a transfer is not the operator's review to accept.
        let transfer = create_owned_task(&state, &owner_id, "accept-transfer").await;
        let (_, transfer_thread) = state
            .open_thread(
                &transfer.id,
                ThreadKind::ReadyForReview,
                "Ready",
                "Look",
                None,
            )
            .await
            .unwrap();
        state
            .append_events(
                &transfer.id,
                &[TaskHistoryEvent::ExecutionPaused {
                    execution_status: TaskExecutionStatus::Paused,
                    has_sandbox: false,
                    has_capsule: true,
                    execution_pause_reason: TaskExecutionPauseReason::Transfer,
                    capsule_path: String::new(),
                }],
            )
            .await
            .unwrap();
        assert_eq!(
            run(
                &config,
                &settings,
                accept(&transfer.id, &transfer_thread, &owner)
            )
            .await,
            refused("forbidden")
        );

        // A foreign removed task answers exactly as a foreign present one: `not_found`,
        // never a refusal that would reveal it existed.
        let removed = create_owned_task(&state, &owner_id, "accept-removed").await;
        let removed_thread =
            pause_with_review(&state, &removed.id, ThreadKind::ReadyForReview).await;
        state.remove(&removed.id).await.unwrap();
        assert_eq!(
            run(
                &config,
                &settings,
                accept(&removed.id, &removed_thread, &stranger)
            )
            .await,
            (json!({"status": "not_found"}), true)
        );
        let present = create_owned_task(&state, &owner_id, "accept-present").await;
        let present_thread =
            pause_with_review(&state, &present.id, ThreadKind::ReadyForReview).await;
        assert_eq!(
            run(
                &config,
                &settings,
                accept(&present.id, &present_thread, &stranger)
            )
            .await,
            (json!({"status": "not_found"}), true)
        );
    }
}

#[cfg(test)]
mod postgres_tests {
    use super::tests_support::*;
    use crate::task::{TaskState, ThreadKind, store::AcceptOutcome, store::ReplyOutcome};
    use iroh::SecretKey;
    use std::env;

    #[tokio::test]
    #[ignore = "requires an explicitly configured disposable loopback Postgres"]
    async fn reply_and_accept_hold_on_postgres() {
        let Some(dsn) = env::var_os("ALTITUDE_OPERATOR_POSTGRES_TEST_DSN") else {
            return;
        };
        let dsn = dsn.to_string_lossy().into_owned();
        let mut scoped = url::Url::parse(&dsn).unwrap();
        assert!(matches!(
            scoped.host_str(),
            Some("127.0.0.1" | "[::1]" | "localhost")
        ));
        assert!(scoped.query_pairs().all(|(param, _)| param != "options"));
        let admin = sqlx::PgPool::connect(&dsn).await.unwrap();
        let schema = format!("operator_surface_{}", uuid::Uuid::new_v4().simple());
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await
            .unwrap();
        scoped
            .query_pairs_mut()
            .append_pair("options", &format!("-c search_path={schema}"));
        let pool = sqlx::PgPool::connect(scoped.as_str()).await.unwrap();
        sqlx::raw_sql(include_str!("../../../task/store/postgres_schema.sql"))
            .execute(&pool)
            .await
            .unwrap();

        let state = TaskState::postgres_for_test(pool.clone());
        let owner = SecretKey::generate();
        let stranger = SecretKey::generate();
        let task = create_owned_task(&state, &owner.public().to_string(), "postgres-reply").await;
        let thread_id = pause_with_review(&state, &task.id, ThreadKind::BlockingQuestion).await;

        // The reply resumes the stopped task once and a replay is the same message.
        let reply = state
            .reply(
                &owner.public().to_string(),
                &task.id,
                &thread_id,
                "reply-1",
                "blue",
            )
            .await
            .unwrap();
        assert!(matches!(reply, ReplyOutcome::Recorded(_)));
        let replay = state
            .reply(
                &owner.public().to_string(),
                &task.id,
                &thread_id,
                "reply-1",
                "blue",
            )
            .await
            .unwrap();
        assert!(matches!(replay, ReplyOutcome::Recorded(_)));
        // The same id with different words is refused.
        assert!(matches!(
            state
                .reply(
                    &owner.public().to_string(),
                    &task.id,
                    &thread_id,
                    "reply-1",
                    "red"
                )
                .await
                .unwrap(),
            ReplyOutcome::Refused(_)
        ));

        // Acceptance is terminal, once, and only for the owner.
        let review =
            create_owned_task(&state, &owner.public().to_string(), "postgres-accept").await;
        let review_thread = pause_with_review(&state, &review.id, ThreadKind::ReadyForReview).await;
        assert!(matches!(
            state
                .accept_review_as(&owner.public().to_string(), &review.id, &review_thread)
                .await
                .unwrap(),
            AcceptOutcome::Accepted
        ));
        assert!(matches!(
            state
                .accept_review_as(&owner.public().to_string(), &review.id, &review_thread)
                .await
                .unwrap(),
            AcceptOutcome::AlreadyAccepted
        ));
        assert!(matches!(
            state
                .accept_review_as(&stranger.public().to_string(), &review.id, &review_thread)
                .await
                .unwrap(),
            AcceptOutcome::Foreign
        ));

        drop(state);
        pool.close().await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&admin)
            .await
            .unwrap();
    }
}
