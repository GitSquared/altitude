use sqlx::{PgPool, SqlitePool};
use uuid::Uuid;

use super::TaskState;

pub(crate) struct Scope<'a> {
    pub worker: &'a str,
    pub coordinator: &'a str,
    pub key: &'a str,
    pub now: i64,
}

pub(crate) type Delivery = (String, String, String);
const DELIVER_MS: i64 = 10_000;
#[cfg(test)]
const RETAIN_MS: i64 = 60_000;

macro_rules! backend {
    ($module:ident, $pool:ty, $marker:literal) => {
        mod $module {
            use super::*;

            #[cfg(test)]
            pub(super) async fn enqueue(
                pool: &$pool,
                scope: &Scope<'_>,
                probe: &str,
                sandbox: &str,
            ) -> Result<bool, sqlx::Error> {
                let sql = concat!(
                    "INSERT INTO worker_probe
                     (worker, coordinator, endpoint_key, probe_id, sandbox_id, deadline_ms)
                     SELECT worker, coordinator, endpoint_key, ", $marker, "5, ", $marker, "6, ", $marker, "7
                     FROM worker_admission
                     WHERE worker = ", $marker, "1 AND coordinator = ", $marker, "2
                       AND endpoint_key = ", $marker, "3 AND lease_expiry_ms > ", $marker, "4
                     ON CONFLICT (worker, coordinator) DO UPDATE SET
                         endpoint_key = excluded.endpoint_key, probe_id = excluded.probe_id,
                         sandbox_id = excluded.sandbox_id, deadline_ms = excluded.deadline_ms,
                         delivery_id = NULL, delivery_expiry_ms = 0, result = NULL
                     WHERE worker_probe.deadline_ms <= ", $marker, "4"
                );
                let affected = sqlx::query(sql)
                    .bind(scope.worker).bind(scope.coordinator).bind(scope.key).bind(scope.now)
                    .bind(probe).bind(sandbox).bind(scope.now + RETAIN_MS)
                    .execute(pool).await?.rows_affected();
                Ok(affected == 1)
            }

            pub(super) async fn pending(
                pool: &$pool,
                scope: &Scope<'_>,
            ) -> Result<bool, sqlx::Error> {
                let sql = concat!(
                    "SELECT 1 FROM worker_probe
                     WHERE worker = ", $marker, "1 AND coordinator = ", $marker, "2
                      AND endpoint_key = ", $marker, "3 AND deadline_ms > ", $marker, "4
                      AND result IS NULL
                      AND EXISTS (SELECT 1 FROM worker_admission a
                        WHERE a.worker = worker_probe.worker AND a.coordinator = worker_probe.coordinator
                          AND a.endpoint_key = worker_probe.endpoint_key AND a.lease_expiry_ms > ", $marker, "4)"
                );
                let pending: Option<i32> = sqlx::query_scalar(sql)
                    .bind(scope.worker).bind(scope.coordinator).bind(scope.key).bind(scope.now)
                    .fetch_optional(pool).await?;
                Ok(pending.is_some())
            }

            pub(super) async fn claim(
                pool: &$pool,
                scope: &Scope<'_>,
            ) -> Result<Option<Delivery>, sqlx::Error> {
                let sql = concat!(
                    "UPDATE worker_probe SET
                       delivery_id = CASE WHEN delivery_expiry_ms > ", $marker, "4
                                         THEN delivery_id ELSE ", $marker, "5 END,
                       delivery_expiry_ms = CASE WHEN delivery_expiry_ms > ", $marker, "4
                                                THEN delivery_expiry_ms ELSE ", $marker, "6 END
                     WHERE worker = ", $marker, "1 AND coordinator = ", $marker, "2
                      AND endpoint_key = ", $marker, "3 AND deadline_ms > ", $marker, "4
                      AND result IS NULL
                      AND EXISTS (SELECT 1 FROM worker_admission a
                        WHERE a.worker = worker_probe.worker AND a.coordinator = worker_probe.coordinator
                          AND a.endpoint_key = worker_probe.endpoint_key AND a.lease_expiry_ms > ", $marker, "4)
                     RETURNING probe_id, sandbox_id, delivery_id"
                );
                sqlx::query_as(sql)
                    .bind(scope.worker).bind(scope.coordinator).bind(scope.key).bind(scope.now)
                    .bind(Uuid::new_v4().to_string()).bind(scope.now + DELIVER_MS)
                    .fetch_optional(pool).await
            }

            #[cfg(test)]
            pub(super) async fn result(
                pool: &$pool,
                scope: &Scope<'_>,
                probe: &str,
            ) -> Result<Option<bool>, sqlx::Error> {
                let sql = concat!(
                    "SELECT result FROM worker_probe
                     WHERE worker = ", $marker, "1 AND coordinator = ", $marker, "2
                      AND endpoint_key = ", $marker, "3 AND deadline_ms > ", $marker, "4
                      AND probe_id = ", $marker, "5 AND result IS NOT NULL"
                );
                let value: Option<i64> = sqlx::query_scalar(sql)
                    .bind(scope.worker).bind(scope.coordinator).bind(scope.key).bind(scope.now)
                    .bind(probe).fetch_optional(pool).await?;
                Ok(value.map(|present| present != 0))
            }

            pub(super) async fn complete(
                pool: &$pool,
                scope: &Scope<'_>,
                probe: &str,
                receipt: &str,
                present: bool,
            ) -> Result<bool, sqlx::Error> {
                let sql = concat!(
                    "UPDATE worker_probe SET result = ", $marker, "7
                     WHERE worker = ", $marker, "1 AND coordinator = ", $marker, "2
                      AND endpoint_key = ", $marker, "3 AND deadline_ms > ", $marker, "4
                      AND probe_id = ", $marker, "5 AND delivery_id = ", $marker, "6
                      AND ((result IS NULL AND delivery_expiry_ms > ", $marker, "4) OR result = ", $marker, "7)
                      AND EXISTS (SELECT 1 FROM worker_admission a
                        WHERE a.worker = worker_probe.worker AND a.coordinator = worker_probe.coordinator
                          AND a.endpoint_key = worker_probe.endpoint_key AND a.lease_expiry_ms > ", $marker, "4)"
                );
                let affected = sqlx::query(sql)
                    .bind(scope.worker).bind(scope.coordinator).bind(scope.key).bind(scope.now)
                    .bind(probe).bind(receipt).bind(i64::from(present))
                    .execute(pool).await?.rows_affected();
                Ok(affected == 1)
            }
        }
    };
}

