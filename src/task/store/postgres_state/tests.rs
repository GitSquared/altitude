use super::*;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use std::{env, time::Duration};
use tokio::time::sleep;

use crate::config::Config;
use crate::project::Project;
use crate::task::store::journey::{StoreKind, TaskState};
use crate::vcs::VcsProviderKind;
fn execution_failed(error: &str) -> TaskHistoryEvent {
    TaskHistoryEvent::ExecutionFailed {
        execution_status: TaskExecutionStatus::Failed,
        error: error.to_owned(),
    }
}

fn turn_started() -> TaskHistoryEvent {
    TaskHistoryEvent::TurnStarted {
        execution_status: TaskExecutionStatus::Running,
        turn_id: "turn-1".to_owned(),
        sandbox_id: "sandbox-1".to_owned(),
        execution_mode: TaskExecutionMode::Autopilot,
        answering_thread_id: None,
    }
}

fn linked(id: &str, reference: &str) -> TaskHistoryEvent {
    TaskHistoryEvent::PullRequestLinked {
        pull_request: PullRequest {
            id: id.to_owned(),
            provider: VcsProviderKind::GitHub,
            forge: "github.com".to_owned(),
            repository: "GitSquared/altitude".to_owned(),
            reference: reference.to_owned(),
            url: format!("https://github.com/GitSquared/altitude/pull/{reference}"),
        },
    }
}
fn execution_paused(reason: TaskExecutionPauseReason) -> TaskHistoryEvent {
    TaskHistoryEvent::ExecutionPaused {
        execution_status: TaskExecutionStatus::Paused,
        has_sandbox: false,
        has_capsule: false,
        execution_pause_reason: reason,
        capsule_path: String::new(),
    }
}

fn task_completed() -> TaskHistoryEvent {
    TaskHistoryEvent::TaskCompleted {
        execution_status: TaskExecutionStatus::Completed,
    }
}
async fn watch_ids(state: &TaskState) -> Vec<String> {
    state
        .list_pull_request_watches()
        .await
        .expect("the watch candidates")
        .into_iter()
        .map(|task| task.id)
        .collect()
}

fn expected_watch_ids(seeded: &[(String, bool)]) -> Vec<String> {
    seeded
        .iter()
        .rev()
        .filter(|(_, candidate)| *candidate)
        .map(|(id, _)| id.clone())
        .collect()
}

async fn seed_watch_matrix(state: &TaskState) -> Vec<(String, bool)> {
    let project = Project::new("alt90");
    let draft = || TaskDraft {
        intent: "watch a pull request".to_owned(),
        project: project.clone(),
        operator_id: "operator-1".to_owned(),
        operator_label: "Operator".to_owned(),
        host: "alt90-host".to_owned(),
        agent_kind: None,
        agent_conversation_id: None,
    };
    let mut seeded: Vec<(String, bool)> = Vec::new();
    let id = state.create(draft(), None, &[]).await.expect("a task").id;
    state
        .append_events(&id, &[linked("10", "10")])
        .await
        .expect("a link");
    seeded.push((id, true));
    let id = state.create(draft(), None, &[]).await.expect("a task").id;
    state
        .append_events(&id, &[turn_started(), linked("20", "20")])
        .await
        .expect("a run and a link");
    seeded.push((id, true));
    let id = state.create(draft(), None, &[]).await.expect("a task").id;
    state
        .append_events(
            &id,
            &[
                execution_paused(TaskExecutionPauseReason::AwaitingReviewChecks),
                linked("30", "30"),
            ],
        )
        .await
        .expect("a pause and a link");
    seeded.push((id, true));
    let id = state.create(draft(), None, &[]).await.expect("a task").id;
    state
        .append_events(
            &id,
            &[
                execution_paused(TaskExecutionPauseReason::AwaitingOperator),
                linked("40", "40"),
            ],
        )
        .await
        .expect("a pause and a link");
    seeded.push((id, true));
    let id = state.create(draft(), None, &[]).await.expect("a task").id;
    state
        .append_events(
            &id,
            &[
                execution_paused(TaskExecutionPauseReason::AwaitingLimit),
                linked("50", "50"),
            ],
        )
        .await
        .expect("a pause and a link");
    seeded.push((id, false));
    let id = state.create(draft(), None, &[]).await.expect("a task").id;
    state
        .append_events(&id, &[task_completed(), linked("60", "60")])
        .await
        .expect("a completion and a link");
    seeded.push((id, false));
    let id = state.create(draft(), None, &[]).await.expect("a task").id;
    state
        .append_events(
            &id,
            &[execution_failed("the run failed"), linked("70", "70")],
        )
        .await
        .expect("a failure and a link");
    seeded.push((id, false));
    let id = state.create(draft(), None, &[]).await.expect("a task").id;
    state
        .append_events(&id, &[turn_started(), linked("80", "80")])
        .await
        .expect("a run and a link");
    state.remove(&id).await.expect("a removal");
    seeded.push((id, false));
    let id = state.create(draft(), None, &[]).await.expect("a task").id;
    seeded.push((id, true));
    let id = state.create(draft(), None, &[]).await.expect("a task").id;
    state
        .append_events(&id, &[turn_started()])
        .await
        .expect("a run");
    seeded.push((id, true));
    let id = state.create(draft(), None, &[]).await.expect("a task").id;
    state
        .append_events(
            &id,
            &[execution_paused(TaskExecutionPauseReason::AwaitingLimit)],
        )
        .await
        .expect("a pause");
    seeded.push((id, false));
    seeded
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pull_request_watch_candidates_match_sqlite_on_postgres() {
    let root = tempfile::tempdir().expect("a temp root");
    let config = Config::at(
        root.path().join("config"),
        root.path().join("data"),
        root.path().join("cache"),
    )
    .serve();
    let sqlite = TaskState::open(
        &config,
        Some(&StoreSettings {
            kind: StoreKind::Sqlite,
            url_env: None,
        }),
    )
    .await
    .expect("a temp sqlite store");
    let sqlite_seed = seed_watch_matrix(&sqlite).await;
    assert_eq!(
        watch_ids(&sqlite).await,
        expected_watch_ids(&sqlite_seed),
        "the sqlite selector's membership and order"
    );

    let Ok(url) = env::var("ALTITUDE_TEST_POSTGRES") else {
        return;
    };
    let admin = sqlx::PgPool::connect(&url)
        .await
        .expect("the fixture server");
    let schema = format!("altitude_alt90_{}", Uuid::new_v4().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await
        .expect("a fixture schema");
    let search_path = schema.clone();
    let options: PgConnectOptions = url.parse().expect("a postgres DSN");
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .after_connect(move |connection, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "SET search_path TO {search_path}"
                )))
                .execute(connection)
                .await?;
                Ok(())
            })
        })
        .connect_with(options)
        .await
        .expect("a pool for the fixture schema");
    sqlx::raw_sql(include_str!("../postgres_schema.sql"))
        .execute(&pool)
        .await
        .expect("the fixture schema");
    let postgres = TaskState::Postgres(PostgresState { pool: pool.clone() });
    let postgres_seed = seed_watch_matrix(&postgres).await;
    let observed = watch_ids(&postgres).await;
    let expected = expected_watch_ids(&postgres_seed);
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await
        .expect("the fixture schema is dropped");
    assert_eq!(
        observed, expected,
        "the postgres selector's membership and order"
    );
}
fn shown(snapshot: &str) -> TaskHistoryEvent {
    TaskHistoryEvent::PullRequestsShown {
        pull_requests: snapshot.to_owned(),
        is_nudge: false,
    }
}

