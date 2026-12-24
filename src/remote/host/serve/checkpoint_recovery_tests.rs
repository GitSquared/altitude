// The resident's checkpoint recovery over providers selected independently: a Postgres
// task store, an S3-compatible checkpoint store and an operator's external worker
// scripts, driven through `serve_open_store` — the seam the native resident lifecycle
// uses. It is opt-in, skipped unless `ALTITUDE_TEST_POSTGRES` names a live server and
// `ALTITUDE_TEST_S3_BIN` names a versitygw binary, because no CI machine runs either.
//
// What it proves, end to end and over real providers:
//
//   turn   the resident grows a disposable worker, runs one synthetic turn that writes
//          known bytes, and pauses on the agent's question with a capsule in the bucket;
//   compete a real `serve once` from a separate data root is refused with `store_busy`
//          while the resident holds the store, and changes nothing;
//   stop   a clean SIGTERM hands the store back;
//   resume the local capsule cache and every worker directory are removed, a reply is
//          queued, and a restarted resident fetches the capsule from the object store,
//          reads the exact bytes back on a fresh worker, and hands the store back again.
//
// A second test verifies one cross pairing — a SQLite task store with the remote
// checkpoint store, and the local default — so task state, checkpoint bytes and worker
// provisioning are shown to be selected independently by `serve.toml`.
#![cfg(test)]
#![allow(clippy::absolute_paths)]

use std::{
    collections::BTreeMap,
    env, fs,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

use sqlx::postgres::PgPoolOptions;

use crate::{
    agent::AgentKind,
    config::Config,
    project::Project,
    task::store::{StoreKind, StoreSettings},
    task::{
        Delivery, Task, TaskDraft, TaskExecutionPauseReason, TaskExecutionStatus, TaskHistoryEvent,
        TaskState, ThreadAuthor, ThreadKind,
    },
};

use super::settings::{CheckpointSettings, ServeSettings, WorkersSettings};

// The dashboard variables for a disposable machine. The store DSN and the S3 binary are
// the only things this test asks the operator for; everything else is temporary.
const POSTGRES_ENV: &str = "ALTITUDE_TEST_POSTGRES";
const S3_BIN_ENV: &str = "ALTITUDE_TEST_S3_BIN";
const S3_ACCESS: &str = "AKIAAL99FIXTURE";
const S3_SECRET: &str = "alt99-secret-key";

// Passed to the resident and phase children, which are this same test binary re-invoked.
const ROOT_ENV: &str = "ALTCP_ROOT";
const DSN_ENV: &str = "ALTCP_DSN";
const PHASE_ENV: &str = "ALTCP_PHASE";
const CHILD_ENV: &str = "ALTCP_CHILD";
const S3_ACCESS_ENV: &str = "ALTCP_S3_ACCESS";
const S3_SECRET_ENV: &str = "ALTCP_S3_SECRET";
const TASK_ENV: &str = "ALTCP_TASK";
const OPERATOR_ENV: &str = "ALTCP_OPERATOR";

const PROJECT: &str = "altcp";
const PROJECT_ID: &str = "7f8a1b99-0000-4000-8000-000000000099";
const INTENT: &str = "prove the resident restores a checkpoint on a fresh worker";
const DELIVERY: &str = "altcp-delivery-1";
const BUCKET: &str = "altcp-bucket";
const LABEL: &str = "altcp";

// The scripted turn. Turn one writes a tracked and an untracked file into `/work`; turn
// two first reads both back into the transcript and only then edits them, which is the
// read-before-edit evidence a restore is exact.
const SCRIPTED_TURN: &str = r#"set -eu
TRANSCRIPT="${ALTITUDE_SCRIPTED_TRANSCRIPT:?}"
mkdir -p "$(dirname "$TRANSCRIPT")" /work
cd /work
if [ ! -f /work/.turn-one ]; then
  git init -q
  git config user.email altitude@fixture.invalid
  git config user.name altitude-fixture
  printf 'checkpoint bytes one\n' > known.txt
  git add known.txt
  git commit -qm 'the first version'
  printf 'untracked one\n' > untracked.txt
  : > /work/.turn-one
  printf '%s\n' '{"type":"activity","text":"wrote known.txt and untracked.txt"}' >> "$TRANSCRIPT"
  printf '%s\n' '{"type":"model","model":"scripted-1"}' >> "$TRANSCRIPT"
  printf '%s\n' '{"type":"usage","cost_usd_micros":1200,"has_provider_cost":false,"is_charged":true}' >> "$TRANSCRIPT"
  printf '%s\n' '{"type":"result","summary":"turn one complete"}' >> "$TRANSCRIPT"
else
  KNOWN="$(cat known.txt)"
  UNTRACKED="$(cat untracked.txt)"
  printf '%s\n' "{\"type\":\"activity\",\"text\":\"restored known=[$KNOWN] untracked=[$UNTRACKED]\"}" >> "$TRANSCRIPT"
  printf '%s\n' '{"type":"activity","text":"editing after reading the restored workspace"}' >> "$TRANSCRIPT"
  printf 'checkpoint bytes two\n' > known.txt
  printf 'untracked two\n' > untracked.txt
  git add -A
  git commit -qm 'the second version'
  printf '%s\n' '{"type":"model","model":"scripted-1"}' >> "$TRANSCRIPT"
  printf '%s\n' '{"type":"result","summary":"turn two complete"}' >> "$TRANSCRIPT"
fi
cat "$TRANSCRIPT"
"#;

fn altitude_bin() -> PathBuf {
    let exe = env::current_exe().expect("the test's own executable");
    for ancestor in exe.ancestors() {
        let candidate = ancestor.join("altitude");
        if candidate.is_file() {
            return candidate;
        }
    }
    panic!("could not find the altitude binary near {}", exe.display());
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("a free port")
        .local_addr()
        .expect("a local address")
        .port()
}

fn script(root: &Path, name: &str, body: &str) -> String {
    let path = root.join(name);
    fs::write(&path, body).expect("write a fixture script");
    fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .expect("make a fixture script runnable");
    path.display().to_string()
}

// The fixture's `serve.toml`: workers and checkpoints are independent of the store,
// which the phase children select separately.
fn settings_for(
    root: &Path,
    port: u16,
    s3_endpoint: Option<&str>,
    postgres: bool,
) -> ServeSettings {
    let bin = altitude_bin().display().to_string();
    let workers = root.join("workers").display().to_string();
    let log = root.join("provisions.log").display().to_string();
    let provision = script(
        root,
        "provision.sh",
        &format!(
            "set -eu\n\
             dir={workers:?}/\"$ALTITUDE_WORKER_NAME\"\n\
             echo \"$ALTITUDE_WORKER_NAME\" >> {log:?}\n\
             mkdir -p \"$dir\" \"$dir/home\"\n\
             if [ -f \"$dir/pid\" ] && kill -0 \"$(cat \"$dir/pid\")\" 2>/dev/null; then exit 0; fi\n\
             HOME=\"$dir/home\" nohup {bin:?} serve --data-dir \"$dir/data\" worker \\\n\
               --master \"$ALTITUDE_MASTER_TICKET\" --token \"$ALTITUDE_WORKER_TOKEN\" \\\n\
               --name \"$ALTITUDE_WORKER_NAME\" --yes >>\"$dir/worker.log\" 2>&1 &\n\
             echo $! > \"$dir/pid\"\n"
        ),
    );
    let deprovision = script(
        root,
        "deprovision.sh",
        &format!(
            "set -eu\n\
             dir={workers:?}/\"$ALTITUDE_WORKER_NAME\"\n\
             if [ -f \"$dir/pid\" ]; then kill \"$(cat \"$dir/pid\")\" 2>/dev/null || true; rm -f \"$dir/pid\"; fi\n"
        ),
    );
    ServeSettings {
        listen: format!("127.0.0.1:{port}"),
        tracker: None,
        pause_delegated_work: false,
        workers: Some(WorkersSettings {
            https_url: None,
            provision,
            deprovision,
            max: 4,
            provision_timeout_secs: 180,
            deprovision_timeout_secs: 30,
        }),
        checkpoints: s3_endpoint.map(|endpoint| CheckpointSettings {
            endpoint: endpoint.to_owned(),
            bucket: BUCKET.to_owned(),
            region: "us-east-1".to_owned(),
            access_key_id_env: S3_ACCESS_ENV.to_owned(),
            secret_access_key_env: S3_SECRET_ENV.to_owned(),
            path_style: true,
            prefix: Some("altcp".to_owned()),
            reference_label: Some(LABEL.to_owned()),
        }),
        store: postgres.then(|| StoreSettings {
            kind: StoreKind::Postgres,
            url_env: Some(DSN_ENV.to_owned()),
        }),
        caches: None,
    }
}

fn remote_config(root: &Path) -> Config {
    Config::at(root.join("config"), root.join("data"), root.join("cache")).serve()
}

// One signed operator request, addressed to this machine's own installation identity.
// The fixture's task owner is that identity, so the proof authorizes as the operator
// the journey seeds.
fn operator_proof(
    root: &Path,
    payload: crate::remote::operator_proof::Payload,
) -> Result<crate::remote::operator_proof::ActionProof, String> {
    let config = remote_config(root);
    let key =
        crate::remote::InstallationKey::load_or_create(config.data_dir().join("identity.key"))
            .map_err(|error| error.to_string())?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|error| error.to_string())?
        .as_secs();
    crate::remote::operator_proof::ActionProof::sign(key.secret_key(), key.id(), payload, now)
        .ok_or_else(|| "the fixture operator proof did not sign".to_owned())
}

