#[cfg(target_os = "linux")]
use std::process;

use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::TaskError;

pub struct StoreOwner {
    postgres: Option<PostgresInvocation>,
}

pub(super) struct PostgresInvocation {
    pool: PgPool,
    owner: String,
}

impl StoreOwner {
    pub(super) fn local() -> Self {
        Self { postgres: None }
    }

    pub(super) fn postgres(inner: PostgresInvocation) -> Self {
        Self {
            postgres: Some(inner),
        }
    }

    pub(crate) async fn release(self) -> Result<(), TaskError> {
        if let Some(inner) = self.postgres {
            sqlx::query("DELETE FROM store_invocation WHERE id = 'invocation' AND owner = $1")
                .bind(&inner.owner)
                .execute(&inner.pool)
                .await
                .map_err(TaskError::Database)?;
        }
        Ok(())
    }
}

impl PostgresInvocation {
    pub(super) fn new(pool: PgPool, owner: String) -> Self {
        Self { pool, owner }
    }
}

pub(super) async fn task_write(
    pool: &PgPool,
    owner: Option<&str>,
) -> Result<Transaction<'static, Postgres>, TaskError> {
    let mut transaction = pool.begin().await.map_err(TaskError::Database)?;
    if let Some(owner) = owner {
        // Hold the row until the write commits. An owner read without a row lock
        // can still see the old owner while a replacement takes over.
        let owns_store: Option<(String,)> = sqlx::query_as(
            "SELECT owner FROM store_invocation WHERE id = 'invocation' AND owner = $1 FOR SHARE",
        )
        .bind(owner)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(TaskError::Database)?;
        if owns_store.is_none() {
            return Err(TaskError::OperationRejected(
                "this invocation no longer owns the task store",
            ));
        }
    }
    Ok(transaction)
}

pub(crate) fn invocation_id() -> String {
    let nonce = Uuid::new_v4();
    #[cfg(target_os = "linux")]
    if let Some(scope) = linux_pid_scope() {
        return format!("{scope}:{}:{nonce}", process::id());
    }
    nonce.to_string()
}

pub(super) fn invocation_exited(owner: &str) -> bool {
    #[cfg(target_os = "linux")]
    {
        use rustix::{
            io::Errno,
            process::{Pid, test_kill_process},
        };

        let Some((scope, pid)) = owner.rsplit_once(':').and_then(|(process, nonce)| {
            let (scope, pid) = process.rsplit_once(':')?;
            Uuid::parse_str(nonce).ok()?;
            let pid = pid.parse::<i32>().ok().filter(|pid| *pid > 0)?;
            Some((scope, Pid::from_raw(pid)?))
        }) else {
            return false;
        };
        // ESRCH speaks only for this boot and PID namespace. Insufficient
        // permission or a reused PID is deliberately inconclusive.
        linux_pid_scope().as_deref() == Some(scope)
            && matches!(test_kill_process(pid), Err(Errno::SRCH))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = owner;
        false
    }
}

#[cfg(target_os = "linux")]
fn linux_pid_scope() -> Option<String> {
    use std::{fs, os::unix::fs::MetadataExt};
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let boot = Uuid::parse_str(boot.trim()).ok()?;
    let namespace = fs::metadata("/proc/self/ns/pid").ok()?;
    Some(format!(
        "linux:{boot}:{}:{}",
        namespace.dev(),
        namespace.ino()
    ))
}
