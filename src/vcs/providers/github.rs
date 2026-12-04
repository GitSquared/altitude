use serde::Deserialize;
use std::collections::HashMap;

use crate::{
    isolation::{GuestPath, PersistentDirectory, ProfileRecipe, SignInCommand, shell_quote},
    vcs::{
        LatestComment, LatestReview, MergeState, PullRequest, PullRequestObservation,
        PullRequestState, Repository, VcsProvider, VcsProviderKind,
    },
};

// git and gh are the image's: a setup step runs where the sandbox does, and as often
// as not the sandbox is an ordinary account on a worker host, where apt has a lock
// nobody can take and `/usr` is the machine's. The workspace makes the same argument
// for the packages it carries, and the worker guide says what a host image needs.
const SETUP_COMMAND: &str = concat!(
    "for tool in git gh; do\n",
    "  command -v \"$tool\" >/dev/null && continue\n",
    "  echo \"this image does not provide $tool, which the GitHub profile needs\" >&2\n",
    "  exit 1\n",
    "done\n",
    // The credential this profile mounts is the GitHub CLI's, so git is pointed at the
    // same one. Without it an https clone of a private repository stops at a
    // username prompt, and the sandbox's own setup has nobody to answer it.
    "git config --global credential.https://github.com.helper '!gh auth git-credential'\n",
    // `$HOME/.local/bin` rather than `/usr/local/bin`: it is the account's own and
    // the first directory a sandbox command searches.
    "mkdir -p \"$HOME/.local/bin\"\n",
    "cat > \"$HOME/.local/bin/git\" <<'ALTITUDE_GIT_SHIM'\n",
    include_str!("assets/git-shim.sh"),
    "ALTITUDE_GIT_SHIM\n",
    "chmod 0755 \"$HOME/.local/bin/git\"\n",
);

pub struct GitHub;

impl VcsProvider for GitHub {
    fn profile_recipe(&self) -> ProfileRecipe {
        ProfileRecipe {
            profile: VcsProviderKind::GitHub.profile().to_owned(),
            display: "GitHub",
            sign_in: "Follow the GitHub CLI's sign-in instructions.",
            // The one profile whose sign-in is a command of its own: it finishes,
            // and the terminal with it.
            sign_in_command: SignInCommand::Direct("exec gh auth login"),
            // The one profile whose CLI can be asked, and answers with the account and
            // the token's scopes. It runs on the host, where its config is `gh/`.
            status_command: "GH_CONFIG_DIR=\"$PWD/gh\" gh auth status",
            sign_in_file: None,
            read_sign_in_expiry: None,
            sign_in_renewal: None,
            sign_in_files: &[],
            label: "installing GitHub tools",
            setup_command: SETUP_COMMAND,
            directories: vec![
                PersistentDirectory::at(
                    "git",
                    GuestPath::Absolute("/altitude/git"),
                    include_str!("assets/git.md"),
                ),
                PersistentDirectory::at(
                    "ssh",
                    GuestPath::HomeRelative(".ssh"),
                    include_str!("assets/ssh.md"),
                ),
                PersistentDirectory::at(
                    "gh",
                    GuestPath::HomeRelative(".config/gh"),
                    include_str!("assets/github.md"),
                ),
                PersistentDirectory::at(
                    "gnupg",
                    GuestPath::HomeRelative(".gnupg"),
                    include_str!("assets/gnupg.md"),
                ),
            ],
            env_vars: vec![
                // A directory mount lets `git config --global` atomically replace its file.
                ("GIT_CONFIG_GLOBAL", "/altitude/git/config"),
                // A sandbox has a terminal, so a credential git does not have is a
                // prompt waiting for an operator who is not there. Failing instead
                // is the same answer, in the place the operator can read it.
                ("GIT_TERMINAL_PROMPT", "0"),
                // The token this profile holds is a gh token, and gh knows how to
                // answer git for it. Without this a clone of an https repository asks
                // for a username nobody can type into a sandbox, and fails before the
                // agent has started. Injected rather than written into the operator's
                // config, which is theirs to edit.
                ("GIT_CONFIG_COUNT", "1"),
                ("GIT_CONFIG_KEY_0", "credential.helper"),
                ("GIT_CONFIG_VALUE_0", "!gh auth git-credential"),
            ],
        }
    }

