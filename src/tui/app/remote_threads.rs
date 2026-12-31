use iroh::EndpointAddr;
use tokio::sync::mpsc;

use crate::{
    config::{Config, DEFAULT_PORT, HttpsRemote},
    remote::{LinkClient, RemoteKeyStatus, RemoteKeys, meet},
    task::Thread,
    tui::screens,
};

use std::path::Path;

use crate::task::picture;
use crate::tui::widgets::{alert::Alert, list};
use screens::threads::ThreadFocus;

use super::*;

impl App {
    pub(super) async fn remote_peer(
        address: &str,
        keys: &RemoteKeys,
    ) -> Result<EndpointAddr, String> {
        let remembered = keys
            .remembered(address)
            .await
            .map_err(|error| error.to_string())?;
        let sighting = meet(address, DEFAULT_PORT, remembered.as_deref())
            .await
            .map_err(|error| error.to_string())?;
        if sighting.key_status == RemoteKeyStatus::Changed {
            return Err(format!(
                "{address} is not the machine this client knew; trust its new key \
                 in Settings → Remotes first"
            ));
        }
        Ok(sighting.ticket.into())
    }

    pub(super) async fn collect_remote_pictures(
        address: &str,
        threads: &[Thread],
        keys: &RemoteKeys,
        client: &LinkClient,
        store: &Path,
    ) {
        let ids: Vec<String> = threads
            .iter()
            .flat_map(|thread| thread.messages.iter())
            .flat_map(|message| picture::take(&message.body).1)
            .map(|stored| stored.id)
            .collect();
        if ids.is_empty() {
            return;
        }
        let Ok(peer) = Self::remote_peer(address, keys).await else {
            return;
        };
        for id in ids {
            if picture::bytes(store, &id).is_some() {
                continue;
            }
            if let Ok(bytes) = client.picture(peer.clone(), &id).await {
                let _ = picture::store(store, &bytes);
            }
        }
    }

    pub(super) async fn read_remote_threads(
        address: &str,
        task_id: &str,
        config: &Config,
        keys: &RemoteKeys,
        client: &LinkClient,
    ) -> Result<Vec<Thread>, String> {
        if HttpsRemote::is_https(address) {
            return Self::https_threads(config, address, task_id).await;
        }
        let peer = Self::remote_peer(address, keys).await?;
        client
            .threads(peer, task_id)
            .await
            .map_err(|error| error.to_string())
    }

    pub(super) fn act_on_remote_input(
        &self,
        remote: RemoteThreads,
        body: String,
        replies: &mpsc::Sender<RemoteThreadsReply>,
    ) {
        let client = self.link.clone();
        let keys = self.remote_keys.clone();
        let replies = replies.clone();
        tokio::spawn(async move {
            let result = if HttpsRemote::is_https(&remote.address) {
                Err(
                    "Plain agent messages are not available over HTTPS; reply in a thread instead."
                        .to_owned(),
                )
            } else {
                async {
                    let peer = Self::remote_peer(&remote.address, &keys).await?;
                    client
                        .express_input(peer, &remote.task_id, &body)
                        .await
                        .map_err(|error| error.to_string())
                }
                .await
            };
            let _ = replies
                .send(RemoteThreadsReply::Sent { remote, result })
                .await;
        });
    }

