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
use crate::task::store::{AcceptOutcome, ReplyOutcome, StoreKind, StoreSettings, init_store};
use crate::task::{
    TaskExecutionPauseReason, TaskExecutionStatus, TaskHistoryEvent, ThreadAuthor, ThreadKind,
};
use crate::tracker::{IssueScope, IssueSummary, providers::linear::settings::LinearSettings};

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
            "creator": {"id": creator, "name": "Operator"},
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
            "display_name": "Operator",
            "workspace": WORKSPACE
        })
        .to_string(),
    );
}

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

fn paused() -> TaskHistoryEvent {
    TaskHistoryEvent::ExecutionPaused {
        execution_status: TaskExecutionStatus::Paused,
        has_sandbox: false,
        has_capsule: false,
        execution_pause_reason: TaskExecutionPauseReason::AwaitingOperator,
        capsule_path: String::new(),
    }
}

// The operator half of the journey, over the same store a cold boot reopens: a
// question is raised and paused on, one reply is recorded and its replay is the same
// message, a reused id for a different message is refused, and the review that ends
// the work is accepted once and then recognised as already accepted.
async fn review_and_reply(intake: &LinearIntake, task_id: &str, owner: &str) -> Result<(), String> {
    let state = &intake.state;
    let (_, question) = state
        .open_thread(
            task_id,
            ThreadKind::BlockingQuestion,
            "A question",
            "Which way should this go?",
            None,
        )
        .await
        .map_err(|error| error.to_string())?;
    state
        .append_events(task_id, &[paused()])
        .await
        .map_err(|error| error.to_string())?;
    match state
        .reply(owner, task_id, &question, "reply-1", "this way")
        .await
        .map_err(|error| error.to_string())?
    {
        ReplyOutcome::Recorded(_) => {}
        _ => return Err("the operator reply was not recorded".to_owned()),
    }
    match state
        .reply(owner, task_id, &question, "reply-1", "this way")
        .await
        .map_err(|error| error.to_string())?
    {
        ReplyOutcome::Recorded(_) => {}
        _ => return Err("the replayed reply was not recognised".to_owned()),
    }
    match state
        .reply(owner, task_id, &question, "reply-1", "a different message")
        .await
        .map_err(|error| error.to_string())?
    {
        ReplyOutcome::Refused(_) => {}
        _ => return Err("a conflicting reply id was not refused".to_owned()),
    }
    // The reply woke the task; a review ends only from the operator's own pause, so
    // the question is resolved and the task is put back to waiting first.
    state
        .resolve_thread(task_id, &question, ThreadAuthor::Operator, None)
        .await
        .map_err(|error| error.to_string())?;
    state
        .append_events(task_id, &[paused()])
        .await
        .map_err(|error| error.to_string())?;
    let (_, review) = state
        .open_thread(
            task_id,
            ThreadKind::ReadyForReview,
            "Review",
            "Please review the work.",
            None,
        )
        .await
        .map_err(|error| error.to_string())?;
    match state
        .accept_review_as(owner, task_id, &review)
        .await
        .map_err(|error| error.to_string())?
    {
        AcceptOutcome::Accepted => {}
        _ => return Err("the review was not accepted".to_owned()),
    }
    match state
        .accept_review_as(owner, task_id, &review)
        .await
        .map_err(|error| error.to_string())?
    {
        AcceptOutcome::AlreadyAccepted => {}
        _ => return Err("the replayed acceptance was not recognised".to_owned()),
    }
    Ok(())
}

