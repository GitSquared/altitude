// The Linear ledger on the coordinator's external store. The resident keeps it in
// a per-boot file and writes it on every mutation; a cold boot has no such file, so
// the same document lives in Postgres behind a revision fence and a cold start reads
// it back. The bytes are opaque here: what a delivery or a reporting cursor means is
// `Ledger`'s business, not this row's.

use std::sync::Arc;

use sqlx::PgPool;

use crate::config::Config;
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
    pub(crate) async fn open(settings: &StoreSettings, ledger_id: &str) -> Result<Self, String> {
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

    /// A test's view of one reporting cursor: how many events it has reported and
    /// whether its report finished. A cold-boot journey proves both are durable.
    #[cfg(test)]
    pub(crate) async fn test_cursor(&self, task_id: &str) -> Option<(usize, bool)> {
        let LoadOutcome::Found { ledger, .. } = self.load().await.ok()? else {
            return None;
        };
        ledger
            .cursors
            .iter()
            .find(|cursor| cursor.task_id == task_id)
            .map(|cursor| (cursor.reported_events, cursor.finished))
    }
}

/// One coordinator's Linear state, so two coordinators sharing the database keep
/// separate delivery queues and reporting cursors.
pub(crate) fn ledger_id(config: &Config) -> Result<String, String> {
    Ok(config.identity().map_err(|error| error.to_string())?.id)
}

/// What a durable admission knows about the session it is claiming reporting for.
pub(crate) struct CursorAdmission<'a> {
    pub(crate) workspace_id: &'a str,
    pub(crate) owner: &'a str,
    pub(crate) session: &'a str,
    pub(crate) issue_id: &'a str,
    pub(crate) tracker_user_id: &'a str,
    pub(crate) task_id: &'a str,
}

#[derive(Debug)]
pub(crate) enum CursorOutcome {
    Created,
    Existing,
}

impl DurableLedger {
    /// The task this workspace, owner and session already has a reporting cursor for,
    /// if any. Any cursor matches, finished or not: a delegation Linear delivered
    /// again is the work already recorded, and a second task would be a second
    /// conversation on the same issue.
    pub(crate) async fn report_for_admission(
        &self,
        workspace_id: &str,
        owner: &str,
        session: &str,
    ) -> Result<Option<String>, String> {
        let LoadOutcome::Found { ledger, .. } = self.load().await? else {
            return Ok(None);
        };
        Ok(ledger
            .cursors
            .iter()
            .find(|cursor| {
                cursor.workspace_id == workspace_id
                    && cursor.owner == owner
                    && cursor.session.as_deref() == Some(session)
            })
            .map(|cursor| cursor.task_id.clone()))
    }

