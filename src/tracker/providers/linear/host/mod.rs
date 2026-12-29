pub use connect::{connect, credentials_path, readiness};
pub use setup::connect_remote;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::remote::identity::write_private;
use crate::task::TaskExecutionStatus;
use crate::task::{QueuePlace, Start};
use crate::task::{TaskExecutionPauseReason, TaskHistoryEvent, Thread, ThreadKind};
use crate::tracker::host::{BoundTask, DelegatedWork};
use crate::tracker::providers::linear::automation::{LinearAutomation, is_absence};
use axum::{Router, extract::DefaultBodyLimit, routing::post};
use ledger::{IssueStateChanged, Ledger, StoredEvent};
use std::time::Instant;
use tokio::{sync::Notify, time};

mod answering;
mod connect;
mod delegation;
mod delivery;
mod intake;
mod ledger;
pub(crate) mod ledger_store;
mod records;
mod reporting;
mod setup;
mod webhook;

use ledger_store::{DurableLedger, LoadOutcome, SaveOutcome};

const STALE_DELEGATION_MS: i64 = 48 * 60 * 60 * 1000;

pub(crate) const FRESH_DELEGATION_MS: i64 = 5 * 60 * 1000;

const WEBHOOK_ROUTE: &str = "/altitude/linear/webhook";

const MAX_WEBHOOK_BYTES: usize = 1024 * 1024;

const SIGNATURE_HEADER: &str = "linear-signature";

const SETTLE: Duration = Duration::from_secs(1);

const KEEPALIVE_AFTER: Duration = Duration::from_secs(25 * 60);

const KEEPALIVE_RETRY: Duration = Duration::from_secs(60);

const QUEUE_NOTICE_INTERVAL: Duration = Duration::from_secs(300);

const NEXT_UP_NOTICE_INTERVAL: Duration = Duration::from_secs(30);

const EVENT_ATTEMPTS: usize = 3;

const UNHOOK_GRACE_MS: i64 = 60_000;

const RETRY: Duration = Duration::from_secs(10);

const RETRY_ATTEMPTS: u32 = 8;

const RETRY_CEILING: Duration = Duration::from_secs(600);

const DONE_RETENTION: Duration = Duration::from_secs(600);

const TERMINATED_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);

const MAX_DONE: usize = 512;

const MAX_TERMINATED: usize = 1024;

const WEBHOOK_MAX_AGE: Duration = Duration::from_secs(300);

/// Where the delivery queue and reporting cursor are kept. The resident writes a
/// per-boot file; a coordinator with an external store reads and writes one durable
/// document so a cold boot does not start from an empty cursor.
// The durable variant is built by the cold-boot reporting pass; the one-shot intake
// seeds the same cursor on the store today.
#[allow(dead_code)]
pub(crate) enum LedgerStore {
    File(PathBuf),
    Durable(Arc<DurableLedger>),
}

pub(crate) struct RemoteTrackerConfig {
    pub(crate) automation: Arc<LinearAutomation>,
    pub(crate) webhook_secret: Vec<u8>,
    pub(crate) oauth_client_id: String,
    pub(crate) ledger: LedgerStore,
    pub(crate) attachments_dir: PathBuf,
    pub(crate) operators_dir: PathBuf,
    pub(crate) host_label: String,
}

pub(crate) use intake::DeliveryAck;
use intake::webhook as intake_webhook;
use reporting::QueueNotice;

pub struct RemoteTracker {
    config: RemoteTrackerConfig,
    queue_notices: Mutex<HashMap<String, QueueNotice>>,
    ledger: Mutex<Ledger>,
    // The revision the in-memory ledger was read or last written at, and whether it
    // holds a change the durable store has not been told about. A file backend
    // writes on every mutation and leaves both at their defaults.
    ledger_revision: AtomicI64,
    ledger_dirty: AtomicBool,
    notify: Notify,
    // When this process started. It names the activities it publishes, so a restart
    // cannot reuse an id Linear already has and be folded into something nobody saw.
    started_at_ms: i64,
    refusals: Mutex<HashMap<String, String>>,
    delivered: AtomicBool,
}

fn failure_notice(error: &str, status: &TaskExecutionStatus) -> String {
    let (opening, closing) = match status {
        TaskExecutionStatus::Pending => (
            "**altitude could not start this task.**",
            "It never took a turn, so nothing was lost: a message here tries again.",
        ),
        _ => (
            "**altitude could not finish this task.**",
            "Take it over with ctrl-↩ in the altitude terminal and unblock it there: leaving \
             the terminal hands the work back to altitude, which carries on from where you left \
             it. A message here restarts it too, without a terminal.",
        ),
    };
    format!("{opening}\n\n{}\n\n{closing}", error.trim())
}

fn waits_on_a_person(reason: &TaskExecutionPauseReason) -> bool {
    matches!(reason, TaskExecutionPauseReason::AwaitingOperator)
}

fn pause_keeps_working(reason: &TaskExecutionPauseReason) -> bool {
    matches!(reason, TaskExecutionPauseReason::AwaitingReviewChecks)
}

