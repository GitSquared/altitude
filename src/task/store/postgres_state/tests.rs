// Regression tests for the Postgres task projection: the newest recorded title and
// plan replay into the task a resident list/watch reads, a task never renamed or
// planned keeps `None`, the recorded failure replays until a new turn starts, an
// empty plan update is an explicit empty plan, the linked pull requests and their
// latest observations replay as the SQLite views read them, a batch of observations
// records only the states that actually changed, the pull request watch selector
// reads the same statuses the SQLite projection's `WHERE` does, and the task a thread
// names reads the same thread the SQLite `task_threads` view raises, and a project's
// memory state reads the same newest-write-per-path SQLite projects. The projection
// tests are pure folds over a `TaskLog`, so they run everywhere and touch no database;
// the watch selector, the thread lookup and the memory state are also checked against a
// real SQLite store, and against a live Postgres in a throwaway schema when
// `ALTITUDE_TEST_POSTGRES` is set.

use super::*;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use std::env;

use crate::config::Config;
use crate::project::Project;
use crate::task::store::journey::{StoreKind, TaskState};
use crate::task::{TaskPlanStatus, TaskPlanStep};
use crate::vcs::{MergeState, PullRequestState, VcsProviderKind};

// The founding event every projected task carries, so the owner and project the
// projection must leave intact are the ones a real `intent_expressed` records.
fn intent(operator: &str, label: &str, project: Project) -> TaskHistoryEvent {
    TaskHistoryEvent::IntentExpressed {
        execution_status: TaskExecutionStatus::Pending,
        execution_mode: TaskExecutionMode::Autopilot,
        has_sandbox: false,
        has_capsule: false,
        intent: "do the work".to_owned(),
        project,
        operator_id: operator.to_owned(),
        operator_label: label.to_owned(),
        agent_conversation_id: None,
    }
}

// One log, with the append positions a real log would have.
fn log(events: Vec<TaskHistoryEvent>) -> TaskLog {
    TaskLog {
        id: "task_title_test".to_owned(),
        agent_kind: None,
        host: "test-host".to_owned(),
        removed_at_ms: None,
        created_at_ms: 1,
        events: events
            .into_iter()
            .enumerate()
            .map(|(index, event)| (index as i64 + 1, event))
            .collect(),
    }
}

// A run that failed, carrying the error the display projection reads back.
fn execution_failed(error: &str) -> TaskHistoryEvent {
    TaskHistoryEvent::ExecutionFailed {
        execution_status: TaskExecutionStatus::Failed,
        error: error.to_owned(),
    }
}

// A run that started, which is the task going back to work and forgetting the error
// the previous run left behind.
fn turn_started() -> TaskHistoryEvent {
    TaskHistoryEvent::TurnStarted {
        execution_status: TaskExecutionStatus::Running,
        turn_id: "turn-1".to_owned(),
        sandbox_id: "sandbox-1".to_owned(),
        execution_mode: TaskExecutionMode::Autopilot,
        answering_thread_id: None,
    }
}

// One linked pull request, carrying the fields the projection must pass through.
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

// The pull request a link decision is asked about, with the id as its reference.
fn pull_request(id: &str) -> PullRequest {
    PullRequest {
        id: id.to_owned(),
        provider: VcsProviderKind::GitHub,
        forge: "github.com".to_owned(),
        repository: "GitSquared/altitude".to_owned(),
        reference: id.to_owned(),
        url: format!("https://github.com/GitSquared/altitude/pull/{id}"),
    }
}

// One observation of a pull request, told apart by the summary it carries.
fn observed(pull_request_id: &str, summary: &str) -> TaskHistoryEvent {
    TaskHistoryEvent::PullRequestObserved {
        observation: PullRequestObservation {
            pull_request_id: pull_request_id.to_owned(),
            state: PullRequestState {
                head_sha: "0".repeat(40),
                checks_passing: 0,
                checks_failing: 0,
                checks_pending: 0,
                checks_cancelled: 0,
                merge_state: MergeState::Clear,
                checks_settle_by_ms: 0,
                failing_checks: Vec::new(),
                pending_checks: Vec::new(),
                cancelled_checks: Vec::new(),
                latest_review: None,
                comment_count: 0,
                latest_comment: None,
            },
            summary: summary.to_owned(),
        },
    }
}

fn linked_ids(task: &Task) -> Vec<&str> {
    task.pull_requests
        .iter()
        .map(|pull_request| pull_request.id.as_str())
        .collect()
}

fn summaries(task: &Task) -> Vec<&str> {
    task.pull_request_observations
        .iter()
        .map(|observation| observation.summary.as_str())
        .collect()
}

#[test]
fn two_renames_keep_the_newest_title() {
    let project = Project::new("alt84");
    let task = task_from_log(log(vec![
        intent("operator-1", "Gaby", project.clone()),
        TaskHistoryEvent::TaskTitleSet {
            title: "first".to_owned(),
        },
        TaskHistoryEvent::TaskTitleSet {
            title: "second".to_owned(),
        },
    ]));
    assert_eq!(task.facts.title.as_deref(), Some("second"));
}

