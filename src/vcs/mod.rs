pub(crate) mod listing;
mod providers;
pub mod tools;

use crate::isolation::ProfileRecipe;
use providers::answering;
use serde::{Deserialize, Serialize};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VcsProviderKind {
    GitHub,
}

impl VcsProviderKind {
    pub const ALL: &[Self] = &[Self::GitHub];

    pub fn sole() -> Self {
        Self::ALL[0]
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::GitHub => "github",
        }
    }
}

impl FromStr for VcsProviderKind {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .iter()
            .copied()
            .find(|kind| kind.name() == value.trim().to_ascii_lowercase())
            .ok_or_else(|| {
                let known = Self::ALL
                    .iter()
                    .map(|kind| kind.name())
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("unknown version-control provider {value:?}; use {known}")
            })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repository {
    pub name: String,
    pub url: String,
    pub is_private: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PullRequest {
    pub id: String,
    pub provider: VcsProviderKind,
    pub forge: String,
    pub repository: String,
    pub reference: String,
    pub url: String,
}

pub trait VcsProvider: Send + Sync {
    fn pull_request_from_url(&self, url: &str) -> Option<PullRequest>;

    fn observation_command(&self, pull_requests: &[PullRequest]) -> String;

    // What to ask next when the first answer said there was more to read, so the
    // usual look stays one request and only a pull request with more checks than a
    // page holds costs another.
    fn remaining_checks_command(
        &self,
        pull_requests: &[PullRequest],
        output: &str,
    ) -> Option<String>;

    fn pull_request_observations(
        &self,
        pull_requests: &[PullRequest],
        output: &str,
    ) -> Option<Vec<PullRequestObservation>>;

    fn profile_recipe(&self) -> ProfileRecipe;

    fn repository_list_command(&self) -> String;

    fn repositories(&self, output: &str) -> Option<Vec<Repository>>;

    fn short_repository(&self, repository: &str) -> Option<String>;

    // The lines a signed-in CLI writes that name the account, so the interface can
    // call a profile by the person it belongs to rather than by the forge's name.
    fn account_markers(&self) -> &'static [&'static str];

    fn purpose(&self) -> &'static str;

    fn credential_files(&self) -> &'static [&'static str];

    fn signing_key_instructions(&self) -> (&'static str, &'static str);
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MergeState {
    Merged,
    Closed,
    Draft,
    AwaitingReview,
    ChangesRequested,
    Approved,
    Clear,
    Blocked,
    Behind,
    Unstable,
    Conflicting,
    Unknown,
}

impl MergeState {
    pub(crate) fn is_terminal(self) -> bool {
        matches!(self, Self::Merged | Self::Closed)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Merged => "merged",
            Self::Closed => "closed",
            Self::Draft => "draft",
            Self::AwaitingReview => "merge blocked · review required",
            Self::ChangesRequested => "merge blocked · review changes requested",
            Self::Approved => "mergeable · review approved",
            Self::Clear => "mergeable",
            Self::Blocked => "merge blocked",
            Self::Behind => "base branch update required",
            Self::Unstable => "merge checks not passing",
            Self::Conflicting => "merge conflict",
            Self::Unknown => "merge state unknown",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PullRequestState {
    pub head_sha: String,
    pub checks_passing: u32,
    pub checks_failing: u32,
    pub checks_pending: u32,
    #[serde(default)]
    pub checks_cancelled: u32,
    pub merge_state: MergeState,
    pub checks_settle_by_ms: i64,
    // The jobs that are not passing, by name: a count tells the agent something is
    // wrong, a name tells it where to look.
    #[serde(default)]
    pub failing_checks: Vec<String>,
    #[serde(default)]
    pub pending_checks: Vec<String>,
    #[serde(default)]
    pub cancelled_checks: Vec<String>,
    // A review or a comment is news even when it changes no verdict: the agent
    // cannot answer feedback it was never told about. What was said is readable
    // where it was said, so only which one landed and who wrote it is kept.
    #[serde(default)]
    pub latest_review: Option<LatestReview>,
    #[serde(default)]
    pub comment_count: u32,
    #[serde(default)]
    pub latest_comment: Option<LatestComment>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LatestComment {
    pub id: String,
    pub author: Option<String>,
    pub is_bot: bool,
    pub at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LatestReview {
    pub verdict: String,
    pub author: Option<String>,
    pub is_bot: bool,
    // When it was submitted and which commit it read: a second review from the same
    // reviewer with the same verdict is still a review that was not there before.
    #[serde(default)]
    pub at: Option<String>,
    #[serde(default)]
    pub commit: Option<String>,
}

impl LatestReview {
    pub fn label(&self) -> String {
        let who = match (&self.author, self.is_bot) {
            (Some(author), true) => format!(" by {author}, a bot"),
            (Some(author), false) => format!(" by {author}"),
            (None, true) => " by a bot".to_owned(),
            (None, false) => String::new(),
        };
        format!("{}{who}", self.verdict)
    }
}

impl PullRequestState {
    // Checks that are running, or that the provider has not had time to start, are not
    // checks that finished.
    pub fn has_checks_running(&self, now_ms: i64) -> bool {
        self.checks_pending > 0 || now_ms < self.checks_settle_by_ms
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PullRequestObservation {
    pub pull_request_id: String,
    pub state: PullRequestState,
    pub summary: String,
}

pub fn pull_request_from_url(url: &str) -> Option<PullRequest> {
    VcsProviderKind::ALL
        .iter()
        .find_map(|kind| answering(*kind).pull_request_from_url(url))
}

pub struct ProviderBatch {
    kind: VcsProviderKind,
    pull_requests: Vec<PullRequest>,
}

impl ProviderBatch {
    pub fn of(pull_requests: &[PullRequest]) -> Vec<Self> {
        VcsProviderKind::ALL
            .iter()
            .filter_map(|kind| {
                let theirs: Vec<PullRequest> = pull_requests
                    .iter()
                    .filter(|pull_request| pull_request.provider == *kind)
                    .cloned()
                    .collect();
                (!theirs.is_empty()).then_some(Self {
                    kind: *kind,
                    pull_requests: theirs,
                })
            })
            .collect()
    }

    pub fn command(&self) -> String {
        answering(self.kind).observation_command(&self.pull_requests)
    }

    pub fn remaining_checks_command(&self, output: &str) -> Option<String> {
        answering(self.kind).remaining_checks_command(&self.pull_requests, output)
    }

    pub fn observations(&self, output: &str) -> Option<Vec<PullRequestObservation>> {
        answering(self.kind).pull_request_observations(&self.pull_requests, output)
    }
}

pub fn profile_recipes() -> Vec<ProfileRecipe> {
    VcsProviderKind::ALL
        .iter()
        .map(|kind| answering(*kind).profile_recipe())
        .collect()
}

pub(crate) fn profile_recipe(kind: VcsProviderKind) -> ProfileRecipe {
    answering(kind).profile_recipe()
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_millis() as i64)
        .unwrap_or_default()
}
