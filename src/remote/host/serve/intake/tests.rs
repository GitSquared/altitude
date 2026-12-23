// Durable regression tests for the shared Linear intake: the authorization order, the
// operator-scoped receipt that a retry answers without refetching the issue, and the
// resident eligibility a fresh admission applies. They need no network and no Linear:
// the tracker facts come from a fake `DelegationSource`, and the store is SQLite (with
// a Postgres pass when `ALTITUDE_POSTGRES_URL` is set in the environment).

use std::{
    env, fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
    str::from_utf8,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use sha2::Sha256;

use super::super::worker_turn::MAX_FINISH_ENVELOPE_BYTES;
use super::*;
use crate::{
    instance::Instance,
    task::store::{StoreKind, StoreSettings, init_store},
    tracker::{IssueScope, IssueSummary, providers::linear::settings::LinearSettings},
};

const APP_USER: &str = "app-user-1";
const CLIENT_ID: &str = "client-1";
const WORKSPACE: &str = "workspace-1";
const USER_A: &str = "user-a";
const USER_B: &str = "user-b";
const TEAM_ID: &str = "team-1";
const OTHER_TEAM_ID: &str = "team-2";
const PROJECT_ID: &str = "7f8a1b80-0000-4000-8000-000000000082";

struct Fake {
    issue: Mutex<IssueCopy>,
    delegate: Mutex<Option<String>>,
    session_ok: Mutex<bool>,
    reads: AtomicUsize,
}

impl Fake {
    fn eligible() -> Self {
        Self {
            issue: Mutex::new(issue(TEAM_ID)),
            delegate: Mutex::new(Some(APP_USER.to_owned())),
            session_ok: Mutex::new(true),
            reads: AtomicUsize::new(0),
        }
    }

    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    fn set_title(&self, title: &str) {
        self.issue.lock().expect("the issue lock").issue.title = title.to_owned();
    }

    fn set_scope(&self, scope: &str) {
        self.issue
            .lock()
            .expect("the issue lock")
            .issue
            .scope
            .as_mut()
            .expect("a scope")
            .id = scope.to_owned();
    }

    fn set_delegate(&self, delegate: Option<&str>) {
        *self.delegate.lock().expect("the delegate lock") = delegate.map(str::to_owned);
    }

    fn set_session_ok(&self, ok: bool) {
        *self.session_ok.lock().expect("the session lock") = ok;
    }
}

#[async_trait]
impl DelegationSource for Fake {
    async fn session_is_eligible(&self, _session_id: &str) -> Result<bool, String> {
        Ok(*self.session_ok.lock().expect("the session lock"))
    }

    async fn delegated_to(&self, _issue_id: &str) -> Result<Option<String>, String> {
        Ok(self.delegate.lock().expect("the delegate lock").clone())
    }

    async fn read_issue(&self, reference: &IssueReference) -> Result<IssueCopy, String> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let mut issue = self.issue.lock().expect("the issue lock").clone();
        issue.issue.reference.id = reference.id.clone();
        Ok(issue)
    }
}

fn issue(team: &str) -> IssueCopy {
    IssueCopy {
        issue: IssueSummary {
            reference: IssueReference {
                provider: TrackerKind::Linear,
                workspace_id: WORKSPACE.to_owned(),
                id: "issue-1".to_owned(),
                identifier: "ALT-82".to_owned(),
                url: format!("https://linear.app/{WORKSPACE}/issue/ALT-82/durable-intake"),
            },
            title: "durable intake".to_owned(),
            project: Some("alt82".to_owned()),
            scope: Some(IssueScope {
                id: team.to_owned(),
                aliases: vec!["ALT".to_owned()],
                label: "ALT".to_owned(),
            }),
        },
        description: "the issue as it reads right now".to_owned(),
        comments: Vec::new(),
        pull_requests: Vec::new(),
    }
}

fn delegation(creator: &str, session: &str, issue_id: &str) -> Vec<u8> {
    let timestamp = chrono::Utc::now().timestamp_millis() as f64;
    serde_json::to_vec(&json!({
        "type": "AgentSessionEvent",
        "action": "created",
        "organizationId": WORKSPACE,
        "appUserId": APP_USER,
        "oauthClientId": CLIENT_ID,
        "webhookId": format!("webhook-{session}"),
        "webhookTimestamp": timestamp,
        "agentSession": {
            "id": session,
            "appUserId": APP_USER,
            "organizationId": WORKSPACE,
            "creatorId": creator,
            "creator": {"id": creator, "name": "Gaby"},
            "issueId": issue_id,
            "commentId": null,
            "sourceCommentId": null
        },
        "agentActivity": null
    }))
    .expect("a webhook body")
}

