// Durable regression tests for an authenticated Linear session prompt: one delivery
// lands as one input or one reply the first time, a replay after a receipt has been
// evicted writes nothing, a replay whose timestamp has moved past a newer question
// does not answer that question, and a prompt the provider sends without a durable
// activity id is never deduplicated in the task record.
//
// They need no network and no Linear: the host is a fake `DelegatedWork` over a real
// migrated SQLite store, and a prompt is fed through the tracker's own `enqueue` and
// `process_deliveries` so the delivery ledger is exercised too.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use super::super::ledger::{Cursor, StoredEvent};
use super::*;
use crate::agent::{Activity, AgentKind};
use crate::db::Database;
use crate::remote::StartFuture;
use crate::task::{
    QueuePlace, TaskDraft, TaskExecutionPauseReason, TaskExecutionStatus, TaskHistoryEvent,
    TaskStore, Thread, ThreadAuthor, ThreadKind,
};
use crate::testkit;
use crate::tracker::host::DelegatedWork;
use crate::tracker::providers::linear::automation::LinearAutomation;
use crate::tracker::{
    BoundTask, DelegatedDiscussion, DelegatedWorkFuture, IssueCopy, TrackerStatus,
};
use tokio::sync::Barrier;

const OPERATOR: &str = "operator-1";
const TRACKER_USER: &str = "tracker-user-1";
const SESSION: &str = "session-1";
const ISSUE: &str = "issue-1";
const ACTIVITY: &str = "activity-abc";

struct FakeHost {
    store: TaskStore,
}

impl DelegatedWork for FakeHost {
    fn threads(&self, task_id: String) -> DelegatedWorkFuture<'_, Vec<Thread>> {
        Box::pin(async move {
            self.store
                .threads(&task_id)
                .await
                .map_err(|e| e.to_string())
        })
    }

    fn events(&self, task_id: String) -> DelegatedWorkFuture<'_, Vec<(i64, TaskHistoryEvent)>> {
        Box::pin(async move { self.store.events(&task_id).await.map_err(|e| e.to_string()) })
    }

    fn steer(
        &self,
        owner: String,
        task_id: String,
        message: String,
        delivery_id: Option<String>,
    ) -> DelegatedWorkFuture<'_, ()> {
        Box::pin(async move {
            let outcome = match delivery_id.as_deref() {
                Some(id) => self
                    .store
                    .express_operator_input_as(&owner, &task_id, message, Some(id))
                    .await
                    .map(|_| ()),
                None => self
                    .store
                    .express_operator_input(&task_id, message)
                    .await
                    .map(|_| ()),
            };
            outcome.map_err(|e| e.to_string())
        })
    }

    fn reply(
        &self,
        owner: String,
        task_id: String,
        thread_id: String,
        answer: String,
        reply_id: Option<String>,
    ) -> DelegatedWorkFuture<'_, ()> {
        Box::pin(async move {
            let outcome = match reply_id {
                Some(id) => self
                    .store
                    .reply_in_thread_as_idempotently(&owner, &task_id, &thread_id, &answer, &id)
                    .await
                    .map(|_| ()),
                None => self
                    .store
                    .reply_in_thread(&task_id, &thread_id, &answer)
                    .await
                    .map(|_| ()),
            };
            outcome.map_err(|e| e.to_string())
        })
    }

    fn start_issue(
        &self,
        _peer: iroh::EndpointId,
        _issue: IssueCopy,
        _label: String,
        _delegation: Option<String>,
    ) -> StartFuture<'_, String> {
        unimplemented!()
    }
    fn start_discussion(
        &self,
        _peer: iroh::EndpointId,
        _discussion: DelegatedDiscussion,
        _label: String,
    ) -> StartFuture<'_, String> {
        unimplemented!()
    }
    fn stop(
        &self,
        _task_id: String,
        _reason: TaskExecutionPauseReason,
    ) -> DelegatedWorkFuture<'_, ()> {
        unimplemented!()
    }
    fn complete(&self, _task_id: String) -> DelegatedWorkFuture<'_, ()> {
        unimplemented!()
    }
    fn record_status(
        &self,
        _task_id: String,
        _status: TrackerStatus,
    ) -> DelegatedWorkFuture<'_, ()> {
        unimplemented!()
    }
    fn resolve_thread(&self, _task_id: String, _thread_id: String) -> DelegatedWorkFuture<'_, ()> {
        unimplemented!()
    }
    fn reopen_thread(&self, _task_id: String, _thread_id: String) -> DelegatedWorkFuture<'_, ()> {
        unimplemented!()
    }
    fn react(&self, _task_id: String, _note: String) -> DelegatedWorkFuture<'_, ()> {
        unimplemented!()
    }
    fn accept(&self, _task_id: String, _thread_id: String) -> DelegatedWorkFuture<'_, ()> {
        unimplemented!()
    }
    fn is_kept(&self, _task_id: String) -> DelegatedWorkFuture<'_, bool> {
        unimplemented!()
    }
    fn bound_tasks(&self) -> DelegatedWorkFuture<'_, Vec<BoundTask>> {
        unimplemented!()
    }
    fn delegation_of(&self, _task_id: String) -> DelegatedWorkFuture<'_, Option<String>> {
        unimplemented!()
    }
    fn work_for_issue(
        &self,
        _issue_id: String,
        _delegations: Vec<String>,
    ) -> DelegatedWorkFuture<'_, Option<BoundTask>> {
        unimplemented!()
    }
    fn session_agent(&self, _task_id: String) -> DelegatedWorkFuture<'_, Option<String>> {
        unimplemented!()
    }
    fn queue_places(&self) -> DelegatedWorkFuture<'_, HashMap<String, QueuePlace>> {
        unimplemented!()
    }
    fn current_activity(&self, _task_id: String) -> DelegatedWorkFuture<'_, Option<Activity>> {
        unimplemented!()
    }
}

