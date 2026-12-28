use std::env;

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use uuid::Uuid;

use super::{ResidentOwnership, recovery_is_complete};
use crate::project::Project;
use crate::task::{TaskDraft, TaskHistoryEvent, TaskState};

async fn isolated_postgres() -> Option<(sqlx::PgPool, String, TaskState)> {
    let Ok(url) = env::var("ALTITUDE_TEST_POSTGRES") else {
        return None;
    };
    let admin = sqlx::PgPool::connect(&url)
        .await
        .expect("the fixture server");
    let schema = format!("altitude_alt97_{}", Uuid::new_v4().simple());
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
    Some((admin, schema, TaskState::postgres_for_test(pool)))
}

async fn drop_schema(admin: &sqlx::PgPool, schema: &str) {
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(admin)
        .await
        .expect("the fixture schema is dropped");
}

fn draft(host: &str) -> TaskDraft {
    TaskDraft {
        intent: "prove the resident owns the store".to_owned(),
        project: Project::new("alt97"),
        operator_id: "operator-1".to_owned(),
        operator_label: "Operator".to_owned(),
        host: host.to_owned(),
        agent_kind: None,
        agent_conversation_id: None,
    }
}

async fn keep_a_workspace(state: &TaskState) -> String {
    let id = state
        .create(draft("alt97-host"), None, &[])
        .await
        .expect("a task")
        .id;
    state
        .append_events(
            &id,
            &[TaskHistoryEvent::SandboxProvisioned {
                has_sandbox: true,
                sandbox_id: "sandbox-kept".to_owned(),
            }],
        )
        .await
        .expect("a kept workspace");
    id
}

#[tokio::test]
async fn a_clean_stop_hands_the_store_back() {
    let Some((admin, schema, store)) = isolated_postgres().await else {
        return;
    };
    assert!(
        recovery_is_complete(&store, &[]).await.expect("the gate"),
        "an empty store is settled, so admission may open"
    );
    let held = ResidentOwnership::take(&store, "alt97-first")
        .await
        .expect("the first owner takes the store");
    assert!(
        ResidentOwnership::take(&store, "alt97-second")
            .await
            .is_err(),
        "a competitor is refused while the store is held"
    );
    held.release().await.expect("owner released");
    let restarted = ResidentOwnership::take(&store, "alt97-restart")
        .await
        .expect("the store is free after a clean stop");
    restarted.release().await.expect("owner released");

    let unverified = ResidentOwnership::take(&store, "alt97-unverified")
        .await
        .expect("take the store before the drain error");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "ALTER TABLE {schema}.tasks RENAME TO tasks_unavailable"
    )))
    .execute(&admin)
    .await
    .expect("disable the fixture's settlement read");
    assert!(unverified.verify_drained(&store, true).await.is_err());
    drop(unverified);
    assert_eq!(
        store
            .held_owner()
            .await
            .expect("ownership stays readable")
            .map(|(owner, _)| owner),
        Some("alt97-unverified".to_owned())
    );
    assert!(
        store
            .acquire_owner("alt97-after-error")
            .await
            .expect("ownership can still be checked")
            .is_none()
    );

    drop_schema(&admin, &schema).await;
}

#[tokio::test]
async fn unsettled_work_keeps_admission_closed_and_ownership() {
    let Some((admin, schema, store)) = isolated_postgres().await else {
        return;
    };
    keep_a_workspace(&store).await;
    assert!(
        !recovery_is_complete(&store, &[]).await.expect("the gate"),
        "a store still owing a workspace is not settled"
    );
    let held = ResidentOwnership::take(&store, "alt97-dirty")
        .await
        .expect("the owner takes the store");
    drop(held);
    assert!(
        ResidentOwnership::take(&store, "alt97-competitor")
            .await
            .is_err(),
        "a retained store refuses a competing coordinator"
    );

    drop_schema(&admin, &schema).await;
}
