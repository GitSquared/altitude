use std::{io, time::Instant};

use ratatui::DefaultTerminal;
use tokio::sync::mpsc;

use crate::{
    agent::{AgentWindow, UsageLimits},
    isolation::IsolationEngine,
    project::Project,
    task::{
        TaskEventLoop, TaskExecutionPauseReason, TaskExecutionStatus, TaskExecutionUpdate,
        TaskPlanStep, TaskService, Thread, ThreadAuthor, ThreadKind, ThreadMessage,
        ThreadTransition,
    },
    tui::popups,
    tui::screens,
    tui::widgets::format::money,
};

use crate::tui::widgets::list;
use popups::confirm::PendingConfirm;
use screens::shell::Shell;
use screens::threads::{Composer, ThreadAction, ThreadFocus, actions};

use super::*;

impl App {
    pub(super) fn scroll_activity(&mut self, rows: i32) {
        let current = if self.thread_activity_scroll == u16::MAX {
            self.thread_activity_scroll_max
        } else {
            self.thread_activity_scroll
        };
        let next = (i32::from(current) + rows).clamp(0, i32::from(self.thread_activity_scroll_max));
        self.thread_activity_scroll = u16::try_from(next).unwrap_or(0);
    }

    pub(super) fn scroll_plan(&mut self, rows: i32) {
        let current = if self.thread_plan_scroll == u16::MAX {
            self.thread_plan_scroll_max
        } else {
            self.thread_plan_scroll
        };
        let next = (i32::from(current) + rows).clamp(0, i32::from(self.thread_plan_scroll_max));
        self.thread_plan_scroll = u16::try_from(next).unwrap_or(0);
    }

    pub(in crate::tui) fn page_plan(&mut self, up: bool) {
        let page = i32::from(self.thread_plan_rows.max(1));
        self.scroll_plan(if up { -page } else { page });
    }

    pub(in crate::tui) fn page_activity(&mut self, up: bool) {
        let page = i32::from(self.thread_activity_rows.max(1));
        self.scroll_activity(if up { -page } else { page });
    }

    pub(super) fn thread_task_running(&self) -> bool {
        if let Some(task) = self.thread_task() {
            return task.facts.execution_status == TaskExecutionStatus::Running;
        }
        self.thread_held()
            .is_some_and(|held| held.summary.status == TaskExecutionStatus::Running)
    }

    pub(super) fn scroll_thread(&mut self, rows: i32) {
        let current = if self.thread_scroll == u16::MAX {
            self.thread_scroll_max
        } else {
            self.thread_scroll
        };
        let next = (i32::from(current) + rows).clamp(0, i32::from(self.thread_scroll_max));
        self.thread_scroll = u16::try_from(next).unwrap_or(0);
        self.select_thread_message_at_scroll();
    }

    // Which message the eye is on, given where the conversation is scrolled to: the one
    // with the most of itself on screen, and the later one when two are level. Scrolling
    // is by the line — a message taller than the pane can be read from its top — so the
    // cursor follows the lines rather than deciding where they go.
    pub(super) fn select_thread_message_at_scroll(&mut self) {
        if self.thread_message_rows.is_empty() {
            return;
        }
        let top = i32::from(if self.thread_scroll == u16::MAX {
            self.thread_scroll_max
        } else {
            self.thread_scroll
        });
        let bottom = top.saturating_add(i32::from(self.thread_viewport_rows.max(1)));
        let mut best: Option<(i32, usize)> = None;
        for (index, &(at, height)) in self.thread_message_rows.iter().enumerate() {
            let first = i32::from(at).max(top);
            let last = i32::from(at).saturating_add(i32::from(height)).min(bottom);
            let seen = last - first;
            if seen <= 0 {
                continue;
            }
            // `>=` rather than `>` so that two messages sharing the screen equally leave
            // the cursor on the newer of them: the newest thing said is the thing being
            // read, and it is at the bottom.
            if best.is_none_or(|(most, _)| seen >= most) {
                best = Some((seen, index));
            }
        }
        self.thread_message_cursor = best
            .map(|(_, index)| index)
            .unwrap_or_else(|| self.thread_message_rows.len() - 1);
    }

    pub(in crate::tui) fn page_thread(&mut self, up: bool) {
        let page = i32::from(self.thread_viewport_rows.max(1));
        self.scroll_thread(if up { -page } else { page });
    }

