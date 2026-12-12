use std::{io, time::Duration};

use iroh::{EndpointId, SecretKey};
use reqwest::{Client, Url, redirect::Policy};
use serde::Deserialize;
use tokio::{
    signal::unix::{SignalKind, signal},
    time::{self, MissedTickBehavior},
};
use uuid::Uuid;

use crate::isolation::{IsolationEngine, TestbedIsolation};

use super::super::{
    worker_https::{Operation, ProbeReceipt, Request, signing_bytes, valid_name},
    workers::HEARTBEAT_INTERVAL,
};

const MAX_RESPONSE: usize = 4096;

fn bad_response() -> io::Error {
    io::Error::other("coordinator returned an invalid worker response")
}

#[derive(Deserialize)]
struct Message {
    version: u32,
    status: String,
    id: Option<Uuid>,
    coordinator: Option<EndpointId>,
    #[serde(default)]
    read_only_probe: bool,
    probe_id: Option<Uuid>,
    delivery_id: Option<Uuid>,
    sandbox_id: Option<String>,
    receipt: Option<ProbeReceipt>,
}

fn valid_sandbox_id(id: &str) -> bool {
    valid_name(id)
}

pub(super) fn endpoint(value: &str) -> io::Result<Url> {
    let url = Url::parse(value).map_err(|_| io::Error::other("invalid worker HTTPS endpoint"))?;
    if url.scheme() != "https"
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(io::Error::other(
            "worker endpoint must be an HTTPS URL without user info, a query, or a fragment",
        ));
    }
    Ok(url)
}

struct ClientAdmission<'a> {
    client: Client,
    endpoint: Url,
    worker: &'a str,
    grant: &'a str,
    key: &'a SecretKey,
}

impl ClientAdmission<'_> {
    async fn request(&self, request: &Request) -> io::Result<Message> {
        let mut response = self
            .client
            .post(self.endpoint.clone())
            .bearer_auth(self.grant)
            .json(request)
            .send()
            .await
            .map_err(io::Error::other)?;
        if !response.status().is_success() {
            return Err(io::Error::other(format!(
                "worker request refused ({})",
                response.status()
            )));
        }
        let mut data = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(io::Error::other)? {
            if chunk.len() > MAX_RESPONSE.saturating_sub(data.len()) {
                return Err(bad_response());
            }
            data.extend_from_slice(&chunk);
        }
        let result: Message = serde_json::from_slice(&data).map_err(|_| bad_response())?;
        if result.version != 1 {
            return Err(bad_response());
        }
        Ok(result)
    }

    async fn prove(
        &self,
        operation: Operation,
        receipt: Option<ProbeReceipt>,
    ) -> io::Result<Message> {
        let challenge = self
            .request(&Request::Challenge {
                worker: self.worker.into(),
                operation,
            })
            .await?;
        if challenge.status != "worker_challenge" {
            return Err(bad_response());
        }
        let (Some(id), Some(coordinator)) = (challenge.id, challenge.coordinator) else {
            return Err(bad_response());
        };
        let key = self.key.public();
        let proof = match receipt {
            Some(receipt) => receipt.signing_bytes(id, coordinator, self.worker, key),
            None => signing_bytes(id, coordinator, self.worker, operation, key),
        };
        let signature = self.key.sign(&proof);
        self.request(&Request::Prove {
            worker: self.worker.into(),
            operation,
            id,
            key,
            signature,
            receipt,
        })
        .await
    }

    async fn admit(&self, operation: Operation) -> io::Result<bool> {
        let reply = self.prove(operation, None).await?;
        if reply.status != "worker_admitted" {
            return Err(bad_response());
        }
        Ok(reply.read_only_probe)
    }

    async fn probe(&self, engine: &TestbedIsolation) -> io::Result<()> {
        let reply = self.prove(Operation::ProbePoll, None).await?;
        if reply.status == "worker_probe_idle" {
            return Ok(());
        }
        if reply.status != "worker_probe" {
            return Err(bad_response());
        }
        let (Some(probe_id), Some(delivery_id), Some(sandbox)) =
            (reply.probe_id, reply.delivery_id, reply.sandbox_id)
        else {
            return Err(bad_response());
        };
        if probe_id.is_nil() || delivery_id.is_nil() || !valid_sandbox_id(&sandbox) {
            return Err(bad_response());
        }
        let receipt = ProbeReceipt {
            probe_id,
            delivery_id,
            present: engine.has_sandbox(sandbox).await,
        };
        // A dropped reply does not tell us whether the result was recorded.
        // Retry with a fresh challenge and the exact same delivery receipt.
        for _ in 0..2 {
            let attempt = time::timeout(
                Duration::from_secs(3),
                self.prove(Operation::ProbeFinish, Some(receipt)),
            )
            .await;
            if let Ok(Ok(reply)) = attempt
                && reply.status == "worker_probe_recorded"
                && reply.receipt == Some(receipt)
            {
                return Ok(());
            }
        }
        Err(io::Error::other(
            "coordinator did not acknowledge the worker probe",
        ))
    }
}

