// The Linear ledger on the coordinator's external store. The resident keeps it in
// a per-boot file and writes it on every mutation; a cold boot has no such file, so
// the same document lives in Postgres behind a revision fence and a cold start reads
// it back. The bytes are opaque here: what a delivery or a reporting cursor means is
// `Ledger`'s business, not this row's.

use std::sync::Arc;

use sqlx::PgPool;

use crate::config::Config;
use crate::remote::host::serve::settings::ServeSettings;
use crate::task::store::{StoreSettings, postgres_pool};

use super::ledger::{Cursor, Ledger};

#[derive(Clone)]
pub(crate) struct DurableLedger {
    pool: PgPool,
    ledger_id: Arc<str>,
}

pub(super) enum LoadOutcome {
    Found { ledger: Ledger, revision: i64 },
    Absent,
}

pub(super) enum SaveOutcome {
    Written {
        revision: i64,
    },
    /// A fenced write named a revision that is no longer current, so another writer
    /// read the document at the same time. The caller re-reads and retries rather
    /// than overwrite a newer cursor.
    Stale {
        current: i64,
    },
}

impl DurableLedger {
    pub(super) async fn open(settings: &StoreSettings, ledger_id: &str) -> Result<Self, String> {
        let pool = postgres_pool(settings)
            .await
            .map_err(|error| error.to_string())?;
        Ok(Self {
            pool,
            ledger_id: Arc::from(ledger_id),
        })
    }

    #[cfg(test)]
    pub(super) fn from_pool(pool: PgPool, ledger_id: &str) -> Self {
        Self {
            pool,
            ledger_id: Arc::from(ledger_id),
        }
    }

    pub(super) async fn load(&self) -> Result<LoadOutcome, String> {
        let row = sqlx::query_as::<_, (String, i64)>(
            "SELECT body, revision FROM linear_ledger WHERE ledger_id = $1",
        )
        .bind(&*self.ledger_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        match row {
            Some((body, revision)) => {
                let ledger = serde_json::from_str(&body)
                    .map_err(|_| "the stored Linear ledger is not readable".to_owned())?;
                Ok(LoadOutcome::Found { ledger, revision })
            }
            None => Ok(LoadOutcome::Absent),
        }
    }

    /// Write the whole document. `expected` is the revision the caller read; zero
    /// means the caller believes there is no row yet. A conflict is reported, not
    /// resolved: the document is a cursor, and the caller's copy is the one that
    /// applied a change, so silently merging two writers is the wrong answer.
    pub(super) async fn save(
        &self,
        ledger: &Ledger,
        expected: i64,
        now_ms: i64,
    ) -> Result<SaveOutcome, String> {
        let body = serde_json::to_string(ledger)
            .map_err(|_| "could not encode the Linear ledger".to_owned())?;
        if expected == 0 {
            let revision = sqlx::query_scalar::<_, i64>(
                "INSERT INTO linear_ledger (ledger_id, body, revision, updated_at_ms) \
                 VALUES ($1, $2, 1, $3) \
                 ON CONFLICT (ledger_id) DO NOTHING \
                 RETURNING revision",
            )
            .bind(&*self.ledger_id)
            .bind(&body)
            .bind(now_ms)
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| error.to_string())?;
            return match revision {
                Some(revision) => Ok(SaveOutcome::Written { revision }),
                None => Ok(SaveOutcome::Stale {
                    current: self.current_revision().await?,
                }),
            };
        }
        let revision = sqlx::query_scalar::<_, i64>(
            "UPDATE linear_ledger SET body = $2, revision = revision + 1, updated_at_ms = $3 \
             WHERE ledger_id = $1 AND revision = $4 \
             RETURNING revision",
        )
        .bind(&*self.ledger_id)
        .bind(&body)
        .bind(now_ms)
        .bind(expected)
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        match revision {
            Some(revision) => Ok(SaveOutcome::Written { revision }),
            None => Ok(SaveOutcome::Stale {
                current: self.current_revision().await?,
            }),
        }
    }