#[test]
fn an_unrenamed_task_has_no_title() {
    let project = Project::new("alt84");
    let task = task_from_log(log(vec![intent("operator-1", "Gaby", project)]));
    assert_eq!(task.facts.title, None);
}

fn plan_step(content: &str, status: TaskPlanStatus) -> TaskPlanStep {
    TaskPlanStep {
        content: content.to_owned(),
        status,
    }
}

#[test]
fn two_plans_keep_the_newest_steps() {
    let project = Project::new("alt85");
    let task = task_from_log(log(vec![
        intent("operator-1", "Gaby", project),
        TaskHistoryEvent::PlanUpdated {
            steps: vec![plan_step("first", TaskPlanStatus::Pending)],
        },
        TaskHistoryEvent::PlanUpdated {
            steps: vec![
                plan_step("first", TaskPlanStatus::Completed),
                plan_step("second", TaskPlanStatus::InProgress),
            ],
        },
    ]));
    assert_eq!(
        task.facts.plan,
        Some(vec![
            plan_step("first", TaskPlanStatus::Completed),
            plan_step("second", TaskPlanStatus::InProgress),
        ])
    );
}

#[test]
fn a_recorded_plan_is_not_none() {
    let project = Project::new("alt85");
    let task = task_from_log(log(vec![
        intent("operator-1", "Gaby", project),
        TaskHistoryEvent::PlanUpdated {
            steps: vec![plan_step("only", TaskPlanStatus::Pending)],
        },
    ]));
    assert_eq!(
        task.facts.plan,
        Some(vec![plan_step("only", TaskPlanStatus::Pending)])
    );
}

#[test]
fn a_task_without_a_plan_has_none() {
    let project = Project::new("alt85");
    let task = task_from_log(log(vec![intent("operator-1", "Gaby", project)]));
    assert_eq!(task.facts.plan, None);
}

// The display projection reads `payload -> '$.data.steps'` from the newest
// `plan_updated`, so an empty update is JSON `[]` rather than NULL: an explicit empty
// plan, not the absence of one.
#[test]
fn an_empty_plan_update_is_an_explicit_empty_plan() {
    let project = Project::new("alt85");
    let task = task_from_log(log(vec![
        intent("operator-1", "Gaby", project),
        TaskHistoryEvent::PlanUpdated { steps: Vec::new() },
    ]));
    assert_eq!(task.facts.plan, Some(Vec::new()));
}

#[test]
fn a_task_without_a_failure_has_no_error() {
    let project = Project::new("alt86");
    let task = task_from_log(log(vec![intent("operator-1", "Gaby", project)]));
    assert_eq!(task.facts.last_error, None);
}

#[test]
fn the_newest_failure_is_the_error() {
    let project = Project::new("alt86");
    let task = task_from_log(log(vec![
        intent("operator-1", "Gaby", project),
        execution_failed("the first failure"),
        execution_failed("the newest failure"),
    ]));
    assert_eq!(task.facts.last_error.as_deref(), Some("the newest failure"));
}

#[test]
fn a_turn_started_clears_the_error() {
    let project = Project::new("alt86");
    let task = task_from_log(log(vec![
        intent("operator-1", "Gaby", project),
        execution_failed("the failure"),
        turn_started(),
    ]));
    assert_eq!(task.facts.last_error, None);
}

#[test]
fn a_failure_after_a_retry_is_visible() {
    let project = Project::new("alt86");
    let task = task_from_log(log(vec![
        intent("operator-1", "Gaby", project),
        execution_failed("the first failure"),
        turn_started(),
        execution_failed("the failure after the retry"),
    ]));
    assert_eq!(
        task.facts.last_error.as_deref(),
        Some("the failure after the retry")
    );
}

#[test]
fn a_rename_leaves_the_owner_and_project_unchanged() {
    let project = Project::new("alt84");
    let renamed = task_from_log(log(vec![
        intent("operator-1", "Gaby", project.clone()),
        TaskHistoryEvent::TaskTitleSet {
            title: "a title".to_owned(),
        },
    ]));
    let unrenamed = task_from_log(log(vec![intent("operator-1", "Gaby", project.clone())]));
    assert_eq!(renamed.facts.title.as_deref(), Some("a title"));
    assert_eq!(unrenamed.facts.title, None);
    assert_eq!(renamed.facts.operator_id, unrenamed.facts.operator_id);
    assert_eq!(renamed.facts.operator_label, unrenamed.facts.operator_label);
    assert_eq!(renamed.facts.project, unrenamed.facts.project);
    assert_eq!(renamed.facts.project, Some(project));
    assert_eq!(renamed.facts.operator_id.as_deref(), Some("operator-1"));
    assert_eq!(renamed.facts.operator_label.as_deref(), Some("Gaby"));
}

#[test]
fn a_task_without_pull_request_history_has_none() {
    let project = Project::new("alt87");
    let task = task_from_log(log(vec![intent("operator-1", "Gaby", project)]));
    assert!(task.pull_requests.is_empty());
    assert!(task.pull_request_observations.is_empty());
}

