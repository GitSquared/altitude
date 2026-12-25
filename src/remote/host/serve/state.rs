use std::error::Error;
use std::str::FromStr;

use crate::agent::AgentKind;
use crate::cli::CreateTaskArgs;
use crate::config::Config;
use crate::task::store::{ReplyContinuation, ReplyOutcome, TaskState, init_store};
use crate::task::{Delivery, TaskDraft, TaskError};

use super::settings::ServeSettings;

// The state-only external caller: record an operator's reply in the configured store,
// keyed by the caller's durable id, without the interface. The id is the whole
// idempotency contract, so an Iroh request id or a hosted webhook's verified delivery id
// makes a retried delivery land once.
//
// The operator is named explicitly and must own the task; the reply is never recorded
// silently under this machine's identity. A store error propagates as a failure rather
// than being read as an absent or refused reply, so the caller cannot mistake an
// unreachable store for a delivered one.
pub(super) async fn reply(
    config: &Config,
    settings: &ServeSettings,
    task: &str,
    thread: &str,
    body: &str,
    reply_id: &str,
    operator: &str,
) -> Result<(), Box<dyn Error>> {
    let state = TaskState::open(config, settings.store.as_ref()).await?;
    match record_reply(&state, operator, task, thread, body, reply_id).await {
        Ok(replied) => {
            println!("replied {} {}", replied.reply_id, replied.continuation);
            Ok(())
        }
        Err(refusal) => Err(refusal.message().into()),
    }
}

// The reply underneath both callers: the hosted `serve reply` command and the
// authenticated HTTPS operator surface. The same store operation, the same durable id,
// the same owner check, so the two cannot drift into two orchestration paths.
#[derive(Debug)]
pub(super) enum ReplyRefusal {
    // The task is not this operator's, the thread is not on it, the task is inactive, or
    // the reply id already names another message.
    Forbidden(String),
    // No such task in this store.
    Missing(String),
    // The append position moved under every attempt; retry with the same id.
    Conflict(String),
    // The store could not be reached or written.
    Unavailable(String),
}

impl ReplyRefusal {
    fn message(&self) -> String {
        match self {
            Self::Forbidden(message)
            | Self::Missing(message)
            | Self::Conflict(message)
            | Self::Unavailable(message) => message.clone(),
        }
    }
}

pub(super) struct Replied {
    pub reply_id: String,
    // One of `queued`, `steered` or `recorded`: the one thing this reply set moving.
    pub continuation: &'static str,
}

pub(super) async fn record_reply(
    state: &TaskState,
    operator: &str,
    task: &str,
    thread: &str,
    body: &str,
    reply_id: &str,
) -> Result<Replied, ReplyRefusal> {
    match state.reply(operator, task, thread, reply_id, body).await {
        Ok(ReplyOutcome::Recorded(receipt)) => Ok(Replied {
            reply_id: receipt.reply_id,
            continuation: match receipt.continuation {
                Some(ReplyContinuation::Queued { .. }) => "queued",
                Some(ReplyContinuation::Steered) => "steered",
                None => "recorded",
            },
        }),
        Ok(ReplyOutcome::Refused(reason)) => Err(ReplyRefusal::Forbidden(reason.to_owned())),
        Ok(ReplyOutcome::Contended) => Err(ReplyRefusal::Conflict(
            "the task changed while the reply was recorded; retry with the same id".into(),
        )),
        Ok(ReplyOutcome::Missing) => Err(ReplyRefusal::Missing(
            "no such task in this task store".into(),
        )),
        Err(error) => Err(ReplyRefusal::Unavailable(error.to_string())),
    }
}