    pub(in crate::tui) fn act_on_remote_thread(
        &self,
        thread_id: String,
        action: RemoteThreadAction,
        answer: Option<String>,
        replies: &mpsc::Sender<RemoteThreadsReply>,
    ) {
        let Some(remote) = self.remote_threads.clone() else {
            return;
        };
        let client = self.link.clone();
        let keys = self.remote_keys.clone();
        let config = self.config.clone();
        let replies = replies.clone();
        tokio::spawn(async move {
            let result = Self::send_remote_thread_action(
                &remote,
                &thread_id,
                action,
                answer.as_deref(),
                &config,
                &keys,
                &client,
            )
            .await;
            let _ = replies
                .send(RemoteThreadsReply::Resolved {
                    remote,
                    thread_id,
                    action,
                    result,
                })
                .await;
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn send_remote_thread_action(
        remote: &RemoteThreads,
        thread_id: &str,
        action: RemoteThreadAction,
        answer: Option<&str>,
        config: &Config,
        keys: &RemoteKeys,
        client: &LinkClient,
    ) -> Result<(), String> {
        if HttpsRemote::is_https(&remote.address) {
            return match action {
                RemoteThreadAction::Reply => {
                    Self::https_reply(
                        config,
                        &remote.address,
                        &remote.task_id,
                        thread_id,
                        answer.unwrap_or_default(),
                    )
                    .await
                }
                RemoteThreadAction::Accept => {
                    Self::https_accept(config, &remote.address, &remote.task_id, thread_id).await
                }
                RemoteThreadAction::Resolve | RemoteThreadAction::Reopen => Err(
                    "Resolving or reopening a thread is not available over HTTPS; reply or accept instead."
                        .to_owned(),
                ),
            };
        }
        let peer = Self::remote_peer(&remote.address, keys).await?;
        match action {
            RemoteThreadAction::Reply => client
                .reply_in_thread(peer, &remote.task_id, thread_id, answer.unwrap_or_default())
                .await
                .map_err(|error| error.to_string()),
            RemoteThreadAction::Resolve => client
                .resolve_thread(peer, &remote.task_id, thread_id)
                .await
                .map_err(|error| error.to_string()),
            RemoteThreadAction::Reopen => client
                .reopen_thread(peer, &remote.task_id, thread_id)
                .await
                .map_err(|error| error.to_string()),
            RemoteThreadAction::Accept => client
                .accept_review(peer, &remote.task_id, thread_id)
                .await
                .map_err(|error| error.to_string()),
        }
    }

    pub(in crate::tui) fn remote_threads_resolved(&mut self, reply: RemoteThreadsReply) {
        match reply {
            RemoteThreadsReply::Opened { remote, threads } => {
                if !self.is_current_remote_threads(&remote) {
                    return;
                }
                self.remote_threads_loading = false;
                match threads {
                    Ok(threads) => {
                        self.all_threads = threads;
                        self.threads.clear();
                        self.threads_list = list::List::default();
                        self.apply_thread_view();
                        self.reset_thread_message();
                    }
                    // The screen stays open with what it has, which is nothing
                    // new: the operator can retry by opening it again.
                    Err(error) => self.say(error),
                }
            }
            RemoteThreadsReply::Sent { remote, result } => {
                if !self.is_current_remote_threads(&remote) {
                    return;
                }
                match result {
                    Ok(()) => {
                        self.alert = Some(Alert::note("Message sent to the agent."));
                    }
                    Err(error) => self.problem(error),
                }
            }
            RemoteThreadsReply::Resolved {
                remote,
                thread_id,
                action,
                result,
            } => {
                if !self.is_current_remote_threads(&remote) {
                    return;
                }
                match result {
                    Ok(()) => match action {
                        RemoteThreadAction::Reply => {}
                        RemoteThreadAction::Resolve => {
                            self.resolve_thread_locally(&thread_id, true);
                            self.select_next_open_thread();
                        }
                        RemoteThreadAction::Reopen => {
                            self.resolve_thread_locally(&thread_id, false);
                        }
                        RemoteThreadAction::Accept => {
                            // Accepting is the end of the task on the machine that
                            // ran it, so the card goes here too, and the list is
                            // where the next one is.
                            self.remote_tasks.retain(|held| {
                                !(held.address == remote.address
                                    && held.summary.id == remote.task_id)
                            });
                            self.leave_threads();
                            self.say("Task completed");
                        }
                    },
                    Err(error) => self.say(error),
                }
            }
        }
    }

    pub(super) fn is_current_remote_threads(&self, remote: &RemoteThreads) -> bool {
        self.remote_threads.as_ref() == Some(remote)
    }

    pub(super) fn open_remote_threads(
        &mut self,
        held: HeldTask,
        replies: &mpsc::Sender<RemoteThreadsReply>,
    ) {
        self.remote_threads_attempt = self.remote_threads_attempt.wrapping_add(1);
        let remote = RemoteThreads {
            address: held.address,
            task_id: held.summary.id,
            attempt: self.remote_threads_attempt,
        };
        self.remote_threads = Some(remote.clone());
        self.remote_threads_loading = true;
        self.thread_task_id = Some(remote.task_id.clone());
        self.all_threads.clear();
        self.threads.clear();
        self.threads_list = list::List::default();
        self.thread_arrivals.clear();
        self.thread_focus = ThreadFocus::List;
        self.thread_message_cursor = 0;
        self.thread_scroll = u16::MAX;
        self.thread_composer = None;
        self.thread_plan_open = false;
        self.foreground = Foreground::Threads;
        let client = self.link.clone();
        let keys = self.remote_keys.clone();
        let config = self.config.clone();
        let replies = replies.clone();
        let pictures = self.config.attachments_dir();
        tokio::spawn(async move {
            let threads = Self::read_remote_threads(
                &remote.address,
                &remote.task_id,
                &config,
                &keys,
                &client,
            )
            .await;
            if let Ok(threads) = &threads
                && !HttpsRemote::is_https(&remote.address)
            {
                // The pictures a remote raised are named by digest; the ones this
                // machine does not hold are fetched before the conversation is shown,
                // so a screen never draws a placeholder it could have had.
                Self::collect_remote_pictures(&remote.address, threads, &keys, &client, &pictures)
                    .await;
            }
            let _ = replies
                .send(RemoteThreadsReply::Opened { remote, threads })
                .await;
        });
    }
}
