use crate::{
    isolation::{EnvironmentProgress, Pressure},
    task::{Task, TaskExecutionStatus},
};

// Where a task stands on the machine: what is in front of it in the queue, what the
// machine already has on it, and what is being done to this task if the machine has
// picked it up. One answer, because a queue number alone cannot say whether a wait is
// a queue, a machine with no room, or a start under way.
pub struct QueuePlace {
    pub ahead: usize,
    pub on_machine: usize,
    pub holding: Option<Pressure>,
    pub start: Option<Start>,
}

// A start is minutes of work before the first sandbox exists, and the steps of an
// environment build are what fills them. Calling that a wait for a sandbox told the
// operator nothing about a machine that was working the whole time.
pub enum Start {
    Provisioning,
    Building(EnvironmentProgress),
}

// The one rule for whether a task may enter the queue, asked by the screens and by
// the claim that starts one. A task named due in two places is a task whose second
// answer is the bug.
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

// The order the machine would take these in, and the one the screens show. It is one
// list because a queue numbered in one place and served from another is two answers
// to the same question.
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
