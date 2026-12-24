use std::error::Error;

use serde_json::{Value, json};

use crate::{config::Config, remote::operator_proof::Status, task::TaskState};

use super::settings::ServeSettings;

// Read-only signed inputs and their responses must not be logged or shared-cached. The
// caller has already authenticated the operator; this names the one task they own and
// the thread it is waiting on.
//
// SQL returns only the runnable facts, so the thread a client needs to reply in is read
// from the same shared thread projection both stores answer and is added here. The task
// is not re-projected and nothing is written.
pub(super) async fn execute(
    config: &Config,
    settings: &ServeSettings,
    owner: &str,
    status: &Status,
) -> Result<(Value, bool), Box<dyn Error>> {
    let state = TaskState::open_read_only(config, settings.store.as_ref()).await?;
    let task = state.operator_status(&status.task_id, owner).await?;
    Ok(match task {
        Some(task) => {
            let thread = state.leading_thread(task.task_id()).await?;
            (
                json!({"status":"task_status","task": task.with_thread(thread)}),
                true,
            )
        }
        None => (json!({"status":"not_found"}), true),
    })
}

#[cfg(test)]
mod tests {
    use super::super::operator;
    use super::*;
    use crate::remote::InstallationKey;
    use crate::remote::operator_proof::{Payload, Proof, Status};
    use crate::{
        db::Database,
        project::Project,
        task::{TaskDraft, ThreadKind},
    };
    use iroh::{EndpointId, SecretKey};
    use std::{
        env,
        ffi::OsStr,
        fs,
        path::Path,
        time::{SystemTime, UNIX_EPOCH},
    };
    fn invoke_native(binary: &OsStr, root: &Path, proof: &Proof) -> (bool, serde_json::Value) {
        invoke_native_in_store(binary, root, proof, None)
    }

