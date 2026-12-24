use std::{
    error::Error,
    io,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use reqwest::{Client, StatusCode, Url, header::CACHE_CONTROL, redirect::Policy};
use serde::{Deserialize, Serialize};

use crate::{
    cli::RemoteCommand,
    config::Config,
    remote::operator_proof::{
        Accept, ActionProof, Payload, Reply as ReplyPayload, StatusProof, Submit, Task,
    },
    task::OperatorStatus,
};

use super::InstallationKey;

const MAX_RESPONSE: usize = 4096;

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum Reply {
    TaskStatus {
        version: u32,
        task: OperatorStatus,
    },
    TaskSubmitted {
        version: u32,
        task_id: String,
        created: bool,
    },
    TaskReplied {
        version: u32,
        reply_id: String,
        continuation: Continuation,
    },
    TaskAccepted {
        version: u32,
        task_id: String,
        created: bool,
    },
    NotFound {
        version: u32,
    },
    InputRefused {
        version: u32,
        reason: Refusal,
    },
    Unavailable {
        version: u32,
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Refusal {
    InvalidProof,
    Forbidden,
    InvalidDelivery,
    Conflict,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Continuation {
    Queued,
    Steered,
    Recorded,
}

fn endpoint(origin: &str, route: &str) -> io::Result<Url> {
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
    url.set_path(route);
    Ok(url)
}

fn bad_reply(what: &str) -> io::Error {
    io::Error::other(format!("coordinator returned an invalid {what} response"))
}

fn refusal(reply: &Reply) -> Option<&Refusal> {
    match reply {
        Reply::InputRefused { reason, .. } => Some(reason),
        _ => None,
    }
}

fn decode_status(status: StatusCode, body: &[u8], task_id: &str) -> io::Result<Reply> {
    let reply: Reply = serde_json::from_slice(body).map_err(|_| bad_reply("task-status"))?;
    match (status, &reply) {
        (StatusCode::OK, Reply::TaskStatus { version: 1, task }) if task.task_id() == task_id => {
            Ok(reply)
        }
        (StatusCode::NOT_FOUND, Reply::NotFound { version: 1 }) => Ok(reply),
        (StatusCode::FORBIDDEN, _) if refusal(&reply).is_some() => Err(io::Error::other(
            "coordinator refused the task-status proof",
        )),
        (StatusCode::SERVICE_UNAVAILABLE, Reply::Unavailable { version: 1 }) => {
            Err(io::Error::other("coordinator task status is unavailable"))
        }
        _ => Err(bad_reply("task-status")),
    }
}

fn decode_submit(status: StatusCode, body: &[u8]) -> io::Result<Reply> {
    let reply: Reply = serde_json::from_slice(body).map_err(|_| bad_reply("task-submit"))?;
    match (status, &reply) {
        (
            StatusCode::OK,
            Reply::TaskSubmitted {
                version: 1,
                task_id,
                ..
            },
        ) if !task_id.is_empty() => Ok(reply),
        (StatusCode::FORBIDDEN | StatusCode::BAD_REQUEST, _) if refusal(&reply).is_some() => {
            Err(io::Error::other("coordinator refused the task submission"))
        }
        (StatusCode::SERVICE_UNAVAILABLE, Reply::Unavailable { version: 1 }) => Err(
            io::Error::other("coordinator task submission is unavailable"),
        ),
        _ => Err(bad_reply("task-submit")),
    }
}

fn decode_reply(status: StatusCode, body: &[u8], sent_reply_id: &str) -> io::Result<Reply> {
    let reply: Reply = serde_json::from_slice(body).map_err(|_| bad_reply("task-reply"))?;
    match (status, &reply) {
        (
            StatusCode::OK,
            Reply::TaskReplied {
                version: 1,
                reply_id,
                ..
            },
        ) if reply_id == sent_reply_id => Ok(reply),
        (StatusCode::NOT_FOUND, Reply::NotFound { version: 1 }) => Err(io::Error::other(
            "coordinator has no such task for this operator",
        )),
        (StatusCode::FORBIDDEN | StatusCode::BAD_REQUEST, _) if refusal(&reply).is_some() => {
            Err(io::Error::other("coordinator refused the reply"))
        }
        (StatusCode::SERVICE_UNAVAILABLE, Reply::Unavailable { version: 1 }) => {
            Err(io::Error::other("coordinator reply is unavailable"))
        }
        _ => Err(bad_reply("task-reply")),
    }
}

fn decode_accept(status: StatusCode, body: &[u8], task_id: &str) -> io::Result<Reply> {
    let reply: Reply = serde_json::from_slice(body).map_err(|_| bad_reply("task-accept"))?;
    match (status, &reply) {
        (
            StatusCode::OK,
            Reply::TaskAccepted {
                version: 1,
                task_id: accepted,
                ..
            },
        ) if accepted == task_id => Ok(reply),
        (StatusCode::NOT_FOUND, Reply::NotFound { version: 1 }) => Err(io::Error::other(
            "coordinator has no such task or review for this operator",
        )),
        (StatusCode::FORBIDDEN | StatusCode::BAD_REQUEST, _) if refusal(&reply).is_some() => {
            Err(io::Error::other("coordinator refused the acceptance"))
        }
        (StatusCode::SERVICE_UNAVAILABLE, Reply::Unavailable { version: 1 }) => {
            Err(io::Error::other("coordinator acceptance is unavailable"))
        }
        _ => Err(bad_reply("task-accept")),
    }
}

async fn post<T: Serialize>(
    client: &Client,
    url: Url,
    body: &T,
) -> io::Result<(StatusCode, Vec<u8>)> {
    // Don't retain the underlying HTTP error, which may contain request context.
    let mut response = client
        .post(url)
        .header(CACHE_CONTROL, "no-store")
        .json(body)
        .send()
        .await
        .map_err(|_| io::Error::other("could not contact the HTTPS coordinator"))?;
    let status = response.status();
    if !matches!(
        status,
        StatusCode::OK
            | StatusCode::NOT_FOUND
            | StatusCode::FORBIDDEN
            | StatusCode::BAD_REQUEST
            | StatusCode::SERVICE_UNAVAILABLE
    ) {
        return Err(bad_reply("coordinator"));
    }
    if response
        .content_length()
        .is_some_and(|len| len > MAX_RESPONSE as u64)
    {
        return Err(bad_reply("coordinator"));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| bad_reply("coordinator"))?
    {
        if chunk.len() > MAX_RESPONSE.saturating_sub(body.len()) {
            return Err(bad_reply("coordinator"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok((status, body))
}

fn client() -> io::Result<Client> {
    Client::builder()
        .https_only(true)
        .redirect(Policy::none())
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(io::Error::other)
}

fn now() -> io::Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|error| io::Error::other(error.to_string()))
}

fn sign_status(
    key: &InstallationKey,
    coordinator: iroh::EndpointId,
    task_id: &str,
) -> io::Result<StatusProof> {
    StatusProof::sign(key.secret_key(), coordinator, task_id, now()?)
        .ok_or_else(|| io::Error::other("invalid operator request"))
}

fn sign(
    key: &InstallationKey,
    coordinator: iroh::EndpointId,
    payload: Payload,
) -> io::Result<ActionProof> {
    ActionProof::sign(key.secret_key(), coordinator, payload, now()?)
        .ok_or_else(|| io::Error::other("invalid operator request"))
}

pub(crate) async fn run(command: RemoteCommand) -> Result<(), Box<dyn Error>> {
    let config = Config::load()?;
    let key =
        InstallationKey::load_existing(&config.data_dir().join("identity.key")).map_err(|_| {
            io::Error::other("could not read the existing Altitude installation identity")
        })?;
    let client = client()?;
    match command {
        RemoteCommand::Status {
            task_id,
            endpoint: origin,
            coordinator,
        } => {
            let url = endpoint(&origin, "/operator/status")?;
            let proof = sign_status(&key, coordinator, &task_id)?;
            let (status, body) = post(&client, url, &proof).await?;
            let reply = decode_status(status, &body, &task_id)?;
            println!("{}", serde_json::to_string(&reply)?);
        }
        RemoteCommand::Task {
            task_id,
            endpoint: origin,
            coordinator,
        } => {
            let url = endpoint(&origin, "/operator/task")?;
            let proof = sign(
                &key,
                coordinator,
                Payload::Task(Task {
                    task_id: task_id.clone(),
                }),
            )?;
            let (status, body) = post(&client, url, &proof).await?;
            let reply = decode_status(status, &body, &task_id)?;
            println!("{}", serde_json::to_string(&reply)?);
        }
        RemoteCommand::Submit {
            endpoint: origin,
            coordinator,
            project,
            intent,
            agent,
            delivery_id,
        } => {
            let url = endpoint(&origin, "/operator/submit")?;
            let proof = sign(
                &key,
                coordinator,
                Payload::Submit(Submit {
                    project,
                    intent,
                    agent,
                    delivery_id,
                }),
            )?;
            let (status, body) = post(&client, url, &proof).await?;
            let reply = decode_submit(status, &body)?;
            println!("{}", serde_json::to_string(&reply)?);
        }
        RemoteCommand::Reply {
            endpoint: origin,
            coordinator,
            task_id,
            thread_id,
            body,
            reply_id,
        } => {
            let url = endpoint(&origin, "/operator/reply")?;
            let proof = sign(
                &key,
                coordinator,
                Payload::Reply(ReplyPayload {
                    task_id,
                    thread_id,
                    reply_id: reply_id.clone(),
                    body,
                }),
            )?;
            let (status, body) = post(&client, url, &proof).await?;
            let reply = decode_reply(status, &body, &reply_id)?;
            println!("{}", serde_json::to_string(&reply)?);
        }
        RemoteCommand::Accept {
            endpoint: origin,
            coordinator,
            task_id,
            thread_id,
        } => {
            let url = endpoint(&origin, "/operator/accept")?;
            let proof = sign(
                &key,
                coordinator,
                Payload::Accept(Accept {
                    task_id: task_id.clone(),
                    thread_id,
                }),
            )?;
            let (status, body) = post(&client, url, &proof).await?;
            let reply = decode_accept(status, &body, &task_id)?;
            println!("{}", serde_json::to_string(&reply)?);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_bare_https_origin_is_accepted() {
        assert_eq!(
            endpoint("https://example.test:444", "/operator/task")
                .unwrap()
                .as_str(),
            "https://example.test:444/operator/task",
        );
        for invalid in [
            "http://example.test",
            "https://user:pass@example.test",
            "https://example.test/?q=1",
            "https://example.test/#other",
            "https://example.test/other",
        ] {
            assert!(endpoint(invalid, "/operator/task").is_err());
        }
    }

    #[test]
    fn enforces_reply_status_version_scope_and_schema() {
        let reply = br#"{"version":1,"status":"task_status","task":{"task_id":"a","execution_status":"paused","pause_reason":"awaiting_operator","thread_id":"t1","thread_kind":"ready_for_review"}}"#;
        assert!(decode_status(StatusCode::OK, reply, "a").is_ok());
        assert!(decode_status(StatusCode::OK, reply, "b").is_err());
        assert!(decode_status(StatusCode::NOT_FOUND, reply, "a").is_err());
        let reply = br#"{"version":1,"status":"not_found"}"#;
        assert!(decode_status(StatusCode::NOT_FOUND, reply, "a").is_ok());
        assert!(decode_status(StatusCode::OK, reply, "a").is_err());
        for malformed in [
            &br#"{"version":1,"status":"not_found","task":"other"}"#[..],
            &br#"{"version":2,"status":"not_found"}"#[..],
            &br#"{"version":1,"status":"not_found","version":1}"#[..],
        ] {
            assert!(decode_status(StatusCode::NOT_FOUND, malformed, "a").is_err());
        }
    }

    #[test]
    fn submission_reply_and_acceptance_answers_keep_their_own_shape() {
        let submitted =
            br#"{"version":1,"status":"task_submitted","task_id":"task-1","created":true}"#;
        assert!(decode_submit(StatusCode::OK, submitted).is_ok());
        assert!(decode_submit(StatusCode::NOT_FOUND, submitted).is_err());
        let refused = br#"{"version":1,"status":"input_refused","reason":"forbidden"}"#;
        assert!(decode_submit(StatusCode::FORBIDDEN, refused).is_err());
        assert!(decode_reply(StatusCode::OK, refused, "reply-1").is_err());
        let replied = br#"{"version":1,"status":"task_replied","reply_id":"reply-1","continuation":"queued"}"#;
        assert!(decode_reply(StatusCode::OK, replied, "reply-1").is_ok());
        // The receipt must name the reply the caller sent, not merely some reply.
        assert!(decode_reply(StatusCode::OK, replied, "reply-2").is_err());
        assert!(decode_submit(StatusCode::OK, replied).is_err());
        let accepted =
            br#"{"version":1,"status":"task_accepted","task_id":"task-1","created":true}"#;
        assert!(decode_accept(StatusCode::OK, accepted, "task-1").is_ok());
        assert!(decode_accept(StatusCode::OK, accepted, "task-2").is_err());
        assert!(decode_reply(StatusCode::OK, accepted, "reply-1").is_err());
        for malformed in [
            &br#"{"version":1,"status":"input_refused","reason":"unknown"}"#[..],
            &br#"{"version":1,"status":"task_replied","reply_id":"","continuation":"queued"}"#[..],
        ] {
            assert!(decode_reply(StatusCode::OK, malformed, "reply-1").is_err());
        }
    }
}
