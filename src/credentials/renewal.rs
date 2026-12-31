use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    thread,
    time::{Duration, Instant as StdInstant},
};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, PgPool};
use tokio::{
    process::Command,
    task::spawn_blocking,
    time::{Instant, sleep, timeout},
};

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
const DEFAULT_PASS_TIMEOUT_SECS: u64 = 90;
const MAX_PASS_TIMEOUT_SECS: u64 = 120;
const COMMIT_HEADROOM_MS: i64 = 5_000;
const UNCERTAIN_REASON: &str = "the credential refresh may have rotated at the provider but could not be saved; sign in again instead of reusing the spent grant";
const UNCERTAIN_PENDING_REASON: &str = "a previous credential refresh was interrupted after it may have rotated at the provider; sign in again instead of reusing the spent grant";
pub const HOOK_TRANSIENT_EXIT: i32 = 75;
pub const HOOK_REVOKED_EXIT: i32 = 77;
pub const HOOK_EXPIRED_EXIT: i32 = 78;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalKind {
    Expired,
    Revoked,
    Uncertain,
}

impl TerminalKind {
    fn code(self) -> &'static str {
        match self {
            Self::Expired => "expired",
            Self::Revoked => "revoked",
            Self::Uncertain => "uncertain",
        }
    }

    fn from_code(code: &str) -> Option<Self> {
        match code {
            "expired" => Some(Self::Expired),
            "revoked" => Some(Self::Revoked),
            "uncertain" => Some(Self::Uncertain),
            _ => None,
        }
    }

    fn reason(self) -> &'static str {
        match self {
            Self::Expired => "the credential expired or its refresh window ended; sign in again",
            Self::Revoked => "the credential provider refused the refresh grant; sign in again",
            Self::Uncertain => UNCERTAIN_REASON,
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

fn wake_delay_ms(outcome: &RenewalOutcome, now_ms: i64) -> Option<i64> {
    let at_ms = match outcome {
        RenewalOutcome::Unchanged { retry_at_ms } => (*retry_at_ms)?,
        RenewalOutcome::Retryable { retry_at_ms, .. } => *retry_at_ms,
        RenewalOutcome::NotDue { next_due_ms } => (*next_due_ms)?,
        RenewalOutcome::Renewed { expires_at_ms } => (*expires_at_ms)? - freshness::RENEW_WITHIN_MS,
        RenewalOutcome::NothingToRenew
        | RenewalOutcome::NoSignIn
        | RenewalOutcome::Terminal { .. } => {
            return None;
        }
    };
    Some(at_ms.saturating_sub(now_ms).max(1))
}

fn wall_now(base_ms: i64, started: Instant) -> i64 {
    base_ms.saturating_add(started.elapsed().as_millis().min(i64::MAX as u128) as i64)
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
    Uncertain(String),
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
    pending_at_ms: i64,
    pending_until_ms: i64,
    pending_owner: String,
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
    #[serde(default)]
    pending_at_ms: i64,
}

#[derive(FromRow)]
struct CredentialRow {
    files: String,
    revision: i64,
    terminal: Option<String>,
    refused_fingerprint: Option<String>,
    failures: i32,
    next_attempt_at_ms: i64,
    pending_at_ms: i64,
    pending_until_ms: i64,
    pending_owner: String,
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

struct DurableTarget<'a> {
    pool: &'a PgPool,
    scope: &'a str,
    profile: &'a str,
    deadline: Instant,
}

pub struct RenewalService {
    store: Store,
    renewer: Arc<dyn CredentialRenewer>,
    budget: Duration,
}

pub const MAX_ACCESS_ONLY_BYTES: usize = 32 * 1024;

pub enum AccessOnlyOutcome {
    // This profile has no access-only sign-in rendering, so the deployment's own
    // environment or worker image credentials stay authoritative.
    Unsupported,
    Missing,
    Expired,
    Revoked,
    Uncertain,
    Delivered {
        profile: String,
        file: String,
        contents: String,
    },
}

pub async fn access_only_profile(
    config: &Config,
    settings: &ServeSettings,
    profile: &str,
) -> Result<AccessOnlyOutcome, String> {
    let agents = crate::agent_engines();
    let Ok(recipe) = profile_recipe(profile, &agents) else {
        return Ok(AccessOnlyOutcome::Unsupported);
    };
    let (Some(name), Some(rewrite)) = (recipe.sign_in_file, recipe.sign_in_without_renewal) else {
        return Ok(AccessOnlyOutcome::Unsupported);
    };
    let (files, blocked) = match settings.external_store() {
        Some(store_settings) => {
            let pool = postgres_pool(store_settings)
                .await
                .map_err(|_| "the credential renewal store could not be opened".to_owned())?;
            let scope = config.operator_key().unwrap_or("");
            let row = timeout(
                Duration::from_secs(5),
                sqlx::query_as::<_, CredentialRow>(
                    "SELECT files, revision, terminal, refused_fingerprint, failures, \
                     next_attempt_at_ms, pending_at_ms, pending_until_ms, pending_owner \
                     FROM credential_profile WHERE scope = $1 AND profile = $2",
                )
                .bind(scope)
                .bind(profile)
                .fetch_optional(&pool),
            )
            .await
            .map_err(|_| "the credential renewal store timed out".to_owned())?
            .map_err(|_| "the credential renewal store could not be read".to_owned())?;
            match row {
                Some(row) => {
                    let stored = stored_from_row(row)?;
                    let iter_fingerprint = fingerprint(&stored.files);
                    let blocked = if stored.pending_at_ms != 0 {
                        Some(TerminalKind::Uncertain)
                    } else if let Some(kind) = stored.terminal
                        && stored.refused_fingerprint.as_deref() == Some(iter_fingerprint.as_str())
                    {
                        Some(kind)
                    } else {
                        None
                    };
                    (stored.files, blocked)
                }
                None => local_access_state(config, profile, &recipe)?,
            }
        }
        None => local_access_state(config, profile, &recipe)?,
    };
    if let Some(kind) = blocked {
        return Ok(match kind {
            TerminalKind::Expired => AccessOnlyOutcome::Expired,
            TerminalKind::Revoked => AccessOnlyOutcome::Revoked,
            TerminalKind::Uncertain => AccessOnlyOutcome::Uncertain,
        });
    }
    let Some(contents) = files.get(name).filter(|contents| !contents.is_empty()) else {
        return Ok(AccessOnlyOutcome::Missing);
    };
    let Some(expiry) = recipe.read_sign_in_expiry.and_then(|read| read(contents)) else {
        return Ok(AccessOnlyOutcome::Missing);
    };
    let now_ms = freshness::now_ms();
    if expiry <= now_ms
        || recipe
            .read_sign_in_renewable_until
            .and_then(|read| read(contents))
            .is_some_and(|until| until <= now_ms)
    {
        return Ok(AccessOnlyOutcome::Expired);
    }
    let Some(rendered) = rewrite(contents) else {
        return Ok(AccessOnlyOutcome::Uncertain);
    };
    if rendered.is_empty()
        || rendered.len() > MAX_ACCESS_ONLY_BYTES
        || recipe
            .read_sign_in_expiry
            .and_then(|read| read(&rendered))
            .is_none_or(|at| at <= now_ms)
    {
        return Ok(AccessOnlyOutcome::Uncertain);
    }
    Ok(AccessOnlyOutcome::Delivered {
        profile: profile.to_owned(),
        file: name.to_owned(),
        contents: rendered,
    })
}

fn local_access_state(
    config: &Config,
    profile: &str,
    recipe: &ProfileRecipe,
) -> Result<(BTreeMap<String, String>, Option<TerminalKind>), String> {
    let files = read_profile_files(&config.profile_dir(profile), recipe);
    let meta = read_local_meta(&local_path(config, profile, "json"))?;
    let blocked = if meta.pending_at_ms != 0 {
        Some(TerminalKind::Uncertain)
    } else if let Some(kind) = meta.terminal {
        let current = fingerprint(&files);
        (meta.refused_fingerprint.as_deref() == Some(current.as_str())).then_some(kind)
    } else {
        None
    };
    Ok((files, blocked))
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
    let budget_secs = credentials
        .map(|settings| settings.pass_timeout_secs)
        .unwrap_or(DEFAULT_PASS_TIMEOUT_SECS)
        .clamp(1, MAX_PASS_TIMEOUT_SECS);
    let store = match settings.external_store() {
        Some(store_settings) => Store::Postgres(
            postgres_pool(store_settings)
                .await
                .map_err(|_| "the credential renewal store could not be opened".to_owned())?,
        ),
        None => Store::Local,
    };
    let service = RenewalService {
        store,
        renewer,
        budget: Duration::from_secs(budget_secs),
    };
    service.pass(config, settings).await
}

impl RenewalService {
    async fn pass(&self, config: &Config, settings: &ServeSettings) -> Result<RenewalPass, String> {
        let agents = crate::agent_engines();
        let entries = self.entries(config, settings.external_store()).await?;
        let deadline = Instant::now() + self.budget;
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
            let profile_now_ms = freshness::now_ms();
            let outcome = if deadline <= Instant::now() {
                RenewalOutcome::Retryable {
                    reason: "the per-invocation credential renewal budget was reached; retry later"
                        .to_owned(),
                    retry_at_ms: freshness::now_ms() + FIRST_RETRY_MS,
                }
            } else {
                match self
                    .renew_profile_with_budget(&scoped, &profile, &recipe, profile_now_ms, deadline)
                    .await
                {
                    Ok(outcome) => outcome,
                    Err(error) => RenewalOutcome::Retryable {
                        reason: error,
                        retry_at_ms: freshness::now_ms() + FIRST_RETRY_MS,
                    },
                }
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
            if let Some(delay) = wake_delay_ms(&outcome, freshness::now_ms()) {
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

    #[cfg(test)]
    async fn renew_profile(
        &self,
        config: &Config,
        profile: &str,
        recipe: &ProfileRecipe,
        now_ms: i64,
    ) -> Result<RenewalOutcome, String> {
        self.renew_profile_with_budget(
            config,
            profile,
            recipe,
            now_ms,
            Instant::now() + self.budget,
        )
        .await
    }

    async fn renew_profile_with_budget(
        &self,
        config: &Config,
        profile: &str,
        recipe: &ProfileRecipe,
        now_ms: i64,
        deadline: Instant,
    ) -> Result<RenewalOutcome, String> {
        match &self.store {
            Store::Local => {
                self.local_renew(config, profile, recipe, now_ms, deadline)
                    .await
            }
            Store::Postgres(pool) => {
                self.postgres_renew(pool, config, profile, recipe, now_ms, deadline)
                    .await
            }
        }
    }

    async fn invoke_provider(
        &self,
        recipe: &ProfileRecipe,
        input: &BTreeMap<String, String>,
        budget: Duration,
    ) -> Result<BTreeMap<String, String>, RenewalFailure> {
        if budget.is_zero() {
            return Err(RenewalFailure::Transient(
                "the credential renewal budget was reached before the provider call".to_owned(),
            ));
        }
        match timeout(budget, self.renewer.renew(recipe, input)).await {
            Ok(result) => result,
            Err(_) => Err(RenewalFailure::Uncertain(
                "the credential renewal timed out before its result was known".to_owned(),
            )),
        }
    }

    async fn local_renew(
        &self,
        config: &Config,
        profile: &str,
        recipe: &ProfileRecipe,
        now_ms: i64,
        deadline: Instant,
    ) -> Result<RenewalOutcome, String> {
        let lock_path = local_path(config, profile, "lock");
        let _guard = acquire_file_lock(lock_path, deadline).await?;
        let state_path = local_path(config, profile, "json");
        let meta = read_local_meta(&state_path)?;
        let files = read_profile_files(&config.profile_dir(profile), recipe);
        if !has_sign_in(recipe, &files) {
            if meta.pending_at_ms != 0 || meta.terminal == Some(TerminalKind::Uncertain) {
                return Ok(RenewalOutcome::Terminal {
                    kind: TerminalKind::Uncertain,
                    reason: UNCERTAIN_PENDING_REASON.to_owned(),
                });
            }
            return Ok(RenewalOutcome::NoSignIn);
        }
        let current_fingerprint = fingerprint(&files);
        let same_credential = meta.fingerprint == current_fingerprint;
        let pending = meta.pending_at_ms != 0;
        if pending && same_credential {
            quarantine_sign_in_files(config, profile, recipe);
            let mut state = StoredCredential {
                files,
                revision: meta.revision.max(1),
                terminal: None,
                refused_fingerprint: None,
                failures: 0,
                next_attempt_at_ms: 0,
                pending_at_ms: 0,
                pending_until_ms: 0,
                pending_owner: String::new(),
            };
            mark_terminal(&mut state, TerminalKind::Uncertain, now_ms);
            state.revision += 1;
            let _ = save_local_meta_with_retry(&state_path, &local_meta(&state)).await;
            return Ok(RenewalOutcome::Terminal {
                kind: TerminalKind::Uncertain,
                reason: UNCERTAIN_PENDING_REASON.to_owned(),
            });
        }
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
            pending_at_ms: 0,
            pending_until_ms: 0,
            pending_owner: String::new(),
        };
        let cleared = (!same_credential && !meta.fingerprint.is_empty()) || pending;
        match decide(recipe, &state, now_ms) {
            Decision::Return(outcome) => {
                if cleared {
                    state.revision += 1;
                    save_local_meta_with_retry(&state_path, &local_meta(&state)).await?;
                }
                if matches!(
                    &outcome,
                    RenewalOutcome::Terminal {
                        kind: TerminalKind::Uncertain,
                        ..
                    }
                ) {
                    quarantine_sign_in_files(config, profile, recipe);
                }
                Ok(outcome)
            }
            Decision::MarkTerminal { kind, outcome } => {
                mark_terminal(&mut state, kind, now_ms);
                state.revision += 1;
                save_local_meta_with_retry(&state_path, &local_meta(&state)).await?;
                Ok(outcome)
            }
            Decision::Renew {
                input,
                before_expiry,
            } => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Ok(RenewalOutcome::Retryable {
                        reason:
                            "the credential renewal budget was reached before the provider call"
                                .to_owned(),
                        retry_at_ms: now_ms + FIRST_RETRY_MS,
                    });
                }
                state.pending_at_ms = now_ms;
                state.revision += 1;
                save_local_meta_with_retry(&state_path, &local_meta(&state)).await?;
                match self.invoke_provider(recipe, &input, remaining).await {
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
                            save_local_meta_with_retry(&state_path, &local_meta(&state)).await?;
                            return Ok(RenewalOutcome::Unchanged {
                                retry_at_ms: Some(retry_at_ms),
                            });
                        }
                        if !write_profile_files_with_retry(config, profile, recipe, &candidate)
                            .await
                        {
                            quarantine_sign_in_files(config, profile, recipe);
                            return Ok(RenewalOutcome::Terminal {
                                kind: TerminalKind::Uncertain,
                                reason: UNCERTAIN_REASON.to_owned(),
                            });
                        }
                        state.files = candidate;
                        state.revision += 1;
                        state.terminal = None;
                        state.refused_fingerprint = None;
                        state.failures = 0;
                        state.next_attempt_at_ms = 0;
                        state.pending_at_ms = 0;
                        if save_local_meta_with_retry(&state_path, &local_meta(&state))
                            .await
                            .is_err()
                        {
                            return Ok(RenewalOutcome::Retryable {
                                reason: "the rotated credential was written to the profile but its renewal state could not be stored; retry"
                                    .to_owned(),
                                retry_at_ms: now_ms + FIRST_RETRY_MS,
                            });
                        }
                        let validation =
                            validate_candidate(recipe, &state.files, before_expiry, now_ms);
                        state.terminal = validation.terminal;
                        state.failures = validation.failures;
                        state.next_attempt_at_ms = validation.next_attempt_at_ms;
                        state.pending_at_ms = 0;
                        if validation.terminal.is_some() {
                            state.refused_fingerprint = Some(fingerprint(&state.files));
                        }
                        if !matches!(validation.outcome, RenewalOutcome::Renewed { .. }) {
                            state.revision += 1;
                            save_local_meta_with_retry(&state_path, &local_meta(&state)).await?;
                        }
                        Ok(validation.outcome)
                    }
                    Err(RenewalFailure::Transient(reason)) => {
                        self.local_transient(&state_path, &mut state, reason, now_ms)
                            .await
                    }
                    Err(RenewalFailure::Revoked(reason)) => {
                        self.local_terminal(
                            &state_path,
                            &mut state,
                            TerminalKind::Revoked,
                            reason,
                            now_ms,
                        )
                        .await
                    }
                    Err(RenewalFailure::Expired(reason)) => {
                        self.local_terminal(
                            &state_path,
                            &mut state,
                            TerminalKind::Expired,
                            reason,
                            now_ms,
                        )
                        .await
                    }
                    Err(RenewalFailure::Uncertain(reason)) => {
                        quarantine_sign_in_files(config, profile, recipe);
                        self.local_uncertain(&state_path, &mut state, reason, now_ms)
                            .await
                    }
                }
            }
        }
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
        save_local_meta_with_retry(state_path, &local_meta(state)).await?;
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
        save_local_meta_with_retry(state_path, &local_meta(state)).await?;
        Ok(RenewalOutcome::Terminal { kind, reason })
    }

    async fn local_uncertain(
        &self,
        state_path: &Path,
        state: &mut StoredCredential,
        reason: String,
        now_ms: i64,
    ) -> Result<RenewalOutcome, String> {
        mark_terminal(state, TerminalKind::Uncertain, now_ms);
        state.revision += 1;
        let _ = save_local_meta_with_retry(state_path, &local_meta(state)).await;
        Ok(RenewalOutcome::Terminal {
            kind: TerminalKind::Uncertain,
            reason,
        })
    }

    async fn postgres_renew(
        &self,
        pool: &PgPool,
        config: &Config,
        profile: &str,
        recipe: &ProfileRecipe,
        now_ms: i64,
        deadline: Instant,
    ) -> Result<RenewalOutcome, String> {
        let started = Instant::now();
        let current_ms = || wall_now(now_ms, started);
        let scope = config.operator_key().unwrap_or("");
        let lock_key = format!("altitude-credential:{scope}:{profile}");
        let target = DurableTarget {
            pool,
            scope,
            profile,
            deadline,
        };
        let mut transaction = begin_within(pool, deadline).await?;
        if !try_lock_profile(&mut transaction, &lock_key, deadline).await? {
            let _ = transaction.rollback().await;
            return Ok(RenewalOutcome::Retryable {
                reason: "another invocation is updating this credential; retry later".to_owned(),
                retry_at_ms: current_ms() + FIRST_RETRY_MS,
            });
        }
        let row = sqlx::query_as::<_, CredentialRow>(
            "SELECT files, revision, terminal, refused_fingerprint, failures, \
             next_attempt_at_ms, pending_at_ms, pending_until_ms, pending_owner \
             FROM credential_profile WHERE scope = $1 AND profile = $2 FOR UPDATE",
        )
        .bind(scope)
        .bind(profile)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(|_| "the credential renewal store could not be read".to_owned())?;
        let local_files = read_profile_files(&config.profile_dir(profile), recipe);
        let row_now_ms = current_ms();
        let mut state = match row {
            Some(row) => stored_from_row(row)?,
            None => {
                if !has_sign_in(recipe, &local_files) {
                    let _ = transaction.rollback().await;
                    return Ok(RenewalOutcome::NoSignIn);
                }
                let state = StoredCredential {
                    files: local_files.clone(),
                    revision: 1,
                    terminal: None,
                    refused_fingerprint: None,
                    failures: 0,
                    next_attempt_at_ms: 0,
                    pending_at_ms: 0,
                    pending_until_ms: 0,
                    pending_owner: String::new(),
                };
                insert_credential(&mut transaction, scope, profile, &state, row_now_ms).await?;
                state
            }
        };
        if state.pending_at_ms != 0 && state.pending_until_ms > row_now_ms {
            let retry_at_ms = state.pending_until_ms.max(row_now_ms.saturating_add(1));
            let _ = transaction.rollback().await;
            return Ok(RenewalOutcome::Retryable {
                reason: "another invocation is refreshing this credential; retry later".to_owned(),
                retry_at_ms,
            });
        }
        let stored_fingerprint = fingerprint(&state.files);
        let local_fingerprint = fingerprint(&local_files);
        let mut materialize = !has_sign_in(recipe, &local_files);
        if has_sign_in(recipe, &local_files) && local_fingerprint != stored_fingerprint {
            if local_is_newer(recipe, &state, &local_files, row_now_ms) {
                state.files = local_files;
                state.revision += 1;
                state.terminal = None;
                state.refused_fingerprint = None;
                state.failures = 0;
                state.next_attempt_at_ms = 0;
                state.pending_at_ms = 0;
                state.pending_until_ms = 0;
                state.pending_owner.clear();
                update_stored_credential(&mut transaction, scope, profile, &state, row_now_ms)
                    .await?;
                materialize = false;
            } else {
                materialize = true;
            }
        }
        if state.pending_at_ms != 0 {
            let pending_now_ms = current_ms();
            mark_terminal(&mut state, TerminalKind::Uncertain, pending_now_ms);
            state.revision += 1;
            let update =
                update_stored_metadata(&mut transaction, scope, profile, &state, pending_now_ms)
                    .await;
            if update.is_ok() {
                let _ = transaction.commit().await;
            } else {
                let _ = transaction.rollback().await;
            }
            quarantine_sign_in_files(config, profile, recipe);
            return Ok(RenewalOutcome::Terminal {
                kind: TerminalKind::Uncertain,
                reason: UNCERTAIN_PENDING_REASON.to_owned(),
            });
        }
        let decided_at_ms = current_ms();
        match decide(recipe, &state, decided_at_ms) {
            Decision::Return(outcome) => {
                transaction
                    .commit()
                    .await
                    .map_err(|_| "the credential renewal store could not be closed".to_owned())?;
                let uncertain_terminal = matches!(
                    &outcome,
                    RenewalOutcome::Terminal {
                        kind: TerminalKind::Uncertain,
                        ..
                    }
                );
                if uncertain_terminal {
                    quarantine_sign_in_files(config, profile, recipe);
                } else if materialize
                    && !write_profile_files_with_retry(config, profile, recipe, &state.files).await
                {
                    return Err("the credential profile could not be written locally".to_owned());
                }
                Ok(outcome)
            }
            Decision::MarkTerminal { kind, outcome } => {
                let terminal_now_ms = current_ms();
                mark_terminal(&mut state, kind, terminal_now_ms);
                state.revision += 1;
                update_stored_metadata(&mut transaction, scope, profile, &state, terminal_now_ms)
                    .await?;
                transaction
                    .commit()
                    .await
                    .map_err(|_| "the credential renewal store could not be closed".to_owned())?;
                if materialize
                    && !write_profile_files_with_retry(config, profile, recipe, &state.files).await
                {
                    return Err("the credential profile could not be written locally".to_owned());
                }
                Ok(outcome)
            }
            Decision::Renew {
                input,
                before_expiry,
            } => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    transaction.commit().await.map_err(|_| {
                        "the credential renewal store could not be closed".to_owned()
                    })?;
                    return Ok(RenewalOutcome::Retryable {
                        reason:
                            "the credential renewal budget was reached before the provider call"
                                .to_owned(),
                        retry_at_ms: current_ms() + FIRST_RETRY_MS,
                    });
                }
                let remaining_ms = remaining.as_millis().min(i64::MAX as u128) as i64;
                let headroom_ms = (remaining_ms / 4)
                    .clamp(1, COMMIT_HEADROOM_MS)
                    .min(remaining_ms);
                let headroom = Duration::from_millis(headroom_ms as u64);
                if remaining.saturating_sub(headroom).is_zero() {
                    transaction.commit().await.map_err(|_| {
                        "the credential renewal store could not be closed".to_owned()
                    })?;
                    return Ok(RenewalOutcome::Retryable {
                        reason:
                            "the credential renewal budget was reached before the provider call"
                                .to_owned(),
                        retry_at_ms: current_ms() + FIRST_RETRY_MS,
                    });
                }
                let claim_now_ms = current_ms();
                let lease_ms = remaining_ms.saturating_add(headroom_ms).max(1);
                state.pending_at_ms = claim_now_ms;
                state.pending_until_ms = claim_now_ms.saturating_add(lease_ms);
                state.pending_owner = uuid::Uuid::new_v4().to_string();
                state.revision += 1;
                update_stored_metadata(&mut transaction, scope, profile, &state, claim_now_ms)
                    .await?;
                transaction
                    .commit()
                    .await
                    .map_err(|_| "the credential renewal store could not be closed".to_owned())?;
                let provider_budget = deadline
                    .saturating_duration_since(Instant::now())
                    .saturating_sub(headroom);
                if provider_budget.is_zero() {
                    state.pending_at_ms = 0;
                    state.pending_until_ms = 0;
                    state.pending_owner.clear();
                    state.revision += 1;
                    let _ = postgres_write_metadata_with_retry(&target, &state, current_ms()).await;
                    return Ok(RenewalOutcome::Retryable {
                        reason:
                            "the credential renewal budget was reached before the provider call"
                                .to_owned(),
                        retry_at_ms: current_ms() + FIRST_RETRY_MS,
                    });
                }
                match self.invoke_provider(recipe, &input, provider_budget).await {
                    Ok(candidate) => {
                        if !has_sign_in(recipe, &candidate)
                            || fingerprint(&candidate) == fingerprint(&input)
                        {
                            if fingerprint(&candidate) == fingerprint(&input) {
                                let now = current_ms();
                                let retry_at_ms = mark_unchanged(&mut state, before_expiry, now);
                                state.revision += 1;
                                postgres_write_metadata_with_retry(&target, &state, now).await?;
                                return Ok(RenewalOutcome::Unchanged {
                                    retry_at_ms: Some(retry_at_ms),
                                });
                            }
                            quarantine_sign_in_files(config, profile, recipe);
                            let now = current_ms();
                            return self
                                .postgres_terminal(
                                    &target,
                                    &mut state,
                                    TerminalKind::Uncertain,
                                    "the credential provider returned no usable sign-in candidate"
                                        .to_owned(),
                                    now,
                                )
                                .await;
                        }
                        let local_written =
                            write_profile_files_with_retry(config, profile, recipe, &candidate)
                                .await;
                        let now = current_ms();
                        let mut candidate_state = state.clone();
                        candidate_state.files = candidate;
                        candidate_state.revision = state.revision + 1;
                        candidate_state.terminal = None;
                        candidate_state.refused_fingerprint = None;
                        candidate_state.failures = 0;
                        candidate_state.next_attempt_at_ms = 0;
                        candidate_state.pending_at_ms = 0;
                        candidate_state.pending_until_ms = 0;
                        candidate_state.pending_owner.clear();
                        let committed =
                            postgres_write_credential_with_retry(&target, &candidate_state, now)
                                .await;
                        if !committed {
                            if !local_written {
                                quarantine_sign_in_files(config, profile, recipe);
                            }
                            let now = current_ms();
                            let mut failed = state.clone();
                            mark_terminal(&mut failed, TerminalKind::Uncertain, now);
                            failed.revision += 1;
                            let _ = postgres_write_metadata_with_retry(&target, &failed, now).await;
                            return Ok(RenewalOutcome::Terminal {
                                kind: TerminalKind::Uncertain,
                                reason: UNCERTAIN_REASON.to_owned(),
                            });
                        }
                        state = candidate_state;
                        if !local_written {
                            return Ok(RenewalOutcome::Retryable {
                                reason: "the rotated credential was stored but its profile copy could not be written; retry"
                                    .to_owned(),
                                retry_at_ms: current_ms() + FIRST_RETRY_MS,
                            });
                        }
                        let validation_now_ms = current_ms();
                        let validation = validate_candidate(
                            recipe,
                            &state.files,
                            before_expiry,
                            validation_now_ms,
                        );
                        if !matches!(validation.outcome, RenewalOutcome::Renewed { .. }) {
                            let mut validated = state.clone();
                            validated.terminal = validation.terminal;
                            validated.failures = validation.failures;
                            validated.next_attempt_at_ms = validation.next_attempt_at_ms;
                            validated.pending_at_ms = 0;
                            validated.pending_until_ms = 0;
                            validated.pending_owner.clear();
                            if validation.terminal.is_some() {
                                validated.refused_fingerprint = Some(fingerprint(&validated.files));
                            }
                            validated.revision += 1;
                            if postgres_write_metadata_with_retry(
                                &target,
                                &validated,
                                validation_now_ms,
                            )
                            .await
                            .is_err()
                            {
                                return Ok(RenewalOutcome::Retryable {
                                    reason: "the rotated credential was stored but its validation state could not be saved; retry"
                                        .to_owned(),
                                    retry_at_ms: current_ms() + FIRST_RETRY_MS,
                                });
                            }
                        }
                        Ok(validation.outcome)
                    }
                    Err(RenewalFailure::Transient(reason)) => {
                        let now = current_ms();
                        self.postgres_transient(&target, &mut state, reason, now)
                            .await
                    }
                    Err(RenewalFailure::Revoked(reason)) => {
                        let now = current_ms();
                        self.postgres_terminal(
                            &target,
                            &mut state,
                            TerminalKind::Revoked,
                            reason,
                            now,
                        )
                        .await
                    }
                    Err(RenewalFailure::Expired(reason)) => {
                        let now = current_ms();
                        self.postgres_terminal(
                            &target,
                            &mut state,
                            TerminalKind::Expired,
                            reason,
                            now,
                        )
                        .await
                    }
                    Err(RenewalFailure::Uncertain(reason)) => {
                        quarantine_sign_in_files(config, profile, recipe);
                        let now = current_ms();
                        self.postgres_terminal(
                            &target,
                            &mut state,
                            TerminalKind::Uncertain,
                            reason,
                            now,
                        )
                        .await
                    }
                }
            }
        }
    }

    async fn postgres_transient(
        &self,
        target: &DurableTarget<'_>,
        state: &mut StoredCredential,
        reason: String,
        now_ms: i64,
    ) -> Result<RenewalOutcome, String> {
        let retry_at_ms = mark_transient(state, now_ms);
        state.revision += 1;
        postgres_write_metadata_with_retry(target, state, now_ms).await?;
        Ok(RenewalOutcome::Retryable {
            reason,
            retry_at_ms,
        })
    }

    async fn postgres_terminal(
        &self,
        target: &DurableTarget<'_>,
        state: &mut StoredCredential,
        kind: TerminalKind,
        reason: String,
        now_ms: i64,
    ) -> Result<RenewalOutcome, String> {
        mark_terminal(state, kind, now_ms);
        state.revision += 1;
        let _ = postgres_write_metadata_with_retry(target, state, now_ms).await;
        Ok(RenewalOutcome::Terminal { kind, reason })
    }
}

