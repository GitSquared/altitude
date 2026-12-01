use std::{
    collections::{HashMap, HashSet},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use tokio::{sync::Mutex, time};

use serde_json::{Value, json};

use crate::{
    isolation::{IsolationEngine, WATCHER_PREFIX},
    vcs::{ProviderBatch, PullRequest, PullRequestObservation},
};

use crate::task::{TaskError, TaskRecorder, TaskRecorderError};

pub(crate) const PULL_REQUEST_POLL_INTERVAL: Duration = Duration::from_secs(30);

const READ_TIMEOUT: Duration = Duration::from_secs(60);

pub(crate) const OBSERVATION_ATTEMPTS: u32 = 5;

pub(crate) enum Look {
    Read(Vec<PullRequestObservation>),
    Unreadable,
    NotAsked,
    GivenUp(String),
}

pub(crate) struct PullRequestWatchers<E> {
    recorder: TaskRecorder<E>,
    owners: Mutex<HashMap<String, Owner>>,
    stopped: AtomicBool,
}

#[derive(Default)]
struct Owner {
    sandbox: Option<String>,
    failures: u32,
    retry_at: Option<Instant>,
}

impl<E> PullRequestWatchers<E>
where
    E: IsolationEngine + Clone + 'static,
{
    pub(crate) fn new(recorder: TaskRecorder<E>) -> Self {
        Self {
            recorder,
            owners: Mutex::new(HashMap::new()),
            stopped: AtomicBool::new(false),
        }
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    pub(crate) async fn look(&self, owner: &str, pull_requests: &[PullRequest]) -> Look {
        let mut owners = self.owners.lock().await;
        if self.is_stopped() {
            return Look::NotAsked;
        }
        let entry = owners.entry(owner.to_owned()).or_default();
        if entry.retry_at.is_some_and(|at| at > Instant::now()) {
            return Look::NotAsked;
        }
        // A sandbox that failed to be made is made again rather than reused, and
        // so is one a read failed through.
        let sandbox = match entry.sandbox.clone() {
            Some(id) => Some(id),
            None => match self.open(owner).await {
                Ok(id) => {
                    entry.sandbox = Some(id.clone());
                    Some(id)
                }
                Err(error) => {
                    tracing::warn!(%owner, %error, "could not prepare a watcher sandbox");
                    None
                }
            },
        };
        let read = match &sandbox {
            Some(id) => self.read(id, pull_requests).await,
            None => Err("no sandbox could be made to ask in".to_owned()),
        };
        match read {
            Ok(observations) => {
                entry.failures = 0;
                entry.retry_at = None;
                Look::Read(observations)
            }
            Err(reason) => {
                self.failed(owner, entry, reason.clone()).await;
                // A failure or two is the provider being slow; past that it is the
                // agent's to hear about, and the reads go on so it hears when they work.
                if entry.failures >= OBSERVATION_ATTEMPTS {
                    Look::GivenUp(reason)
                } else {
                    Look::Unreadable
                }
            }
        }
    }

    pub(crate) async fn retain(&self, owners: &HashSet<String>) {
        let mut live = self.owners.lock().await;
        let dropped: Vec<String> = live
            .keys()
            .filter(|owner| !owners.contains(*owner))
            .cloned()
            .collect();
        for owner in dropped {
            if let Some(id) = live.remove(&owner).and_then(|owner| owner.sandbox) {
                self.remove(&id).await;
            }
        }
    }

    pub(crate) async fn shutdown(&self) {
        self.stopped.store(true, Ordering::Release);
        let ids: Vec<String> = self
            .owners
            .lock()
            .await
            .drain()
            .filter_map(|(_, owner)| owner.sandbox)
            .collect();
        for id in ids {
            self.remove(&id).await;
        }
    }

    async fn failed(&self, owner: &str, entry: &mut Owner, reason: String) {
        entry.failures += 1;
        entry.retry_at = Some(Instant::now() + backoff(entry.failures));
        tracing::warn!(
            %owner,
            failures = entry.failures,
            %reason,
            "could not read linked pull requests"
        );
        if let Some(id) = entry.sandbox.take() {
            self.remove(&id).await;
        }
    }

    async fn open(&self, owner: &str) -> Result<String, TaskRecorderError> {
        let (operator, credential) = owner
            .split_once('\0')
            .ok_or_else(|| TaskRecorderError::Task(TaskError::MissingProject))?;
        let recorder = self.recorder.as_operator(operator)?;
        let id = watcher_sandbox_id(owner);
        recorder.open_watcher(id.clone(), credential).await?;
        Ok(id)
    }

    async fn read(
        &self,
        sandbox_id: &str,
        pull_requests: &[PullRequest],
    ) -> Result<Vec<PullRequestObservation>, String> {
        let mut observations = Vec::with_capacity(pull_requests.len());
        for batch in ProviderBatch::of(pull_requests) {
            let mut read = self.ask(sandbox_id, batch.command()).await?;
            if let Some(command) = batch.remaining_checks_command(&read) {
                read.push('\n');
                read.push_str(&self.ask(sandbox_id, command).await?);
            }
            // What came back is the provider's words, so a reply this machine
            // cannot read is quoted rather than summarised as "unreadable".
            let parsed = batch.observations(&read).ok_or_else(|| {
                format!(
                    "the provider's answer was not what this machine expected: {}",
                    tail(&read, 200)
                )
            })?;
            observations.extend(parsed);
        }
        Ok(observations)
    }

    async fn ask(&self, sandbox_id: &str, command: String) -> Result<String, String> {
        match time::timeout(
            READ_TIMEOUT,
            self.recorder.run_captured(sandbox_id, command),
        )
        .await
        {
            Ok(Ok(read)) => Ok(read),
            Ok(Err(error)) => Err(error.to_string()),
            Err(_) => Err(format!(
                "the provider did not answer within {}s",
                READ_TIMEOUT.as_secs()
            )),
        }
    }

    async fn remove(&self, id: &str) {
        if let Err(error) = self.recorder.isolation.remove(id.to_owned()).await {
            tracing::debug!(sandbox_id = %id, %error, "no watcher sandbox to remove");
        }
    }
}

fn backoff(failures: u32) -> Duration {
    let steps = failures.saturating_sub(1).min(OBSERVATION_ATTEMPTS - 1);
    PULL_REQUEST_POLL_INTERVAL * 2u32.pow(steps)
}

// What the agent is shown of its pull requests, as data: everything the provider said
// that is the agent's to act on, in the shape the provider said it. It is also what the
// next look is compared with, so it holds what moves when something happened and not
// what moves while nothing does: a check finishing is in it, a count of checks still
// running is not.
pub(crate) fn shown_pull_requests(
    pull_requests: &[PullRequest],
    observations: &[PullRequestObservation],
    now_ms: i64,
) -> String {
    let shown: Vec<Value> = pull_requests
        .iter()
        .map(|pull_request| {
            let reference = format!("#{}", pull_request.reference);
            let Some(state) = observations
                .iter()
                .find(|observation| observation.pull_request_id == pull_request.id)
                .map(|observation| &observation.state)
            else {
                return json!({ "pull_request": reference, "read": false });
            };
            let mut checks = json!({
                "running": state.has_checks_running(now_ms),
                "failing": state.failing_checks,
            });
            // Left out rather than empty: a pull request nothing was cancelled on
            // reads exactly as it did before there was a word for it, so a watch
            // that spans an upgrade is not woken for a field that says nothing.
            if !state.cancelled_checks.is_empty() {
                checks["cancelled"] = json!(state.cancelled_checks);
            }
            json!({
                "pull_request": reference,
                "head": state.head_sha.chars().take(7).collect::<String>(),
                "merge_state": state.merge_state.label(),
                "checks": checks,
                "last_review": state.latest_review.as_ref().map(|review| json!({
                    "state": review.verdict,
                    "author": review.author,
                    "bot": review.is_bot,
                    "at": review.at,
                    "commit": review.commit.as_deref().map(|commit| commit.chars().take(7).collect::<String>()),
                })),
                "newest_comment": state.latest_comment.as_ref().map(|comment| json!({
                    "id": comment.id,
                    "author": comment.author,
                    "bot": comment.is_bot,
                    "at": comment.at,
                })),
            })
        })
        .collect();
    // Pretty-printed because it is read by a model and by whoever opens the task's
    // history afterwards, and neither is helped by one long line.
    serde_json::to_string_pretty(&json!({ "pull_requests": shown }))
        .unwrap_or_else(|_| "{}".to_owned())
}

pub(crate) fn unreadable_pull_requests(reason: &str) -> String {
    serde_json::to_string_pretty(&json!({
        "unreadable": format!(
            "altitude could not read these pull requests after {OBSERVATION_ATTEMPTS} attempts \
             and keeps trying. What the provider said: {reason}"
        ),
    }))
    .unwrap_or_else(|_| "{}".to_owned())
}

fn tail(text: &str, limit: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= limit {
        return trimmed.to_owned();
    }
    let skip = trimmed.chars().count() - limit;
    format!("…{}", trimmed.chars().skip(skip).collect::<String>())
}

fn watcher_sandbox_id(owner: &str) -> String {
    format!(
        "{WATCHER_PREFIX}{}",
        &blake3::hash(owner.as_bytes()).to_hex()[..16]
    )
}
