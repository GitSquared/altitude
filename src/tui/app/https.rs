use std::{future::Future, time::Duration};

use tokio::time::sleep;

use crate::{
    agent::AgentKind,
    config::{Config, HttpsRemote},
    isolation::IsolationEngine,
    remote::{OperatorClient, OperatorError, TaskSummary, Transfer, bring_https_home},
    task::{TaskHistoryEvent, TaskRunner, Thread},
};

use super::*;

const HTTPS_ATTEMPTS: usize = 4;
const HTTPS_RETRY_DELAY: Duration = Duration::from_millis(250);
pub(in crate::tui) const HTTPS_POLL: Duration = Duration::from_secs(2);

async fn retry<T, F, Fut>(operation: F) -> Result<T, String>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<T, OperatorError>>,
{
    let mut attempt = 0;
    loop {
        attempt += 1;
        match operation().await {
            Ok(value) => return Ok(value),
            Err(error) if error.is_retryable() && attempt < HTTPS_ATTEMPTS => {
                sleep(HTTPS_RETRY_DELAY * attempt as u32).await;
            }
            Err(error) => return Err(error.to_string()),
        }
    }
}

fn client(config: &Config, address: &str) -> Result<OperatorClient, String> {
    let remote = HttpsRemote::from_address(address)
        .ok_or_else(|| format!("{address} is not an HTTPS remote"))?;
    OperatorClient::load(config, &remote).map_err(|error| error.to_string())
}

impl App {
    pub(in crate::tui) fn is_https_remote(address: &str) -> bool {
        HttpsRemote::is_https(address)
    }

    pub(in crate::tui) async fn https_tasks(
        config: &Config,
        address: &str,
    ) -> Result<Vec<TaskSummary>, String> {
        let client = client(config, address)?;
        retry(|| async { client.list().await }).await
    }

    pub(in crate::tui) async fn https_threads(
        config: &Config,
        address: &str,
        task_id: &str,
    ) -> Result<Vec<Thread>, String> {
        let client = client(config, address)?;
        retry(|| async { client.threads(task_id).await }).await
    }

    pub(in crate::tui) async fn https_submit_task(
        config: &Config,
        address: &str,
        project: &str,
        intent: &str,
        agent: AgentKind,
    ) -> Result<(), String> {
        let client = client(config, address)?;
        let delivery_id = format!("tui-delivery:{}", uuid::Uuid::new_v4());
        let agent = Some(agent.to_string().to_ascii_lowercase());
        let receipt = retry(|| async {
            client
                .submit(project, intent, agent.clone(), &delivery_id)
                .await
        })
        .await?;
        tracing::debug!(
            task = %receipt.task_id,
            created = receipt.created,
            "submitted a task to an HTTPS remote"
        );
        Ok(())
    }

    pub(in crate::tui) async fn https_reply(
        config: &Config,
        address: &str,
        task_id: &str,
        thread_id: &str,
        body: &str,
    ) -> Result<(), String> {
        let client = client(config, address)?;
        let reply_id = format!("tui-reply:{}", uuid::Uuid::new_v4());
        let receipt =
            retry(|| async { client.reply(task_id, thread_id, &reply_id, body).await }).await?;
        tracing::debug!(
            reply = %receipt.reply_id,
            continuation = receipt.continuation,
            "replied in an HTTPS task thread"
        );
        Ok(())
    }

    pub(in crate::tui) async fn https_accept(
        config: &Config,
        address: &str,
        task_id: &str,
        thread_id: &str,
    ) -> Result<(), String> {
        let client = client(config, address)?;
        let receipt = retry(|| async { client.accept(task_id, thread_id).await }).await?;
        tracing::debug!(
            task = %receipt.task_id,
            created = receipt.created,
            "accepted an HTTPS review"
        );
        Ok(())
    }

    pub(in crate::tui) async fn recover_https_takeover<E>(
        config: &Config,
        local_task_id: &str,
        addresses: &[String],
        runner: &TaskRunner<E>,
        transfer: &Transfer,
    ) -> Result<String, String>
    where
        E: IsolationEngine + Clone + 'static,
    {
        let history = runner
            .events(local_task_id)
            .await
            .map_err(|error| error.to_string())?;
        let binding = history.iter().find_map(|(_, event)| match event {
            TaskHistoryEvent::TransferArriving {
                transfer_id,
                source,
                remote_task_id: Some(remote_task_id),
                owner: Some(owner),
                ..
            } => Some((
                transfer_id.clone(),
                source.clone(),
                remote_task_id.clone(),
                owner.clone(),
            )),
            _ => None,
        });
        let Some((transfer_id, source, remote_task_id, owner)) = binding else {
            return Err("This task is being moved".into());
        };
        let Some((address, remote)) = addresses.iter().find_map(|address| {
            let remote = HttpsRemote::from_address(address)?;
            (remote.coordinator().to_string() == source).then(|| (address.clone(), remote))
        }) else {
            return Err(format!(
                "Could not recover the HTTPS takeover: add coordinator {source} in Settings → Remotes"
            ));
        };
        let local_owner = config.identity().map_err(|error| error.to_string())?.id;
        if local_owner != owner {
            return Err("This pending takeover belongs to another operator identity".into());
        }
        let client = OperatorClient::load(config, &remote).map_err(|error| error.to_string())?;
        let outcome = bring_https_home(
            config,
            &client,
            &remote_task_id,
            Some(&transfer_id),
            &owner,
            runner,
            Some(transfer),
        )
        .await?;
        tracing::debug!(
            task = %outcome.task_id,
            transfer = %outcome.transfer_id,
            address = %address,
            "recovered an HTTPS takeover"
        );
        Ok(outcome.task_id)
    }

    pub(in crate::tui) async fn https_takeover<E>(
        config: &Config,
        address: &str,
        task_id: &str,
        runner: &TaskRunner<E>,
        transfer: &Transfer,
    ) -> Result<String, String>
    where
        E: IsolationEngine + Clone + 'static,
    {
        let remote = HttpsRemote::parse(address)
            .map_err(str::to_owned)?
            .ok_or_else(|| format!("{address} is not an HTTPS remote"))?;
        let client = OperatorClient::load(config, &remote).map_err(|error| error.to_string())?;
        let owner = config.identity().map_err(|error| error.to_string())?.id;
        let outcome = bring_https_home(
            config,
            &client,
            task_id,
            None,
            &owner,
            runner,
            Some(transfer),
        )
        .await?;
        tracing::debug!(
            task = %outcome.task_id,
            transfer = %outcome.transfer_id,
            "took over an HTTPS task"
        );
        Ok(outcome.task_id)
    }
}