// The read-only external caller: one task, or the whole store, read from the selected
// store and printed as JSON. It writes nothing, so an operator can inspect an external
// store without the interface and without the store changing under them. A store that
// cannot be reached is an error, not an empty answer.
pub(super) async fn read(
    config: &Config,
    settings: &ServeSettings,
    task: Option<&str>,
    due_only: bool,
) -> Result<(), Box<dyn Error>> {
    let state = TaskState::open(config, settings.store.as_ref()).await?;
    match task {
        Some(task_id) => {
            let read = state
                .read_task(task_id)
                .await?
                .ok_or_else(|| format!("no such task in this task store: {task_id}"))?;
            println!("{}", serde_json::to_string(&read)?);
        }
        None => {
            let mut reads = state.read_tasks().await?;
            reads.retain(|read| read.kept);
            if due_only {
                reads.retain(|read| read.is_due());
            }
            println!("{}", serde_json::to_string(&reads)?);
        }
    }
    Ok(())
}

// The intake caller: one runnable task, created through the same rules the resident
// uses and keyed by a delivery id the caller keeps across retries. The operator's own
// settings are what say the project exists, so a caller cannot create work in a project
// this machine does not hold, and an existing delivery id is returned only after that
// check has passed. The task is created pending, so the next `serve once` claims it.
pub(super) async fn create_task(
    config: &Config,
    settings: &ServeSettings,
    args: &CreateTaskArgs,
) -> Result<(), Box<dyn Error>> {
    let submitted = submit_task(
        config,
        settings,
        SubmitRequest {
            operator: &args.operator,
            operator_label: args.operator_label.as_deref(),
            project: &args.project,
            agent: args.agent.as_deref(),
            intent: &args.intent,
            delivery_id: &args.delivery_id,
        },
    )
    .await;
    match submitted {
        Ok(submitted) => {
            println!(
                "{} {}",
                if submitted.created {
                    "created"
                } else {
                    "replayed"
                },
                submitted.task_id
            );
            Ok(())
        }
        Err(refusal) => Err(refusal.message().into()),
    }
}

// Coordinator-local administrative recovery only. The caller has independently
// established that the exact named worker cannot execute again. No HTTP client
// receives this authority.
pub(super) async fn fail_stopped_worker(
    config: &Config,
    settings: &ServeSettings,
    task: &str,
    turn: &str,
    worker: &str,
    yes: bool,
) -> Result<(), Box<dyn Error>> {
    use crate::task::store::SettleOutcome;
    if !yes {
        return Err("pass --yes only after establishing the exact named worker is stopped".into());
    }
    let state = TaskState::open(config, settings.store.as_ref()).await?;
    match state.fail_stopped_https_worker(task, turn, worker).await? {
        SettleOutcome::Settled => println!("failed {task} {turn}"),
        SettleOutcome::AlreadySettled => println!("replayed {task} {turn}"),
        SettleOutcome::Refused(reason) => return Err(reason.into()),
        SettleOutcome::Contended => return Err("the task changed during recovery".into()),
    }
    Ok(())
}

// The intake underneath both callers: the hosted `serve task create` command and the
// authenticated HTTPS operator surface. One admission rule, one delivery key.
#[derive(Debug)]
pub(super) enum SubmitRefusal {
    // The operator has no settings on this machine, no such project, or no agent chosen.
    Forbidden(String),
    // The delivery id already names different work.
    Rejected(String),
    // The store could not be reached or written.
    Unavailable(String),
}

impl SubmitRefusal {
    fn message(&self) -> String {
        match self {
            Self::Forbidden(message) | Self::Rejected(message) | Self::Unavailable(message) => {
                message.clone()
            }
        }
    }
}

pub(super) struct Submitted {
    pub task_id: String,
    // False when the delivery id was already committed: the same task, nothing written.
    pub created: bool,
}

// What one submit names. The operator is the authenticated identity; the label is how
// they are introduced to the agent, and defaults to the identity.
pub(super) struct SubmitRequest<'a> {
    pub operator: &'a str,
    pub operator_label: Option<&'a str>,
    pub project: &'a str,
    pub agent: Option<&'a str>,
    pub intent: &'a str,
    pub delivery_id: &'a str,
}