fn shown_snapshots(events: &[(i64, TaskHistoryEvent)]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|(_, event)| match event {
            TaskHistoryEvent::PullRequestsShown { pull_requests, .. } => {
                Some(pull_requests.as_str())
            }
            _ => None,
        })
        .collect()
}

fn look_draft(host: &str) -> TaskDraft {
    TaskDraft {
        intent: "watch a pull request".to_owned(),
        project: Project::new("alt91"),
        operator_id: "operator-1".to_owned(),
        operator_label: "Operator".to_owned(),
        host: host.to_owned(),
        agent_kind: None,
        agent_conversation_id: None,
    }
}

async fn seed_linked_running(state: &TaskState, reference: &str) -> String {
    let id = state
        .create(look_draft("alt91-host"), None, &[])
        .await
        .expect("a task")
        .id;
    state
        .append_events(&id, &[turn_started(), linked(reference, reference)])
        .await
        .expect("a run and a link");
    id
}

async fn look_outcomes(state: &TaskState) -> Vec<String> {
    let mut outcomes = Vec::new();

    let eligible = seed_linked_running(state, "10").await;
    let ended = state
        .record_pull_request_look(&eligible, |_, _| vec![shown("one")])
        .await
        .expect("a look");
    outcomes.push(format!(
        "eligible:{}:{:?}",
        ended.is_some(),
        shown_snapshots(&state.events(&eligible).await.expect("history"))
    ));

    let ended = state
        .record_pull_request_look(&eligible, |_, _| Vec::new())
        .await
        .expect("a look");
    outcomes.push(format!("no-op:{}", ended.is_some()));

    let ended = state
        .record_pull_request_look("alt91-missing", |_, _| vec![shown("x")])
        .await
        .expect("a look");
    outcomes.push(format!("missing:{}", ended.is_some()));

    let unlinked = state
        .create(look_draft("alt91-host"), None, &[])
        .await
        .expect("a task")
        .id;
    state
        .append_events(&unlinked, &[turn_started()])
        .await
        .expect("a run");
    let ended = state
        .record_pull_request_look(&unlinked, |_, _| vec![shown("x")])
        .await
        .expect("a look");
    outcomes.push(format!(
        "unlinked:{}:{:?}",
        ended.is_some(),
        shown_snapshots(&state.events(&unlinked).await.expect("history"))
    ));

    let removed = seed_linked_running(state, "20").await;
    state.remove(&removed).await.expect("a removal");
    let ended = state
        .record_pull_request_look(&removed, |_, _| vec![shown("x")])
        .await
        .expect("a look");
    outcomes.push(format!(
        "removed:{}:{:?}",
        ended.is_some(),
        shown_snapshots(&state.events(&removed).await.expect("history"))
    ));

    let accepted = seed_linked_running(state, "30").await;
    state
        .append_events(&accepted, &[task_completed()])
        .await
        .expect("a completion");
    let ended = state
        .record_pull_request_look(&accepted, |_, _| vec![shown("x")])
        .await
        .expect("a look");
    outcomes.push(format!(
        "accepted:{}:{:?}",
        ended.is_some(),
        shown_snapshots(&state.events(&accepted).await.expect("history"))
    ));

    let ordered = seed_linked_running(state, "40").await;
    let ended = state
        .record_pull_request_look(&ordered, |_, _| vec![shown("first"), shown("second")])
        .await
        .expect("a look");
    outcomes.push(format!(
        "ordered:{}:{:?}",
        ended.is_some(),
        shown_snapshots(&state.events(&ordered).await.expect("history"))
    ));

    outcomes
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pull_request_look_matches_sqlite_on_postgres() {
    let root = tempfile::tempdir().expect("a temp root");
    let config = Config::at(
        root.path().join("config"),
        root.path().join("data"),
        root.path().join("cache"),
    )
    .serve();
    let sqlite = TaskState::open(
        &config,
        Some(&StoreSettings {
            kind: StoreKind::Sqlite,
            url_env: None,
        }),
    )
    .await
    .expect("a temp sqlite store");
    let sqlite_outcomes = look_outcomes(&sqlite).await;
    let expected = [
        "eligible:true:[\"one\"]",
        "no-op:false",
        "missing:false",
        "unlinked:false:[]",
        "removed:false:[]",
        "accepted:false:[]",
        "ordered:true:[\"first\", \"second\"]",
    ];
    assert_eq!(sqlite_outcomes, expected, "the sqlite look outcomes");

    let Some((admin, schema, postgres)) = isolated_postgres().await else {
        return;
    };
    let postgres_outcomes = look_outcomes(&postgres).await;
    drop_schema(&admin, &schema).await;
    assert_eq!(postgres_outcomes, expected, "the postgres look outcomes");
}

fn show_once(_task: &Task, history: &[(i64, TaskHistoryEvent)]) -> Vec<TaskHistoryEvent> {
    if history
        .iter()
        .any(|(_, event)| matches!(event, TaskHistoryEvent::PullRequestsShown { .. }))
    {
        Vec::new()
    } else {
        vec![shown("one")]
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_pull_request_looks_signal_once_on_postgres() {
    use std::{
        sync::{Mutex, mpsc},
        time::Duration,
    };
    use tokio::{spawn, sync::oneshot, task::block_in_place, time::timeout};

    const LIMIT: Duration = Duration::from_secs(10);

    let Some((admin, schema, postgres)) = isolated_postgres().await else {
        return;
    };

    let id = seed_linked_running(&postgres, "50").await;
    let (left, right) = tokio::join!(
        postgres.record_pull_request_look(&id, show_once),
        postgres.record_pull_request_look(&id, show_once),
    );
    let ended = [left.expect("a look"), right.expect("a look")];
    assert_eq!(
        ended.iter().filter(|task| task.is_some()).count(),
        1,
        "only the first identical look signals"
    );
    let events = postgres.events(&id).await.expect("history");
    assert_eq!(
        shown_snapshots(&events),
        ["one"],
        "the snapshot is recorded once"
    );

    let id = seed_linked_running(&postgres, "60").await;
    let (snapshot_tx, snapshot_rx) = oneshot::channel();
    let (continue_tx, continue_rx) = mpsc::channel();
    let gated = postgres.clone();
    let gated_id = id.clone();
    let loser = spawn(async move {
        let first = Mutex::new(Some((snapshot_tx, continue_rx)));
        let observations = Mutex::new(Vec::new());
        let result = gated
            .record_pull_request_look(&gated_id, |_, history| {
                let seen = shown_snapshots(history);
                observations
                    .lock()
                    .expect("recorded callback histories")
                    .push(
                        seen.iter()
                            .map(|value| (*value).to_owned())
                            .collect::<Vec<_>>(),
                    );

                let first = first.lock().expect("first callback gate").take();
                if let Some((snapshot_tx, continue_rx)) = first {
                    snapshot_tx.send(()).expect("the fixture writer is waiting");
                    block_in_place(|| {
                        continue_rx
                            .recv_timeout(LIMIT)
                            .expect("the fixture writer committed");
                    });
                    assert!(
                        seen.is_empty(),
                        "the first read precedes the competing write"
                    );
                    vec![shown("stale")]
                } else if seen == ["winner"] {
                    vec![shown("recomputed")]
                } else {
                    Vec::new()
                }
            })
            .await;
        (
            result,
            observations.into_inner().expect("callback histories"),
        )
    });

    timeout(LIMIT, snapshot_rx)
        .await
        .expect("the first callback starts within the deadline")
        .expect("the first callback has its snapshot");
    let winner = timeout(
        LIMIT,
        postgres.record_pull_request_look(&id, |_, _| vec![shown("winner")]),
    )
    .await
    .expect("the competing write finishes within the deadline")
    .expect("the competing look commits");
    continue_tx.send(()).expect("the first callback is waiting");
    let (result, histories) = timeout(LIMIT, loser)
        .await
        .expect("the stale look finishes within the deadline")
        .expect("the stale look task did not panic");
    let events = postgres.events(&id).await.expect("history");

    drop_schema(&admin, &schema).await;
    assert!(winner.is_some(), "the competing look signals");
    assert!(result.expect("the stale look retries").is_some());
    assert_eq!(histories, [vec![], vec!["winner".to_owned()]]);
    assert_eq!(
        shown_snapshots(&events),
        ["winner", "recomputed"],
        "the stale decision never persists; the retry used the new history"
    );
}
fn thread_draft() -> TaskDraft {
    TaskDraft {
        intent: "resolve a task's question thread".to_owned(),
        project: Project::new("alt92"),
        operator_id: "operator-1".to_owned(),
        operator_label: "Operator".to_owned(),
        host: "alt92-host".to_owned(),
        agent_kind: None,
        agent_conversation_id: None,
    }
}

async fn task_thread_outcomes(state: &TaskState) -> Vec<String> {
    let mut outcomes = Vec::new();

    let open = state
        .create(thread_draft(), None, &[])
        .await
        .expect("a task")
        .id;
    let (_, open_thread) = state
        .open_thread(
            &open,
            ThreadKind::BlockingQuestion,
            "A question",
            "Ask",
            None,
        )
        .await
        .expect("a thread");
    let found = state
        .task_for_thread(&open, &open_thread)
        .await
        .expect("a lookup");
    outcomes.push(format!("open:{}", found.is_some()));

    let found = state
        .task_for_thread(&open, "alt92-unknown")
        .await
        .expect("a lookup");
    outcomes.push(format!("unknown:{}", found.is_some()));

    let found = state
        .task_for_thread("alt92-missing", &open_thread)
        .await
        .expect("a lookup");
    outcomes.push(format!("missing-task:{}", found.is_some()));

    let other = state
        .create(thread_draft(), None, &[])
        .await
        .expect("a task")
        .id;
    let found = state
        .task_for_thread(&other, &open_thread)
        .await
        .expect("a lookup");
    outcomes.push(format!("wrong-task:{}", found.is_some()));

    let resolved = state
        .create(thread_draft(), None, &[])
        .await
        .expect("a task")
        .id;
    let (_, resolved_thread) = state
        .open_thread(
            &resolved,
            ThreadKind::BlockingQuestion,
            "A question",
            "Ask",
            None,
        )
        .await
        .expect("a thread");
    state
        .resolve_thread(&resolved, &resolved_thread, ThreadAuthor::Operator, None)
        .await
        .expect("a resolution");
    let found = state
        .task_for_thread(&resolved, &resolved_thread)
        .await
        .expect("a lookup");
    outcomes.push(format!("resolved:{}", found.is_some()));

    let ghost = state
        .create(thread_draft(), None, &[])
        .await
        .expect("a task")
        .id;
    state
        .append_events(
            &ghost,
            &[
                TaskHistoryEvent::ThreadMessagePosted {
                    thread_id: "alt92-ghost".to_owned(),
                    author: ThreadAuthor::Operator,
                    body: "nobody opened this".to_owned(),
                    id: None,
                },
                TaskHistoryEvent::ThreadResolved {
                    thread_id: "alt92-ghost".to_owned(),
                    by: ThreadAuthor::Operator,
                    resolving_message_id: None,
                },
            ],
        )
        .await
        .expect("a ghost thread");
    let found = state
        .task_for_thread(&ghost, "alt92-ghost")
        .await
        .expect("a lookup");
    outcomes.push(format!("ghost:{}", found.is_some()));

    let removed = state
        .create(thread_draft(), None, &[])
        .await
        .expect("a task")
        .id;
    let (_, removed_thread) = state
        .open_thread(
            &removed,
            ThreadKind::BlockingQuestion,
            "A question",
            "Ask",
            None,
        )
        .await
        .expect("a thread");
    state.remove(&removed).await.expect("a removal");
    let found = state
        .task_for_thread(&removed, &removed_thread)
        .await
        .expect("a lookup");
    outcomes.push(format!("removed:{}", found.is_some()));

    let accepted = state
        .create(thread_draft(), None, &[])
        .await
        .expect("a task")
        .id;
    let (_, accepted_thread) = state
        .open_thread(
            &accepted,
            ThreadKind::BlockingQuestion,
            "A question",
            "Ask",
            None,
        )
        .await
        .expect("a thread");
    state
        .append_events(&accepted, &[task_completed()])
        .await
        .expect("a completion");
    let found = state
        .task_for_thread(&accepted, &accepted_thread)
        .await
        .expect("a lookup");
    outcomes.push(format!("accepted:{}", found.is_some()));

    outcomes
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task_for_thread_matches_sqlite_on_postgres() {
    let root = tempfile::tempdir().expect("a temp root");
    let config = Config::at(
        root.path().join("config"),
        root.path().join("data"),
        root.path().join("cache"),
    )
    .serve();
    let sqlite = TaskState::open(
        &config,
        Some(&StoreSettings {
            kind: StoreKind::Sqlite,
            url_env: None,
        }),
    )
    .await
    .expect("a temp sqlite store");
    let sqlite_outcomes = task_thread_outcomes(&sqlite).await;
    let expected = [
        "open:true",
        "unknown:false",
        "missing-task:false",
        "wrong-task:false",
        "resolved:true",
        "ghost:false",
        "removed:true",
        "accepted:true",
    ];
    assert_eq!(sqlite_outcomes, expected, "the sqlite lookup outcomes");

    let Some((admin, schema, postgres)) = isolated_postgres().await else {
        return;
    };
    let postgres_outcomes = task_thread_outcomes(&postgres).await;
    drop_schema(&admin, &schema).await;
    assert_eq!(postgres_outcomes, expected, "the postgres lookup outcomes");
}

fn memory_event(
    project_id: &str,
    path: &str,
    contents: Option<&str>,
    written_at_ms: i64,
) -> TaskHistoryEvent {
    TaskHistoryEvent::ProjectMemoryFileWritten {
        project_id: project_id.to_owned(),
        path: path.to_owned(),
        contents: contents.map(str::to_owned),
        written_at_ms,
    }
}

fn memory_state(files: &[ProjectMemoryFile]) -> String {
    files
        .iter()
        .map(|file| match &file.contents {
            Some(contents) => format!("{}@{}={}", file.path, file.at_ms, contents),
            None => format!("{}@{}", file.path, file.at_ms),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn memory_draft(project: &str) -> TaskDraft {
    TaskDraft {
        intent: "carry the project's memory".to_owned(),
        project: Project::new(project),
        operator_id: "operator-1".to_owned(),
        operator_label: "Operator".to_owned(),
        host: "alt93-host".to_owned(),
        agent_kind: None,
        agent_conversation_id: None,
    }
}

async fn project_memory_outcomes(state: &TaskState) -> Vec<String> {
    let project_a = state
        .create(memory_draft("alt93-a"), None, &[])
        .await
        .expect("a task")
        .id;
    state
        .append_events(
            &project_a,
            &[
                memory_event("alt93-a", "a.md", Some("newest"), 300),
                memory_event("alt93-a", "a.md", Some("older"), 100),
                memory_event("alt93-a", "docs/beta.md", Some("first"), 200),
                memory_event("alt93-a", "docs/beta.md", None, 200),
                memory_event("alt93-a", "Z.md", None, 400),
                memory_event("alt93-a", "Z.md", Some("revived"), 400),
                memory_event("alt93-a", "docs/alpha.md", Some("alpha"), 10),
                memory_event("alt93-a", "z.md", Some("zed"), 20),
            ],
        )
        .await
        .expect("memory events");

    let project_b = state
        .create(memory_draft("alt93-b"), None, &[])
        .await
        .expect("a task")
        .id;
    state
        .append_events(
            &project_b,
            &[memory_event("alt93-b", "a.md", Some("other project"), 50)],
        )
        .await
        .expect("memory events");

    let removed = state
        .create(memory_draft("alt93-removed"), None, &[])
        .await
        .expect("a task")
        .id;
    state
        .append_events(
            &removed,
            &[memory_event("alt93-removed", "kept.md", Some("kept"), 5)],
        )
        .await
        .expect("memory events");
    state.remove(&removed).await.expect("a removal");

    let accepted = state
        .create(memory_draft("alt93-accepted"), None, &[])
        .await
        .expect("a task")
        .id;
    state
        .append_events(
            &accepted,
            &[
                memory_event("alt93-accepted", "done.md", Some("done"), 5),
                task_completed(),
            ],
        )
        .await
        .expect("memory events");

    let mut outcomes = Vec::new();
    for project in [
        "alt93-a",
        "alt93-b",
        "alt93-removed",
        "alt93-accepted",
        "alt93-empty",
    ] {
        let files = state
            .project_memory_state(project)
            .await
            .expect("a memory read");
        outcomes.push(format!("{project}:{}", memory_state(&files)));
    }
    outcomes
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn project_memory_state_matches_sqlite_on_postgres() {
    let root = tempfile::tempdir().expect("a temp root");
    let config = Config::at(
        root.path().join("config"),
        root.path().join("data"),
        root.path().join("cache"),
    )
    .serve();
    let sqlite = TaskState::open(
        &config,
        Some(&StoreSettings {
            kind: StoreKind::Sqlite,
            url_env: None,
        }),
    )
    .await
    .expect("a temp sqlite store");
    let sqlite_outcomes = project_memory_outcomes(&sqlite).await;
    let expected = [
        "alt93-a:Z.md@400=revived, a.md@300=newest, docs/alpha.md@10=alpha, docs/beta.md@200, z.md@20=zed",
        "alt93-b:a.md@50=other project",
        "alt93-removed:kept.md@5=kept",
        "alt93-accepted:done.md@5=done",
        "alt93-empty:",
    ];
    assert_eq!(sqlite_outcomes, expected, "the sqlite memory state");

    let Some((admin, schema, postgres)) = isolated_postgres().await else {
        return;
    };
    let postgres_outcomes = project_memory_outcomes(&postgres).await;
    drop_schema(&admin, &schema).await;
    assert_eq!(postgres_outcomes, expected, "the postgres memory state");
}

fn control_draft(host: &str) -> TaskDraft {
    TaskDraft {
        intent: "record a control request".to_owned(),
        project: Project::new("alt94"),
        operator_id: "operator-1".to_owned(),
        operator_label: "Operator".to_owned(),
        host: host.to_owned(),
        agent_kind: None,
        agent_conversation_id: None,
    }
}

fn turn_started_on(turn_id: &str) -> TaskHistoryEvent {
    TaskHistoryEvent::TurnStarted {
        execution_status: TaskExecutionStatus::Running,
        turn_id: turn_id.to_owned(),
        sandbox_id: "alt94-sandbox".to_owned(),
        execution_mode: TaskExecutionMode::Autopilot,
        answering_thread_id: None,
    }
}

fn control_events(events: &[(i64, TaskHistoryEvent)]) -> Vec<String> {
    events
        .iter()
        .filter_map(|(_, event)| match event {
            TaskHistoryEvent::ControlRequested {
                requested_mode,
                turn_id,
            } => Some(format!("{requested_mode:?}@{turn_id}")),
            _ => None,
        })
        .collect()
}

fn started_turns(events: &[(i64, TaskHistoryEvent)]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|(_, event)| match event {
            TaskHistoryEvent::TurnStarted { turn_id, .. } => Some(turn_id.as_str()),
            _ => None,
        })
        .collect()
}
async fn request_outcome(
    state: &TaskState,
    task_id: &str,
    requested_mode: TaskExecutionMode,
    turn_id: &str,
) -> String {
    match state
        .request_control(task_id, requested_mode, turn_id)
        .await
    {
        Ok(task) => {
            let events = state.events(task_id).await.expect("history");
            format!(
                "ok:controls={:?}:status={:?}:claimed={}:started={:?}",
                control_events(&events),
                task.facts.execution_status,
                task.facts.active_start_claim().is_some(),
                started_turns(&events),
            )
        }
        Err(_) => "err".to_owned(),
    }
}

async fn control_request_outcomes(state: &TaskState) -> Vec<String> {
    let existing = state
        .create(control_draft("alt94-host"), None, &[])
        .await
        .expect("a task")
        .id;
    state
        .append_events(&existing, &[turn_started_on("alt94-turn-1")])
        .await
        .expect("a run");
    let existing = request_outcome(
        state,
        &existing,
        TaskExecutionMode::Operator,
        "alt94-turn-1",
    )
    .await;

    let other = state
        .create(control_draft("alt94-host"), None, &[])
        .await
        .expect("a task")
        .id;
    state
        .append_events(&other, &[turn_started_on("alt94-turn-2")])
        .await
        .expect("a run");
    let other = request_outcome(state, &other, TaskExecutionMode::Autopilot, "alt94-turn-2").await;

    let missing = request_outcome(
        state,
        "alt94-missing",
        TaskExecutionMode::Operator,
        "alt94-turn-1",
    )
    .await;

    let removed = state
        .create(control_draft("alt94-host"), None, &[])
        .await
        .expect("a task")
        .id;
    state
        .append_events(&removed, &[turn_started_on("alt94-turn-3")])
        .await
        .expect("a run");
    state.remove(&removed).await.expect("a removal");
    let removed =
        request_outcome(state, &removed, TaskExecutionMode::Operator, "alt94-turn-3").await;

    vec![
        format!("existing:{existing}"),
        format!("other-mode:{other}"),
        format!("missing:{missing}"),
        format!("removed:{removed}"),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn control_request_outcomes_match_sqlite_on_postgres() {
    let root = tempfile::tempdir().expect("a temp root");
    let config = Config::at(
        root.path().join("config"),
        root.path().join("data"),
        root.path().join("cache"),
    )
    .serve();
    let sqlite = TaskState::open(
        &config,
        Some(&StoreSettings {
            kind: StoreKind::Sqlite,
            url_env: None,
        }),
    )
    .await
    .expect("a temp sqlite store");
    let sqlite_outcomes = control_request_outcomes(&sqlite).await;
    let expected_sqlite = [
        "existing:ok:controls=[\"Operator@alt94-turn-1\"]:status=Running:claimed=false:started=[\"alt94-turn-1\"]",
        "other-mode:ok:controls=[\"Autopilot@alt94-turn-2\"]:status=Running:claimed=false:started=[\"alt94-turn-2\"]",
        "missing:err",
        "removed:ok:controls=[\"Operator@alt94-turn-3\"]:status=Running:claimed=false:started=[\"alt94-turn-3\"]",
    ];
    assert_eq!(
        sqlite_outcomes, expected_sqlite,
        "the sqlite control requests"
    );

    let Some((admin, schema, postgres)) = isolated_postgres().await else {
        return;
    };
    let postgres_outcomes = control_request_outcomes(&postgres).await;
    drop_schema(&admin, &schema).await;
    let expected_postgres = [
        "existing:ok:controls=[\"Operator@alt94-turn-1\"]:status=Running:claimed=false:started=[\"alt94-turn-1\"]",
        "other-mode:ok:controls=[\"Autopilot@alt94-turn-2\"]:status=Running:claimed=false:started=[\"alt94-turn-2\"]",
        "missing:err",
        "removed:err",
    ];
    assert_eq!(
        postgres_outcomes, expected_postgres,
        "the postgres control requests"
    );
}

fn operator_input_draft(host: &str) -> TaskDraft {
    TaskDraft {
        intent: "do the work".to_owned(),
        project: Project::new("alt95"),
        operator_id: "operator-1".to_owned(),
        operator_label: "Operator".to_owned(),
        host: host.to_owned(),
        agent_kind: None,
        agent_conversation_id: None,
    }
}

fn cue_inputs(events: &[(i64, TaskHistoryEvent)]) -> Vec<String> {
    events
        .iter()
        .filter_map(|(_, event)| match event {
            TaskHistoryEvent::Steer { cue } | TaskHistoryEvent::Wake { cue } => {
                cue.input().map(|input| {
                    format!(
                        "{}|{}",
                        input.body,
                        input.external_id.as_deref().unwrap_or("-")
                    )
                })
            }
            _ => None,
        })
        .collect()
}

fn opening_bodies(opening: &str) -> Vec<String> {
    opening
        .lines()
        .filter_map(|line| line.strip_prefix("- ["))
        .filter_map(|line| line.split_once("] ").map(|(_, body)| body.to_owned()))
        .collect()
}

fn queued_openings(events: &[(i64, TaskHistoryEvent)]) -> Vec<Vec<String>> {
    events
        .iter()
        .filter_map(|(_, event)| match event {
            TaskHistoryEvent::ExecutionQueued { opening, .. } => {
                Some(opening.as_deref().map(opening_bodies).unwrap_or_default())
            }
            _ => None,
        })
        .collect()
}

async fn input_outcome(
    state: &TaskState,
    operator: &str,
    task_id: &str,
    body: &str,
    delivery_id: Option<&str>,
) -> String {
    let existed = state.get(task_id).await.expect("task lookup").is_some();
    let before = state.events(task_id).await.expect("history before input");
    match state
        .express_operator_input_as(operator, task_id, body.to_owned(), delivery_id)
        .await
    {
        Ok(task) => {
            let events = state.events(task_id).await.expect("history");
            format!(
                "ok:status={:?}:inputs={:?}:queued={:?}:added={}",
                task.facts.execution_status,
                cue_inputs(&events),
                queued_openings(&events),
                events.len().saturating_sub(before.len()),
            )
        }
        Err(error) => {
            let after = state.events(task_id).await.expect("history after refusal");
            assert_eq!(
                serde_json::to_value(&before).expect("history before refusal"),
                serde_json::to_value(&after).expect("history after refusal"),
                "refusing an operator input must leave its history unchanged",
            );
            assert_eq!(
                state
                    .get(task_id)
                    .await
                    .expect("task lookup after refusal")
                    .is_some(),
                existed,
                "refusing an operator input must not create or remove a task",
            );
            format!(
                "err:{error}:added={}",
                after.len().saturating_sub(before.len())
            )
        }
    }
}

async fn operator_input_outcomes(state: &TaskState) -> Vec<String> {
    let mut outcomes = Vec::new();

    let running = state
        .create(operator_input_draft("alt95-host"), None, &[])
        .await
        .expect("a task")
        .id;
    state
        .append_events(&running, &[turn_started()])
        .await
        .expect("a run");
    outcomes.push(format!(
        "running:{}",
        input_outcome(state, "operator-1", &running, "steer it", None).await
    ));

    let stopped = state
        .create(operator_input_draft("alt95-host"), None, &[])
        .await
        .expect("a task")
        .id;
    state
        .append_events(
            &stopped,
            &[execution_paused(TaskExecutionPauseReason::AwaitingOperator)],
        )
        .await
        .expect("a pause");
    outcomes.push(format!(
        "stopped:{}",
        input_outcome(state, "operator-1", &stopped, "first", None).await
    ));
    outcomes.push(format!(
        "stopped-again:{}",
        input_outcome(state, "operator-1", &stopped, "second", None).await
    ));

    let wrong = state
        .create(operator_input_draft("alt95-host"), None, &[])
        .await
        .expect("a task")
        .id;
    state
        .append_events(
            &wrong,
            &[execution_paused(TaskExecutionPauseReason::AwaitingOperator)],
        )
        .await
        .expect("a pause");
    outcomes.push(format!(
        "wrong-owner:{}",
        input_outcome(state, "operator-2", &wrong, "not yours", None).await
    ));

    outcomes.push(format!(
        "missing:{}",
        input_outcome(state, "operator-1", "alt95-missing", "nowhere", None).await
    ));

    let removed = state
        .create(operator_input_draft("alt95-host"), None, &[])
        .await
        .expect("a task")
        .id;
    state
        .append_events(
            &removed,
            &[execution_paused(TaskExecutionPauseReason::AwaitingOperator)],
        )
        .await
        .expect("a pause");
    state.remove(&removed).await.expect("a removal");
    outcomes.push(format!(
        "removed:{}",
        input_outcome(state, "operator-1", &removed, "too late", None).await
    ));

    let accepted = state
        .create(operator_input_draft("alt95-host"), None, &[])
        .await
        .expect("a task")
        .id;
    state
        .append_events(
            &accepted,
            &[
                execution_paused(TaskExecutionPauseReason::AwaitingOperator),
                task_completed(),
            ],
        )
        .await
        .expect("a completion");
    outcomes.push(format!(
        "accepted:{}",
        input_outcome(state, "operator-1", &accepted, "done", None).await
    ));

    let transfer = state
        .create(operator_input_draft("alt95-host"), None, &[])
        .await
        .expect("a task")
        .id;
    state
        .append_events(
            &transfer,
            &[execution_paused(TaskExecutionPauseReason::Transfer)],
        )
        .await
        .expect("a transfer pause");
    outcomes.push(format!(
        "transfer:{}",
        input_outcome(state, "operator-1", &transfer, "handover", None).await
    ));

    let replay = state
        .create(operator_input_draft("alt95-host"), None, &[])
        .await
        .expect("a task")
        .id;
    state
        .append_events(
            &replay,
            &[execution_paused(TaskExecutionPauseReason::AwaitingOperator)],
        )
        .await
        .expect("a pause");
    outcomes.push(format!(
        "delivery-first:{}",
        input_outcome(state, "operator-1", &replay, "once", Some("alt95-delivery")).await
    ));
    outcomes.push(format!(
        "delivery-replay:{}",
        input_outcome(state, "operator-1", &replay, "once", Some("alt95-delivery")).await
    ));

    let ordered = state
        .create(operator_input_draft("alt95-host"), None, &[])
        .await
        .expect("a task")
        .id;
    state
        .append_events(&ordered, &[turn_started()])
        .await
        .expect("a run");
    let _ = input_outcome(state, "operator-1", &ordered, "prior", None).await;
    state
        .append_events(
            &ordered,
            &[
                execution_paused(TaskExecutionPauseReason::AwaitingOperator),
                TaskHistoryEvent::ThreadMessagePosted {
                    thread_id: "alt95-thread".to_owned(),
                    author: ThreadAuthor::Operator,
                    body: "in the thread".to_owned(),
                    id: None,
                },
            ],
        )
        .await
        .expect("a pause and a message");
    outcomes.push(format!(
        "ordered:{}",
        input_outcome(state, "operator-1", &ordered, "newest", None).await
    ));

    outcomes
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn operator_input_outcomes_match_sqlite_on_postgres() {
    let root = tempfile::tempdir().expect("a temp root");
    let config = Config::at(
        root.path().join("config"),
        root.path().join("data"),
        root.path().join("cache"),
    )
    .serve();
    let sqlite = TaskState::open(
        &config,
        Some(&StoreSettings {
            kind: StoreKind::Sqlite,
            url_env: None,
        }),
    )
    .await
    .expect("a temp sqlite store");
    let sqlite_outcomes = operator_input_outcomes(&sqlite).await;
    let expected = [
        "running:ok:status=Running:inputs=[\"steer it|-\"]:queued=[]:added=1",
        "stopped:ok:status=Pending:inputs=[\"first|-\"]:queued=[[\"do the work\", \"first\"]]:added=2",
        "stopped-again:ok:status=Pending:inputs=[\"first|-\", \"second|-\"]:queued=[[\"do the work\", \"first\"]]:added=1",
        "wrong-owner:err:this task is not active under your identity:added=0",
        "missing:err:this task is not active under your identity:added=0",
        "removed:err:this task is not active under your identity:added=0",
        "accepted:err:this task has already been accepted:added=0",
        "transfer:err:the task is awaiting transfer confirmation:added=0",
        "delivery-first:ok:status=Pending:inputs=[\"once|alt95-delivery\"]:queued=[[\"do the work\", \"once\"]]:added=2",
        "delivery-replay:ok:status=Pending:inputs=[\"once|alt95-delivery\"]:queued=[[\"do the work\", \"once\"]]:added=0",
        "ordered:ok:status=Pending:inputs=[\"prior|-\", \"newest|-\"]:queued=[[\"do the work\", \"prior\", \"in the thread\", \"newest\"]]:added=2",
    ];
    assert_eq!(sqlite_outcomes, expected, "the sqlite plain messages");

    let Some((admin, schema, postgres)) = isolated_postgres().await else {
        return;
    };
    let postgres_outcomes = operator_input_outcomes(&postgres).await;
    drop_schema(&admin, &schema).await;
    assert_eq!(postgres_outcomes, expected, "the postgres plain messages");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_operator_inputs_wake_once_on_postgres() {
    let Some((admin, schema, postgres)) = isolated_postgres().await else {
        return;
    };
    for round in 0..16 {
        let id = postgres
            .create(operator_input_draft("alt95-host"), None, &[])
            .await
            .expect("a task")
            .id;
        postgres
            .append_events(
                &id,
                &[execution_paused(TaskExecutionPauseReason::AwaitingOperator)],
            )
            .await
            .expect("a pause");
        let (left, right) = tokio::join!(
            postgres.express_operator_input_as("operator-1", &id, format!("left-{round}"), None,),
            postgres.express_operator_input_as("operator-1", &id, format!("right-{round}"), None,),
        );
        left.expect("the left message");
        right.expect("the right message");
        let events = postgres.events(&id).await.expect("history");
        let queued = events
            .iter()
            .filter(|(_, event)| matches!(event, TaskHistoryEvent::ExecutionQueued { .. }))
            .count();
        assert_eq!(queued, 1, "round {round}: exactly one wake queues");
        assert_eq!(
            cue_inputs(&events).len(),
            2,
            "round {round}: both messages kept"
        );
    }
    drop_schema(&admin, &schema).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handoff_stage_and_commit_fence_cold_replay_on_postgres() {
    use crate::task::store::{HandoffCommit, HandoffInspection, HandoffStage};

    let Some((admin, schema, postgres)) = isolated_postgres().await else {
        return;
    };
    let url = env::var("ALTITUDE_TEST_POSTGRES").expect("the postgres fixture DSN");
    let options: PgConnectOptions = url.parse().expect("a postgres DSN");
    let search_path = schema.clone();
    let cold_pool = PgPoolOptions::new()
        .max_connections(4)
        .after_connect(move |connection, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "SET search_path TO {search_path}"
                )))
                .execute(connection)
                .await?;
                Ok(())
            })
        })
        .connect_with(options)
        .await
        .expect("a cold pool for the fixture schema");
    let cold = TaskState::Postgres(PostgresState {
        pool: cold_pool.clone(),
    });
    let project = Project::new("alt122");
    let draft = |intent: &str| TaskDraft {
        intent: intent.to_owned(),
        project: project.clone(),
        operator_id: "operator-1".to_owned(),
        operator_label: "Operator".to_owned(),
        host: "alt122-host".to_owned(),
        agent_kind: None,
        agent_conversation_id: None,
    };
    let paused = |capsule: &str| TaskHistoryEvent::ExecutionPaused {
        execution_status: TaskExecutionStatus::Paused,
        has_sandbox: false,
        has_capsule: true,
        execution_pause_reason: TaskExecutionPauseReason::AwaitingOperator,
        capsule_path: capsule.to_owned(),
    };
    let first = postgres
        .create(draft("first"), None, &[])
        .await
        .expect("first task")
        .id;
    postgres
        .append_events(&first, &[paused("s3:first#blake3=0&length=1")])
        .await
        .expect("first pause");
    let second = postgres
        .create(draft("second"), None, &[])
        .await
        .expect("second task")
        .id;
    postgres
        .append_events(&second, &[paused("s3:second#blake3=0&length=1")])
        .await
        .expect("second pause");

    let transfer_one = "11111111-2222-4333-8444-555566667777";
    let candidate = match postgres
        .inspect_handoff("operator-1", &first, transfer_one)
        .await
        .expect("inspect first")
    {
        HandoffInspection::Candidate(candidate) => candidate,
        _ => panic!("the paused task was not ready for handoff"),
    };
    assert!(matches!(
        postgres
            .stage_handoff(&candidate, "operator-1", transfer_one)
            .await
            .expect("stage first"),
        HandoffStage::Staged { created: true }
    ));
    // A second process with the same snapshot cannot stage over the first CAS.
    assert!(matches!(
        cold.stage_handoff(&candidate, "operator-1", transfer_one)
            .await
            .expect("stale stage"),
        HandoffStage::Contended
    ));
    match cold
        .inspect_handoff("operator-1", &first, transfer_one)
        .await
        .expect("cold inspect staged")
    {
        HandoffInspection::Candidate(candidate) => assert!(candidate.already_staged),
        _ => panic!("cold replay did not see the staged handoff"),
    }
    assert!(matches!(
        cold.inspect_handoff("operator-1", &second, transfer_one)
            .await
            .expect("collision inspect"),
        HandoffInspection::Collision
    ));

    assert!(matches!(
        cold.commit_handoff("operator-1", &first, transfer_one)
            .await
            .expect("cold commit"),
        HandoffCommit::Committed { created: true }
    ));
    assert!(matches!(
        postgres
            .commit_handoff("operator-1", &first, transfer_one)
            .await
            .expect("replayed commit"),
        HandoffCommit::Committed { created: false }
    ));
    let committed = postgres.events(&first).await.expect("first events");
    assert_eq!(
        committed
            .iter()
            .filter(|(_, event)| matches!(event, TaskHistoryEvent::TransferCommitted { .. }))
            .count(),
        1
    );
    assert!(matches!(
        cold.inspect_handoff("operator-1", &first, transfer_one)
            .await
            .expect("cold inspect committed"),
        HandoffInspection::Committed
    ));
    assert!(!cold.is_kept(&first).await.expect("first removed"));
    assert!(cold.is_kept(&second).await.expect("second kept"));
    assert_eq!(
        cold.events(&second)
            .await
            .expect("second events")
            .iter()
            .filter(|(_, event)| matches!(event, TaskHistoryEvent::TransferStaged { .. }))
            .count(),
        0
    );
    let transfer_two = "22222222-3333-4444-8555-666677778888";
    let candidate = match cold
        .inspect_handoff("operator-1", &second, transfer_two)
        .await
        .expect("inspect second")
    {
        HandoffInspection::Candidate(candidate) => candidate,
        _ => panic!("the second task was not ready"),
    };
    assert!(matches!(
        cold.stage_handoff(&candidate, "operator-1", transfer_two)
            .await
            .expect("stage second"),
        HandoffStage::Staged { created: true }
    ));
    let (one, two) = tokio::join!(
        postgres.commit_handoff("operator-1", &second, transfer_two),
        cold.commit_handoff("operator-1", &second, transfer_two),
    );
    let (one, two) = (one.expect("commit one"), two.expect("commit two"));
    assert_ne!(
        matches!(one, HandoffCommit::Committed { created: true }),
        matches!(two, HandoffCommit::Committed { created: true })
    );
    assert_eq!(
        postgres
            .events(&second)
            .await
            .expect("second events")
            .iter()
            .filter(|(_, event)| matches!(event, TaskHistoryEvent::TransferCommitted { .. }))
            .count(),
        1
    );
    // Two cold invocations staging different tasks with the same UUID serialize on
    // the transfer binding: exactly one wins, the other is refused cleanly before
    // any event is written, and the loser remains recoverable with a fresh id.
    let race_one = postgres
        .create(draft("race one"), None, &[])
        .await
        .expect("race one task")
        .id;
    postgres
        .append_events(&race_one, &[paused("s3:race-one#blake3=0&length=1")])
        .await
        .expect("race one pause");
    let race_two = postgres
        .create(draft("race two"), None, &[])
        .await
        .expect("race two task")
        .id;
    postgres
        .append_events(&race_two, &[paused("s3:race-two#blake3=0&length=1")])
        .await
        .expect("race two pause");
    let race_transfer = "33333333-4444-4555-8666-777788889999";
    let one_candidate = match postgres
        .inspect_handoff("operator-1", &race_one, race_transfer)
        .await
        .expect("inspect race one")
    {
        HandoffInspection::Candidate(candidate) => candidate,
        _ => panic!("race one was not ready"),
    };
    let two_candidate = match cold
        .inspect_handoff("operator-1", &race_two, race_transfer)
        .await
        .expect("inspect race two")
    {
        HandoffInspection::Candidate(candidate) => candidate,
        _ => panic!("race two was not ready"),
    };
    let (first_stage, second_stage) = tokio::join!(
        postgres.stage_handoff(&one_candidate, "operator-1", race_transfer),
        cold.stage_handoff(&two_candidate, "operator-1", race_transfer),
    );
    let first_stage = first_stage.expect("first concurrent stage");
    let second_stage = second_stage.expect("second concurrent stage");
    assert_ne!(
        matches!(first_stage, HandoffStage::Staged { created: true }),
        matches!(second_stage, HandoffStage::Staged { created: true })
    );
    let (winner, loser) = if matches!(first_stage, HandoffStage::Staged { created: true }) {
        (&race_one, &race_two)
    } else {
        (&race_two, &race_one)
    };
    let loser_staged = postgres
        .events(loser)
        .await
        .expect("loser events")
        .iter()
        .filter(|(_, event)| matches!(event, TaskHistoryEvent::TransferStaged { .. }))
        .count();
    assert_eq!(loser_staged, 0, "the losing task wrote no staged event");
    assert!(postgres.is_kept(loser).await.expect("loser kept"));
    assert!(
        matches!(
            postgres
                .commit_handoff("operator-1", winner, race_transfer)
                .await
                .expect("commit race winner"),
            HandoffCommit::Committed { created: true }
        ),
        "the winner's handoff completes"
    );
    assert!(matches!(
        cold.inspect_handoff("operator-1", winner, race_transfer)
            .await
            .expect("recover race winner"),
        HandoffInspection::Committed
    ));
    let loser_candidate = match cold
        .inspect_handoff("operator-1", loser, "44444444-5555-4666-8777-88889999aaaa")
        .await
        .expect("inspect loser fresh id")
    {
        HandoffInspection::Candidate(candidate) => candidate,
        _ => panic!("the losing task is not stranded"),
    };
    assert!(matches!(
        cold.stage_handoff(
            &loser_candidate,
            "operator-1",
            "44444444-5555-4666-8777-88889999aaaa"
        )
        .await
        .expect("stage loser fresh id"),
        HandoffStage::Staged { created: true }
    ));

    // Two different transfer ids racing on the same paused task: the row lock and
    // revision CAS let only one stage, and the winner still commits cleanly.
    let same_task = postgres
        .create(draft("same task race"), None, &[])
        .await
        .expect("same-task race task")
        .id;
    postgres
        .append_events(&same_task, &[paused("s3:same#blake3=0&length=1")])
        .await
        .expect("same-task pause");
    let transfer_one_side = "55555555-6666-4777-8888-9999aaaabbbb";
    let transfer_two_side = "66666666-7777-4888-8999-aaaabbbbcccc";
    let one_candidate = match postgres
        .inspect_handoff("operator-1", &same_task, transfer_one_side)
        .await
        .expect("inspect same-task one")
    {
        HandoffInspection::Candidate(candidate) => candidate,
        _ => panic!("same-task one not ready"),
    };
    let two_candidate = match cold
        .inspect_handoff("operator-1", &same_task, transfer_two_side)
        .await
        .expect("inspect same-task two")
    {
        HandoffInspection::Candidate(candidate) => candidate,
        _ => panic!("same-task two not ready"),
    };
    let (one, two) = tokio::join!(
        postgres.stage_handoff(&one_candidate, "operator-1", transfer_one_side),
        cold.stage_handoff(&two_candidate, "operator-1", transfer_two_side),
    );
    let (one, two) = (
        one.expect("same-task stage one"),
        two.expect("same-task stage two"),
    );
    assert_ne!(
        matches!(one, HandoffStage::Staged { created: true }),
        matches!(two, HandoffStage::Staged { created: true })
    );
    let staged_events = postgres
        .events(&same_task)
        .await
        .expect("same-task events")
        .iter()
        .filter(|(_, event)| matches!(event, TaskHistoryEvent::TransferStaged { .. }))
        .count();
    assert_eq!(staged_events, 1);
    let winning_transfer = if matches!(one, HandoffStage::Staged { created: true }) {
        transfer_one_side
    } else {
        transfer_two_side
    };
    assert!(matches!(
        postgres
            .commit_handoff("operator-1", &same_task, winning_transfer)
            .await
            .expect("commit same-task winner"),
        HandoffCommit::Committed { created: true }
    ));

    // A competing guarded event holds the task row lock and advances the revision
    // before the stage writes: the stale candidate must lose without writing.
    let competing = postgres
        .create(draft("competing event"), None, &[])
        .await
        .expect("competing task")
        .id;
    postgres
        .append_events(&competing, &[paused("s3:competing#blake3=0&length=1")])
        .await
        .expect("competing pause");
    let competing_transfer = "77777777-8888-4999-8aaa-bbbbccccdddd";
    let candidate = match postgres
        .inspect_handoff("operator-1", &competing, competing_transfer)
        .await
        .expect("inspect competing")
    {
        HandoffInspection::Candidate(candidate) => candidate,
        _ => panic!("competing task not ready"),
    };
    let TaskState::Postgres(cold_state) = &cold else {
        panic!("cold postgres state");
    };
    let mut tx = cold_state
        .pool
        .begin()
        .await
        .expect("competing transaction");
    let _: i64 = sqlx::query_scalar("SELECT revision FROM tasks WHERE id = $1 FOR UPDATE")
        .bind(&competing)
        .fetch_one(&mut *tx)
        .await
        .expect("lock task row");
    let staging_state = postgres.clone();
    let staging_transfer = competing_transfer.to_owned();
    let staging = tokio::spawn(async move {
        staging_state
            .stage_handoff(&candidate, "operator-1", &staging_transfer)
            .await
    });
    sleep(Duration::from_millis(50)).await;
    let reply = TaskHistoryEvent::ExecutionQueued {
        execution_status: TaskExecutionStatus::Pending,
        opening: Some("operator reply".into()),
    };
    sqlx::query(
        "INSERT INTO task_event_logs (id, task_id, recorded_at_ms, payload) \
         VALUES ($1, $2, $3, $4::jsonb)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(&competing)
    .bind(now_ms())
    .bind(serde_json::to_string(&reply).expect("reply payload"))
    .execute(&mut *tx)
    .await
    .expect("competing event");
    tx.commit().await.expect("commit competing event");
    let outcome = staging.await.expect("staging task").expect("stage result");
    assert!(matches!(outcome, HandoffStage::Contended));
    assert_eq!(
        postgres
            .events(&competing)
            .await
            .expect("competing events")
            .iter()
            .filter(|(_, event)| matches!(event, TaskHistoryEvent::TransferStaged { .. }))
            .count(),
        0
    );
    assert!(postgres.is_kept(&competing).await.expect("competing kept"));

    cold_pool.close().await;
    drop_schema(&admin, &schema).await;
}

async fn isolated_postgres() -> Option<(sqlx::PgPool, String, TaskState)> {
    let Ok(url) = env::var("ALTITUDE_TEST_POSTGRES") else {
        return None;
    };
    let admin = sqlx::PgPool::connect(&url)
        .await
        .expect("the fixture server");
    let schema = format!("altitude_alt91_{}", Uuid::new_v4().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await
        .expect("a fixture schema");
    let search_path = schema.clone();
    let options: PgConnectOptions = url.parse().expect("a postgres DSN");
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .after_connect(move |connection, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "SET search_path TO {search_path}"
                )))
                .execute(connection)
                .await?;
                Ok(())
            })
        })
        .connect_with(options)
        .await
        .expect("a pool for the fixture schema");
    sqlx::raw_sql(include_str!("../postgres_schema.sql"))
        .execute(&pool)
        .await
        .expect("the fixture schema");
    Some((admin, schema, TaskState::Postgres(PostgresState { pool })))
}

async fn drop_schema(admin: &sqlx::PgPool, schema: &str) {
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(admin)
        .await
        .expect("the fixture schema is dropped");
}