fn settings_path(root: &Path) -> PathBuf {
    root.join("config/serve.toml")
}

fn write_serve_toml(root: &Path, settings: &ServeSettings) {
    fs::create_dir_all(root.join("config")).expect("the config directory");
    fs::write(
        settings_path(root),
        toml::to_string(settings).expect("serializable fixture settings"),
    )
    .expect("the fixture serve.toml");
}

async fn configured_store(root: &Path) -> Result<TaskState, String> {
    let settings =
        ServeSettings::load_or_create(&settings_path(root)).map_err(|error| error.to_string())?;
    TaskState::open(&remote_config(root), settings.store.as_ref())
        .await
        .map_err(|error| error.to_string())
}

// The operator's own project settings, so the resident has a project to build for.
fn seed_operator_settings(root: &Path, operator: &str) -> Result<(), String> {
    let path = root
        .join("data/serve/operators")
        .join(operator)
        .join("config.toml");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    fs::write(
        &path,
        format!(
            "[defaults]\nagent = \"pi\"\n\n[[projects]]\nid = {PROJECT_ID:?}\nname = {PROJECT:?}\n"
        ),
    )
    .map_err(|error| error.to_string())
}

fn project() -> Project {
    Project {
        id: PROJECT_ID.to_owned(),
        name: PROJECT.to_owned(),
        agent: Some(AgentKind::Pi),
        ..Project::new(PROJECT)
    }
}

fn draft(host: &str, operator: &str) -> TaskDraft {
    TaskDraft {
        intent: INTENT.to_owned(),
        project: project(),
        operator_id: operator.to_owned(),
        operator_label: "Gaby".to_owned(),
        host: host.to_owned(),
        agent_kind: Some(AgentKind::Pi),
        agent_conversation_id: Some("scripted-conversation".to_owned()),
    }
}

