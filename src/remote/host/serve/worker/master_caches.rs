use std::{
    env, fs,
    path::{Path, PathBuf},
};

use iroh::EndpointAddr;
use tokio::fs::File as AsyncFile;

use crate::remote::LinkClient;
use crate::remote::caches::{CacheOp, CacheRequest};

// What a host that declares no image calls itself. Hosts that declare nothing share one
// key, so a project's cache built on one such image is offered to the others.
pub(super) const UNDECLARED: &str = "undeclared";

// A host's end of the master's cache store: it asks for a project's cache and leaves its
// own when the sandbox ends. Nothing here decides what a cache holds.
#[derive(Clone)]
pub(super) struct MasterCaches {
    client: LinkClient,
    master: EndpointAddr,
    token: String,
    // What this host is, as the image declares it. A cache built on one image is not
    // the one another image's hosts expect, so the store keys on this.
    host_image: String,
}

impl MasterCaches {
    pub(super) fn new(
        client: LinkClient,
        master: EndpointAddr,
        token: String,
        host_image: String,
    ) -> Self {
        Self {
            client,
            master,
            token,
            host_image,
        }
    }

    fn request(&self, project: &str, op: CacheOp) -> CacheRequest {
        CacheRequest {
            token: self.token.clone(),
            host_image: self.host_image.clone(),
            project: project.to_owned(),
            op,
        }
    }

    pub(super) async fn fetch(&self, project: &str) -> Option<PathBuf> {
        let path = env::temp_dir().join(format!("altitude-cache-{project}.tar"));
        let sink = AsyncFile::create(&path).await.ok()?;
        let request = self.request(project, CacheOp::Fetch);
        match self
            .client
            .cache_fetch(self.master.clone(), &request, sink)
            .await
        {
            Ok(true) => Some(path),
            Ok(false) => {
                let _ = fs::remove_file(&path);
                None
            }
            // An unreachable master leaves the host to start cold.
            Err(error) => {
                tracing::warn!(%error, %project, "could not ask the master for a cache");
                let _ = fs::remove_file(&path);
                None
            }
        }
    }

    // The open handle is what keeps the cache alive: the caller's temporary file is
    // deleted when it returns, and an unlinked file stays readable through a descriptor
    // already holding it.
    pub(super) async fn send(&self, project: &str, archive: &Path) {
        let Ok(metadata) = fs::metadata(archive) else {
            return;
        };
        let Ok(file) = AsyncFile::open(archive).await else {
            return;
        };
        let bytes = metadata.len();
        let request = self.request(project, CacheOp::Store { len: bytes });
        match self
            .client
            .cache_store(self.master.clone(), &request, file)
            .await
        {
            Ok(()) => tracing::info!(%project, bytes, "left this project's cache with the master"),
            Err(error) => {
                tracing::warn!(%error, %project, "the master did not keep this project's cache")
            }
        }
    }
}