async fn begin_within(
    pool: &PgPool,
    deadline: Instant,
) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(
            "the credential renewal deadline was reached before the store could be opened"
                .to_owned(),
        );
    }
    let mut transaction = match timeout(remaining, pool.begin()).await {
        Ok(Ok(transaction)) => transaction,
        Ok(Err(_)) => {
            return Err("the credential renewal store could not be opened".to_owned());
        }
        Err(_) => {
            return Err(
                "the credential renewal deadline was reached while opening the store".to_owned(),
            );
        }
    };
    let ms = remaining.as_millis().clamp(1, i64::MAX as u128) as i64;
    let limit = format!("{ms}ms");
    sqlx::query("SELECT set_config('lock_timeout', $1, true)")
        .bind(&limit)
        .execute(&mut *transaction)
        .await
        .map_err(|_| "the credential renewal store could not be prepared".to_owned())?;
    sqlx::query("SELECT set_config('statement_timeout', $1, true)")
        .bind(&limit)
        .execute(&mut *transaction)
        .await
        .map_err(|_| "the credential renewal store could not be prepared".to_owned())?;
    Ok(transaction)
}

async fn try_lock_profile(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    lock_key: &str,
    deadline: Instant,
) -> Result<bool, String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(
            "the credential renewal deadline was reached while waiting for the store lock"
                .to_owned(),
        );
    }
    match timeout(
        remaining,
        sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(lock_key)
            .fetch_one(&mut **transaction),
    )
    .await
    {
        Ok(Ok(acquired)) => Ok(acquired),
        Ok(Err(_)) => Err("the credential renewal store could not be locked".to_owned()),
        Err(_) => Err(
            "the credential renewal deadline was reached while waiting for the store lock"
                .to_owned(),
        ),
    }
}