fn sign(secret: &str, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("an hmac key");
    mac.update(body);
    hex::encode(mac.finalize().into_bytes())
}

fn config(root: &Path) -> Config {
    Config::at(root.join("config"), root.join("data"), root.join("cache")).serve()
}

// A second valid operator key, from an identity of its own so the two coexist.
fn second_owner(root: &Path) -> String {
    Config::at(
        root.join("second-config"),
        root.join("second-data"),
        root.join("second-cache"),
    )
    .serve()
    .identity()
    .expect("a second identity")
    .id
}

fn settings(store: Option<StoreSettings>, secret: &str) -> ServeSettings {
    ServeSettings {
        tracker: Some(LinearSettings {
            client_id: CLIENT_ID.to_owned(),
            public_url: format!("https://{WORKSPACE}.example.com"),
            listen: "127.0.0.1:0".to_owned(),
            client_secret: Some("fixture-secret".to_owned()),
            webhook_secret: Some(secret.to_owned()),
            client_secret_env: "ALT82_CLIENT_SECRET".to_owned(),
            webhook_secret_env: "ALT82_WEBHOOK_SECRET".to_owned(),
        }),
        store,
        ..ServeSettings::default()
    }
}

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("a fixture directory");
    }
    fs::write(path, contents).expect("a fixture file");
}

fn seed_operator(config: &Config, owner: &str, user: &str) {
    write(
        &config
            .for_operator(owner)
            .expect("a safe operator")
            .settings_path(),
        &format!(
            "[defaults]\nagent = \"pi\"\n\n\
             [[projects]]\nid = {PROJECT_ID:?}\nname = \"alt82\"\n\
             [projects.tracker]\nscope = {TEAM_ID:?}\naccepts_delegated_work = true\n"
        ),
    );
    write(
        &config
            .data_dir()
            .join("operators")
            .join(owner)
            .join("trackers/linear/profile/identity.json"),
        &json!({
            "provider": "linear",
            "user_id": user,
            "display_name": "Gaby",
            "workspace": WORKSPACE
        })
        .to_string(),
    );
}

// The store a journey uses. SQLite is per-tempdir; Postgres is the one database the
// caller configured, emptied so a rerun starts clean.
async fn prepare(store: Option<&StoreSettings>) -> Result<(), String> {
    let Some(store) = store else {
        return Ok(());
    };
    if store.kind != StoreKind::Postgres {
        return Ok(());
    }
    let url = env::var(store.url_env.clone().unwrap_or_default())
        .map_err(|_| "the Postgres url env is not set".to_owned())?;
    let pool = sqlx::PgPool::connect(&url)
        .await
        .map_err(|error| error.to_string())?;
    for statement in [
        "DROP TABLE IF EXISTS task_event_logs CASCADE",
        "DROP TABLE IF EXISTS tasks CASCADE",
        "DROP TABLE IF EXISTS task_intake CASCADE",
        "DROP TABLE IF EXISTS store_invocation CASCADE",
        "DROP VIEW IF EXISTS finished_tasks CASCADE",
    ] {
        sqlx::query(statement)
            .execute(&pool)
            .await
            .map_err(|error| error.to_string())?;
    }
    init_store(store).await.map_err(|error| error.to_string())?;
    Ok(())
}

async fn setup(
    root: &Path,
    store: StoreSettings,
    secret: &str,
) -> Result<(LinearIntake, String), String> {
    prepare(Some(&store)).await?;
    let config = config(root);
    let owner = config.identity().map_err(|error| error.to_string())?.id;
    seed_operator(&config, &owner, USER_A);
    write(
        &config.data_dir().join("trackers/linear/oauth.json"),
        &json!({
            "access_token": "fixture-token",
            "refresh_token": "fixture-refresh",
            "expires_at_ms": 4_000_000_000_000_i64,
            "workspace_id": WORKSPACE,
            "workspace_name": WORKSPACE,
            "app_user_id": APP_USER
        })
        .to_string(),
    );
    let intake = LinearIntake::open(&config, &settings(Some(store), secret))
        .await
        .map_err(|error| error.to_string())?;
    Ok((intake, owner))
}

