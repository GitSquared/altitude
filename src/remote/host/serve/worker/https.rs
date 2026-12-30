use std::{
    fs as std_fs, io,
    os::unix::{fs::PermissionsExt, net::UnixListener},
    path::{Component, Path, PathBuf},
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use async_compression::{Level, tokio::write::ZstdEncoder, zstd::CParameter};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use iroh::{EndpointId, SecretKey};
use md5::Md5;
use reqwest::{Client, Url, redirect::Policy};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tempfile::{Builder as TempBuilder, NamedTempFile};
use tokio::{
    fs::{self, File},
    io::{AsyncReadExt, AsyncWrite, AsyncWriteExt, copy},
    signal::unix::{SignalKind, signal},
    time::{self, MissedTickBehavior},
};
use uuid::Uuid;

use crate::{
    config::Config,
    credentials::{freshness, profile_recipe, renewal},
    instance,
    isolation::{
        self, IsolationEngine, ProfileRecipe, TestbedIsolation, capacity::available_bytes,
        private_directory,
    },
    task::{
        Delivery, TaskDraft, TaskExecutionStatus, TaskHistoryEvent, TaskState,
        checkpoint::{
            CHECKPOINT_ZSTD_WINDOW_LOG, CapsuleCodec, CheckpointTransfer, ChecksumAlgorithm,
            ProviderChecksum, TransferDirection, TransferMethod, decompress_checkpoint,
            ensure_disk_space,
        },
        store::{WorkerOutput, WorkerQuestion},
    },
};

use super::super::{
    once,
    run::wait_until_ready,
    settings::ServeSettings,
    worker_https::{Operation, ProbeReceipt, ProfileSubject, Request, signing_bytes, valid_name},
    worker_turn::{
        CheckpointCompression, CheckpointHandle, Completion, Decision, MAX_FINISH_ENVELOPE_BYTES,
        Offer, OutOfBandCapsule, ProfileDelivery, TransferClaim, decode_capsule, encode_capsule,
    },
    workers::HEARTBEAT_INTERVAL,
};

const MAX_RESPONSE: usize = 4096;
const MAX_PROFILE_RESPONSE: usize = 64 * 1024;

fn bad_response() -> io::Error {
    io::Error::other("coordinator returned an invalid worker response")
}

#[derive(Deserialize)]
struct Message {
    version: u32,
    status: String,
    turn: Option<String>,
    offer: Option<Offer>,
    id: Option<Uuid>,
    coordinator: Option<EndpointId>,
    #[serde(default)]
    probe_pending: bool,
    probe_id: Option<Uuid>,
    delivery_id: Option<Uuid>,
    sandbox_id: Option<String>,
    receipt: Option<ProbeReceipt>,
    capsule_base64: Option<String>,
    #[serde(default)]
    capsule_zstd: bool,
    digest: Option<String>,
    length: Option<u64>,
    transfer: Option<CheckpointTransfer>,
    profile: Option<ProfileDelivery>,
}

fn valid_sandbox_id(id: &str) -> bool {
    valid_name(id)
}

pub(in crate::remote::host::serve) fn endpoint(value: &str) -> io::Result<Url> {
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
    // Checkpoint bytes never pass through the admission client: they stream
    // straight to the store the coordinator scoped a capability for.
    transfer_client: Client,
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
        let limit = match request {
            Request::Prove {
                operation: Operation::Register,
                ..
            } => 160 * 1024,
            Request::Prove {
                operation: Operation::Checkpoint,
                ..
            } => MAX_FINISH_ENVELOPE_BYTES,
            Request::Profile { .. } => MAX_PROFILE_RESPONSE,
            _ => MAX_RESPONSE,
        };
        let mut data = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(io::Error::other)? {
            if chunk.len() > limit.saturating_sub(data.len()) {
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

    async fn admit(&self, operation: Operation) -> io::Result<Message> {
        let reply = self.prove(operation, None).await?;
        if reply.status != "worker_admitted" {
            return Err(bad_response());
        }
        Ok(reply)
    }

    async fn checkpoint(&self) -> io::Result<Message> {
        let reply = self.prove(Operation::Checkpoint, None).await?;
        if reply.status != "worker_checkpoint" {
            return Err(bad_response());
        }
        Ok(reply)
    }

    async fn profile(&self, offer: &Offer) -> io::Result<Option<ProfileDelivery>> {
        let subject = ProfileSubject {
            task: offer.task.clone(),
            turn: offer.turn.clone(),
        };
        let challenge = self
            .request(&Request::Challenge {
                worker: self.worker.into(),
                operation: Operation::Profile,
            })
            .await?;
        let (Some(id), Some(coordinator)) = (challenge.id, challenge.coordinator) else {
            return Err(bad_response());
        };
        if challenge.status != "worker_challenge" || id.is_nil() {
            return Err(bad_response());
        }
        let key = self.key.public();
        let signature = self
            .key
            .sign(&subject.signing_bytes(id, coordinator, self.worker, key));
        let reply = self
            .request(&Request::Profile {
                worker: self.worker.into(),
                id,
                key,
                signature,
                subject,
            })
            .await?;
        match reply.status.as_str() {
            "worker_profile" => reply.profile.ok_or_else(bad_response).map(Some),
            "worker_profile_absent" if reply.profile.is_none() => Ok(None),
            _ => Err(bad_response()),
        }
    }

    /// Ask the coordinator for a single-object capability for this turn's
    /// checkpoint. `Ok(None)` means the configured store has no out-of-band
    /// transport and the caller must fall back to the inline bounded path.
    async fn transfer(&self, claim: TransferClaim) -> io::Result<Option<CheckpointTransfer>> {
        let operation = claim.operation();
        let challenge = self
            .request(&Request::Challenge {
                worker: self.worker.into(),
                operation,
            })
            .await?;
        let (Some(id), Some(coordinator)) = (challenge.id, challenge.coordinator) else {
            return Err(bad_response());
        };
        if challenge.status != "worker_challenge" || id.is_nil() {
            return Err(bad_response());
        }
        let key = self.key.public();
        let signature = self
            .key
            .sign(&claim.signing_bytes(id, coordinator, self.worker, key)?);
        let reply = self
            .request(&Request::Transfer {
                worker: self.worker.into(),
                id,
                key,
                signature,
                claim,
            })
            .await?;
        match reply.status.as_str() {
            "worker_transfer" => reply.transfer.ok_or_else(bad_response).map(Some),
            "worker_refused" => Ok(None),
            _ => Err(bad_response()),
        }
    }

    async fn finish(&self, completion: &Completion, turn: &str) -> io::Result<()> {
        let challenge = self
            .request(&Request::Challenge {
                worker: self.worker.into(),
                operation: Operation::Finish,
            })
            .await?;
        let (Some(id), Some(audience)) = (challenge.id, challenge.coordinator) else {
            return Err(bad_response());
        };
        if challenge.status != "worker_challenge" || id.is_nil() {
            return Err(bad_response());
        }
        let key = self.key.public();
        let signature = self
            .key
            .sign(&completion.signing_bytes(id, audience, self.worker, key)?);
        let reply = self
            .request(&Request::Finish {
                worker: self.worker.into(),
                id,
                key,
                signature,
                completion: Box::new(completion.clone()),
            })
            .await?;
        if reply.status != "worker_recorded" || reply.turn.as_deref() != Some(turn) {
            return Err(bad_response());
        }
        Ok(())
    }

    async fn confirm_decision(&self, offer: &Offer, accept: bool) -> io::Result<()> {
        for _ in 0..2 {
            if self.decide(offer, accept).await.is_ok() {
                return Ok(());
            }
            time::sleep(Duration::from_secs(1)).await;
        }
        self.decide(offer, accept).await
    }

    async fn decide(&self, offer: &Offer, accept: bool) -> io::Result<()> {
        let decision = Decision {
            task: offer.task.clone(),
            turn: offer.turn.clone(),
            revision: offer.revision,
            accept,
        };
        let challenge = self
            .request(&Request::Challenge {
                worker: self.worker.into(),
                operation: decision.operation(),
            })
            .await?;
        let (Some(id), Some(audience)) = (challenge.id, challenge.coordinator) else {
            return Err(bad_response());
        };
        if challenge.status != "worker_challenge" || id.is_nil() {
            return Err(bad_response());
        }
        let key = self.key.public();
        let signature = self
            .key
            .sign(&decision.signing_bytes(id, audience, self.worker, key)?);
        let reply = self
            .request(&Request::Decide {
                worker: self.worker.into(),
                id,
                key,
                signature,
                decision,
            })
            .await?;
        let status = if accept {
            "worker_turn_started"
        } else {
            "worker_turn_declined"
        };
        if reply.status != status || reply.turn.as_deref() != Some(&offer.turn) {
            return Err(bad_response());
        }
        Ok(())
    }

    async fn execute(&self, base: &Config, offer: &Offer) -> io::Result<()> {
        if !offer.valid_for(self.worker)
            || !valid_name(&offer.turn)
            || !self.worker.starts_with("https-")
        {
            return Err(bad_response());
        }
        let job = run_turn(self, base, offer);
        tokio::pin!(job);
        let mut interval = time::interval(HEARTBEAT_INTERVAL);
        interval.tick().await;
        let completion = loop {
            tokio::select! {
                result=&mut job=>break result?,
                _=interval.tick()=>{
                    if self.admit(Operation::Heartbeat).await.is_err(){
                        tracing::warn!("the worker's heartbeat was not acknowledged");
                    }
                }
            }
        };
        for _ in 0..3 {
            if self.finish(&completion, &offer.turn).await.is_ok() {
                tracing::info!(task=%offer.task,"HTTPS turn recorded");
                return Ok(());
            }
            time::sleep(Duration::from_secs(1)).await;
        }
        Err(io::Error::other(
            "the result was not acknowledged; the worker retained its checkpoint",
        ))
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
    base: &Config,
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
    let transfer_client = Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(60 * 60))
        .build()
        .map_err(io::Error::other)?;
    let admission = ClientAdmission {
        client,
        transfer_client,
        endpoint,
        worker,
        grant,
        key,
    };
    let mut term = signal(SignalKind::terminate())?;
    let mut interval = time::interval(HEARTBEAT_INTERVAL);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut registered = false;
    tracing::info!("HTTPS worker started");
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
            Ok(reply) => {
                if !registered {
                    tracing::info!("HTTPS worker enrolled");
                }
                registered = true;
                if let Some(offer) = reply.offer {
                    return admission.execute(base, &offer).await;
                }
                if reply.probe_pending {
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

pub(super) async fn capsule_digest(
    path: &Path,
    algorithm: ChecksumAlgorithm,
) -> io::Result<(u64, String, String)> {
    let mut file = File::open(path).await?;
    let mut blake3 = blake3::Hasher::new();
    let mut sha256 = Sha256::new();
    let mut md5 = Md5::new();
    let mut buffer = vec![0u8; 1 << 20];
    let mut length = 0u64;
    loop {
        let read = file.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        length += read as u64;
        blake3.update(&buffer[..read]);
        match algorithm {
            ChecksumAlgorithm::Sha256 => sha256.update(&buffer[..read]),
            ChecksumAlgorithm::Md5 => md5.update(&buffer[..read]),
        }
    }
    let checksum = match algorithm {
        ChecksumAlgorithm::Sha256 => STANDARD.encode(sha256.finalize()),
        ChecksumAlgorithm::Md5 => STANDARD.encode(md5.finalize()),
    };
    Ok((length, blake3.finalize().to_hex().to_string(), checksum))
}

/// A reqwest error keeps the capability URL it was sent to, which is a
/// short-lived bearer secret. Never let it reach a log or a stored error.
fn transfer_error(error: reqwest::Error) -> io::Error {
    io::Error::other(error.without_url())
}

/// Removes a half-written checkpoint unless the download is disarmed at the end,
/// so a stream, IO or integrity failure never leaves a partial a later resume
/// could stage or journal.
struct PartialDownload {
    path: PathBuf,
    keep: bool,
}

impl PartialDownload {
    fn new(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
            keep: false,
        }
    }

    fn keep(&mut self) {
        self.keep = true;
    }
}

impl Drop for PartialDownload {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std_fs::remove_file(&self.path);
        }
    }
}

pub(super) async fn upload_transfer(
    client: &Client,
    transfer: &CheckpointTransfer,
    path: &Path,
) -> io::Result<()> {
    if transfer.method != TransferMethod::Put {
        return Err(bad_response());
    }
    let file = File::open(path).await?;
    let length = file.metadata().await?.len();
    if length != transfer.length {
        return Err(io::Error::other(
            "the checkpoint changed before it was uploaded",
        ));
    }
    let mut request = client.request(reqwest::Method::PUT, &transfer.url);
    for (name, value) in &transfer.headers {
        request = request.header(name, value);
    }
    // The signed capability may already bind the exact content length; sending a
    // second Content-Length would be a duplicate header, so it is added only
    // when the capability does not carry one.
    if !transfer
        .headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-length"))
    {
        request = request.header("content-length", length);
    }
    let response = request
        .body(reqwest::Body::from(file))
        .send()
        .await
        .map_err(transfer_error)?;
    let status = response.status();
    // A replay against an object that is already there is not a failure: the
    // coordinator still validates the committed bytes, and the key is derived
    // from the checkpoint's identity, so an existing object is the same one.
    if status == reqwest::StatusCode::PRECONDITION_FAILED {
        return Ok(());
    }
    if !status.is_success() {
        return Err(io::Error::other(format!(
            "the checkpoint store refused the upload with {status}"
        )));
    }
    Ok(())
}

pub(super) async fn download_transfer(
    client: &Client,
    transfer: &CheckpointTransfer,
    destination: &Path,
    expected_digest: Option<&str>,
) -> io::Result<()> {
    if transfer.method != TransferMethod::Get {
        return Err(bad_response());
    }
    let mut response = client
        .get(&transfer.url)
        .send()
        .await
        .map_err(transfer_error)?;
    let status = response.status();
    if !status.is_success() {
        return Err(io::Error::other(format!(
            "the checkpoint store refused the download with {status}"
        )));
    }
    // A digest the caller names must be a well-formed BLAKE3 identity; a restore
    // that cannot verify the bytes end to end fails before it writes anything.
    if let Some(expected) = expected_digest
        && blake3::Hash::from_hex(expected).is_err()
    {
        return Err(io::Error::other(
            "the expected checkpoint digest is not a valid BLAKE3 identity",
        ));
    }
    let mut partial = PartialDownload::new(destination);
    let mut file = File::create(destination).await?;
    let mut sha256 = Sha256::new();
    let mut md5 = Md5::new();
    let mut blake3 = blake3::Hasher::new();
    let mut length = 0u64;
    let mut overlong = false;
    while let Some(chunk) = response.chunk().await.map_err(transfer_error)? {
        length += chunk.len() as u64;
        if length > transfer.length {
            overlong = true;
            break;
        }
        match transfer.algorithm {
            ChecksumAlgorithm::Sha256 => sha256.update(&chunk),
            ChecksumAlgorithm::Md5 => md5.update(&chunk),
        }
        blake3.update(&chunk);
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    drop(file);
    let checksum = match transfer.algorithm {
        ChecksumAlgorithm::Sha256 => STANDARD.encode(sha256.finalize()),
        ChecksumAlgorithm::Md5 => STANDARD.encode(md5.finalize()),
    };
    let digest = blake3.finalize().to_hex().to_string();
    let matches = !overlong
        && length == transfer.length
        && checksum == transfer.checksum
        && expected_digest.is_none_or(|expected| expected == digest);
    if !matches {
        return Err(io::Error::other(
            "the restored checkpoint did not match its grant",
        ));
    }
    partial.keep();
    Ok(())
}

const CHECKPOINT_COMPRESSION_SAMPLE_BYTES: u64 = 1 << 20;

fn shrinks_enough(compressed: u64, expanded: u64) -> bool {
    compressed.saturating_mul(8) <= expanded.saturating_mul(7)
}

struct BoundedFileWriter {
    file: File,
    written: u64,
    limit: u64,
}

impl AsyncWrite for BoundedFileWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.written.saturating_add(buf.len() as u64) > this.limit {
            return Poll::Ready(Err(io::Error::other(
                "the checkpoint did not compress enough",
            )));
        }
        let result = Pin::new(&mut this.file).poll_write(cx, buf);
        if let Poll::Ready(Ok(written)) = &result {
            this.written += *written as u64;
        }
        result
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().file).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().file).poll_shutdown(cx)
    }
}

