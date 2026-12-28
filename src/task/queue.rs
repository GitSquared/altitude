use crate::{
    isolation::{EnvironmentProgress, Pressure},
    task::{Task, TaskExecutionStatus},
};

pub struct QueuePlace {
    pub ahead: usize,
    pub on_machine: usize,
    pub holding: Option<Pressure>,
    pub start: Option<Start>,
}

pub enum Start {
    Provisioning,
    Building(EnvironmentProgress),
}

pub(crate) fn is_due(task: &Task) -> bool {
    is_due_facts(&task.facts.execution_status, task.facts.is_borrowed())
}

// The same rule for a caller that has only the facts, so a store projecting a subset
// of a task decides eligibility exactly as the queue does.
pub(crate) fn is_due_facts(execution_status: &TaskExecutionStatus, borrowed: bool) -> bool {
    *execution_status == TaskExecutionStatus::Pending
        // A borrowed task is worked at a desk or not at all, so it never enters a
        // queue: scheduling it would be this machine running someone else's work.
        && !borrowed
}

pub fn tasks_waiting_to_start(tasks: &[Task]) -> Vec<&Task> {
    let mut waiting: Vec<&Task> = tasks.iter().filter(|task| is_due(task)).collect();
    waiting.reverse();
    waiting
}

pub fn waits_for_room(task: &Task) -> bool {
    !task.facts.has_sandbox
}

pub fn tasks_waiting_for_room(tasks: &[Task]) -> Vec<&Task> {
    tasks_waiting_to_start(tasks)
        .into_iter()
        .filter(|task| waits_for_room(task))
        .collect()
}

pub fn place_in_queue(tasks: &[Task], task_id: &str) -> Option<usize> {
    tasks_waiting_for_room(tasks)
        .iter()
        .position(|task| task.id == task_id)
}