    pub(super) fn reveal_thread_message(&mut self) {
        let Some((top, height)) = self
            .thread_message_rows
            .get(self.thread_message_cursor)
            .copied()
        else {
            return;
        };
        let current = if self.thread_scroll == u16::MAX {
            self.thread_scroll_max
        } else {
            self.thread_scroll
        };
        let viewport = self.thread_viewport_rows;
        let bottom = top.saturating_add(height);
        let next = if top < current {
            top
        } else if bottom > current.saturating_add(viewport) {
            bottom.saturating_sub(viewport).min(top)
        } else {
            return;
        };
        self.thread_scroll = next.min(self.thread_scroll_max);
    }

    pub(super) fn thread_held(&self) -> Option<&HeldTask> {
        let remote = self.remote_threads.as_ref()?;
        self.remote_tasks
            .iter()
            .find(|held| held.address == remote.address && held.summary.id == remote.task_id)
    }

    // The account the task's credential runs on: how much of each window is gone, and
    // how long ago that was true. A reading, not a state, so the age travels with it.
    pub(in crate::tui) fn thread_task_usage_limits(&self) -> Option<&UsageLimits> {
        let usage_limits = match self.thread_task() {
            Some(task) => task.facts.usage_limits.as_ref(),
            None => self.thread_held()?.summary.usage_limits.as_ref(),
        }?;
        (!usage_limits.windows.is_empty()).then_some(usage_limits)
    }

    // The account's limit, when one is holding this task: which of its windows ran
    // out and when it lets go. The reason is read with the time, never the time
    // alone, so a task that came back does not keep saying it is waiting.
    pub(in crate::tui) fn thread_task_limit(&self) -> Option<(AgentWindow, i64)> {
        if let Some(task) = self.thread_task() {
            if task.facts.execution_pause_reason != Some(TaskExecutionPauseReason::AwaitingLimit) {
                return None;
            }
            return Some((
                task.facts
                    .limit_window
                    .clone()
                    .unwrap_or(AgentWindow::Other),
                task.facts.resumes_at_ms?,
            ));
        }
        let held = self.thread_held()?.summary.clone();
        if held.pause_reason != Some(TaskExecutionPauseReason::AwaitingLimit) {
            return None;
        }
        Some((
            held.limit_window.unwrap_or(AgentWindow::Other),
            held.resumes_at_ms?,
        ))
    }

    // What the task has spent, in the harness's own accounting: the money, marked as
    // an estimate when the provider did not price it. A subscription's money is not
    // shown, because a harness prices those at list rates whether or not anyone is
    // paying.
    pub(in crate::tui) fn thread_task_spend(&self) -> Option<String> {
        let usage = match self.thread_task() {
            Some(task) => &task.facts.usage,
            None => &self.thread_held()?.summary.usage,
        };
        if usage.is_unpriced() || !usage.is_charged {
            return None;
        }
        Some(if usage.cost_from_provider {
            money(usage.cost_usd_micros)
        } else {
            format!("~{}", money(usage.cost_usd_micros))
        })
    }

    pub(in crate::tui) fn thread_agent_label(&self) -> String {
        let local = self.thread_task();
        let agent = local
            .and_then(|task| task.agent_kind)
            .or_else(|| self.thread_held().and_then(|held| held.summary.agent));
        let model = local
            .and_then(|task| task.facts.model.as_deref())
            .or_else(|| {
                self.thread_held()
                    .and_then(|held| held.summary.model.as_deref())
            });
        match (agent, model) {
            (Some(agent), Some(model)) => format!(
                "{}-{}",
                agent.to_string().to_ascii_lowercase(),
                model
                    .rsplit('/')
                    .next()
                    .unwrap_or(model)
                    .to_ascii_lowercase()
            ),
            (Some(agent), None) => agent.to_string(),
            (None, Some(model)) => model
                .rsplit('/')
                .next()
                .unwrap_or(model)
                .to_ascii_lowercase(),
            (None, None) => "the agent".to_owned(),
        }
    }

    pub(in crate::tui) fn thread_plan(&self) -> Vec<TaskPlanStep> {
        self.thread_task()
            .map(|task| task.facts.plan.clone().unwrap_or_default())
            .or_else(|| self.thread_held().map(|held| held.summary.plan.clone()))
            .unwrap_or_default()
    }