    fn repository_list_command(&self) -> String {
        // Every repository the operator can push to, which is what `gh repo list`
        // does not answer: it lists the ones they own, so the work an operator does
        // in an organisation's repositories is exactly what it leaves out.
        // `--jq '.[]'` is gh's own filter, so the answer is one repository per line
        // and no jq binary has to exist in the sandbox; the sort is by last push,
        // because the repository someone means is almost always one they touched
        // recently. NO_COLOR keeps gh from colouring anything a terminal invites it
        // to.
        "NO_COLOR=1 gh api --paginate \
         'user/repos?affiliation=owner,collaborator,organization_member&per_page=100&sort=pushed' \
         --jq '.[]'"
            .to_owned()
    }

    fn repositories(&self, output: &str) -> Option<Vec<Repository>> {
        #[derive(Deserialize)]
        struct Row {
            full_name: String,
            html_url: String,
            private: bool,
            // An empty repository has never been pushed to, so it has no date.
            #[serde(default)]
            pushed_at: Option<String>,
        }
        // One object per line, because the list is asked for a page at a time.
        let mut rows: Vec<Row> = match serde_json::Deserializer::from_str(output)
            .into_iter::<Row>()
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(%error, "could not read the repository list");
                return None;
            }
        };
        // ISO-8601 timestamps order as text, and the provider's own order is not
        // promised.
        rows.sort_by(|a, b| b.pushed_at.cmp(&a.pushed_at));
        Some(
            rows.into_iter()
                .map(|row| Repository {
                    name: row.full_name,
                    url: row.html_url,
                    is_private: row.private,
                })
                .collect(),
        )
    }

    fn pull_request_from_url(&self, value: &str) -> Option<PullRequest> {
        let url = url::Url::parse(value).ok()?;
        let forge = url.host_str()?;
        if url.scheme() != "https" || forge != "github.com" {
            return None;
        }
        let parts: Vec<_> = url
            .path_segments()?
            .filter(|part| !part.is_empty())
            .collect();
        // GitHub appends view segments to the same resource (`/files`,
        // `/commits`, `/checks`), and a reported URL may carry them. They do not
        // identify a different pull request, so accept and ignore the tail.
        let [owner, repository, "pull", number, ..] = parts.as_slice() else {
            return None;
        };
        // Normalize the number rather than echoing it: `/pull/007` and `/pull/7`
        // are one pull request, so they must produce one identity.
        let number = number.parse::<u64>().ok()?;
        if number == 0 {
            return None;
        }
        // The name is compared case-insensitively, so the identity is lowercase.
        // The URL is not: GitHub resolves a `resource(url:)` by its exact owner, so
        // a link rewritten to lowercase comes back as nothing at all — which reads
        // as a pull request that does not exist rather than as a case mismatch.
        let lowercase_repository = format!("{owner}/{repository}").to_ascii_lowercase();
        let canonical_url = format!("https://{forge}/{owner}/{repository}/pull/{number}");
        Some(PullRequest {
            id: canonical_url.to_ascii_lowercase(),
            provider: VcsProviderKind::GitHub,
            forge: forge.to_owned(),
            repository: lowercase_repository,
            reference: number.to_string(),
            url: canonical_url,
        })
    }

    fn observation_command(&self, pull_requests: &[PullRequest]) -> String {
        // One request for the set rather than one per pull request: `gh pr view`
        // takes a single pull request, so a host watching many reviews would
        // otherwise spend one process and one request on each of them. `resource`
        // resolves a pull request from the URL that already identifies it here, so
        // the query carries the same identity the task stores.
        //
        // `gh` resolves the token from the sandbox's persistent gh config, so
        // watching costs the operator no setup beyond authenticating the CLI.
        let mut query = String::from("query {\n");
        for (index, pull_request) in pull_requests.iter().enumerate() {
            query.push_str(&format!(
                "  c{index}: resource(url: {}) {{\n{PULL_REQUEST_FIELDS}\n  }}\n",
                graphql_string(&pull_request.url)
            ));
        }
        query.push('}');
        // NO_COLOR for the same reason as the repository list: a terminal makes
        // gh colour its JSON, and the reply is read as JSON.
        format!("NO_COLOR=1 gh api graphql -f query={}", shell_quote(&query))
    }

    fn remaining_checks_command(
        &self,
        pull_requests: &[PullRequest],
        output: &str,
    ) -> Option<String> {
        let response: PullRequestQuery = serde_json::from_str(output).ok()?;
        let resources = response.data?;
        // Under the same alias as the first answer, so each page lands on the pull
        // request it belongs to. `--paginate` follows the cursor to the last page.
        let reads: Vec<String> = pull_requests
            .iter()
            .enumerate()
            .filter_map(|(index, pull_request)| {
                let cursor = resources
                    .get(&format!("c{index}"))?
                    .as_ref()?
                    .unread_checks()?
                    .end_cursor
                    .as_deref()?;
                let query = format!(
                    "query($endCursor: String) {{\n  c{index}: resource(url: {}) {{\n{REMAINING_CHECKS_FIELDS}\n  }}\n}}",
                    graphql_string(&pull_request.url)
                );
                Some(format!(
                    "NO_COLOR=1 gh api graphql --paginate -f endCursor={} -f query={}",
                    shell_quote(cursor),
                    shell_quote(&query)
                ))
            })
            .collect();
        (!reads.is_empty()).then(|| reads.join(" && "))
    }

    fn pull_request_observations(
        &self,
        pull_requests: &[PullRequest],
        output: &str,
    ) -> Option<Vec<PullRequestObservation>> {
        let mut answers = serde_json::Deserializer::from_str(output);
        let response = PullRequestQuery::deserialize(&mut answers).ok()?;
        let mut resources = response.data?;
        for page in answers.into_iter::<RemainingChecks>() {
            for (alias, checks) in page.ok()?.data? {
                let more = checks
                    .and_then(|checks| checks.status_check_rollup)
                    .and_then(|rollup| rollup.contexts);
                if let (Some(Some(view)), Some(more)) = (resources.get_mut(&alias), more) {
                    view.add_checks(more);
                }
            }
        }
        let mut observations = Vec::with_capacity(pull_requests.len());
        let mut unresolved = Vec::new();
        for (index, pull_request) in pull_requests.iter().enumerate() {
            // A pull request the provider cannot resolve answers null, which is
            // not a state to decide anything from. It is also not a reason to
            // throw away the ones it did resolve: one dead link used to fail every
            // review its owner was watching. Nor is one whose checks were not all
            // read: the ones left out could be the failing ones.
            match resources.get(&format!("c{index}")) {
                Some(Some(view)) if view.unread_checks().is_none() => {
                    observations.push(observation_of(pull_request, view))
                }
                _ => unresolved.push(pull_request.url.clone()),
            }
        }
        if observations.is_empty() && !unresolved.is_empty() {
            // Nothing was answered, so this is not a look at all.
            return None;
        }
        if !unresolved.is_empty() {
            tracing::warn!(
                unresolved = unresolved.join(", "),
                "the provider did not answer for these pull requests in full"
            );
        }
        Some(observations)
    }

    fn short_repository(&self, repository: &str) -> Option<String> {
        let short = repository
            .strip_prefix("https://github.com/")
            .or_else(|| repository.strip_prefix("http://github.com/"))
            .or_else(|| repository.strip_prefix("git@github.com:"))
            .or_else(|| repository.strip_prefix("ssh://git@github.com/"))
            .or_else(|| repository.strip_prefix("ssh://github.com/"))
            .unwrap_or(repository);
        // Every spelling of one repository has to come out as the same `owner/name`:
        // a pull request is matched to its project by it.
        let short = short.trim_end_matches('/').trim_suffix(".git");
        (!short.trim().is_empty()).then(|| short.trim().to_owned())
    }

    fn account_markers(&self) -> &'static [&'static str] {
        &[
            "Logged in to github.com as ",
            "Logged in to github.com account ",
        ]
    }

    fn purpose(&self) -> &'static str {
        "The GitHub CLI credential your tasks clone, push, and read pull requests with."
    }

    fn credential_files(&self) -> &'static [&'static str] {
        // The git identity, SSH keys, and signing keys are separate material and are
        // deliberately not touched.
        &["gh/hosts.yml"]
    }

    fn signing_key_instructions(&self) -> (&'static str, &'static str) {
        (
            "Add this key to GitHub as a signing key, so commits made here show as verified.",
            "GitHub → Settings → SSH and GPG keys → New SSH key → Key type: Signing Key",
        )
    }
}

