use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, PgPool};
use tokio::time::timeout;
use tokio::{process::Command, task::spawn_blocking};

use crate::{
    config::Config,
    credentials::{freshness, keeper, profile_recipe},
    isolation::{GuestPath, ProfileRecipe, private_directory},
    remote::host::serve::settings::ServeSettings,
    task::store::{StoreSettings, postgres_pool},
};

const FIRST_RETRY_MS: i64 = 60_000;
const LONGEST_RETRY_MS: i64 = 30 * 60_000;
const LAST_CHANCE_MS: i64 = 2 * 60_000;
pub const HOOK_TRANSIENT_EXIT: i32 = 75;
pub const HOOK_REVOKED_EXIT: i32 = 77;
pub const HOOK_EXPIRED_EXIT: i32 = 78;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalKind {
    Expired,
    Revoked,
}

impl TerminalKind {
    fn code(self) -> &'static str {
        match self {
            Self::Expired => "expired",
            Self::Revoked => "revoked",
        }
    }

    fn from_code(code: &str) -> Option<Self> {
        match code {
            "expired" => Some(Self::Expired),
            "revoked" => Some(Self::Revoked),
            _ => None,
        }
    }

    fn reason(self) -> &'static str {
        match self {
            Self::Expired => "the credential expired or its refresh window ended; sign in again",
            Self::Revoked => "the credential provider refused the refresh grant; sign in again",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RenewalOutcome {
    Renewed { expires_at_ms: Option<i64> },
    NotDue { next_due_ms: Option<i64> },
    NothingToRenew,
    NoSignIn,
    Unchanged { retry_at_ms: Option<i64> },
    Retryable { reason: String, retry_at_ms: i64 },
    Terminal { kind: TerminalKind, reason: String },
}

impl RenewalOutcome {
    fn retry_at_ms(&self) -> Option<i64> {
        match self {
            Self::Unchanged { retry_at_ms } => *retry_at_ms,
            Self::Retryable { retry_at_ms, .. } => Some(*retry_at_ms),
            _ => None,
        }
    }
}

pub struct RenewalPass {
    pub outcomes: Vec<(String, RenewalOutcome)>,
    pub retry_after_ms: Option<i64>,
}

#[derive(Clone, Debug)]
pub enum RenewalFailure {
    Transient(String),
    Revoked(String),
    Expired(String),
}

#[async_trait]
pub trait CredentialRenewer: Send + Sync {
    async fn renew(
        &self,
        recipe: &ProfileRecipe,
        input: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>, RenewalFailure>;
}

struct CoordinatorRenewer {
    hook: Option<String>,
    timeout: Duration,
    temp_root: PathBuf,
}

#[derive(Clone)]
struct StoredCredential {
    files: BTreeMap<String, String>,
    revision: i64,
    terminal: Option<TerminalKind>,
    refused_fingerprint: Option<String>,
    failures: u32,
    next_attempt_at_ms: i64,
}

#[derive(Default, Serialize, Deserialize)]
struct LocalMeta {
    #[serde(default)]
    fingerprint: String,
    #[serde(default)]
    revision: i64,
    #[serde(default)]
    terminal: Option<TerminalKind>,
    #[serde(default)]
    refused_fingerprint: Option<String>,
    #[serde(default)]
    failures: u32,
    #[serde(default)]
    next_attempt_at_ms: i64,
}

#[derive(FromRow)]
struct CredentialRow {
    files: String,
    revision: i64,
    terminal: Option<String>,
    refused_fingerprint: Option<String>,
    failures: i32,
    next_attempt_at_ms: i64,
}

enum Decision {
    Return(RenewalOutcome),
    MarkTerminal {
        kind: TerminalKind,
        outcome: RenewalOutcome,
    },
    Renew {
        input: BTreeMap<String, String>,
        before_expiry: i64,
    },
}

enum Store {
    Local,
    Postgres(PgPool),
}

pub struct RenewalService {
    store: Store,
    renewer: Arc<dyn CredentialRenewer>,
}

pub async fn run_once(config: &Config, settings: &ServeSettings) -> Result<RenewalPass, String> {
    let credentials = settings.credentials.as_ref();
    let hook = credentials.and_then(|settings| settings.renew.clone());
    if hook.as_deref().is_some_and(|hook| hook.trim().is_empty()) {
        return Err("the [credentials] renew hook is empty".to_owned());
    }
    let timeout_secs = credentials
        .map(|settings| settings.renew_timeout_secs)
        .unwrap_or(60)
        .max(1);
    let renewer: Arc<dyn CredentialRenewer> = Arc::new(CoordinatorRenewer {
        hook,
        timeout: Duration::from_secs(timeout_secs),
        temp_root: config.cache_dir().join("credential-renewal"),
    });
    let store = match settings.external_store() {
        Some(store_settings) => Store::Postgres(
            postgres_pool(store_settings)
                .await
                .map_err(|_| "the credential renewal store could not be opened".to_owned())?,
        ),
        None => Store::Local,
    };
    let service = RenewalService { store, renewer };
    service.pass(config, settings).await
}

impl RenewalService {
    async fn pass(&self, config: &Config, settings: &ServeSettings) -> Result<RenewalPass, String> {
        let agents = crate::agent_engines();
        let entries = self.entries(config, settings.external_store()).await?;
        let now_ms = freshness::now_ms();
        let mut outcomes = Vec::new();
        let mut retry_after_ms = None;
        for (owner, profile) in entries {
            let scoped = match owner.as_deref() {
                Some(owner) => match config.for_operator(owner) {
                    Ok(config) => config,
                    Err(_) => continue,
                },
                None => config.clone(),
            };
            let Ok(recipe) = profile_recipe(&profile, &agents) else {
                continue;
            };
            if recipe.sign_in_file.is_none() || recipe.sign_in_renewal.is_none() {
                continue;
            }
            let outcome = match self.renew_profile(&scoped, &profile, &recipe, now_ms).await {
                Ok(outcome) => outcome,
                Err(error) => RenewalOutcome::Retryable {
                    reason: error,
                    retry_at_ms: now_ms + FIRST_RETRY_MS,
                },
            };
            let scope = owner.as_deref().unwrap_or("");
            match &outcome {
                RenewalOutcome::Renewed { expires_at_ms } => {
                    tracing::info!(profile, scope, ?expires_at_ms, "renewed a credential");
                }
                RenewalOutcome::NothingToRenew | RenewalOutcome::NoSignIn => {
                    tracing::debug!(profile, scope, "nothing to renew for a credential");
                }
                RenewalOutcome::NotDue { .. } => {}
                RenewalOutcome::Unchanged { retry_at_ms } => {
                    tracing::warn!(
                        profile,
                        scope,
                        ?retry_at_ms,
                        "a credential renewal left the deadline where it was"
                    );
                }
                RenewalOutcome::Retryable {
                    reason,
                    retry_at_ms,
                } => {
                    tracing::warn!(profile, scope, retry_at_ms, %reason, "a credential could not be renewed; retry later");
                }
                RenewalOutcome::Terminal { kind, reason } => {
                    tracing::warn!(profile, scope, kind = kind.code(), %reason, "a credential needs a new sign-in");
                }
            }
            if let Some(at_ms) = outcome.retry_at_ms() {
                let delay = at_ms.saturating_sub(now_ms).max(1);
                retry_after_ms =
                    Some(retry_after_ms.map_or(delay, |current: i64| current.min(delay)));
            }
            outcomes.push((profile, outcome));
        }
        Ok(RenewalPass {
            outcomes,
            retry_after_ms,
        })
    }

    async fn entries(
        &self,
        config: &Config,
        external: Option<&StoreSettings>,
    ) -> Result<Vec<(Option<String>, String)>, String> {
        let mut found = BTreeSet::new();
        for (owner, profile) in discovered_profiles(config) {
            found.insert((owner, profile));
        }
        if external.is_some()
            && let Store::Postgres(pool) = &self.store
        {
            let rows = sqlx::query_as::<_, (String, String)>(
                "SELECT scope, profile FROM credential_profile ORDER BY scope, profile",
            )
            .fetch_all(pool)
            .await
            .map_err(|_| "the credential renewal store could not be read".to_owned())?;
            for (scope, profile) in rows {
                let owner = (!scope.is_empty()).then_some(scope);
                found.insert((owner, profile));
            }
        }
        Ok(found.into_iter().collect())
    }

    async fn renew_profile(
        &self,
        config: &Config,
        profile: &str,
        recipe: &ProfileRecipe,
        now_ms: i64,
    ) -> Result<RenewalOutcome, String> {
        match &self.store {
            Store::Local => self.local_renew(config, profile, recipe, now_ms).await,
            Store::Postgres(pool) => {
                self.postgres_renew(pool, config, profile, recipe, now_ms)
                    .await
            }
        }
    }

    async fn local_renew(
        &self,
        config: &Config,
        profile: &str,
        recipe: &ProfileRecipe,
        now_ms: i64,
    ) -> Result<RenewalOutcome, String> {
        let lock_path = local_path(config, profile, "lock");
        let _guard = acquire_file_lock(lock_path).await?;
        let state_path = local_path(config, profile, "json");
        let meta = read_local_meta(&state_path)?;
        let files = read_profile_files(&config.profile_dir(profile), recipe);
        if !has_sign_in(recipe, &files) {
            return Ok(RenewalOutcome::NoSignIn);
        }
        let current_fingerprint = fingerprint(&files);
        let same_credential = meta.fingerprint == current_fingerprint;
        let mut state = StoredCredential {
            files,
            revision: meta.revision.max(1),
            terminal: same_credential.then_some(meta.terminal).flatten(),
            refused_fingerprint: same_credential
                .then_some(meta.refused_fingerprint)
                .flatten(),
            failures: if same_credential { meta.failures } else { 0 },
            next_attempt_at_ms: if same_credential {
                meta.next_attempt_at_ms
            } else {
                0
            },
        };
        let cleared = !same_credential && !meta.fingerprint.is_empty();
        let outcome = match decide(recipe, &state, now_ms) {
            Decision::Return(outcome) => {
                if cleared {
                    state.revision += 1;
                    save_local_meta(&state_path, &local_meta(&state))?;
                }
                outcome
            }
            Decision::MarkTerminal { kind, outcome } => {
                mark_terminal(&mut state, kind, now_ms);
                save_local_meta(&state_path, &local_meta(&state))?;
                outcome
            }
            Decision::Renew {
                input,
                before_expiry,
            } => match self.renewer.renew(recipe, &input).await {
                Ok(candidate) => {
                    if !has_sign_in(recipe, &candidate) {
                        return self
                            .local_transient(
                                &state_path,
                                &mut state,
                                "the credential provider returned no sign-in file".to_owned(),
                                now_ms,
                            )
                            .await;
                    }
                    if candidate == input {
                        let retry_at_ms = mark_unchanged(&mut state, before_expiry, now_ms);
                        state.revision += 1;
                        save_local_meta(&state_path, &local_meta(&state))?;
                        return Ok(RenewalOutcome::Unchanged {
                            retry_at_ms: Some(retry_at_ms),
                        });
                    }
                    write_profile_files(config, profile, recipe, &candidate)?;
                    state.files = candidate;
                    state.revision += 1;
                    state.terminal = None;
                    state.refused_fingerprint = None;
                    state.failures = 0;
                    state.next_attempt_at_ms = 0;
                    save_local_meta(&state_path, &local_meta(&state))?;
                    let validation =
                        validate_candidate(recipe, &state.files, before_expiry, now_ms);
                    state.terminal = validation.terminal;
                    state.failures = validation.failures;
                    state.next_attempt_at_ms = validation.next_attempt_at_ms;
                    if let Some(kind) = validation.terminal {
                        state.refused_fingerprint = Some(fingerprint(&state.files));
                        let _ = kind;
                    }
                    if !matches!(validation.outcome, RenewalOutcome::Renewed { .. }) {
                        state.revision += 1;
                        save_local_meta(&state_path, &local_meta(&state))?;
                    }
                    validation.outcome
                }
                Err(RenewalFailure::Transient(reason)) => {
                    self.local_transient(&state_path, &mut state, reason, now_ms)
                        .await?
                }
                Err(RenewalFailure::Revoked(reason)) => {
                    self.local_terminal(
                        &state_path,
                        &mut state,
                        TerminalKind::Revoked,
                        reason,
                        now_ms,
                    )
                    .await?
                }
                Err(RenewalFailure::Expired(reason)) => {
                    self.local_terminal(
                        &state_path,
                        &mut state,
                        TerminalKind::Expired,
                        reason,
                        now_ms,
                    )
                    .await?
                }
            },
        };
        Ok(outcome)
    }

    async fn local_transient(
        &self,
        state_path: &Path,
        state: &mut StoredCredential,
        reason: String,
        now_ms: i64,
    ) -> Result<RenewalOutcome, String> {
        let retry_at_ms = mark_transient(state, now_ms);
        state.revision += 1;
        save_local_meta(state_path, &local_meta(state))?;
        Ok(RenewalOutcome::Retryable {
            reason,
            retry_at_ms,
        })
    }

    async fn local_terminal(
        &self,
        state_path: &Path,
        state: &mut StoredCredential,
        kind: TerminalKind,
        reason: String,
        now_ms: i64,
    ) -> Result<RenewalOutcome, String> {
        mark_terminal(state, kind, now_ms);
        state.revision += 1;
        save_local_meta(state_path, &local_meta(state))?;
        Ok(RenewalOutcome::Terminal { kind, reason })
    }

    async fn postgres_renew(
        &self,
        pool: &PgPool,
        config: &Config,
        profile: &str,
        recipe: &ProfileRecipe,
        now_ms: i64,
    ) -> Result<RenewalOutcome, String> {
        let scope = config.operator_key().unwrap_or("");
        let lock_key = format!("altitude-credential:{scope}:{profile}");
        let mut transaction = pool
            .begin()
            .await
            .map_err(|_| "the credential renewal store could not be opened".to_owned())?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(&lock_key)
            .execute(&mut *transaction)
            .await
            .map_err(|_| "the credential renewal store could not be locked".to_owned())?;
        let row = sqlx::query_as::<_, CredentialRow>(
            "SELECT files, revision, terminal, refused_fingerprint, failures, next_attempt_at_ms \
             FROM credential_profile WHERE scope = $1 AND profile = $2 FOR UPDATE",
        )
        .bind(scope)
        .bind(profile)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(|_| "the credential renewal store could not be read".to_owned())?;
        let local_files = read_profile_files(&config.profile_dir(profile), recipe);
        let mut state = match row {
            Some(row) => stored_from_row(row)?,
            None => {
                if !has_sign_in(recipe, &local_files) {
                    transaction.rollback().await.map_err(|_| {
                        "the credential renewal store could not be closed".to_owned()
                    })?;
                    return Ok(RenewalOutcome::NoSignIn);
                }
                let state = StoredCredential {
                    files: local_files.clone(),
                    revision: 1,
                    terminal: None,
                    refused_fingerprint: None,
                    failures: 0,
                    next_attempt_at_ms: 0,
                };
                insert_credential(&mut transaction, scope, profile, &state, now_ms).await?;
                state
            }
        };
        let stored_fingerprint = fingerprint(&state.files);
        let local_fingerprint = fingerprint(&local_files);
        if has_sign_in(recipe, &local_files) && local_fingerprint != stored_fingerprint {
            if local_is_newer(recipe, &state, &local_files, now_ms) {
                state.files = local_files;
                state.revision += 1;
                state.terminal = None;
                state.refused_fingerprint = None;
                state.failures = 0;
                state.next_attempt_at_ms = 0;
                update_stored_credential(&mut transaction, scope, profile, &state, now_ms).await?;
            } else {
                write_profile_files(config, profile, recipe, &state.files)?;
            }
        } else if !has_sign_in(recipe, &local_files) {
            write_profile_files(config, profile, recipe, &state.files)?;
        }
        match decide(recipe, &state, now_ms) {
            Decision::Return(outcome) => {
                transaction
                    .commit()
                    .await
                    .map_err(|_| "the credential renewal store could not be closed".to_owned())?;
                Ok(outcome)
            }
            Decision::MarkTerminal { kind, outcome } => {
                mark_terminal(&mut state, kind, now_ms);
                state.revision += 1;
                update_stored_metadata(&mut transaction, scope, profile, &state, now_ms).await?;
                transaction
                    .commit()
                    .await
                    .map_err(|_| "the credential renewal store could not be closed".to_owned())?;
                Ok(outcome)
            }
            Decision::Renew {
                input,
                before_expiry,
            } => match self.renewer.renew(recipe, &input).await {
                Ok(candidate) => {
                    if !has_sign_in(recipe, &candidate) {
                        let retry_at_ms = mark_transient(&mut state, now_ms);
                        state.revision += 1;
                        update_stored_metadata(&mut transaction, scope, profile, &state, now_ms)
                            .await?;
                        transaction.commit().await.map_err(|_| {
                            "the credential renewal store could not be closed".to_owned()
                        })?;
                        return Ok(RenewalOutcome::Retryable {
                            reason: "the credential provider returned no sign-in file".to_owned(),
                            retry_at_ms,
                        });
                    }
                    if candidate == input {
                        let retry_at_ms = mark_unchanged(&mut state, before_expiry, now_ms);
                        state.revision += 1;
                        update_stored_metadata(&mut transaction, scope, profile, &state, now_ms)
                            .await?;
                        transaction.commit().await.map_err(|_| {
                            "the credential renewal store could not be closed".to_owned()
                        })?;
                        return Ok(RenewalOutcome::Unchanged {
                            retry_at_ms: Some(retry_at_ms),
                        });
                    }
                    let candidate_fingerprint = fingerprint(&candidate);
                    state.files = candidate;
                    state.revision += 1;
                    state.terminal = None;
                    state.refused_fingerprint = None;
                    state.failures = 0;
                    state.next_attempt_at_ms = 0;
                    update_stored_credential(&mut transaction, scope, profile, &state, now_ms)
                        .await?;
                    transaction.commit().await.map_err(|_| {
                        "the credential renewal store could not be closed".to_owned()
                    })?;
                    if let Err(error) = write_profile_files(config, profile, recipe, &state.files) {
                        return Ok(RenewalOutcome::Retryable {
                            reason: format!(
                                "the rotated credential was saved but its profile copy could not be written: {error}"
                            ),
                            retry_at_ms: now_ms + FIRST_RETRY_MS,
                        });
                    }
                    let validation =
                        validate_candidate(recipe, &state.files, before_expiry, now_ms);
                    if !matches!(validation.outcome, RenewalOutcome::Renewed { .. }) {
                        let mut transaction = pool.begin().await.map_err(|_| {
                            "the credential renewal store could not be opened".to_owned()
                        })?;
                        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                            .bind(&lock_key)
                            .execute(&mut *transaction)
                            .await
                            .map_err(|_| {
                                "the credential renewal store could not be locked".to_owned()
                            })?;
                        state.terminal = validation.terminal;
                        state.failures = validation.failures;
                        state.next_attempt_at_ms = validation.next_attempt_at_ms;
                        if validation.terminal.is_some() {
                            state.refused_fingerprint = Some(candidate_fingerprint);
                        }
                        state.revision += 1;
                        update_stored_metadata(&mut transaction, scope, profile, &state, now_ms)
                            .await?;
                        transaction.commit().await.map_err(|_| {
                            "the credential renewal store could not be closed".to_owned()
                        })?;
                    }
                    Ok(validation.outcome)
                }
                Err(RenewalFailure::Transient(reason)) => {
                    let retry_at_ms = mark_transient(&mut state, now_ms);
                    state.revision += 1;
                    update_stored_metadata(&mut transaction, scope, profile, &state, now_ms)
                        .await?;
                    transaction.commit().await.map_err(|_| {
                        "the credential renewal store could not be closed".to_owned()
                    })?;
                    Ok(RenewalOutcome::Retryable {
                        reason,
                        retry_at_ms,
                    })
                }
                Err(RenewalFailure::Revoked(reason)) => {
                    let kind = TerminalKind::Revoked;
                    mark_terminal(&mut state, kind, now_ms);
                    state.revision += 1;
                    update_stored_metadata(&mut transaction, scope, profile, &state, now_ms)
                        .await?;
                    transaction.commit().await.map_err(|_| {
                        "the credential renewal store could not be closed".to_owned()
                    })?;
                    Ok(RenewalOutcome::Terminal { kind, reason })
                }
                Err(RenewalFailure::Expired(reason)) => {
                    let kind = TerminalKind::Expired;
                    mark_terminal(&mut state, kind, now_ms);
                    state.revision += 1;
                    update_stored_metadata(&mut transaction, scope, profile, &state, now_ms)
                        .await?;
                    transaction.commit().await.map_err(|_| {
                        "the credential renewal store could not be closed".to_owned()
                    })?;
                    Ok(RenewalOutcome::Terminal { kind, reason })
                }
            },
        }
    }
}

#[cfg(test)]
impl RenewalService {
    fn with_postgres(pool: PgPool, renewer: Arc<dyn CredentialRenewer>) -> Self {
        Self {
            store: Store::Postgres(pool),
            renewer,
        }
    }
}

struct Validation {
    outcome: RenewalOutcome,
    terminal: Option<TerminalKind>,
    failures: u32,
    next_attempt_at_ms: i64,
}

fn decide(recipe: &ProfileRecipe, state: &StoredCredential, now_ms: i64) -> Decision {
    let current_fingerprint = fingerprint(&state.files);
    if let Some(kind) = state.terminal
        && state.refused_fingerprint.as_deref() == Some(current_fingerprint.as_str())
    {
        return Decision::Return(RenewalOutcome::Terminal {
            kind,
            reason: kind.reason().to_owned(),
        });
    }
    if recipe.sign_in_renewal.is_none() {
        return Decision::Return(RenewalOutcome::NothingToRenew);
    }
    let renewable_until = renewable_until_of(recipe, &state.files);
    if renewable_until.is_some_and(|until| until <= now_ms) {
        let kind = TerminalKind::Expired;
        return Decision::MarkTerminal {
            kind,
            outcome: RenewalOutcome::Terminal {
                kind,
                reason: kind.reason().to_owned(),
            },
        };
    }
    if state.next_attempt_at_ms > now_ms {
        return Decision::Return(RenewalOutcome::Retryable {
            reason: "the credential renewal is waiting for its retry time".to_owned(),
            retry_at_ms: state.next_attempt_at_ms,
        });
    }
    let Some(expiry) = expiry_of(recipe, &state.files) else {
        return Decision::Return(RenewalOutcome::NoSignIn);
    };
    if expiry > now_ms + freshness::RENEW_WITHIN_MS {
        return Decision::Return(RenewalOutcome::NotDue {
            next_due_ms: Some(expiry - freshness::RENEW_WITHIN_MS),
        });
    }
    let mut input = state.files.clone();
    if let (Some(rewrite), Some(name)) = (recipe.sign_in_due_now, recipe.sign_in_file) {
        let Some(contents) = input.get(name) else {
            return Decision::Return(RenewalOutcome::NoSignIn);
        };
        let Some(rewritten) = rewrite(contents) else {
            return Decision::Return(RenewalOutcome::Retryable {
                reason: "the sign-in could not be prepared for renewal".to_owned(),
                retry_at_ms: now_ms + FIRST_RETRY_MS,
            });
        };
        input.insert(name.to_owned(), rewritten);
    }
    Decision::Renew {
        input,
        before_expiry: expiry,
    }
}

fn validate_candidate(
    recipe: &ProfileRecipe,
    candidate: &BTreeMap<String, String>,
    before_expiry: i64,
    now_ms: i64,
) -> Validation {
    let expiry = expiry_of(recipe, candidate);
    let renewable_until = renewable_until_of(recipe, candidate);
    let can_renew =
        recipe.sign_in_renewal.is_some() && renewable_until.is_none_or(|until| until > now_ms);
    if !can_renew || (expiry.is_some_and(|at| at <= now_ms) && !can_renew) {
        let kind = TerminalKind::Expired;
        return Validation {
            outcome: RenewalOutcome::Terminal {
                kind,
                reason: kind.reason().to_owned(),
            },
            terminal: Some(kind),
            failures: 0,
            next_attempt_at_ms: 0,
        };
    }
    if expiry.is_some_and(|after| after > before_expiry) {
        return Validation {
            outcome: RenewalOutcome::Renewed {
                expires_at_ms: expiry,
            },
            terminal: None,
            failures: 0,
            next_attempt_at_ms: 0,
        };
    }
    let next_attempt_at_ms = match expiry {
        Some(expires) if expires - LAST_CHANCE_MS > now_ms => expires - LAST_CHANCE_MS,
        _ => now_ms + FIRST_RETRY_MS,
    };
    Validation {
        outcome: RenewalOutcome::Unchanged {
            retry_at_ms: Some(next_attempt_at_ms),
        },
        terminal: None,
        failures: 1,
        next_attempt_at_ms,
    }
}

fn mark_terminal(state: &mut StoredCredential, kind: TerminalKind, _now_ms: i64) {
    state.terminal = Some(kind);
    state.refused_fingerprint = Some(fingerprint(&state.files));
    state.failures = 0;
    state.next_attempt_at_ms = 0;
}

fn mark_transient(state: &mut StoredCredential, now_ms: i64) -> i64 {
    state.terminal = None;
    state.refused_fingerprint = None;
    state.failures = state.failures.saturating_add(1).min(10);
    let retry_at_ms = now_ms + retry_delay_ms(state.failures);
    state.next_attempt_at_ms = retry_at_ms;
    retry_at_ms
}

fn mark_unchanged(state: &mut StoredCredential, before_expiry: i64, now_ms: i64) -> i64 {
    state.terminal = None;
    state.refused_fingerprint = None;
    state.failures = state.failures.saturating_add(1).min(10);
    let retry_at_ms = if before_expiry - LAST_CHANCE_MS > now_ms {
        before_expiry - LAST_CHANCE_MS
    } else {
        now_ms + FIRST_RETRY_MS
    };
    state.next_attempt_at_ms = retry_at_ms;
    retry_at_ms
}

fn retry_delay_ms(failures: u32) -> i64 {
    let shift = failures.saturating_sub(1).min(5);
    FIRST_RETRY_MS
        .saturating_mul(1i64 << shift)
        .min(LONGEST_RETRY_MS)
}

fn expiry_of(recipe: &ProfileRecipe, files: &BTreeMap<String, String>) -> Option<i64> {
    let name = recipe.sign_in_file?;
    let contents = files.get(name)?;
    (recipe.read_sign_in_expiry?)(contents)
}

fn renewable_until_of(recipe: &ProfileRecipe, files: &BTreeMap<String, String>) -> Option<i64> {
    let name = recipe.sign_in_file?;
    let contents = files.get(name)?;
    (recipe.read_sign_in_renewable_until?)(contents)
}

fn has_sign_in(recipe: &ProfileRecipe, files: &BTreeMap<String, String>) -> bool {
    recipe
        .sign_in_file
        .and_then(|name| files.get(name))
        .is_some_and(|contents| !contents.is_empty())
}

fn fingerprint(files: &BTreeMap<String, String>) -> String {
    let mut hasher = blake3::Hasher::new();
    for (name, contents) in files {
        hasher.update(name.as_bytes());
        hasher.update(b"\0");
        hasher.update(contents.as_bytes());
        hasher.update(b"\0");
    }
    hasher.finalize().to_hex().to_string()
}

fn read_profile_files(directory: &Path, recipe: &ProfileRecipe) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    for name in recipe.sign_in_files {
        if let Ok(contents) = fs::read_to_string(directory.join(name)) {
            files.insert((*name).to_owned(), contents);
        }
    }
    files
}

fn write_profile_files(
    config: &Config,
    profile: &str,
    recipe: &ProfileRecipe,
    files: &BTreeMap<String, String>,
) -> Result<(), String> {
    let directory = config.profile_dir(profile);
    private_directory(&directory).map_err(|error| error.to_string())?;
    let mut staged = Vec::new();
    for name in recipe.sign_in_files {
        let Some(contents) = files.get(*name) else {
            continue;
        };
        let target = directory.join(name);
        if let Some(parent) = target.parent()
            && parent != directory
        {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .map_err(|_| "the profile directory could not be written".to_owned())?;
        }
        let temporary = target.with_file_name(format!(
            ".{}.renewal-{}",
            target.file_name().unwrap_or_default().to_string_lossy(),
            uuid::Uuid::new_v4()
        ));
        let result = (|| -> Result<(), String> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)
                .map_err(|_| "the credential file could not be written".to_owned())?;
            file.write_all(contents.as_bytes())
                .map_err(|_| "the credential file could not be written".to_owned())?;
            file.sync_all()
                .map_err(|_| "the credential file could not be written".to_owned())?;
            Ok(())
        })();
        if let Err(error) = result {
            let _ = fs::remove_file(&temporary);
            for (temporary, _) in staged {
                let _ = fs::remove_file(temporary);
            }
            return Err(error);
        }
        staged.push((temporary, target));
    }
    for (temporary, target) in &staged {
        if fs::rename(temporary, target).is_err() {
            for (temporary, _) in &staged {
                let _ = fs::remove_file(temporary);
            }
            return Err("the credential file could not be replaced".to_owned());
        }
    }
    Ok(())
}