fn draft() -> TaskDraft {
    TaskDraft {
        intent: "prove a Linear prompt lands once".to_owned(),
        project: testkit::project("alt83-tests"),
        operator_id: OPERATOR.to_owned(),
        operator_label: "the operator".to_owned(),
        host: "test-host".to_owned(),
        agent_kind: Some(AgentKind::Pi),
        agent_conversation_id: Some("scripted-conversation".to_owned()),
    }
}

async fn store(root: &Path) -> TaskStore {
    let config = testkit::config(root);
    let database = Database::open(&config).await.expect("open database");
    TaskStore::new(&database)
}

fn tracker(root: &Path, task_id: &str) -> Arc<RemoteTracker> {
    let automation = LinearAutomation::new("token", "workspace", "app-user").expect("automation");
    let tracker = RemoteTracker::new(RemoteTrackerConfig {
        automation: Arc::new(automation),
        webhook_secret: b"secret".to_vec(),
        oauth_client_id: "client-1".to_owned(),
        storage_path: root.join("ledger.json"),
        attachments_dir: root.join("attachments"),
        operators_dir: root.join("operators"),
        host_label: "test-host".to_owned(),
    })
    .expect("tracker");
    tracker
        .upsert_report(Cursor {
            issue_id: Some(ISSUE.to_owned()),
            issue_identifier: "ALT-83".to_owned(),
            discussion: None,
            session: Some(SESSION.to_owned()),
            owner: OPERATOR.to_owned(),
            tracker_user_id: TRACKER_USER.to_owned(),
            task_id: task_id.to_owned(),
            created_at_ms: 0,
            reported_events: 0,
            finished: false,
            failed_at: None,
            failed_attempts: 0,
            last_status: None,
            unhooked_at: None,
            activities: 0,
            activity_line: None,
            session_written_at_ms: 0,
            held_message: None,
        })
        .expect("report");
    tracker
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn prompt(activity_id: Option<&str>, occurred_at_ms: i64) -> SessionEvent {
    SessionEvent {
        action: "prompted".to_owned(),
        session_id: SESSION.to_owned(),
        issue_id: Some(ISSUE.to_owned()),
        prompt_author_id: Some(TRACKER_USER.to_owned()),
        prompt_body: Some("carry on with the work".to_owned()),
        activity_id: activity_id.map(str::to_owned),
        occurred_at_ms,
        ..SessionEvent::default()
    }
}

// The id `answer_prompt` derives from the provider's activity id.
fn delivery_id(activity_id: &str) -> String {
    super::super::stable_id("linear-prompt", activity_id)
}

async fn pause(store: &TaskStore, task_id: &str) {
    store
        .append_events(
            task_id,
            &[TaskHistoryEvent::ExecutionPaused {
                execution_status: TaskExecutionStatus::Paused,
                has_sandbox: false,
                has_capsule: false,
                execution_pause_reason: TaskExecutionPauseReason::AwaitingOperator,
                capsule_path: String::new(),
            }],
        )
        .await
        .expect("pause");
}

async fn events(store: &TaskStore, task_id: &str) -> Vec<TaskHistoryEvent> {
    store
        .events(task_id)
        .await
        .expect("events")
        .into_iter()
        .map(|(_, event)| event)
        .collect()
}

fn input_deliveries(events: &[TaskHistoryEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            TaskHistoryEvent::Steer { cue } | TaskHistoryEvent::Wake { cue } => {
                cue.input().and_then(|input| input.external_id.clone())
            }
            _ => None,
        })
        .collect()
}