backend!(sqlite, SqlitePool, "?");
backend!(postgres, PgPool, "$");

impl TaskState {
    #[cfg(test)]
    pub(super) async fn queue_worker_probe(
        &self,
        scope: &Scope<'_>,
        probe: &str,
        sandbox: &str,
    ) -> Result<bool, sqlx::Error> {
        match self {
            Self::Sqlite(state) => sqlite::enqueue(&state.pool, scope, probe, sandbox).await,
            Self::Postgres(state) => postgres::enqueue(state.pool(), scope, probe, sandbox).await,
        }
    }

    pub(crate) async fn worker_probe_pending(
        &self,
        scope: &Scope<'_>,
    ) -> Result<bool, sqlx::Error> {
        match self {
            Self::Sqlite(state) => sqlite::pending(&state.pool, scope).await,
            Self::Postgres(state) => postgres::pending(state.pool(), scope).await,
        }
    }

    pub(crate) async fn claim_worker_probe(
        &self,
        scope: &Scope<'_>,
    ) -> Result<Option<Delivery>, sqlx::Error> {
        match self {
            Self::Sqlite(state) => sqlite::claim(&state.pool, scope).await,
            Self::Postgres(state) => postgres::claim(state.pool(), scope).await,
        }
    }

    // A trusted coordinator read, not a worker-facing operation.
    #[cfg(test)]
    pub(super) async fn read_worker_probe_result(
        &self,
        scope: &Scope<'_>,
        probe: &str,
    ) -> Result<Option<bool>, sqlx::Error> {
        match self {
            Self::Sqlite(state) => sqlite::result(&state.pool, scope, probe).await,
            Self::Postgres(state) => postgres::result(state.pool(), scope, probe).await,
        }
    }