    async fn current_revision(&self) -> Result<i64, String> {
        let current =
            sqlx::query_scalar::<_, i64>("SELECT revision FROM linear_ledger WHERE ledger_id = $1")
                .bind(&*self.ledger_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(|error| error.to_string())?;
        Ok(current.unwrap_or(0))
    }
}

/// One coordinator's Linear state, so two coordinators sharing the database keep
/// separate delivery queues and reporting cursors.
pub(crate) fn ledger_id(config: &Config) -> Result<String, String> {
    Ok(config.identity().map_err(|error| error.to_string())?.id)
}

/// Record that a task taken from a delegation is being reported, on the coordinator's
/// external store. This is the cold-boot seed the resident writes to its own ledger:
/// a later reporting pass reads it to know where the task speaks, and a redelivered
/// delegation finds the work already in play instead of founding a second task.
pub(crate) async fn seed_report(
    settings: &ServeSettings,
    ledger_id: &str,
    session: &str,
    issue_id: &str,
    owner: &str,
    tracker_user_id: &str,
    task_id: &str,
) -> Result<(), String> {
    let Some(store) = settings.external_store() else {
        return Ok(());
    };
    let durable = DurableLedger::open(store, ledger_id).await?;
    let (mut ledger, revision) = match durable.load().await? {
        LoadOutcome::Found { ledger, revision } => (ledger, revision),
        LoadOutcome::Absent => (Ledger::default(), 0),
    };
    ledger.cursors.retain(|report| report.task_id != task_id);
    ledger.cursors.push(Cursor {
        issue_id: Some(issue_id.to_owned()),
        issue_identifier: String::new(),
        discussion: None,
        session: Some(session.to_owned()),
        owner: owner.to_owned(),
        tracker_user_id: tracker_user_id.to_owned(),
        task_id: task_id.to_owned(),
        created_at_ms: super::now_ms(),
        reported_events: 0,
        finished: false,
        failed_at: None,
        failed_attempts: 0,
        last_status: None,
        unhooked_at: None,
        activities: 0,
        activity_line: None,
        session_written_at_ms: 0,
        held_message: None,
    });
    match durable.save(&ledger, revision, super::now_ms()).await? {
        SaveOutcome::Written { .. } => Ok(()),
        SaveOutcome::Stale { current } => Err(format!(
            "the Linear ledger changed on another host (revision {current}); retry"
        )),
    }
}

/// The task a delegation already founded in the durable ledger, if the work is still
/// in play. A cold boot that receives the same delegation under a new delivery id
/// answers with this task instead of founding a second.
pub(crate) async fn report_task_for_session(
    settings: &ServeSettings,
    ledger_id: &str,
    session: &str,
) -> Result<Option<String>, String> {
    let Some(store) = settings.external_store() else {
        return Ok(None);
    };
    let durable = DurableLedger::open(store, ledger_id).await?;
    let LoadOutcome::Found { ledger, .. } = durable.load().await? else {
        return Ok(None);
    };
    Ok(ledger
        .cursors
        .iter()
        .find(|report| report.session.as_deref() == Some(session) && !report.finished)
        .map(|report| report.task_id.clone()))
}

#[cfg(test)]
mod tests {
    use std::env;
    use std::path::Path;
    use std::sync::Arc;

    use sqlx::PgPool;
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
    use uuid::Uuid;

    use crate::tracker::providers::linear::automation::LinearAutomation;

    use super::super::ledger::{Delivery, Ledger, ReactionInput, StoredEvent};
    use super::super::{LedgerStore, RemoteTracker, RemoteTrackerConfig};
    use super::{DurableLedger, LoadOutcome, SaveOutcome};