async fn journey(root: &Path, store: StoreSettings) -> Result<(), String> {
    let secret = uuid::Uuid::new_v4().to_string();
    let (intake, owner) = setup(root, store, &secret).await?;
    let fake = Fake::eligible();
    let body = delegation(USER_A, "session-1", "issue-1");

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
    review_and_reply(&intake, &task_id, &owner).await?;
    if task_ids(&intake).await != vec![task_id.clone()] {
        return Err("a fresh delegation founded more than one task".to_owned());
    }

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

    let foreign = delegation(USER_B, "session-2", "issue-1");
    match commit(&intake, &fake, "delivery-4", &foreign, &secret).await {
        Err(IntakeRefusal::Forbidden(_)) => {}
        _ => return Err("a non-operator was not refused".to_owned()),
    }

    let other = delegation(USER_A, "session-9", "issue-9");
    match commit(&intake, &fake, "delivery-1", &other, &secret).await {
        Err(IntakeRefusal::Rejected(_)) => {}
        _ => return Err("a conflicting delivery was not refused".to_owned()),
    }
    if task_ids(&intake).await.len() != 1 {
        return Err("a conflicting delivery founded a task".to_owned());
    }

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
    // A cold boot: a fresh store handle over the same database reads the accepted
    // task back and sees the operator's one reply, not a second from the replay.
    let reopened = TaskState::open(&intake.config, intake.settings.store.as_ref())
        .await
        .map_err(|error| error.to_string())?;
    let accepted = reopened
        .get(&task_id)
        .await
        .map_err(|error| error.to_string())?
        .is_some_and(|task| task.facts.accepted);
    if !accepted {
        return Err("a cold boot did not read the accepted task back".to_owned());
    }
    let replies = reopened
        .events(&task_id)
        .await
        .map_err(|error| error.to_string())?
        .iter()
        .filter(|(_, event)| {
            matches!(event, TaskHistoryEvent::ThreadMessagePosted { id: Some(id), .. } if id == "reply-1")
        })
        .count();
    if replies != 1 {
        return Err(format!(
            "the reply appears {replies} times after the replay"
        ));
    }
    Ok(())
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

// The same journey on the external store, in a schema of its own so the destructive
// fixture reset can never touch a shared database (the ALT-84 lesson). The store's
// connection names the schema through `options=-csearch_path`, so the ledger and the
// installation the intake opens read the same isolated schema as the task log.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn intake_journey_postgres() {
    use sqlx::postgres::PgConnectOptions;
    let Ok(url) = env::var("ALTITUDE_TEST_POSTGRES") else {
        return;
    };
    let admin = sqlx::PgPool::connect(&url)
        .await
        .expect("the fixture server");
    let schema = format!("altitude_alt112_intake_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await
        .expect("a fixture schema");
    let separator = if url.contains('?') { '&' } else { '?' };
    let dsn = format!("{url}{separator}options=-csearch_path%3D{schema}");
    // The DSN parses before it is handed to the intake's own connections.
    dsn.parse::<PgConnectOptions>()
        .expect("the isolated DSN is a postgres DSN");
    let variable = format!(
        "ALTITUDE_TEST_POSTGRES_ALT112_{}",
        uuid::Uuid::new_v4().simple()
    );
    // SAFETY: the Postgres journey runs with one thread; no other thread reads this
    // unique variable, and it is removed before the schema is dropped.
    unsafe { env::set_var(&variable, &dsn) };
    let root = tempfile::tempdir().expect("a temp root");
    let result = journey(
        root.path(),
        StoreSettings {
            kind: StoreKind::Postgres,
            url_env: Some(variable.clone()),
        },
    )
    .await;
    unsafe { env::remove_var(&variable) };
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await
        .expect("the fixture schema is dropped");
    if let Err(error) = result {
        panic!("postgres intake journey: {error}");
    }
}

// A Postgres fixture for the intake regressions: one isolated schema, the store
// pointed at it through `options=-csearch_path`, and a signed operator seeded.
struct PostgresFixture {
    admin: sqlx::PgPool,
    schema: String,
    variable: String,
    root: tempfile::TempDir,
    intake: LinearIntake,
    owner: String,
    secret: String,
}

impl PostgresFixture {
    async fn cursor_task(&self, session: &str) -> Option<String> {
        self.intake
            .ledger
            .as_ref()
            .expect("an external store")
            .report_for_admission(WORKSPACE, &self.owner, session)
            .await
            .expect("read the ledger")
    }

    async fn cleanup(self) {
        let PostgresFixture {
            admin,
            schema,
            variable,
            root,
            intake,
            ..
        } = self;
        drop(intake);
        drop(root);
        unsafe { env::remove_var(&variable) };
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&admin)
            .await
            .expect("the fixture schema is dropped");
    }
}

