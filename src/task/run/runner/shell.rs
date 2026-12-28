use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use tokio::sync::mpsc;

use crate::isolation::{Command, CommandEvent, IsolationEngine};

use super::terminal::CachedTerminalOutput;
use super::{Task, TaskExecutionUpdate, TaskRunner};

pub(crate) struct TaskShell {
    commands: mpsc::UnboundedSender<Command>,
}

#[derive(Clone, Default)]
pub(crate) struct TaskShells {
    open: Arc<Mutex<HashMap<String, TaskShell>>>,
    output: Arc<Mutex<HashMap<String, CachedTerminalOutput>>>,
}

impl TaskShells {
    pub(super) fn is_open(&self, task_id: &str) -> bool {
        self.open
            .lock()
            .expect("task shell lock poisoned")
            .contains_key(task_id)
    }

    pub(super) fn input(&self, task_id: &str, bytes: Vec<u8>) {
        if let Some(shell) = self
            .open
            .lock()
            .expect("task shell lock poisoned")
            .get(task_id)
        {
            let _ = shell.commands.send(Command::Input(bytes));
        }
    }

    pub(super) fn resize(&self, task_id: &str, rows: u16, cols: u16) {
        if let Some(shell) = self
            .open
            .lock()
            .expect("task shell lock poisoned")
            .get(task_id)
        {
            let _ = shell.commands.send(Command::Resize { rows, cols });
        }
    }

    // Closing the running command is what ends the shell: its input closes, bash reads end of
    // file, and the guest process goes with it.
    pub(super) fn close(&self, task_id: &str) {
        self.open
            .lock()
            .expect("task shell lock poisoned")
            .remove(task_id);
        self.output
            .lock()
            .expect("task shell output lock poisoned")
            .remove(task_id);
    }

    pub(super) fn cached(&self, task_id: &str) -> Vec<Vec<u8>> {
        self.output
            .lock()
            .expect("task shell output lock poisoned")
            .get(task_id)
            .map(|output| output.chunks.iter().cloned().collect())
            .unwrap_or_default()
    }

    fn record(&self, task_id: &str, bytes: &[u8]) {
        self.output
            .lock()
            .expect("task shell output lock poisoned")
            .entry(task_id.to_owned())
            .or_default()
            .push(bytes);
    }
}

pub enum ShellOpening {
    Attached,
    Opened,
    NoSandbox,
}

impl<E: IsolationEngine + Clone + 'static> TaskRunner<E> {
    pub fn open_task_shell(&self, task: Task, rows: u16, cols: u16) -> ShellOpening {
        if self.shells.is_open(&task.id) {
            self.shells.resize(&task.id, rows, cols);
            return ShellOpening::Attached;
        }
        if !task.facts.has_sandbox || task.facts.sandbox_id.is_none() {
            return ShellOpening::NoSandbox;
        }
        let runner = self.clone();
        let task_id = task.id.clone();
        tokio::spawn(async move {
            let opening = runner.recorder.start_task_shell(&task).await;
            let mut running = match opening {
                Ok(running) => running,
                Err(error) => {
                    tracing::warn!(task = %task_id, %error, "could not open a shell in the task's sandbox");
                    return;
                }
            };
            // Registered only once it is open: a shell that failed to start must not
            // leave the interface believing one is there to switch to.
            if !runner.shells.register(&task_id, running.commands.clone()) {
                return;
            }
            let _ = running.commands.send(Command::Resize { rows, cols });
            while let Some(event) = running.events.recv().await {
                match event {
                    CommandEvent::Output { bytes, .. } => {
                        runner.shells.record(&task_id, &bytes);
                        let _ = runner.events.send(TaskExecutionUpdate::ShellOutput {
                            task_id: task_id.clone(),
                            bytes,
                        });
                    }
                    CommandEvent::Exited(_) => break,
                    CommandEvent::Failed(error) => {
                        tracing::warn!(task = %task_id, %error, "a shell in the sandbox failed");
                        break;
                    }
                }
            }
            // Ending here is the shell's own end, which the interface answers by
            // going back to the terminal underneath rather than by standing on a
            // shell that is not there any more.
            runner.shells.close(&task_id);
            let _ = runner
                .events
                .send(TaskExecutionUpdate::ShellEnded { task_id });
        });
        ShellOpening::Opened
    }

    pub fn send_task_shell_input(&self, task_id: &str, bytes: Vec<u8>) {
        self.shells.input(task_id, bytes);
    }

    pub fn resize_task_shell(&self, task_id: &str, rows: u16, cols: u16) {
        self.shells.resize(task_id, rows, cols);
    }

    pub fn close_task_shell(&self, task_id: &str) {
        self.shells.close(task_id);
    }

    pub fn cached_task_shell_output(&self, task_id: &str) -> Vec<Vec<u8>> {
        self.shells.cached(task_id)
    }
}

impl TaskShells {
    fn register(&self, task_id: &str, commands: mpsc::UnboundedSender<Command>) -> bool {
        self.open
            .lock()
            .expect("task shell lock poisoned")
            .insert(task_id.to_owned(), TaskShell { commands })
            .is_none()
    }
}