fn queued(events: &[TaskHistoryEvent]) -> usize {
    events
        .iter()
        .filter(|event| matches!(event, TaskHistoryEvent::ExecutionQueued { .. }))
        .count()
}

fn operator_inputs(events: &[TaskHistoryEvent]) -> usize {
    events
        .iter()
        .filter(|event| {
            matches!(
                event,
                TaskHistoryEvent::Steer { .. } | TaskHistoryEvent::Wake { .. }
            )
        })
        .count()
}

fn operator_messages_on(events: &[TaskHistoryEvent], thread_id: &str) -> usize {
    events
        .iter()
        .filter(|event| {
            matches!(
                event,
                TaskHistoryEvent::ThreadMessagePosted {
                    thread_id: id,
                    author: ThreadAuthor::Operator,
                    ..
                } if id == thread_id
            )
        })
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replayed_prompt_after_receipt_eviction_writes_nothing() {
    let root = tempfile::tempdir().expect("tempdir");
    let store = store(root.path()).await;
    let task = store.create(draft(), None, &[]).await.expect("create");
    pause(&store, &task.id).await;
    let tracker = tracker(root.path(), &task.id);
    let host = FakeHost {
        store: store.clone(),
    };

    let first = prompt(Some(ACTIVITY), now_ms());
    tracker
        .enqueue(first.dedupe_key(), StoredEvent::Session(Box::new(first)))
        .expect("enqueue");
    tracker.process_deliveries(&host).await;

    let after_first = events(&store, &task.id).await;
    assert_eq!(input_deliveries(&after_first), vec![delivery_id(ACTIVITY)]);
    assert_eq!(queued(&after_first), 1);

    // The done receipt is gone, as it is after its retention passes or a restart. The
    // same delivery enqueues again and carries the retry's own timestamp.
    tracker
        .mutate(|ledger| ledger.deliveries.clear())
        .expect("evict receipts");
    let replay = prompt(Some(ACTIVITY), now_ms() + 60_000);
    tracker
        .enqueue(replay.dedupe_key(), StoredEvent::Session(Box::new(replay)))
        .expect("enqueue replay");
    tracker.process_deliveries(&host).await;

    let after_replay = events(&store, &task.id).await;
    assert_eq!(after_replay.len(), after_first.len());
    assert_eq!(input_deliveries(&after_replay), vec![delivery_id(ACTIVITY)]);
    assert_eq!(queued(&after_replay), 1);
}

// The late-routing regression: the first delivery steered, the agent then asked a
// question, and the replay's timestamp moved past it. Re-reading the threads would
// answer that newer question; the recorded disposition must stop it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replay_does_not_answer_a_newer_question() {
    let root = tempfile::tempdir().expect("tempdir");
    let store = store(root.path()).await;
    let task = store.create(draft(), None, &[]).await.expect("create");
    pause(&store, &task.id).await;
    let tracker = tracker(root.path(), &task.id);
    let host = FakeHost {
        store: store.clone(),
    };

    let first = prompt(Some(ACTIVITY), now_ms() - 60_000);
    tracker
        .answer_prompt(&first, &host)
        .await
        .expect("first prompt");
    let (_, thread_id) = store
        .open_thread(
            &task.id,
            ThreadKind::BlockingQuestion,
            "Which way?",
            "Tell me which way to go.",
            None,
        )
        .await
        .expect("open thread");

    let replay = prompt(Some(ACTIVITY), now_ms() + 60_000);
    tracker.answer_prompt(&replay, &host).await.expect("replay");
    let after = events(&store, &task.id).await;
    assert_eq!(
        input_deliveries(&after),
        vec![delivery_id(ACTIVITY)],
        "the replay steered again"
    );
    assert_eq!(
        operator_messages_on(&after, &thread_id),
        0,
        "the replay answered a newer question"
    );
}

