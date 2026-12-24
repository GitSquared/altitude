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
        operator_proof::{Payload, Proof},
    },
};

use super::{operator_reply, operator_status, operator_submit, settings::ServeSettings};

// The authenticated operator surface: one signed proof, one action, decided before any
// store is opened or written. The proof binds the action, the exact payload field by
// field, the coordinator it is addressed to, the operator's own identity and a short
// expiry, so a request for another action, another coordinator, another operator or
// another body cannot borrow it, and a captured one has no second life.
//
// This is the operator role and nothing else. A worker grant is a different format with
// a different context string and is refused here; a worker's identity never reaches
// these routes.
pub(super) async fn execute(
    config: &Config,
    settings: &ServeSettings,
    proof: Proof,
) -> Result<(Value, bool), Box<dyn Error>> {
    let key = InstallationKey::load_existing(&config.data_dir().join("identity.key"))
        .map_err(|error| io::Error::other(error.to_string()))?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let Some(operator) = proof.authenticate(key.id(), now) else {
        return Ok(refused("invalid_proof"));
    };
    let owner = operator.to_string();
    match proof.payload() {
        Payload::Status(status) => operator_status::execute(config, settings, &owner, status).await,
        Payload::Submit(submit) => operator_submit::execute(config, settings, &owner, submit).await,
        Payload::Reply(reply) => operator_reply::execute(config, settings, &owner, reply).await,
    }
}

pub(super) fn refused(reason: &'static str) -> (Value, bool) {
    (json!({"status":"input_refused","reason":reason}), false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::operator_proof::{Action, Reply as ReplyPayload, Status, Submit};
    use crate::task::{TaskDraft, TaskState, ThreadKind};
    use crate::{project::Project, remote::identity::InstallationKey};
    use iroh::SecretKey;
    use std::{fs, path::Path, time::SystemTime};

    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    fn serve_config(root: &Path) -> Config {
        Config::at(root.join("config"), root.join("data"), root.join("cache")).serve()
    }

    // The operator's own settings on this machine say which projects exist. The proof
    // only names the operator; the project lookup is theirs.
    fn write_operator_project(config: &Config, owner: &str, project: &str) {
        let path = config.for_operator(owner).unwrap().settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            format!("[[projects]]\nid = \"{project}\"\nname = \"{project}\"\nagent = \"pi\"\n"),
        )
        .unwrap();
    }

    fn submit_proof(key: &SecretKey, coordinator: iroh::EndpointId, delivery_id: &str) -> Proof {
        Proof::sign(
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
        let (first, ok) = execute(&config, &settings, proof.clone()).await.unwrap();
        assert!(ok);
        assert_eq!(first["status"], "task_submitted");
        assert_eq!(first["created"], true);
        let task_id = first["task_id"].as_str().unwrap().to_owned();

        // A replay under the same id and request is the same task and writes nothing.
        let (replay, ok) = execute(&config, &settings, proof).await.unwrap();
        assert!(ok);
        assert_eq!(replay["task_id"], task_id);
        assert_eq!(replay["created"], false);

        // The same id naming different work is refused before any write.
        let mismatch = Proof::sign(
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
            execute(&config, &settings, mismatch).await.unwrap(),
            refused("invalid_delivery")
        );

        // The stranger's proof names the stranger, whose settings hold the same project
        // but whose delivery id is their own; it is a different admission, not a replay.
        let (stranger_task, ok) = execute(
            &config,
            &settings,
            submit_proof(&stranger, coordinator, "delivery-1"),
        )
        .await
        .unwrap();
        assert!(ok);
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
        let proof = Proof::sign(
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
        assert_eq!(
            execute(&config, &settings, proof).await.unwrap(),
            refused("forbidden")
        );
    }

    #[tokio::test]
    async fn reply_lands_once_and_only_for_the_owner() {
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
        let task = state
            .create(
                TaskDraft {
                    intent: "answer me".into(),
                    project: Project::new("reply-fixture"),
                    operator_id: owner_id.clone(),
                    operator_label: "owner".into(),
                    host: "test-host".into(),
                    agent_kind: None,
                    agent_conversation_id: None,
                },
                None,
                &[],
            )
            .await
            .unwrap();
        let (_, thread_id) = state
            .open_thread(
                &task.id,
                ThreadKind::BlockingQuestion,
                "What colour?",
                "Pick one",
                None,
            )
            .await
            .unwrap();
        let reply = |key: &SecretKey, reply_id: &str, body: &str| {
            Proof::sign(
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
        let (first, ok) = execute(&config, &settings, reply(&owner, "reply-1", "blue"))
            .await
            .unwrap();
        assert!(ok);
        assert_eq!(first["status"], "task_replied");
        assert_eq!(first["reply_id"], "reply-1");

        // A replay under the same id and body is the same message.
        let (replay, ok) = execute(&config, &settings, reply(&owner, "reply-1", "blue"))
            .await
            .unwrap();
        assert!(ok);
        assert_eq!(replay, first);

        // The same id with different words is refused.
        assert_eq!(
            execute(&config, &settings, reply(&owner, "reply-1", "red"))
                .await
                .unwrap(),
            refused("forbidden")
        );

        // Another operator's proof never reaches this task.
        assert_eq!(
            execute(&config, &settings, reply(&stranger, "reply-2", "green"))
                .await
                .unwrap(),
            refused("forbidden")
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

        // A status proof presented on the submit route is refused by the route check.
        let status = Proof::sign(
            &owner,
            coordinator,
            Payload::Status(Status {
                task_id: "task-1".into(),
            }),
            now(),
        )
        .unwrap();
        assert_eq!(
            operator_route_check(Action::Submit, &status),
            Some(refused("invalid_proof"))
        );

        // A worker signature is not an operator proof.
        let mut worker = serde_json::to_value(submit_proof(&owner, coordinator, "d")).unwrap();
        worker["signature"] =
            serde_json::to_value(owner.sign(b"altitude-https-worker:v1\nregister")).unwrap();
        let worker: Proof = serde_json::from_value(worker).unwrap();
        assert_eq!(
            execute(&config, &settings, worker).await.unwrap(),
            refused("invalid_proof")
        );

        // Another coordinator's audience is refused.
        let elsewhere = SecretKey::generate().public();
        assert_eq!(
            execute(
                &config,
                &settings,
                submit_proof(&owner, elsewhere, "delivery-1")
            )
            .await
            .unwrap(),
            refused("invalid_proof")
        );

        // An expired proof has no second life.
        let expired = Proof::sign(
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
        assert_eq!(
            execute(&config, &settings, expired).await.unwrap(),
            refused("invalid_proof")
        );
    }

    // The route check the versioned envelope applies before the operator handler runs.
    fn operator_route_check(expected: Action, proof: &Proof) -> Option<(Value, bool)> {
        (proof.payload().action() != expected).then(|| refused("invalid_proof"))
    }
}
