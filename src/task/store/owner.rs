// The store-wide invocation owner. The `Instance` file lock fences one machine's data
// directory; on a shared store it fences nothing, so a one-shot takes this before it
// recovers anything. It is fail-closed: there is no expiry and no takeover, so a
// process that finds the owner held refuses. A crash leaves the row behind and the next
// invocation reports it for the operator to reconcile once absence is established.

use sqlx::PgPool;
use tokio::runtime::Handle;

pub struct StoreOwner {
    postgres: Option<PostgresInvocation>,
}

pub(super) struct PostgresInvocation {
    pool: PgPool,
    owner: String,
    retained: bool,
}

impl StoreOwner {
    // SQLite is this machine's own database and the `Instance` file lock already makes
    // this process the only one, so there is no second store to take.
    pub(super) fn local() -> Self {
        Self { postgres: None }
    }

    pub(super) fn postgres(inner: PostgresInvocation) -> Self {
        Self {
            postgres: Some(inner),
        }
    }

    // Give the owner back on a graceful exit. A crash never runs this, which is the
    // point: the row stays for the operator to reconcile.
    pub async fn release(self) {
        if let Some(inner) = self.postgres {
            let _ =
                sqlx::query("DELETE FROM store_invocation WHERE id = 'invocation' AND owner = $1")
                    .bind(&inner.owner)
                    .execute(&inner.pool)
                    .await;
        }
    }

    // A resident may incur work across awaits. Unless it explicitly completes
    // the drain, cancellation or an error must leave its fence in place.
    pub(crate) fn retain_on_drop(&mut self) {
        if let Some(inner) = &mut self.postgres {
            inner.retained = true;
        }
    }

    pub(crate) async fn release_checked(mut self) -> Result<(), sqlx::Error> {
        self.retain_on_drop();
        if let Some(inner) = self.postgres {
            let removed =
                sqlx::query("DELETE FROM store_invocation WHERE id = 'invocation' AND owner = $1")
                    .bind(&inner.owner)
                    .execute(&inner.pool)
                    .await?;
            if removed.rows_affected() != 1 {
                return Err(sqlx::Error::RowNotFound);
            }
        }
        Ok(())
    }
}

impl PostgresInvocation {
    pub(super) fn new(pool: PgPool, owner: String) -> Self {
        Self {
            pool,
            owner,
            retained: false,
        }
    }
}

impl Drop for PostgresInvocation {
    fn drop(&mut self) {
        if self.retained {
            return;
        }
        // A drop cannot await, so a release on an early return is spawned. A runtime
        // that has already gone leaves the row, which is the same as a crash.
        let pool = self.pool.clone();
        let owner = self.owner.clone();
        if let Ok(handle) = Handle::try_current() {
            handle.spawn(async move {
                let _ = sqlx::query(
                    "DELETE FROM store_invocation WHERE id = 'invocation' AND owner = $1",
                )
                .bind(&owner)
                .execute(&pool)
                .await;
            });
        }
    }
}