async fn postgres_write_credential_with_retry(
    target: &DurableTarget<'_>,
    state: &StoredCredential,
    now_ms: i64,
) -> bool {
    for attempt in 0..3 {
        if target.deadline <= Instant::now() {
            return false;
        }
        let result = async {
            let mut transaction = begin_within(target.pool, target.deadline).await?;
            update_stored_credential(
                &mut transaction,
                target.scope,
                target.profile,
                state,
                now_ms,
            )
            .await?;
            transaction
                .commit()
                .await
                .map_err(|_| "the credential renewal store could not be closed".to_owned())?;
            Ok::<(), String>(())
        }
        .await;
        if result.is_ok() {
            return true;
        }
        if attempt < 2 {
            sleep(Duration::from_millis(20)).await;
        }
    }
    false
}

async fn postgres_write_metadata_with_retry(
    target: &DurableTarget<'_>,
    state: &StoredCredential,
    now_ms: i64,
) -> Result<(), String> {
    let mut last = Err("the credential renewal state could not be stored".to_owned());
    for attempt in 0..3 {
        if target.deadline <= Instant::now() {
            return Err(
                "the credential renewal deadline was reached before the state could be stored"
                    .to_owned(),
            );
        }
        let result = async {
            let mut transaction = begin_within(target.pool, target.deadline).await?;
            update_stored_metadata(
                &mut transaction,
                target.scope,
                target.profile,
                state,
                now_ms,
            )
            .await?;
            transaction
                .commit()
                .await
                .map_err(|_| "the credential renewal store could not be closed".to_owned())?;
            Ok::<(), String>(())
        }
        .await;
        match result {
            Ok(()) => return Ok(()),
            Err(error) => last = Err(error),
        }
        if attempt < 2 {
            sleep(Duration::from_millis(20)).await;
        }
    }
    last
}