async fn task_ids(intake: &LinearIntake) -> Vec<String> {
    intake
        .state
        .read_tasks()
        .await
        .expect("read the tasks")
        .into_iter()
        .map(|task| task.id)
        .collect()
}

fn reason(refusal: IntakeRefusal) -> String {
    match refusal {
        IntakeRefusal::Unauthorized(reason)
        | IntakeRefusal::Forbidden(reason)
        | IntakeRefusal::Rejected(reason)
        | IntakeRefusal::Unavailable(reason) => reason,
    }
}

async fn commit(
    intake: &LinearIntake,
    fake: &Fake,
    delivery: &str,
    body: &[u8],
    secret: &str,
) -> Result<IntakeOutcome, IntakeRefusal> {
    intake
        .commit_with(
            WORKSPACE,
            APP_USER,
            fake,
            delivery,
            &sign(secret, body),
            body,
        )
        .await
}

// One journey, run against whichever store the caller selected.
async fn journey(root: &Path, store: StoreSettings) -> Result<(), String> {
    // A per-run secret, not a constant: it is a key, and a fixed one belongs nowhere.
    let secret = uuid::Uuid::new_v4().to_string();
    let (intake, _owner) = setup(root, store, &secret).await?;
    let fake = Fake::eligible();
    let body = delegation(USER_A, "session-1", "issue-1");

    // A fresh, eligible delegation commits one task and reads the issue once.
    let task_id = match commit(&intake, &fake, "delivery-1", &body, &secret)
        .await
        .map_err(reason)?
    {
        IntakeOutcome::Committed { task_id } => task_id,
        _ => return Err("a fresh delegation did not commit".to_owned()),
    };
    if fake.reads() != 1 {
        return Err(format!(
            "a fresh admission read the issue {} times",
            fake.reads()
        ));
    }
    if task_ids(&intake).await != vec![task_id.clone()] {
        return Err("a fresh delegation founded more than one task".to_owned());
    }

    // A retry after the issue was edited answers the receipt without reading it. This
    // goes through the production `commit`: credentials, app and workspace are loaded
    // from this machine, and the scoped record is found before any Linear call.
    fake.set_title("edited after the delegation");
    match intake
        .commit("delivery-1", &sign(&secret, &body), &body)
        .await
        .map_err(reason)?
    {
        IntakeOutcome::Replayed { task_id: replayed } if replayed == task_id => {}
        _ => return Err("a retry did not replay the committed task".to_owned()),
    }
    if fake.reads() != 1 {
        return Err(format!("a retry read the issue {} times", fake.reads()));
    }

    // A wrong signature is refused before anything is read or committed.
    let before = fake.reads();
    match intake
        .commit_with(WORKSPACE, APP_USER, &fake, "delivery-2", "00", &body)
        .await
    {
        Err(IntakeRefusal::Unauthorized(_)) => {}
        _ => return Err("a wrong signature was not refused".to_owned()),
    }
    if fake.reads() != before || task_ids(&intake).await.len() != 1 {
        return Err("a refused signature changed state".to_owned());
    }

    // A foreign workspace is refused before anything is read.
    match intake
        .commit_with(
            "another-workspace",
            APP_USER,
            &fake,
            "delivery-3",
            &sign(&secret, &body),
            &body,
        )
        .await
    {
        Err(IntakeRefusal::Forbidden(_)) => {}
        _ => return Err("a foreign workspace was not refused".to_owned()),
    }
    if fake.reads() != before {
        return Err("a foreign workspace read the issue".to_owned());
    }

    // A creator no operator holds is refused.
    let foreign = delegation(USER_B, "session-2", "issue-1");
    match commit(&intake, &fake, "delivery-4", &foreign, &secret).await {
        Err(IntakeRefusal::Forbidden(_)) => {}
        _ => return Err("a non-operator was not refused".to_owned()),
    }

    // The same delivery id with a different delegation is a conflict.
    let other = delegation(USER_A, "session-9", "issue-9");
    match commit(&intake, &fake, "delivery-1", &other, &secret).await {
        Err(IntakeRefusal::Rejected(_)) => {}
        _ => return Err("a conflicting delivery was not refused".to_owned()),
    }
    if task_ids(&intake).await.len() != 1 {
        return Err("a conflicting delivery founded a task".to_owned());
    }

    // A delivery id committed for one operator is not answered with that operator's
    // receipt when another operator is authorized.
    let owner_b = second_owner(root);
    seed_operator(&intake.config, &owner_b, USER_B);
    let b = delegation(USER_B, "session-b", "issue-b");
    match commit(&intake, &fake, "delivery-1", &b, &secret)
        .await
        .map_err(reason)?
    {
        IntakeOutcome::Committed { task_id: b_task } if b_task != task_id => {}
        _ => {
            return Err(
                "another operator was answered with a receipt that was not theirs".to_owned(),
            );
        }
    }

    // A fresh admission applies the resident eligibility rules.
    fake.set_delegate(Some("another-app"));
    let elsewhere = delegation(USER_A, "session-3", "issue-3");
    match commit(&intake, &fake, "delivery-5", &elsewhere, &secret).await {
        Err(IntakeRefusal::Forbidden(_)) => {}
        _ => return Err("an issue delegated elsewhere was not refused".to_owned()),
    }
    fake.set_delegate(Some(APP_USER));
    fake.set_session_ok(false);
    let ineligible = delegation(USER_A, "session-4", "issue-4");
    match commit(&intake, &fake, "delivery-6", &ineligible, &secret).await {
        Err(IntakeRefusal::Forbidden(_)) => {}
        _ => return Err("a session that takes no work was not refused".to_owned()),
    }
    fake.set_session_ok(true);
    fake.set_scope(OTHER_TEAM_ID);
    let unrouteable = delegation(USER_A, "session-5", "issue-5");
    match commit(&intake, &fake, "delivery-7", &unrouteable, &secret).await {
        Err(IntakeRefusal::Forbidden(_)) => {}
        _ => return Err("an issue no project routes was not refused".to_owned()),
    }
    Ok(())
}