#[test]
fn distinct_linked_pull_requests_keep_append_order() {
    let project = Project::new("alt87");
    let task = task_from_log(log(vec![
        intent("operator-1", "Gaby", project),
        linked("42", "42"),
        linked("43", "43"),
    ]));
    assert_eq!(linked_ids(&task), ["42", "43"]);
}

// The display projection groups every `pull_request_linked` row without breaking a
// tie, so a link recorded twice reads back twice rather than as a link that was
// still the same one.
#[test]
fn a_replayed_link_keeps_every_recorded_row() {
    let project = Project::new("alt87");
    let task = task_from_log(log(vec![
        intent("operator-1", "Gaby", project),
        linked("42", "42"),
        linked("42", "42"),
        linked("43", "43"),
    ]));
    assert_eq!(linked_ids(&task), ["42", "42", "43"]);
}

#[test]
fn the_newest_observation_per_pull_request_wins() {
    let project = Project::new("alt87");
    let task = task_from_log(log(vec![
        intent("operator-1", "Gaby", project),
        observed("42", "first"),
        observed("42", "second"),
        observed("43", "only"),
    ]));
    assert_eq!(summaries(&task), ["second", "only"]);
}

// The view keeps one row per pull request — the greatest sequence — and emits the
// kept rows in sequence order, so an id whose latest look is the older row moves
// back behind the id observed after it.
#[test]
fn observation_order_follows_each_latest_sequence() {
    let project = Project::new("alt87");
    let task = task_from_log(log(vec![
        intent("operator-1", "Gaby", project),
        observed("43", "43 first"),
        observed("42", "42 only"),
        observed("43", "43 second"),
    ]));
    assert_eq!(summaries(&task), ["42 only", "43 second"]);
}

// The observation view does not join the link view, so an observation of a pull
// request the task never linked still reads back.
#[test]
fn an_observation_of_an_unlinked_pull_request_is_kept() {
    let project = Project::new("alt87");
    let task = task_from_log(log(vec![
        intent("operator-1", "Gaby", project),
        observed("99", "unlinked"),
    ]));
    assert!(task.pull_requests.is_empty());
    assert_eq!(summaries(&task), ["unlinked"]);
}

#[test]
fn a_later_look_reorders_the_pull_requests_it_touched() {
    let project = Project::new("alt87");
    let task = task_from_log(log(vec![
        intent("operator-1", "Gaby", project),
        linked("42", "42"),
        observed("42", "42 first"),
        linked("43", "43"),
        observed("43", "43 only"),
        observed("42", "42 second"),
    ]));
    assert_eq!(linked_ids(&task), ["42", "43"]);
    assert_eq!(summaries(&task), ["43 only", "42 second"]);
}

// The id of the single link a decision carries, or nothing when it carries none.
fn decision_id(events: Vec<TaskHistoryEvent>) -> Option<String> {
    match events.as_slice() {
        [TaskHistoryEvent::PullRequestLinked { pull_request }] => Some(pull_request.id.clone()),
        _ => None,
    }
}

#[test]
fn a_pull_request_the_task_never_linked_is_recorded() {
    let project = Project::new("alt88");
    let task = task_from_log(log(vec![intent("operator-1", "Gaby", project)]));
    assert_eq!(
        decision_id(link_if_missing(&task, &pull_request("42"))).as_deref(),
        Some("42")
    );
}

#[test]
fn a_pull_request_already_replayed_is_not_linked_again() {
    let project = Project::new("alt88");
    let task = task_from_log(log(vec![
        intent("operator-1", "Gaby", project),
        linked("42", "42"),
    ]));
    assert!(link_if_missing(&task, &pull_request("42")).is_empty());
}

// The display projection keeps every recorded link row, so a hand-appended duplicate
// replays as two rows. The decision still sees the pull request as linked and records
// nothing more.
#[test]
fn a_replayed_duplicate_link_still_counts_as_linked() {
    let project = Project::new("alt88");
    let task = task_from_log(log(vec![
        intent("operator-1", "Gaby", project),
        linked("42", "42"),
        linked("42", "42"),
    ]));
    assert!(link_if_missing(&task, &pull_request("42")).is_empty());
}

#[test]
fn a_distinct_pull_request_id_is_recorded_beside_the_one_already_linked() {
    let project = Project::new("alt88");
    let task = task_from_log(log(vec![
        intent("operator-1", "Gaby", project),
        linked("42", "42"),
    ]));
    assert_eq!(
        decision_id(link_if_missing(&task, &pull_request("43"))).as_deref(),
        Some("43")
    );
}

// One observation with an explicit merge state, so the decision's unknown-merge rule
// can be told apart from a genuine change to another field.
fn observation(
    pull_request_id: &str,
    summary: &str,
    merge_state: MergeState,
) -> PullRequestObservation {
    PullRequestObservation {
        pull_request_id: pull_request_id.to_owned(),
        state: PullRequestState {
            head_sha: "0".repeat(40),
            checks_passing: 0,
            checks_failing: 0,
            checks_pending: 0,
            checks_cancelled: 0,
            merge_state,
            checks_settle_by_ms: 0,
            failing_checks: Vec::new(),
            pending_checks: Vec::new(),
            cancelled_checks: Vec::new(),
            latest_review: None,
            comment_count: 0,
            latest_comment: None,
        },
        summary: summary.to_owned(),
    }
}