    async fn isolated_pool() -> Option<(PgPool, PgPool, String)> {
        let url = env::var("ALTITUDE_TEST_POSTGRES").ok()?;
        let admin = PgPool::connect(&url).await.expect("the fixture server");
        let schema = format!("altitude_alt112_{}", Uuid::new_v4().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await
            .expect("a fixture schema");
        let search_path = schema.clone();
        let options: PgConnectOptions = url.parse().expect("a postgres DSN");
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
        sqlx::raw_sql(include_str!("../../../../task/store/postgres_schema.sql"))
            .execute(&pool)
            .await
            .expect("the fixture schema");
        Some((admin, pool, schema))
    }

    async fn tracker(ledger: Arc<DurableLedger>, root: &Path) -> Arc<RemoteTracker> {
        let automation =
            LinearAutomation::new("token", "workspace", "app-user").expect("automation");
        RemoteTracker::open(RemoteTrackerConfig {
            automation: Arc::new(automation),
            webhook_secret: b"secret".to_vec(),
            oauth_client_id: "client-1".to_owned(),
            ledger: LedgerStore::Durable(ledger),
            attachments_dir: root.join("attachments"),
            operators_dir: root.join("operators"),
            host_label: "test-host".to_owned(),
        })
        .await
        .expect("tracker")
    }

    fn delivery(key: &str) -> StoredEvent {
        StoredEvent::Reaction(ReactionInput {
            id: key.to_owned(),
            comment_id: "comment-1".to_owned(),
            emoji: "eyes".to_owned(),
            actor_id: "user-1".to_owned(),
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cold_boot_reads_the_delivery_and_reporting_cursor_back() {
        let Some((admin, pool, schema)) = isolated_pool().await else {
            return;
        };
        let root = tempfile::tempdir().expect("a temp root");
        let ledger = Arc::new(DurableLedger::from_pool(pool.clone(), "coordinator-1"));

        // Cold boot 1: record a delivery and advance a reporting cursor, then flush.
        let first = tracker(Arc::clone(&ledger), root.path()).await;
        assert!(
            first
                .enqueue("reaction:1".to_owned(), delivery("1"))
                .unwrap()
        );
        first.flush().await.expect("the first boot flushes");

        // Cold boot 2: a fresh tracker over the same store sees the same queue.
        let second = tracker(Arc::clone(&ledger), root.path()).await;
        let pending = second.pending();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].key, "reaction:1");
        assert!(!pending[0].done);
        // The same delivery replayed is the one already recorded, not a second.
        assert!(
            !second
                .enqueue("reaction:1".to_owned(), delivery("1"))
                .unwrap()
        );
        second
            .flush()
            .await
            .expect("the replay flushes nothing new");

        drop(second);
        drop(first);
        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&admin)
            .await
            .expect("the fixture schema is dropped");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stale_write_is_refused_instead_of_overwriting_a_newer_cursor() {
        let Some((admin, pool, schema)) = isolated_pool().await else {
            return;
        };
        let ledger = DurableLedger::from_pool(pool.clone(), "coordinator-1");
        assert!(matches!(ledger.load().await.unwrap(), LoadOutcome::Absent));
        let document = Ledger {
            deliveries: vec![Delivery {
                key: "reaction:1".to_owned(),
                received_at_ms: 1,
                next_attempt_at_ms: 1,
                done: false,
                failures: 0,
                event: delivery("1"),
            }],
            ..Ledger::default()
        };
        let SaveOutcome::Written { revision } = ledger.save(&document, 0, 1).await.unwrap() else {
            panic!("the first write inserts");
        };
        // A writer that still believes it is at revision zero loses the fence.
        assert!(matches!(
            ledger.save(&document, 0, 2).await.unwrap(),
            SaveOutcome::Stale { current } if current == revision
        ));
        let SaveOutcome::Written { revision: next } =
            ledger.save(&document, revision, 3).await.unwrap()
        else {
            panic!("the fenced write lands");
        };
        assert_eq!(next, revision + 1);
        let LoadOutcome::Found {
            ledger: stored,
            revision: read,
        } = ledger.load().await.unwrap()
        else {
            panic!("the row is there");
        };
        assert_eq!(read, next);
        assert_eq!(stored.deliveries.len(), 1);

        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&admin)
            .await
            .expect("the fixture schema is dropped");
    }
}
