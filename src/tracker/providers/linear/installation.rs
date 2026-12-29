// The Linear installation a cold boot rereads. On a local machine it is the file
// `serve connect linear` writes and the running host refreshes in place. On the
// coordinator's external store it is one row per app, refreshed under a lock that
// serializes concurrent invocations and fenced by a revision so an older pair cannot
// overwrite a newer one. An existing local file is imported once, so a deployment can
// move from the file to the store without a second sign-in.

use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use sqlx::PgPool;

use crate::config::Config;
use crate::task::store::{StoreSettings, postgres_pool};

use super::host::credentials_path;
use super::oauth::{self, AppCredentials, REFRESH_MARGIN_MS, TokenFailure};
use super::settings::LinearSettings;
use crate::remote::host::serve::settings::ServeSettings;

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_millis() as i64)
        .unwrap_or_default()
}

pub fn is_due(expires_at_ms: i64, now_ms: i64, margin_ms: i64) -> bool {
    expires_at_ms <= now_ms.saturating_add(margin_ms)
}

/// One installation as the store holds it. It carries no `Debug`, so a token pair
/// cannot be logged by accident.
pub struct StoredInstallation {
    pub credentials: AppCredentials,
    pub revision: i64,
    pub needs_reinstall: bool,
}

#[derive(sqlx::FromRow)]
struct InstallationRow {
    credentials: String,
    revision: i64,
    needs_reinstall: bool,
}

impl TryFrom<InstallationRow> for StoredInstallation {
    type Error = String;

    fn try_from(row: InstallationRow) -> Result<Self, String> {
        let credentials = serde_json::from_str(&row.credentials)
            .map_err(|_| "the stored Linear installation is not readable".to_owned())?;
        Ok(Self {
            credentials,
            revision: row.revision,
            needs_reinstall: row.needs_reinstall,
        })
    }
}

impl StoredInstallation {
    fn same_identity(&self, workspace_id: &str, app_user_id: &str) -> bool {
        self.credentials.workspace_id == workspace_id && self.credentials.app_user_id == app_user_id
    }
}

/// Whether a write may only insert, or may replace only if the installation is still
/// at a named revision.
#[derive(Clone, Copy)]
pub enum InstallEdge {
    /// Insert only: an installation that is already there is left alone.
    Insert,
    /// Replace only if the row is still at this revision: the fence that refuses a
    /// writer whose read is older than the pair already stored.
    Match(i64),
}

pub enum SaveOutcome {
    Written {
        revision: i64,
    },
    /// An insert found a row already there and left it alone.
    AlreadyInstalled,
    /// A fenced write named a revision that is no longer current.
    Stale {
        current: i64,
    },
}

pub enum RefreshOutcome {
    Refreshed {
        revision: i64,
    },
    NotDue,
    NotInstalled,
    /// The stored installation no longer names the workspace/app the request was
    /// authorized against, so it was not refreshed at all.
    Foreign,
    /// The provider refused the refresh, or the store already recorded a refusal.
    Revoked,
    /// Another writer won the fence between the read and the write.
    Stale,
    /// A transient failure: the pair is unchanged and a later boot may retry.
    Failed {
        reason: String,
    },
}

#[async_trait]
pub trait TokenRefresher: Send + Sync {
    async fn refresh(&self, current: &AppCredentials) -> Result<AppCredentials, TokenFailure>;
}

/// The real contract: `POST https://api.linear.app/oauth/token` with the refresh
/// grant, the rotating refresh token and the app's client secret.
pub struct OAuthRefresher {
    settings: LinearSettings,
}

impl OAuthRefresher {
    pub fn new(settings: LinearSettings) -> Self {
        Self { settings }
    }
}

#[async_trait]
impl TokenRefresher for OAuthRefresher {
    async fn refresh(&self, current: &AppCredentials) -> Result<AppCredentials, TokenFailure> {
        oauth::refresh_pair(&self.settings, current).await
    }
}

#[derive(Clone)]
pub struct DurableInstallation {
    pool: PgPool,
}

impl DurableInstallation {
    pub async fn open(settings: &StoreSettings) -> Result<Self, String> {
        let pool = postgres_pool(settings)
            .await
            .map_err(|error| error.to_string())?;
        Ok(Self { pool })
    }