fn still_working_line(
    status: &TaskExecutionStatus,
    pause_reason: Option<&TaskExecutionPauseReason>,
) -> Option<&'static str> {
    match (status, pause_reason) {
        (TaskExecutionStatus::Running, _) => Some("Still working…"),
        (TaskExecutionStatus::Pending, _) => {
            Some("Still queued; it starts when the machine has room.")
        }
        (TaskExecutionStatus::Paused, Some(reason)) if pause_keeps_working(reason) => {
            Some("Still waiting for the pull request checks to settle.")
        }
        _ => None,
    }
}

fn pause_message(
    reason: &TaskExecutionPauseReason,
    operator: &str,
    asking: Option<ThreadKind>,
) -> String {
    match (reason, asking) {
        (TaskExecutionPauseReason::AwaitingOperator, Some(ThreadKind::BlockingQuestion)) => {
            format!("Waiting for {operator} on the question.")
        }
        (TaskExecutionPauseReason::AwaitingOperator, Some(ThreadKind::ReadyForReview)) => {
            format!("Waiting for {operator} on the review.")
        }
        (TaskExecutionPauseReason::AwaitingOperator, None) => format!("Waiting for {operator}."),
        (reason, _) => format!("{} Tell {operator} what to do next.", reason.notice()),
    }
}

fn open_in(threads: &[Thread], thread_id: &str) -> bool {
    threads
        .iter()
        .any(|thread| thread.id == thread_id && thread.is_unresolved())
}

fn picking_up(operator: Option<&str>, agent: Option<&str>) -> String {
    let operator = operator.map(str::trim).filter(|name| !name.is_empty());
    let agent = agent
        .map(str::trim)
        .filter(|agent| !agent.is_empty())
        .map(agent_name)
        .filter(|agent| !agent.is_empty());
    match (operator, agent) {
        (Some(operator), Some(agent)) => format!("{operator}'s {agent} is picking up this task."),
        (None, Some(agent)) => format!("{agent} is picking up this task."),
        (Some(operator), None) => format!("{operator}'s agent is picking up this task."),
        (None, None) => "altitude is picking up this task.".to_owned(),
    }
}

fn agent_name(agent: &str) -> String {
    let mut characters = agent.chars();
    match characters.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), characters.as_str()),
        None => String::new(),
    }
}

fn persist(path: &Path, ledger: &Ledger) -> Result<(), String> {
    let text = serde_json::to_string_pretty(ledger)
        .map_err(|error| format!("could not encode the tracker ledger: {error}"))?;
    write_private(path, &text)
        .map_err(|error| format!("could not write the tracker ledger: {error}"))
}

fn stable_id(namespace: &str, discriminator: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(namespace.as_bytes());
    hasher.update(b"\0");
    hasher.update(discriminator.as_bytes());
    let hash = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&hash.as_bytes()[..16]);
    // Linear requires a v4 UUID; set the version and variant bits.
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes).to_string()
}

fn thread_reply_id(task_id: &str, thread_id: &str, body: &str) -> String {
    stable_id("reply", &format!("{task_id}:{thread_id}:{body}"))
}

fn pull_request_urls(events: &[(i64, TaskHistoryEvent)]) -> Vec<String> {
    events
        .iter()
        .filter_map(|(_, event)| match event {
            TaskHistoryEvent::PullRequestLinked { pull_request } => Some(pull_request.url.clone()),
            _ => None,
        })
        .collect()
}

fn pull_request_details(events: &[(i64, TaskHistoryEvent)]) -> Vec<String> {
    events
        .iter()
        .filter_map(|(_, event)| match event {
            TaskHistoryEvent::PullRequestLinked { pull_request } => {
                let latest = events.iter().rev().find_map(|(_, event)| match event {
                    TaskHistoryEvent::PullRequestObserved { observation }
                        if observation.pull_request_id == pull_request.id =>
                    {
                        Some(observation.summary.as_str())
                    }
                    _ => None,
                });
                Some(match latest {
                    Some(summary) => format!("{} — {summary}", pull_request.url),
                    None => pull_request.url.clone(),
                })
            }
            _ => None,
        })
        .collect()
}

fn append_pull_requests(body: &mut String, pull_requests: &[String]) {
    if pull_requests.is_empty() {
        return;
    }
    body.push_str("\n\n");
    let list = pull_requests
        .iter()
        .map(|url| format!("- {url}"))
        .collect::<Vec<_>>()
        .join("\n");
    body.push_str(&list);
}

fn accepted_body(pull_requests: &[String]) -> String {
    let mut body = "Accepted. The work is complete.".to_owned();
    append_pull_requests(&mut body, pull_requests);
    body
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_millis() as i64)
        .unwrap_or_default()
}