    /// Ensure a reporting cursor for an authorized delegation, atomically and
    /// idempotently. Under an advisory lock on the ledger row, a cursor is inserted
    /// only when no matching `(workspace, owner, session)` exists; an existing cursor
    /// is returned untouched, so a replay can neither reset an advanced cursor nor
    /// lose reporting. The caller seeds after the task is durable and on every replay
    /// path, so a crash between the two writes is recovered by the retry rather than
    /// leaving the task unreported.
    pub(crate) async fn ensure_cursor(
        &self,
        admission: &CursorAdmission<'_>,
        now_ms: i64,
    ) -> Result<CursorOutcome, String> {
        let mut transaction = self.pool.begin().await.map_err(|error| error.to_string())?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(&*self.ledger_id)
            .execute(&mut *transaction)
            .await
            .map_err(|error| error.to_string())?;
        let row = sqlx::query_as::<_, (String, i64)>(
            "SELECT body, revision FROM linear_ledger WHERE ledger_id = $1 FOR UPDATE",
        )
        .bind(&*self.ledger_id)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(|error| error.to_string())?;
        let (mut ledger, revision) = match row {
            Some((body, revision)) => (
                serde_json::from_str(&body)
                    .map_err(|_| "the stored Linear ledger is not readable".to_owned())?,
                revision,
            ),
            None => (Ledger::default(), 0),
        };
        if ledger.cursors.iter().any(|cursor| {
            cursor.workspace_id == admission.workspace_id
                && cursor.owner == admission.owner
                && cursor.session.as_deref() == Some(admission.session)
        }) {
            transaction
                .commit()
                .await
                .map_err(|error| error.to_string())?;
            return Ok(CursorOutcome::Existing);
        }
        ledger.cursors.push(Cursor {
            issue_id: Some(admission.issue_id.to_owned()),
            issue_identifier: String::new(),
            workspace_id: admission.workspace_id.to_owned(),
            discussion: None,
            session: Some(admission.session.to_owned()),
            owner: admission.owner.to_owned(),
            tracker_user_id: admission.tracker_user_id.to_owned(),
            task_id: admission.task_id.to_owned(),
            created_at_ms: now_ms,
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
        let body = serde_json::to_string(&ledger)
            .map_err(|_| "could not encode the Linear ledger".to_owned())?;
        if revision == 0 {
            let inserted = sqlx::query_scalar::<_, i64>(
                "INSERT INTO linear_ledger (ledger_id, body, revision, updated_at_ms) \
                 VALUES ($1, $2, 1, $3) ON CONFLICT (ledger_id) DO NOTHING \
                 RETURNING revision",
            )
            .bind(&*self.ledger_id)
            .bind(&body)
            .bind(now_ms)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(|error| error.to_string())?;
            if inserted.is_none() {
                // Another writer — a reporting pass saving the whole document —
                // created the row between this read and this insert. The cursor was
                // not written, so this is not a created cursor and the caller retries
                // rather than reporting Created over a lost write.
                transaction.rollback().await.ok();
                return Err(
                    "the Linear ledger was created concurrently while a cursor was seeded; retry"
                        .to_owned(),
                );
            }
        } else {
            let updated = sqlx::query(
                "UPDATE linear_ledger SET body = $2, revision = revision + 1, updated_at_ms = $3 \
                 WHERE ledger_id = $1 AND revision = $4",
            )
            .bind(&*self.ledger_id)
            .bind(&body)
            .bind(now_ms)
            .bind(revision)
            .execute(&mut *transaction)
            .await
            .map_err(|error| error.to_string())?;
            if updated.rows_affected() == 0 {
                transaction.rollback().await.ok();
                return Err(
                    "the Linear ledger changed on another host while a cursor was seeded; retry"
                        .to_owned(),
                );
            }
        }
        transaction
            .commit()
            .await
            .map_err(|error| error.to_string())?;
        Ok(CursorOutcome::Created)
    }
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
    use super::{CursorAdmission, CursorOutcome, DurableLedger, LoadOutcome, SaveOutcome};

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

    fn admission<'a>(
        workspace: &'a str,
        owner: &'a str,
        session: &'a str,
        task: &'a str,
    ) -> CursorAdmission<'a> {
        CursorAdmission {
            workspace_id: workspace,
            owner,
            session,
            issue_id: "issue-1",
            tracker_user_id: "tracker-user-1",
            task_id: task,
        }
    }