// The `(pull request, summary)` each recorded observation in a decision carries, in
// the order the batch accepted them.
fn observed_pairs(events: &[TaskHistoryEvent]) -> Vec<(&str, &str)> {
    events
        .iter()
        .filter_map(|event| match event {
            TaskHistoryEvent::PullRequestObserved { observation } => Some((
                observation.pull_request_id.as_str(),
                observation.summary.as_str(),
            )),
            _ => None,
        })
        .collect()
}

#[test]
fn an_exact_repeat_observation_is_not_recorded_again() {
    let project = Project::new("alt89");
    let task = task_from_log(log(vec![
        intent("operator-1", "Gaby", project),
        observed("42", "known"),
    ]));
    let repeat = observation("42", "known", MergeState::Clear);
    assert!(observation_events(&task, &[repeat]).is_empty());
}

// GitHub reads mergeability as unknown before it reports what it is. That is the
// provider thinking, not the pull request moving, so the known observation stands.
#[test]
fn an_unknown_merge_state_over_a_known_state_is_not_recorded() {
    let project = Project::new("alt89");
    let task = task_from_log(log(vec![
        intent("operator-1", "Gaby", project),
        observed("42", "known"),
    ]));
    let thinking = observation("42", "known", MergeState::Unknown);
    assert!(observation_events(&task, &[thinking]).is_empty());
    assert_eq!(summaries(&task), ["known"]);
}

// An unknown merge state says nothing only when nothing else moved: a check that
// settled while the merge state was still unknown is still news.
#[test]
fn an_unknown_merge_state_with_a_genuine_change_is_recorded() {
    let project = Project::new("alt89");
    let task = task_from_log(log(vec![
        intent("operator-1", "Gaby", project),
        observed("42", "known"),
    ]));
    let mut moved = observation("42", "known", MergeState::Unknown);
    moved.state.head_sha = "1".repeat(40);
    assert_eq!(
        observed_pairs(&observation_events(&task, &[moved])),
        [("42", "known")]
    );
}

// The SQLite store decides each observation against the row it just wrote in the same
// transaction, so a repeat of an id in one batch is measured against the copy the
// batch already accepted, not the older row in the log.
#[test]
fn a_repeated_id_in_a_batch_is_measured_against_the_one_just_accepted() {
    let project = Project::new("alt89");
    let task = task_from_log(log(vec![intent("operator-1", "Gaby", project)]));
    let events = observation_events(
        &task,
        &[
            observation("42", "first", MergeState::Clear),
            observation("42", "first", MergeState::Clear),
        ],
    );
    assert_eq!(observed_pairs(&events), [("42", "first")]);
}

#[test]
fn a_later_copy_of_a_repeated_id_replaces_the_one_just_accepted() {
    let project = Project::new("alt89");
    let task = task_from_log(log(vec![intent("operator-1", "Gaby", project)]));
    let events = observation_events(
        &task,
        &[
            observation("42", "first", MergeState::Clear),
            observation("42", "second", MergeState::Clear),
        ],
    );
    assert_eq!(observed_pairs(&events), [("42", "first"), ("42", "second")]);
}

#[test]
fn distinct_ids_in_a_batch_are_recorded_independently() {
    let project = Project::new("alt89");
    let task = task_from_log(log(vec![intent("operator-1", "Gaby", project)]));
    let events = observation_events(
        &task,
        &[
            observation("42", "42 only", MergeState::Clear),
            observation("43", "43 only", MergeState::Clear),
        ],
    );
    assert_eq!(
        observed_pairs(&events),
        [("42", "42 only"), ("43", "43 only")]
    );
}

// A batch that only repeats what the log already holds says nothing and writes
// nothing, even while another id in the same batch does move.
#[test]
fn only_the_observations_that_changed_are_recorded() {
    let project = Project::new("alt89");
    let task = task_from_log(log(vec![
        intent("operator-1", "Gaby", project),
        observed("42", "known"),
    ]));
    let events = observation_events(
        &task,
        &[
            observation("42", "known", MergeState::Clear),
            observation("43", "new", MergeState::Clear),
        ],
    );
    assert_eq!(observed_pairs(&events), [("43", "new")]);
}

// One pause with a reason the watch selector reads or must refuse.
fn execution_paused(reason: TaskExecutionPauseReason) -> TaskHistoryEvent {
    TaskHistoryEvent::ExecutionPaused {
        execution_status: TaskExecutionStatus::Paused,
        has_sandbox: false,
        has_capsule: false,
        execution_pause_reason: reason,
        capsule_path: String::new(),
    }
}

// The accepted ending the selector must never read as a watch.
fn task_completed() -> TaskHistoryEvent {
    TaskHistoryEvent::TaskCompleted {
        execution_status: TaskExecutionStatus::Completed,
    }
}

// Whether a log is a candidate the pull request watch would look at, with the task
// kept: the typed-replay half of the selector, over the same `task_from_log` the store
// projects.
fn is_watch(events: Vec<TaskHistoryEvent>) -> bool {
    let task = task_from_log(log(events));
    is_pull_request_watch(true, &task)
}