#[cfg(test)]
impl RenewalService {
    fn with_postgres(pool: PgPool, renewer: Arc<dyn CredentialRenewer>) -> Self {
        Self {
            store: Store::Postgres(pool),
            renewer,
            budget: Duration::from_secs(DEFAULT_PASS_TIMEOUT_SECS),
        }
    }

    fn with_local_budget(renewer: Arc<dyn CredentialRenewer>, budget: Duration) -> Self {
        Self {
            store: Store::Local,
            renewer,
            budget,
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
    if state.pending_at_ms != 0 {
        return Decision::Return(RenewalOutcome::Terminal {
            kind: TerminalKind::Uncertain,
            reason: UNCERTAIN_PENDING_REASON.to_owned(),
        });
    }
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
    state.pending_at_ms = 0;
    state.pending_until_ms = 0;
    state.pending_owner.clear();
}

fn mark_transient(state: &mut StoredCredential, now_ms: i64) -> i64 {
    state.terminal = None;
    state.refused_fingerprint = None;
    state.failures = state.failures.saturating_add(1).min(10);
    let retry_at_ms = now_ms + retry_delay_ms(state.failures);
    state.next_attempt_at_ms = retry_at_ms;
    state.pending_at_ms = 0;
    state.pending_until_ms = 0;
    state.pending_owner.clear();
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
    state.pending_at_ms = 0;
    state.pending_until_ms = 0;
    state.pending_owner.clear();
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

fn quarantine_sign_in_files(config: &Config, profile: &str, recipe: &ProfileRecipe) {
    let directory = config.profile_dir(profile);
    let quarantine = config
        .scoped_data_dir()
        .join("credential-renewal")
        .join("quarantine")
        .join(profile.replace(['/', '\\'], "__"));
    if private_directory(&quarantine).is_err() {
        return;
    }
    for name in recipe.sign_in_files {
        let source = directory.join(name);
        if !source.is_file() {
            continue;
        }
        let mut target = quarantine.join(name);
        if let Some(parent) = target.parent()
            && parent != quarantine
            && private_directory(parent).is_err()
        {
            continue;
        }
        if target.exists() {
            target = target.with_file_name(format!(
                "{}-{}",
                target.file_name().unwrap_or_default().to_string_lossy(),
                uuid::Uuid::new_v4()
            ));
        }
        if fs::rename(&source, &target).is_err() {
            let _ = fs::copy(&source, &target);
        }
        let _ = fs::set_permissions(&target, fs::Permissions::from_mode(0o600));
    }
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

async fn acquire_file_lock(path: PathBuf, deadline: Instant) -> Result<File, String> {
    let std_deadline = deadline.into_std();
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
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(fs::TryLockError::WouldBlock) => {
                    if StdInstant::now() >= std_deadline {
                        return Err(
                            "the credential renewal deadline was reached waiting for the profile lock"
                                .to_owned(),
                        );
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => {
                    return Err("the credential renewal lock could not be taken".to_owned());
                }
            }
        }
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
        pending_at_ms: state.pending_at_ms,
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

async fn save_local_meta_with_retry(path: &Path, meta: &LocalMeta) -> Result<(), String> {
    let mut last = Err("the credential renewal state could not be written".to_owned());
    for attempt in 0..3 {
        match save_local_meta(path, meta) {
            Ok(()) => return Ok(()),
            Err(error) => last = Err(error),
        }
        if attempt < 2 {
            sleep(Duration::from_millis(20)).await;
        }
    }
    last
}

async fn write_profile_files_with_retry(
    config: &Config,
    profile: &str,
    recipe: &ProfileRecipe,
    files: &BTreeMap<String, String>,
) -> bool {
    for attempt in 0..3 {
        if write_profile_files(config, profile, recipe, files).is_ok() {
            return true;
        }
        if attempt < 2 {
            sleep(Duration::from_millis(20)).await;
        }
    }
    false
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
        pending_at_ms: row.pending_at_ms,
        pending_until_ms: row.pending_until_ms,
        pending_owner: row.pending_owner,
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
          next_attempt_at_ms, pending_at_ms, pending_until_ms, pending_owner, updated_at_ms) \
         VALUES ($1, $2, $3, 1, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(scope)
    .bind(profile)
    .bind(files)
    .bind(state.terminal.map(TerminalKind::code))
    .bind(&state.refused_fingerprint)
    .bind(state.failures as i32)
    .bind(state.next_attempt_at_ms)
    .bind(state.pending_at_ms)
    .bind(state.pending_until_ms)
    .bind(&state.pending_owner)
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
         refused_fingerprint = NULL, failures = 0, next_attempt_at_ms = 0, \
         pending_at_ms = 0, pending_until_ms = 0, pending_owner = '', updated_at_ms = $5 \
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
         failures = $6, next_attempt_at_ms = $7, pending_at_ms = $8, pending_until_ms = $9, \
         pending_owner = $10, updated_at_ms = $11 \
         WHERE scope = $1 AND profile = $2 AND revision = $12",
    )
    .bind(scope)
    .bind(profile)
    .bind(state.revision)
    .bind(state.terminal.map(TerminalKind::code))
    .bind(&state.refused_fingerprint)
    .bind(state.failures as i32)
    .bind(state.next_attempt_at_ms)
    .bind(state.pending_at_ms)
    .bind(state.pending_until_ms)
    .bind(&state.pending_owner)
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
                    return Err(RenewalFailure::Uncertain(
                        "the credential renewal hook timed out before its result was known"
                            .to_owned(),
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
                    return Err(RenewalFailure::Uncertain(
                        "the renewal command timed out before its result was known".to_owned(),
                    ));
                }
            }
        };
        let Some(code) = status.code() else {
            return Err(RenewalFailure::Uncertain(
                "the credential renewal was terminated by a signal before its result was known"
                    .to_owned(),
            ));
        };
        let candidate = read_profile_files(directory.path(), recipe);
        if candidate != *input
            && has_sign_in(recipe, &candidate)
            && expiry_of(recipe, &candidate).is_some()
        {
            return Ok(candidate);
        }
        match (self.hook.is_some(), code) {
            (_, 0) => {
                if candidate == *input && has_sign_in(recipe, &candidate) {
                    Ok(candidate)
                } else {
                    Err(RenewalFailure::Uncertain(
                        "the credential provider exited successfully but left no usable rotated result"
                            .to_owned(),
                    ))
                }
            }
            (true, HOOK_TRANSIENT_EXIT) => Err(RenewalFailure::Transient(
                "the credential provider was temporarily unavailable; it guarantees no rotation"
                    .to_owned(),
            )),
            (true, HOOK_REVOKED_EXIT) => Err(RenewalFailure::Revoked(
                "the credential provider refused the refresh grant".to_owned(),
            )),
            (true, HOOK_EXPIRED_EXIT) => Err(RenewalFailure::Expired(
                "the credential expired and needs a new sign-in".to_owned(),
            )),
            (true, other) => Err(RenewalFailure::Uncertain(format!(
                "the credential renewal hook exited with status {other} without a usable rotated result"
            ))),
            (false, 127) => Err(RenewalFailure::Transient(
                "the renewal command is not available on the coordinator; install it or configure a [credentials] renew hook".to_owned(),
            )),
            (false, other) => Err(RenewalFailure::Uncertain(format!(
                "the credential renewal command exited with status {other} without a usable rotated result"
            ))),
        }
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
        spent_refresh: Mutex<BTreeSet<String>>,
    }

    impl FakeProvider {
        fn new(behavior: FakeBehavior) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                behavior: Mutex::new(behavior),
                seen_refresh: Mutex::new(Vec::new()),
                spent_refresh: Mutex::new(BTreeSet::new()),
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
            let current_refresh = input
                .get(".credentials.json")
                .and_then(|contents| serde_json::from_str::<serde_json::Value>(contents).ok())
                .and_then(|value| {
                    value
                        .get("claudeAiOauth")
                        .and_then(|oauth| oauth.get("refreshToken"))
                        .and_then(|token| token.as_str())
                        .map(str::to_owned)
                });
            if let Some(refresh) = &current_refresh {
                self.seen_refresh.lock().unwrap().push(refresh.clone());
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
                    if let Some(current) = &current_refresh
                        && !self.spent_refresh.lock().unwrap().insert(current.clone())
                    {
                        return Err(RenewalFailure::Revoked(
                            "the refresh token was already spent".to_owned(),
                        ));
                    }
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
            budget: Duration::from_secs(DEFAULT_PASS_TIMEOUT_SECS),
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

    #[tokio::test]
    async fn renewal_pass_reports_next_due_wake_and_caps_total_work_across_profiles() {
        let (_root, config, recipe) = fixture();
        let now = freshness::now_ms();
        let provider = Arc::new(FakeProvider::new(FakeBehavior::Rotate {
            delay_ms: 0,
            expires_at_ms: now + 3_600_000,
            access: "wake-access".to_owned(),
            refresh: "wake-refresh".to_owned(),
        }));
        write_local(
            &config,
            &claude_credential(now + 60_000, now + 100_000, "old-access", "wake-old"),
        );
        let service = service(Arc::clone(&provider));
        let pass = service
            .pass(&config, &ServeSettings::default())
            .await
            .unwrap();
        assert!(matches!(pass.outcomes[0].1, RenewalOutcome::Renewed { .. }));
        let delay = pass.retry_after_ms.unwrap();
        assert!(
            delay > 600_000 && delay <= 3_600_000,
            "renewed credential did not arrange its next wake: {delay}"
        );
        let pass = service
            .pass(&config, &ServeSettings::default())
            .await
            .unwrap();
        assert!(matches!(pass.outcomes[0].1, RenewalOutcome::NotDue { .. }));
        assert!(pass.retry_after_ms.unwrap() > 0);

        // Two due profiles share one invocation budget; the second is deferred instead
        // of starving the coordinator's task and provisioning work.
        let second = "agents/claude/second";
        write_local(
            &config,
            &claude_credential(now + 60_000, now + 100_000, "first-old", "first-refresh"),
        );
        write_local_profile(
            &config,
            second,
            &claude_credential(now + 60_000, now + 100_000, "second-old", "second-refresh"),
        );
        provider.set(FakeBehavior::Rotate {
            delay_ms: 2_000,
            expires_at_ms: now + 3_600_000,
            access: "late-access".to_owned(),
            refresh: "late-refresh".to_owned(),
        });
        let capped = RenewalService::with_local_budget(
            Arc::clone(&provider) as _,
            Duration::from_millis(200),
        );
        let started = Instant::now();
        let before_capped = provider.calls();
        let pass = capped
            .pass(&config, &ServeSettings::default())
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(
            provider.calls() - before_capped,
            1,
            "the second profile called the provider early"
        );
        let first_outcome = &pass.outcomes[0].1;
        assert!(
            matches!(
                first_outcome,
                RenewalOutcome::Terminal {
                    kind: TerminalKind::Uncertain,
                    ..
                } | RenewalOutcome::Retryable { .. }
            ),
            "unexpected capped first outcome: {first_outcome:?}"
        );
        assert!(
            matches!(pass.outcomes[1].1, RenewalOutcome::Retryable { .. }),
            "the second profile was not deferred by the pass budget"
        );
        let _ = recipe;
    }

    #[tokio::test]
    async fn builtin_renewal_command_nonzero_without_result_is_uncertain_not_revoked() {
        let (_root, config, mut recipe) = fixture();
        recipe.sign_in_renewal = Some("exit 1");
        let now = freshness::now_ms();
        let input = BTreeMap::from([(
            ".credentials.json".to_owned(),
            claude_credential(now + 60_000, now + 100_000, "old-access", "old-refresh"),
        )]);
        let renewer = CoordinatorRenewer {
            hook: None,
            timeout: Duration::from_secs(2),
            temp_root: config.cache_dir().join("credential-renewal"),
        };
        let error = renewer
            .renew(&recipe, &input)
            .await
            .expect_err("a nonzero built-in command must not be treated as rotation");
        assert!(
            matches!(error, RenewalFailure::Uncertain(_)),
            "built-in failure was not uncertain: {error:?}"
        );
    }

    #[tokio::test]
    async fn fake_shell_rotation_before_nonzero_exit_is_preserved() {
        let root = tempfile::tempdir().unwrap();
        let config = Config::at(
            root.path().join("config"),
            root.path().join("data"),
            root.path().join("cache"),
        );
        let recipe = profile_recipe("agents/claude", &AgentEngines::new()).unwrap();
        let now = freshness::now_ms();
        let old = claude_credential(now + 60_000, now + 100_000, "old-access", "old-refresh");
        write_local_profile(&config, "agents/claude", &old);
        let fresh = claude_credential(
            now + 3_600_000,
            now + 7_200_000,
            "rotated-access",
            "rotated-refresh",
        );
        let hook = root.path().join("rotate-then-fail.sh");
        fs::write(
            &hook,
            format!(
                "#!/bin/sh\nprintf '%s' '{fresh}' > \"$ALTITUDE_CREDENTIAL_PROFILE/.credentials.json\"\nexit 1\n"
            ),
        )
        .unwrap();
        let renewer: Arc<dyn CredentialRenewer> = Arc::new(CoordinatorRenewer {
            hook: Some(format!("sh {}", hook.display())),
            timeout: Duration::from_secs(2),
            temp_root: config.cache_dir().join("credential-renewal"),
        });
        let service = RenewalService {
            store: Store::Local,
            renewer,
            budget: Duration::from_secs(DEFAULT_PASS_TIMEOUT_SECS),
        };
        let outcome = service
            .renew_profile(&config, "agents/claude", &recipe, now)
            .await
            .unwrap();
        assert!(matches!(outcome, RenewalOutcome::Renewed { .. }));
        let stored = fs::read_to_string(
            config
                .profile_dir("agents/claude")
                .join(".credentials.json"),
        )
        .unwrap();
        assert!(
            stored.contains("rotated-refresh"),
            "the rotated token was discarded"
        );
        assert!(!stored.contains("old-refresh"));
        let next = service
            .renew_profile(&config, "agents/claude", &recipe, now + 1_000)
            .await
            .unwrap();
        assert!(matches!(next, RenewalOutcome::NotDue { .. }));
    }

    #[tokio::test]
    async fn fake_shell_signal_is_uncertain_and_quarantines_local_evidence() {
        let root = tempfile::tempdir().unwrap();
        let config = Config::at(
            root.path().join("config"),
            root.path().join("data"),
            root.path().join("cache"),
        );
        let recipe = profile_recipe("agents/claude", &AgentEngines::new()).unwrap();
        let now = freshness::now_ms();
        let old = claude_credential(now + 60_000, now + 100_000, "old-access", "signal-old");
        write_local_profile(&config, "agents/claude", &old);
        let renewer: Arc<dyn CredentialRenewer> = Arc::new(CoordinatorRenewer {
            hook: Some("kill -KILL $$".to_owned()),
            timeout: Duration::from_secs(2),
            temp_root: config.cache_dir().join("credential-renewal"),
        });
        let service = RenewalService {
            store: Store::Local,
            renewer,
            budget: Duration::from_secs(DEFAULT_PASS_TIMEOUT_SECS),
        };
        let outcome = service
            .renew_profile(&config, "agents/claude", &recipe, now)
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            RenewalOutcome::Terminal {
                kind: TerminalKind::Uncertain,
                ..
            }
        ));
        let active = config
            .profile_dir("agents/claude")
            .join(".credentials.json");
        assert!(
            !active.exists(),
            "the old credential stayed active after an uncertain signal"
        );
        let quarantine = config
            .scoped_data_dir()
            .join("credential-renewal/quarantine")
            .join("agents__claude");
        let preserved = fs::read_dir(&quarantine)
            .unwrap()
            .flatten()
            .find(|entry| entry.file_name() == ".credentials.json")
            .map(|entry| fs::read_to_string(entry.path()).unwrap())
            .expect("the old credential evidence was not preserved");
        assert!(preserved.contains("signal-old"));
    }

    #[tokio::test]
    async fn access_only_delivery_fails_closed_and_strips_refresh_material() {
        let (_root, config, recipe) = fixture();
        let settings = ServeSettings::default();
        let profile = "agents/claude";
        assert!(matches!(
            access_only_profile(&config, &settings, profile)
                .await
                .unwrap(),
            AccessOnlyOutcome::Missing
        ));
        let now = freshness::now_ms();
        write_local(
            &config,
            &claude_credential(
                now - 1_000,
                now - 1_000,
                "expired-access",
                "expired-refresh",
            ),
        );
        assert!(matches!(
            access_only_profile(&config, &settings, profile)
                .await
                .unwrap(),
            AccessOnlyOutcome::Expired
        ));
        // A live access token whose refresh window has ended is still terminal.
        write_local(
            &config,
            &claude_credential(now + 60_000, now - 1_000, "live-access", "late-refresh"),
        );
        assert!(matches!(
            access_only_profile(&config, &settings, profile)
                .await
                .unwrap(),
            AccessOnlyOutcome::Expired
        ));
        write_local(
            &config,
            &claude_credential(
                now + 3_600_000,
                now + 7_200_000,
                "delivered-access",
                "delivered-refresh-secret",
            ),
        );
        let AccessOnlyOutcome::Delivered {
            profile: delivered_profile,
            file,
            contents,
        } = access_only_profile(&config, &settings, profile)
            .await
            .unwrap()
        else {
            panic!("a valid sign-in was not deliverable");
        };
        assert_eq!(delivered_profile, profile);
        assert_eq!(file, ".credentials.json");
        assert!(contents.contains("delivered-access"));
        assert!(!contents.contains("delivered-refresh-secret"));
        assert!(!contents.contains("refreshToken"));

        let files = read_profile_files(&config.profile_dir(profile), &recipe);
        let fingerprint = fingerprint(&files);
        let state_path = local_path(&config, profile, "json");
        let blocked = LocalMeta {
            fingerprint: fingerprint.clone(),
            revision: 2,
            terminal: Some(TerminalKind::Revoked),
            refused_fingerprint: Some(fingerprint),
            failures: 0,
            next_attempt_at_ms: 0,
            pending_at_ms: 0,
        };
        save_local_meta(&state_path, &blocked).unwrap();
        assert!(matches!(
            access_only_profile(&config, &settings, profile)
                .await
                .unwrap(),
            AccessOnlyOutcome::Revoked
        ));
        let pending = LocalMeta {
            terminal: None,
            refused_fingerprint: None,
            pending_at_ms: 1,
            ..blocked
        };
        save_local_meta(&state_path, &pending).unwrap();
        assert!(matches!(
            access_only_profile(&config, &settings, profile)
                .await
                .unwrap(),
            AccessOnlyOutcome::Uncertain
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lease_uses_fresh_clock_and_headroom_across_sequential_profiles() {
        let Some((admin, pool, schema)) = isolated_postgres().await else {
            return;
        };
        let (_root, config, _) = fixture();
        let now = freshness::now_ms();
        let agents = AgentEngines::new();
        let first = "agents/claude/first";
        let second = "agents/claude/second";
        let first_recipe = profile_recipe(first, &agents).unwrap();
        let second_recipe = profile_recipe(second, &agents).unwrap();
        write_local_profile(
            &config,
            first,
            &claude_credential(now + 60_000, now + 100_000, "first-old-access", "first-old"),
        );
        write_local_profile(
            &config,
            second,
            &claude_credential(
                now + 60_000,
                now + 100_000,
                "second-old-access",
                "second-old",
            ),
        );
        let provider = Arc::new(FakeProvider::new(FakeBehavior::Rotate {
            delay_ms: 1_000,
            expires_at_ms: now + 3_600_000,
            access: "lease-fresh-access".to_owned(),
            refresh: "lease-fresh-refresh".to_owned(),
        }));
        let mut service = RenewalService::with_postgres(pool.clone(), Arc::clone(&provider) as _);
        service.budget = Duration::from_millis(2_700);

        let (_other_root, other_config, _) = fixture();
        write_local_profile(
            &other_config,
            second,
            &claude_credential(
                now + 60_000,
                now + 100_000,
                "second-old-access",
                "second-old",
            ),
        );
        let overlap_pool = pool.clone();
        let overlap_provider = Arc::clone(&provider);
        let overlap = tokio::spawn(async move {
            while overlap_provider.calls() < 2 {
                sleep(Duration::from_millis(10)).await;
            }
            sleep(Duration::from_millis(900)).await;
            let competing =
                RenewalService::with_postgres(overlap_pool, Arc::clone(&overlap_provider) as _);
            let outcome = competing
                .renew_profile(&other_config, second, &second_recipe, freshness::now_ms())
                .await
                .unwrap();
            (outcome, overlap_provider.calls())
        });
        let settings = ServeSettings::default();
        let (pass, overlap) = tokio::join!(service.pass(&config, &settings), overlap);
        let pass = pass.unwrap();
        let (overlap_outcome, calls_at_overlap) = overlap.unwrap();
        assert!(
            matches!(
                overlap_outcome,
                RenewalOutcome::Retryable { ref reason, .. } if reason.contains("another invocation")
            ),
            "the overlapping cold root saw a `{overlap_outcome:?}` lease instead of active ownership"
        );
        assert_eq!(calls_at_overlap, 2);
        assert!(
            pass.outcomes
                .iter()
                .all(|(_, outcome)| matches!(outcome, RenewalOutcome::Renewed { .. })),
            "a sequential slow profile was prematurely failed: {:?}",
            pass.outcomes
        );
        assert_eq!(provider.calls(), 2, "the overlap called the provider again");
        let (files, pending, terminal): (String, i64, Option<String>) = sqlx::query_as(
            "SELECT files, pending_at_ms, terminal FROM credential_profile \
             WHERE scope = '' AND profile = $1",
        )
        .bind(second)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(files.contains("lease-fresh-refresh"));
        assert_eq!(pending, 0);
        assert!(terminal.is_none());
        let _ = first_recipe;

        drop_schema(&admin, &schema).await;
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
        let retry_once = "agents/claude/retry";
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

        // Two concurrent invocations from distinct cold roots use a short transaction
        // lock plus committed pending ownership and rotate once.
        let concurrent_recipe = profile_recipe(concurrent, &agents).unwrap();
        let (_concurrent_other_root, concurrent_other_config, _) = fixture();
        for root_config in [&config, &concurrent_other_config] {
            write_local_profile(
                root_config,
                concurrent,
                &claude_credential(now + 60_000, now + 100_000, "old-access", "concurrent-old"),
            );
        }
        let concurrent_provider = Arc::new(FakeProvider::new(FakeBehavior::Rotate {
            delay_ms: 200,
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
            right.renew_profile(
                &concurrent_other_config,
                concurrent,
                &concurrent_recipe,
                now
            ),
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
            outcomes.iter().any(|outcome| matches!(
                outcome,
                RenewalOutcome::Retryable { reason, .. }
                    if reason.contains("another invocation")
            )),
            "the competing cold root was not deferred: {outcomes:?}"
        );
        let revision: i64 = sqlx::query_scalar(
            "SELECT revision FROM credential_profile WHERE scope = '' AND profile = $1",
        )
        .bind(concurrent)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(revision, 3, "import, pending marker and rotation");
        for root_config in [&config, &concurrent_other_config] {
            let retry =
                RenewalService::with_postgres(pool.clone(), Arc::clone(&concurrent_provider) as _);
            assert!(matches!(
                retry
                    .renew_profile(root_config, concurrent, &concurrent_recipe, now + 1_000)
                    .await
                    .unwrap(),
                RenewalOutcome::NotDue { .. }
            ));
            let restored = fs::read_to_string(
                root_config
                    .profile_dir(concurrent)
                    .join(".credentials.json"),
            )
            .unwrap();
            assert!(restored.contains("concurrent-refresh"));
        }
        assert_eq!(
            concurrent_provider.calls(),
            1,
            "retrying after the winner refreshed called the provider again"
        );

        // A provider rotation whose candidate write fails once is retried while the
        // candidate is held; the single-use old refresh token is never presented twice.
        let retry_recipe = profile_recipe(retry_once, &agents).unwrap();
        let retry_old = serde_json::to_string(&BTreeMap::from([(
            ".credentials.json".to_owned(),
            claude_credential(now + 60_000, now + 100_000, "old-access", "retry-old"),
        )]))
        .unwrap();
        sqlx::query(
            "INSERT INTO credential_profile \
             (scope, profile, files, revision, updated_at_ms) VALUES ('', $1, $2, 1, $3)",
        )
        .bind(retry_once)
        .bind(&retry_old)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::raw_sql(
            r#"
CREATE SEQUENCE altitude_fail_once_seq;
CREATE OR REPLACE FUNCTION altitude_fail_once_update() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF nextval('altitude_fail_once_seq') = 1 THEN
        RAISE EXCEPTION 'simulated write failure once';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER altitude_fail_once_update BEFORE UPDATE ON credential_profile
FOR EACH ROW WHEN (OLD.profile = 'agents/claude/retry' AND NEW.files IS DISTINCT FROM OLD.files)
EXECUTE FUNCTION altitude_fail_once_update();
"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let retry_provider = Arc::new(FakeProvider::new(FakeBehavior::Rotate {
            delay_ms: 0,
            expires_at_ms: now + 3_600_000,
            access: "retry-fresh-access".to_owned(),
            refresh: "retry-fresh-refresh".to_owned(),
        }));
        let retry_service =
            RenewalService::with_postgres(pool.clone(), Arc::clone(&retry_provider) as _);
        let retry_outcome = retry_service
            .renew_profile(&config, retry_once, &retry_recipe, now)
            .await
            .unwrap();
        assert!(
            matches!(retry_outcome, RenewalOutcome::Renewed { .. }),
            "unexpected retry outcome: {retry_outcome:?}"
        );
        assert_eq!(retry_provider.calls(), 1);
        assert_eq!(
            retry_provider.seen_refresh.lock().unwrap().as_slice(),
            ["retry-old".to_owned()]
        );
        let (retry_files, retry_pending): (String, i64) = sqlx::query_as(
            "SELECT files, pending_at_ms FROM credential_profile \
             WHERE scope = '' AND profile = $1",
        )
        .bind(retry_once)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(retry_files.contains("retry-fresh-refresh"));
        assert_eq!(retry_pending, 0);
        sqlx::query("DROP TRIGGER altitude_fail_once_update ON credential_profile")
            .execute(&pool)
            .await
            .unwrap();

        // A persistently failed candidate write leaves a durable pending marker and the
        // fresh candidate in the local profile. A distinct cold root fails closed with
        // the re-sign-in reason and never presents the spent old token again; the
        // original root with the recoverable candidate commits it once the store is writable.
        let failing_recipe = profile_recipe(failing, &agents).unwrap();
        let failing_old = serde_json::to_string(&BTreeMap::from([(
            ".credentials.json".to_owned(),
            claude_credential(now + 60_000, now + 100_000, "old-access", "failing-old"),
        )]))
        .unwrap();
        sqlx::query(
            "INSERT INTO credential_profile \
             (scope, profile, files, revision, updated_at_ms) VALUES ('', $1, $2, 1, $3)",
        )
        .bind(failing)
        .bind(&failing_old)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::raw_sql(
            r#"
CREATE OR REPLACE FUNCTION altitude_fail_credential_update() RETURNS trigger LANGUAGE plpgsql AS
$$ BEGIN RAISE EXCEPTION 'simulated write failure'; END $$;
CREATE TRIGGER altitude_fail_credential_update BEFORE UPDATE ON credential_profile
FOR EACH ROW WHEN (OLD.profile = 'agents/claude/fail'
    AND (NEW.files IS DISTINCT FROM OLD.files OR NEW.terminal IS DISTINCT FROM OLD.terminal))
EXECUTE FUNCTION altitude_fail_credential_update();
"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let failing_provider = Arc::new(FakeProvider::new(FakeBehavior::Rotate {
            delay_ms: 0,
            expires_at_ms: now + 3_600_000,
            access: "failing-fresh-access".to_owned(),
            refresh: "failing-fresh-refresh".to_owned(),
        }));
        let failing_service =
            RenewalService::with_postgres(pool.clone(), Arc::clone(&failing_provider) as _);
        let outcome = failing_service
            .renew_profile(&config, failing, &failing_recipe, now)
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            RenewalOutcome::Terminal {
                kind: TerminalKind::Uncertain,
                reason
            } if reason.contains("sign in again")
        ));
        assert_eq!(failing_provider.calls(), 1);
        assert_eq!(
            failing_provider.seen_refresh.lock().unwrap().as_slice(),
            ["failing-old".to_owned()]
        );
        let (failing_files, failing_pending, failing_until, failing_owner, failing_terminal): (
            String,
            i64,
            i64,
            String,
            Option<String>,
        ) = sqlx::query_as(
            "SELECT files, pending_at_ms, pending_until_ms, pending_owner, terminal \
             FROM credential_profile WHERE scope = '' AND profile = $1",
        )
        .bind(failing)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(failing_files.contains("failing-old"));
        assert!(failing_pending > 0, "the in-flight marker was not durable");
        assert!(failing_until > failing_pending);
        assert!(!failing_owner.is_empty(), "the pending claim has no owner");
        assert!(failing_terminal.is_none());
        let local_candidate =
            fs::read_to_string(config.profile_dir(failing).join(".credentials.json")).unwrap();
        assert!(local_candidate.contains("failing-fresh-refresh"));

        let (_other_root, other_config, _) = fixture();
        write_local_profile(
            &other_config,
            failing,
            &claude_credential(now + 60_000, now + 100_000, "old-access", "failing-old"),
        );
        let distinct_cold =
            RenewalService::with_postgres(pool.clone(), Arc::clone(&failing_provider) as _);
        let after_lease = now + 200_000;
        let outcome = distinct_cold
            .renew_profile(&other_config, failing, &failing_recipe, after_lease)
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            RenewalOutcome::Terminal {
                kind: TerminalKind::Uncertain,
                reason
            } if reason.contains("instead of reusing the spent grant")
        ));
        assert_eq!(
            failing_provider.calls(),
            1,
            "a cold boot reused the spent refresh token"
        );
        assert!(
            !other_config
                .profile_dir(failing)
                .join(".credentials.json")
                .exists(),
            "the stale local credential was still usable"
        );
        let quarantine = other_config
            .scoped_data_dir()
            .join("credential-renewal/quarantine")
            .join(failing.replace('/', "__"));
        let preserved = fs::read_dir(&quarantine)
            .unwrap()
            .flatten()
            .find(|entry| entry.file_name() == ".credentials.json")
            .map(|entry| fs::read_to_string(entry.path()).unwrap())
            .expect("the quarantined local credential evidence is missing");
        assert!(preserved.contains("failing-old"));
        sqlx::query("DROP TRIGGER altitude_fail_credential_update ON credential_profile")
            .execute(&pool)
            .await
            .unwrap();
        let recovered = failing_service
            .renew_profile(&config, failing, &failing_recipe, after_lease)
            .await
            .unwrap();
        assert!(matches!(recovered, RenewalOutcome::NotDue { .. }));
        assert_eq!(
            failing_provider.calls(),
            1,
            "recovering the candidate called the provider again"
        );
        let (recovered_files, recovered_pending, recovered_terminal): (
            String,
            i64,
            Option<String>,
        ) = sqlx::query_as(
            "SELECT files, pending_at_ms, terminal FROM credential_profile \
             WHERE scope = '' AND profile = $1",
        )
        .bind(failing)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(recovered_files.contains("failing-fresh-refresh"));
        assert_eq!(recovered_pending, 0);
        assert!(recovered_terminal.is_none());

