use sqlx::{PgPool, SqlitePool};
use uuid::Uuid;

use super::TaskState;

pub(crate) struct WorkerAdmission<'a> {
    pub coordinator: &'a str,
    pub worker: &'a str,
    pub operation: &'static str,
    pub now_ms: i64,
}

const TTL_MS: i64 = 30_000;

macro_rules! backend {
    ($module:ident, $pool:ty, $marker:literal) => {
        mod $module {
            use super::*;

            pub(super) async fn challenge(
                pool: &$pool,
                scope: &WorkerAdmission<'_>,
            ) -> Result<Option<String>, sqlx::Error> {
                if scope.operation == "register" {
                    sqlx::query(concat!(
                        "INSERT INTO worker_admission (worker, coordinator) VALUES (",
                        $marker,
                        "1, ",
                        $marker,
                        "2)
                         ON CONFLICT (worker, coordinator) DO NOTHING"
                    ))
                    .bind(scope.worker)
                    .bind(scope.coordinator)
                    .execute(pool)
                    .await?;
                }
                let nonce = Uuid::new_v4().to_string();
                let statement = concat!(
                    "UPDATE worker_admission
             SET challenge_id = CASE WHEN challenge_expiry_ms > ",
                    $marker,
                    "3 AND operation = ",
                    $marker,
                    "2
                     THEN challenge_id ELSE ",
                    $marker,
                    "1 END,
                 operation = ",
                    $marker,
                    "2,
                 challenge_expiry_ms = CASE WHEN challenge_expiry_ms > ",
                    $marker,
                    "3 AND operation = ",
                    $marker,
                    "2
                     THEN challenge_expiry_ms ELSE ",
                    $marker,
                    "4 END
             WHERE worker = ",
                    $marker,
                    "5 AND coordinator = ",
                    $marker,
                    "6
               AND (",
                    $marker,
                    "2 = 'register' OR lease_expiry_ms > ",
                    $marker,
                    "3)
               AND (challenge_id IS NULL OR challenge_expiry_ms <= ",
                    $marker,
                    "3 OR operation = ",
                    $marker,
                    "2
                    OR (",
                    $marker,
                    "2 = 'register' AND lease_expiry_ms <= ",
                    $marker,
                    "3))
             RETURNING challenge_id"
                );
                let row: Option<(String,)> = sqlx::query_as(statement)
                    .bind(nonce)
                    .bind(scope.operation)
                    .bind(scope.now_ms)
                    .bind(scope.now_ms + TTL_MS)
                    .bind(scope.worker)
                    .bind(scope.coordinator)
                    .fetch_optional(pool)
                    .await?;
                Ok(row.map(|(challenge,)| challenge))
            }

            // One statement consumes the nonce and updates the lease, including
            // when separate coordinator invocations race against the same row.
            pub(super) async fn prove(
                pool: &$pool,
                scope: &WorkerAdmission<'_>,
                nonce: &str,
                key: &str,
            ) -> Result<bool, sqlx::Error> {
                let statement = concat!(
                    "UPDATE worker_admission
             SET endpoint_key = ",
                    $marker,
                    "1,
                 lease_expiry_ms = CASE WHEN lease_expiry_ms > ",
                    $marker,
                    "2
                     THEN lease_expiry_ms ELSE ",
                    $marker,
                    "2 END,
                 challenge_id = NULL, challenge_expiry_ms = NULL, operation = NULL
             WHERE worker = ",
                    $marker,
                    "3 AND coordinator = ",
                    $marker,
                    "4 AND challenge_id = ",
                    $marker,
                    "5
               AND operation = ",
                    $marker,
                    "6 AND challenge_expiry_ms > ",
                    $marker,
                    "7
               AND ((",
                    $marker,
                    "6 = 'register' AND endpoint_key IS NULL)
                 OR (endpoint_key = ",
                    $marker,
                    "1 AND (",
                    $marker,
                    "6 = 'register' OR lease_expiry_ms > ",
                    $marker,
                    "7)))"
                );
                let written = sqlx::query(statement)
                    .bind(key)
                    // Probe operations consume a nonce without enrolling a key or extending
                    // its lease. The SQL requires an active enrolled key for non-register proofs.
                    .bind(match scope.operation {
                        "register" | "heartbeat" => scope.now_ms + TTL_MS,
                        _ => scope.now_ms,
                    })
                    .bind(scope.worker)
                    .bind(scope.coordinator)
                    .bind(nonce)
                    .bind(scope.operation)
                    .bind(scope.now_ms)
                    .execute(pool)
                    .await?;
                Ok(written.rows_affected() == 1)
            }
        }
    };
}

backend!(sqlite, SqlitePool, "?");
backend!(postgres, PgPool, "$");

impl TaskState {
    pub(crate) async fn issue_worker_challenge(
        &self,
        scope: &WorkerAdmission<'_>,
    ) -> Result<Option<String>, sqlx::Error> {
        match self {
            Self::Sqlite(state) => sqlite::challenge(&state.pool, scope).await,
            Self::Postgres(state) => postgres::challenge(state.pool(), scope).await,
        }
    }

    pub(crate) async fn prove_worker_challenge(
        &self,
        scope: &WorkerAdmission<'_>,
        nonce: &str,
        key: &str,
    ) -> Result<bool, sqlx::Error> {
        match self {
            Self::Sqlite(state) => sqlite::prove(&state.pool, scope, nonce, key).await,
            Self::Postgres(state) => postgres::prove(state.pool(), scope, nonce, key).await,
        }
    }
}
