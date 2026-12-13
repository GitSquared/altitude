use std::{
    error::Error,
    io,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use reqwest::{Client, StatusCode, Url, header::CACHE_CONTROL, redirect::Policy};
use serde::{Deserialize, Serialize};

use crate::{cli::RemoteCommand, config::Config, task::OperatorStatus};

use super::{InstallationKey, operator_proof::Proof};

const MAX_RESPONSE: usize = 4096;

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum Reply {
    TaskStatus { version: u32, task: OperatorStatus },
    NotFound { version: u32 },
    InputRefused { version: u32, reason: Refusal },
    Unavailable { version: u32 },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Refusal {
    InvalidProof,
}

fn endpoint(origin: &str) -> io::Result<Url> {
    let bad_origin = || {
        io::Error::other(
            "endpoint must be an HTTPS origin without a path, credentials, query, or fragment",
        )
    };
    let mut url = Url::parse(origin).map_err(|_| bad_origin())?;
    if url.scheme() != "https"
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(bad_origin());
    }
    url.set_path("/operator/status");
    Ok(url)
}

fn bad_reply() -> io::Error {
    io::Error::other("coordinator returned an invalid task-status response")
}

fn decode(status: StatusCode, body: &[u8], task_id: &str) -> io::Result<Reply> {
    let reply: Reply = serde_json::from_slice(body).map_err(|_| bad_reply())?;
    match (status, &reply) {
        (StatusCode::OK, Reply::TaskStatus { version: 1, task }) if task.task_id() == task_id => {
            Ok(reply)
        }
        (StatusCode::NOT_FOUND, Reply::NotFound { version: 1 }) => Ok(reply),
        (
            StatusCode::FORBIDDEN,
            Reply::InputRefused {
                version: 1,
                reason: Refusal::InvalidProof,
            },
        ) => Err(io::Error::other(
            "coordinator refused the task-status proof",
        )),
        (StatusCode::SERVICE_UNAVAILABLE, Reply::Unavailable { version: 1 }) => {
            Err(io::Error::other("coordinator task status is unavailable"))
        }
        _ => Err(bad_reply()),
    }
}

async fn get_status(client: &Client, url: Url, proof: &Proof) -> io::Result<Reply> {
    // Don't retain the underlying HTTP error, which may contain request context.
    let mut response = client
        .post(url)
        .header(CACHE_CONTROL, "no-store")
        .json(proof)
        .send()
        .await
        .map_err(|_| io::Error::other("could not contact the HTTPS coordinator"))?;
    let status = response.status();
    if !matches!(
        status,
        StatusCode::OK
            | StatusCode::NOT_FOUND
            | StatusCode::FORBIDDEN
            | StatusCode::SERVICE_UNAVAILABLE
    ) {
        return Err(bad_reply());
    }
    if response
        .content_length()
        .is_some_and(|len| len > MAX_RESPONSE as u64)
    {
        return Err(bad_reply());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| bad_reply())? {
        if chunk.len() > MAX_RESPONSE.saturating_sub(body.len()) {
            return Err(bad_reply());
        }
        body.extend_from_slice(&chunk);
    }
    decode(status, &body, proof.task_id())
}

pub(crate) async fn run(command: RemoteCommand) -> Result<(), Box<dyn Error>> {
    let RemoteCommand::Status {
        task_id,
        endpoint: origin,
        coordinator,
    } = command;
    let url = endpoint(&origin)?;
    let config = Config::load()?;
    let key =
        InstallationKey::load_existing(&config.data_dir().join("identity.key")).map_err(|_| {
            io::Error::other("could not read the existing Altitude installation identity")
        })?;
    let client = Client::builder()
        .https_only(true)
        .redirect(Policy::none())
        .timeout(Duration::from_secs(8))
        .build()?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let proof = Proof::sign(key.secret_key(), coordinator, &task_id, now)
        .ok_or_else(|| io::Error::other("invalid task ID"))?;
    let reply = get_status(&client, url, &proof).await?;
    println!("{}", serde_json::to_string(&reply)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_bare_https_origin_is_accepted() {
        assert_eq!(
            endpoint("https://example.test:444").unwrap().as_str(),
            "https://example.test:444/operator/status",
        );
        for invalid in [
            "http://example.test",
            "https://user:pass@example.test",
            "https://example.test/?q=1",
            "https://example.test/#other",
            "https://example.test/other",
        ] {
            assert!(endpoint(invalid).is_err());
        }
    }

    #[test]
    fn enforces_reply_status_version_scope_and_schema() {
        let reply = br#"{"version":1,"status":"task_status","task":{"task_id":"a","execution_status":"paused","pause_reason":"awaiting_operator"}}"#;
        assert!(decode(StatusCode::OK, reply, "a").is_ok());
        assert!(decode(StatusCode::OK, reply, "b").is_err());
        assert!(decode(StatusCode::NOT_FOUND, reply, "a").is_err());
        let reply = br#"{"version":1,"status":"not_found"}"#;
        assert!(decode(StatusCode::NOT_FOUND, reply, "a").is_ok());
        assert!(decode(StatusCode::OK, reply, "a").is_err());
        for malformed in [
            &br#"{"version":1,"status":"not_found","task":"other"}"#[..],
            &br#"{"version":2,"status":"not_found"}"#[..],
            &br#"{"version":1,"status":"not_found","version":1}"#[..],
        ] {
            assert!(decode(StatusCode::NOT_FOUND, malformed, "a").is_err());
        }
    }
}