async fn postgres_fixture() -> Option<PostgresFixture> {
    use sqlx::postgres::PgConnectOptions;
    let url = env::var("ALTITUDE_TEST_POSTGRES").ok()?;
    let admin = sqlx::PgPool::connect(&url)
        .await
        .expect("the fixture server");
    let schema = format!("altitude_alt112_intake_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await
        .expect("a fixture schema");
    let separator = if url.contains('?') { '&' } else { '?' };
    let dsn = format!("{url}{separator}options=-csearch_path%3D{schema}");
    dsn.parse::<PgConnectOptions>()
        .expect("the isolated DSN is a postgres DSN");
    let variable = format!(
        "ALTITUDE_TEST_POSTGRES_ALT112_{}",
        uuid::Uuid::new_v4().simple()
    );
    // SAFETY: the Postgres regression tests run with one thread; the variable is
    // unique to this fixture and removed before the schema is dropped.
    unsafe { env::set_var(&variable, &dsn) };
    let root = tempfile::tempdir().expect("a temp root");
    let secret = uuid::Uuid::new_v4().to_string();
    let store = StoreSettings {
        kind: StoreKind::Postgres,
        url_env: Some(variable.clone()),
    };
    let (intake, owner) = setup(root.path(), store, &secret)
        .await
        .expect("the postgres intake");
    Some(PostgresFixture {
        admin,
        schema,
        variable,
        root,
        intake,
        owner,
        secret,
    })
}

// A ledger write refused after the task is already durable is the crash window the
// review named.
async fn refuse_ledger(admin: &sqlx::PgPool, schema: &str) {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION {schema}.refuse_ledger() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'refuse the ledger write'; END $$"
    )))
    .execute(admin)
    .await
    .expect("a refusing function");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE TRIGGER refuse_ledger BEFORE INSERT OR UPDATE ON {schema}.linear_ledger \
         FOR EACH ROW EXECUTE FUNCTION {schema}.refuse_ledger()"
    )))
    .execute(admin)
    .await
    .expect("a refusing trigger");
}

async fn allow_ledger(admin: &sqlx::PgPool, schema: &str) {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP TRIGGER refuse_ledger ON {schema}.linear_ledger"
    )))
    .execute(admin)
    .await
    .expect("drop the trigger");
}

// The crash window the review named: the task is durable, then the cursor seed is
// refused. The exact retry must recover the cursor rather than answering Replayed
// with no reporting.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_seed_refused_after_the_task_is_durable_is_recovered_by_the_exact_retry() {
    let Some(fixture) = postgres_fixture().await else {
        return;
    };
    refuse_ledger(&fixture.admin, &fixture.schema).await;

    let secret = fixture.secret.clone();
    let fake = Fake::eligible();
    let body = delegation(USER_A, "session-1", "issue-1");
    match commit(&fixture.intake, &fake, "delivery-1", &body, &secret).await {
        Err(IntakeRefusal::Unavailable(_)) => {}
        Ok(_) => panic!("a refused seed should not be acknowledged"),
        Err(_) => panic!("a refused seed should be unavailable"),
    }
    assert_eq!(task_ids(&fixture.intake).await.len(), 1);
    assert_eq!(fixture.cursor_task("session-1").await, None);

    allow_ledger(&fixture.admin, &fixture.schema).await;
    let task_id = match commit(&fixture.intake, &fake, "delivery-1", &body, &secret)
        .await
        .map_err(reason)
        .expect("the retry is accepted")
    {
        IntakeOutcome::Replayed { task_id } => task_id,
        IntakeOutcome::Committed { .. } => panic!("the exact retry founded a second task"),
        IntakeOutcome::Ignored { .. } => panic!("the exact retry was ignored"),
    };
    assert_eq!(
        fixture.cursor_task("session-1").await.as_deref(),
        Some(task_id.as_str())
    );
    assert_eq!(task_ids(&fixture.intake).await, vec![task_id]);
    fixture.cleanup().await;
}

