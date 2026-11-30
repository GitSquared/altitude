use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use tokio::sync::mpsc;

use crate::{
    isolation::IsolationEngine,
    task::TaskEventLoop,
    tui::keys::{is_dismiss, is_secondary},
    tui::popups,
    tui::screens,
};

use crate::tui::widgets::alert::Alert;
use crate::tui::widgets::list::Event;
use popups::message::{Decision as MessageDecision, MessagePrompt};
use screens::threads::{ThreadFocus, ThreadHit, primary_action, secondary_action};

use super::*;

impl App {
    pub(in crate::tui) async fn threads_mouse<E>(
        &mut self,
        mouse: MouseEvent,
        remote_threads: &mpsc::Sender<RemoteThreadsReply>,
        event_loop: &TaskEventLoop<E>,
    ) where
        E: IsolationEngine + Clone + 'static,
    {
        let target = self.thread_targets.at(mouse.column, mouse.row).copied();
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let up = mouse.kind == MouseEventKind::ScrollUp;
                match target {
                    Some(ThreadHit::List | ThreadHit::Thread(_)) => {
                        self.move_thread_cursor(!up);
                    }
                    Some(ThreadHit::Plan) => {
                        self.thread_focus = ThreadFocus::Plan;
                        self.scroll_plan(if up { -1 } else { 1 });
                    }
                    Some(ThreadHit::Activity) => {
                        self.thread_focus = ThreadFocus::Activity;
                        self.scroll_activity(if up { -1 } else { 1 });
                    }
                    Some(
                        ThreadHit::Action(_) | ThreadHit::ComposerSend | ThreadHit::ComposerCancel,
                    ) => {}
                    _ => {
                        self.thread_focus = ThreadFocus::Detail;
                        self.scroll_thread(if up { -3 } else { 3 });
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(target) = target else {
                    return;
                };
                match target {
                    ThreadHit::List => self.thread_focus = ThreadFocus::List,
                    ThreadHit::Thread(index) => {
                        self.threads_list.select(index);
                        self.thread_focus = ThreadFocus::List;
                        self.reset_thread_message();
                    }
                    ThreadHit::Detail => self.thread_focus = ThreadFocus::Detail,
                    ThreadHit::Plan => self.thread_focus = ThreadFocus::Plan,
                    ThreadHit::Activity => self.thread_focus = ThreadFocus::Activity,
                    ThreadHit::Message(index) => {
                        self.thread_focus = ThreadFocus::Detail;
                        self.thread_message_cursor = index;
                    }
                    ThreadHit::Action(index) => {
                        self.thread_focus = ThreadFocus::Action(index);
                        if let Some(action) = self.thread_actions().get(index).copied() {
                            self.act_on_thread(action, remote_threads, event_loop).await;
                        }
                    }
                    ThreadHit::ComposerSend => {
                        self.composer_key(
                            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                            event_loop,
                            remote_threads,
                        );
                    }
                    ThreadHit::ComposerCancel => self.thread_composer = None,
                }
            }
            _ => {}
        }
    }

    pub(in crate::tui) async fn message_key<E>(
        &mut self,
        key: KeyEvent,
        event_loop: &TaskEventLoop<E>,
        remote_threads: &mpsc::Sender<RemoteThreadsReply>,
    ) where
        E: IsolationEngine + Clone + 'static,
    {
        let (task_id, decision) = {
            let Foreground::Message(prompt) = &mut self.foreground else {
                return;
            };
            (prompt.task_id().to_owned(), prompt.handle_key(key))
        };
        self.settle_message(task_id, decision, event_loop, remote_threads)
            .await;
    }

    pub(in crate::tui) async fn message_mouse<E>(
        &mut self,
        mouse: MouseEvent,
        event_loop: &TaskEventLoop<E>,
        remote_threads: &mpsc::Sender<RemoteThreadsReply>,
    ) where
        E: IsolationEngine + Clone + 'static,
    {
        let (task_id, decision) = {
            let Foreground::Message(prompt) = &self.foreground else {
                return;
            };
            (prompt.task_id().to_owned(), prompt.handle_mouse(mouse))
        };
        self.settle_message(task_id, decision, event_loop, remote_threads)
            .await;
    }

    async fn settle_message<E>(
        &mut self,
        task_id: String,
        decision: Option<MessageDecision>,
        event_loop: &TaskEventLoop<E>,
        remote_threads: &mpsc::Sender<RemoteThreadsReply>,
    ) where
        E: IsolationEngine + Clone + 'static,
    {
        match decision {
            Some(MessageDecision::Cancel) => self.foreground = Foreground::Threads,
            Some(MessageDecision::Send(body)) => {
                if let Some(remote) = self.remote_threads.clone() {
                    self.act_on_remote_input(remote, body, remote_threads);
                    self.foreground = Foreground::Threads;
                } else {
                    match event_loop.express_input(&task_id, body).await {
                        Ok(()) => {
                            self.foreground = Foreground::Threads;
                            self.alert = Some(Alert::note("Message sent to the agent."));
                        }
                        Err(error) => self.problem(error.to_string()),
                    }
                }
            }
            None => {}
        }
    }

