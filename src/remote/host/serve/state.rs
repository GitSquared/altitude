use std::error::Error;

use uuid::Uuid;

use crate::config::Config;
use crate::task::store::{
    ClaimOutcome, ReplyContinuation, ReplyOutcome, SettleOutcome, StartDraft, StartOutcome,
    TaskState,
};
use crate::task::{
    NewThread, TaskExecutionMode, TaskExecutionPauseReason, TaskExecutionStatus, TaskHistoryEvent,
    ThreadKind, TurnOutcome,
};
use crate::vcs::now_ms;

use super::settings::ServeSettings;
use crate::cli::StateRest;

// The state-only one-shot host. It walks the pause -> reply -> resume journey against
// the configured task store with no sandbox and no agent, so an external store can be
// proved usable from the one-shot host without the resident tracker and TUI. The
// display projection and the resident's other operations are not ported yet; this is
// the slice of the journey they are not needed for.
//
// The turn is a no-op agent: it finishes the task when the operator has said something
// the last run never read, and asks a question when they have not. That is enough to
// exercise every write the journey makes without pretending to be a harness.
pub(super) async fn run(
    config: &Config,
    settings: &ServeSettings,
    only_task: Option<String>,
    rest: StateRest,
) -> Result<(), Box<dyn Error>> {
    let state = TaskState::open(config, settings.store.as_ref()).await?;
    let identity = config.identity()?;
    let due = state.discover_due().await?;
    for candidate in due {
        if let Some(only) = &only_task
            && &candidate.id != only
        {
            continue;
        }
        let claim_id = Uuid::new_v4().to_string();
        match state.claim(&candidate.id, &claim_id, &identity.id).await? {
            ClaimOutcome::Applied | ClaimOutcome::Held => {}
            // Another caller got here first, or the task stopped being due between the
            // list and the claim. Losing the race is an ordinary answer.
            ClaimOutcome::Refused => continue,
        }
        return turn(&state, &candidate.id, rest).await;
    }
    println!("idle");
    Ok(())
}

// One state-only turn. A task this invocation claimed is provisioned, started, and
// brought to a rest: completed when the operator has left something the last run never
// read, paused on a question when they have not.
async fn turn(state: &TaskState, task_id: &str, rest: StateRest) -> Result<(), Box<dyn Error>> {
    let sandbox_id = match state.sandbox_id(task_id).await? {
        Some(sandbox_id) => sandbox_id,
        None => {
            let sandbox_id = format!("state-{}", Uuid::new_v4());
            let recorded = state
                .append_guarded(
                    task_id,
                    &[TaskHistoryEvent::SandboxProvisioned {
                        has_sandbox: true,
                        sandbox_id: sandbox_id.clone(),
                    }],
                )
                .await?;
            if !recorded {
                return Err("the task moved while its sandbox was being recorded".into());
            }
            sandbox_id
        }
    };

    let turn_id = Uuid::new_v4().to_string();
    let draft = StartDraft {
        turn_id: turn_id.clone(),
        sandbox_id,
        execution_mode: TaskExecutionMode::Autopilot,
        answering_thread_id: None,
    };
    match state.start(task_id, &draft).await? {
        StartOutcome::Started | StartOutcome::AlreadyStarted => {}
        StartOutcome::Refused(reason) => return Err(reason.into()),
        StartOutcome::Contended => {
            return Err("the task was being written to continuously".into());
        }
    }

    if matches!(rest, StateRest::Completed) {
        let events = [
            TaskHistoryEvent::TurnEnded {
                turn_id: turn_id.clone(),
                outcome: TurnOutcome::Continued,
                exit_code: Some(0),
            },
            TaskHistoryEvent::TaskCompleted {
                execution_status: TaskExecutionStatus::Completed,
            },
        ];
        match state.settle(task_id, &turn_id, &events).await? {
            SettleOutcome::Settled | SettleOutcome::AlreadySettled => {}
            SettleOutcome::Refused(reason) => return Err(reason.into()),
            SettleOutcome::Contended => {
                return Err("the task was being written to continuously".into());
            }
        }
        println!("completed {task_id}");
        return Ok(());
    }

    let thread_id = Uuid::new_v4().to_string();
    let events = [
        TaskHistoryEvent::ThreadOpened {
            thread: NewThread {
                id: thread_id.clone(),
                kind: ThreadKind::BlockingQuestion,
                title: "The state-only turn has nothing more to do".to_owned(),
                body: "Reply to this thread and the next invocation resumes the task.".to_owned(),
                raised_at_ms: now_ms(),
                proposal: None,
            },
        },
        TaskHistoryEvent::TurnEnded {
            turn_id: turn_id.clone(),
            outcome: TurnOutcome::AwaitingOperator,
            exit_code: Some(0),
        },
        TaskHistoryEvent::ExecutionPaused {
            execution_status: TaskExecutionStatus::Paused,
            has_sandbox: true,
            has_capsule: false,
            execution_pause_reason: TaskExecutionPauseReason::AwaitingOperator,
            capsule_path: String::new(),
        },
    ];
    match state.settle(task_id, &turn_id, &events).await? {
        SettleOutcome::Settled | SettleOutcome::AlreadySettled => {}
        SettleOutcome::Refused(reason) => return Err(reason.into()),
        SettleOutcome::Contended => {
            return Err("the task was being written to continuously".into());
        }
    }
    println!("paused {task_id} {thread_id}");
    Ok(())
}

// The state-only external caller: record an operator's reply in the configured store,
// keyed by the caller's durable id, without the interface. The id is the whole
// idempotency contract, so an Iroh request id or a hosted webhook's verified delivery id
// makes a retried delivery land once.
pub(super) async fn reply(
    config: &Config,
    settings: &ServeSettings,
    task: &str,
    thread: &str,
    body: &str,
    reply_id: &str,
    operator: Option<String>,
) -> Result<(), Box<dyn Error>> {
    let state = TaskState::open(config, settings.store.as_ref()).await?;
    let operator = match operator {
        Some(operator) => operator,
        None => config.identity()?.id,
    };
    match state.reply(&operator, task, thread, reply_id, body).await? {
        ReplyOutcome::Recorded(receipt) => {
            let continuation = match receipt.continuation {
                Some(ReplyContinuation::Queued { .. }) => "queued",
                Some(ReplyContinuation::Steered) => "steered",
                None => "recorded",
            };
            println!("replied {} {continuation}", receipt.reply_id);
            Ok(())
        }
        ReplyOutcome::Refused(reason) => Err(reason.into()),
        ReplyOutcome::Contended => {
            Err("the task changed while the reply was recorded; retry with the same id".into())
        }
        ReplyOutcome::Missing => Err("no such task in this task store".into()),
    }
}
