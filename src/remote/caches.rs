use std::{
    fmt, fs, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

use iroh::{
    EndpointId,
    endpoint::{Connection, RecvStream, SendStream},
    protocol::{AcceptError, ProtocolHandler},
};
use serde::{Deserialize, Serialize};
use tokio::{
    fs::File as AsyncFile,
    io::{AsyncReadExt, copy},
};

use crate::config::Config;
use crate::remote::protocol::{read_frame, write_frame};
use crate::remote::server::WorkerHost;

// A host dials this to hand a project's cache to its master, or to ask for the one a
// host left. It is neither the link (clients and their tasks) nor the worker ALPN (the
// master asking a host for compute): it is a different conversation.
pub(crate) const CACHE_ALPN: &[u8] = b"altitude/caches/1";

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;

// The one assumption behind every cache bound: a host moves a cache to or from the
// master at about this rate (200 Mbit/s). A cache that cannot cross within its patience
// at that rate is not worth having, so the size cap is the rate times the patience, and
// the same patience bounds the download, the upload and the packing that precedes it.
const CACHE_THROUGHPUT: u64 = 25 * MIB;
pub(crate) const CACHE_PATIENCE: Duration = Duration::from_secs(2 * 60);

// Bounds what a host can put on its master's disk: as much as can cross the link within
// its patience, so a cache is never stored only to be too slow to fetch.
pub(crate) const CACHE_MAX_BYTES: u64 = CACHE_THROUGHPUT * CACHE_PATIENCE.as_secs();

// Eviction is a bucket, not a count of files: what costs is bytes.
const CACHE_BUDGET: u64 = 32 * GIB;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct CacheRequest {
    pub token: String,
    // What the host is: the image's own name, as the host declares it. A cache built on
    // one image is not the one another image's hosts expect to find.
    pub host_image: String,
    pub project: String,
    pub op: CacheOp,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) enum CacheOp {
    Fetch,
    // The cache follows the request, `len` bytes of it.
    Store { len: u64 },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) enum CacheReply {
    // The cache follows, `len` bytes of it.
    Blob { len: u64 },
    Missing,
    Stored,
    Failed(String),
}

// What a master keeps of what its hosts leave: one cache per image and project, held
// only to the byte budget. Only a joined host may call, with its own token. A host is
// still trusted to say which image it is and which project a cache is for: a project's
// id is an unguessable UUID.
pub(crate) struct CacheStore {
    dir: PathBuf,
    // Where a receive writes before it is a cache. Emptied when the store opens: a
    // file here is a receive that did not finish, and nothing can be receiving while
    // this process is starting.
    staging: PathBuf,
}

impl CacheStore {
    pub(crate) fn open(config: &Config) -> io::Result<Self> {
        let dir = config.data_dir().join("hosts").join("caches");
        let staging = dir.join("staging");
        fs::create_dir_all(&staging).map_err(|error| {
            io::Error::new(error.kind(), format!("{}: {error}", staging.display()))
        })?;
        // A store nobody can write to would fail every upload one host at a time, with
        // a reason only the master's log can give, so it is said once, here.
        for directory in [&dir, &staging] {
            if let Err(error) = ensure_writable(directory) {
                tracing::error!(
                    path = %directory.display(),
                    %error,
                    "the cache store is not writable; hosts cannot leave their caches here"
                );
            }
        }
        for leftover in fs::read_dir(&staging)?.flatten() {
            let _ = fs::remove_file(leftover.path());
        }
        Ok(Self { dir, staging })
    }

    // Unique per receive: two tasks of one project end at once, and a shared name would
    // have them write the same file and hand the master a cache of both.
    fn staging_path(&self, request: &CacheRequest) -> PathBuf {
        self.staging.join(format!(
            "{}.{}.incoming",
            self.key(&request.host_image, &request.project),
            uuid::Uuid::new_v4()
        ))
    }

    fn key(&self, host_image: &str, project: &str) -> String {
        let key = blake3::hash(format!("{host_image}\u{0}{project}").as_bytes()).to_hex();
        key[..32].to_owned()
    }

    // Both halves are hashed rather than trusted: an image is a name and a project an
    // id, and neither may become a path.
    fn cache_path(&self, host_image: &str, project: &str) -> PathBuf {
        self.dir
            .join(format!("{}.tar", self.key(host_image, project)))
    }

    fn stored_cache(&self, host_image: &str, project: &str) -> Option<(PathBuf, u64)> {
        let path = self.cache_path(host_image, project);
        let metadata = fs::metadata(&path).ok()?;
        Some((path, metadata.len()))
    }

    fn adopt(&self, request: &CacheRequest, received: PathBuf) -> io::Result<u64> {
        let path = self.cache_path(&request.host_image, &request.project);
        // The path matters as much as the reason: a store that refuses says which file
        // it refused, because the host that sent it can do nothing with "denied".
        fs::rename(&received, &path).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("{} -> {}: {error}", received.display(), path.display()),
            )
        })?;
        let len = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        self.enforce_budget(&path);
        Ok(len)
    }

    // The one guard on what the store costs, checked where it can change and nowhere
    // else: after a write, while the store is over its budget, drop the cache nobody
    // has written since.
    fn enforce_budget(&self, keep: &Path) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        let mut caches: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
        let mut total = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("tar") {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let written = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            total += metadata.len();
            caches.push((written, metadata.len(), path));
        }
        if total <= CACHE_BUDGET {
            return;
        }
        caches.sort();
        for (_, len, path) in caches {
            if total <= CACHE_BUDGET {
                break;
            }
            if path == keep {
                continue;
            }
            if fs::remove_file(&path).is_ok() {
                total = total.saturating_sub(len);
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct CacheHandler {
    store: Arc<CacheStore>,
    hosts: Arc<dyn WorkerHost>,
}

impl CacheHandler {
    pub(crate) fn new(store: Arc<CacheStore>, hosts: Arc<dyn WorkerHost>) -> Self {
        Self { store, hosts }
    }
}

impl fmt::Debug for CacheHandler {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("CacheHandler")
    }
}

impl ProtocolHandler for CacheHandler {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        // A host asks for a cache per sandbox and leaves it on the way out, all on the
        // connection it holds, so each stream is answered as it arrives.
        loop {
            let Ok((send, recv)) = connection.accept_bi().await else {
                return Ok(());
            };
            let handler = self.clone();
            let peer = connection.remote_id();
            tokio::spawn(async move { handler.answer_cache(peer, send, recv).await });
        }
    }
}