// A task that is working or about to, or stopped on something it waits on, is a
// watch; one paused on a reason it does not watch on is not.
#[test]
fn a_pending_task_is_a_pull_request_watch() {
    let project = Project::new("alt90");
    assert!(is_watch(vec![intent("operator-1", "Gaby", project)]));
}

#[test]
fn a_running_task_is_a_pull_request_watch() {
    let project = Project::new("alt90");
    assert!(is_watch(vec![
        intent("operator-1", "Gaby", project),
        turn_started(),
    ]));
}

#[test]
fn a_task_paused_on_its_checks_is_a_pull_request_watch() {
    let project = Project::new("alt90");
    assert!(is_watch(vec![
        intent("operator-1", "Gaby", project),
        execution_paused(TaskExecutionPauseReason::AwaitingReviewChecks),
    ]));
}

#[test]
fn a_task_paused_on_the_operator_is_a_pull_request_watch() {
    let project = Project::new("alt90");
    assert!(is_watch(vec![
        intent("operator-1", "Gaby", project),
        execution_paused(TaskExecutionPauseReason::AwaitingOperator),
    ]));
}

#[test]
fn a_task_paused_for_another_reason_is_not_a_pull_request_watch() {
    let project = Project::new("alt90");
    assert!(!is_watch(vec![
        intent("operator-1", "Gaby", project),
        execution_paused(TaskExecutionPauseReason::AwaitingLimit),
    ]));
}

#[test]
fn an_accepted_task_is_not_a_pull_request_watch() {
    let project = Project::new("alt90");
    assert!(!is_watch(vec![
        intent("operator-1", "Gaby", project),
        task_completed(),
    ]));
}

#[test]
fn a_failed_task_is_not_a_pull_request_watch() {
    let project = Project::new("alt90");
    assert!(!is_watch(vec![
        intent("operator-1", "Gaby", project),
        execution_failed("the run failed"),
    ]));
}

#[test]
fn a_removed_task_is_not_a_pull_request_watch() {
    let project = Project::new("alt90");
    let task = task_from_log(log(vec![
        intent("operator-1", "Gaby", project),
        turn_started(),
    ]));
    assert!(!is_pull_request_watch(false, &task));
}

// The selector reads the status, not the links: an unlinked running task is a
// candidate the store returns, and the resident's own `watches_pull_requests` drops it
// there. A linked one is a candidate too, so the store's membership is the same with
// or without a link.
#[test]
fn a_link_does_not_change_whether_a_task_is_a_candidate() {
    let project = Project::new("alt90");
    let unlinked = task_from_log(log(vec![
        intent("operator-1", "Gaby", project.clone()),
        turn_started(),
    ]));
    let linked = task_from_log(log(vec![
        intent("operator-1", "Gaby", project),
        turn_started(),
        linked("42", "42"),
    ]));
    assert!(unlinked.pull_requests.is_empty());
    assert!(!linked.pull_requests.is_empty());
    assert!(is_pull_request_watch(true, &unlinked));
    assert!(is_pull_request_watch(true, &linked));
}

// The newest status and pause reason win: a task that recovered from a wait is read by
// its newest status, and a task paused after working is read by the pause.
#[test]
fn the_newest_status_and_pause_reason_are_what_the_selector_reads() {
    let project = Project::new("alt90");
    assert!(is_watch(vec![
        intent("operator-1", "Gaby", project.clone()),
        execution_paused(TaskExecutionPauseReason::AwaitingLimit),
        turn_started(),
    ]));
    assert!(!is_watch(vec![
        intent("operator-1", "Gaby", project),
        turn_started(),
        execution_paused(TaskExecutionPauseReason::AwaitingLimit),
    ]));
}

// The candidates a store returns, by id, in the order it returns them.
async fn watch_ids(state: &TaskState) -> Vec<String> {
    state
        .list_pull_request_watches()
        .await
        .expect("the watch candidates")
        .into_iter()
        .map(|task| task.id)
        .collect()
}

// The ids the seed says are candidates, in the order the newest event gives them: the
// tasks are founded and touched one after another, so the newest event order is the
// creation order reversed.
fn expected_watch_ids(seeded: &[(String, bool)]) -> Vec<String> {
    seeded
        .iter()
        .rev()
        .filter(|(_, candidate)| *candidate)
        .map(|(id, _)| id.clone())
        .collect()
}

