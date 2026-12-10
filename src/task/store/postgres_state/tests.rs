// Regression tests for the Postgres task projection: the newest recorded title and
// plan replay into the task a resident list/watch reads, a task never renamed or
// planned keeps `None`, the recorded failure replays until a new turn starts, and an
// empty plan update is an explicit empty plan, as the SQLite projection reads it.
// They are pure folds over a `TaskLog`, so they run everywhere and touch no database.

use super::*;
use crate::project::Project;
use crate::task::{TaskPlanStatus, TaskPlanStep};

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