// The other direction: the first delivery answered an open thread and a later replay
// must not post a second answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replayed_answer_lands_once() {
    let root = tempfile::tempdir().expect("tempdir");
    let store = store(root.path()).await;
    let task = store.create(draft(), None, &[]).await.expect("create");
    let (_, thread_id) = store
        .open_thread(
            &task.id,
            ThreadKind::BlockingQuestion,
            "Which way?",
            "Tell me which way to go.",
            None,
        )
        .await
        .expect("open thread");
    pause(&store, &task.id).await;
    let tracker = tracker(root.path(), &task.id);
    let host = FakeHost {
        store: store.clone(),
    };

    let first = prompt(Some(ACTIVITY), now_ms() + 60_000);
    tracker
        .answer_prompt(&first, &host)
        .await
        .expect("first prompt");
    let after_first = events(&store, &task.id).await;
    assert_eq!(operator_messages_on(&after_first, &thread_id), 1);
    assert_eq!(
        after_first
            .iter()
            .filter(|event| matches!(
                event,
                TaskHistoryEvent::ThreadMessagePosted { id: Some(id), .. } if id == &delivery_id(ACTIVITY)
            ))
            .count(),
        1
    );

    let replay = prompt(Some(ACTIVITY), now_ms() + 180_000);
    tracker.answer_prompt(&replay, &host).await.expect("replay");
    let after = events(&store, &task.id).await;
    assert_eq!(after.len(), after_first.len());
    assert_eq!(operator_messages_on(&after, &thread_id), 1);
}

// A prompt the provider sends without an activity id has no durable identity. Two
// messages the operator meant to send as two are two, and the ledger's transient
// textual fallback is not written into the task.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prompt_without_an_activity_id_is_not_deduplicated() {
    let root = tempfile::tempdir().expect("tempdir");
    let store = store(root.path()).await;
    let task = store.create(draft(), None, &[]).await.expect("create");
    pause(&store, &task.id).await;
    let tracker = tracker(root.path(), &task.id);
    let host = FakeHost {
        store: store.clone(),
    };

    for occurred_at_ms in [now_ms(), now_ms() + 60_000] {
        let event = prompt(None, occurred_at_ms);
        tracker
            .answer_prompt(&event, &host)
            .await
            .expect("prompt without an activity id");
    }
    let after = events(&store, &task.id).await;
    assert_eq!(operator_inputs(&after), 2);
    // The first message woke the stopped task; the second steered the turn it made.
    assert_eq!(queued(&after), 1);
    assert_eq!(input_deliveries(&after), Vec::<String>::new());
}

