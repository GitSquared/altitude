use std::{
    fmt, fs,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime},
};

use crate::isolation::private_directory;
use axum::{
    Router,
    extract::{Query, State},
    http::StatusCode,
    routing::get,
};
use serde::{Deserialize, Serialize};
use tokio::{
    net::TcpListener,
    sync::{Mutex, mpsc, oneshot},
    time::timeout,
};

use super::automation::LinearAutomation;
use super::settings::LinearSettings;
use crate::tracker::TrackerError;

pub(crate) const TOKEN_URL: &str = "https://api.linear.app/oauth/token";

pub(crate) const REFRESH_MARGIN_MS: i64 = 300_000;

/// Why a token request did not produce a usable pair. The distinction is the whole
/// point: a transient failure may pass on the next cold boot, while a refusal means
/// the authorization is gone and retrying the same refresh can never work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenFailure {
    Transient(String),
    Revoked(String),
    Malformed(String),
}

impl TokenFailure {
    pub(crate) fn message(&self) -> &str {
        match self {
            Self::Transient(message) | Self::Revoked(message) | Self::Malformed(message) => message,
        }
    }
}

impl fmt::Display for TokenFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message())
    }
}

#[derive(Deserialize, Serialize)]
pub struct AppCredentials {
    access_token: String,
    refresh_token: String,
    expires_at_ms: i64,
    pub workspace_id: String,
    #[serde(default)]
    pub workspace_name: String,
    pub app_user_id: String,
}

pub struct AppInstalled {
    pub credentials: AppCredentials,
    pub installed_at: Option<SystemTime>,
}

pub fn installed(path: &Path) -> Option<AppInstalled> {
    let credentials = fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())?;
    let installed_at = fs::metadata(path)
        .ok()
        .and_then(|metadata| metadata.modified().ok());
    Some(AppInstalled {
        credentials,
        installed_at,
    })
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: u64,
}

impl AppCredentials {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path).map_err(|error| {
            format!("Linear app is not connected: {error}. Run altitude serve connect linear on this host.")
        })?;
        serde_json::from_str(&text).map_err(|_| "the saved Linear app credential is invalid".into())
    }

    pub async fn client(&self) -> Result<LinearAutomation, TrackerError> {
        let client =
            LinearAutomation::new(&self.access_token, &self.workspace_id, &self.app_user_id)?;
        client.verify().await?;
        Ok(client)
    }

    pub fn refresh_in(&self) -> Duration {
        let due_in = self.expires_at_ms - chrono::Utc::now().timestamp_millis() - REFRESH_MARGIN_MS;
        Duration::from_millis(due_in.max(0) as u64)
    }

    pub async fn refresh_if_needed(
        &mut self,
        settings: &LinearSettings,
        path: &Path,
    ) -> Result<bool, String> {
        if self.expires_at_ms > chrono::Utc::now().timestamp_millis() + REFRESH_MARGIN_MS {
            return Ok(false);
        }
        let candidate = refresh_pair(settings, self)
            .await
            .map_err(|error| error.to_string())?;
        // The provider has already rotated the pair, so persist and adopt it before
        // any validation: a failure after this point must not lose the new token.
        candidate.save(path)?;
        *self = candidate;
        if let Err(error) = self.client().await {
            tracing::warn!(%error, "the rotated Linear credential did not verify; it was saved");
        }
        Ok(true)
    }

    pub fn access_token(&self) -> &str {
        &self.access_token
    }

    pub fn expires_at_ms(&self) -> i64 {
        self.expires_at_ms
    }

    #[cfg(test)]
    pub fn refresh_token(&self) -> &str {
        &self.refresh_token
    }

    fn save(&self, path: &Path) -> Result<(), String> {
        let parent = path
            .parent()
            .ok_or("Linear credential has no parent directory")?;
        private_directory(parent).map_err(|error| error.to_string())?;
        let temporary = parent.join(format!(".oauth-{}", uuid::Uuid::new_v4()));
        let result = (|| {
            let bytes =
                serde_json::to_vec(self).map_err(|_| "could not encode the Linear credential")?;
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)
                .map_err(|_| "could not save the Linear credential")?;
            file.write_all(&bytes)
                .map_err(|_| "could not save the Linear credential")?;
            file.sync_all()
                .map_err(|_| "could not save the Linear credential")?;
            fs::rename(&temporary, path).map_err(|_| "could not save the Linear credential")?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
        result
    }
}

fn expiry(seconds: u64) -> Result<i64, String> {
    let duration = i64::try_from(seconds)
        .ok()
        .and_then(|value| value.checked_mul(1_000))
        .ok_or("Linear returned an invalid token lifetime")?;
    chrono::Utc::now()
        .timestamp_millis()
        .checked_add(duration)
        .ok_or_else(|| "Linear returned an invalid token lifetime".into())
}

fn http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|_| "could not initialize Linear sign-in".into())
}