    // What identifies the task in the row it has in the list: its tracker issue and the
    // pull requests it opened. The list draws them as columns; the screen that has one
    // task in front of it says them in the same order.
    pub(in crate::tui) fn thread_task_identification(&self) -> Vec<String> {
        let (issue, pulls) = match self.thread_task() {
            Some(task) => (
                task.facts
                    .tracker_issue
                    .as_ref()
                    .map(|issue| issue.identifier.clone()),
                task.code_contributions
                    .iter()
                    .map(|pull| format!("#{}", pull.reference))
                    .collect::<Vec<_>>(),
            ),
            None => match self.thread_held() {
                Some(held) => (
                    held.summary
                        .tracker_issue
                        .as_ref()
                        .map(|issue| issue.identifier.clone()),
                    held.summary
                        .contributions
                        .iter()
                        .map(|pull| format!("#{}", pull.reference))
                        .collect::<Vec<_>>(),
                ),
                None => (None, Vec::new()),
            },
        };
        issue.into_iter().chain(pulls).collect()
    }

    pub(in crate::tui) fn thread_task_title(&self) -> String {
        if let Some(task) = self.thread_task() {
            return task.title().to_owned();
        }
        self.thread_held()
            .map_or_else(String::new, |held| held.summary.title.clone())
    }

    pub(super) fn thread_actions(&self) -> Vec<ThreadAction> {
        self.thread().map(actions).unwrap_or_default()
    }

    pub(in crate::tui) fn move_thread_focus(&mut self, forward: bool) {
        self.thread_focus = self.thread_focus_ring.next(self.thread_focus, forward);
        if self.thread_focus == ThreadFocus::Detail {
            let len = self.thread().map_or(0, |thread| thread.messages.len());
            self.thread_message_cursor = self.thread_message_cursor.min(len.saturating_sub(1));
            self.reveal_thread_message();
        }
    }

    pub(super) fn reset_thread_message(&mut self) {
        self.thread_message_cursor = self
            .thread()
            .map_or(0, |thread| thread.messages.len().saturating_sub(1));
        self.thread_scroll = u16::MAX;
        // A stream belongs to the task it came from: another task's place in its
        // own activity means nothing here.
        self.thread_activity_scroll = u16::MAX;
        self.thread_activity_scroll_max = 0;
        self.thread_plan_scroll = u16::MAX;
        self.thread_plan_scroll_max = 0;
        self.thread_message_flash = None;
    }

    pub(in crate::tui) fn expire_message_flash(&mut self) {
        // A row that never became anything is a lie after a while: the send either
        // came back (and was taken) or it failed and said so.
        self.pending_tasks
            .retain(|pending| pending.started.elapsed() < PENDING_PATIENCE);
        if self
            .thread_flash_started
            .is_some_and(|started| started.elapsed() >= MESSAGE_FLASH)
        {
            self.thread_message_flash = None;
            self.thread_flash_started = None;
        }
    }

    pub(in crate::tui) fn message_flash_is_lit(&self) -> bool {
        self.thread_flash_started.is_some_and(|started| {
            let elapsed = started.elapsed();
            elapsed < MESSAGE_FLASH
                && (elapsed.as_millis() / MESSAGE_FLASH_BLINK.as_millis()).is_multiple_of(2)
        })
    }

    // One line at a time, because a message is not the unit a reader moves in: a long
    // one is taller than the pane, and scrolling it whole hides the end that was being
    // read.
    pub(super) fn move_thread_message(&mut self, forward: bool) {
        self.scroll_thread(if forward { 1 } else { -1 });
    }

    pub(super) fn copy_thread_message(&mut self) {
        let Some(body) = self
            .thread()
            .and_then(|thread| thread.messages.get(self.thread_message_cursor))
            .map(|message| message.body.clone())
        else {
            return;
        };
        match copy_to_clipboard(body) {
            Ok(()) => {
                self.thread_message_flash = Some(self.thread_message_cursor);
                self.thread_flash_started = Some(Instant::now());
            }
            Err(error) => self.problem(format!("Could not copy the message: {error}")),
        }
    }

    pub(super) fn normalise_thread_focus(&mut self) {
        let actions = self.thread_actions().len();
        if matches!(self.thread_focus, ThreadFocus::Action(index) if index >= actions) {
            self.thread_focus = ThreadFocus::List;
        }
        if self.thread_focus == ThreadFocus::Detail {
            let len = self.thread().map_or(0, |thread| thread.messages.len());
            // Only the cursor is clamped: the scroll is where the reader put it, and
            // revealing a message here would undo a line-by-line move by scrolling the
            // conversation back to the message the cursor landed on.
            self.thread_message_cursor = self.thread_message_cursor.min(len.saturating_sub(1));
        }
    }

