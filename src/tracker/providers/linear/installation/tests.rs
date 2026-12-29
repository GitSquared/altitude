use std::{
    env, fs,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use serde_json::json;
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use tokio::time::sleep;

use super::*;
use crate::config::Config;
use crate::remote::host::serve::settings::ServeSettings;
use crate::tracker::providers::linear::host::credentials_path;
use crate::tracker::providers::linear::settings::LinearSettings;

const CLIENT_ID: &str = "client-1";
const WORKSPACE: &str = "workspace-1";
const APP_USER: &str = "app-user-1";

fn credentials(access: &str, refresh: &str, expires_at_ms: i64) -> AppCredentials {
    credentials_for(access, refresh, expires_at_ms, WORKSPACE, APP_USER)
}

fn credentials_for(
    access: &str,
    refresh: &str,
    expires_at_ms: i64,
    workspace_id: &str,
    app_user_id: &str,
) -> AppCredentials {
    serde_json::from_value(json!({
        "access_token": access,
        "refresh_token": refresh,
        "expires_at_ms": expires_at_ms,
        "workspace_id": workspace_id,
        "workspace_name": "Workspace",
        "app_user_id": app_user_id,
    }))
    .expect("a Linear credential")
}

#[derive(Clone, Copy)]
enum Behavior {
    Rotate,
    Revoked,
    Transient,
}

struct FakeRefresher {
    calls: AtomicUsize,
    behavior: Mutex<Behavior>,
}

impl FakeRefresher {
    fn new(behavior: Behavior) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            behavior: Mutex::new(behavior),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl TokenRefresher for FakeRefresher {
    async fn refresh(&self, _current: &AppCredentials) -> Result<AppCredentials, TokenFailure> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let behavior = *self.behavior.lock().expect("the behavior lock");
        match behavior {
            Behavior::Rotate => {
                // Widen the window so a competing invocation really meets the lock.
                sleep(Duration::from_millis(50)).await;
                Ok(credentials(
                    "fresh-access",
                    "fresh-refresh",
                    now_ms() + 3_600_000,
                ))
            }
            Behavior::Revoked => Err(TokenFailure::Revoked("refused".into())),
            Behavior::Transient => Err(TokenFailure::Transient("network".into())),
        }
    }
}

// A provider that always rotates and records the refresh token each call was given,
// so a restart can be checked to present the token that is still stored.
struct RecordingRefresher {
    seen: Mutex<Vec<String>>,
}

impl RecordingRefresher {
    fn new() -> Self {
        Self {
            seen: Mutex::new(Vec::new()),
        }
    }

    fn seen(&self) -> Vec<String> {
        self.seen.lock().expect("the seen lock").clone()
    }
}

#[async_trait]
impl TokenRefresher for RecordingRefresher {
    async fn refresh(&self, current: &AppCredentials) -> Result<AppCredentials, TokenFailure> {
        self.seen
            .lock()
            .expect("the seen lock")
            .push(current.refresh_token().to_owned());
        Ok(credentials(
            "recovered-access",
            "recovered-refresh",
            now_ms() + 3_600_000,
        ))
    }
}

#[test]
fn refresh_is_due_only_inside_the_margin() {
    assert!(!is_due(10_000, 0, 5_000));
    assert!(is_due(4_000, 0, 5_000));
    assert!(is_due(5_000, 0, 5_000));
    assert!(!is_due(5_001, 0, 5_000));
}

async fn isolated_postgres() -> Option<(PgPool, String, DurableInstallation)> {
    let url = env::var("ALTITUDE_TEST_POSTGRES").ok()?;
    let admin = PgPool::connect(&url).await.expect("the fixture server");
    let schema = format!("altitude_alt111_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await
        .expect("a fixture schema");
    let search_path = schema.clone();
    let options: PgConnectOptions = url.parse().expect("a postgres DSN");
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .after_connect(move |connection, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "SET search_path TO {search_path}"
                )))
                .execute(connection)
                .await?;
                Ok(())
            })
        })
        .connect_with(options)
        .await
        .expect("a pool for the fixture schema");
    sqlx::raw_sql(include_str!("../../../../task/store/postgres_schema.sql"))
        .execute(&pool)
        .await
        .expect("the fixture schema");
    Some((admin, schema, DurableInstallation::from_pool(pool)))
}