// What a check says about itself, wherever it is read: a check past the first page
// is the same kind of check as one on it.
macro_rules! check_fields {
    () => {
        r#"pageInfo { hasNextPage endCursor }
          nodes {
            ... on CheckRun {
              name
              conclusion
              startedAt
              checkSuite { app { slug } workflowRun { event workflow { name } } }
            }
            ... on StatusContext { context state }
          }"#
    };
}

const PULL_REQUEST_FIELDS: &str = concat!(
    r#"    ... on PullRequest {
      headRefOid
      createdAt
      updatedAt
      reviewDecision
      mergeable
      mergeStateStatus
      isDraft
      state
      statusCheckRollup {
        contexts(first: 100) {
          "#,
    check_fields!(),
    r#"
        }
      }
      comments(last: 10) {
        totalCount
        nodes {
          id
          createdAt
          author { login __typename }
        }
      }
      commits(last: 1) {
        nodes { commit { committedDate checkSuites(first: 20) { nodes { createdAt } } } }
      }
      reviews(last: 100) {
        nodes {
          state
          submittedAt
          commit { oid }
          author { login __typename }
        }
      }
    }"#
);

const REMAINING_CHECKS_FIELDS: &str = concat!(
    r#"    ... on PullRequest {
      statusCheckRollup {
        contexts(first: 100, after: $endCursor) {
          "#,
    check_fields!(),
    r#"
        }
      }
    }"#
);