async fn exchange(fields: &[(&str, &str)]) -> Result<TokenResponse, TokenFailure> {
    let response = http_client()
        .map_err(TokenFailure::Transient)?
        .post(TOKEN_URL)
        .form(fields)
        .send()
        .await
        .map_err(|_| TokenFailure::Transient("Linear did not answer the sign-in request".into()))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(classify(status, &body));
    }
    let token: TokenResponse = response.json().await.map_err(|_| {
        TokenFailure::Malformed("Linear returned an invalid sign-in response".into())
    })?;
    if token.access_token.is_empty() || token.expires_in == 0 {
        return Err(TokenFailure::Malformed(
            "Linear returned an incomplete sign-in response".into(),
        ));
    }
    Ok(token)
}

fn classify(status: reqwest::StatusCode, body: &str) -> TokenFailure {
    // Only the provider's own `invalid_grant` says the authorization is gone. A bad
    // client secret or a malformed request is a configuration problem that a retry
    // and an operator fix can answer, so it is not recorded as revoked. No part of
    // the response body reaches the message, so it cannot carry a token into a log.
    match oauth_error_code(body).as_deref() {
        Some("invalid_grant") => {
            TokenFailure::Revoked("Linear refused the token grant: invalid_grant".into())
        }
        Some("invalid_client") | Some("unauthorized_client") => TokenFailure::Transient(
            "Linear rejected the app credentials; check client_id and client_secret".into(),
        ),
        Some("invalid_request") | Some("unsupported_grant_type") => TokenFailure::Transient(
            "Linear rejected the token request; check the OAuth configuration".into(),
        ),
        Some(_) => TokenFailure::Transient(format!(
            "Linear refused the token request with HTTP {status}"
        )),
        None => TokenFailure::Transient(format!(
            "Linear answered the token request with HTTP {status}"
        )),
    }
}