    fn invoke_native_in_store(
        binary: &OsStr,
        root: &Path,
        proof: &Proof,
        postgres: Option<&str>,
    ) -> (bool, serde_json::Value) {
        use std::{
            io::Write,
            process::{Command, Stdio},
        };

        let mut command = Command::new(binary);
        if let Some(dsn) = postgres {
            command.env("ALTITUDE_OPERATOR_FIXTURE_SCOPE", dsn);
        }
        let mut child = command
            .args(["serve", "once", "--json"])
            .env("ALTITUDE_CONFIG_DIR", root.join("config"))
            .env("ALTITUDE_DATA_DIR", root.join("data"))
            .env("ALTITUDE_CACHE_DIR", root.join("cache"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start the native JSON command");
        let request = json!({
            "version": 1,
            "request": {"type": "operator_status", "proof": proof}
        });
        let packet = serde_json::to_vec(&request).unwrap();
        child.stdin.take().unwrap().write_all(&packet).unwrap();
        let output = child.wait_with_output().unwrap();
        let response: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("stdout is exactly one JSON document");
        assert_eq!(response["version"], 1);
        (output.status.success(), response)
    }

    // Projection-only test rows. A second intent models a historical import
    // anomaly. Its malformed payload must never be fully replayed by this read.
    fn status_events(other: EndpointId) -> [(&'static str, serde_json::Value); 3] {
        [
            (
                "fixture-status-paused",
                json!({
                    "type":"execution_paused",
                    "data":{"execution_status":"paused","execution_pause_reason":"awaiting_operator"}
                }),
            ),
            (
                "fixture-status-cleared",
                json!({
                    "type":"transfer_abandoned",
                    "data":{"execution_status":"pending","execution_pause_reason":null}
                }),
            ),
            (
                "fixture-status-extra-intent",
                json!({
                    "type":"intent_expressed","data":{"operator_id":other.to_string()}
                }),
            ),
        ]
    }

    fn paused_status(task_id: &str) -> serde_json::Value {
        json!({
            "status":"task_status",
            "task":{"task_id":task_id,"execution_status":"paused","pause_reason":"awaiting_operator"}
        })
    }

    fn proof(owner: &SecretKey, coordinator: EndpointId, task_id: &str) -> Proof {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        Proof::sign(
            owner,
            coordinator,
            Payload::Status(Status {
                task_id: task_id.to_owned(),
            }),
            now,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn operator_status_owner_scope_and_native_contract() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = Config::at(root.join("config"), root.join("data"), root.join("cache")).serve();
        let settings_path = config.serve_settings_path();
        let key_path = config.data_dir().join("identity.key");
        let binary = env::var_os("ALTITUDE_OPERATOR_CLI_PROOF");
        let owner = SecretKey::generate();
        let other = SecretKey::generate();
        let invented = other.public();
        if let Some(binary) = &binary {
            assert_eq!(
                invoke_native(binary, root, &proof(&owner, invented, "missing")),
                (false, json!({"status":"unavailable","version":1}))
            );
            assert!(!settings_path.exists());
        }
        let settings = ServeSettings::load_or_create(&settings_path).unwrap();
        assert!(
            operator::execute(&config, &settings, proof(&owner, invented, "missing"))
                .await
                .is_err()
        );
        assert!(!key_path.exists());
        let coordinator = InstallationKey::load_or_create(key_path).unwrap().id();
        assert!(
            operator::execute(&config, &settings, proof(&owner, coordinator, "missing"))
                .await
                .is_err()
        );
        assert!(!config.database_path().exists());
        let state = TaskState::open(&config, None).await.unwrap();
        let task = state
            .create(
                TaskDraft {
                    intent: "private task instructions".to_owned(),
                    project: Project::new("operator-status-fixture"),
                    operator_id: owner.public().to_string(),
                    operator_label: "private operator label".to_owned(),
                    host: "test-host".to_owned(),
                    agent_kind: None,
                    agent_conversation_id: None,
                },
                None,
                &[],
            )
            .await
            .unwrap();
        let expected = json!({
            "status":"task_status",
            "task":{"task_id":task.id,"execution_status":"pending","pause_reason":null}
        });
        let missing = json!({"status":"not_found"});
        let rejected = json!({"status":"input_refused","reason":"invalid_proof"});
        let mut tampered = json!(proof(&owner, coordinator, &task.id));
        tampered["payload"]["task_id"] = json!("missing");
        let tampered = serde_json::from_value(tampered).unwrap();
        let mut wrong_role = json!(proof(&owner, coordinator, &task.id));
        wrong_role["signature"] = json!(owner.sign(b"altitude-https-worker:v1\nregister"));
        let wrong_role = serde_json::from_value(wrong_role).unwrap();
        let expired = Proof::sign(
            &owner,
            coordinator,
            Payload::Status(Status {
                task_id: task.id.clone(),
            }),
            0,
        )
        .unwrap();
        let cases = [
            (proof(&owner, coordinator, &task.id), expected, true),
            (proof(&other, coordinator, &task.id), missing.clone(), true),
            (proof(&owner, coordinator, "missing"), missing.clone(), true),
            (proof(&owner, invented, &task.id), rejected.clone(), false),
            (tampered, rejected.clone(), false),
            (wrong_role, rejected.clone(), false),
            (expired, rejected, false),
        ];
        for (proof, expected, success) in cases {
            if let Some(binary) = &binary {
                let mut wire = expected.clone();
                wire["version"] = json!(1);
                assert_eq!(invoke_native(binary, root, &proof), (success, wire));
            }
            assert_eq!(
                operator::execute(&config, &settings, proof).await.unwrap(),
                (expected, success)
            );
        }
        let database = Database::open(&config).await.unwrap();
        for (index, (id, payload)) in status_events(other.public()).into_iter().enumerate() {
            sqlx::query("INSERT INTO task_event_logs (id, task_id, recorded_at_ms, payload) VALUES (?, ?, ?, ?)")
                .bind(id).bind(&task.id).bind(0_i64).bind(payload.to_string())
                .execute(database.pool()).await.unwrap();
            let expected = if index == 0 {
                paused_status(&task.id)
            } else {
                json!({"status":"task_status","task":{"task_id":task.id,"execution_status":"pending","pause_reason":null}})
            };
            let proof = proof(&owner, coordinator, &task.id);
            if let Some(binary) = &binary {
                let mut wire = expected.clone();
                wire["version"] = json!(1);
                assert_eq!(invoke_native(binary, root, &proof), (true, wire));
            }
            assert_eq!(
                operator::execute(&config, &settings, proof).await.unwrap(),
                (expected, true)
            );
        }
        let foreign = proof(&other, coordinator, &task.id);
        if let Some(binary) = &binary {
            assert_eq!(
                invoke_native(binary, root, &foreign),
                (true, json!({"status":"not_found","version":1}))
            );
        }
        assert_eq!(
            operator::execute(&config, &settings, foreign)
                .await
                .unwrap(),
            (missing.clone(), true)
        );
        sqlx::query("DELETE FROM task_event_logs WHERE task_id = ? AND id IN ('fixture-status-paused', 'fixture-status-cleared', 'fixture-status-extra-intent')")
            .bind(&task.id).execute(database.pool()).await.unwrap();
        state.remove(&task.id).await.unwrap();
        assert_eq!(
            operator::execute(&config, &settings, proof(&owner, coordinator, &task.id))
                .await
                .unwrap(),
            (missing, true)
        );
    }

    #[tokio::test]
    async fn operator_status_names_the_thread_the_operator_must_answer() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = Config::at(root.join("config"), root.join("data"), root.join("cache")).serve();
        let coordinator = InstallationKey::load_or_create(config.data_dir().join("identity.key"))
            .unwrap()
            .id();
        let settings = ServeSettings::load_or_create(&config.serve_settings_path()).unwrap();
        let owner = SecretKey::generate();
        let state = TaskState::open(&config, None).await.unwrap();
        let task = state
            .create(
                TaskDraft {
                    intent: "answer me".to_owned(),
                    project: Project::new("operator-thread-fixture"),
                    operator_id: owner.public().to_string(),
                    operator_label: "operator".to_owned(),
                    host: "test-host".to_owned(),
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
                ThreadKind::ReadyForReview,
                "Ready for review",
                "Look at this",
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            operator::execute(&config, &settings, proof(&owner, coordinator, &task.id))
                .await
                .unwrap(),
            (
                json!({
                    "status":"task_status",
                    "task":{
                        "task_id":task.id,
                        "execution_status":"pending",
                        "pause_reason":null,
                        "thread_id":thread_id,
                        "thread_kind":"ready_for_review"
                    }
                }),
                true
            )
        );
    }

    #[tokio::test]
    #[ignore = "requires an explicitly configured disposable loopback Postgres and native binary"]
    async fn operator_status_postgres_native_contract() {
        let binary = env::var_os("ALTITUDE_OPERATOR_CLI_PROOF")
            .expect("set ALTITUDE_OPERATOR_CLI_PROOF to the just-built binary");
        let dsn = env::var("ALTITUDE_OPERATOR_POSTGRES_TEST_DSN")
            .expect("set ALTITUDE_OPERATOR_POSTGRES_TEST_DSN to an isolated local test database");
        let mut scoped = url::Url::parse(&dsn).unwrap();
        assert!(matches!(
            scoped.host_str(),
            Some("127.0.0.1" | "[::1]" | "localhost")
        ));
        assert!(scoped.query_pairs().all(|(param, _)| param != "options"));
        let admin = sqlx::PgPool::connect(&dsn).await.unwrap();
        let schema = format!("operator_status_{}", uuid::Uuid::new_v4().simple());
        // The identifier is a fixed prefix plus UUID hex, never input SQL.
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

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = Config::at(root.join("config"), root.join("data"), root.join("cache")).serve();
        fs::create_dir_all(config.serve_settings_path().parent().unwrap()).unwrap();
        fs::write(
            config.serve_settings_path(),
            "listen = \"127.0.0.1:0\"\n[store]\nkind = \"postgres\"\nurl_env = \"ALTITUDE_OPERATOR_FIXTURE_SCOPE\"\n",
        ).unwrap();
        let coordinator = InstallationKey::load_or_create(config.data_dir().join("identity.key"))
            .unwrap()
            .id();
        let owner = SecretKey::generate();
        let stranger = SecretKey::generate();
        let state = TaskState::postgres_for_test(pool.clone());
        let task = state
            .create(
                TaskDraft {
                    intent: "private Postgres fixture instructions".to_owned(),
                    project: Project::new("operator-status-postgres"),
                    operator_id: owner.public().to_string(),
                    operator_label: "private operator label".to_owned(),
                    host: "test-host".to_owned(),
                    agent_kind: None,
                    agent_conversation_id: None,
                },
                None,
                &[],
            )
            .await
            .unwrap();
        let invoke = |key: &SecretKey, task_id: &str| {
            invoke_native_in_store(
                &binary,
                root,
                &proof(key, coordinator, task_id),
                Some(scoped.as_str()),
            )
        };
        let permitted = invoke(&owner, &task.id);
        let foreign = invoke(&stranger, &task.id);
        let missing = invoke(&owner, "missing");
        let mut sequence = Vec::new();
        for (id, payload) in status_events(stranger.public()) {
            sqlx::query("INSERT INTO task_event_logs (id, task_id, recorded_at_ms, payload) VALUES ($1, $2, $3, $4::jsonb)")
                .bind(id).bind(&task.id).bind(0_i64).bind(payload.to_string())
                .execute(&pool).await.unwrap();
            sequence.push(invoke(&owner, &task.id));
        }
        let after_extra_intent = invoke(&stranger, &task.id);
        sqlx::query("DELETE FROM task_event_logs WHERE task_id = $1 AND id IN ('fixture-status-paused', 'fixture-status-cleared', 'fixture-status-extra-intent')")
            .bind(&task.id).execute(&pool).await.unwrap();
        state.remove(&task.id).await.unwrap();
        let removed = invoke(&owner, &task.id);
        drop(state);
        pool.close().await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&admin)
            .await
            .unwrap();

        assert_eq!(
            permitted,
            (
                true,
                json!({
                    "version":1,"status":"task_status",
                    "task":{"task_id":task.id,"execution_status":"pending","pause_reason":null}
                })
            )
        );
        assert_eq!(missing, (true, json!({"status":"not_found","version":1})));
        let mut paused = paused_status(&task.id);
        paused["version"] = json!(1);
        assert_eq!(sequence, vec![(true, paused), permitted.clone(), permitted]);
        assert_eq!(after_extra_intent, missing);
        assert_eq!(foreign, missing);
        assert_eq!(removed, missing);
        assert!(!config.database_path().exists());
    }
}