    pub(in crate::tui) async fn threads_key<E>(
        &mut self,
        key: KeyEvent,
        remote_threads: &mpsc::Sender<RemoteThreadsReply>,
        event_loop: &TaskEventLoop<E>,
    ) where
        E: IsolationEngine + Clone + 'static,
    {
        if self.thread_composer.is_some() {
            self.composer_key(key, event_loop, remote_threads);
            return;
        }
        // Tab switches the screen's tabs where it has them; the horizontal
        // arrows and h/l move between the parts of the screen. j/k and the
        // vertical arrows move inside the part that has the keys.
        // In the history, moving and folding are the list's own.
        if self.thread_focus == ThreadFocus::List
            && let Some(event) = self.threads_list.key(key)
        {
            match event {
                Event::AtStart => {}
                Event::Moved => self.reset_thread_message(),
                Event::AtEnd | Event::Folded { .. } => {}
            }
            return;
        }
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            if self.thread_plan_tabs {
                self.thread_plan_open.toggle();
            }
            return;
        }
        if matches!(
            key.code,
            KeyCode::Right | KeyCode::Left | KeyCode::Char('l') | KeyCode::Char('h')
        ) {
            let forward = matches!(key.code, KeyCode::Right | KeyCode::Char('l'));
            self.move_thread_focus(forward);
            return;
        }
        match key.code {
            KeyCode::PageDown => match self.thread_focus {
                ThreadFocus::List => {
                    self.page_thread_cursor(true);
                }
                ThreadFocus::Plan => self.page_plan(false),
                ThreadFocus::Activity => self.page_activity(false),
                _ => self.page_thread(false),
            },
            KeyCode::PageUp => match self.thread_focus {
                ThreadFocus::List => {
                    self.page_thread_cursor(false);
                }
                ThreadFocus::Plan => self.page_plan(true),
                ThreadFocus::Activity => self.page_activity(true),
                _ => self.page_thread(true),
            },
            KeyCode::Home => match self.thread_focus {
                ThreadFocus::Plan => self.thread_plan_scroll = 0,
                ThreadFocus::Activity => self.scroll_activity(-i32::from(u16::MAX)),
                _ => {
                    self.thread_scroll = 0;
                    self.select_thread_message_at_scroll();
                }
            },
            KeyCode::End => match self.thread_focus {
                ThreadFocus::Plan => self.thread_plan_scroll = u16::MAX,
                ThreadFocus::Activity => self.thread_activity_scroll = u16::MAX,
                _ => {
                    self.thread_scroll = u16::MAX;
                    self.select_thread_message_at_scroll();
                }
            },
            _ if is_dismiss(key) || key.code == KeyCode::Char('q') => self.leave_threads(),
            KeyCode::Down | KeyCode::Char('j') => match self.thread_focus {
                ThreadFocus::List => {
                    let len = self.threads.len();
                    if self.threads_list.selected() + 1 < len {
                        self.move_thread_cursor(true);
                    }
                }
                ThreadFocus::Detail => self.move_thread_message(true),
                ThreadFocus::Plan => self.scroll_plan(1),
                ThreadFocus::Activity => self.scroll_activity(1),
                ThreadFocus::Action(_) => self.move_thread_focus(true),
            },
            KeyCode::Up | KeyCode::Char('k') => match self.thread_focus {
                ThreadFocus::List => self.move_thread_cursor(false),
                ThreadFocus::Detail => self.move_thread_message(false),
                ThreadFocus::Plan => self.scroll_plan(-1),
                ThreadFocus::Activity => self.scroll_activity(-1),
                ThreadFocus::Action(_) => self.move_thread_focus(false),
            },
            KeyCode::Char('y') if self.thread_focus == ThreadFocus::Detail => {
                self.copy_thread_message();
            }
            KeyCode::Char('p') => self.thread_plan_open.toggle(),
            KeyCode::Char('n') if self.remote_threads.is_none() => {
                if let Some(task_id) = self.thread_task_id.clone() {
                    let agent = self.thread_agent_label();
                    self.foreground =
                        Foreground::Message(Box::new(MessagePrompt::new(task_id, agent)));
                }
            }
            KeyCode::Enter if is_secondary(key) => {
                if let Some(action) = self.thread().and_then(secondary_action) {
                    self.act_on_thread(action, remote_threads, event_loop).await
                }
            }
            KeyCode::Enter => match self.thread_focus {
                ThreadFocus::Action(index) => {
                    if let Some(action) = self.thread_actions().get(index).copied() {
                        self.act_on_thread(action, remote_threads, event_loop).await
                    }
                }
                ThreadFocus::List
                | ThreadFocus::Detail
                | ThreadFocus::Plan
                | ThreadFocus::Activity => {
                    if let Some(action) = self.thread().and_then(primary_action) {
                        self.act_on_thread(action, remote_threads, event_loop).await
                    }
                }
            },
            _ => {}
        }
    }
}