    #[cfg(test)]
    pub(crate) fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }

    #[cfg(test)]
    pub(crate) fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub async fn load(&self, client_id: &str) -> Result<Option<StoredInstallation>, String> {
        let row = sqlx::query_as::<_, InstallationRow>(
            "SELECT credentials, revision, needs_reinstall FROM linear_installation \
             WHERE client_id = $1",
        )
        .bind(client_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        row.map(StoredInstallation::try_from).transpose()
    }

    pub async fn save(
        &self,
        client_id: &str,
        credentials: &AppCredentials,
        edge: InstallEdge,
        now_ms: i64,
    ) -> Result<SaveOutcome, String> {
        let encoded = serde_json::to_string(credentials)
            .map_err(|_| "could not encode the Linear installation".to_owned())?;
        let workspace = credentials_workspace(&encoded);
        let revision = match edge {
            InstallEdge::Insert => sqlx::query_scalar::<_, i64>(
                "INSERT INTO linear_installation \
                 (client_id, workspace_id, credentials, revision, needs_reinstall, updated_at_ms) \
                 VALUES ($1, $2, $3, 1, FALSE, $4) \
                 ON CONFLICT (client_id) DO NOTHING \
                 RETURNING revision",
            )
            .bind(client_id)
            .bind(&workspace)
            .bind(&encoded)
            .bind(now_ms)
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| error.to_string())?,
            InstallEdge::Match(expected) => sqlx::query_scalar::<_, i64>(
                "UPDATE linear_installation SET \
                     workspace_id = $2, credentials = $3, revision = revision + 1, \
                     needs_reinstall = FALSE, updated_at_ms = $4 \
                 WHERE client_id = $1 AND revision = $5 \
                 RETURNING revision",
            )
            .bind(client_id)
            .bind(&workspace)
            .bind(&encoded)
            .bind(now_ms)
            .bind(expected)
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| error.to_string())?,
        };
        match revision {
            Some(revision) => Ok(SaveOutcome::Written { revision }),
            None => match edge {
                InstallEdge::Insert => Ok(SaveOutcome::AlreadyInstalled),
                InstallEdge::Match(_) => Ok(SaveOutcome::Stale {
                    current: self
                        .load(client_id)
                        .await?
                        .map(|stored| stored.revision)
                        .unwrap_or(0),
                }),
            },
        }
    }

    /// Refresh one installation if it is due, bound to the workspace/app the request
    /// was authorized against. The per-installation advisory lock and the row lock are
    /// held across the exchange, so two concurrent invocations do one refresh between
    /// them. The stored identity is checked under that lock before the provider call,
    /// so a reinstall that changed the workspace or app is refused rather than
    /// refreshed; a same-identity rotation proceeds. A rejected refresh is recorded as
    /// needing reinstall; a transient failure leaves the pair untouched for a later
    /// boot.
    pub async fn refresh(
        &self,
        client_id: &str,
        workspace_id: &str,
        app_user_id: &str,
        refresher: &dyn TokenRefresher,
        now_ms: i64,
    ) -> Result<RefreshOutcome, String> {
        let mut transaction = self.pool.begin().await.map_err(|error| error.to_string())?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(client_id)
            .execute(&mut *transaction)
            .await
            .map_err(|error| error.to_string())?;
        let row = sqlx::query_as::<_, InstallationRow>(
            "SELECT credentials, revision, needs_reinstall FROM linear_installation \
             WHERE client_id = $1 FOR UPDATE",
        )
        .bind(client_id)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(|error| error.to_string())?;
        let Some(row) = row else {
            transaction.rollback().await.ok();
            return Ok(RefreshOutcome::NotInstalled);
        };
        let stored = StoredInstallation::try_from(row)?;
        if !stored.same_identity(workspace_id, app_user_id) {
            transaction.rollback().await.ok();
            return Ok(RefreshOutcome::Foreign);
        }
        if stored.needs_reinstall {
            transaction.rollback().await.ok();
            return Ok(RefreshOutcome::Revoked);
        }
        if !is_due(
            stored.credentials.expires_at_ms(),
            now_ms,
            REFRESH_MARGIN_MS,
        ) {
            transaction.rollback().await.ok();
            return Ok(RefreshOutcome::NotDue);
        }
        let next = match refresher.refresh(&stored.credentials).await {
            Ok(next) => next,
            Err(TokenFailure::Revoked(_)) => {
                let marked = sqlx::query_scalar::<_, i64>(
                    "UPDATE linear_installation SET needs_reinstall = TRUE, revision = revision + 1, \
                     updated_at_ms = $2 WHERE client_id = $1 AND revision = $3 RETURNING revision",
                )
                .bind(client_id)
                .bind(now_ms)
                .bind(stored.revision)
                .fetch_optional(&mut *transaction)
                .await
                .map_err(|error| error.to_string())?;
                if marked.is_none() {
                    transaction.rollback().await.ok();
                    return Ok(RefreshOutcome::Stale);
                }
                transaction
                    .commit()
                    .await
                    .map_err(|error| error.to_string())?;
                return Ok(RefreshOutcome::Revoked);
            }
            Err(failure) => {
                transaction.rollback().await.ok();
                return Ok(RefreshOutcome::Failed {
                    reason: failure.to_string(),
                });
            }
        };
        let credentials = serde_json::to_string(&next)
            .map_err(|_| "could not encode the Linear installation".to_owned())?;
        let updated = sqlx::query_scalar::<_, i64>(
            "UPDATE linear_installation SET \
                 workspace_id = $2, credentials = $3, revision = revision + 1, \
                 needs_reinstall = FALSE, updated_at_ms = $4 \
             WHERE client_id = $1 AND revision = $5 \
             RETURNING revision",
        )
        .bind(client_id)
        .bind(&next.workspace_id)
        .bind(&credentials)
        .bind(now_ms)
        .bind(stored.revision)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(|error| error.to_string())?;
        let Some(revision) = updated else {
            transaction.rollback().await.ok();
            return Ok(RefreshOutcome::Stale);
        };
        transaction
            .commit()
            .await
            .map_err(|error| error.to_string())?;
        Ok(RefreshOutcome::Refreshed { revision })
    }
}