// The CLI reads a body with the same limit the handler enforces, and refuses one
// larger than that without reading it whole. A sparse oversized file is used so the
// test itself does not write a large body.
#[test]
fn the_cli_body_reader_refuses_an_oversized_delivery() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let at_limit = dir.path().join("at-limit");
    let over = dir.path().join("over");
    fs::write(&at_limit, vec![b'x'; MAX_BODY_BYTES]).expect("a body at the limit");
    fs::write(&over, vec![b'x'; MAX_BODY_BYTES + 1]).expect("a body past the limit");
    assert_eq!(
        read_body(&at_limit)
            .expect("a body at the limit is read")
            .len(),
        MAX_BODY_BYTES
    );
    match read_body(&over) {
        Err(reason) => assert!(reason.contains("larger than a Linear webhook"), "{reason}"),
        Ok(bytes) => panic!("an oversized body was accepted ({} bytes)", bytes.len()),
    }

    // A far larger file is still refused after one byte past the limit, so nothing
    // reads it whole into memory.
    let huge = dir.path().join("huge");
    let file = fs::File::create(&huge).expect("a sparse file");
    file.set_len(512 * 1024 * 1024).expect("a sparse length");
    match read_body(&huge) {
        Err(reason) => assert!(reason.contains("larger than a Linear webhook"), "{reason}"),
        Ok(bytes) => panic!("an oversized body was accepted ({} bytes)", bytes.len()),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn intake_journey_sqlite() {
    let root = tempfile::tempdir().expect("a temp root");
    if let Err(error) = journey(
        root.path(),
        StoreSettings {
            kind: StoreKind::Sqlite,
            url_env: None,
        },
    )
    .await
    {
        panic!("sqlite intake journey: {error}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn intake_journey_postgres() {
    if env::var("ALTITUDE_POSTGRES_URL").is_err() {
        return;
    }
    let root = tempfile::tempdir().expect("a temp root");
    let store = StoreSettings {
        kind: StoreKind::Postgres,
        url_env: Some("ALTITUDE_POSTGRES_URL".to_owned()),
    };
    if let Err(error) = journey(root.path(), store).await {
        panic!("postgres intake journey: {error}");
    }
}

fn once_cli(root: &Path, args: &[&str], input: &[u8]) -> Output {
    let executable = env::current_exe().expect("test executable");
    let binary = executable
        .ancestors()
        .map(|path| path.join("altitude"))
        .find(|path| path.is_file())
        .expect("build the altitude CLI before testing");
    let mut child = Command::new(binary)
        .arg("serve")
        .arg("--data-dir")
        .arg(root.join("data"))
        .arg("once")
        .args(args)
        .env("HOME", root)
        .env("ALTITUDE_CONFIG_DIR", root.join("config"))
        .env("ALTITUDE_CACHE_DIR", root.join("cache"))
        .env("ALTITUDE_ISOLATION", "testbed")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("launch the real altitude CLI");
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().expect("wait for the one-shot")
}

fn machine_result(output: &Output, success: bool) -> Value {
    assert_eq!(
        output.status.success(),
        success,
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = from_utf8(&output.stdout).unwrap();
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    let result: Value = serde_json::from_str(stdout).expect("one JSON result");
    assert_eq!(result["version"], 1);
    result
}

#[test]
fn the_cli_rejects_bad_machine_input_before_touching_state() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let bad = once_cli(
        root,
        &["--json"],
        br#"{"version":1,"request":{"type":"wrong"}}"#,
    );
    assert_eq!(machine_result(&bad, false)["status"], "input_refused");
    let huge = vec![b'x'; MAX_FINISH_ENVELOPE_BYTES + 1];
    let oversized = once_cli(root, &["--json"], &huge);
    assert_eq!(
        machine_result(&oversized, false)["reason"],
        "stdin envelope is too large"
    );
    assert!(!root.join("data").exists());
    assert!(!root.join("config").exists());
}

#[test]
fn the_cli_can_tick_or_report_a_local_busy_store_in_json_or_text() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let tick = br#"{"version":1,"request":{"type":"tick"}}"#;
    assert_eq!(
        machine_result(&once_cli(root, &["--json"], tick), true)["status"],
        "idle"
    );
    let plain = once_cli(root, &[], b"");
    assert!(plain.status.success());
    assert_eq!(plain.stdout, b"idle\n");

    let _instance = Instance::claim(&config(root).database_path()).unwrap();
    assert_eq!(
        machine_result(&once_cli(root, &["--json"], tick), false)["status"],
        "store_busy"
    );
    let plain = once_cli(root, &[], b"");
    assert!(!plain.status.success());
    assert!(plain.stdout.is_empty());
}

#[tokio::test]
async fn the_cli_replays_the_scoped_receipt_and_rejects_a_bad_signature() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let secret = uuid::Uuid::new_v4().to_string();
    let store = StoreSettings {
        kind: StoreKind::Sqlite,
        url_env: None,
    };
    let (intake, _) = setup(root, store.clone(), &secret).await.unwrap();
    write(
        &config(root).serve_settings_path(),
        &toml::to_string(&settings(Some(store), &secret)).unwrap(),
    );
    let mut body = delegation(USER_A, "machine-session", "machine-issue");
    body.extend_from_slice(b" \n");
    let IntakeOutcome::Committed { task_id } = commit(
        &intake,
        &Fake::eligible(),
        "machine-delivery",
        &body,
        &secret,
    )
    .await
    .map_err(reason)
    .unwrap() else {
        panic!("seed the scoped receipt");
    };
    let machine = |signature: &str| {
        json!({"version": 1, "request": {"type": "linear", "body_base64": STANDARD.encode(&body),
            "signature": signature, "delivery_id": "machine-delivery"}})
        .to_string()
    };
    let signed = sign(&secret, &body);
    let response = once_cli(root, &["--json"], machine(&signed).as_bytes());
    assert_eq!(
        machine_result(&response, true),
        json!({"version": 1, "status": "duplicate", "task_id": task_id})
    );
    let wrong = once_cli(root, &["--json"], machine(&"0".repeat(64)).as_bytes());
    assert_eq!(machine_result(&wrong, false)["reason"], "invalid_signature");
    let path = root.join("legacy.json");
    fs::write(&path, &body).unwrap();
    let old = once_cli(
        root,
        &[
            "--linear-request",
            path.to_str().unwrap(),
            "--linear-signature",
            &signed,
            "--linear-delivery",
            "machine-delivery",
        ],
        b"",
    );
    assert!(
        old.status.success(),
        "{}",
        String::from_utf8_lossy(&old.stderr)
    );
    assert_eq!(old.stdout, format!("replayed {task_id}\n").as_bytes());
    assert_eq!(task_ids(&intake).await, vec![task_id]);
}