fn oauth_error_code(body: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()?
        .get("error")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

/// A fresh access/refresh pair for one app, with the pair's identity preserved and
/// the old refresh token kept when Linear does not rotate it. Nothing is written here:
/// a durable caller persists the returned pair before it validates it, so a rotation
/// is never lost to a later failure.
pub(crate) async fn refresh_pair(
    settings: &LinearSettings,
    current: &AppCredentials,
) -> Result<AppCredentials, TokenFailure> {
    let secret = settings.client_secret().map_err(TokenFailure::Transient)?;
    let response = exchange(&[
        ("grant_type", "refresh_token"),
        ("refresh_token", &current.refresh_token),
        ("client_id", &settings.client_id),
        ("client_secret", &secret),
    ])
    .await?;
    Ok(AppCredentials {
        access_token: response.access_token,
        refresh_token: response
            .refresh_token
            .unwrap_or_else(|| current.refresh_token.clone()),
        expires_at_ms: expiry(response.expires_in).map_err(TokenFailure::Malformed)?,
        workspace_id: current.workspace_id.clone(),
        workspace_name: current.workspace_name.clone(),
        app_user_id: current.app_user_id.clone(),
    })
}

struct AppInstall {
    settings: LinearSettings,
    state: String,
    result: Mutex<Option<mpsc::Sender<Result<AppCredentials, String>>>>,
}

#[derive(Deserialize)]
struct Callback {
    state: Option<String>,
    code: Option<String>,
    error: Option<String>,
}

async fn callback(
    State(installation): State<Arc<AppInstall>>,
    Query(query): Query<Callback>,
) -> (StatusCode, &'static str) {
    if query.state.as_deref() != Some(&installation.state) {
        return (
            StatusCode::BAD_REQUEST,
            "This sign-in does not belong to this altitude installation.",
        );
    }
    // Consume once before exchanging: a repeated callback cannot replace the installed workspace.
    let Some(result) = installation.result.lock().await.take() else {
        return (
            StatusCode::CONFLICT,
            "This sign-in has already been handled.",
        );
    };
    let credentials = if query.error.is_some() {
        Err("Linear sign-in was declined".into())
    } else if let Some(code) = query.code {
        install(&installation.settings, &code).await
    } else {
        Err("Linear did not return an authorization code".into())
    };
    let is_ok = credentials.is_ok();
    let _ = result.send(credentials).await;
    if is_ok {
        (
            StatusCode::OK,
            "altitude is connected. You can close this page and return to the remote host.",
        )
    } else {
        (
            StatusCode::BAD_REQUEST,
            "altitude could not connect. Check the remote host for setup guidance.",
        )
    }
}

async fn install(settings: &LinearSettings, code: &str) -> Result<AppCredentials, String> {
    let secret = settings.client_secret()?;
    let redirect = settings
        .endpoint("/altitude/linear/oauth/callback")?
        .to_string();
    let token = exchange(&[
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", &redirect),
        ("client_id", &settings.client_id),
        ("client_secret", &secret),
    ])
    .await
    .map_err(|error| error.to_string())?;
    let response = http_client()?
        .post("https://api.linear.app/graphql")
        .bearer_auth(&token.access_token)
        .json(&serde_json::json!({
            "query": "query { viewer { id app organization { id name } } }"
        }))
        .send()
        .await
        .map_err(|_| "Linear did not identify the installed app")?;
    if !response.status().is_success() {
        return Err("Linear did not identify the installed app".into());
    }
    let response: serde_json::Value = response
        .json()
        .await
        .map_err(|_| "Linear returned an invalid app identity")?;
    if response
        .get("errors")
        .is_some_and(|errors| !errors.as_array().is_some_and(Vec::is_empty))
    {
        return Err("Linear could not verify the installed app".into());
    }
    let viewer = response
        .pointer("/data/viewer")
        .ok_or("Linear returned no app identity")?;
    if viewer.get("app").and_then(serde_json::Value::as_bool) != Some(true) {
        return Err("Linear installed a personal sign-in instead of the altitude app".into());
    }
    let app_user_id = viewer
        .get("id")
        .and_then(serde_json::Value::as_str)
        .ok_or("Linear returned no app user")?
        .to_owned();
    let workspace_id = viewer
        .pointer("/organization/id")
        .and_then(serde_json::Value::as_str)
        .ok_or("Linear returned no workspace")?
        .to_owned();
    let workspace_name = viewer
        .pointer("/organization/name")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    Ok(AppCredentials {
        access_token: token.access_token,
        refresh_token: token
            .refresh_token
            .ok_or("Linear returned no refresh token")?,
        expires_at_ms: expiry(token.expires_in)?,
        workspace_id,
        workspace_name,
        app_user_id,
    })
}

pub async fn connect(settings: LinearSettings, path: &Path) -> Result<AppCredentials, String> {
    settings.client_secret()?;
    settings.webhook_secret()?;
    let redirect = settings.endpoint("/altitude/linear/oauth/callback")?;
    let listener = TcpListener::bind(&settings.listen)
        .await
        .map_err(|error| format!("could not listen for Linear sign-in: {error}"))?;
    let state = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let mut authorize =
        url::Url::parse("https://linear.app/oauth/authorize").expect("constant OAuth URL");
    authorize
        .query_pairs_mut()
        .append_pair("client_id", &settings.client_id)
        .append_pair("redirect_uri", redirect.as_str())
        .append_pair("response_type", "code")
        .append_pair("actor", "app")
        .append_pair("scope", "read,write,app:assignable,app:mentionable")
        .append_pair("state", &state);
    let (result, mut received) = mpsc::channel(1);
    let installation = Arc::new(AppInstall {
        settings,
        state,
        result: Mutex::new(Some(result)),
    });
    let router = Router::new()
        .route("/altitude/linear/oauth/callback", get(callback))
        .with_state(installation);
    println!("Open this as a workspace administrator:\n\n{authorize}\n");
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
    });
    let credentials = timeout(Duration::from_secs(900), received.recv()).await;
    let _ = stop.send(());
    let server_result = server
        .await
        .map_err(|_| "Linear sign-in listener stopped unexpectedly")?;
    server_result.map_err(|_| "Linear sign-in listener failed")?;
    let credentials = credentials
        .map_err(|_| "Linear sign-in timed out; run `altitude serve connect linear` again")?
        .ok_or("Linear sign-in listener stopped before completion")??;
    credentials.save(path)?;
    Ok(credentials)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_invalid_grant_is_revoked() {
        let status = reqwest::StatusCode::BAD_REQUEST;
        assert!(matches!(
            classify(status, r#"{"error":"invalid_grant"}"#),
            TokenFailure::Revoked(_)
        ));
        assert!(matches!(
            classify(status, r#"{"error":"invalid_client"}"#),
            TokenFailure::Transient(_)
        ));
        assert!(matches!(
            classify(status, r#"{"error":"invalid_request"}"#),
            TokenFailure::Transient(_)
        ));
        assert!(matches!(
            classify(status, "not json"),
            TokenFailure::Transient(_)
        ));
        assert!(matches!(
            classify(reqwest::StatusCode::INTERNAL_SERVER_ERROR, ""),
            TokenFailure::Transient(_)
        ));
    }

    #[test]
    fn a_token_never_reaches_a_failure_message() {
        let canary = "canary-token-do-not-log";
        let status = reqwest::StatusCode::BAD_REQUEST;
        for body in [
            format!(r#"{{"error":"invalid_grant","error_description":"{canary}"}}"#),
            format!(r#"{{"error":"invalid_client","error_description":"{canary}"}}"#),
            format!(r#"{{"error":"unrecognized","detail":"{canary}"}}"#),
            canary.to_owned(),
        ] {
            let failure = classify(status, &body);
            let text = format!("{failure} {failure:?}");
            assert!(!text.contains(canary), "a token reached a log: {text}");
        }
    }

    #[test]
    fn oauth_error_code_reads_only_the_standard_field() {
        assert_eq!(
            oauth_error_code(r#"{"error":"invalid_grant"}"#).as_deref(),
            Some("invalid_grant")
        );
        assert_eq!(oauth_error_code("{}"), None);
        assert_eq!(oauth_error_code("not json"), None);
    }
}