// The issue's matrix, founded and touched in a known order on one store. Each entry is
// the task id and whether the selector should return it.
async fn seed_watch_matrix(state: &TaskState) -> Vec<(String, bool)> {
    let project = Project::new("alt90");
    let draft = || TaskDraft {
        intent: "watch a pull request".to_owned(),
        project: project.clone(),
        operator_id: "operator-1".to_owned(),
        operator_label: "Gaby".to_owned(),
        host: "alt90-host".to_owned(),
        agent_kind: None,
        agent_conversation_id: None,
    };
    let mut seeded: Vec<(String, bool)> = Vec::new();
    // pending, linked
    let id = state.create(draft(), None, &[]).await.expect("a task").id;
    state
        .append_events(&id, &[linked("10", "10")])
        .await
        .expect("a link");
    seeded.push((id, true));
    // running, linked
    let id = state.create(draft(), None, &[]).await.expect("a task").id;
    state
        .append_events(&id, &[turn_started(), linked("20", "20")])
        .await
        .expect("a run and a link");
    seeded.push((id, true));
    // paused on its checks, linked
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
    // paused on the operator, linked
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
    // paused for another reason, linked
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
    // completed, linked
    let id = state.create(draft(), None, &[]).await.expect("a task").id;
    state
        .append_events(&id, &[task_completed(), linked("60", "60")])
        .await
        .expect("a completion and a link");
    seeded.push((id, false));
    // failed, linked
    let id = state.create(draft(), None, &[]).await.expect("a task").id;
    state
        .append_events(
            &id,
            &[execution_failed("the run failed"), linked("70", "70")],
        )
        .await
        .expect("a failure and a link");
    seeded.push((id, false));
    // running, then removed
    let id = state.create(draft(), None, &[]).await.expect("a task").id;
    state
        .append_events(&id, &[turn_started(), linked("80", "80")])
        .await
        .expect("a run and a link");
    state.remove(&id).await.expect("a removal");
    seeded.push((id, false));
    // pending, unlinked
    let id = state.create(draft(), None, &[]).await.expect("a task").id;
    seeded.push((id, true));
    // running, unlinked
    let id = state.create(draft(), None, &[]).await.expect("a task").id;
    state
        .append_events(&id, &[turn_started()])
        .await
        .expect("a run");
    seeded.push((id, true));
    // paused for another reason, unlinked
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

// A live Postgres+SQLite parity check for the watch selector. Without
// `ALTITUDE_TEST_POSTGRES` it only asserts the SQLite reference, so CI needs no
// server. With it, the Postgres side runs in a uniquely named schema that is dropped
// at the end, so a live run never reads or writes the operator's data.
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

// The gate a look applies under the write guard: a linked task that is awake or
// stopped on something it waits on watches its pull requests, and nothing else does.
#[test]
fn a_linked_awake_task_watches_its_pull_requests() {
    let project = Project::new("alt91");
    let task = task_from_log(log(vec![
        intent("operator-1", "Gaby", project),
        turn_started(),
        linked("42", "42"),
    ]));
    assert!(task.watches_pull_requests());
}

#[test]
fn an_unlinked_awake_task_does_not_watch_its_pull_requests() {
    let project = Project::new("alt91");
    let task = task_from_log(log(vec![
        intent("operator-1", "Gaby", project),
        turn_started(),
    ]));
    assert!(!task.watches_pull_requests());
}

#[test]
fn an_accepted_linked_task_does_not_watch_its_pull_requests() {
    let project = Project::new("alt91");
    let task = task_from_log(log(vec![
        intent("operator-1", "Gaby", project),
        linked("42", "42"),
        task_completed(),
    ]));
    assert!(!task.watches_pull_requests());
}

// The snapshot a look records, told apart by the pull request state it carries.
fn shown(snapshot: &str) -> TaskHistoryEvent {
    TaskHistoryEvent::PullRequestsShown {
        pull_requests: snapshot.to_owned(),
        is_nudge: false,
    }
}

// The snapshots a history holds, in the order they replay.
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
        operator_label: "Gaby".to_owned(),
        host: host.to_owned(),
        agent_kind: None,
        agent_conversation_id: None,
    }
}

// A running task with one linked pull request, the shape a look is asked about.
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

// The deterministic look outcomes, by name rather than task id, so both stores can be
// compared without sharing identities: `ended` is whether the look returned the task,
// and the snapshots are the `pull_requests_shown` events it recorded, in replay order.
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

// The issue's look matrix: eligible, no-op, missing, unlinked, removed, accepted and
// an ordered multi-event batch. The SQLite outcomes are asserted always, so CI needs
// no server; when `ALTITUDE_TEST_POSTGRES` is set the same matrix runs on a live
// Postgres in a uniquely named, fixture-owned schema that is dropped at the end, so a
// live run never reads or writes the operator's data.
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

// Show `one` only while the history has shown nothing, so an overlapping look whose
// CAS lost re-reads the winner's snapshot and decides nothing.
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

// Keep the identical no-op outcome, then force a stale decision over the real
// revision CAS. The first callback has already received its snapshot before the
// competing writer commits, so a serial schedule cannot accidentally pass.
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
        // The production callback is synchronous. Block only this fixture worker;
        // the competing async test task can still run on the other runtime workers.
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
                    // This decision uses the OLD history provided to the callback.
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

// A message or a resolution naming a thread nobody opened is not a thread: the fold
// only makes one from `thread_opened`, the same row the SQLite `task_threads` view
// joins to, so neither store can mistake it for an open thread.
#[test]
fn a_thread_the_log_never_raised_is_not_a_thread() {
    let project = Project::new("alt92");
    let log = log(vec![
        intent("operator-1", "Gaby", project),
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
    ]);
    assert!(threads_from_events("alt92-task", &log.events).is_empty());
}