// After the cursor seed failed and the task settled, a new delivery id for the same
// session is still the session's own task: the durable session admission answers it,
// not the cursor and not the active issue binding.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_delivery_after_a_failed_seed_and_completion_does_not_found_a_second_task() {
    let Some(fixture) = postgres_fixture().await else {
        return;
    };
    refuse_ledger(&fixture.admin, &fixture.schema).await;
    let secret = fixture.secret.clone();
    let fake = Fake::eligible();
    let body = delegation(USER_A, "session-1", "issue-1");
    match commit(&fixture.intake, &fake, "delivery-1", &body, &secret).await {
        Err(IntakeRefusal::Unavailable(_)) => {}
        _ => panic!("a refused seed should be unavailable"),
    }
    let tasks = task_ids(&fixture.intake).await;
    assert_eq!(tasks.len(), 1);
    assert_eq!(fixture.cursor_task("session-1").await, None);
    allow_ledger(&fixture.admin, &fixture.schema).await;
    fixture
        .intake
        .state
        .append_events(
            &tasks[0],
            &[TaskHistoryEvent::TaskCompleted {
                execution_status: TaskExecutionStatus::Completed,
            }],
        )
        .await
        .expect("complete the task");

    let task_id = match commit(&fixture.intake, &fake, "delivery-2", &body, &secret)
        .await
        .map_err(reason)
        .expect("the redelivery is accepted")
    {
        IntakeOutcome::Replayed { task_id } => task_id,
        IntakeOutcome::Committed { .. } => panic!("a redelivery founded a second task"),
        IntakeOutcome::Ignored { .. } => panic!("a redelivery was ignored"),
    };
    assert_eq!(task_id, tasks[0]);
    assert_eq!(task_ids(&fixture.intake).await, tasks);
    fixture.cleanup().await;
}

// A second operator delegating the same issue must not be answered with the first
// operator's active task.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_operator_does_not_capture_an_active_session_task() {
    let Some(fixture) = postgres_fixture().await else {
        return;
    };
    let secret = fixture.secret.clone();
    let fake = Fake::eligible();
    let body = delegation(USER_A, "session-a", "issue-1");
    let IntakeOutcome::Committed { task_id: first } =
        commit(&fixture.intake, &fake, "delivery-a", &body, &secret)
            .await
            .map_err(reason)
            .expect("owner A's delegation")
    else {
        panic!("owner A did not commit")
    };
    let owner_b = second_owner(fixture.root.path());
    seed_operator(&fixture.intake.config, &owner_b, USER_B);
    let other = delegation(USER_B, "session-b", "issue-1");
    match commit(&fixture.intake, &fake, "delivery-b", &other, &secret).await {
        // A refusal is acceptable — the issue is another operator's — but never
        // owner A's task.
        Ok(IntakeOutcome::Committed { task_id }) | Ok(IntakeOutcome::Replayed { task_id }) => {
            assert_ne!(task_id, first, "owner B captured owner A's task");
        }
        Ok(IntakeOutcome::Ignored { .. }) => panic!("owner B's delegation was ignored"),
        Err(_) => {}
    }
    assert_eq!(task_ids(&fixture.intake).await, vec![first]);
    fixture.cleanup().await;
}