    // The list is the task's history, newest first: every ask it ever made, the open
    // one at the top where it belongs. There is nothing to filter, because one ask is
    // open at a time and everything else has already been read.
    pub(in crate::tui) fn apply_thread_view(&mut self) {
        let selected = self.thread().map(|thread| thread.id.clone());
        self.threads = self.all_threads.clone();
        self.threads.sort_by(|left, right| {
            let open = |thread: &Thread| u8::from(thread.is_resolved());
            open(left)
                .cmp(&open(right))
                .then(right.opened_at_ms.cmp(&left.opened_at_ms))
        });
        let chosen = selected
            .as_ref()
            .and_then(|id| self.threads.iter().position(|thread| &thread.id == id))
            .or_else(|| {
                self.threads
                    .iter()
                    .position(|thread| thread.is_unresolved())
            })
            .unwrap_or(0);
        self.threads_list.select(chosen);
        self.normalise_thread_focus();
    }

    pub(in crate::tui) fn move_thread_cursor(&mut self, forward: bool) {
        self.threads_list.move_by(forward);
        self.reset_thread_message();
    }

    pub(in crate::tui) fn page_thread_cursor(&mut self, forward: bool) {
        self.threads_list.page_by(forward);
        self.reset_thread_message();
    }

    pub(in crate::tui) fn resolve_thread_locally(&mut self, thread_id: &str, resolved: bool) {
        if let Some(thread) = self
            .all_threads
            .iter_mut()
            .find(|thread| thread.id == thread_id)
        {
            let at_ms = chrono::Utc::now().timestamp_millis();
            thread.resolved = resolved;
            thread.resolved_by = resolved.then_some(ThreadAuthor::Operator);
            thread.resolved_at_ms = resolved.then_some(at_ms);
            // The line belongs in the conversation without waiting for the next
            // read: this is what the operator just did.
            thread.transitions.push(ThreadTransition {
                at_ms,
                resolved,
                by: ThreadAuthor::Operator,
            });
        }
        self.apply_thread_view();
    }

    pub(in crate::tui) fn select_next_open_thread(&mut self) {
        let len = self.threads.len();
        if len == 0 {
            return;
        }
        let start = self.threads_list.selected();
        for offset in 1..=len {
            let index = (start + offset) % len;
            if self.threads[index].is_unresolved() {
                self.threads_list.select(index);
                self.reset_thread_message();
                return;
            }
        }
    }

    pub(in crate::tui) async fn reload_threads<E>(&mut self, task_service: &TaskService<E>)
    where
        E: IsolationEngine + Clone + 'static,
    {
        if self.remote_threads.is_some() {
            return;
        }
        let Some(task_id) = self.thread_task_id.clone() else {
            return;
        };
        let Ok(threads) = task_service.threads(&task_id).await else {
            return;
        };
        self.all_threads = threads;
        self.apply_thread_view();
    }

    pub(in crate::tui) fn remember_thread_reply(&mut self, thread_id: &str, answer: String) {
        if let Some(thread) = self
            .all_threads
            .iter_mut()
            .find(|thread| thread.id == thread_id)
        {
            thread.messages.push(ThreadMessage {
                id: format!("m{}", thread.messages.len() + 1),
                author: ThreadAuthor::Operator,
                body: answer,
                at_ms: chrono::Utc::now().timestamp_millis(),
            });
        }
        self.apply_thread_view();
        self.thread_message_cursor = self
            .thread()
            .map_or(0, |thread| thread.messages.len().saturating_sub(1));
        self.thread_scroll = u16::MAX;
    }

    pub(in crate::tui) fn thread_task_project(&self) -> Option<Project> {
        let task_id = self.thread_task_id.as_deref()?;
        let project_id = self
            .tasks
            .iter()
            .find(|task| task.id == task_id)?
            .project()?
            .id
            .clone();
        self.settings_file
            .as_ref()?
            .settings()
            .project(&project_id)
            .cloned()
    }