impl RemoteTracker {
    pub async fn open(config: RemoteTrackerConfig) -> Result<Arc<Self>, String> {
        let (ledger, revision) = match &config.ledger {
            LedgerStore::File(path) => (Ledger::load(path)?, 0),
            LedgerStore::Durable(store) => match store.load().await? {
                LoadOutcome::Found { ledger, revision } => (ledger, revision),
                LoadOutcome::Absent => (Ledger::default(), 0),
            },
        };
        Ok(Arc::new(Self {
            config,
            queue_notices: Mutex::new(HashMap::new()),
            ledger: Mutex::new(ledger),
            ledger_revision: AtomicI64::new(revision),
            ledger_dirty: AtomicBool::new(false),
            refusals: Mutex::new(HashMap::new()),
            notify: Notify::new(),
            started_at_ms: now_ms(),
            delivered: AtomicBool::new(false),
        }))
    }

    /// Write a durable-ledger change. A file backend already wrote on the mutation;
    /// a durable one is written once per pass so a cold boot does not leave a whole
    /// pass of cursor advances behind. A fenced write that lost a race reports it so
    /// the caller can retry rather than overwrite a newer cursor.
    pub(crate) async fn flush(&self) -> Result<(), String> {
        let LedgerStore::Durable(store) = &self.config.ledger else {
            return Ok(());
        };
        if !self.ledger_dirty.swap(false, Ordering::SeqCst) {
            return Ok(());
        }
        let ledger = self.lock()?.clone();
        let expected = self.ledger_revision.load(Ordering::SeqCst);
        match store.save(&ledger, expected, now_ms()).await {
            Ok(SaveOutcome::Written { revision }) => {
                self.ledger_revision.store(revision, Ordering::SeqCst);
                Ok(())
            }
            Ok(SaveOutcome::Stale { current }) => {
                self.ledger_dirty.store(true, Ordering::SeqCst);
                Err(format!(
                    "the Linear ledger changed on another host (revision {current}); retry"
                ))
            }
            Err(error) => {
                self.ledger_dirty.store(true, Ordering::SeqCst);
                Err(error)
            }
        }
    }

    pub fn webhook_router(self: &Arc<Self>) -> Router {
        Router::new()
            .route(WEBHOOK_ROUTE, post(intake_webhook))
            .layer(DefaultBodyLimit::max(MAX_WEBHOOK_BYTES))
            .with_state(Arc::clone(self))
    }

    pub fn deliver_soon(&self) {
        self.notify.notify_one();
    }

    pub async fn run(self: Arc<Self>, host: Arc<dyn DelegatedWork>) {
        // The two things that are not events, both of them once: a delegation made
        // while this machine was not listening left no webhook to find, and a session a
        // previous run was talking into may have been finished with since.
        self.recover_delegations(host.as_ref()).await;
        self.verify_sessions(host.as_ref()).await;
        loop {
            let due = self.pass(host.as_ref()).await;
            if let Err(error) = self.flush().await {
                tracing::error!(%error, "could not persist the Linear ledger");
            }
            let done_at = Instant::now();
            match due {
                Some(at) => {
                    tokio::select! {
                        _ = self.notify.notified() => {}
                        _ = time::sleep_until(at.into()) => {}
                    }
                }
                None => self.notify.notified().await,
            }
            // A burst of lines from one run is one pass after it rather than one pass
            // per line. Only a wake reaches this, so the wait costs nothing at rest.
            if let Some(rest) = SETTLE.checked_sub(done_at.elapsed()) {
                time::sleep(rest).await;
            }
        }
    }

    async fn pass(&self, host: &dyn DelegatedWork) -> Option<Instant> {
        let retry = self.process_deliveries(host).await;
        self.adopt_bound_tasks(host).await;
        let notice = self.report_queue_place(host).await;
        self.report_activity(host).await;
        let reports_failed = self.poll_reports(host).await;
        // A report the provider refused is a reason to come back: a cold pass has no
        // next tick of its own, so the deadline is the caller's. The wait is the
        // delivery retry's, bounded by the same ceiling.
        let retry = if reports_failed {
            let at = Instant::now() + RETRY;
            Some(retry.map_or(at, |held: Instant| held.min(at)))
        } else {
            retry
        };
        // Last, so whatever the passes above wrote counts as the session not being quiet.
        let keepalive = self.keep_sessions_working(host).await;
        [retry, notice, keepalive].into_iter().flatten().min()
    }

    /// One bounded pass over the durable ledger, for a coordinator that is not
    /// resident. It processes queued deliveries, adopts bound tasks and writes every
    /// pending report, then flushes the ledger so the next cold invocation reads the
    /// advanced cursor back. It returns how long the caller should wait before the
    /// next pass, when a deferred delivery or a refused report left work behind; the
    /// caller schedules the wake, because a one-shot never sleeps itself. `None` means
    /// nothing is pending and only an event (a delivery, a reply, a wake hint) should
    /// run the next pass.
    pub async fn run_once(&self, host: &dyn DelegatedWork) -> Result<Option<Duration>, String> {
        let due = self.pass(host).await;
        self.flush().await?;
        Ok(due.map(|at| at.saturating_duration_since(Instant::now())))
    }
}
