// The store-wide invocation lease. The `Instance` file lock fences one machine's data
// directory; on a shared store it fences nothing, so a one-shot takes this before it
// recovers anything. It is a lease and not a lock: a crashed holder stops renewing and
// the row can be taken once it expires, so a lost holder that wakes again must stop.

#[cfg(feature = "postgres")]
use sqlx::PgPool;
#[cfg(feature = "postgres")]
use std::sync::Arc;
#[cfg(feature = "postgres")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(feature = "postgres")]
use tokio::runtime::Handle;
#[cfg(feature = "postgres")]
use tokio::task::JoinHandle;

pub struct StoreOwner {
    #[cfg(feature = "postgres")]
    postgres: Option<PostgresInvocation>,
}

#[cfg(feature = "postgres")]
pub(super) struct PostgresInvocation {
    pool: PgPool,
    owner: String,
    lost: Arc<AtomicBool>,
    renewer: JoinHandle<()>,
}

impl StoreOwner {
    // SQLite is this machine's own database and the `Instance` file lock already makes
    // this process the only one, so there is no second store to take.
    pub(super) fn local() -> Self {
        Self {
            #[cfg(feature = "postgres")]
            postgres: None,
        }
    }

    #[cfg(feature = "postgres")]
    pub(super) fn postgres(inner: PostgresInvocation) -> Self {
        Self {
            postgres: Some(inner),
        }
    }

    pub fn has_lost(&self) -> bool {
        #[cfg(feature = "postgres")]
        {
            self.postgres
                .as_ref()
                .is_some_and(|inner| inner.lost.load(Ordering::Acquire))
        }
        #[cfg(not(feature = "postgres"))]
        {
            let _ = self;
            false
        }
    }

    // Hand the lease back so the next invocation does not wait for it to expire.
    // Dropping without this leaves the row to time out, which is the crash path.
    pub async fn release(self) {
        #[cfg(feature = "postgres")]
        if let Some(inner) = self.postgres {
            inner.renewer.abort();
            let _ =
                sqlx::query("DELETE FROM store_invocation WHERE id = 'invocation' AND owner = $1")
                    .bind(&inner.owner)
                    .execute(&inner.pool)
                    .await;
        }
        #[cfg(not(feature = "postgres"))]
        {
            let _ = self;
        }
    }
}

#[cfg(feature = "postgres")]
impl PostgresInvocation {
    pub(super) fn new(
        pool: PgPool,
        owner: String,
        lost: Arc<AtomicBool>,
        renewer: JoinHandle<()>,
    ) -> Self {
        Self {
            pool,
            owner,
            lost,
            renewer,
        }
    }
}

#[cfg(feature = "postgres")]
impl Drop for PostgresInvocation {
    fn drop(&mut self) {
        self.renewer.abort();
        let pool = self.pool.clone();
        let owner = self.owner.clone();
        // A drop cannot await, so the release is spawned. A runtime that has already
        // gone leaves the row to expire instead, which is the same outcome as a crash.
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