// A thread the log raised and then resolved is still a thread: resolution is a
// transition, not a deletion, so its task remains the answer.
#[test]
fn a_resolved_thread_is_still_a_thread() {
    let project = Project::new("alt92");
    let log = log(vec![
        intent("operator-1", "Gaby", project),
        TaskHistoryEvent::ThreadOpened {
            thread: NewThread {
                id: "alt92-thread".to_owned(),
                kind: ThreadKind::BlockingQuestion,
                title: "A question".to_owned(),
                body: "Ask".to_owned(),
                raised_at_ms: 2,
                proposal: None,
            },
        },
        TaskHistoryEvent::ThreadResolved {
            thread_id: "alt92-thread".to_owned(),
            by: ThreadAuthor::Operator,
            resolving_message_id: None,
        },
    ]);
    let threads = threads_from_events("alt92-task", &log.events);
    assert_eq!(threads.len(), 1);
    assert!(threads[0].resolved);
}

// A task a thread lookup needs, founded with no history of its own.
fn thread_draft() -> TaskDraft {
    TaskDraft {
        intent: "resolve a task's question thread".to_owned(),
        project: Project::new("alt92"),
        operator_id: "operator-1".to_owned(),
        operator_label: "Gaby".to_owned(),
        host: "alt92-host".to_owned(),
        agent_kind: None,
        agent_conversation_id: None,
    }
}

// The issue's lookup matrix, by name rather than task id, so both stores can be
// compared without sharing identities.
async fn task_thread_outcomes(state: &TaskState) -> Vec<String> {
    let mut outcomes = Vec::new();

    // A known, open thread.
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

    // An unknown thread id on a task whose log is known.
    let found = state
        .task_for_thread(&open, "alt92-unknown")
        .await
        .expect("a lookup");
    outcomes.push(format!("unknown:{}", found.is_some()));

    // A known thread id under a task that does not exist.
    let found = state
        .task_for_thread("alt92-missing", &open_thread)
        .await
        .expect("a lookup");
    outcomes.push(format!("missing-task:{}", found.is_some()));

    // A known thread id under the wrong task.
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

    // A resolved thread is still a thread.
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

    // A message and a resolution naming a thread nobody opened are not a thread.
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

    // A removed task keeps its thread readable; the caller proves it is in play.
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

    // An accepted task keeps its thread readable too.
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

// The issue's lookup matrix: open, unknown, missing task, wrong task, resolved,
// ghost, removed and accepted. The SQLite outcomes are asserted always, so CI needs no
// server; when `ALTITUDE_TEST_POSTGRES` is set the same matrix runs on a live Postgres
// in a uniquely named, fixture-owned schema that is dropped at the end, so a live run
// never reads or writes the operator's data.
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

// One recorded memory write as a task carries it: the project the file belongs to, the
// path, the contents (or a tombstone), and the time the writing is claimed for.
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

// A memory state as stable lines, a tombstone distinguished from a write by its absent
// `=` and its original time.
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

// A task to hang a project's memory events on, with no history of its own.
fn memory_draft(project: &str) -> TaskDraft {
    TaskDraft {
        intent: "carry the project's memory".to_owned(),
        project: Project::new(project),
        operator_id: "operator-1".to_owned(),
        operator_label: "Gaby".to_owned(),
        host: "alt93-host".to_owned(),
        agent_kind: None,
        agent_conversation_id: None,
    }
}

// The issue's synthetic parity fixture, seeded only through the store API both stores
// share. Out-of-order writes settle on the newest time; an equal-time pair is broken by
// the append order, so a write then a tombstone removes and a tombstone then a write
// revives; a path's winner is per path and per project; a removed or accepted task's
// memory still reads; and a project with no recorded write answers empty. Paths use a
// mix of case and directories so the byte order (SQLite's BINARY, Postgres's `C`) is
// observable.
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
                // Out of order: the 300ms write is appended first and the 100ms after,
                // and the newest time still wins over the higher sequence.
                memory_event("alt93-a", "a.md", Some("newest"), 300),
                memory_event("alt93-a", "a.md", Some("older"), 100),
                // Equal time, later append wins: a write then a tombstone removes.
                memory_event("alt93-a", "docs/beta.md", Some("first"), 200),
                memory_event("alt93-a", "docs/beta.md", None, 200),
                // Equal time the other way: a tombstone then a write revives the file,
                // keeping the tombstone's original time.
                memory_event("alt93-a", "Z.md", None, 400),
                memory_event("alt93-a", "Z.md", Some("revived"), 400),
                // Two more paths, so the result has to be ordered.
                memory_event("alt93-a", "docs/alpha.md", Some("alpha"), 10),
                memory_event("alt93-a", "z.md", Some("zed"), 20),
            ],
        )
        .await
        .expect("memory events");

    // A second project's identical path is independent of the first's.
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

    // A removed task's memory is not filtered out: the read is over events, not tasks.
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

    // An accepted task's memory is not filtered out either.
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

// The issue's parity fixture: the newest write per path wins by time with the append
// sequence breaking a tie, tombstones come back with their original time, paths and
// projects are independent, a removed or accepted task's memory still reads, and an
// unknown project is empty. The SQLite outcomes are asserted always, so CI needs no
// server; with `ALTITUDE_TEST_POSTGRES` the same fixture runs on a live Postgres in a
// uniquely named, fixture-owned schema that is dropped at the end, so a live run never
// reads or writes the operator's data.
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