async fn drop_schema(admin: &PgPool, schema: &str) {
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(admin)
        .await
        .expect("the fixture schema is dropped");
}

fn serve_settings() -> ServeSettings {
    ServeSettings {
        tracker: Some(LinearSettings {
            client_id: CLIENT_ID.to_owned(),
            public_url: "https://alt111.example.com".to_owned(),
            listen: "127.0.0.1:0".to_owned(),
            client_secret: Some("fixture-secret".to_owned()),
            webhook_secret: None,
            client_secret_env: "ALT111_CLIENT_SECRET".to_owned(),
            webhook_secret_env: "ALT111_WEBHOOK_SECRET".to_owned(),
        }),
        ..ServeSettings::default()
    }
}

#[tokio::test]
async fn a_cold_boot_reads_the_imported_installation_without_the_file() {
    let Some((admin, schema, durable)) = isolated_postgres().await else {
        return;
    };
    let root = tempfile::tempdir().expect("a temp root");
    let config = Config::at(
        root.path().join("config"),
        root.path().join("data"),
        root.path().join("cache"),
    );
    let path = credentials_path(&config);
    fs::create_dir_all(path.parent().expect("a parent")).expect("the credential directory");
    let file = credentials("file-access", "file-refresh", now_ms() + 3_600_000);
    fs::write(&path, serde_json::to_vec(&file).expect("encoded")).expect("the local file");
    let settings = serve_settings();

    let first = current_credentials(&durable, &config, &settings)
        .await
        .expect("the first boot");
    assert_eq!(first.access_token(), "file-access");
    assert!(
        durable.load(CLIENT_ID).await.expect("read").is_some(),
        "the local file was imported into the durable store"
    );

    // The file is gone on the next cold boot; the durable installation answers.
    fs::remove_file(&path).expect("remove the file");
    let second = current_credentials(&durable, &config, &settings)
        .await
        .expect("the cold boot");
    assert_eq!(second.access_token(), "file-access");
    drop_schema(&admin, &schema).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_refresh_rotates_once_and_fences() {
    let Some((admin, schema, durable)) = isolated_postgres().await else {
        return;
    };
    let expired = credentials("old-access", "old-refresh", now_ms() - 1_000);
    durable
        .save(CLIENT_ID, &expired, InstallEdge::Insert, now_ms())
        .await
        .expect("seed the installation");
    let refresher = FakeRefresher::new(Behavior::Rotate);
    let (left, right) = tokio::join!(
        durable.refresh(CLIENT_ID, WORKSPACE, APP_USER, &refresher, now_ms()),
        durable.refresh(CLIENT_ID, WORKSPACE, APP_USER, &refresher, now_ms()),
    );
    let left = left.expect("the left refresh");
    let right = right.expect("the right refresh");
    assert_eq!(refresher.calls(), 1, "one refresh between two invocations");
    let refreshed = matches!(&left, RefreshOutcome::Refreshed { .. }) as usize
        + matches!(&right, RefreshOutcome::Refreshed { .. }) as usize;
    assert_eq!(refreshed, 1, "exactly one invocation rotated the pair");
    let revision = match (&left, &right) {
        (RefreshOutcome::Refreshed { revision }, _)
        | (_, RefreshOutcome::Refreshed { revision }) => *revision,
        _ => unreachable!("one invocation refreshed"),
    };
    assert_eq!(revision, 2, "the rotation advanced the fence");
    let stored = durable
        .load(CLIENT_ID)
        .await
        .expect("read the installation")
        .expect("installed");
    assert_eq!(stored.credentials.access_token(), "fresh-access");
    assert_eq!(stored.revision, 2, "the rotation advanced the fence");
    assert!(!stored.needs_reinstall);

    // A writer whose read is older than the stored pair cannot overwrite it.
    let stale = durable
        .save(
            CLIENT_ID,
            &credentials("stale-access", "stale-refresh", now_ms() + 3_600_000),
            InstallEdge::Match(1),
            now_ms(),
        )
        .await
        .expect("a fenced write");
    assert!(matches!(stale, SaveOutcome::Stale { current: 2 }));
    assert_eq!(
        durable
            .load(CLIENT_ID)
            .await
            .expect("read")
            .expect("installed")
            .credentials
            .access_token(),
        "fresh-access"
    );
    drop_schema(&admin, &schema).await;
}

#[tokio::test]
async fn a_refused_refresh_is_recorded_and_not_retried() {
    let Some((admin, schema, durable)) = isolated_postgres().await else {
        return;
    };
    durable
        .save(
            CLIENT_ID,
            &credentials("old-access", "old-refresh", now_ms() - 1_000),
            InstallEdge::Insert,
            now_ms(),
        )
        .await
        .expect("seed the installation");
    let refresher = FakeRefresher::new(Behavior::Revoked);
    assert!(matches!(
        durable
            .refresh(CLIENT_ID, WORKSPACE, APP_USER, &refresher, now_ms())
            .await,
        Ok(RefreshOutcome::Revoked)
    ));
    assert_eq!(refresher.calls(), 1);
    let stored = durable
        .load(CLIENT_ID)
        .await
        .expect("read")
        .expect("installed");
    assert!(stored.needs_reinstall);
    // Once recorded, a later boot fails closed without asking the provider again.
    assert!(matches!(
        durable
            .refresh(CLIENT_ID, WORKSPACE, APP_USER, &refresher, now_ms())
            .await,
        Ok(RefreshOutcome::Revoked)
    ));
    assert_eq!(refresher.calls(), 1, "a recorded refusal is not retried");
    drop_schema(&admin, &schema).await;
}

#[tokio::test]
async fn a_transient_refresh_leaves_the_pair_for_a_later_boot() {
    let Some((admin, schema, durable)) = isolated_postgres().await else {
        return;
    };
    durable
        .save(
            CLIENT_ID,
            &credentials("old-access", "old-refresh", now_ms() - 1_000),
            InstallEdge::Insert,
            now_ms(),
        )
        .await
        .expect("seed the installation");
    let refresher = FakeRefresher::new(Behavior::Transient);
    assert!(matches!(
        durable
            .refresh(CLIENT_ID, WORKSPACE, APP_USER, &refresher, now_ms())
            .await,
        Ok(RefreshOutcome::Failed { .. })
    ));
    let stored = durable
        .load(CLIENT_ID)
        .await
        .expect("read")
        .expect("installed");
    assert_eq!(stored.revision, 1, "a failed exchange wrote nothing");
    assert_eq!(stored.credentials.access_token(), "old-access");
    assert!(!stored.needs_reinstall);
    drop_schema(&admin, &schema).await;
}

#[tokio::test]
async fn insert_leaves_an_existing_installation_and_replace_advances_it() {
    let Some((admin, schema, durable)) = isolated_postgres().await else {
        return;
    };
    assert!(matches!(
        durable
            .save(
                CLIENT_ID,
                &credentials("first", "first-refresh", now_ms() + 3_600_000),
                InstallEdge::Insert,
                now_ms()
            )
            .await,
        Ok(SaveOutcome::Written { revision: 1 })
    ));
    assert!(matches!(
        durable
            .save(
                CLIENT_ID,
                &credentials("second", "second-refresh", now_ms() + 3_600_000),
                InstallEdge::Insert,
                now_ms()
            )
            .await,
        Ok(SaveOutcome::AlreadyInstalled)
    ));
    assert_eq!(
        durable
            .load(CLIENT_ID)
            .await
            .expect("read")
            .expect("installed")
            .credentials
            .access_token(),
        "first",
        "an insert never clobbers the installed pair"
    );
    assert!(matches!(
        durable
            .save(
                CLIENT_ID,
                &credentials("second", "second-refresh", now_ms() + 3_600_000),
                InstallEdge::Match(1),
                now_ms()
            )
            .await,
        Ok(SaveOutcome::Written { revision: 2 })
    ));
    assert_eq!(
        durable
            .load(CLIENT_ID)
            .await
            .expect("read")
            .expect("installed")
            .credentials
            .access_token(),
        "second"
    );
    drop_schema(&admin, &schema).await;
}

#[tokio::test]
async fn a_failed_write_after_rotation_recovers_on_restart_with_the_old_token() {
    let Some((admin, schema, durable)) = isolated_postgres().await else {
        return;
    };
    durable
        .save(
            CLIENT_ID,
            &credentials("old-access", "old-refresh", now_ms() - 1_000),
            InstallEdge::Insert,
            now_ms(),
        )
        .await
        .expect("seed the installation");
    let refresher = RecordingRefresher::new();

    // The provider rotates, but the database write fails before it commits. Nothing
    // is atomic across the provider and the store, so the old pair is expected to
    // remain and the recovery depends on the provider's old-token grace.
    sqlx::raw_sql(
        r#"
CREATE OR REPLACE FUNCTION altitude_fail_linear_update() RETURNS trigger LANGUAGE plpgsql AS
$$ BEGIN RAISE EXCEPTION 'simulated write failure'; END $$;
CREATE TRIGGER altitude_fail_linear_update BEFORE UPDATE ON linear_installation
FOR EACH ROW EXECUTE FUNCTION altitude_fail_linear_update();
"#,
    )
    .execute(durable.pool())
    .await
    .expect("the failure trigger");
    assert!(
        durable
            .refresh(CLIENT_ID, WORKSPACE, APP_USER, &refresher, now_ms())
            .await
            .is_err(),
        "the write must fail"
    );

    let stored = durable
        .load(CLIENT_ID)
        .await
        .expect("read")
        .expect("installed");
    assert_eq!(stored.revision, 1, "no partial write landed");
    assert_eq!(stored.credentials.refresh_token(), "old-refresh");
    assert!(!stored.needs_reinstall);

    // Restart after the failed write. The provider still accepts the stored token
    // (grace), so the pair is recovered and persisted.
    sqlx::query("DROP TRIGGER altitude_fail_linear_update ON linear_installation")
        .execute(durable.pool())
        .await
        .expect("drop the trigger");
    assert!(matches!(
        durable
            .refresh(CLIENT_ID, WORKSPACE, APP_USER, &refresher, now_ms())
            .await,
        Ok(RefreshOutcome::Refreshed { revision: 2 })
    ));
    assert_eq!(
        refresher.seen(),
        vec!["old-refresh".to_owned(), "old-refresh".to_owned()],
        "both the failed and the recovery attempt presented the stored token"
    );
    assert_eq!(
        durable
            .load(CLIENT_ID)
            .await
            .expect("read")
            .expect("installed")
            .credentials
            .refresh_token(),
        "recovered-refresh"
    );
    drop_schema(&admin, &schema).await;
}

#[tokio::test]
async fn a_replacement_with_another_identity_is_refused_without_a_provider_call() {
    let Some((admin, schema, durable)) = isolated_postgres().await else {
        return;
    };
    let authorized = credentials("old-access", "old-refresh", now_ms() - 1_000);
    durable
        .save(CLIENT_ID, &authorized, InstallEdge::Insert, now_ms())
        .await
        .expect("seed the installation the request was authorized against");

    // An operator reinstalls a different workspace/app under the same client id while
    // the request is in flight.
    durable
        .save(
            CLIENT_ID,
            &credentials_for(
                "other-access",
                "other-refresh",
                now_ms() - 1_000,
                "other-workspace",
                "other-app-user",
            ),
            InstallEdge::Match(1),
            now_ms(),
        )
        .await
        .expect("the replacement");

    let refresher = FakeRefresher::new(Behavior::Rotate);
    assert!(matches!(
        durable
            .refresh(CLIENT_ID, WORKSPACE, APP_USER, &refresher, now_ms())
            .await,
        Ok(RefreshOutcome::Foreign)
    ));
    assert_eq!(
        refresher.calls(),
        0,
        "a mismatched identity never reaches the provider"
    );
    let stored = durable
        .load(CLIENT_ID)
        .await
        .expect("read")
        .expect("installed");
    assert_eq!(stored.credentials.workspace_id, "other-workspace");
    assert_eq!(stored.revision, 2, "the replacement is untouched");
    drop_schema(&admin, &schema).await;
}
