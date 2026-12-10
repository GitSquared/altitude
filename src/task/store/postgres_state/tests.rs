// Regression tests for the Postgres task projection: the newest recorded title
// replays into the task a resident list/watch reads, and a task never renamed keeps
// `None`, while the project and operator the intent expressed are left alone. They are
// pure folds over a `TaskLog`, so they run everywhere and touch no database.

use super::*;
use crate::project::Project;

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