// The same absent id on the answer side: two prompts with no durable identity each
// post their answer, because the interface's minted reply id is what records them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prompt_without_an_activity_id_answers_each_time() {
    let root = tempfile::tempdir().expect("tempdir");
    let store = store(root.path()).await;
    let task = store.create(draft(), None, &[]).await.expect("create");
    let (_, thread_id) = store
        .open_thread(
            &task.id,
            ThreadKind::BlockingQuestion,
            "Which way?",
            "Tell me which way to go.",
            None,
        )
        .await
        .expect("open thread");
    pause(&store, &task.id).await;
    let tracker = tracker(root.path(), &task.id);
    let host = FakeHost {
        store: store.clone(),
    };

    for occurred_at_ms in [now_ms() + 60_000, now_ms() + 120_000] {
        let event = prompt(None, occurred_at_ms);
        tracker
            .answer_prompt(&event, &host)
            .await
            .expect("prompt without an activity id");
    }
    let after = events(&store, &task.id).await;
    assert_eq!(operator_messages_on(&after, &thread_id), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_same_delivery_concurrently_lands_once() {
    let root = tempfile::tempdir().expect("tempdir");
    let store = store(root.path()).await;
    let task = store.create(draft(), None, &[]).await.expect("create");
    pause(&store, &task.id).await;
    let delivery = delivery_id("activity-concurrent");
    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for _ in 0..2 {
        let store = store.clone();
        let task_id = task.id.clone();
        let delivery = delivery.clone();
        let barrier = barrier.clone();
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            store
                .express_operator_input_as(
                    OPERATOR,
                    &task_id,
                    "one message".to_owned(),
                    Some(&delivery),
                )
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        }));
    }
    for handle in handles {
        handle.await.expect("join").expect("concurrent write");
    }
    let after = events(&store, &task.id).await;
    assert_eq!(input_deliveries(&after), vec![delivery]);
    assert_eq!(queued(&after), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restarted_store_recognises_the_delivery() {
    let root = tempfile::tempdir().expect("tempdir");
    let delivery = delivery_id("activity-restart");
    let task_id = {
        let store = store(root.path()).await;
        let task = store.create(draft(), None, &[]).await.expect("create");
        pause(&store, &task.id).await;
        store
            .express_operator_input_as(
                OPERATOR,
                &task.id,
                "one message".to_owned(),
                Some(&delivery),
            )
            .await
            .expect("first write");
        task.id
    };

    // A fresh process: the pool, the ledger and the receipt memory are all gone.
    let store = store(root.path()).await;
    store
        .express_operator_input_as(
            OPERATOR,
            &task_id,
            "one message".to_owned(),
            Some(&delivery),
        )
        .await
        .expect("replayed write");
    let after = events(&store, &task_id).await;
    assert_eq!(input_deliveries(&after), vec![delivery]);
    assert_eq!(queued(&after), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_input_without_a_delivery_is_recorded_as_before() {
    let root = tempfile::tempdir().expect("tempdir");
    let store = store(root.path()).await;
    let task = store.create(draft(), None, &[]).await.expect("create");
    pause(&store, &task.id).await;
    // The interface and the Iroh peer send no delivery id: two messages are two
    // messages.
    store
        .express_operator_input(&task.id, "first".to_owned())
        .await
        .expect("trusted write");
    store
        .express_operator_input_as(OPERATOR, &task.id, "second".to_owned(), None)
        .await
        .expect("peer write");
    let after = events(&store, &task.id).await;
    assert_eq!(operator_inputs(&after), 2);
}