    pub(super) async fn act_on_thread<E>(
        &mut self,
        action: ThreadAction,
        remote_threads: &mpsc::Sender<RemoteThreadsReply>,
        event_loop: &TaskEventLoop<E>,
    ) where
        E: IsolationEngine + Clone + 'static,
    {
        let Some(thread) = self.thread().cloned() else {
            return;
        };
        let remote = self.remote_threads.is_some();
        match action {
            // A remote task is not in this list, so it is not looked for there;
            // its reply travels to where it is.
            ThreadAction::Reply => {
                if remote || self.tasks.iter().any(|task| task.id == thread.task_id) {
                    self.thread_composer = Some(Composer::new(thread.task_id, thread.id));
                    // The box takes room from the conversation, so the newest
                    // message stays the one just above it.
                    self.thread_scroll = u16::MAX;
                } else {
                    self.say("This task is no longer in the list");
                }
            }
            // Closing answers "this needs nothing more from me", which is the
            // operator's to say about any thread. It is not acceptance: the work a
            // review holds is still theirs to accept, and closing it says only that
            // the conversation is over.
            ThreadAction::Resolve | ThreadAction::Reopen => {
                let resolved = action == ThreadAction::Resolve;
                if resolved == thread.resolved {
                    return;
                }
                if remote {
                    let action = if resolved {
                        RemoteThreadAction::Resolve
                    } else {
                        RemoteThreadAction::Reopen
                    };
                    self.act_on_remote_thread(thread.id, action, None, remote_threads);
                } else {
                    // Through the run loop like a reply, so resolving a thread that was
                    // holding the task starts the work it was holding.
                    let outcome = if resolved {
                        event_loop
                            .resolve_and_resume(&thread.task_id, &thread.id)
                            .await
                    } else {
                        event_loop.reopen_thread(&thread.task_id, &thread.id).await
                    };
                    match outcome {
                        Ok(()) => {
                            self.resolve_thread_locally(&thread.id, resolved);
                            if resolved {
                                self.select_next_open_thread();
                            }
                        }
                        Err(error) => self.problem(error.to_string()),
                    }
                }
            }
            ThreadAction::Apply => {
                self.apply_project_proposal(&thread, remote_threads, event_loop)
                    .await;
            }
            ThreadAction::Accept => {
                if thread.kind != ThreadKind::ReadyForReview || thread.resolved {
                    return;
                }
                let question = "Accept this work and close the task?\n\
                    The agent will be shut down and its sandbox cleared up."
                    .to_owned();
                self.foreground = Foreground::Confirm(PendingConfirm::accepting_review(
                    thread.task_id,
                    thread.id,
                    question,
                ));
            }
        }
    }

    pub(super) async fn open_local_threads<E>(&mut self, task_service: &TaskService<E>)
    where
        E: IsolationEngine + Clone + 'static,
    {
        let Some(task) = self.selected_task() else {
            return;
        };
        let task_id = task.id.clone();
        // The threads are this machine's now, whatever remote was open before.
        self.remote_threads = None;
        self.remote_threads_loading = false;
        let threads = match task_service.threads(&task_id).await {
            Ok(threads) => threads,
            Err(error) => {
                self.problem(error.to_string());
                return;
            }
        };
        self.thread_task_id = Some(task_id);
        self.all_threads = threads;
        self.threads.clear();
        self.threads_list = list::List::default();
        self.apply_thread_view();
        self.thread_arrivals.clear();
        self.thread_focus = ThreadFocus::List;
        self.thread_scroll = u16::MAX;
        self.thread_composer = None;
        self.thread_plan_open = false;
        self.foreground = Foreground::Threads;
        self.reset_thread_message();
    }

    pub(super) fn leave_threads(&mut self) {
        self.foreground = Foreground::Tasks;
        self.remote_threads = None;
        self.remote_threads_loading = false;
        self.thread_task_id = None;
        self.all_threads.clear();
        self.threads.clear();
        self.thread_arrivals.clear();
        self.thread_targets.clear();
        self.thread_composer = None;
        self.thread_plan_open = false;
        self.thread_focus = ThreadFocus::List;
        self.thread_message_cursor = 0;
        self.thread_scroll = 0;
        self.thread_message_rows.clear();
        self.thread_scroll_max = 0;
        self.thread_viewport_rows = 0;
    }