impl CacheHandler {
    async fn answer_cache(&self, peer: EndpointId, mut send: SendStream, mut recv: RecvStream) {
        // A host waiting on an answer it never gets is indistinguishable from a master
        // that never heard the question, and only one of those is a bug here.
        let request: CacheRequest = match read_frame(&mut recv).await {
            Ok(request) => request,
            Err(error) => {
                tracing::warn!(%error, "an unreadable cache call arrived");
                return;
            }
        };
        tracing::info!(project = %request.project, "a host called the cache store");
        if !self.hosts.is_joined_host(peer, &request.token) {
            let _ = write_frame(
                &mut send,
                &CacheReply::Failed("only a joined host may use the cache store".into()),
            )
            .await;
            return;
        }
        match request.op {
            CacheOp::Fetch => {
                match self
                    .store
                    .stored_cache(&request.host_image, &request.project)
                {
                    Some((path, len)) => {
                        let Ok(mut cache) = AsyncFile::open(&path).await else {
                            let _ = write_frame(
                                &mut send,
                                &CacheReply::Failed("a stored cache could not be read".into()),
                            )
                            .await;
                            return;
                        };
                        if write_frame(&mut send, &CacheReply::Blob { len })
                            .await
                            .is_err()
                        {
                            return;
                        }
                        if let Err(error) = copy(&mut cache, &mut send).await {
                            tracing::warn!(%error, "a cache did not reach its host");
                            return;
                        }
                        let _ = send.finish();
                        return;
                    }
                    None => {
                        let _ = write_frame(&mut send, &CacheReply::Missing).await;
                    }
                }
            }
            CacheOp::Store { len } => {
                let reply = if len == 0 || len > CACHE_MAX_BYTES {
                    CacheReply::Failed(format!("{len} bytes is not a cache"))
                } else {
                    let staging = self.store.staging_path(&request);
                    match receive(&mut recv, &staging, len).await {
                        Ok(received) => match self.store.adopt(&request, received) {
                            Ok(len) => {
                                tracing::info!(
                                    host_image = %request.host_image,
                                    project = %request.project,
                                    bytes = len,
                                    "a host left a project's cache"
                                );
                                CacheReply::Stored
                            }
                            Err(error) => CacheReply::Failed(error.to_string()),
                        },
                        Err(error) => CacheReply::Failed(error),
                    }
                };
                let _ = write_frame(&mut send, &reply).await;
            }
        }
        let _ = send.finish();
        // Only now: stopping the cache's stream before the reply is out is what hid
        // the reason from a host whose upload this refused.
        let _ = recv.stop(0u32.into());
    }
}

fn ensure_writable(directory: &Path) -> io::Result<()> {
    let probe = directory.join(".writable-probe");
    fs::write(&probe, b"")?;
    fs::remove_file(&probe)
}

// The cache as it arrives. Kept beside where it will live, so finishing it is a
// rename on one filesystem: a half-received cache would be one a host restores and
// cannot unpack.
async fn receive(recv: &mut RecvStream, destination: &Path, len: u64) -> Result<PathBuf, String> {
    let incoming = destination.with_extension("incoming");
    let mut file = AsyncFile::create(&incoming)
        .await
        .map_err(|error| format!("{}: {error}", incoming.display()))?;
    let received = async {
        let copied = copy(&mut recv.take(len), &mut file)
            .await
            .map_err(|error| error.to_string())?;
        if copied != len {
            return Err(format!("{copied} of {len} bytes of a cache arrived"));
        }
        file.sync_all().await.map_err(|error| error.to_string())
    }
    .await;
    if let Err(error) = received {
        let _ = fs::remove_file(&incoming);
        return Err(error);
    }
    Ok(incoming)
}