    pub(crate) async fn finish_worker_probe(
        &self,
        scope: &Scope<'_>,
        probe: &str,
        receipt: &str,
        present: bool,
    ) -> Result<bool, sqlx::Error> {
        match self {
            Self::Sqlite(state) => {
                sqlite::complete(&state.pool, scope, probe, receipt, present).await
            }
            Self::Postgres(state) => {
                postgres::complete(state.pool(), scope, probe, receipt, present).await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, task::store::WorkerAdmission};

    #[tokio::test]
    async fn read_only_worker_probe_retries_and_pins_receipts_to_the_enrolled_key() {
        let temp = tempfile::tempdir().unwrap();
        let config = Config::load()
            .unwrap()
            .with_data_dir(temp.path().to_path_buf());
        let a = TaskState::open(&config, None).await.unwrap();
        let b = TaskState::open(&config, None).await.unwrap();
        assert_probe_contract(&a, &b).await;
    }

    #[tokio::test]
    #[ignore = "requires an explicitly configured disposable Postgres fixture"]
    async fn postgres_read_only_worker_probe_retries_and_pins_receipts_to_the_enrolled_key() {
        use sqlx::postgres::PgPoolOptions;
        use std::env;

        let dsn = env::var("ALTITUDE_DISPOSABLE_PG_PROOF").unwrap();
        let url = url::Url::parse(&dsn).unwrap();
        assert_eq!(url.host_str(), Some("pg-proof"));
        assert_eq!(url.path(), "/altitude_admission_proof");
        let open = || PgPoolOptions::new().max_connections(1).connect(&dsn);
        let first = open().await.unwrap();
        sqlx::raw_sql(include_str!("postgres_schema.sql"))
            .execute(&first)
            .await
            .unwrap();
        let a = TaskState::postgres_for_test(first);
        let b = TaskState::postgres_for_test(open().await.unwrap());
        assert_probe_contract(&a, &b).await;
    }

    async fn assert_probe_contract(a: &TaskState, b: &TaskState) {
        let auth = WorkerAdmission {
            worker: "fixture",
            coordinator: "fixture-coordinator",
            operation: "register",
            now_ms: 10,
        };
        let nonce = a.issue_worker_challenge(&auth).await.unwrap().unwrap();
        assert!(
            b.prove_worker_challenge(&auth, &nonce, "fixture-key")
                .await
                .unwrap()
        );
        let poll = WorkerAdmission {
            operation: "probe_poll",
            now_ms: auth.now_ms + 1_000,
            ..auth
        };
        let challenge = a.issue_worker_challenge(&poll).await.unwrap().unwrap();
        assert!(
            !b.prove_worker_challenge(&poll, &challenge, "foreign-key")
                .await
                .unwrap()
        );
        assert!(
            b.prove_worker_challenge(&poll, &challenge, "fixture-key")
                .await
                .unwrap()
        );
        assert!(
            !a.prove_worker_challenge(&poll, &challenge, "fixture-key")
                .await
                .unwrap()
        );
        let expired = WorkerAdmission {
            now_ms: auth.now_ms + 30_000,
            ..poll
        };
        assert_eq!(a.issue_worker_challenge(&expired).await.unwrap(), None);
        let mut scope = Scope {
            worker: auth.worker,
            coordinator: auth.coordinator,
            key: "fixture-key",
            now: auth.now_ms,
        };
        assert!(!b.worker_probe_pending(&scope).await.unwrap());
        assert!(
            a.queue_worker_probe(&scope, "first", "sandbox-1")
                .await
                .unwrap()
        );
        assert!(
            !b.queue_worker_probe(&scope, "second", "sandbox-2")
                .await
                .unwrap()
        );
        assert_eq!(
            b.read_worker_probe_result(&scope, "first").await.unwrap(),
            None
        );
        assert!(b.worker_probe_pending(&scope).await.unwrap());
        let original = a.claim_worker_probe(&scope).await.unwrap().unwrap();
        assert_eq!(
            b.claim_worker_probe(&scope).await.unwrap(),
            Some(original.clone())
        );
        let wrong = Scope {
            key: "another-key",
            ..scope
        };
        assert_eq!(a.claim_worker_probe(&wrong).await.unwrap(), None);
        assert!(!a.worker_probe_pending(&wrong).await.unwrap());
        scope.now += DELIVER_MS;
        assert!(
            !a.finish_worker_probe(&scope, "first", &original.2, false)
                .await
                .unwrap()
        );
        let retry = b.claim_worker_probe(&scope).await.unwrap().unwrap();
        assert_ne!(original.2, retry.2);
        assert!(
            a.finish_worker_probe(&scope, "first", &retry.2, false)
                .await
                .unwrap()
        );
        assert!(
            b.finish_worker_probe(&scope, "first", &retry.2, false)
                .await
                .unwrap()
        );
        assert!(
            !b.finish_worker_probe(&scope, "first", &retry.2, true)
                .await
                .unwrap()
        );
        assert_eq!(b.claim_worker_probe(&scope).await.unwrap(), None);
        assert!(!b.worker_probe_pending(&scope).await.unwrap());
        assert_eq!(
            b.read_worker_probe_result(&scope, "first").await.unwrap(),
            Some(false)
        );
        assert_eq!(
            b.read_worker_probe_result(&wrong, "first").await.unwrap(),
            None
        );
        assert_eq!(
            b.read_worker_probe_result(&scope, "other").await.unwrap(),
            None
        );
        scope.now = auth.now_ms + RETAIN_MS;
        assert_eq!(
            b.read_worker_probe_result(&scope, "first").await.unwrap(),
            None
        );
    }
}
