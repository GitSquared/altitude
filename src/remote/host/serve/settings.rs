use std::{
    fs,
    io::{self, Write},
    net::SocketAddr,
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

use serde::{Deserialize, Serialize};

use crate::config::{DEFAULT_PORT, SettingsError};
use crate::isolation::CacheBudgets;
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

// How much a project's cache may hold on this machine, all of them together, what the
// machine's own filesystem must keep free, and how long a cache nothing has written
// counts as idle where the engine cannot say which sandboxes hold one.
fn default_project_cache_budget_mib() -> u64 {
    24 * 1024
}

fn default_host_cache_budget_mib() -> u64 {
    48 * 1024
}

fn default_cache_disk_floor_mib() -> u64 {
    5 * 1024
}

fn default_cache_idle_secs() -> u64 {
    15 * 60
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
    // The state store is selected separately from how the remote is run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<StoreSettings>,
    // The absolute ceiling a persistent project cache is held to on this machine.
    // Absent, the environment's values or the built-in defaults apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caches: Option<CacheSettings>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CacheSettings {
    #[serde(default = "default_project_cache_budget_mib")]
    pub project_budget_mib: u64,
    #[serde(default = "default_host_cache_budget_mib")]
    pub host_budget_mib: u64,
    #[serde(default = "default_cache_disk_floor_mib")]
    pub disk_floor_mib: u64,
    #[serde(default = "default_cache_idle_secs")]
    pub idle_secs: u64,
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
    // Keep references written under existing configurations readable after a downgrade.
    #[serde(default, rename = "name", skip_serializing_if = "Option::is_none")]
    pub reference_label: Option<String>,
}

// How a remote grows beyond this machine. The scripts are the whole infra
// contract: altitude names a worker and runs them, and it does not need to know
// what a worker actually is.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorkersSettings {
    // When set, the provisioned host pulls one turn over HTTPS instead of
    // opening an Iroh link. The existing script contract stays the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub https_url: Option<String>,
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
            caches: None,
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

    // The machine's absolute cache budget: serve.toml when it says, the environment
    // otherwise, and the built-in defaults when neither does.
    pub(crate) fn cache_budgets(&self) -> CacheBudgets {
        match &self.caches {
            Some(caches) => CacheBudgets::from_parts(
                caches.project_budget_mib,
                caches.host_budget_mib,
                caches.disk_floor_mib,
                caches.idle_secs,
            ),
            None => CacheBudgets::from_environment(),
        }
    }

    pub(super) fn load_existing(path: &Path) -> Result<Self, SettingsError> {
        let source = fs::read_to_string(path).map_err(SettingsError::Io)?;
        toml::from_str(&source).map_err(SettingsError::Parse)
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

pub(crate) fn external_store_error(store: &StoreSettings) -> String {
    format!(
        "resident altitude serve requires SQLite, but [store] selects {}. Use \
         altitude serve once to run queued work from Postgres, or select SQLite to \
         run the resident remote.",
        store.kind.label()
    )
}

fn template() -> String {
    let kind = TrackerKind::sole();
    format!(
        r#"# Where clients reach this remote: discovery over TCP, tasks over UDP.
listen = "{listen}"

# Stop starting delegated work while keeping the tracker connected.
# pause_delegated_work = true

# The default remote uses SQLite, local checkpoints, and local isolation.
# Uncomment each provider section independently.

# Compute: provision and release a named worker with your own scripts.
# See altitude serve worker --help for the script contract.
# [workers]
# provision = "/etc/altitude/provision-worker.sh"
# deprovision = "/etc/altitude/deprovision-worker.sh"

# Portable checkpoints: use a bucket on an S3-compatible endpoint.
# Set AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY in the host environment.
# Set AWS_SESSION_TOKEN for temporary AWS credentials.
# Use path_style = true for an endpoint that needs path-style addressing.
# [checkpoints]
# endpoint = "https://s3.us-east-1.amazonaws.com"
# bucket = "altitude-checkpoints"
# region = "us-east-1"

# Task state: try Postgres with altitude serve once.
# Set DATABASE_URL and run altitude serve store init to prepare the database.
# For the resident remote, keep the default SQLite store.
# [store]
# kind = "postgres"

# Absolute ceilings on the persistent project caches this machine keeps, so a build
# that grows across turns cannot fill the disk. A project over project_budget_mib
# starts cold on its next turn; idle caches are dropped to stay under host_budget_mib;
# disk_floor_mib is the free space the machine's own filesystem keeps. A worker reads
# the same names from ALTITUDE_CACHE_PROJECT_BUDGET_MIB, ALTITUDE_CACHE_HOST_BUDGET_MIB,
# ALTITUDE_CACHE_DISK_FLOOR_MIB and ALTITUDE_CACHE_IDLE_SECS instead.
# [caches]
# project_budget_mib = 24576
# host_budget_mib = 49152
# disk_floor_mib = 5120
# idle_secs = 900

# A shared {name} app for work delegated from a task tracker. Install it with
# altitude serve connect {slug}, which prints the exact addresses to register.
# public_url is the HTTPS address that reaches this machine.
# [{slug}]
# client_id = ""
# public_url = ""
# client_secret = ""
# webhook_secret = ""
"#,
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