    // The operator's regression: a replay must not reset a cursor that has already
    // advanced, and the session match must be bound to the owner and the workspace.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn seeding_is_idempotent_owner_bound_and_never_resets_an_advanced_cursor() {
        let Some((admin, pool, schema)) = isolated_pool().await else {
            return;
        };
        let ledger = DurableLedger::from_pool(pool.clone(), "coordinator-1");
        assert!(matches!(
            ledger
                .ensure_cursor(
                    &admission("workspace-1", "owner-1", "session-1", "task-1"),
                    1
                )
                .await
                .unwrap(),
            CursorOutcome::Created
        ));
        assert!(matches!(
            ledger
                .ensure_cursor(
                    &admission("workspace-1", "owner-1", "session-1", "task-1"),
                    2
                )
                .await
                .unwrap(),
            CursorOutcome::Existing
        ));
        // A report pass advanced the cursor; a replay must leave it alone.
        let LoadOutcome::Found {
            ledger: mut stored,
            revision,
        } = ledger.load().await.unwrap()
        else {
            panic!("the row is there");
        };
        assert_eq!(stored.cursors.len(), 1);
        stored.cursors[0].reported_events = 7;
        stored.cursors[0].activities = 3;
        assert!(matches!(
            ledger.save(&stored, revision, 3).await.unwrap(),
            SaveOutcome::Written { .. }
        ));
        assert!(matches!(
            ledger
                .ensure_cursor(
                    &admission("workspace-1", "owner-1", "session-1", "task-1"),
                    4
                )
                .await
                .unwrap(),
            CursorOutcome::Existing
        ));
        let LoadOutcome::Found { ledger: stored, .. } = ledger.load().await.unwrap() else {
            panic!("the row is there");
        };
        assert_eq!(stored.cursors.len(), 1);
        assert_eq!(stored.cursors[0].reported_events, 7);
        assert_eq!(stored.cursors[0].activities, 3);
        // The match is bound to the workspace and the owner, not the session alone.
        assert_eq!(
            ledger
                .report_for_admission("workspace-1", "owner-1", "session-1")
                .await
                .unwrap()
                .as_deref(),
            Some("task-1")
        );
        assert_eq!(
            ledger
                .report_for_admission("workspace-1", "owner-2", "session-1")
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            ledger
                .report_for_admission("workspace-2", "owner-1", "session-1")
                .await
                .unwrap(),
            None
        );

        drop(ledger);
        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&admin)
            .await
            .expect("the fixture schema is dropped");
    }

    // Two cold boots seeding the same session at once converge on one cursor.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_seeding_creates_exactly_one_cursor() {
        let Some((admin, pool, schema)) = isolated_pool().await else {
            return;
        };
        let ledger = DurableLedger::from_pool(pool.clone(), "coordinator-1");
        let first = admission("workspace-1", "owner-1", "session-1", "task-1");
        let second = admission("workspace-1", "owner-1", "session-1", "task-1");
        let (left, right) = tokio::join!(
            ledger.ensure_cursor(&first, 1),
            ledger.ensure_cursor(&second, 1),
        );
        let created = matches!(left.unwrap(), CursorOutcome::Created)
            ^ matches!(right.unwrap(), CursorOutcome::Created);
        assert!(created, "exactly one of the two seeds creates the cursor");
        let LoadOutcome::Found { ledger: stored, .. } = ledger.load().await.unwrap() else {
            panic!("the row is there");
        };
        assert_eq!(stored.cursors.len(), 1);

        drop(ledger);
        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&admin)
            .await
            .expect("the fixture schema is dropped");
    }

    // The review named the insert's `ON CONFLICT DO NOTHING` path: a reporting pass
    // may create the ledger row between the seed's read and its insert, and claiming
    // Created over a lost write would drop the cursor. A row that reads at revision
    // zero is exactly that shape — present at insert, absent to the seed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_absent_ledger_insert_reports_a_concurrent_write_as_stale() {
        let Some((admin, pool, schema)) = isolated_pool().await else {
            return;
        };
        sqlx::query(
            "INSERT INTO linear_ledger (ledger_id, body, revision, updated_at_ms) \
             VALUES ($1, $2, 0, 0)",
        )
        .bind("coordinator-1")
        .bind("{}")
        .execute(&pool)
        .await
        .expect("a zero-revision row");
        let ledger = DurableLedger::from_pool(pool.clone(), "coordinator-1");
        let error = ledger
            .ensure_cursor(
                &admission("workspace-1", "owner-1", "session-1", "task-1"),
                1,
            )
            .await
            .expect_err("a lost insert is not a created cursor");
        assert!(error.contains("concurrently"), "{error}");
        // The lost write left no cursor behind.
        assert_eq!(
            ledger
                .report_for_admission("workspace-1", "owner-1", "session-1")
                .await
                .unwrap(),
            None
        );

        drop(ledger);
        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&admin)
            .await
            .expect("the fixture schema is dropped");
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