// A store over a throwaway database the parent created, never the shared one.
async fn postgres_state(dsn: &str) -> TaskState {
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(dsn)
        .await
        .expect("the fixture database");
    sqlx::raw_sql(include_str!("../../../task/store/postgres_schema.sql"))
        .execute(&pool)
        .await
        .expect("the fixture schema");
    TaskState::postgres_for_test(pool)
}

fn wait_for_line(log: &Path, needle: &str, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        if let Ok(contents) = fs::read_to_string(log)
            && contents.contains(needle)
        {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    false
}

// Each resident has its own process group. Its provision script uses nohup, but
// does not start a new session, so fallback cleanup also owns the worker.
struct FixtureProcess {
    child: Child,
    group: Option<u32>,
}

impl FixtureProcess {
    fn spawn(command: &mut Command) -> std::io::Result<Self> {
        let child = command.process_group(0).spawn()?;
        Ok(Self {
            group: Some(child.id()),
            child,
        })
    }

    fn stop(&mut self) -> Result<(), String> {
        if let Some(group) = self.group {
            let status =
                send_signal("TERM", &group.to_string()).map_err(|error| error.to_string())?;
            if !status.success() {
                return Err("could not signal the fixture resident".to_owned());
            }
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = self.child.try_wait().map_err(|error| error.to_string())? {
                self.kill_group();
                return if status.success() {
                    Ok(())
                } else {
                    Err(format!(
                        "fixture resident didn't shut down cleanly: {status}"
                    ))
                };
            }
            if Instant::now() >= deadline {
                return Err("fixture resident didn't stop within 30 seconds".to_owned());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn kill_group(&mut self) {
        if let Some(group) = self.group.take() {
            let _ = send_signal("KILL", &format!("-{group}"));
        }
    }
}

impl Drop for FixtureProcess {
    fn drop(&mut self) {
        self.kill_group();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn send_signal(signal: &str, pid: &str) -> std::io::Result<ExitStatus> {
    Command::new("/bin/kill")
        .args([&format!("-{signal}"), "--", pid])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
}

fn clear_fixture_dir(path: PathBuf) -> Result<(), String> {
    match fs::remove_dir_all(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("clear {}: {error}", path.display())),
    }
    if path.try_exists().map_err(|error| error.to_string())? {
        return Err(format!(
            "fixture directory still exists: {}",
            path.display()
        ));
    }
    Ok(())
}

// A phase subprocess against one home, over the store the parent selected.
fn run_phase(
    root: &Path,
    dsn: Option<&str>,
    phase: &str,
    extra: &[(&str, &str)],
) -> std::process::Output {
    let mut command = Command::new(env::current_exe().expect("the test executable"));
    command
        .args([
            "checkpoint_recovery_phase",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(ROOT_ENV, root)
        .env(DSN_ENV, dsn.unwrap_or_default())
        .env(PHASE_ENV, phase)
        .env(S3_ACCESS_ENV, S3_ACCESS)
        .env(S3_SECRET_ENV, S3_SECRET)
        .env("ALTITUDE_SCRIPTED_AGENT", "1")
        .env("ALTITUDE_SCRIPTED_TURN", SCRIPTED_TURN)
        .env("ALTITUDE_ISOLATION", "testbed");
    for (key, value) in extra {
        command.env(key, value);
    }
    command.output().expect("run a fixture phase")
}

fn spawn_resident(root: &Path, dsn: Option<&str>, phase: &str) -> Result<FixtureProcess, String> {
    let log = root.join(format!("{phase}.log"));
    let stdout = fs::File::create(&log).map_err(|error| error.to_string())?;
    let stderr = stdout.try_clone().map_err(|error| error.to_string())?;
    let mut command = Command::new(env::current_exe().expect("the test executable"));
    command
        .args([
            "resident_checkpoint_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD_ENV, "1")
        .env(ROOT_ENV, root)
        .env(DSN_ENV, dsn.unwrap_or_default())
        .env(S3_ACCESS_ENV, S3_ACCESS)
        .env(S3_SECRET_ENV, S3_SECRET)
        .env("ALTITUDE_SCRIPTED_AGENT", "1")
        .env("ALTITUDE_SCRIPTED_TURN", SCRIPTED_TURN)
        .env("ALTITUDE_ISOLATION", "testbed")
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    FixtureProcess::spawn(&mut command).map_err(|error| error.to_string())
}

// The real competing `serve once`, from a separate data root sharing the store.
fn run_competitor(home: &Path, dsn: &str) -> Result<std::process::Output, String> {
    Command::new(altitude_bin())
        .args([
            "serve",
            "--data-dir",
            home.join("data").to_str().unwrap(),
            "--config",
            home.join("config/serve.toml").to_str().unwrap(),
            "once",
        ])
        .env(DSN_ENV, dsn)
        .env("ALTITUDE_ISOLATION", "testbed")
        .output()
        .map_err(|error| error.to_string())
}

fn start_gateway(bin: &str, posix_root: &Path, port: u16) -> FixtureProcess {
    let mut command = Command::new(bin);
    command
        .args([
            "-p",
            &format!("127.0.0.1:{port}"),
            "-a",
            S3_ACCESS,
            "-s",
            S3_SECRET,
            "-r",
            "us-east-1",
            "posix",
            "--nometa",
        ])
        .arg(posix_root)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let child = FixtureProcess::spawn(&mut command).expect("start versitygw");
    wait_for_port(port);
    child
}

fn wait_for_port(port: u16) {
    use std::net::TcpStream;
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("nothing listened on 127.0.0.1:{port}");
}

// The object a capsule reference names, on the versitygw POSIX root.
fn capsule_object(posix_root: &Path, reference: &str) -> Result<PathBuf, String> {
    let rest = reference
        .strip_prefix("s3:")
        .ok_or_else(|| format!("not an s3 reference: {reference}"))?;
    let key = rest
        .split_once('/')
        .map(|(_, key)| key)
        .ok_or_else(|| format!("a reference names no object: {reference}"))?;
    Ok(posix_root.join(BUCKET).join(key))
}

// Decompress and unpack one capsule, returning the workspace files and the transcript.
async fn read_capsule(
    posix_root: &Path,
    reference: &str,
) -> Result<BTreeMap<String, String>, String> {
    use async_compression::tokio::bufread::ZstdDecoder;
    use std::io::Read;
    use tokio::io::AsyncReadExt;

    let object = capsule_object(posix_root, reference)?;
    let file = tokio::fs::File::open(&object)
        .await
        .map_err(|error| format!("{}: {error}", object.display()))?;
    let mut decoder = ZstdDecoder::new(tokio::io::BufReader::new(file));
    let mut bytes = Vec::new();
    decoder
        .read_to_end(&mut bytes)
        .await
        .map_err(|error| format!("decoding {}: {error}", object.display()))?;
    let mut archive = tar::Archive::new(&bytes[..]);
    let mut found = BTreeMap::new();
    for entry in archive.entries().map_err(|error| error.to_string())? {
        let mut entry = entry.map_err(|error| error.to_string())?;
        let path = entry
            .path()
            .map_err(|error| error.to_string())?
            .to_string_lossy()
            .into_owned();
        let wanted = path.ends_with("work/known.txt")
            || path.ends_with("work/untracked.txt")
            || (path.contains("altitude/scripted-transcripts/sessions/")
                && path.ends_with(".jsonl"));
        if !wanted {
            continue;
        }
        let mut contents = String::new();
        entry
            .read_to_string(&mut contents)
            .map_err(|error| format!("{path}: {error}"))?;
        if path.contains("sessions/") {
            found.insert("transcript".to_owned(), contents);
        } else if path.ends_with("/known.txt") {
            found.insert("known".to_owned(), contents);
        } else if path.ends_with("/untracked.txt") {
            found.insert("untracked".to_owned(), contents);
        }
    }
    Ok(found)
}

async fn wait_for(
    state: &TaskState,
    task_id: &str,
    budget: Duration,
    what: &str,
    ready: impl Fn(&Task) -> bool,
) -> Result<Task, String> {
    let deadline = Instant::now() + budget;
    let mut last = String::new();
    while Instant::now() < deadline {
        if let Some(task) = state
            .get(task_id)
            .await
            .map_err(|error| error.to_string())?
        {
            last = format!(
                "{:?}/{:?}",
                task.facts.execution_status, task.facts.execution_pause_reason
            );
            if ready(&task) {
                return Ok(task);
            }
            if task.facts.execution_status == TaskExecutionStatus::Failed {
                return Err(format!("the task failed while waiting for {what}: {last}"));
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Err(format!("timed out waiting for {what}; last {last}"))
}

// The child half: the real resident startup and shutdown over the store the parent
// opened, driven exactly as the production `run` drives it.
#[tokio::test(flavor = "multi_thread")]
async fn resident_checkpoint_child() {
    if env::var_os(CHILD_ENV).is_none() {
        return;
    }
    let root = PathBuf::from(env::var(ROOT_ENV).expect("the fixture root"));
    let config = remote_config(&root);
    let path = settings_path(&root);
    let settings = ServeSettings::load_or_create(&path).expect("configured resident providers");
    let store = TaskState::open(&config, settings.store.as_ref())
        .await
        .expect("the configured child store");
    let _instance = crate::instance::Instance::claim(&config.database_path()).expect("the lock");
    super::run::serve_open_store(&config, &path, &settings, None, store)
        .await
        .expect("resident shutdown");
}

// The store-side phase child: the agent's question the first turn will rest on, and the
// operator's reply that queues the continuation.
#[tokio::test(flavor = "multi_thread")]
async fn checkpoint_recovery_phase() {
    if env::var_os(PHASE_ENV).is_none() {
        return;
    }
    let root = PathBuf::from(env::var(ROOT_ENV).expect("the fixture root"));
    let phase = env::var(PHASE_ENV).unwrap();
    if let Err(error) = phase_work(&root, &phase).await {
        panic!("{error}");
    }
}

async fn phase_work(root: &Path, phase: &str) -> Result<(), String> {
    let state = configured_store(root).await?;
    let task_id = env::var(TASK_ENV).map_err(|error| error.to_string())?;
    match phase {
        "ask" => {
            let (_, thread) = state
                .open_thread(
                    &task_id,
                    ThreadKind::BlockingQuestion,
                    "does the resident hold a question?",
                    "the agent asks this on the configured store",
                    None,
                )
                .await
                .map_err(|error| error.to_string())?;
            fs::write(root.join("thread-id"), &thread).map_err(|error| error.to_string())?;
            println!("ask: opened {thread}");
            Ok(())
        }
        "reply" => {
            let thread = fs::read_to_string(root.join("thread-id"))
                .map(|id| id.trim().to_owned())
                .map_err(|error| error.to_string())?;
            let operator = env::var(OPERATOR_ENV).map_err(|error| error.to_string())?;
            // The reply goes through the authenticated operator surface, not the raw
            // store, so the real resume this journey proves is driven by the same HTTPS
            // operation a client sends. A second delivery of the same reply id lands
            // once and does not queue a second turn.
            let config = remote_config(root);
            let settings = ServeSettings::load_existing(&settings_path(root))
                .map_err(|error| error.to_string())?;
            let proof = operator_proof(
                root,
                crate::remote::operator_proof::Payload::Reply(
                    crate::remote::operator_proof::Reply {
                        task_id: task_id.clone(),
                        thread_id: thread.clone(),
                        reply_id: "altcp-reply-1".to_owned(),
                        body: "carry on".to_owned(),
                    },
                ),
            )?;
            for _ in 0..2 {
                let (reply, accepted) =
                    super::operator::execute_action(&config, &settings, &operator, &proof)
                        .await
                        .map_err(|error| error.to_string())?;
                if !accepted || reply["status"] != "task_replied" {
                    return Err(format!("the operator reply was refused: {reply}"));
                }
            }
            let queued = state
                .events(&task_id)
                .await
                .map_err(|error| error.to_string())?
                .iter()
                .filter(|(_, event)| matches!(event, TaskHistoryEvent::ExecutionQueued { .. }))
                .count();
            if queued != 1 {
                return Err(format!(
                    "the reply id queued {queued} turns; a replay must land once"
                ));
            }
            state
                .resolve_thread(&task_id, &thread, ThreadAuthor::Operator, None)
                .await
                .map_err(|error| error.to_string())?;
            let (_, second) = state
                .open_thread(
                    &task_id,
                    ThreadKind::ReadyForReview,
                    "and now?",
                    "the resume must rest here, then the operator accepts it",
                    None,
                )
                .await
                .map_err(|error| error.to_string())?;
            fs::write(root.join("thread-id"), &second).map_err(|error| error.to_string())?;
            println!("reply: the reply landed; a review opened as {second}");
            Ok(())
        }
        "accept" => {
            let thread = fs::read_to_string(root.join("thread-id"))
                .map(|id| id.trim().to_owned())
                .map_err(|error| error.to_string())?;
            let operator = env::var(OPERATOR_ENV).map_err(|error| error.to_string())?;
            let config = remote_config(root);
            let settings = ServeSettings::load_existing(&settings_path(root))
                .map_err(|error| error.to_string())?;
            let proof = operator_proof(
                root,
                crate::remote::operator_proof::Payload::Accept(
                    crate::remote::operator_proof::Accept {
                        task_id: task_id.clone(),
                        thread_id: thread.clone(),
                    },
                ),
            )?;
            for (attempt, expected_created) in [(0, true), (1, false)] {
                let (accept, accepted) =
                    super::operator::execute_action(&config, &settings, &operator, &proof)
                        .await
                        .map_err(|error| error.to_string())?;
                if !accepted
                    || accept["status"] != "task_accepted"
                    || accept["created"] != expected_created
                {
                    return Err(format!("acceptance attempt {attempt} answered {accept}"));
                }
            }
            let task = state
                .get(&task_id)
                .await
                .map_err(|error| error.to_string())?
                .ok_or_else(|| "the accepted task is gone".to_owned())?;
            if !task.facts.accepted {
                return Err("the acceptance did not complete the task".to_owned());
            }
            println!("accept: the review was accepted once and completed the task");
            Ok(())
        }
        other => Err(format!("unknown {PHASE_ENV} {other:?}")),
    }
}

// A throwaway database named after the test, never the shared one.
fn with_database(url: &str, db: &str) -> String {
    let mut parsed = url::Url::parse(url).expect("a postgres URL");
    parsed.set_path(db);
    parsed.to_string()
}

async fn create_database(admin_url: &str, db: &str) -> Result<(), String> {
    let pool = PgPoolOptions::new()
        .connect(admin_url)
        .await
        .map_err(|error| error.to_string())?;
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {db}")))
        .execute(&pool)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn s3_binary() -> Option<String> {
    let candidate = env::var(S3_BIN_ENV).ok()?;
    let path = Path::new(&candidate);
    assert!(
        path.is_absolute() && path.is_file(),
        "{S3_BIN_ENV} must name an absolute file"
    );
    Some(candidate)
}

#[test]
fn resident_checkpoint_recovery() {
    let Ok(admin_url) = env::var(POSTGRES_ENV) else {
        return;
    };
    let Some(s3_bin) = s3_binary() else {
        return;
    };
    let root = tempfile::tempdir().expect("the resident home");
    let competitor = tempfile::tempdir().expect("the competitor home");
    let posix_root = tempfile::tempdir().expect("the S3 root");
    fs::create_dir_all(posix_root.path().join(BUCKET)).expect("the bucket directory");
    let gateway_port = free_port();
    let gateway = start_gateway(&s3_bin, posix_root.path(), gateway_port);
    let endpoint = format!("http://127.0.0.1:{gateway_port}");

    let db = format!("altitude_altcp_{}", uuid::Uuid::new_v4().simple());
    let dsn = with_database(&admin_url, &db);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a fixture runtime");
    runtime
        .block_on(create_database(&admin_url, &db))
        .expect("the fixture database");

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        runtime.block_on(run_journey(
            root.path(),
            competitor.path(),
            posix_root.path(),
            &endpoint,
            &dsn,
        ))
    }));

    drop(gateway);
    let cleanup = runtime.block_on(async {
        let pool = PgPoolOptions::new().connect(&admin_url).await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE {db} WITH (FORCE)"
        )))
        .execute(&pool)
        .await?;
        Ok::<(), sqlx::Error>(())
    });
    if let Err(error) = cleanup {
        panic!("failed to remove owned checkpoint database {db}: {error}");
    }
    match result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => panic!("{error}"),
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

async fn run_journey(
    root: &Path,
    competitor: &Path,
    posix_root: &Path,
    endpoint: &str,
    dsn: &str,
) -> Result<(), String> {
    let settings = settings_for(root, free_port(), Some(endpoint), true);
    write_serve_toml(root, &settings);
    write_serve_toml(competitor, &settings);
    let config = remote_config(root);
    let operator = config.identity().map_err(|error| error.to_string())?.id;
    seed_operator_settings(root, &operator)?;
    seed_operator_settings(competitor, &operator)?;

    let state = postgres_state(dsn).await;
    let host = config.identity().map_err(|error| error.to_string())?.label;
    let receipt = state
        .admit(
            draft(&host, &operator),
            &Delivery {
                id: DELIVERY.to_owned(),
            },
        )
        .await
        .map_err(|error| error.to_string())?;
    let task_id = receipt.task_id.clone();
    println!("create: committed {task_id} (created={})", receipt.created);

    // Open the question the first turn will rest on.
    let ask = run_phase(root, Some(dsn), "ask", &[(TASK_ENV, task_id.as_str())]);
    if !ask.status.success() {
        return Err(format!(
            "ask failed:\n{}\n{}",
            String::from_utf8_lossy(&ask.stdout),
            String::from_utf8_lossy(&ask.stderr)
        ));
    }
    println!("{}", String::from_utf8_lossy(&ask.stdout).trim());

    // Turn one: the resident grows a worker and parks a capsule in the bucket.
    let mut resident = spawn_resident(root, Some(dsn), "turn-one")?;
    if !wait_for_line(
        &root.join("turn-one.log"),
        "Remote ready",
        Duration::from_secs(90),
    ) {
        return Err(format!(
            "the resident did not reach ready:\n{}",
            fs::read_to_string(root.join("turn-one.log")).unwrap_or_default()
        ));
    }
    let task = wait_for(
        &state,
        &task_id,
        Duration::from_secs(300),
        "the first turn to pause with a capsule",
        paused_with_capsule,
    )
    .await?;
    let capsule_one = task.facts.capsule_path.clone().ok_or("no capsule")?;
    if !capsule_one.starts_with("s3:") {
        return Err(format!("the pause named a local capsule: {capsule_one}"));
    }
    let old_sandbox = task.facts.sandbox_id.clone().unwrap_or_default();
    let files = read_capsule(posix_root, &capsule_one).await?;
    if files.get("known").map(String::as_str) != Some("checkpoint bytes one\n") {
        return Err(format!("turn one captured {:?}", files.get("known")));
    }
    if files.get("untracked").map(String::as_str) != Some("untracked one\n")
        || !files
            .get("transcript")
            .is_some_and(|text| text.contains("turn one complete"))
    {
        return Err("turn one did not capture its untracked bytes and transcript".into());
    }
    println!(
        "turn: paused {task_id} awaiting_operator, capsule {capsule_one} carried known.txt \
         and untracked.txt, sandbox {old_sandbox}"
    );

    // A real competing `serve once` from a separate data root is refused while the
    // resident holds the store, and the task does not move.
    let before = state
        .events(&task_id)
        .await
        .map_err(|error| error.to_string())?;
    let before = serde_json::to_string(&before).map_err(|error| error.to_string())?;
    let competitor_out = run_competitor(competitor, dsn)?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&competitor_out.stdout),
        String::from_utf8_lossy(&competitor_out.stderr)
    );
    if !text.contains("store_busy") {
        return Err(format!("the competitor was not refused: {text}"));
    }
    let after = state
        .events(&task_id)
        .await
        .map_err(|error| error.to_string())?;
    let after = serde_json::to_string(&after).map_err(|error| error.to_string())?;
    if before != after {
        return Err("the refused competitor changed the task".to_owned());
    }
    println!("compete: a separate data root's `serve once` printed store_busy and changed nothing");

    // A clean stop hands the store back.
    resident.stop()?;
    let handoff = state
        .acquire_owner("altcp-after-stop")
        .await
        .map_err(|error| error.to_string())?;
    let Some(handoff) = handoff else {
        return Err("the resident did not hand the store back on a clean stop".to_owned());
    };
    handoff.release().await;
    println!("stop: the resident released the store and a clean handoff took it");

    // Clear the local disposable artifacts so a successful resume proves the read came
    // from the object store.
    clear_fixture_dir(config.capsules_dir())?;
    clear_fixture_dir(root.join("workers"))?;
    println!("clear: removed the local capsule cache and every worker directory");

    // Queue the continuation from outside the resident.
    let reply = run_phase(
        root,
        Some(dsn),
        "reply",
        &[
            (TASK_ENV, task_id.as_str()),
            (OPERATOR_ENV, operator.as_str()),
        ],
    );
    if !reply.status.success() {
        return Err(format!(
            "reply failed:\n{}\n{}",
            String::from_utf8_lossy(&reply.stdout),
            String::from_utf8_lossy(&reply.stderr)
        ));
    }
    println!("{}", String::from_utf8_lossy(&reply.stdout).trim());

    // Restart on the same providers with a fresh worker.
    let mut resumed = spawn_resident(root, Some(dsn), "turn-two")?;
    if !wait_for_line(
        &root.join("turn-two.log"),
        "Remote ready",
        Duration::from_secs(90),
    ) {
        return Err(format!(
            "the restarted resident did not reach ready:\n{}",
            fs::read_to_string(root.join("turn-two.log")).unwrap_or_default()
        ));
    }
    let task = wait_for(
        &state,
        &task_id,
        Duration::from_secs(300),
        "the resumed turn to pause on the second question",
        paused_with_capsule,
    )
    .await?;
    resumed.stop()?;

    let new_sandbox = task.facts.sandbox_id.clone().unwrap_or_default();
    if new_sandbox.is_empty() || new_sandbox == old_sandbox {
        return Err(format!(
            "the resume did not land on a fresh sandbox: old {old_sandbox:?} new {new_sandbox:?}"
        ));
    }
    let events = state
        .events(&task_id)
        .await
        .map_err(|error| error.to_string())?;
    if !events.iter().any(|(_, event)| {
        matches!(event, TaskHistoryEvent::SandboxReleased { sandbox_id } if *sandbox_id == old_sandbox)
    }) {
        return Err(format!("the old worker handle {old_sandbox:?} was not released"));
    }
    let starts = events
        .iter()
        .filter(|(_, event)| matches!(event, TaskHistoryEvent::TurnStarted { .. }))
        .count();
    if starts != 2 {
        return Err(format!("the journey started {starts} turns, not two"));
    }
    let capsule_two = task
        .facts
        .capsule_path
        .clone()
        .ok_or("no resumed capsule")?;
    let files = read_capsule(posix_root, &capsule_two).await?;
    if files.get("known").map(String::as_str) != Some("checkpoint bytes two\n") {
        return Err(format!("the resume left {:?}", files.get("known")));
    }
    let transcript = files.get("transcript").cloned().unwrap_or_default();
    if !transcript.contains("restored known=[checkpoint bytes one] untracked=[untracked one]") {
        return Err(format!(
            "the resumed turn did not read the restored bytes; transcript:\n{transcript}"
        ));
    }
    println!(
        "resume: a fresh worker {new_sandbox} read known=[checkpoint bytes one] from the S3 \
         capsule, left checkpoint bytes two, and the old handle {old_sandbox} was released"
    );

    // The terminal control operation on the review the resumed turn left open, through
    // the same authenticated surface, once and then idempotently.
    let accept = run_phase(
        root,
        Some(dsn),
        "accept",
        &[
            (TASK_ENV, task_id.as_str()),
            (OPERATOR_ENV, operator.as_str()),
        ],
    );
    if !accept.status.success() {
        return Err(format!(
            "accept failed:\n{}\n{}",
            String::from_utf8_lossy(&accept.stdout),
            String::from_utf8_lossy(&accept.stderr)
        ));
    }
    println!("{}", String::from_utf8_lossy(&accept.stdout).trim());

    // A clean handoff after the restart too.
    let handoff = state
        .acquire_owner("altcp-after-resume")
        .await
        .map_err(|error| error.to_string())?;
    if handoff.is_none() {
        return Err("the restarted resident did not hand the store back".to_owned());
    }
    handoff.unwrap().release().await;
    println!("handoff: the restarted resident released the store cleanly");
    Ok(())
}

fn paused_with_capsule(task: &Task) -> bool {
    task.facts.execution_status == TaskExecutionStatus::Paused
        && task.facts.execution_pause_reason == Some(TaskExecutionPauseReason::AwaitingOperator)
        && task.facts.has_capsule
}

// One resident turn over a SQLite task store, with the checkpoint provider chosen by the
// caller. It proves the store and the checkpoint bytes are independently selected: the
// same local state store leaves an `s3:` reference with a bucket and a local one without.
async fn one_sqlite_turn(root: &Path, endpoint: Option<&str>) -> Result<String, String> {
    write_serve_toml(root, &settings_for(root, free_port(), endpoint, false));
    let config = remote_config(root);
    let operator = config.identity().map_err(|error| error.to_string())?.id;
    seed_operator_settings(root, &operator)?;
    let state = configured_store(root).await?;
    let host = config.identity().map_err(|error| error.to_string())?.label;
    let receipt = state
        .admit(
            draft(&host, &operator),
            &Delivery {
                id: format!("altcp-{}", uuid::Uuid::new_v4().simple()),
            },
        )
        .await
        .map_err(|error| error.to_string())?;
    let task_id = receipt.task_id.clone();

    let ask = run_phase(root, None, "ask", &[(TASK_ENV, task_id.as_str())]);
    if !ask.status.success() {
        return Err(format!(
            "ask failed:\n{}\n{}",
            String::from_utf8_lossy(&ask.stdout),
            String::from_utf8_lossy(&ask.stderr)
        ));
    }
    let mut resident = spawn_resident(root, None, "pair")?;
    if !wait_for_line(
        &root.join("pair.log"),
        "Remote ready",
        Duration::from_secs(90),
    ) {
        return Err(format!(
            "the resident did not reach ready:\n{}",
            fs::read_to_string(root.join("pair.log")).unwrap_or_default()
        ));
    }
    let task = wait_for(
        &state,
        &task_id,
        Duration::from_secs(300),
        "the turn to pause with a capsule",
        paused_with_capsule,
    )
    .await?;
    resident.stop()?;
    if !config.database_path().is_file() {
        return Err("the SQLite task store was not left on disk".to_owned());
    }
    task.facts
        .capsule_path
        .clone()
        .ok_or_else(|| "the pause named no capsule".to_owned())
}

#[test]
fn resident_checkpoint_configuration_pairings() {
    let Some(s3_bin) = s3_binary() else {
        return;
    };
    let posix_root = tempfile::tempdir().expect("the S3 root");
    fs::create_dir_all(posix_root.path().join(BUCKET)).expect("the bucket directory");
    let gateway_port = free_port();
    let gateway = start_gateway(&s3_bin, posix_root.path(), gateway_port);
    let endpoint = format!("http://127.0.0.1:{gateway_port}");

    let cross = tempfile::tempdir().expect("the cross-pairing home");
    let local = tempfile::tempdir().expect("the local-default home");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a fixture runtime");

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        runtime.block_on(async {
            let remote = one_sqlite_turn(cross.path(), Some(&endpoint)).await?;
            if !remote.starts_with("s3:") {
                return Err(format!(
                    "a remote checkpoint store left a local reference: {remote}"
                ));
            }
            println!("cross: a SQLite task store wrote checkpoint {remote} to the bucket");

            let kept = one_sqlite_turn(local.path(), None).await?;
            if kept.starts_with("s3:") {
                return Err(format!(
                    "the local default wrote a remote reference: {kept}"
                ));
            }
            println!("default: a SQLite task store kept local checkpoint {kept}");
            Ok::<(), String>(())
        })
    }));

    drop(gateway);
    match result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => panic!("{error}"),
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

#[test]
fn one_shot_worker_startup_failure_releases_postgres_owner() {
    let Ok(admin_url) = env::var(POSTGRES_ENV) else {
        return;
    };
    let root = tempfile::tempdir().expect("isolated one-shot root");
    let root = root.path();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let database = format!("altcp_{}", uuid::Uuid::new_v4().simple());
    let dsn = with_database(&admin_url, &database);
    let state = runtime.block_on(async {
        create_database(&admin_url, &database).await.unwrap();
        postgres_state(&dsn).await
    });
    write_serve_toml(root, &settings_for(root, 0, None, true));
    let home = root.join("home");
    fs::create_dir(&home).unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        for _ in 0..2 {
            let output = Command::new(altitude_bin())
                .args(["serve", "--listen", "invalid-address", "--data-dir"])
                .arg(root.join("data"))
                .arg("--config")
                .arg(settings_path(root))
                .arg("once")
                .env("HOME", &home)
                .env("ALTITUDE_CONFIG_DIR", root.join("config"))
                .env("ALTITUDE_CACHE_DIR", root.join("cache"))
                .env(DSN_ENV, &dsn)
                .output()
                .expect("run the isolated one-shot");
            assert!(!output.status.success());
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("invalid-address is not an address and port"),
                "{stderr}"
            );
            assert!(
                runtime.block_on(state.held_owner()).unwrap().is_none(),
                "a rejected worker startup must not leave the store busy"
            );
            assert!(!root.join("provisions.log").exists());
        }
    }));
    drop(state);
    runtime.block_on(async {
        let pool = PgPoolOptions::new().connect(&admin_url).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE {database} WITH (FORCE)"
        )))
        .execute(&pool)
        .await
        .expect("remove the isolated postgres database");
    });
    if let Err(failure) = result {
        std::panic::resume_unwind(failure);
    }
}

