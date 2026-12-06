use std::{
    fs,
    io::{self, Write},
    net::SocketAddr,
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

use serde::{Deserialize, Serialize};

use crate::config::{DEFAULT_PORT, SettingsError};
use crate::task::store::{StoreKind, StoreSettings};
use crate::tracker::TrackerKind;
use crate::tracker::providers::linear::settings::LinearSettings;

fn default_listen() -> String {
    format!("0.0.0.0:{DEFAULT_PORT}")
}

fn default_worker_max() -> usize {
    8
}

fn default_provision_timeout_secs() -> u64 {
    10 * 60
}

fn default_deprovision_timeout_secs() -> u64 {
    5 * 60
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ServeSettings {
    pub listen: String,
    #[serde(default, rename = "linear", skip_serializing_if = "Option::is_none")]
    pub tracker: Option<LinearSettings>,
    #[serde(default)]
    pub pause_delegated_work: bool,
    // Configured together: a fleet that can be grown but not shrunk would strand
    // machines, so the two scripts are one decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workers: Option<WorkersSettings>,
    // Where a portable checkpoint is parked so a resume can read it back on another
    // machine than the one that captured it. Absent, every checkpoint stays local.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoints: Option<CheckpointSettings>,
    // The task-state backend. Absent is SQLite, the store every existing path uses.
    // An opt-in external store answers the authorized reply `serve reply` records and
    // the read `serve state` prints, and not the display projection or the resident's
    // other operations yet; `serve` and `serve once` refuse it until then rather than
    // silently working a different store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<StoreSettings>,
}

// An S3-compatible bucket a remote parks task checkpoints in. The endpoint is the
// service root; `path_style` addresses the bucket as a path, which MinIO and other
// local endpoints need; `prefix` namespaces objects in a shared bucket.
fn default_access_key_env() -> String {
    "AWS_ACCESS_KEY_ID".to_owned()
}

fn default_secret_access_key_env() -> String {
    "AWS_SECRET_ACCESS_KEY".to_owned()
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CheckpointSettings {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    // The credentials stay in this machine's environment; the file names the
    // variables that hold them, so no secret is written down and nothing new has to
    // read one. The standard AWS names are the defaults.
    #[serde(default = "default_access_key_env")]
    pub access_key_id_env: String,
    #[serde(default = "default_secret_access_key_env")]
    pub secret_access_key_env: String,
    #[serde(default)]
    pub path_style: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    // A friendly label for this store, used in every checkpoint reference. The
    // reference also binds a fingerprint of the endpoint and bucket, so a
    // configuration repointed at a different store is refused rather than read
    // from; the label only makes the reference readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

// How a remote grows beyond this machine. The scripts are the whole infra
// contract: altitude names a worker and runs them, and it does not need to know
// what a worker actually is.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorkersSettings {
    pub provision: String,
    pub deprovision: String,
    #[serde(default = "default_worker_max")]
    pub max: usize,
    #[serde(default = "default_provision_timeout_secs")]
    pub provision_timeout_secs: u64,
    #[serde(default = "default_deprovision_timeout_secs")]
    pub deprovision_timeout_secs: u64,
}

impl WorkersSettings {
    // The ceiling is `max`, the most hosts this remote will have running at
    // once. There is no floor: a host is spawned for a sandbox that needs one
    // and destroyed when it ends, so an idle remote runs none.
    pub fn ceiling(&self) -> usize {
        self.max
    }
}

impl Default for ServeSettings {
    fn default() -> Self {
        Self {
            listen: default_listen(),
            tracker: None,
            pause_delegated_work: false,
            workers: None,
            checkpoints: None,
            store: None,
        }
    }
}

impl ServeSettings {
    // The address this remote listens on. An operator's `--listen` wins over the file,
    // and it is the address a worker is told to reach, so both startup paths choose it
    // the same way.
    pub(crate) fn listen_address(
        &self,
        override_addr: Option<&str>,
    ) -> Result<SocketAddr, io::Error> {
        let chosen = override_addr.unwrap_or(&self.listen);
        chosen.parse().map_err(|error| {
            io::Error::other(format!("{chosen} is not an address and port: {error}"))
        })
    }

    // The task store an opt-in `[store]` selects, when it is not SQLite. A command that
    // has not been ported to it refuses rather than opening the local database and
    // silently working a different store than the operator configured.
    pub(crate) fn external_store(&self) -> Option<&StoreSettings> {
        self.store
            .as_ref()
            .filter(|store| store.kind != StoreKind::Sqlite)
    }

    pub fn load_or_create(path: &Path) -> Result<Self, SettingsError> {
        match fs::read_to_string(path) {
            Ok(source) => toml::from_str(&source).map_err(SettingsError::Parse),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                write_new(path, &template())?;
                Ok(Self::default())
            }
            Err(error) => Err(SettingsError::Io(error)),
        }
    }
}

// The refusal a command that has not been ported to an external store returns, before
// it opens the local database. Naming the store and the one command that does work
// keeps the operator from having to guess what silently happened.
pub(crate) fn external_store_error(store: &StoreSettings) -> String {
    format!(
        "this remote's [store] selects the {} task store, which `serve` and `serve once` \
         cannot use yet: only `altitude serve reply`, `serve state` and `serve store init` \
         do. Remove [store], or set kind = \"sqlite\", to serve from this machine's \
         database.",
        store.kind.label()
    )
}

fn template() -> String {
    let kind = TrackerKind::sole();
    format!(
        "# Where clients reach this remote: discovery over TCP, tasks over UDP.\n\
         listen = \"{listen}\"\n\
         \n\
         # Stop starting work delegated from a task tracker, without taking the\n\
         # tracker away. An operator consents to that per project; this is the brake.\n\
         # pause_delegated_work = true\n\
         \n\
         # Grow this remote beyond this host. Each script is handed\n\
         # ALTITUDE_MASTER_TICKET, ALTITUDE_WORKER_TOKEN and ALTITUDE_WORKER_NAME and\n\
         # must bring one worker up or take it down.\n\
         # [workers]\n\
         # provision = \"/etc/altitude/provision-worker.sh\"\n\
         # deprovision = \"/etc/altitude/deprovision-worker.sh\"\n\
         # max = 8\n\
         # provision_timeout_secs = 600\n\
         # deprovision_timeout_secs = 300\n\
         \n\
         # Park a task's workspace in an object store instead of only on this machine's\n\
         # disk, so a resume reads it back wherever it lands. Without this, checkpoints\n\
         # stay under the data directory. Any S3-compatible endpoint is accepted. Set\n\
         # `path_style = true` for MinIO and other local endpoints. The credentials are\n\
         # read from this machine's environment; the file names the variables.\n\
         # [checkpoints]\n\
         # endpoint = \"https://s3.us-east-1.amazonaws.com\"\n\
         # bucket = \"altitude-checkpoints\"\n\
         # region = \"us-east-1\"\n\
         # access_key_id_env = \"AWS_ACCESS_KEY_ID\"\n\
         # secret_access_key_env = \"AWS_SECRET_ACCESS_KEY\"\n\
         # prefix = \"altitude\"\n\
         # path_style = false\n\
         # name = \"altitude-checkpoints\"\n\
         # The task-state backend. Absent is SQLite, the store every existing path\n\
         # uses. An opt-in external store answers the authorized reply that `altitude\n\
         # serve reply` records and the read that `altitude serve state` prints; it\n\
         # does not yet answer the display projection, an agent turn, or the resident's\n\
         # other operations, so `serve` and `serve once` refuse it rather than fall back\n\
         # to a different store. Run `altitude serve store init` once to create the\n\
         # tables it needs. The DSN is a secret and is read from the environment named\n\
         # here, never written in this file.\n\
         # [store]\n\
         # kind = \"postgres\"\n\
         # url_env = \"ALTITUDE_POSTGRES_URL\"\n\
         \n\
         # A shared {name} app for work delegated from a task tracker. Install it with\n\
         # `altitude serve connect {slug}`, which prints the exact addresses to register.\n\
         # public_url is the HTTPS address that reaches this machine, and the secrets belong\n\
         # here, in a file only this machine's user can read.\n\
         # [{slug}]\n\
         # client_id = \"\"\n\
         # public_url = \"\"\n\
         # client_secret = \"\"\n\
         # webhook_secret = \"\"\n",
        listen = default_listen(),
        name = kind.label(),
        slug = kind.slug()
    )
}

fn write_new(path: &Path, contents: &str) -> Result<(), SettingsError> {
    let directory = path.parent().expect("a settings path has a parent");
    fs::create_dir_all(directory).map_err(SettingsError::Io)?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(SettingsError::Io)?;
    file.write_all(contents.as_bytes())
        .map_err(SettingsError::Io)?;
    file.sync_all().map_err(SettingsError::Io)?;
    Ok(())
}
