use super::*;

impl<E> TaskRecorder<E>
where
    E: IsolationEngine + Clone + 'static,
{
    pub(super) fn stopped_events(&self, error: String) -> Vec<TaskHistoryEvent> {
        failure_events(error).to_vec()
    }
}

pub(super) fn restart_events(task: &Task, said: &str) -> Vec<TaskHistoryEvent> {
    notice_event(
        task,
        &format!(
            "altitude on {} restarted and is picking this task back up. {said}",
            task.host
        ),
    )
}

pub(super) fn was_running(events: &[TaskHistoryEvent]) -> bool {
    events
        .iter()
        .rev()
        .find_map(|event| match event {
            TaskHistoryEvent::TurnStarted { .. } => Some(true),
            TaskHistoryEvent::TurnEnded { .. } => Some(false),
            _ => None,
        })
        .unwrap_or(false)
}

pub(super) fn woke_up_saying(task: &Task, interrupted: bool) -> String {
    if interrupted {
        return "Its run was cut in half by the restart, so it picks the work back up.".to_owned();
    }
    if task.waits_on_pull_requests() {
        return "It was waiting on its pull requests, and the machine is watching them again."
            .to_owned();
    }
    if task.facts.waits_on_operator() {
        return "It was waiting on the operator, and still is.".to_owned();
    }
    "Its sandbox was saved when the machine went down, so the work resumes where it left off."
        .to_owned()
}

pub(super) fn resumed(task: &Task, capsule_path: String) -> TaskHistoryEvent {
    if task.waits_on_pull_requests() {
        TaskHistoryEvent::ExecutionPaused {
            execution_status: TaskExecutionStatus::Paused,
            has_sandbox: false,
            has_capsule: true,
            execution_pause_reason: TaskExecutionPauseReason::AwaitingReviewChecks,
            capsule_path,
        }
    } else if task.facts.waits_on_operator() {
        TaskHistoryEvent::ExecutionPaused {
            execution_status: TaskExecutionStatus::Paused,
            has_sandbox: false,
            has_capsule: true,
            execution_pause_reason: TaskExecutionPauseReason::AwaitingOperator,
            capsule_path,
        }
    } else {
        TaskHistoryEvent::ExecutionRecovered {
            execution_status: TaskExecutionStatus::Pending,
            has_sandbox: false,
            has_capsule: true,
            capsule_path,
        }
    }
}
