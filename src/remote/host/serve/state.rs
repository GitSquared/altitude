use std::error::Error;
use std::fs;
use std::io::{self, Read};
use std::str::FromStr;
use std::sync::Arc;

use axum::{
    body::{Bytes, to_bytes},
    extract::State,
    http::{
        HeaderMap, StatusCode,
        header::{HeaderName, HeaderValue},
    },
};

use crate::agent::AgentKind;
use crate::cli::{CreateTaskArgs, IntakeArgs};
use crate::config::Config;
use crate::task::store::{ReplyContinuation, ReplyOutcome, TaskState, init_store};
use crate::task::{Delivery, TaskDraft};

use super::intake::{LinearIntake, webhook};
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
    match state.reply(operator, task, thread, reply_id, body).await? {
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
    let scoped = config.for_operator(&args.operator)?;
    // Read-only: an intake never creates or rewrites the operator's settings, and
    // several callers reading one operator's projects must not contend on the settings
    // lock. A project the operator has not written does not exist for this caller.
    let operator_settings = scoped
        .settings_if_written()
        .ok_or_else(|| format!("operator {} has no settings on this machine", args.operator))?;
    let project = operator_settings
        .project(&args.project)
        .cloned()
        .ok_or_else(|| format!("operator {} has no project {}", args.operator, args.project))?;
    let agent = match args.agent.as_deref() {
        Some(agent) => AgentKind::from_str(agent).map_err(|error| error.to_string())?,
        None => project
            .agent
            .or_else(|| operator_settings.agent())
            .ok_or_else(|| {
                format!(
                    "no agent is chosen for project {}; pass --agent claude or --agent pi",
                    args.project
                )
            })?,
    };
    let draft = TaskDraft {
        intent: args.intent.clone(),
        project,
        operator_id: args.operator.clone(),
        operator_label: args
            .operator_label
            .clone()
            .unwrap_or_else(|| args.operator.clone()),
        host: config.identity()?.label.clone(),
        agent_kind: Some(agent),
        agent_conversation_id: Some(crate::agent_engines().engine(agent).new_conversation_id()),
    };
    let state = TaskState::open(config, settings.store.as_ref()).await?;
    let receipt = state
        .admit(
            draft,
            &Delivery {
                id: args.delivery_id.clone(),
            },
        )
        .await?;
    println!(
        "{} {}",
        if receipt.created {
            "created"
        } else {
            "replayed"
        },
        receipt.task_id
    );
    Ok(())
}

// The hosted Linear intake: one signed delegation-create, committed without the
// interface, a worker or the store's execution owner. The body is the raw webhook the
// tracker signed; a later `serve once` claims the task it committed. It reaches the
// same handler a hosted `POST` reaches, so the CLI and the request path cannot drift.
pub(super) async fn linear_intake(
    config: &Config,
    settings: &ServeSettings,
    args: &IntakeArgs,
) -> Result<(), Box<dyn Error>> {
    let body = match &args.body {
        Some(path) => {
            fs::read(path).map_err(|error| format!("could not read {}: {error}", path.display()))?
        }
        None => {
            let mut body = Vec::new();
            io::stdin().read_to_end(&mut body)?;
            body
        }
    };
    let intake = LinearIntake::open(config, settings).await?;
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("linear-signature"),
        HeaderValue::from_str(&args.signature)?,
    );
    headers.insert(
        HeaderName::from_static("linear-delivery"),
        HeaderValue::from_str(&args.delivery_id)?,
    );
    let response = webhook(State(Arc::new(intake)), headers, Bytes::from(body)).await;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await?;
    let line = String::from_utf8_lossy(&bytes);
    let line = line.trim_end();
    if !line.is_empty() {
        println!("{line}");
    }
    match status {
        StatusCode::OK => Ok(()),
        other => Err(format!("the Linear intake was refused with HTTP {other}").into()),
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