pub(super) async fn submit_task(
    config: &Config,
    settings: &ServeSettings,
    request: SubmitRequest<'_>,
) -> Result<Submitted, SubmitRefusal> {
    let SubmitRequest {
        operator,
        operator_label,
        project: project_name,
        agent,
        intent,
        delivery_id,
    } = request;
    let scoped = config
        .for_operator(operator)
        .map_err(|error| SubmitRefusal::Forbidden(error.to_string()))?;
    // Read-only: an intake never creates or rewrites the operator's settings, and
    // several callers reading one operator's projects must not contend on the settings
    // lock. A project the operator has not written does not exist for this caller.
    let operator_settings = scoped.settings_if_written().ok_or_else(|| {
        SubmitRefusal::Forbidden(format!(
            "operator {operator} has no settings on this machine"
        ))
    })?;
    let project = operator_settings
        .project(project_name)
        .cloned()
        .ok_or_else(|| {
            SubmitRefusal::Forbidden(format!("operator {operator} has no project {project_name}"))
        })?;
    let agent = match agent {
        Some(agent) => {
            AgentKind::from_str(agent).map_err(|error| SubmitRefusal::Forbidden(error.to_string()))?
        }
        None => project
            .agent
            .or_else(|| operator_settings.agent())
            .ok_or_else(|| {
                SubmitRefusal::Forbidden(format!(
                    "no agent is chosen for project {project_name}; pass --agent claude or --agent pi"
                ))
            })?,
    };
    let draft = TaskDraft {
        intent: intent.to_owned(),
        project,
        operator_id: operator.to_owned(),
        operator_label: operator_label.unwrap_or(operator).to_owned(),
        host: config
            .identity()
            .map_err(|error| SubmitRefusal::Unavailable(error.to_string()))?
            .label
            .clone(),
        agent_kind: Some(agent),
        agent_conversation_id: Some(crate::agent_engines().engine(agent).new_conversation_id()),
    };
    let state = TaskState::open(config, settings.store.as_ref())
        .await
        .map_err(|error| SubmitRefusal::Unavailable(error.to_string()))?;
    match state
        .admit(
            draft,
            &Delivery {
                id: delivery_id.to_owned(),
            },
        )
        .await
    {
        Ok(receipt) => Ok(Submitted {
            task_id: receipt.task_id,
            created: receipt.created,
        }),
        Err(TaskError::OperationRejected(reason)) => {
            Err(SubmitRefusal::Rejected(reason.to_owned()))
        }
        Err(error) => Err(SubmitRefusal::Unavailable(error.to_string())),
    }
}

// The schema an external store needs before it can answer a read or a reply. It is
// idempotent, and only Postgres needs it: SQLite is this machine's own database and
// migrates itself.
pub(super) async fn prepare_store(settings: &ServeSettings) -> Result<(), Box<dyn Error>> {
    let Some(store) = settings.store.as_ref() else {
        return Err(
            "this remote has no [store]; `serve store init` prepares only the external store \
             [store] selects"
                .into(),
        );
    };
    init_store(store).await
}

// Clear the invocation owner a crashed one-shot left behind, after the operator has
// established the holder named by `store_busy` is gone. A fail-closed owner has no
// expiry, so this is the only way the row goes away. The owner is part of the command:
// a stale retry or a second operator clears only the exact owner they verified, never a
// newer one that has taken the store since.
pub(super) async fn reconcile(
    config: &Config,
    settings: &ServeSettings,
    yes: bool,
    owner: &str,
) -> Result<(), Box<dyn Error>> {
    if !yes {
        return Err("pass --yes once you have established the named holder is gone".into());
    }
    let state = TaskState::open(config, settings.store.as_ref()).await?;
    match state.reconcile_owner(owner).await? {
        Some(cleared) => println!("reconciled: released invocation {cleared}"),
        None => {
            println!("reconciled: invocation {owner} no longer owns the store; nothing was cleared")
        }
    }
    Ok(())
}