// The workspace id lives inside the encoded credentials, and is also a column so a
// row can be inspected without parsing the token pair. The insert already validated
// the JSON, so this read is infallible in practice; an impossible failure yields an
// empty string rather than a panic.
fn credentials_workspace(credentials: &str) -> String {
    serde_json::from_str::<serde_json::Value>(credentials)
        .ok()
        .and_then(|value| {
            value
                .get("workspace_id")
                .and_then(|workspace| workspace.as_str())
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

fn tracker_of(settings: &ServeSettings) -> Result<&LinearSettings, String> {
    settings
        .tracker
        .as_ref()
        .ok_or_else(|| "this machine has no Linear app configured".to_owned())
}

/// The installation as it stands right now, without refreshing: imported once from
/// the local file when the store is empty. Authentication and authorization read
/// this, so no network work happens before a signed request has been checked.
pub async fn current_credentials(
    durable: &DurableInstallation,
    config: &Config,
    settings: &ServeSettings,
) -> Result<AppCredentials, String> {
    let client_id = tracker_of(settings)?.client_id.as_str();
    if durable.load(client_id).await?.is_none()
        && let Some(installed) = oauth::installed(&credentials_path(config))
    {
        durable
            .save(
                client_id,
                &installed.credentials,
                InstallEdge::Insert,
                now_ms(),
            )
            .await?;
    }
    durable
        .load(client_id)
        .await?
        .map(|stored| stored.credentials)
        .ok_or_else(|| {
            "the Linear app is not installed in this durable store; run `altitude serve connect \
         linear` with this store configured"
                .to_owned()
        })
}

/// Refresh the installation only now that the request is authorized, and only when the
/// token is due. The refresh is bound to the authorized workspace and app: if an
/// operator reinstalled a different one in between, it is refused before the provider
/// is called and again after the final read. A revoked authorization refuses; a
/// transient failure refuses this request and leaves the stored pair for a later boot.
pub async fn refresh_credentials(
    durable: &DurableInstallation,
    settings: &ServeSettings,
    workspace_id: &str,
    app_user_id: &str,
) -> Result<AppCredentials, String> {
    let tracker = tracker_of(settings)?;
    let client_id = tracker.client_id.as_str();
    let refresher = OAuthRefresher::new(tracker.clone());
    match durable
        .refresh(client_id, workspace_id, app_user_id, &refresher, now_ms())
        .await?
    {
        RefreshOutcome::NotInstalled => {
            return Err(
                "the Linear app is not installed in this durable store; run \
                 `altitude serve connect linear` with this store configured"
                    .into(),
            );
        }
        RefreshOutcome::Foreign => {
            return Err(
                "the Linear installation was replaced with a different workspace or app \
                 while this request was being authorized"
                    .into(),
            );
        }
        RefreshOutcome::Revoked => {
            return Err(
                "the Linear app authorization was refused; run `altitude serve connect linear` \
                 with this store configured to install it again"
                    .into(),
            );
        }
        RefreshOutcome::Failed { reason } => {
            return Err(format!(
                "the Linear credential could not be refreshed: {reason}"
            ));
        }
        RefreshOutcome::Stale => {
            return Err("the Linear credential was replaced concurrently; retry".into());
        }
        RefreshOutcome::Refreshed { revision } => {
            tracing::debug!(revision, "refreshed the Linear installation");
        }
        RefreshOutcome::NotDue => {}
    }
    let stored = durable
        .load(client_id)
        .await?
        .ok_or_else(|| "the Linear installation disappeared while it was being read".to_owned())?;
    if stored.needs_reinstall {
        return Err(
            "the Linear app authorization was refused; run `altitude serve connect linear` with \
             this store configured to install it again"
                .into(),
        );
    }
    if !stored.same_identity(workspace_id, app_user_id) {
        return Err(
            "the Linear installation was replaced with a different workspace or app while this \
             request was being authorized"
                .into(),
        );
    }
    Ok(stored.credentials)
}

#[cfg(test)]
mod tests;
