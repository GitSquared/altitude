// The resident lifecycle over a real shared store. `serve_open_store` is driven in a
// child process against a Postgres store the parent seeds, and the parent asserts the
// store-wide owner is held, released on a clean stop, taken again on restart, and
// retained when recovery cannot settle. It runs only when `ALTITUDE_TEST_POSTGRES` is
// set, in a schema this test owns, and skips on a machine with no server.
#![allow(clippy::absolute_paths)]

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use uuid::Uuid;

use crate::config::Config;
use crate::instance;
use crate::project::Project;
use crate::task::{TaskDraft, TaskExecutionStatus, TaskHistoryEvent, TaskState};

use super::settings::{ServeSettings, WorkersSettings};

const DSN_ENV: &str = "ALTITUDE_TEST_RESIDENT_DSN";
const SCHEMA_ENV: &str = "ALTITUDE_TEST_RESIDENT_SCHEMA";
const ROOT_ENV: &str = "ALTITUDE_TEST_RESIDENT_ROOT";
const PHASE_ENV: &str = "ALTITUDE_TEST_RESIDENT_PHASE";

fn draft(host: &str) -> TaskDraft {
    TaskDraft {
        intent: "prove the resident owns the store".to_owned(),
        project: Project::new("resident-ownership"),
        operator_id: "operator-1".to_owned(),
        operator_label: "Gaby".to_owned(),
        host: host.to_owned(),
        agent_kind: None,
        agent_conversation_id: None,
    }
}

// A store over a pool pinned to the fixture's own schema, so the proof never touches
// the default schema of the database the DSN names.
async fn store_for(dsn: &str, schema: &str) -> TaskState {
    let search_path = schema.to_owned();
    let options: PgConnectOptions = dsn.parse().expect("a postgres DSN");
    let pool = PgPoolOptions::new()
        .max_connections(4)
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
    sqlx::raw_sql(include_str!("../../../task/store/postgres_schema.sql"))
        .execute(&pool)
        .await
        .expect("the fixture schema");
    TaskState::postgres_for_test(pool)
}