fn local_is_newer(
    recipe: &ProfileRecipe,
    stored: &StoredCredential,
    local: &BTreeMap<String, String>,
    _now_ms: i64,
) -> bool {
    let local_fp = fingerprint(local);
    if stored.terminal.is_some() && stored.refused_fingerprint.as_deref() != Some(local_fp.as_str())
    {
        return true;
    }
    match (expiry_of(recipe, local), expiry_of(recipe, &stored.files)) {
        (Some(local), Some(stored)) => local > stored,
        (Some(_), None) => true,
        _ => false,
    }
}

fn local_path(config: &Config, profile: &str, extension: &str) -> PathBuf {
    let directory = config.scoped_data_dir().join("credential-renewal");
    let name = profile.replace(['/', '\\'], "__");
    directory.join(format!("{name}.{extension}"))
}

async fn acquire_file_lock(path: PathBuf) -> Result<File, String> {
    spawn_blocking(move || {
        let parent = path
            .parent()
            .ok_or_else(|| "the credential renewal lock has no directory".to_owned())?;
        private_directory(parent).map_err(|error| error.to_string())?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .map_err(|_| "the credential renewal lock could not be opened".to_owned())?;
        file.lock()
            .map_err(|_| "the credential renewal lock could not be taken".to_owned())?;
        Ok(file)
    })
    .await
    .map_err(|_| "the credential renewal lock could not be taken".to_owned())?
}

