// Regression tests for the Postgres task projection: the newest recorded title and
// plan replay into the task a resident list/watch reads, a task never renamed or
// planned keeps `None`, the recorded failure replays until a new turn starts, an
// empty plan update is an explicit empty plan, the linked pull requests and their
// latest observations replay as the SQLite views read them, and a batch of
// observations records only the states that actually changed. They are pure folds
// over a `TaskLog`, so they run everywhere and touch no database.

use super::*;
use crate::project::Project;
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