fn spawn_resident(root: &Path, dsn: &str, schema: &str, phase: &str) -> (Child, PathBuf) {
    let log = root.join(format!("{phase}.log"));
    let stdout = fs::File::create(&log).expect("a child log");
    let stderr = stdout.try_clone().expect("a child log clone");
    let child = Command::new(env::current_exe().expect("the test executable"))
        .args([
            "resident_lifecycle_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(PHASE_ENV, phase)
        .env(ROOT_ENV, root)
        .env(SCHEMA_ENV, schema)
        .env(DSN_ENV, dsn)
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .spawn()
        .expect("the resident child");
    (child, log)
}

fn wait_for_line(log: &Path, needle: &str, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        if let Ok(contents) = fs::read_to_string(log)
            && contents.contains(needle)
        {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

fn stop(child: &mut Child) {
    // `kill` is a shell builtin here, not a binary, so go through the shell.
    let _ = Command::new("sh")
        .arg("-c")
        .arg(format!("kill -TERM {}", child.id()))
        .status();
    let _ = child.wait();
}

// The child half: the real resident startup and shutdown over the store the parent
// seeded. The phase only names the log; the store is the same for every phase.
#[tokio::test(flavor = "multi_thread")]
async fn resident_lifecycle_child() {
    if env::var_os(PHASE_ENV).is_none() {
        return;
    }
    let root = PathBuf::from(env::var(ROOT_ENV).expect("the fixture root"));
    let schema = env::var(SCHEMA_ENV).expect("the fixture schema");
    let dsn = env::var(DSN_ENV).expect("the fixture DSN");
    let config = Config::at(root.join("config"), root.join("data"), root.join("cache")).serve();
    let settings = ServeSettings {
        // Port 0 lets the resident bind an ephemeral port; the proof never connects.
        listen: "127.0.0.1:0".to_owned(),
        tracker: None,
        pause_delegated_work: false,
        // A worker fleet keeps the resident off the microVM host check without growing
        // a host until a task needs one.
        workers: Some(WorkersSettings {
            https_url: None,
            provision: "/bin/true".to_owned(),
            deprovision: "/bin/true".to_owned(),
            max: 1,
            provision_timeout_secs: 60,
            deprovision_timeout_secs: 60,
        }),
        checkpoints: None,
        store: None,
        caches: None,
    };
    let store = store_for(&dsn, &schema).await;
    // The production entry takes this lock before opening the store; the fixture owns
    // the store itself, so it takes the same lock around `serve_open_store`.
    let _instance = instance::Instance::claim(&config.database_path()).expect("the fixture lock");
    let result =
        super::run::serve_open_store(&config, &root.join("serve.toml"), &settings, None, store)
            .await;
    // Printed for the parent's wait, and kept in the log as evidence of the outcome.
    eprintln!("resident returned: {result:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_resident_holds_the_store_for_its_life() {
    let Ok(dsn) = env::var("ALTITUDE_TEST_POSTGRES") else {
        return;
    };
    let admin = sqlx::PgPool::connect(&dsn)
        .await
        .expect("the fixture server");
    let schema = format!("altitude_resident_lifecycle_{}", Uuid::new_v4().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await
        .expect("a fixture schema");
    let root = tempfile::tempdir().expect("the fixture root").keep();
    let store = store_for(&dsn, &schema).await;

    // A clean stop hands the store back and the next start takes it again.
    let (mut child, clean_log) = spawn_resident(&root, &dsn, &schema, "clean");
    assert!(
        wait_for_line(&clean_log, "Remote ready", Duration::from_secs(30)),
        "the resident did not reach ready: {}",
        fs::read_to_string(&clean_log).unwrap_or_default()
    );
    assert!(
        store
            .acquire_owner("resident-competitor")
            .await
            .expect("a read")
            .is_none(),
        "a competitor took the store while the resident held it"
    );
    stop(&mut child);
    let released = store
        .acquire_owner("resident-after-clean")
        .await
        .expect("a read")
        .expect("the resident did not hand the store back on a clean stop");
    released.release().await;
    let (mut restarted, restart_log) = spawn_resident(&root, &dsn, &schema, "restart");
    assert!(
        wait_for_line(&restart_log, "Remote ready", Duration::from_secs(30)),
        "the restarted resident did not reach ready: {}",
        fs::read_to_string(&restart_log).unwrap_or_default()
    );
    stop(&mut restarted);

    // A task whose workspace was never released keeps recovery incomplete. The resident
    // must not reach ready, and it must retain the store so a competitor cannot recover
    // around the unsettled work.
    let kept = store
        .create(draft("resident-ownership-host"), None, &[])
        .await
        .expect("a task")
        .id;
    store
        .append_events(
            &kept,
            &[
                TaskHistoryEvent::SandboxProvisioned {
                    has_sandbox: true,
                    sandbox_id: "sandbox-kept".to_owned(),
                },
                TaskHistoryEvent::ExecutionFailed {
                    execution_status: TaskExecutionStatus::Failed,
                    error: "kept for the proof".to_owned(),
                },
            ],
        )
        .await
        .expect("a kept workspace");
    let (mut unsettled, unsettled_log) = spawn_resident(&root, &dsn, &schema, "unsettled");
    // A named sandbox recovery waits out the worker reconnect window before it settles,
    // so this budget is longer than that window.
    let exited = wait_for_line(&unsettled_log, "resident returned", Duration::from_secs(60));
    if !exited {
        stop(&mut unsettled);
    }
    assert!(
        !fs::read_to_string(&unsettled_log)
            .unwrap_or_default()
            .contains("Remote ready"),
        "the resident opened admission over an unsettled workspace: {}",
        fs::read_to_string(&unsettled_log).unwrap_or_default()
    );
    assert!(
        store
            .acquire_owner("resident-after-unsettled")
            .await
            .expect("a read")
            .is_none(),
        "the resident handed the store on after an unsettled recovery"
    );

    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await
        .expect("the fixture schema is dropped");
}