async fn compressible_sample(path: &Path) -> io::Result<bool> {
    let mut file = File::open(path).await?;
    let mut sample = vec![0u8; CHECKPOINT_COMPRESSION_SAMPLE_BYTES as usize];
    let mut filled = 0usize;
    while filled < sample.len() {
        let read = file.read(&mut sample[filled..]).await?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    if filled == 0 {
        return Ok(false);
    }
    sample.truncate(filled);
    let mut encoder = ZstdEncoder::with_quality_and_params(
        Vec::new(),
        Level::Fastest,
        &[
            CParameter::window_log(CHECKPOINT_ZSTD_WINDOW_LOG),
            CParameter::checksum_flag(true),
        ],
    );
    encoder.write_all(&sample).await?;
    encoder.shutdown().await?;
    let compressed = encoder.into_inner();
    Ok(shrinks_enough(compressed.len() as u64, filled as u64))
}

async fn compress_checkpoint_if_beneficial(
    source: &Path,
    max_bytes: u64,
) -> io::Result<Option<NamedTempFile>> {
    let raw_len = fs::metadata(source).await?.len();
    if raw_len == 0 || raw_len > max_bytes {
        return Ok(None);
    }
    let Some(parent) = source.parent() else {
        return Ok(None);
    };
    if !available_bytes(parent).is_some_and(|available| available >= raw_len) {
        return Ok(None);
    }
    if !compressible_sample(source).await.unwrap_or(false) {
        return Ok(None);
    }
    let limit = raw_len - raw_len / 8;
    let Ok(temp) = TempBuilder::new()
        .prefix("checkpoint-zstd-")
        .tempfile_in(parent)
    else {
        return Ok(None);
    };
    let Ok(file) = File::create(temp.path()).await else {
        return Ok(None);
    };
    let mut encoder = ZstdEncoder::with_quality_and_params(
        BoundedFileWriter {
            file,
            written: 0,
            limit,
        },
        Level::Fastest,
        &[
            CParameter::window_log(CHECKPOINT_ZSTD_WINDOW_LOG),
            CParameter::checksum_flag(true),
        ],
    );
    let Ok(mut input) = File::open(source).await else {
        return Ok(None);
    };
    if copy(&mut input, &mut encoder).await.is_err() || encoder.shutdown().await.is_err() {
        return Ok(None);
    }
    let compressed_len = encoder.into_inner().written;
    if compressed_len == 0 || !shrinks_enough(compressed_len, raw_len) {
        return Ok(None);
    }
    Ok(Some(temp))
}

pub(super) struct PreparedUpload {
    pub path: PathBuf,
    pub length: u64,
    pub blake3: String,
    pub checksum: String,
    pub codec: CapsuleCodec,
    pub expanded_length: Option<u64>,
    _staged: Option<NamedTempFile>,
}

/// Produce the bytes to upload and their identity: a bounded streaming zstd
/// level-1 copy when compression is offered and actually saves enough, or the
/// raw archive otherwise. The digest and provider checksum always cover the
/// bytes that are stored.
pub(super) async fn prepare_out_of_band_upload(
    source: &Path,
    algorithm: ChecksumAlgorithm,
    compression: Option<CheckpointCompression>,
) -> io::Result<PreparedUpload> {
    let mut staged = None;
    let mut codec = CapsuleCodec::Raw;
    let mut expanded_length = None;
    if let Some(compression) = compression
        && compression.encode
        && let Some(temp) = compress_checkpoint_if_beneficial(source, compression.max_bytes).await?
    {
        expanded_length = Some(fs::metadata(source).await?.len());
        codec = CapsuleCodec::Zstd;
        staged = Some(temp);
    }
    let upload_path = staged
        .as_ref()
        .map(|temp| temp.path().to_owned())
        .unwrap_or_else(|| source.to_owned());
    let (length, blake3, checksum) = capsule_digest(&upload_path, algorithm).await?;
    Ok(PreparedUpload {
        path: upload_path,
        length,
        blake3,
        checksum,
        codec,
        expanded_length,
        _staged: staged,
    })
}

async fn run_turn(
    admission: &ClientAdmission<'_>,
    base: &Config,
    offer: &Offer,
) -> io::Result<Completion> {
    let config = turn_config(base, &offer.turn);
    if offer.revision.is_none() && !config.database_path().try_exists()? {
        return Err(io::Error::other(
            "this worker lost its turn journal; refusing to run the task twice",
        ));
    }
    let _instance = instance::Instance::claim(&config.database_path()).map_err(io::Error::other)?;
    let prepared = async {
        apply_assigned_profile(admission, base, offer).await?;
        prepare_turn(base, &config, offer).await
    }
    .await;
    let (state, task_id) = match prepared {
        Ok(prepared) => prepared,
        Err(error) if offer.revision.is_some() => {
            admission.confirm_decision(offer, false).await?;
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    // A continuation restores the coordinator's checkpoint into this fresh worker before
    // it accepts, so a checkpoint that cannot be fetched or verified is a decline rather
    // than a turn that starts from an empty workspace. The restore happens only while the
    // turn is unlaunched: a redelivery of an already-accepted turn returns the journal's
    // existing output instead of restaging the input over it.
    if !local_launch_claimed(&state, &task_id).await? {
        if let Some(handle) = &offer.checkpoint
            && let Err(error) =
                restore_checkpoint(admission, &config, &state, &task_id, offer, handle).await
        {
            if offer.revision.is_some() {
                admission.confirm_decision(offer, false).await?;
            }
            return Err(error);
        }
        let engine = TestbedIsolation::new(&config).into_worker_host();
        let ready = async {
            preflight_channel(&config)?;
            let mut prepared = isolation::prepare(engine.clone());
            wait_until_ready(&mut prepared)
                .await
                .map_err(io::Error::other)
        }
        .await;
        if let Err(error) = ready {
            if offer.revision.is_some() {
                admission.confirm_decision(offer, false).await?;
            }
            return Err(error);
        }
        admission.confirm_decision(offer, true).await?;
        // Once the runner records StartClaimed in this locked journal, even
        // interrupted preparation may have external effects. Only a complete
        // existing result is eligible for delivery after that boundary.
        once::work_prepared(&config, &ServeSettings::default(), state.clone(), engine)
            .await
            .map_err(|e| io::Error::other(e.to_string()))?
            .finish()
            .map_err(|e| io::Error::other(e.to_string()))?;
    }
    let task = state
        .get(&task_id)
        .await
        .map_err(io::Error::other)?
        .ok_or_else(bad_response)?;
    if !task.facts.has_capsule
        || task.facts.has_sandbox
        || !matches!(
            task.facts.execution_status,
            TaskExecutionStatus::Pending | TaskExecutionStatus::Paused
        )
    {
        return Err(io::Error::other(
            "the worker turn has no completed portable checkpoint",
        ));
    }
    let mut output = WorkerOutput {
        model: task.facts.model,
        usage: task.facts.usage,
        questions: Vec::new(),
    };
    for thread in state.threads(&task.id).await.map_err(io::Error::other)? {
        if !thread.resolved {
            if thread.proposal.is_some() || thread.messages.len() != 1 {
                return Err(io::Error::other(
                    "this thread cannot be delivered by the worker",
                ));
            }
            output.questions.push(WorkerQuestion {
                kind: thread.kind,
                title: thread.title,
                body: thread.messages[0].body.clone(),
            });
        }
    }
    if (task.facts.execution_status == TaskExecutionStatus::Paused) == output.questions.is_empty() {
        return Err(io::Error::other("the turn has an unsupported outcome"));
    }
    let path = Path::new(
        task.facts
            .capsule_path
            .as_deref()
            .ok_or_else(bad_response)?,
    );
    if path.parent() != Some(config.capsules_dir().as_path()) {
        return Err(bad_response());
    }
    let output_digest = blake3::hash(&serde_json::to_vec(&output)?)
        .to_hex()
        .to_string();
    // The coordinator names the provider checksum its store enforces; an absent
    // algorithm is SHA-256, the pre-GCS protocol. The attempt is always made,
    // exactly as before, and falls back to the bounded inline path when the
    // coordinator refuses.
    let algorithm = offer
        .transfer_algorithm
        .unwrap_or(ChecksumAlgorithm::Sha256);
    let prepared = prepare_out_of_band_upload(path, algorithm, offer.compression).await?;
    let (length, digest, checksum) = (
        prepared.length,
        prepared.blake3.clone(),
        prepared.checksum.clone(),
    );
    if let Some(transfer) = admission
        .transfer(TransferClaim {
            task: offer.task.clone(),
            turn: offer.turn.clone(),
            direction: TransferDirection::Upload,
            length,
            checksum: checksum.clone(),
            algorithm,
            digest: Some(digest.clone()),
            output_digest: Some(output_digest.clone()),
        })
        .await?
    {
        if transfer.length != length
            || transfer.checksum != checksum
            || transfer.algorithm != algorithm
        {
            return Err(bad_response());
        }
        upload_transfer(&admission.transfer_client, &transfer, &prepared.path).await?;
        let (sha256, md5) = match algorithm {
            ChecksumAlgorithm::Sha256 => (Some(checksum), None),
            ChecksumAlgorithm::Md5 => (None, Some(checksum)),
        };
        return Ok(Completion {
            task: offer.task.clone(),
            output,
            capsule_base64: String::new(),
            capsule_zstd: false,
            capsule_out_of_band: Some(OutOfBandCapsule {
                length,
                blake3: digest,
                sha256,
                md5,
                codec: prepared.codec,
                expanded_length: prepared.expanded_length,
                output_digest,
            }),
        });
    }
    let (capsule_base64, capsule_zstd) = encode_capsule(File::open(path).await?).await?;
    Ok(Completion {
        task: offer.task.clone(),
        output,
        capsule_base64,
        capsule_zstd,
        capsule_out_of_band: None,
    })
}

async fn apply_assigned_profile(
    admission: &ClientAdmission<'_>,
    base: &Config,
    offer: &Offer,
) -> io::Result<()> {
    let settings = base
        .settings_if_written()
        .ok_or_else(|| io::Error::other("missing worker project settings"))?;
    let Some(project) = settings.project(&offer.project) else {
        return Err(io::Error::other(
            "the assigned project is not installed on this worker",
        ));
    };
    if project.agent.or_else(|| settings.agent()) != Some(offer.agent) {
        return Err(io::Error::other(
            "the assigned agent is not configured for this project",
        ));
    }
    let profile = project
        .agent_credential
        .clone()
        .unwrap_or_else(|| offer.agent.profile().to_owned());
    let recipe = profile_recipe(&profile, &crate::agent_engines())
        .map_err(|error| io::Error::other(error.to_string()))?;
    // Profiles without an access-only rendering (and deployment-managed
    // credentials such as environment keys) are not fetched or touched.
    if recipe.sign_in_without_renewal.is_none() || recipe.sign_in_file.is_none() {
        return Ok(());
    }
    let Some(delivery) = admission.profile(offer).await? else {
        return Ok(());
    };
    write_profile_delivery(base, &recipe, &delivery).await?;
    tracing::info!(
        profile = %recipe.profile,
        turn = %offer.turn,
        "received the coordinator's access-only credential profile"
    );
    Ok(())
}

async fn write_profile_delivery(
    base: &Config,
    recipe: &ProfileRecipe,
    delivery: &ProfileDelivery,
) -> io::Result<()> {
    if delivery.profile != recipe.profile || delivery.files.len() != 1 {
        return Err(bad_response());
    }
    let file = &delivery.files[0];
    let Some(expected) = recipe.sign_in_file else {
        return Err(bad_response());
    };
    if file.path != expected
        || Path::new(&file.path)
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(bad_response());
    }
    let decoded = STANDARD
        .decode(&file.contents)
        .map_err(|_| bad_response())?;
    if decoded.is_empty() || decoded.len() > renewal::MAX_ACCESS_ONLY_BYTES {
        return Err(bad_response());
    }
    let contents = String::from_utf8(decoded).map_err(|_| bad_response())?;
    // Defense in depth: the received file must already be the access-only
    // rendering and still carry a live deadline.
    let Some(rewrite) = recipe.sign_in_without_renewal else {
        return Err(bad_response());
    };
    if rewrite(&contents).is_none_or(|rewritten| rewritten != contents) {
        return Err(io::Error::other(
            "the delivered credential profile was not access-only",
        ));
    }
    let Some(deadline) = recipe.read_sign_in_expiry.and_then(|read| read(&contents)) else {
        return Err(io::Error::other(
            "the delivered credential profile has no readable deadline",
        ));
    };
    if deadline <= freshness::now_ms() {
        return Err(io::Error::other(
            "the delivered credential profile has expired",
        ));
    }
    let root = base.profile_dir(&recipe.profile);
    private_directory(&root).map_err(|error| io::Error::other(error.to_string()))?;
    let target = root.join(expected);
    if !target.starts_with(&root) {
        return Err(bad_response());
    }
    if let Some(parent) = target.parent()
        && parent != root
    {
        private_directory(parent).map_err(|error| io::Error::other(error.to_string()))?;
    }
    let arriving = target.with_file_name(format!(
        ".{}.arriving-{}",
        target.file_name().unwrap_or_default().to_string_lossy(),
        Uuid::new_v4()
    ));
    let result = async {
        fs::write(&arriving, contents.as_bytes()).await?;
        fs::set_permissions(&arriving, std_fs::Permissions::from_mode(0o600)).await?;
        fs::rename(&arriving, &target).await?;
        Ok::<(), io::Error>(())
    }
    .await;
    if result.is_err() {
        let _ = fs::remove_file(&arriving).await;
    }
    result
}

fn turn_config(base: &Config, turn: &str) -> Config {
    base.clone()
        .with_data_dir_keeping_profiles(base.data_dir().join("turns").join(turn))
}

async fn prepare_turn(
    base: &Config,
    config: &Config,
    offer: &Offer,
) -> io::Result<(TaskState, String)> {
    let settings = base
        .settings_if_written()
        .ok_or_else(|| io::Error::other("missing worker project settings"))?;
    let project = settings
        .project(&offer.project)
        .cloned()
        .ok_or_else(|| io::Error::other("the assigned project is not installed on this worker"))?;
    if project.agent.or_else(|| settings.agent()) != Some(offer.agent) {
        return Err(io::Error::other(
            "the assigned agent is not configured for this project",
        ));
    }
    let state = TaskState::open(config, None)
        .await
        .map_err(|e| io::Error::other(e.to_string()))?;
    let receipt = state
        .admit(
            TaskDraft {
                intent: offer.intent.clone(),
                project,
                operator_id: offer.operator.clone(),
                operator_label: offer.operator.clone(),
                host: config.identity()?.label,
                agent_kind: Some(offer.agent),
                agent_conversation_id: Some(offer.conversation.clone()),
            },
            &Delivery {
                id: offer.turn.clone(),
            },
        )
        .await
        .map_err(io::Error::other)?;
    if receipt.created && offer.revision.is_none() {
        return Err(io::Error::other(
            "the original turn is missing from this journal; refusing a second launch",
        ));
    }
    Ok((state, receipt.task_id))
}

async fn restore_checkpoint(
    admission: &ClientAdmission<'_>,
    config: &Config,
    state: &TaskState,
    task_id: &str,
    offer: &Offer,
    handle: &CheckpointHandle,
) -> io::Result<()> {
    // A retry after a staging that did not reach the launch must not fetch or append a
    // second time: the journal already names the checkpoint it restored. The turn's
    // instance lock serializes the deliveries that could race here.
    if checkpoint_staged(state, task_id).await? {
        return Ok(());
    }
    let directory = config.capsules_dir();
    fs::create_dir_all(&directory).await?;
    let path = directory.join(format!("resume-{}.capsule", Uuid::new_v4()));
    if handle.out_of_band {
        // Exactly one provider checksum is set on an out-of-band handle; the
        // capability is bound to it and to the algorithm that produced it.
        let Some(provider) =
            ProviderChecksum::from_fields(handle.sha256.as_deref(), handle.md5.as_deref())
        else {
            return Err(bad_response());
        };
        let Some(transfer) = admission
            .transfer(TransferClaim {
                task: offer.task.clone(),
                turn: offer.turn.clone(),
                direction: TransferDirection::Download,
                length: handle.length,
                checksum: provider.value.clone(),
                algorithm: provider.algorithm,
                digest: None,
                output_digest: None,
            })
            .await?
        else {
            return Err(io::Error::other(
                "the coordinator no longer offers this checkpoint out of band",
            ));
        };
        restore_out_of_band(
            &admission.transfer_client,
            &transfer,
            handle,
            &path,
            offer.compression.map(|compression| compression.max_bytes),
        )
        .await?;
    } else {
        let reply = admission.checkpoint().await?;
        let (Some(encoded), Some(digest), Some(length)) =
            (reply.capsule_base64, reply.digest, reply.length)
        else {
            return Err(bad_response());
        };
        let Some(data) = decode_capsule(&encoded, reply.capsule_zstd).await else {
            return Err(bad_response());
        };
        if data.len() as u64 != length
            || digest != handle.digest
            || length != handle.length
            || blake3::hash(&data).to_hex().to_string() != digest
        {
            return Err(bad_response());
        }
        fs::write(&path, &data).await?;
    }
    let mut events = vec![TaskHistoryEvent::CapsuleSaved {
        has_sandbox: false,
        has_capsule: true,
        capsule_path: path.to_string_lossy().into_owned(),
    }];
    if let Some(opening) = offer.opening.as_ref() {
        events.push(TaskHistoryEvent::ExecutionQueued {
            execution_status: TaskExecutionStatus::Pending,
            opening: Some(opening.clone()),
        });
    }
    state
        .append_events(task_id, &events)
        .await
        .map_err(|error| io::Error::other(error.to_string()))?;
    Ok(())
}

/// Verify a granted out-of-band capability against the offer's handle and stream
/// the object into place. A capability for another object, length or algorithm,
/// and any checksum or durable blake3 mismatch, fail with no partial left behind.
pub(super) async fn restore_out_of_band(
    transport: &Client,
    transfer: &CheckpointTransfer,
    handle: &CheckpointHandle,
    path: &Path,
    max_expanded: Option<u64>,
) -> io::Result<()> {
    let Some(provider) =
        ProviderChecksum::from_fields(handle.sha256.as_deref(), handle.md5.as_deref())
    else {
        return Err(bad_response());
    };
    if transfer.length != handle.length
        || transfer.checksum != provider.value
        || transfer.algorithm != provider.algorithm
    {
        return Err(bad_response());
    }
    // A GCS (MD5) out-of-band handle must carry the durable blake3, so the bytes
    // are checked end to end before they are staged or journaled; a missing or
    // malformed identity is refused rather than trusted on the provider checksum
    // alone. An S3 (SHA-256) handle keeps its existing wire shape (empty digest).
    let expected = if handle.digest.is_empty() {
        if transfer.algorithm == ChecksumAlgorithm::Md5 {
            return Err(io::Error::other(
                "the offered checkpoint carries no durable BLAKE3 identity",
            ));
        }
        None
    } else {
        Some(handle.digest.as_str())
    };
    match handle.codec {
        CapsuleCodec::Raw => {
            if handle.expanded_length.is_some() {
                return Err(io::Error::other(
                    "an uncompressed checkpoint must not name an expanded length",
                ));
            }
            download_transfer(transport, transfer, path, expected).await
        }
        CapsuleCodec::Zstd => {
            let Some(expanded) = handle.expanded_length else {
                return Err(io::Error::other(
                    "the compressed checkpoint carries no expanded length",
                ));
            };
            let Some(max_expanded) = max_expanded else {
                return Err(io::Error::other(
                    "this worker was not offered compressed checkpoints",
                ));
            };
            if expanded == 0 || expanded > max_expanded || expanded <= handle.length {
                return Err(io::Error::other(
                    "the checkpoint's expanded length is outside its bound",
                ));
            }
            let Some(parent) = path.parent() else {
                return Err(io::Error::other(
                    "the restored checkpoint path has no directory",
                ));
            };
            ensure_disk_space(path, handle.length.saturating_add(expanded))
                .map_err(|error| io::Error::other(error.to_string()))?;
            let stored = TempBuilder::new()
                .prefix("checkpoint-download-")
                .tempfile_in(parent)?;
            download_transfer(transport, transfer, stored.path(), expected).await?;
            decompress_checkpoint(stored.path(), path, expanded, max_expanded)
                .await
                .map_err(|error| io::Error::other(error.to_string()))?;
            Ok(())
        }
    }
}

async fn local_launch_claimed(state: &TaskState, task_id: &str) -> io::Result<bool> {
    let events = state.events(task_id).await.map_err(io::Error::other)?;
    Ok(events
        .iter()
        .any(|(_, event)| matches!(event, TaskHistoryEvent::StartClaimed { .. })))
}

async fn checkpoint_staged(state: &TaskState, task_id: &str) -> io::Result<bool> {
    Ok(state
        .get(task_id)
        .await
        .map_err(|error| io::Error::other(error.to_string()))?
        .is_some_and(|task| task.facts.has_capsule))
}

fn preflight_channel(config: &Config) -> io::Result<()> {
    // Verify the same socket family and directory the real agent channel needs,
    // before accepting work a restricted host can't start.
    let path = config.agent_channel_dir();
    private_directory(&path).map_err(|error| io::Error::other(error.to_string()))?;
    let temp = tempfile::Builder::new().prefix("ready-").tempdir_in(path)?;
    let _listener = UnixListener::bind(temp.path().join("agent.sock"))?;
    Ok(())
}

#[cfg(test)]
mod tests {

    #[tokio::test]
    async fn an_existing_journal_is_not_itself_a_launch() {
        use super::{Config, Offer, TaskState, local_launch_claimed, prepare_turn};
        use crate::agent::AgentKind;
        use std::fs;

        let root = tempfile::tempdir().unwrap();
        let base = Config::at(
            root.path().join("config"),
            root.path().join("data"),
            root.path().join("cache"),
        );
        fs::create_dir_all(base.settings_path().parent().unwrap()).unwrap();
        fs::write(
            base.settings_path(),
            "[defaults]\nagent = \"pi\"\n[[projects]]\nid = \"demo\"\nname = \"demo\"\n",
        )
        .unwrap();
        let mut offer = Offer {
            task: "task".into(),
            project: "demo".into(),
            intent: "Read this workspace".into(),
            agent: AgentKind::Pi,
            conversation: "conversation".into(),
            operator: "operator".into(),
            worker: "worker".into(),
            turn: "turn".into(),
            revision: Some(7),
            opening: None,
            checkpoint: None,
            transfer_algorithm: None,
            compression: None,
        };
        let config = base.clone().with_data_dir(root.path().join("journal"));
        let (_, task_id) = prepare_turn(&base, &config, &offer).await.unwrap();
        offer.revision = None;
        let (reopened, recovered_id) = prepare_turn(&base, &config, &offer).await.unwrap();
        assert_eq!(task_id, recovered_id);
        assert!(!local_launch_claimed(&reopened, &task_id).await.unwrap());

        reopened
            .claim_start(&task_id, "start", "this-worker")
            .await
            .unwrap()
            .unwrap();
        reopened
            .relinquish_start(&task_id, "start")
            .await
            .unwrap()
            .unwrap();
        let next = TaskState::open(&config, None).await.unwrap();
        assert!(local_launch_claimed(&next, &task_id).await.unwrap());
    }
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_turn_mounts_the_profile_the_worker_was_provisioned_with() {
        use super::{Config, turn_config};
        use crate::agent::{AgentEngines, AgentKind};
        use crate::isolation::{
            IsolationEngine, IsolationStatus, TestbedIsolation, Unwatched, prepare,
        };
        use crate::project::Project;
        use std::fs;

        let root = tempfile::tempdir().unwrap();
        let base = Config::at(
            root.path().join("config"),
            root.path().join("data"),
            root.path().join("cache"),
        );
        let provisioned = base.profile_dir("agents/pi");
        fs::create_dir_all(&provisioned).unwrap();
        fs::write(provisioned.join("auth.json"), b"a provider login").unwrap();

        let config = turn_config(&base, "turn-one");
        assert_ne!(config.data_dir(), base.data_dir());
        assert_eq!(config.profile_dir("agents/pi"), provisioned);

        let mut recipe = AgentEngines::new().engine(AgentKind::Pi).profile_recipe();
        recipe.setup_command = "";

        let engine = TestbedIsolation::new(&config).into_worker_host();
        let mut status = prepare(engine.clone());
        loop {
            match &*status.borrow_and_update() {
                IsolationStatus::Ready => break,
                IsolationStatus::Failed(error) => {
                    panic!("the testbed runtime did not prepare: {error}")
                }
                _ => {}
            }
            status.changed().await.unwrap();
        }
        engine
            .provision(
                "sandbox".to_owned(),
                None,
                Project::new("demo"),
                vec![recipe],
                Vec::new(),
                &Unwatched,
            )
            .await
            .unwrap();
        assert!(
            engine
                .guest_regular_file_exists(
                    "sandbox".to_owned(),
                    "/altitude/pi/auth.json".to_owned()
                )
                .await
                .unwrap(),
            "the profile the worker was provisioned with did not reach the turn's sandbox"
        );
        engine.remove("sandbox".to_owned()).await.unwrap();
    }

    #[tokio::test]
    async fn a_delivered_profile_writes_only_the_access_only_sign_in() {
        use super::{Config, ProfileDelivery, write_profile_delivery};
        use crate::{
            agent::AgentEngines,
            credentials::{freshness, profile_recipe},
            remote::host::serve::worker_turn::ProfileDeliveryFile,
        };
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        use std::{fs, os::unix::fs::PermissionsExt};

        let root = tempfile::tempdir().unwrap();
        let base = Config::at(
            root.path().join("config"),
            root.path().join("data"),
            root.path().join("cache"),
        );
        let recipe = profile_recipe("agents/claude", &AgentEngines::new()).unwrap();
        let directory = base.profile_dir("agents/claude");
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join(".claude.json"), "deployment-owned").unwrap();
        fs::write(directory.join("unrelated.txt"), "unrelated-secret").unwrap();
        fs::write(directory.join(".credentials.json"), "old-worker-profile").unwrap();
        let now = freshness::now_ms();
        let rendered = serde_json::json!({
            "claudeAiOauth": {
                "accessToken": "worker-access-token",
                "expiresAt": now + 3_600_000,
                "scopes": ["user:inference"],
            }
        })
        .to_string();
        let delivery = ProfileDelivery {
            profile: "agents/claude".into(),
            files: vec![ProfileDeliveryFile {
                path: ".credentials.json".into(),
                contents: STANDARD.encode(rendered.as_bytes()),
            }],
        };
        write_profile_delivery(&base, &recipe, &delivery)
            .await
            .unwrap();
        let written = fs::read_to_string(directory.join(".credentials.json")).unwrap();
        assert!(written.contains("worker-access-token"));
        assert!(!written.contains("refreshToken"));
        assert_eq!(
            fs::metadata(directory.join(".credentials.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            fs::read_to_string(directory.join(".claude.json")).unwrap(),
            "deployment-owned"
        );
        assert_eq!(
            fs::read_to_string(directory.join("unrelated.txt")).unwrap(),
            "unrelated-secret"
        );

        // A profile that still carries renewal material or an extra unrelated file
        // is refused and leaves the worker's current credential untouched.
        let with_refresh = serde_json::json!({
            "claudeAiOauth": {
                "accessToken": "leaked-access",
                "refreshToken": "must-not-reach-worker",
                "expiresAt": now + 3_600_000,
            }
        })
        .to_string();
        let unsafe_delivery = ProfileDelivery {
            profile: "agents/claude".into(),
            files: vec![ProfileDeliveryFile {
                path: ".credentials.json".into(),
                contents: STANDARD.encode(with_refresh.as_bytes()),
            }],
        };
        assert!(
            write_profile_delivery(&base, &recipe, &unsafe_delivery)
                .await
                .is_err()
        );
        let extra_file = ProfileDelivery {
            profile: "agents/claude".into(),
            files: vec![
                delivery.files[0].clone(),
                ProfileDeliveryFile {
                    path: ".claude.json".into(),
                    contents: STANDARD.encode(b"unrelated"),
                },
            ],
        };
        assert!(
            write_profile_delivery(&base, &recipe, &extra_file)
                .await
                .is_err()
        );
        let unchanged = fs::read_to_string(directory.join(".credentials.json")).unwrap();
        assert!(!unchanged.contains("leaked-access"));
        assert!(unchanged.contains("worker-access-token"));
    }
}