// A redelegation that reuses the operator's active task must bind its new session in
// the same transaction, so a failed cursor seed and a later completion cannot let a
// different delivery id for that session found a second task.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reused_active_task_binds_its_new_session_even_when_the_seed_fails() {
    let Some(fixture) = postgres_fixture().await else {
        return;
    };
    let secret = fixture.secret.clone();
    let fake = Fake::eligible();
    let first = delegation(USER_A, "session-1", "issue-1");
    let IntakeOutcome::Committed { task_id: task } =
        commit(&fixture.intake, &fake, "delivery-1", &first, &secret)
            .await
            .map_err(reason)
            .expect("the first delegation")
    else {
        panic!("the first delegation did not commit")
    };

    // The redelegation reuses the active task, and its cursor seed is refused.
    refuse_ledger(&fixture.admin, &fixture.schema).await;
    let redelegate = delegation(USER_A, "session-2", "issue-1");
    match commit(&fixture.intake, &fake, "delivery-2", &redelegate, &secret).await {
        Err(IntakeRefusal::Unavailable(_)) => {}
        _ => panic!("a refused seed should be unavailable"),
    }
    assert_eq!(task_ids(&fixture.intake).await, vec![task.clone()]);
    allow_ledger(&fixture.admin, &fixture.schema).await;
    fixture
        .intake
        .state
        .append_events(
            &task,
            &[TaskHistoryEvent::TaskCompleted {
                execution_status: TaskExecutionStatus::Completed,
            }],
        )
        .await
        .expect("complete the task");

    // The reused session's new delivery id is the same task.
    let task_id = match commit(&fixture.intake, &fake, "delivery-3", &redelegate, &secret)
        .await
        .map_err(reason)
        .expect("the redelivery is accepted")
    {
        IntakeOutcome::Replayed { task_id } => task_id,
        IntakeOutcome::Committed { .. } => panic!("the reused session founded a second task"),
        IntakeOutcome::Ignored { .. } => panic!("the redelivery was ignored"),
    };
    assert_eq!(task_id, task);
    assert_eq!(task_ids(&fixture.intake).await, vec![task]);
    fixture.cleanup().await;
}

// A task admitted before the session table existed has no admission row; its owner
// must still redelegate it rather than being refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pre_migration_active_task_is_still_reused_by_its_owner() {
    let Some(fixture) = postgres_fixture().await else {
        return;
    };
    let secret = fixture.secret.clone();
    let fake = Fake::eligible();
    let first = delegation(USER_A, "session-1", "issue-1");
    let IntakeOutcome::Committed { task_id: task } =
        commit(&fixture.intake, &fake, "delivery-1", &first, &secret)
            .await
            .map_err(reason)
            .expect("the first delegation")
    else {
        panic!("the first delegation did not commit")
    };
    // A task founded before the session table existed has no admission row.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DELETE FROM {}.tracker_session_admission",
        fixture.schema
    )))
    .execute(&fixture.admin)
    .await
    .expect("clear the session rows");

    let redelegate = delegation(USER_A, "session-2", "issue-1");
    let task_id = match commit(&fixture.intake, &fake, "delivery-2", &redelegate, &secret)
        .await
        .map_err(reason)
        .expect("the redelegation is accepted")
    {
        IntakeOutcome::Replayed { task_id } => task_id,
        IntakeOutcome::Committed { .. } => panic!("a pre-migration task was not reused"),
        IntakeOutcome::Ignored { .. } => panic!("the redelegation was ignored"),
    };
    assert_eq!(task_id, task);
    assert_eq!(task_ids(&fixture.intake).await, vec![task]);
    fixture.cleanup().await;
}

// Two delivery ids for one session, at once: the store's binding and the ledger's
// advisory lock must converge on one task and one cursor.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_distinct_delivery_ids_for_one_session_found_one_task_and_cursor() {
    let Some(fixture) = postgres_fixture().await else {
        return;
    };
    let secret = fixture.secret.clone();
    let fake = Fake::eligible();
    let body = delegation(USER_A, "session-1", "issue-1");
    let (left, right) = tokio::join!(
        commit(&fixture.intake, &fake, "delivery-a", &body, &secret),
        commit(&fixture.intake, &fake, "delivery-b", &body, &secret),
    );
    let task = |outcome: Result<IntakeOutcome, String>| match outcome {
        Ok(IntakeOutcome::Committed { task_id }) | Ok(IntakeOutcome::Replayed { task_id }) => {
            task_id
        }
        Ok(IntakeOutcome::Ignored { .. }) => panic!("a delegation was ignored"),
        Err(_) => panic!("a delegation was refused"),
    };
    let negotiated = task(left.map_err(reason));
    assert_eq!(
        task(right.map_err(reason)),
        negotiated,
        "the two delivery ids must resolve to one task"
    );
    assert_eq!(task_ids(&fixture.intake).await, vec![negotiated.clone()]);
    assert_eq!(
        fixture.cursor_task("session-1").await.as_deref(),
        Some(negotiated.as_str())
    );
    fixture.cleanup().await;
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