        // A revoked grant is durable, is not retried on an ephemeral cold boot, and a
        // strictly newer sign-in clears it.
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
            &claude_credential(now + 120_000, now + 160_000, "old-access", "revoked-new"),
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn old_seed_after_rotation_and_terminal_is_rejected_across_roots() {
        let Some((admin, pool, schema)) = isolated_postgres().await else {
            return;
        };
        let now = freshness::now_ms();
        let agents = AgentEngines::new();
        let profile = "agents/claude/seed";
        let recipe = profile_recipe(profile, &agents).unwrap();
        let (_root, config, _) = fixture();
        write_local_profile(
            &config,
            profile,
            &claude_credential(now + 60_000, now + 100_000, "old-access", "seed-old"),
        );
        let provider = Arc::new(FakeProvider::new(FakeBehavior::Rotate {
            delay_ms: 0,
            expires_at_ms: now + 3_600_000,
            access: "seed-fresh-access".to_owned(),
            refresh: "seed-fresh-refresh".to_owned(),
        }));
        let service = RenewalService::with_postgres(pool.clone(), Arc::clone(&provider) as _);
        assert!(matches!(
            service
                .renew_profile(&config, profile, &recipe, now)
                .await
                .unwrap(),
            RenewalOutcome::Renewed { .. }
        ));

        // The old deployment seed in a distinct cold root cannot overwrite the rotation.
        let (_second_root, second_config, _) = fixture();
        write_local_profile(
            &second_config,
            profile,
            &claude_credential(now + 60_000, now + 100_000, "old-access", "seed-old"),
        );
        assert!(matches!(
            service
                .renew_profile(&second_config, profile, &recipe, now + 1_000)
                .await
                .unwrap(),
            RenewalOutcome::NotDue { .. }
        ));
        let stored: String = sqlx::query_scalar(
            "SELECT files FROM credential_profile WHERE scope = '' AND profile = $1",
        )
        .bind(profile)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(stored.contains("seed-fresh-refresh"));
        assert!(!stored.contains("seed-old"));

        // The rotated grant is then refused terminally.
        let later = now + 4_000_000;
        provider.set(FakeBehavior::Revoked("provider refused".to_owned()));
        assert!(matches!(
            service
                .renew_profile(&config, profile, &recipe, later)
                .await
                .unwrap(),
            RenewalOutcome::Terminal {
                kind: TerminalKind::Revoked,
                ..
            }
        ));
        let calls = provider.calls();
        let terminal: Option<String> = sqlx::query_scalar(
            "SELECT terminal FROM credential_profile WHERE scope = '' AND profile = $1",
        )
        .bind(profile)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(terminal.as_deref(), Some("revoked"));

        // A third cold root still holding the old seed must not resurrect it and retry
        // the revoked refresh grant.
        let (_third_root, third_config, _) = fixture();
        write_local_profile(
            &third_config,
            profile,
            &claude_credential(now + 60_000, now + 100_000, "old-access", "seed-old"),
        );
        provider.set(FakeBehavior::Rotate {
            delay_ms: 0,
            expires_at_ms: now + 7_200_000,
            access: "should-not-access".to_owned(),
            refresh: "should-not-refresh".to_owned(),
        });
        assert!(matches!(
            service
                .renew_profile(&third_config, profile, &recipe, later)
                .await
                .unwrap(),
            RenewalOutcome::Terminal {
                kind: TerminalKind::Revoked,
                ..
            }
        ));
        assert_eq!(provider.calls(), calls, "the old seed was retried");
        let stored: String = sqlx::query_scalar(
            "SELECT files FROM credential_profile WHERE scope = '' AND profile = $1",
        )
        .bind(profile)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(stored.contains("seed-fresh-refresh"));
        assert!(!stored.contains("seed-old"));

        // A non-newer credential with the same expiry is also rejected.
        write_local_profile(
            &third_config,
            profile,
            &claude_credential(
                now + 3_600_000,
                now + 7_200_000,
                "same-expiry-access",
                "seed-same-expiry",
            ),
        );
        assert!(matches!(
            service
                .renew_profile(&third_config, profile, &recipe, later)
                .await
                .unwrap(),
            RenewalOutcome::Terminal {
                kind: TerminalKind::Revoked,
                ..
            }
        ));
        assert_eq!(provider.calls(), calls, "a non-newer seed was accepted");

        // A strictly newer sign-in clears the terminal refusal.
        write_local_profile(
            &third_config,
            profile,
            &claude_credential(
                now + 7_200_000,
                now + 10_800_000,
                "newer-access",
                "seed-newer",
            ),
        );
        assert!(matches!(
            service
                .renew_profile(&third_config, profile, &recipe, later)
                .await
                .unwrap(),
            RenewalOutcome::NotDue { .. }
        ));
        let (stored, terminal): (String, Option<String>) = sqlx::query_as(
            "SELECT files, terminal FROM credential_profile WHERE scope = '' AND profile = $1",
        )
        .bind(profile)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(stored.contains("seed-newer"));
        assert!(terminal.is_none());

        drop_schema(&admin, &schema).await;
    }
}