#[test]
#[ignore = "requires a Linux host with Unix sockets and worker namespaces"]
fn one_shot_scripted_worker_without_kvm() {
    assert!(!Path::new("/dev/kvm").exists(), "use a host without KVM");
    let root = tempfile::tempdir().expect("isolated one-shot root");
    let root = root.path();
    write_serve_toml(root, &settings_for(root, free_port(), None, false));
    let config = remote_config(root);
    let identity = config.identity().expect("fixture identity");
    seed_operator_settings(root, &identity.id).expect("fixture operator and project");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let task_id = runtime.block_on(async {
        configured_store(root)
            .await
            .unwrap()
            .admit(
                draft(&identity.label, &identity.id),
                &Delivery {
                    id: "one-shot-no-kvm".to_owned(),
                },
            )
            .await
            .unwrap()
            .task_id
    });
    let question = run_phase(root, None, "ask", &[(TASK_ENV, task_id.as_str())]);
    assert!(
        question.status.success(),
        "fixture question intake: {}",
        String::from_utf8_lossy(&question.stderr)
    );
    let log_path = root.join("once.log");
    let log = fs::File::create(&log_path).unwrap();
    let home = root.join("home");
    fs::create_dir(&home).unwrap();
    let mut command = Command::new(altitude_bin());
    command
        .args([
            "serve",
            "--data-dir",
            root.join("data").to_str().unwrap(),
            "--config",
            settings_path(root).to_str().unwrap(),
            "once",
        ])
        .env("HOME", home)
        .env("ALTITUDE_CONFIG_DIR", root.join("config"))
        .env("ALTITUDE_CACHE_DIR", root.join("cache"))
        .env("ALTITUDE_SCRIPTED_AGENT", "1")
        .env("ALTITUDE_SCRIPTED_TURN", SCRIPTED_TURN)
        .env_remove("ALTITUDE_ISOLATION")
        .stdout(log.try_clone().unwrap())
        .stderr(log);
    let mut invocation = FixtureProcess::spawn(&mut command).unwrap();
    let started = std::time::Instant::now();
    loop {
        if let Some(status) = invocation.child.try_wait().unwrap() {
            let output = fs::read_to_string(&log_path).unwrap();
            assert!(status.success(), "serve once failed: {output}");
            assert!(
                output.contains(task_id.as_str()),
                "serve once did not report the seeded task: {output}"
            );
            let task = runtime.block_on(async {
                configured_store(root)
                    .await
                    .unwrap()
                    .get(&task_id)
                    .await
                    .unwrap()
                    .unwrap()
            });
            assert!(
                paused_with_capsule(&task),
                "the turn did not pause with a durable checkpoint: {output}"
            );
            let provisions = fs::read_to_string(root.join("provisions.log")).unwrap();
            assert_eq!(
                provisions.lines().count(),
                1,
                "expected one scripted worker"
            );
            println!("completed one CLI turn via a scripted worker on a KVM-free host: {output}");
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "serve once timed out: {}",
            fs::read_to_string(&log_path).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}