fn read_local_meta(path: &Path) -> Result<LocalMeta, String> {
    match fs::read_to_string(path) {
        Ok(contents) => serde_json::from_str(&contents)
            .map_err(|_| "the credential renewal state is unreadable".to_owned()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(LocalMeta::default()),
        Err(_) => Err("the credential renewal state could not be read".to_owned()),
    }
}

fn local_meta(state: &StoredCredential) -> LocalMeta {
    LocalMeta {
        fingerprint: fingerprint(&state.files),
        revision: state.revision,
        terminal: state.terminal,
        refused_fingerprint: state.refused_fingerprint.clone(),
        failures: state.failures,
        next_attempt_at_ms: state.next_attempt_at_ms,
    }
}

fn save_local_meta(path: &Path, meta: &LocalMeta) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "the credential renewal state has no directory".to_owned())?;
    private_directory(parent).map_err(|error| error.to_string())?;
    let bytes = serde_json::to_vec(meta)
        .map_err(|_| "the credential renewal state could not be encoded".to_owned())?;
    let temporary = path.with_file_name(format!(
        ".{}.state-{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        uuid::Uuid::new_v4()
    ));
    let result = (|| -> Result<(), String> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
            .map_err(|_| "the credential renewal state could not be written".to_owned())?;
        file.write_all(&bytes)
            .map_err(|_| "the credential renewal state could not be written".to_owned())?;
        file.sync_all()
            .map_err(|_| "the credential renewal state could not be written".to_owned())?;
        fs::rename(&temporary, path)
            .map_err(|_| "the credential renewal state could not be replaced".to_owned())?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn stored_from_row(row: CredentialRow) -> Result<StoredCredential, String> {
    let files: BTreeMap<String, String> = serde_json::from_str(&row.files)
        .map_err(|_| "the stored credential profile is unreadable".to_owned())?;
    let terminal = row.terminal.as_deref().and_then(TerminalKind::from_code);
    Ok(StoredCredential {
        files,
        revision: row.revision,
        terminal,
        refused_fingerprint: row.refused_fingerprint,
        failures: row.failures.max(0) as u32,
        next_attempt_at_ms: row.next_attempt_at_ms,
    })
}

async fn insert_credential(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    scope: &str,
    profile: &str,
    state: &StoredCredential,
    now_ms: i64,
) -> Result<(), String> {
    let files = serde_json::to_string(&state.files)
        .map_err(|_| "the credential profile could not be encoded".to_owned())?;
    sqlx::query(
        "INSERT INTO credential_profile \
         (scope, profile, files, revision, terminal, refused_fingerprint, failures, \
          next_attempt_at_ms, updated_at_ms) \
         VALUES ($1, $2, $3, 1, $4, $5, $6, $7, $8)",
    )
    .bind(scope)
    .bind(profile)
    .bind(files)
    .bind(state.terminal.map(TerminalKind::code))
    .bind(&state.refused_fingerprint)
    .bind(state.failures as i32)
    .bind(state.next_attempt_at_ms)
    .bind(now_ms)
    .execute(&mut **transaction)
    .await
    .map_err(|_| "the credential profile could not be stored".to_owned())?;
    Ok(())
}

async fn update_stored_credential(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    scope: &str,
    profile: &str,
    state: &StoredCredential,
    now_ms: i64,
) -> Result<(), String> {
    let files = serde_json::to_string(&state.files)
        .map_err(|_| "the credential profile could not be encoded".to_owned())?;
    let expected_revision = state.revision - 1;
    let updated = sqlx::query(
        "UPDATE credential_profile SET files = $3, revision = $4, terminal = NULL, \
         refused_fingerprint = NULL, failures = 0, next_attempt_at_ms = 0, updated_at_ms = $5 \
         WHERE scope = $1 AND profile = $2 AND revision = $6",
    )
    .bind(scope)
    .bind(profile)
    .bind(files)
    .bind(state.revision)
    .bind(now_ms)
    .bind(expected_revision)
    .execute(&mut **transaction)
    .await
    .map_err(|_| "the rotated credential could not be stored".to_owned())?;
    if updated.rows_affected() != 1 {
        return Err("the credential profile changed concurrently; retry".to_owned());
    }
    Ok(())
}

async fn update_stored_metadata(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    scope: &str,
    profile: &str,
    state: &StoredCredential,
    now_ms: i64,
) -> Result<(), String> {
    let expected_revision = state.revision - 1;
    let updated = sqlx::query(
        "UPDATE credential_profile SET revision = $3, terminal = $4, refused_fingerprint = $5, \
         failures = $6, next_attempt_at_ms = $7, updated_at_ms = $8 \
         WHERE scope = $1 AND profile = $2 AND revision = $9",
    )
    .bind(scope)
    .bind(profile)
    .bind(state.revision)
    .bind(state.terminal.map(TerminalKind::code))
    .bind(&state.refused_fingerprint)
    .bind(state.failures as i32)
    .bind(state.next_attempt_at_ms)
    .bind(now_ms)
    .bind(expected_revision)
    .execute(&mut **transaction)
    .await
    .map_err(|_| "the credential renewal state could not be stored".to_owned())?;
    if updated.rows_affected() != 1 {
        return Err("the credential profile changed concurrently; retry".to_owned());
    }
    Ok(())
}

fn discovered_profiles(config: &Config) -> Vec<(Option<String>, String)> {
    let mut found = Vec::new();
    for profile in keeper::profiles(config) {
        if profile.starts_with("operators/") {
            continue;
        }
        found.push((None, profile));
    }
    let operators = config.data_dir().join("operators");
    let Ok(entries) = fs::read_dir(&operators) else {
        return found;
    };
    for entry in entries.flatten() {
        if !entry.path().is_dir() {
            continue;
        }
        let Some(owner) = entry.file_name().into_string().ok() else {
            continue;
        };
        let Ok(scoped) = config.for_operator(&owner) else {
            continue;
        };
        for profile in keeper::profiles(&scoped) {
            found.push((Some(owner.clone()), profile));
        }
    }
    found
}

#[async_trait]
impl CredentialRenewer for CoordinatorRenewer {
    async fn renew(
        &self,
        recipe: &ProfileRecipe,
        input: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>, RenewalFailure> {
        private_directory(&self.temp_root).map_err(|_| {
            RenewalFailure::Transient("the renewal directory could not be prepared".to_owned())
        })?;
        let directory = tempfile::Builder::new()
            .prefix("profile-")
            .tempdir_in(&self.temp_root)
            .map_err(|_| {
                RenewalFailure::Transient("the renewal directory could not be created".to_owned())
            })?;
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).map_err(|_| {
            RenewalFailure::Transient("the renewal directory could not be prepared".to_owned())
        })?;
        for name in recipe.sign_in_files {
            let Some(contents) = input.get(*name) else {
                continue;
            };
            let target = directory.path().join(name);
            if let Some(parent) = target.parent() {
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)
                    .map_err(|_| {
                        RenewalFailure::Transient(
                            "the renewal profile could not be prepared".to_owned(),
                        )
                    })?;
            }
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&target)
                .map_err(|_| {
                    RenewalFailure::Transient(
                        "the renewal profile could not be prepared".to_owned(),
                    )
                })?;
            file.write_all(contents.as_bytes()).map_err(|_| {
                RenewalFailure::Transient("the renewal profile could not be prepared".to_owned())
            })?;
        }
        let status = if let Some(hook) = &self.hook {
            let mut process = Command::new("sh");
            process
                .arg("-c")
                .arg(hook)
                .env("ALTITUDE_CREDENTIAL_PROFILE", directory.path())
                .env(
                    "ALTITUDE_CREDENTIAL_SIGN_IN_FILE",
                    recipe.sign_in_file.unwrap_or(""),
                )
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            match timeout(self.timeout, process.status()).await {
                Ok(Ok(status)) => status,
                Ok(Err(_)) => {
                    return Err(RenewalFailure::Transient(
                        "the credential renewal hook could not run".to_owned(),
                    ));
                }
                Err(_) => {
                    return Err(RenewalFailure::Transient(
                        "the credential renewal hook timed out".to_owned(),
                    ));
                }
            }
        } else {
            let command = recipe.sign_in_renewal.ok_or_else(|| {
                RenewalFailure::Transient(
                    "this profile has no supported renewal command".to_owned(),
                )
            })?;
            let guest_root =
                recipe
                    .directories
                    .first()
                    .map(|directory| match directory.guest_path {
                        GuestPath::Absolute(path) | GuestPath::HomeRelative(path) => {
                            path.to_owned()
                        }
                    });
            let mut process = Command::new("sh");
            process
                .arg("-c")
                .arg(command)
                .env_clear()
                .env(
                    "PATH",
                    env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".to_owned()),
                )
                .env("HOME", directory.path())
                .env("TMPDIR", directory.path());
            for (name, value) in &recipe.env_vars {
                let value = if guest_root.as_deref() == Some(*value) {
                    directory.path().to_string_lossy().into_owned()
                } else {
                    (*value).to_owned()
                };
                process.env(name, value);
            }
            process
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            match timeout(self.timeout, process.status()).await {
                Ok(Ok(status)) => status,
                Ok(Err(_)) => {
                    return Err(RenewalFailure::Transient(
                        "the renewal command could not run on the coordinator; install it or configure a [credentials] renew hook".to_owned(),
                    ));
                }
                Err(_) => {
                    return Err(RenewalFailure::Transient(
                        "the renewal command timed out".to_owned(),
                    ));
                }
            }
        };
        let code = status.code();
        let failed = match code {
            Some(0) => None,
            Some(HOOK_TRANSIENT_EXIT) => Some(RenewalFailure::Transient(
                "the credential provider was temporarily unavailable".to_owned(),
            )),
            Some(HOOK_REVOKED_EXIT) => Some(RenewalFailure::Revoked(
                "the credential provider refused the refresh grant".to_owned(),
            )),
            Some(HOOK_EXPIRED_EXIT) => Some(RenewalFailure::Expired(
                "the credential expired and needs a new sign-in".to_owned(),
            )),
            Some(127) if self.hook.is_none() => Some(RenewalFailure::Transient(
                "the renewal command is not available on the coordinator; install it or configure a [credentials] renew hook".to_owned(),
            )),
            Some(other) if self.hook.is_some() => Some(RenewalFailure::Transient(
                format!("the credential renewal hook exited with status {other}"),
            )),
            Some(_) => Some(RenewalFailure::Revoked(
                "the credential provider refused to renew; sign in again".to_owned(),
            )),
            None => Some(RenewalFailure::Transient(
                "the credential renewal was terminated".to_owned(),
            )),
        };
        if let Some(failure) = failed {
            return Err(failure);
        }
        let files = read_profile_files(directory.path(), recipe);
        if !has_sign_in(recipe, &files) {
            return Err(RenewalFailure::Transient(
                "the credential provider returned no sign-in file".to_owned(),
            ));
        }
        Ok(files)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentEngines;
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
    use std::{
        env,
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };
    use tokio::time::sleep;

    #[derive(Clone)]
    enum FakeBehavior {
        Rotate {
            delay_ms: u64,
            expires_at_ms: i64,
            access: String,
            refresh: String,
        },
        Unchanged {
            delay_ms: u64,
        },
        Transient(String),
        Revoked(String),
    }

    struct FakeProvider {
        calls: AtomicUsize,
        behavior: Mutex<FakeBehavior>,
        seen_refresh: Mutex<Vec<String>>,
    }

    impl FakeProvider {
        fn new(behavior: FakeBehavior) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                behavior: Mutex::new(behavior),
                seen_refresh: Mutex::new(Vec::new()),
            }
        }

        fn set(&self, behavior: FakeBehavior) {
            *self.behavior.lock().unwrap() = behavior;
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl CredentialRenewer for FakeProvider {
        async fn renew(
            &self,
            _recipe: &ProfileRecipe,
            input: &BTreeMap<String, String>,
        ) -> Result<BTreeMap<String, String>, RenewalFailure> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(contents) = input.get(".credentials.json")
                && let Ok(value) = serde_json::from_str::<serde_json::Value>(contents)
                && let Some(refresh) = value
                    .get("claudeAiOauth")
                    .and_then(|oauth| oauth.get("refreshToken"))
                    .and_then(|token| token.as_str())
            {
                self.seen_refresh.lock().unwrap().push(refresh.to_owned());
            }
            let behavior = self.behavior.lock().unwrap().clone();
            match behavior {
                FakeBehavior::Rotate {
                    delay_ms,
                    expires_at_ms,
                    access,
                    refresh,
                } => {
                    sleep(Duration::from_millis(delay_ms)).await;
                    let mut files = input.clone();
                    let mut value: serde_json::Value =
                        serde_json::from_str(files.get(".credentials.json").unwrap()).unwrap();
                    let oauth = value.get_mut("claudeAiOauth").unwrap();
                    oauth["accessToken"] = serde_json::json!(access);
                    oauth["refreshToken"] = serde_json::json!(refresh);
                    oauth["expiresAt"] = serde_json::json!(expires_at_ms);
                    oauth["refreshTokenExpiresAt"] = serde_json::json!(expires_at_ms + 3_600_000);
                    files.insert(".credentials.json".to_owned(), value.to_string());
                    Ok(files)
                }
                FakeBehavior::Unchanged { delay_ms } => {
                    sleep(Duration::from_millis(delay_ms)).await;
                    Ok(input.clone())
                }
                FakeBehavior::Transient(reason) => Err(RenewalFailure::Transient(reason)),
                FakeBehavior::Revoked(reason) => Err(RenewalFailure::Revoked(reason)),
            }
        }
    }

    fn claude_credential(
        expires_at_ms: i64,
        refresh_until_ms: i64,
        access: &str,
        refresh: &str,
    ) -> String {
        serde_json::json!({
            "claudeAiOauth": {
                "accessToken": access,
                "refreshToken": refresh,
                "expiresAt": expires_at_ms,
                "refreshTokenExpiresAt": refresh_until_ms,
                "scopes": ["user:inference"],
            }
        })
        .to_string()
    }

    fn fixture() -> (tempfile::TempDir, Config, ProfileRecipe) {
        let root = tempfile::tempdir().unwrap();
        let config = Config::at(
            root.path().join("config"),
            root.path().join("data"),
            root.path().join("cache"),
        );
        let recipe = profile_recipe("agents/claude", &AgentEngines::new()).unwrap();
        (root, config, recipe)
    }

    fn write_local_profile(config: &Config, profile: &str, contents: &str) {
        let directory = config.profile_dir(profile);
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join(".credentials.json"), contents).unwrap();
    }

    fn write_local(config: &Config, contents: &str) {
        write_local_profile(config, "agents/claude", contents);
    }

    fn service(provider: Arc<FakeProvider>) -> RenewalService {
        RenewalService {
            store: Store::Local,
            renewer: provider,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn local_lifecycle_serializes_restarts_and_distinguishes_outcomes() {
        let (_root, config, recipe) = fixture();
        let now = freshness::now_ms();
        let sentinel = "sentinel-refresh-secret";
        write_local(
            &config,
            &claude_credential(now + 60_000, now + 100_000, "old-access", sentinel),
        );
        let provider = Arc::new(FakeProvider::new(FakeBehavior::Rotate {
            delay_ms: 80,
            expires_at_ms: now + 3_600_000,
            access: "fresh-access".to_owned(),
            refresh: "fresh-refresh".to_owned(),
        }));
        let left = service(Arc::clone(&provider));
        let right = service(Arc::clone(&provider));
        let (a, b) = tokio::join!(
            left.renew_profile(&config, "agents/claude", &recipe, now),
            right.renew_profile(&config, "agents/claude", &recipe, now),
        );
        let outcomes = [a.unwrap(), b.unwrap()];
        assert_eq!(
            provider.calls(),
            1,
            "two concurrent invocations refresh once"
        );
        assert!(
            outcomes
                .iter()
                .any(|outcome| matches!(outcome, RenewalOutcome::Renewed { .. }))
        );
        assert!(
            outcomes
                .iter()
                .any(|outcome| matches!(outcome, RenewalOutcome::NotDue { .. }))
        );
        let updated = fs::read_to_string(
            config
                .profile_dir("agents/claude")
                .join(".credentials.json"),
        )
        .unwrap();
        assert!(updated.contains("fresh-refresh"));
        assert!(!updated.contains(sentinel));

        let fresh = service(Arc::clone(&provider));
        assert!(matches!(
            fresh
                .renew_profile(&config, "agents/claude", &recipe, now + 1_000)
                .await
                .unwrap(),
            RenewalOutcome::NotDue { .. }
        ));
        assert_eq!(
            provider.calls(),
            1,
            "a restart does not refresh a fresh credential"
        );

        // A transient refusal is durable and retryable without spending the grant again.
        let transient_now = now + 10_000;
        write_local(
            &config,
            &claude_credential(
                transient_now + 60_000,
                transient_now + 100_000,
                "transient-access",
                "transient-refresh",
            ),
        );
        provider.set(FakeBehavior::Transient("provider unavailable".to_owned()));
        let first = service(Arc::clone(&provider));
        let outcome = first
            .renew_profile(&config, "agents/claude", &recipe, transient_now)
            .await
            .unwrap();
        let retry_at = match outcome {
            RenewalOutcome::Retryable { retry_at_ms, .. } => retry_at_ms,
            other => panic!("expected retryable, got {other:?}"),
        };
        let before = provider.calls();
        let restarted = service(Arc::clone(&provider));
        let deferred = restarted
            .renew_profile(&config, "agents/claude", &recipe, transient_now + 1)
            .await
            .unwrap();
        assert!(matches!(deferred, RenewalOutcome::Retryable { .. }));
        assert_eq!(
            provider.calls(),
            before,
            "durable backoff survives a restart"
        );
        let recovered = restarted
            .renew_profile(&config, "agents/claude", &recipe, retry_at)
            .await
            .unwrap();
        assert!(matches!(recovered, RenewalOutcome::Retryable { .. }));

        // A revoked refusal is terminal and not retried on a cold boot.
        let revoked_now = transient_now + 1_000_000;
        write_local(
            &config,
            &claude_credential(
                revoked_now + 60_000,
                revoked_now + 100_000,
                "revoked-access",
                "revoked-refresh",
            ),
        );
        provider.set(FakeBehavior::Revoked("refresh grant refused".to_owned()));
        let revoked = service(Arc::clone(&provider))
            .renew_profile(&config, "agents/claude", &recipe, revoked_now)
            .await
            .unwrap();
        assert!(matches!(
            revoked,
            RenewalOutcome::Terminal {
                kind: TerminalKind::Revoked,
                ..
            }
        ));
        let after_revoke = provider.calls();
        let cold = service(Arc::clone(&provider))
            .renew_profile(&config, "agents/claude", &recipe, revoked_now + 1_000)
            .await
            .unwrap();
        assert!(matches!(
            cold,
            RenewalOutcome::Terminal {
                kind: TerminalKind::Revoked,
                ..
            }
        ));
        assert_eq!(
            provider.calls(),
            after_revoke,
            "revoked credential is not retried"
        );

        // An entirely expired grant is distinguished without calling the provider.
        let expired_now = revoked_now + 1_000_000;
        write_local(
            &config,
            &claude_credential(
                expired_now - 120_000,
                expired_now - 60_000,
                "expired-access",
                "expired-refresh",
            ),
        );
        let before_expired = provider.calls();
        let expired = service(Arc::clone(&provider))
            .renew_profile(&config, "agents/claude", &recipe, expired_now)
            .await
            .unwrap();
        assert!(matches!(
            expired,
            RenewalOutcome::Terminal {
                kind: TerminalKind::Expired,
                ..
            }
        ));
        assert_eq!(
            provider.calls(),
            before_expired,
            "expired grant makes no provider call"
        );

        // An unchanged renewal persists the candidate but schedules a bounded retry.
        let unchanged_now = expired_now + 1_000_000;
        write_local(
            &config,
            &claude_credential(
                unchanged_now + 60_000,
                unchanged_now + 100_000,
                "unchanged-access",
                "unchanged-refresh",
            ),
        );
        provider.set(FakeBehavior::Unchanged { delay_ms: 0 });
        let unchanged = service(Arc::clone(&provider))
            .renew_profile(&config, "agents/claude", &recipe, unchanged_now)
            .await
            .unwrap();
        assert!(matches!(
            unchanged,
            RenewalOutcome::Unchanged {
                retry_at_ms: Some(_)
            }
        ));
        let serialized = format!("{unchanged:?}");
        assert!(!serialized.contains(sentinel));
        assert!(!serialized.contains("unchanged-refresh"));
        let preserved = fs::read_to_string(
            config
                .profile_dir("agents/claude")
                .join(".credentials.json"),
        )
        .unwrap();
        assert!(preserved.contains("unchanged-access"));
        assert!(preserved.contains("unchanged-refresh"));

        // A provider that rotates the refresh token without moving the deadline has
        // still spent the grant: the candidate is persisted before validation fails.
        let rotated_now = unchanged_now + 1_000_000;
        write_local(
            &config,
            &claude_credential(
                rotated_now + 60_000,
                rotated_now + 100_000,
                "rotated-access",
                "rotated-old",
            ),
        );
        provider.set(FakeBehavior::Rotate {
            delay_ms: 0,
            expires_at_ms: rotated_now + 60_000,
            access: "rotated-access".to_owned(),
            refresh: "rotated-new".to_owned(),
        });
        let same_deadline = service(Arc::clone(&provider))
            .renew_profile(&config, "agents/claude", &recipe, rotated_now)
            .await
            .unwrap();
        assert!(matches!(
            same_deadline,
            RenewalOutcome::Unchanged {
                retry_at_ms: Some(_)
            }
        ));
        let persisted = fs::read_to_string(
            config
                .profile_dir("agents/claude")
                .join(".credentials.json"),
        )
        .unwrap();
        assert!(
            persisted.contains("rotated-new"),
            "the rotation was lost to validation"
        );
    }

    async fn isolated_postgres() -> Option<(PgPool, PgPool, String)> {
        let url = env::var("ALTITUDE_TEST_POSTGRES").ok()?;
        let admin = PgPool::connect(&url).await.expect("the fixture server");
        let schema = format!("altitude_alt119_{}", uuid::Uuid::new_v4().simple());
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
        sqlx::raw_sql(include_str!("../task/store/postgres_schema.sql"))
            .execute(&pool)
            .await
            .expect("the fixture schema");
        Some((admin, pool, schema))
    }

    async fn drop_schema(admin: &PgPool, schema: &str) {
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(admin)
            .await
            .expect("the fixture schema is dropped");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn postgres_profile_survives_cold_start_concurrency_and_failed_persistence() {
        let Some((admin, pool, schema)) = isolated_postgres().await else {
            return;
        };
        let (_root, config, recipe) = fixture();
        let now = freshness::now_ms();
        let agents = AgentEngines::new();
        let claude = "agents/claude";
        let concurrent = "agents/claude/concurrent";
        let failing = "agents/claude/fail";
        let revoked = "agents/claude/revoked";
        let sentinel = "pg-sentinel-refresh";

        // First cold boot imports the local sign-in and persists the rotation before
        // returning; the next cold boot restores the rotated credential with no local file.
        write_local_profile(
            &config,
            claude,
            &claude_credential(now + 60_000, now + 100_000, "old-access", sentinel),
        );
        let provider = Arc::new(FakeProvider::new(FakeBehavior::Rotate {
            delay_ms: 20,
            expires_at_ms: now + 3_600_000,
            access: "pg-fresh-access".to_owned(),
            refresh: "pg-fresh-refresh".to_owned(),
        }));
        let service = RenewalService::with_postgres(pool.clone(), Arc::clone(&provider) as _);
        assert!(matches!(
            service
                .renew_profile(&config, claude, &recipe, now)
                .await
                .unwrap(),
            RenewalOutcome::Renewed { .. }
        ));
        assert_eq!(provider.calls(), 1);
        fs::remove_dir_all(config.profile_dir(claude)).unwrap();
        let cold = RenewalService::with_postgres(pool.clone(), Arc::clone(&provider) as _);
        assert!(matches!(
            cold.renew_profile(&config, claude, &recipe, now + 1_000)
                .await
                .unwrap(),
            RenewalOutcome::NotDue { .. }
        ));
        assert_eq!(
            provider.calls(),
            1,
            "cold boot refreshed an up-to-date credential"
        );
        let restored =
            fs::read_to_string(config.profile_dir(claude).join(".credentials.json")).unwrap();
        assert!(restored.contains("pg-fresh-refresh"));
        assert!(!restored.contains(sentinel));

        // Two concurrent invocations serialize on the advisory lock and rotate once.
        let concurrent_recipe = profile_recipe(concurrent, &agents).unwrap();
        write_local_profile(
            &config,
            concurrent,
            &claude_credential(now + 60_000, now + 100_000, "old-access", "concurrent-old"),
        );
        let concurrent_provider = Arc::new(FakeProvider::new(FakeBehavior::Rotate {
            delay_ms: 80,
            expires_at_ms: now + 3_600_000,
            access: "concurrent-access".to_owned(),
            refresh: "concurrent-refresh".to_owned(),
        }));
        let left =
            RenewalService::with_postgres(pool.clone(), Arc::clone(&concurrent_provider) as _);
        let right =
            RenewalService::with_postgres(pool.clone(), Arc::clone(&concurrent_provider) as _);
        let (a, b) = tokio::join!(
            left.renew_profile(&config, concurrent, &concurrent_recipe, now),
            right.renew_profile(&config, concurrent, &concurrent_recipe, now),
        );
        let outcomes = [a.unwrap(), b.unwrap()];
        assert_eq!(
            concurrent_provider.calls(),
            1,
            "concurrent invocations refreshed once"
        );
        assert!(
            outcomes
                .iter()
                .any(|outcome| matches!(outcome, RenewalOutcome::Renewed { .. }))
        );
        assert!(
            outcomes
                .iter()
                .any(|outcome| matches!(outcome, RenewalOutcome::NotDue { .. }))
        );
        let revision: i64 = sqlx::query_scalar(
            "SELECT revision FROM credential_profile WHERE scope = '' AND profile = $1",
        )
        .bind(concurrent)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(revision, 2, "one import plus one rotation");

        // A provider rotation whose durable write fails leaves the old row intact and
        // retries on the next invocation with the old refresh token.
        let failing_recipe = profile_recipe(failing, &agents).unwrap();
        let old_files = serde_json::to_string(&BTreeMap::from([(
            ".credentials.json".to_owned(),
            claude_credential(now + 60_000, now + 100_000, "old-access", "failing-old"),
        )]))
        .unwrap();
        sqlx::query(
            "INSERT INTO credential_profile \
             (scope, profile, files, revision, updated_at_ms) VALUES ('', $1, $2, 1, $3)",
        )
        .bind(failing)
        .bind(&old_files)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        let failing_provider = Arc::new(FakeProvider::new(FakeBehavior::Rotate {
            delay_ms: 0,
            expires_at_ms: now + 3_600_000,
            access: "failing-fresh-access".to_owned(),
            refresh: "failing-fresh-refresh".to_owned(),
        }));
        sqlx::raw_sql(
            r#"
CREATE OR REPLACE FUNCTION altitude_fail_credential_update() RETURNS trigger LANGUAGE plpgsql AS
$$ BEGIN RAISE EXCEPTION 'simulated write failure'; END $$;
CREATE TRIGGER altitude_fail_credential_update BEFORE UPDATE ON credential_profile
FOR EACH ROW WHEN (OLD.profile = 'agents/claude/fail')
EXECUTE FUNCTION altitude_fail_credential_update();
"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let failing_service =
            RenewalService::with_postgres(pool.clone(), Arc::clone(&failing_provider) as _);
        let error = failing_service
            .renew_profile(&config, failing, &failing_recipe, now)
            .await
            .expect_err("the failed write must be reported");
        assert!(!error.contains("failing-old"));
        assert!(!error.contains("failing-fresh"));
        let (stored_files, stored_revision): (String, i64) = sqlx::query_as(
            "SELECT files, revision FROM credential_profile WHERE scope = '' AND profile = $1",
        )
        .bind(failing)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            stored_revision, 1,
            "a failed write left no partial rotation"
        );
        assert!(stored_files.contains("failing-old"));
        sqlx::query("DROP TRIGGER altitude_fail_credential_update ON credential_profile")
            .execute(&pool)
            .await
            .unwrap();
        let recovered = failing_service
            .renew_profile(&config, failing, &failing_recipe, now + 1)
            .await
            .unwrap();
        assert!(matches!(recovered, RenewalOutcome::Renewed { .. }));
        assert_eq!(
            failing_provider.seen_refresh.lock().unwrap().as_slice(),
            ["failing-old".to_owned(), "failing-old".to_owned()]
        );

        // A revoked grant is durable, is not retried on an ephemeral cold boot, and a
        // new sign-in clears it.
        let revoked_recipe = profile_recipe(revoked, &agents).unwrap();
        write_local_profile(
            &config,
            revoked,
            &claude_credential(now + 60_000, now + 100_000, "old-access", "revoked-old"),
        );
        let revoked_provider = Arc::new(FakeProvider::new(FakeBehavior::Revoked(
            "provider refused".to_owned(),
        )));
        let revoked_service =
            RenewalService::with_postgres(pool.clone(), Arc::clone(&revoked_provider) as _);
        assert!(matches!(
            revoked_service
                .renew_profile(&config, revoked, &revoked_recipe, now)
                .await
                .unwrap(),
            RenewalOutcome::Terminal {
                kind: TerminalKind::Revoked,
                ..
            }
        ));
        let calls_after_revoke = revoked_provider.calls();
        fs::remove_dir_all(config.profile_dir(revoked)).unwrap();
        let cold_revoked =
            RenewalService::with_postgres(pool.clone(), Arc::clone(&revoked_provider) as _);
        assert!(matches!(
            cold_revoked
                .renew_profile(&config, revoked, &revoked_recipe, now + 1_000)
                .await
                .unwrap(),
            RenewalOutcome::Terminal {
                kind: TerminalKind::Revoked,
                ..
            }
        ));
        assert_eq!(
            revoked_provider.calls(),
            calls_after_revoke,
            "revoked credential retried"
        );
        revoked_provider.set(FakeBehavior::Rotate {
            delay_ms: 0,
            expires_at_ms: now + 3_600_000,
            access: "revoked-fresh-access".to_owned(),
            refresh: "revoked-fresh-refresh".to_owned(),
        });
        write_local_profile(
            &config,
            revoked,
            &claude_credential(now + 60_000, now + 100_000, "old-access", "revoked-new"),
        );
        assert!(matches!(
            cold_revoked
                .renew_profile(&config, revoked, &revoked_recipe, now + 2_000)
                .await
                .unwrap(),
            RenewalOutcome::Renewed { .. }
        ));
        let terminal: Option<String> = sqlx::query_scalar(
            "SELECT terminal FROM credential_profile WHERE scope = '' AND profile = $1",
        )
        .bind(revoked)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(
            terminal.is_none(),
            "a new sign-in did not clear the revoked state"
        );

        drop_schema(&admin, &schema).await;
    }
}