pub(super) async fn run(
    endpoint: Url,
    worker: &str,
    grant: &str,
    key: &SecretKey,
    engine: TestbedIsolation,
) -> io::Result<()> {
    if !valid_name(worker) || grant.len() != 64 || blake3::Hash::from_hex(grant).is_err() {
        return Err(io::Error::other("invalid HTTPS worker name or grant"));
    }
    let client = Client::builder()
        .https_only(true)
        .redirect(Policy::none())
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(io::Error::other)?;
    let admission = ClientAdmission {
        client,
        endpoint,
        worker,
        grant,
        key,
    };
    let mut term = signal(SignalKind::terminate())?;
    let mut interval = time::interval(HEARTBEAT_INTERVAL);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut registered = false;
    tracing::info!("HTTPS worker started; general task dispatch is not enabled");
    loop {
        tokio::select! {
            _ = term.recv() => return Ok(()),
            _ = interval.tick() => {}
        }
        let operation = if registered {
            Operation::Heartbeat
        } else {
            Operation::Register
        };
        let result = tokio::select! {
            _ = term.recv() => return Ok(()),
            result = admission.admit(operation) => result,
        };
        match result {
            Ok(read_only_probe) => {
                if !registered {
                    tracing::info!("HTTPS worker enrolled");
                }
                registered = true;
                if read_only_probe {
                    let result = tokio::select! {
                        _ = term.recv() => return Ok(()),
                        result = time::timeout(Duration::from_secs(8), admission.probe(&engine)) => result,
                    };
                    match result {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => tracing::warn!(%error, "HTTPS worker probe failed"),
                        Err(_) => tracing::warn!("HTTPS worker probe timed out"),
                    }
                }
            }
            Err(error) => {
                tracing::warn!(%error, "HTTPS worker admission failed; retrying");
                registered = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{endpoint, valid_sandbox_id};

    #[test]
    fn sandbox_probe_accepts_only_one_safe_path_component() {
        assert!(valid_sandbox_id("task_a-01"));
        for bad in [
            "",
            ".",
            "..",
            "a/b",
            "/absolute",
            "a%2fb",
            "a b",
            "a\\b",
            "é",
        ] {
            assert!(!valid_sandbox_id(bad), "{bad}");
        }
    }

    #[test]
    fn outbound_endpoint_does_not_accept_credentials_or_a_plaintext_url() {
        assert!(endpoint("https://worker.example/altitude/worker").is_ok());
        assert!(endpoint("http://worker.example/altitude/worker").is_err());
        assert!(endpoint("https://token@worker.example").is_err());
        assert!(endpoint("https://worker.example/?token=one").is_err());
        assert!(endpoint("https://worker.example/#fragment").is_err());
    }
}
