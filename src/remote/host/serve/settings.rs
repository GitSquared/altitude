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

fn default_enqueue_timeout_secs() -> u64 {
    30
}

fn default_project_cache_budget_mib() -> u64 {
    24 * 1024
}

fn default_host_cache_budget_mib() -> u64 {
    48 * 1024
}

fn default_cache_disk_floor_mib() -> u64 {
    5 * 1024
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
    // A one-shot coordinator refreshes sign-ins itself instead of provisioning a
    // sandbox. The deployer may name a bounded host hook that performs the refresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credentials: Option<CredentialSettings>,
}

fn default_credential_renew_timeout_secs() -> u64 {
    60
}

fn default_credential_pass_timeout_secs() -> u64 {
    90
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CredentialSettings {
    // Invoked as a shell command with ALTITUDE_CREDENTIAL_PROFILE pointing at a
    // private temporary copy of the profile's sign-in files. It must refresh those
    // files in place and exit 0, or use the documented transient/refused codes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renew: Option<String>,
    #[serde(default = "default_credential_renew_timeout_secs")]
    pub renew_timeout_secs: u64,
    // Total renewal work one invocation may spend across all profiles.
    #[serde(default = "default_credential_pass_timeout_secs")]
    pub pass_timeout_secs: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CacheSettings {
    #[serde(default = "default_project_cache_budget_mib")]
    pub project_budget_mib: u64,
    #[serde(default = "default_host_cache_budget_mib")]
    pub host_budget_mib: u64,
    #[serde(default = "default_cache_disk_floor_mib")]
    pub disk_floor_mib: u64,
}

fn default_access_key_env() -> String {
    "AWS_ACCESS_KEY_ID".to_owned()
}

fn default_secret_access_key_env() -> String {
    "AWS_SECRET_ACCESS_KEY".to_owned()
}

// The largest checkpoint a worker may move through the configured store. The
// inline HTTPS path keeps its own much smaller ceiling; this only bounds the
// out-of-band one. It defaults to S3's own single-request limit.
fn default_max_checkpoint_bytes() -> u64 {
    5 * 1024 * 1024 * 1024
}

fn default_transfer_lifetime_secs() -> u64 {
    5 * 60
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointKind {
    #[default]
    S3,
    Gcs,
}

impl CheckpointKind {
    fn is_s3(&self) -> bool {
        matches!(self, Self::S3)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CheckpointSettings {
    // Selects which provider the endpoint, credentials and reference scheme
    // follow. Absent, the S3-compatible store existing configurations name.
    #[serde(default, skip_serializing_if = "CheckpointKind::is_s3")]
    pub kind: CheckpointKind,
    // S3: the endpoint to sign against. GCS: the JSON API base, defaulted to
    // Google's when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    pub bucket: String,
    // S3 only; a GCS request needs no region.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    // The credentials stay in this machine's environment; the file names the
    // variables that hold them, so no secret is written down and nothing new has to
    // read one. The standard AWS names are the defaults. GCS ignores both and uses
    // Application Default Credentials instead.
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
    // Out-of-band transfer is opt-in: it needs a store a detached worker can
    // reach directly, not one that is only reachable through the coordinator.
    #[serde(default)]
    pub out_of_band: bool,
    // Opt-in zstd level-1 compression of out-of-band checkpoint objects when
    // the archive actually shrinks enough; absent keeps the raw legacy path.
    #[serde(default)]
    pub compression: bool,
    // How large a single checkpoint may be and how long one capability stays valid.
    #[serde(default = "default_max_checkpoint_bytes")]
    pub max_checkpoint_bytes: u64,
    #[serde(default = "default_transfer_lifetime_secs")]
    pub transfer_lifetime_secs: u64,
}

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
    // Absent, a cold tick runs `provision` inline and waits for it: the original
    // synchronous contract, and the only one a resident remote uses. Set, the tick
    // runs this hook instead. It must durably record the worker request, idempotent
    // on ALTITUDE_WORKER_NAME, and return; the deployment's own consumer runs
    // `provision` later, so a VM slower than the invocation deadline cannot strand
    // the task. A cold tick only reaches this hook when https_url is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enqueue: Option<String>,
    #[serde(default = "default_enqueue_timeout_secs")]
    pub enqueue_timeout_secs: u64,
}

impl WorkersSettings {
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
            credentials: None,
        }
    }
}

impl ServeSettings {
    pub(crate) fn listen_address(
        &self,
        override_addr: Option<&str>,
    ) -> Result<SocketAddr, io::Error> {
        let chosen = override_addr.unwrap_or(&self.listen);
        chosen.parse().map_err(|error| {
            io::Error::other(format!("{chosen} is not an address and port: {error}"))
        })
    }

    pub(crate) fn external_store(&self) -> Option<&StoreSettings> {
        self.store
            .as_ref()
            .filter(|store| store.kind != StoreKind::Sqlite)
    }

    pub(crate) fn cache_budgets(&self) -> CacheBudgets {
        match &self.caches {
            Some(caches) => CacheBudgets::from_parts(
                caches.project_budget_mib,
                caches.host_budget_mib,
                caches.disk_floor_mib,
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

# What a sandbox command on this machine is allowed to see from its environment.
# A sandbox always starts with the guest's own PATH, HOME, SHELL and TERM plus the
# values the agent and project profiles set, and nothing else. To pass a variable
# this machine holds — SSH_AUTH_SOCK, a registry token — set ALTITUDE_SANDBOX_ENV
# in this process's environment, not in this file, to a comma- or space-separated
# list of names: ALTITUDE_SANDBOX_ENV="SSH_AUTH_SOCK,GITHUB_TOKEN". Values are
# read when a command runs. altitude itself writes them to none of its settings,
# checkpoints, sandbox records or logs, but a command can write what it reads
# wherever its sandbox reaches, and this isolation is a chroot, not a security
# boundary. A name the guest already defines is ignored.

# The default remote uses SQLite, local checkpoints, and local isolation.
# Uncomment each provider section independently.

# Compute: provision and release a named worker with your own scripts.
# See altitude serve worker --help for the script contract.
# With resident serve, the worker connects by Iroh. For an event-driven remote
# using serve once --json, set https_url to the worker request endpoint exposed
# by your HTTP adapter. Leave it unset for Iroh.
# [workers]
# provision = "/etc/altitude/provision-worker.sh"
# deprovision = "/etc/altitude/deprovision-worker.sh"
# max = 8
# https_url = "https://coordinator.example.com/worker"
# For a cold tick whose worker takes longer than the invocation, hand the request
# to a durable queue instead of running provision inline. The hook must record the
# request idempotently on ALTITUDE_WORKER_NAME and return; a consumer runs provision.
# enqueue = "/etc/altitude/enqueue-worker.sh"

# One-shot credential renewal: a cold tick refreshes due sign-ins on the
# coordinator instead of provisioning a sandbox. If the coordinator image lacks a
# supported renewal command, name a bounded deployer-owned hook. It receives a
# private temporary profile in ALTITUDE_CREDENTIAL_PROFILE and exits 0 on rotation,
# 75 transient with no rotation, 77 revoked or 78 expired; a changed valid rotated
# result is preserved even after a non-zero exit. Other failures are uncertain and
# fail closed. Output is discarded; tokens stay in the coordinator's store, never
# in serve.toml or a guest. An HTTPS worker fetches the bound task's access-only
# sign-in through the authenticated worker route; missing, expired or terminal
# coordinator auth is refused rather than delivered.
# [credentials]
# renew = "/etc/altitude/renew-claude.sh"
# renew_timeout_secs = 60
# pass_timeout_secs = 90

# Portable checkpoints: use a bucket on an S3-compatible endpoint. Set
# AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY in the host environment. Set
# AWS_SESSION_TOKEN for temporary AWS credentials. Use path_style = true for an
# endpoint that needs path-style addressing.
# out_of_band = true lets a worker move a large checkpoint straight to and from
# this store through a short-lived, single-object capability, so the worker is
# given no static bucket credential and the bytes never pass through the
# coordinator. It requires a store the worker reaches directly and that returns
# a provider-enforced checksum; a store reachable only through the coordinator
# (a loopback bridge, a local mount) must leave it off and keep the inline path.
# max_checkpoint_bytes bounds what a single checkpoint may hold;
# transfer_lifetime_secs bounds how long one capability stays valid. A transfer
# is one HTTP request: there is no multipart or byte-range resume in this build,
# so keep max_checkpoint_bytes within the provider's single-request ceiling
# (S3's presigned PUT stops at 5 GiB, which is the default). The capability is
# checked when the request arrives and the worker allows the request itself up
# to an hour, so transfer_lifetime_secs needs to cover only the wait before the
# worker starts, not the whole transfer. A transfer that fails or expires is
# discarded — the partial download is deleted, never staged — and the next turn
# restores from the start under a fresh capability. Size the worker's disk for
# the archive plus its restored copy; the coordinator itself carries only a
# bounded payload and never the archive.
#
# compression = true opts in to streaming zstd level-1 compression of the
# out-of-band object when the archive shrinks by at least an eighth. The stored
# object's blake3, length and provider checksum cover the stored (compressed)
# bytes; the durable reference and offer additionally name the codec and the
# expanded length, bounded by max_checkpoint_bytes before and during
# decompression. Uncompressed references keep restoring, and turning this off
# later still restores compressed ones. It changes the stored object and needs
# coordinator and workers on the same release; leave it off for the raw path.
# [checkpoints]
# kind = "s3"
# endpoint = "https://s3.us-east-1.amazonaws.com"
# bucket = "altitude-checkpoints"
# region = "us-east-1"
# out_of_band = true
# compression = false
# max_checkpoint_bytes = 5368709120
# transfer_lifetime_secs = 300

# Or park portable checkpoints in a Google Cloud Storage bucket with no HMAC key
# and no service-account private key: kind = "gcs" authenticates with Application
# Default Credentials, so a GKE, GCE or Cloud Run workload identity (or gcloud
# ADC) supplies a short-lived, rotating OAuth access token that altitude only
# reads from the environment. endpoint defaults to https://storage.googleapis.com;
# set prefix to namespace objects.
#
# GCS out-of-band transfer signs a short-lived, single-object V4 URL with the
# coordinator's workload identity (IAM signBlob). The worker receives only that
# URL — no bucket credential, no bearer token — and moves the checkpoint itself,
# so the bytes never pass through the coordinator. It needs two things granted to
# the identity running altitude:
#   * roles/storage.objectAdmin on the checkpoint bucket alone, the narrowest
#     predefined role that includes delete; and
#   * roles/iam.serviceAccountTokenCreator on the signing service account, so the
#     coordinator may call iamcredentials.signBlob. Grant it on that one service
#     account, never project-wide. The scope requested for the IAM call is
#     https://www.googleapis.com/auth/cloud-platform; the object API keeps
#     https://www.googleapis.com/auth/devstorage.read_write.
# A capability lives transfer_lifetime_secs (default 300; GCS's own ceiling is
# 604800) and names one object, one direction and the headers the worker must
# send; the upload is create-only (ifGenerationMatch=0) and a read or delete pins
# the object's generation, so a replaced object is refused rather than served or
# destroyed.
#
# Provider difference: GCS computes and enforces MD5 (it does not expose
# SHA-256), so the durable manifest records the provider MD5 and the object
# generation; S3 records the provider SHA-256. Both keep blake3 and the length,
# and neither trusts user metadata or a worker's word. A GCS checkpoint keeps the
# inline bounded path only when out_of_band is off.
# max_checkpoint_bytes bounds what a single checkpoint may hold (GCS accepts a
# larger single request, but the default keeps S3 and GCS deployments alike).
# The single-request, expiry, resume and optional compression behavior is the
# same as for S3 above.
# [checkpoints]
# kind = "gcs"
# bucket = "altitude-checkpoints"
# prefix = "altitude"
# out_of_band = true
# compression = false
# max_checkpoint_bytes = 5368709120
# transfer_lifetime_secs = 300

# Task state: try Postgres with altitude serve once.
# Set DATABASE_URL and run altitude serve store init to prepare the database.
# For the resident remote, keep the default SQLite store.
# [store]
# kind = "postgres"

# Absolute ceilings on the persistent project caches this machine keeps, so a build
# that grows across turns cannot fill the disk. A mount is admitted only the room left
# after every other mount and reservation; a project over project_budget_mib starts
# cold on its next turn; idle caches are dropped to stay under host_budget_mib;
# disk_floor_mib is the free space the machine's own filesystem keeps. A worker reads
# the same names from ALTITUDE_CACHE_PROJECT_BUDGET_MIB, ALTITUDE_CACHE_HOST_BUDGET_MIB
# and ALTITUDE_CACHE_DISK_FLOOR_MIB instead.
# [caches]
# project_budget_mib = 24576
# host_budget_mib = 49152
# disk_floor_mib = 5120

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

#[cfg(test)]
mod tests {
    use super::{CheckpointKind, ServeSettings};

    #[test]
    fn an_existing_s3_checkpoint_configuration_still_parses() {
        let settings: ServeSettings = toml::from_str(
            r#"
listen = "0.0.0.0:1"

[checkpoints]
endpoint = "https://s3.us-east-1.amazonaws.com"
bucket = "altitude-checkpoints"
region = "us-east-1"
out_of_band = true
"#,
        )
        .unwrap();
        let checkpoints = settings.checkpoints.unwrap();
        assert_eq!(checkpoints.kind, CheckpointKind::S3);
        assert_eq!(
            checkpoints.endpoint.as_deref(),
            Some("https://s3.us-east-1.amazonaws.com")
        );
        assert_eq!(checkpoints.region.as_deref(), Some("us-east-1"));
        assert!(checkpoints.out_of_band);
        assert!(!checkpoints.compression);
    }

    #[test]
    fn compression_is_explicitly_opt_in() {
        let settings: ServeSettings = toml::from_str(
            r#"
listen = "0.0.0.0:1"

[checkpoints]
kind = "gcs"
bucket = "altitude-checkpoints"
out_of_band = true
compression = true
"#,
        )
        .unwrap();
        assert!(settings.checkpoints.unwrap().compression);
    }

    #[test]
    fn a_gcs_checkpoint_configuration_needs_no_region_or_endpoint() {
        let settings: ServeSettings = toml::from_str(
            r#"
listen = "0.0.0.0:1"

[checkpoints]
kind = "gcs"
bucket = "altitude-checkpoints"
"#,
        )
        .unwrap();
        let checkpoints = settings.checkpoints.unwrap();
        assert_eq!(checkpoints.kind, CheckpointKind::Gcs);
        assert_eq!(checkpoints.endpoint, None);
        assert_eq!(checkpoints.region, None);
        assert!(!checkpoints.out_of_band);
    }
}
