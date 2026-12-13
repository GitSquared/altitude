use std::{
    error::Error,
    time::{SystemTime, UNIX_EPOCH},
};

use iroh::{EndpointId, Signature};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{config::Config, remote::identity::InstallationKey, task::TaskState};

use super::settings::ServeSettings;

const MAX_PROOF_LIFETIME_SECONDS: u64 = 30;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Proof {
    audience: EndpointId,
    operator: EndpointId,
    task_id: String,
    expires_at: u64,
    signature: Signature,
}

impl Proof {
    fn signing_bytes(&self) -> Vec<u8> {
        format!(
            "altitude-https-operator:v1\ntask_status\n{}\n{}\n{}\n{}",
            self.audience, self.operator, self.expires_at, self.task_id
        )
        .into_bytes()
    }

    fn authenticate(&self, expected_audience: EndpointId, now: u64) -> Option<EndpointId> {
        if self.audience != expected_audience
            || self.expires_at <= now
            || self.expires_at - now > MAX_PROOF_LIFETIME_SECONDS
            || self.task_id.is_empty()
            || self.task_id.len() > 128
            || !self.task_id.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return None;
        }
        self.operator
            .verify(&self.signing_bytes(), &self.signature)
            .ok()
            .map(|()| self.operator)
    }
}

// Read-only signed inputs and their responses must not be logged or shared-cached.
pub(super) async fn execute(
    config: &Config,
    settings: &ServeSettings,
    proof: Proof,
) -> Result<(Value, bool), Box<dyn Error>> {
    let key = InstallationKey::load_existing(&config.data_dir().join("identity.key"))
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let Some(operator) = proof.authenticate(key.id(), now) else {
        return Ok((
            json!({"status":"input_refused","reason":"invalid_proof"}),
            false,
        ));
    };
    let state = TaskState::open_read_only(config, settings.store.as_ref()).await?;
    let owner = operator.to_string();
    let task = state.operator_status(&proof.task_id, &owner).await?;
    Ok(match task {
        Some(task) => (json!({"status":"task_status","task":task}), true),
        None => (json!({"status":"not_found"}), true),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{project::Project, task::TaskDraft};
    use iroh::SecretKey;

    fn invoke_native(
        binary: &std::ffi::OsStr,
        root: &std::path::Path,
        proof: &Proof,
    ) -> (bool, serde_json::Value) {
        invoke_native_in_store(binary, root, proof, None)
    }

    fn invoke_native_in_store(
        binary: &std::ffi::OsStr,
        root: &std::path::Path,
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

    #[tokio::test]
    async fn operator_status_owner_scope_and_native_contract() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let config = Config::at(root.join("config"), root.join("data"), root.join("cache")).serve();
        let settings_path = config.serve_settings_path();
        let key_path = config.data_dir().join("identity.key");
        let binary = std::env::var_os("ALTITUDE_OPERATOR_CLI_PROOF");
        let owner = SecretKey::generate();
        let other = SecretKey::generate();
        let signed = |key: &SecretKey, audience, task_id: &str| {
            let expires_at = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs()
                + 30;
            let mut proof = Proof {
                operator: key.public(),
                audience,
                task_id: task_id.to_owned(),
                expires_at,
                signature: key.sign(b"placeholder"),
            };
            proof.signature = key.sign(&proof.signing_bytes());
            proof
        };
        let invented = other.public();
        if let Some(binary) = &binary {
            assert_eq!(
                invoke_native(binary, root, &signed(&owner, invented, "missing")),
                (false, json!({"status":"unavailable","version":1}))
            );
            assert!(!settings_path.exists());
        }
        let settings = ServeSettings::load_or_create(&settings_path).unwrap();
        assert!(
            execute(&config, &settings, signed(&owner, invented, "missing"))
                .await
                .is_err()
        );
        assert!(!key_path.exists());
        let coordinator = InstallationKey::load_or_create(key_path).unwrap().id();
        assert!(
            execute(&config, &settings, signed(&owner, coordinator, "missing"))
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
        let mut tampered = signed(&owner, coordinator, &task.id);
        tampered.task_id = "missing".to_owned();
        let mut wrong_role = signed(&owner, coordinator, &task.id);
        wrong_role.signature = owner.sign(b"altitude-https-worker:v1\nheartbeat");
        let mut expired = signed(&owner, coordinator, &task.id);
        expired.expires_at = 0;
        expired.signature = owner.sign(&expired.signing_bytes());
        let cases = [
            (signed(&owner, coordinator, &task.id), expected, true),
            (signed(&other, coordinator, &task.id), missing.clone(), true),
            (
                signed(&owner, coordinator, "missing"),
                missing.clone(),
                true,
            ),
            (signed(&owner, invented, &task.id), rejected.clone(), false),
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
                execute(&config, &settings, proof).await.unwrap(),
                (expected, success)
            );
        }
        let database = crate::db::Database::open(&config).await.unwrap();
        for (index, (id, payload)) in status_events(other.public()).into_iter().enumerate() {
            sqlx::query("INSERT INTO task_event_logs (id, task_id, recorded_at_ms, payload) VALUES (?, ?, ?, ?)")
                .bind(id).bind(&task.id).bind(0_i64).bind(payload.to_string())
                .execute(database.pool()).await.unwrap();
            let expected = if index == 0 {
                paused_status(&task.id)
            } else {
                json!({"status":"task_status","task":{"task_id":task.id,"execution_status":"pending","pause_reason":null}})
            };
            let proof = signed(&owner, coordinator, &task.id);
            if let Some(binary) = &binary {
                let mut wire = expected.clone();
                wire["version"] = json!(1);
                assert_eq!(invoke_native(binary, root, &proof), (true, wire));
            }
            assert_eq!(
                execute(&config, &settings, proof).await.unwrap(),
                (expected, true)
            );
        }
        let foreign = signed(&other, coordinator, &task.id);
        if let Some(binary) = &binary {
            assert_eq!(
                invoke_native(binary, root, &foreign),
                (true, json!({"status":"not_found","version":1}))
            );
        }
        assert_eq!(
            execute(&config, &settings, foreign).await.unwrap(),
            (missing.clone(), true)
        );
        sqlx::query("DELETE FROM task_event_logs WHERE task_id = ? AND id IN ('fixture-status-paused', 'fixture-status-cleared', 'fixture-status-extra-intent')")
            .bind(&task.id).execute(database.pool()).await.unwrap();
        state.remove(&task.id).await.unwrap();
        assert_eq!(
            execute(&config, &settings, signed(&owner, coordinator, &task.id))
                .await
                .unwrap(),
            (missing, true)
        );
    }

    #[tokio::test]
    #[ignore = "requires an explicitly configured disposable loopback Postgres and native binary"]
    async fn operator_status_postgres_native_contract() {
        let binary = std::env::var_os("ALTITUDE_OPERATOR_CLI_PROOF")
            .expect("set ALTITUDE_OPERATOR_CLI_PROOF to the just-built binary");
        let dsn = std::env::var("ALTITUDE_OPERATOR_POSTGRES_TEST_DSN")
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
        std::fs::create_dir_all(config.serve_settings_path().parent().unwrap()).unwrap();
        std::fs::write(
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
            let expires_at = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs()
                + 30;
            let mut proof = Proof {
                operator: key.public(),
                audience: coordinator,
                task_id: task_id.to_owned(),
                expires_at,
                signature: key.sign(b"placeholder"),
            };
            proof.signature = key.sign(&proof.signing_bytes());
            invoke_native_in_store(&binary, root, &proof, Some(scoped.as_str()))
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
