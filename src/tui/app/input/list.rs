use std::{io, mem};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use tokio::sync::mpsc;

use crate::{
    credentials::CredentialShellEvent,
    isolation::IsolationEngine,
    task::TaskRecorder,
    tui::keys::{is_remove, is_secondary},
    tui::popups,
    tui::screens,
};

use popups::confirm::PendingConfirm;
use popups::new_task::NewTask;
use popups::send_task::SendTask;
use screens::get_started::Focus as SetupFocus;

use super::*;

impl App {
    pub(in crate::tui) async fn list_key<E>(
        &mut self,
        key: KeyEvent,
        recorder: &TaskRecorder<E>,
        remote_threads: &mpsc::Sender<RemoteThreadsReply>,
    ) -> io::Result<bool>
    where
        E: IsolationEngine + Clone + 'static,
    {
        // A task belongs to the machine running it, so a key does the same thing
        // wherever the card is drawn and only the trip differs: a task on another
        // machine is reached over the link rather than called directly. Taking one
        // over has to move it here first, and its question says so.
        if is_secondary(key) {
            if let Some(held) = self.selected_held()
                && Self::is_https_remote(&held.address)
            {
                self.problem(
                    "Taking over an HTTPS task is unavailable: its worker is not resident and \
                     its sandbox exists only during a bounded turn. Reply, review, or accept it \
                     here instead.",
                );
                return Ok(false);
            }
            let asked = self.selected_held().map(|held| {
                let agent = held
                    .summary
                    .agent
                    .map(|kind| kind.to_string().to_ascii_lowercase())
                    .unwrap_or_else(|| "the agent".to_owned());
                (
                    held.summary.id.clone(),
                    held.summary.title.clone(),
                    agent,
                    Some(self.remote_name(&held.address)),
                )
            });
            let asked = asked.or_else(|| {
                self.selected_task().map(|task| {
                    (
                        task.id.clone(),
                        task.title().to_owned(),
                        task.agent_kind
                            .map(|kind| kind.to_string().to_ascii_lowercase())
                            .unwrap_or_else(|| "the agent".to_owned()),
                        None,
                    )
                })
            });
            if let Some((id, title, agent, from)) = asked {
                self.ask_to_take_over(&id, &title, &agent, from);
            }
            return Ok(false);
        }

        if self.selected_is_remote() {
            // The same screen this machine's tasks use, for a task whose actions
            // travel to the machine that owns it.
            if key.code == KeyCode::Enter || key.code == KeyCode::Char('i') {
                self.open_threads(recorder, remote_threads).await;
                return Ok(false);
            }
            // The issue a task is bound to is a page, and it opens the same way
            // whether the task is here or on another machine: through this
            // machine's browser, by the operator's own act.
            if key.code == KeyCode::Char('b') {
                let issue = self
                    .selected_held()
                    .and_then(|held| held.summary.tracker_issue.clone());
                if let Some(issue) = issue {
                    match open_in_browser(&issue.url) {
                        Ok(()) => tracing::info!(%issue.url, "opened a remote task's issue"),
                        Err(error) => {
                            self.problem(format!("Could not open {}: {error}", issue.url))
                        }
                    }
                }
                return Ok(false);
            }
        }

        // Moving, paging and the ends of the list are the list's own.
        if self.tasks_list.key(key).is_some() {
            return Ok(false);
        }

        match key.code {
            KeyCode::Char('q') => return Ok(true),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return Ok(true),
            // The tabs are one keystroke away in either direction, and they are
            // the context every other key works in.
            KeyCode::Tab => {
                self.switch_project(true);
                return Ok(false);
            }
            KeyCode::BackTab => {
                self.switch_project(false);
                return Ok(false);
            }
            KeyCode::Char('[') => {
                self.switch_project(false);
                return Ok(false);
            }
            KeyCode::Char(']') => {
                self.switch_project(true);
                return Ok(false);
            }
            KeyCode::Char('c') => self.open_new_task(false),
            // Linking an issue is the other way to start work: the same question,
            // asked of the tracker instead of the operator's prose. A chord,
            // because `l` is navigation wherever there is a column to its right.
            KeyCode::Char('l') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if self.reload_settings() {
                    let question = NewTask::new(
                        self.projects(),
                        &self.active_project_id(),
                        self.task_hosts(),
                    );
                    self.foreground = Foreground::NewTask(Box::new(question.linking()));
                }
            }
            KeyCode::Char(',') => {
                open_panel(self, recorder).await;
            }
            KeyCode::Char('s') => self.task_sort.open(),
            KeyCode::Char('f') => self.task_filter.open(),
            KeyCode::Char('i') => self.open_threads(recorder, remote_threads).await,
            _ if is_remove(key) => {
                // A remote's task is removed the same way. Which machine holds it
                // is where the act happens, not what the act is.
                if let Some(held) = self.selected_held() {
                    if Self::is_https_remote(&held.address) {
                        self.say("Deleting an HTTPS task is not available in this client");
                        return Ok(false);
                    }
                    let question = format!(
                        "Delete task \"{}\" from {}?",
                        held.summary.title,
                        self.remote_name(&held.address)
                    );
                    self.foreground = Foreground::Confirm(PendingConfirm::removing_remote(
                        held.address.clone(),
                        held.summary.id.clone(),
                        question,
                    ));
                } else if let Some(task) = self.selected_task() {
                    let question = format!("Stop any agents and delete task \"{}\"?", task.title());
                    self.foreground =
                        Foreground::Confirm(PendingConfirm::removing(task.id, question));
                }
            }
            // Enter reads what the task is asking. Taking over has a key of its
            // own, and asks first, because it ends the agent's autonomy.
            KeyCode::Enter => self.open_threads(recorder, remote_threads).await,
            // Moving a task across is one key: which way it goes is decided by
            // where the task already is, so there is nothing to remember.
            KeyCode::Char('p') => {
                let Some(task) = self.selected_task() else {
                    return Ok(false);
                };
                if task.facts.is_borrowed() {
                    // The way back is leaving the take over, not a key: this task is
                    // held here, and holding it is the only reason it is here.
                    let from = task
                        .facts
                        .arrived_from
                        .as_deref()
                        .map(|address| self.remote_name(address))
                        .unwrap_or_default();
                    self.say(format!(
                        "This task is held here from {from} until the take over ends; it goes back then"
                    ));
                    return Ok(false);
                }
                if self.transfer.is_some() {
                    self.say("A task is already on its way; let that finish first");
                    return Ok(false);
                }
                // A task goes where its project runs, and nowhere else. So this
                // either offers that one machine or says why there is no move.
                let Some(project) = task.project().cloned() else {
                    self.say("This task has no recorded project");
                    return Ok(false);
                };
                let hosts = match self.project_machine(&project) {
                    Ok(Some(address)) if Self::is_https_remote(&address) => {
                        self.say(
                            "Handing an existing task to an HTTPS remote is unavailable; create \
                             a new task there instead",
                        );
                        return Ok(false);
                    }
                    Ok(Some(address)) => self
                        .task_hosts()
                        .into_iter()
                        .filter(|host| host.address.as_deref() == Some(address.as_str()))
                        .collect::<Vec<_>>(),
                    Ok(None) => {
                        self.say(
                            "New tasks for this project start on this machine. Set their machine \
                             in Settings → Projects to delegate them.",
                        );
                        return Ok(false);
                    }
                    Err(reason) => {
                        self.say(reason);
                        return Ok(false);
                    }
                };
                let title = task.title().to_owned();
                let project_name = project.name.clone();
                let agent = task.agent_kind;
                self.foreground = Foreground::SendTask(Box::new(SendTask::new(
                    task.id,
                    title,
                    project_name,
                    agent,
                    hosts,
                )));
            }
            // The issue a task is bound to is a page, so it opens the same way a
            // sandbox's link does: through this machine's browser, by the
            // operator's own act.
            KeyCode::Char('b') => {
                if let Some(issue) = self
                    .selected_task()
                    .and_then(|task| task.facts.tracker_issue)
                {
                    match open_in_browser(&issue.url) {
                        Ok(()) => tracing::info!(%issue.url, "opened a task's issue"),
                        Err(error) => {
                            self.problem(format!("Could not open {}: {error}", issue.url))
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(false)
    }

    pub(in crate::tui) async fn started_mouse<E>(
        &mut self,
        mouse: MouseEvent,
        recorder: &TaskRecorder<E>,
        events: &mpsc::UnboundedSender<CredentialShellEvent>,
        repository_lists: &mpsc::UnboundedSender<RepositoryListReply>,
        tracker_connects: &mpsc::UnboundedSender<TrackerConnectReply>,
    ) where
        E: IsolationEngine + Clone + 'static,
    {
        let Foreground::GetStarted(mut panel) = mem::take(&mut self.foreground) else {
            return;
        };
        let clicked = matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left));
        // A shell being prepared and the git identity form hold the card the way they
        // hold the keys: what the pointer is over is not what the card shows.
        let held = matches!(self.credential_shell, CredentialShellState::Opening { .. })
            || panel.git_identity_editor.open;
        if held {
            self.foreground = Foreground::GetStarted(panel);
            return;
        }
        let mut press = None;
        if let Some(browser) = panel.repositories.as_mut() {
            if let Some(repository) = browser.mouse(mouse) {
                panel.repositories = None;
                self.bind_project_repository(&repository.url);
                panel.choose_repository(&repository);
                panel.focus = SetupFocus::Ready;
            }
        } else if let Some(key) = panel.list_mouse(mouse) {
            press = Some(key);
        } else if clicked && let Some(target) = panel.hit(mouse.column, mouse.row) {
            // A name being typed is spent by a click elsewhere, the way tab
            // spends it, so one click leaves the row and opens the next.
            if panel.name_editing && target != SetupFocus::Name {
                self.finish_name(&mut panel);
            }
            panel.focus = target;
            press = Some(KeyCode::Enter);
        }
        self.foreground = Foreground::GetStarted(panel);
        // What a row means is stated once, in the keys: a click says which row it
        // is on and then presses it.
        if let Some(key) = press {
            self.started_key(
                KeyEvent::new(key, KeyModifiers::NONE),
                recorder,
                events,
                repository_lists,
                tracker_connects,
            )
            .await;
        }
    }
}