// A task to hang a control request on, with no history of its own.
fn control_draft(host: &str) -> TaskDraft {
    TaskDraft {
        intent: "record a control request".to_owned(),
        project: Project::new("alt94"),
        operator_id: "operator-1".to_owned(),
        operator_label: "Gaby".to_owned(),
        host: host.to_owned(),
        agent_kind: None,
        agent_conversation_id: None,
    }
}

// A running turn the request can name, told apart by its id.
fn turn_started_on(turn_id: &str) -> TaskHistoryEvent {
    TaskHistoryEvent::TurnStarted {
        execution_status: TaskExecutionStatus::Running,
        turn_id: turn_id.to_owned(),
        sandbox_id: "alt94-sandbox".to_owned(),
        execution_mode: TaskExecutionMode::Autopilot,
        answering_thread_id: None,
    }
}

// The control requests a history holds, as `mode@turn`, so the exact payload and the
// turn each one is addressed to are both visible.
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

// The turns a history started, so a request can be shown to start none of its own.
fn started_turns(events: &[(i64, TaskHistoryEvent)]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|(_, event)| match event {
            TaskHistoryEvent::TurnStarted { turn_id, .. } => Some(turn_id.as_str()),
            _ => None,
        })
        .collect()
}

// The event is the whole record of a control request: the mode asked for and the turn
// that receives it, and nothing else. Its exact JSON is the payload both stores write.
#[test]
fn a_control_request_records_only_its_mode_and_turn() {
    let event = TaskHistoryEvent::ControlRequested {
        requested_mode: TaskExecutionMode::Operator,
        turn_id: "alt94-turn-1".to_owned(),
    };
    assert_eq!(
        serde_json::to_string(&event).expect("a payload"),
        r#"{"type":"control_requested","data":{"requested_mode":"operator","turn_id":"alt94-turn-1"}}"#
    );
}

// One direct request, as the recorded event and the fact that it implied neither a
// claim nor a start. A refused request is `err`, since the two stores refuse a gone
// task by different names.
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

// The issue's synthetic matrix, seeded only through the store API both stores share:
// a running task takes a request for the mode it names on the turn it names, the other
// mode and turn are not confused, a task that does not exist is refused, and a removed
// task is the observed divergence -- SQLite's append writes to it and reads it back,
// while the external store refuses it the way it refuses every other append.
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

// The issue's control-request matrix. The SQLite outcomes are asserted always, so CI
// needs no server; when `ALTITUDE_TEST_POSTGRES` is set the same matrix runs on a live
// Postgres in a uniquely named, fixture-owned schema that is dropped at the end, so a
// live run never reads or writes the operator's data. The recorded cases are identical
// on both stores; a removed task is the one case they answer differently, and each
// store's own answer is asserted rather than hidden.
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

// A stopped task's plain-message draft, the shape every case in the matrix starts
// from.
fn operator_input_draft(host: &str) -> TaskDraft {
    TaskDraft {
        intent: "do the work".to_owned(),
        project: Project::new("alt95"),
        operator_id: "operator-1".to_owned(),
        operator_label: "Gaby".to_owned(),
        host: host.to_owned(),
        agent_kind: None,
        agent_conversation_id: None,
    }
}

// The operator words a steer or wake carries, as `body|delivery`, in replay order, so
// the message both stores recorded and the delivery it kept are visible.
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

// The bullets of a wake opening, without the timestamp each line carries, so a stopped
// task's prompt can be compared between stores that wrote it at different times while
// its order is still asserted.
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

// One plain message and what it left in the log: the status the task is in after, the
// inputs a steer or wake carried, the wake openings, and how many events the call
// added, so a refusal can be shown to have written nothing. A refusal is its exact
// words.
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

// The issue's plain-message matrix, seeded only through the store API both stores
// share: a running task is steered, a stopped one is woken and queued with the prompt
// its history renders, a task that is missing, removed or another operator's is
// refused with the same words and no write, an accepted task and one awaiting transfer
// are refused with their own words, and a delivery replay lands once.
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

// The issue's plain-message matrix. The SQLite outcomes are asserted always, so CI
// needs no server; when `ALTITUDE_TEST_POSTGRES` is set the same matrix runs on a live
// Postgres in a uniquely named, fixture-owned schema that is dropped at the end, so a
// live run never reads or writes the operator's data. Every case is identical on both
// stores: both refuse a missing, removed or wrong-owner task with the same words and
// no write, because the authorized path proves ownership from the same read that builds
// the events on either backend.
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

// Two plain messages landing on one stopped task at once: the revision CAS lets only
// one wake and queue it, and the loser re-reads the pending task and steers the turn
// the winner queued. Whatever the interleaving, both messages are kept and the wake
// happens once, so a lost race can neither drop a message nor queue two turns. The
// rounds only make the CAS-lost path likely; the assertion holds for every schedule.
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

// A live Postgres store in its own schema, dropped by the caller. `None` without
// `ALTITUDE_TEST_POSTGRES`, so CI needs no server and the operator's database is
// never touched.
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