fn graphql_string(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

#[derive(Deserialize)]
struct PullRequestQuery {
    data: Option<HashMap<String, Option<PullRequestView>>>,
}

fn observation_of(pull_request: &PullRequest, view: &PullRequestView) -> PullRequestObservation {
    let mut checks_passing = 0;
    let mut checks_failing = 0;
    let mut checks_pending = 0;
    let mut checks_cancelled = 0;
    let mut failing_checks = Vec::new();
    let mut pending_checks = Vec::new();
    let mut cancelled_checks = Vec::new();
    let entries = view
        .status_check_rollup
        .as_ref()
        .and_then(|rollup| rollup.contexts.as_ref())
        .map(|contexts| contexts.nodes.as_slice())
        .unwrap_or_default();
    for check in latest_runs(entries) {
        match check.outcome() {
            CheckOutcome::Passing => checks_passing += 1,
            CheckOutcome::Failing => {
                checks_failing += 1;
                push_name(&mut failing_checks, check.name());
            }
            CheckOutcome::Pending => {
                checks_pending += 1;
                push_name(&mut pending_checks, check.name());
            }
            CheckOutcome::Cancelled => {
                checks_cancelled += 1;
                push_name(&mut cancelled_checks, check.name());
            }
        }
    }
    // The list is a pointer, not a report, so it is sorted and cut where a reader
    // stops reading; the counts beside it are still the whole truth.
    for names in [
        &mut failing_checks,
        &mut pending_checks,
        &mut cancelled_checks,
    ] {
        names.sort();
        names.truncate(CHECK_NAMES_KEPT);
    }
    let merge_state = merge_state(view);
    let latest_review = view.latest_review();
    // Both waits run from when the head reached GitHub, read once and by GitHub's
    // clock: a commit's own date is its author's, and can be hours early or skewed
    // either way. Without a check suite to date the push, the pull request's last
    // update stands in for it: a push updates it, so it is never earlier than the
    // push, and activity since only lengthens a wait that still ends. The commit
    // date is the last resort, for a provider that says neither.
    let head_at = view
        .head_pushed_at()
        .or_else(|| view.updated_at.as_deref().and_then(timestamp_ms))
        .or_else(|| view.created_at.as_deref().and_then(timestamp_ms))
        .or_else(|| view.head_committed_at());
    let mut summary = format!(
        "{} · {}",
        check_summary(
            checks_failing,
            checks_cancelled,
            checks_pending,
            checks_passing
        ),
        merge_state.label(),
    );
    if let Some(review) = &latest_review {
        summary.push_str(&format!(" · {}", review.label()));
    }
    PullRequestObservation {
        pull_request_id: pull_request.id.clone(),
        summary,
        state: PullRequestState {
            head_sha: view.head_ref_oid.clone(),
            checks_passing,
            checks_failing,
            checks_pending,
            checks_cancelled,
            merge_state,
            checks_settle_by_ms: head_at
                .map(|arrived| arrived + CHECKS_APPEAR_WITHIN_MS)
                .unwrap_or_default(),
            failing_checks,
            pending_checks,
            cancelled_checks,
            latest_review,
            comment_count: view
                .comments
                .as_ref()
                .map(|comments| comments.total_count)
                .unwrap_or_default(),
            latest_comment: view.latest_comment(),
        },
    }
}

impl PullRequestView {
    // Only a submitted review is one: a review still being written has no verdict
    // and no date, and counting it would make the newest review the one nobody made.
    fn latest_review(&self) -> Option<LatestReview> {
        let newest = self
            .reviews
            .as_ref()?
            .nodes
            .iter()
            .filter_map(|review| {
                let submitted = review.submitted_at.as_deref()?;
                Some((submitted, review))
            })
            // ISO-8601 timestamps order as text, and the provider's pages by
            // date, so the last one asked for is the newest.
            .max_by_key(|(submitted, _)| *submitted)?
            .1;
        let verdict = match newest.state.as_deref()? {
            "APPROVED" => "approved",
            "CHANGES_REQUESTED" => "changes requested",
            "COMMENTED" => "commented",
            "DISMISSED" => "dismissed",
            other => other,
        };
        Some(LatestReview {
            verdict: verdict.to_owned(),
            author: newest
                .author
                .as_ref()
                .and_then(|author| author.login.clone()),
            is_bot: is_bot(newest.author.as_ref()),
            at: newest.submitted_at.clone(),
            commit: newest.commit.as_ref().map(|commit| commit.oid.clone()),
        })
    }

    // A comment on the pull request itself rather than on a line of it. Both kinds
    // land here: what a reviewer wrote inline is a review, what anyone wrote in the
    // conversation is a comment.
    fn latest_comment(&self) -> Option<LatestComment> {
        let newest = self
            .comments
            .as_ref()?
            .nodes
            .iter()
            .filter_map(|comment| Some((comment.created_at.as_deref()?, comment)))
            .max_by_key(|(created, _)| *created)?
            .1;
        Some(LatestComment {
            id: newest.id.clone().unwrap_or_default(),
            author: newest
                .author
                .as_ref()
                .and_then(|author| author.login.clone()),
            is_bot: is_bot(newest.author.as_ref()),
            at: newest.created_at.clone(),
        })
    }
}

fn is_bot(author: Option<&Author>) -> bool {
    author.and_then(|author| author.kind.as_deref()) == Some("Bot")
}

#[derive(Deserialize)]
struct PullRequestView {
    #[serde(rename = "headRefOid")]
    head_ref_oid: String,
    #[serde(rename = "createdAt", default)]
    created_at: Option<String>,
    #[serde(rename = "updatedAt", default)]
    updated_at: Option<String>,
    #[serde(rename = "reviewDecision", default)]
    review_decision: Option<String>,
    #[serde(rename = "statusCheckRollup", default)]
    status_check_rollup: Option<CheckRollup>,
    #[serde(default)]
    reviews: Option<Reviews>,
    #[serde(default)]
    comments: Option<Comments>,
    #[serde(default)]
    commits: Option<CommitConnection>,
    #[serde(default)]
    mergeable: Option<String>,
    #[serde(rename = "mergeStateStatus", default)]
    merge_state_status: Option<String>,
    #[serde(rename = "isDraft", default)]
    is_draft: Option<bool>,
    #[serde(default)]
    state: Option<String>,
}

#[derive(Deserialize)]
struct CheckRollup {
    #[serde(default)]
    contexts: Option<CheckContexts>,
}

#[derive(Deserialize)]
struct CheckContexts {
    #[serde(default)]
    nodes: Vec<CheckRollupEntry>,
    #[serde(rename = "pageInfo", default)]
    page_info: Option<PageInfo>,
}

#[derive(Deserialize)]
struct PageInfo {
    #[serde(rename = "hasNextPage", default)]
    has_next_page: bool,
    #[serde(rename = "endCursor", default)]
    end_cursor: Option<String>,
}

#[derive(Deserialize)]
struct RemainingChecks {
    data: Option<HashMap<String, Option<RemainingChecksView>>>,
}

#[derive(Deserialize)]
struct RemainingChecksView {
    #[serde(rename = "statusCheckRollup", default)]
    status_check_rollup: Option<CheckRollup>,
}

#[derive(Deserialize)]
struct Reviews {
    #[serde(default)]
    nodes: Vec<Review>,
}

#[derive(Deserialize)]
struct Review {
    #[serde(default)]
    state: Option<String>,
    #[serde(rename = "submittedAt", default)]
    submitted_at: Option<String>,
    #[serde(default)]
    commit: Option<ReviewedCommit>,
    #[serde(default)]
    author: Option<Author>,
}

#[derive(Deserialize)]
struct ReviewedCommit {
    oid: String,
}

#[derive(Deserialize)]
struct Author {
    #[serde(default)]
    login: Option<String>,
    #[serde(rename = "__typename", default)]
    kind: Option<String>,
}

#[derive(Deserialize)]
struct Comments {
    #[serde(rename = "totalCount", default)]
    total_count: u32,
    #[serde(default)]
    nodes: Vec<Comment>,
}

#[derive(Deserialize)]
struct Comment {
    #[serde(default)]
    id: Option<String>,
    #[serde(rename = "createdAt", default)]
    created_at: Option<String>,
    #[serde(default)]
    author: Option<Author>,
}

#[derive(Deserialize)]
struct CommitConnection {
    #[serde(default)]
    nodes: Vec<CommitNode>,
}

#[derive(Deserialize)]
struct CommitNode {
    commit: HeadCommit,
}

#[derive(Deserialize)]
struct HeadCommit {
    #[serde(rename = "committedDate", default)]
    committed_date: Option<String>,
    #[serde(rename = "checkSuites", default)]
    check_suites: Option<CheckSuites>,
}

#[derive(Deserialize)]
struct CheckSuites {
    #[serde(default)]
    nodes: Vec<CheckSuite>,
}

#[derive(Deserialize)]
struct CheckSuite {
    #[serde(rename = "createdAt", default)]
    created_at: Option<String>,
}

impl PullRequestView {
    fn unread_checks(&self) -> Option<&PageInfo> {
        self.status_check_rollup
            .as_ref()?
            .contexts
            .as_ref()?
            .page_info
            .as_ref()
            .filter(|page| page.has_next_page)
    }

    fn add_checks(&mut self, more: CheckContexts) {
        if let Some(contexts) = self
            .status_check_rollup
            .as_mut()
            .and_then(|rollup| rollup.contexts.as_mut())
        {
            contexts.nodes.extend(more.nodes);
            contexts.page_info = more.page_info;
        }
    }

    fn head_committed_at(&self) -> Option<i64> {
        self.commits
            .as_ref()?
            .nodes
            .first()?
            .commit
            .committed_date
            .as_deref()
            .and_then(timestamp_ms)
    }

    // When the head reached GitHub, as near as it says: a commit's date is its
    // author's, which can be hours before the push or skewed by a sandbox's clock,
    // and GitHub no longer reports a push time. Every app's check suite is made
    // when the commit arrives, by GitHub's own clock, so the first of them is the
    // push.
    fn head_pushed_at(&self) -> Option<i64> {
        self.commits
            .as_ref()?
            .nodes
            .first()?
            .commit
            .check_suites
            .as_ref()?
            .nodes
            .iter()
            .filter_map(|suite| suite.created_at.as_deref().and_then(timestamp_ms))
            .min()
    }
}

const CHECKS_APPEAR_WITHIN_MS: i64 = 60_000;

fn timestamp_ms(timestamp: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(timestamp)
        .ok()
        .map(|parsed| parsed.timestamp_millis())
}

fn merge_state(view: &PullRequestView) -> MergeState {
    match view.state.as_deref() {
        Some("MERGED") => return MergeState::Merged,
        Some("CLOSED") => return MergeState::Closed,
        _ => {}
    }
    if view.is_draft == Some(true) {
        return MergeState::Draft;
    }
    let mergeable = view.mergeable.as_deref();
    let review = view.review_decision.as_deref();
    if mergeable == Some("CONFLICTING") || view.merge_state_status.as_deref() == Some("DIRTY") {
        return MergeState::Conflicting;
    }
    if review == Some("CHANGES_REQUESTED") {
        return MergeState::ChangesRequested;
    }
    match view.merge_state_status.as_deref() {
        // BLOCKED is GitHub saying something is unsatisfied without saying what. A
        // required review is the one block that is the operator's, and it can only
        // be named when the branch is otherwise mergeable. A block this provider
        // cannot attribute is the agent's rather than guessed away.
        Some("BLOCKED") if review == Some("REVIEW_REQUIRED") && mergeable == Some("MERGEABLE") => {
            MergeState::AwaitingReview
        }
        Some("BLOCKED") => MergeState::Blocked,
        Some("BEHIND") => MergeState::Behind,
        Some("UNSTABLE") => MergeState::Unstable,
        // GitHub calls a merge unblocked CLEAN whether or not anyone reviewed it,
        // so the verdict is what tells the two apart.
        Some("CLEAN" | "HAS_HOOKS") if mergeable == Some("MERGEABLE") => match review {
            Some("APPROVED") => MergeState::Approved,
            _ => MergeState::Clear,
        },
        _ => MergeState::Unknown,
    }
}

const CHECK_NAMES_KEPT: usize = 8;

fn push_name(names: &mut Vec<String>, name: Option<&str>) {
    if let Some(name) = name.map(str::trim).filter(|name| !name.is_empty()) {
        names.push(name.to_owned());
    }
}

#[derive(Deserialize)]
struct CheckRollupEntry {
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    context: Option<String>,
    #[serde(rename = "startedAt", default)]
    started_at: Option<String>,
    #[serde(rename = "checkSuite", default)]
    check_suite: Option<CheckRunSuite>,
}

#[derive(Deserialize)]
struct CheckRunSuite {
    #[serde(default)]
    app: Option<CheckRunApp>,
    #[serde(rename = "workflowRun", default)]
    workflow_run: Option<WorkflowRun>,
}

#[derive(Deserialize)]
struct CheckRunApp {
    #[serde(default)]
    slug: Option<String>,
}

#[derive(Deserialize)]
struct WorkflowRun {
    #[serde(default)]
    event: Option<String>,
    #[serde(default)]
    workflow: Option<Workflow>,
}

#[derive(Deserialize)]
struct Workflow {
    #[serde(default)]
    name: Option<String>,
}

impl CheckRollupEntry {
    // A check run and a status context name the same thing differently.
    fn name(&self) -> Option<&str> {
        self.name.as_deref().or(self.context.as_deref())
    }

    // The name alone is not it: a dozen workflows can each have a job called the
    // same thing, and a workflow that runs on both a push and a pull request is two
    // checks that may disagree.
    fn which_check(&self) -> (Option<&str>, Option<&str>, Option<&str>) {
        let suite = self.check_suite.as_ref();
        let workflow_run = suite.and_then(|suite| suite.workflow_run.as_ref());
        let event = workflow_run.and_then(|run| run.event.as_deref());
        let source = workflow_run
            .and_then(|run| run.workflow.as_ref())
            .and_then(|workflow| workflow.name.as_deref())
            .or_else(|| suite?.app.as_ref()?.slug.as_deref());
        (event, source, self.name())
    }

    // A run that has not started yet is the newest there is: it is the rerun
    // queued behind the one it replaces.
    fn is_newer_than(&self, other: &Self) -> bool {
        let started = |run: &Self| {
            let is_queued = run.started_at.is_none() && run.conclusion.is_none();
            (is_queued, run.started_at.clone())
        };
        started(self) > started(other)
    }
}

// The rollup lists every run on the commit, including the ones a rerun
// superseded. A run cancelled so its workflow could start again is not a verdict
// on the pull request: counted, it reported a failure the rerun had already
// answered, and so does the rollup's own state, which is why that is not read.
fn latest_runs(entries: &[CheckRollupEntry]) -> Vec<&CheckRollupEntry> {
    let mut latest: HashMap<_, &CheckRollupEntry> = HashMap::new();
    for entry in entries {
        latest
            .entry(entry.which_check())
            .and_modify(|kept| {
                if entry.is_newer_than(kept) {
                    *kept = entry;
                }
            })
            .or_insert(entry);
    }
    latest.into_values().collect()
}

enum CheckOutcome {
    Passing,
    Failing,
    Pending,
    Cancelled,
}

impl CheckRollupEntry {
    fn outcome(&self) -> CheckOutcome {
        match self.conclusion.as_deref() {
            Some("SUCCESS" | "NEUTRAL" | "SKIPPED") => CheckOutcome::Passing,
            // Nobody's verdict: someone or something stopped it, and only the agent
            // can say whether it should run again.
            Some("CANCELLED") => CheckOutcome::Cancelled,
            Some("FAILURE" | "TIMED_OUT" | "ACTION_REQUIRED" | "STARTUP_FAILURE") => {
                CheckOutcome::Failing
            }
            Some("") => CheckOutcome::Pending,
            // An unrecognized conclusion is surfaced rather than counted as a
            // pass, so a new GitHub verdict cannot hide behind a green build.
            Some(_) => CheckOutcome::Failing,
            // A check run with no conclusion has not finished; a status context
            // carries its state here instead.
            None => match self.state.as_deref() {
                Some("SUCCESS") => CheckOutcome::Passing,
                Some("FAILURE" | "ERROR") => CheckOutcome::Failing,
                _ => CheckOutcome::Pending,
            },
        }
    }
}

fn check_summary(failing: u32, cancelled: u32, pending: u32, passing: u32) -> String {
    if failing + cancelled + pending + passing == 0 {
        return "no checks reported".to_owned();
    }
    let mut parts = Vec::new();
    if failing > 0 {
        parts.push(format!("{failing} failing"));
    }
    if cancelled > 0 {
        parts.push(format!("{cancelled} cancelled"));
    }
    if pending > 0 {
        parts.push(format!("{pending} pending"));
    }
    if passing > 0 {
        parts.push(format!("{passing} passing"));
    }
    format!("ci {}", parts.join(", "))
}