    pub(in crate::tui) async fn apply<E>(
        &mut self,
        update: TaskExecutionUpdate,
        terminal: &mut DefaultTerminal,
        event_loop: &TaskEventLoop<E>,
    ) -> io::Result<()>
    where
        E: IsolationEngine + Clone + 'static,
    {
        match update {
            TaskExecutionUpdate::Created(Ok(task)) => {
                // A task that was just asked for is the one in view, whether it
                // was founded or an existing binding was reused for it.
                self.pending_tasks.clear();
                let id = task.id.clone();
                self.replace_task(task);
                self.pending_reveal = Some(TaskRef::Local(id));
            }
            TaskExecutionUpdate::Created(Err(error)) => {
                self.pending_tasks.clear();
                self.problem(error.to_string());
            }
            TaskExecutionUpdate::Started(Ok(task)) => self.replace_task(task),
            TaskExecutionUpdate::Started(Err(error))
            | TaskExecutionUpdate::ThreadActionFailed(error) => self.problem(error.to_string()),
            TaskExecutionUpdate::Finished(id, Ok(task)) if !self.is_removing(&id) => {
                self.activities.remove(&id);
                if self
                    .moving
                    .as_ref()
                    .is_some_and(|moving| moving.task_id == id)
                {
                    self.moving = None;
                }
                self.remove_shell(&id, event_loop);
                self.replace_task(task);
            }
            // A run's failure is the task's own news rather than the
            // interface's: the card turns red and says so, and the reason
            // belongs to the task rather than to the band under the list.
            TaskExecutionUpdate::Finished(id, Err(error)) if !self.is_removing(&id) => {
                tracing::warn!(task_id = %id, %error, "a task's run ended with an error");
            }
            TaskExecutionUpdate::Removed(id, Ok(())) => {
                self.activities.remove(&id);
                self.remove_task(&id);
            }
            TaskExecutionUpdate::Removed(id, Err(error)) => {
                self.cancel_removing(&id);
                show_task_error(self, &id, error);
            }
            TaskExecutionUpdate::Activity { task_id, activity } => {
                let lines = self.activities.entry(task_id).or_default();
                if lines.last() != Some(&activity) {
                    lines.push(activity);
                }
                let excess = lines.len().saturating_sub(Self::ACTIVITY_LINES);
                lines.drain(..excess);
            }
            TaskExecutionUpdate::ShellEnded { task_id } => self.pop_sandbox_shell(&task_id),
            TaskExecutionUpdate::ShellOutput { task_id, bytes } => {
                let id = ShellId::TaskShell(task_id);
                for reply in self.forward_shell_output(&id, bytes) {
                    self.send_shell_input(&id, reply, event_loop);
                }
            }
            TaskExecutionUpdate::Output {
                task_id,
                stream,
                bytes,
            } => {
                let _ = stream;
                let id = ShellId::Task(task_id);
                for reply in self.forward_shell_output(&id, bytes) {
                    self.send_shell_input(&id, reply, event_loop);
                }
            }
            TaskExecutionUpdate::HandedBack(task_id, outcome) => {
                if self
                    .moving
                    .as_ref()
                    .is_some_and(|moving| moving.task_id == task_id)
                {
                    self.moving = None;
                    self.transfer = None;
                }
                if let Err(error) = outcome {
                    self.problem(format!("The task could not go back: {error}"));
                }
            }
            TaskExecutionUpdate::HandingBack {
                task_id,
                address,
                transfer,
            } => {
                // The task layer started this one; the interface only watches it, and
                // says on the card which task is leaving so the list does not look as
                // though the task vanished.
                self.moving = Some(Moving {
                    task_id,
                    watching: transfer.clone(),
                });
                self.watch_transfer(
                    format!("Handing back to {}", self.remote_name(&address)),
                    address,
                    transfer,
                );
            }
            TaskExecutionUpdate::OperatorReady(task) => {
                let id = task.id.clone();
                let title = task_shell_title(&task);
                self.replace_task(task);
                let shell_id = ShellId::Task(id.clone());
                self.foreground = Foreground::Shell(shell_id.clone());
                self.alert = None;
                let (rows, cols) = screens::shell::size(self.shell_area(terminal.size()?.into()));
                let history = event_loop.cached_terminal_output(&id);
                event_loop.resize_terminal(&id, rows, cols);
                self.shells
                    .insert(shell_id.clone(), Shell::new(rows, cols, history, title));
                self.foreground = Foreground::Shell(shell_id);
            }
            _ => {}
        }
        // Any news about a task can be news about its threads: the agent may
        // have answered while the screen was open. The read is cheap and the
        // selection is kept by id, so this cannot move the ground under the
        // operator.
        if matches!(self.foreground, Foreground::Threads) {
            self.refresh_threads(event_loop).await;
        }
        Ok(())
    }
}
