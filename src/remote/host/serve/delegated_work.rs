use std::collections::HashMap;

use crate::agent::{Activity, AgentKind};
use crate::remote::{StartFuture, StartRefusal};
use crate::task::{QueuePlace, TaskExecutionPauseReason, TaskExecutionStatus};
use iroh::EndpointId;

use crate::{
    config::InstallationIdentity,
    project::Project,
    task::{TaskHistoryEvent, Thread},
    tracker::{
        BoundTask, DelegatedDiscussion, DelegatedWork, DelegatedWorkFuture, IssueCopy, IssueScope,
        TrackerStatus,
    },
};

use super::OwnTasks;

// The project a tracker scope is routed to: an exact claim beats a project that claims
// its whole account, so a workspace that grows a second scope does not start sending
// both to whichever project was there first. Shared by the resident's start and the
// hosted Linear intake so the two cannot disagree about whose work an issue is.
pub(super) fn project_for_scope(projects: &[Project], scope: &IssueScope) -> Option<Project> {
    projects
        .iter()
        .find(|project| {
            project
                .tracker
                .as_ref()
                .is_some_and(|route| route.claims(&scope.id, &scope.aliases))
        })
        .or_else(|| {
            projects.iter().find(|project| {
                project
                    .tracker
                    .as_ref()
                    .is_some_and(|route| route.claims_anything())
            })
        })
        .cloned()
}

impl OwnTasks {
    // The project and agent delegated work in a scope goes to, for the operator who
    // delegated it: the same answer whether the work came as an issue or as a discussion.
    fn delegation_target(
        &self,
        owner: &str,
        scope: &IssueScope,
    ) -> Result<(Project, AgentKind), StartRefusal> {
        if self.delegation_paused {
            return Err(StartRefusal::Paused);
        }
        let scoped =
            self.config
                .for_operator(owner)
                .map_err(|error| StartRefusal::Unavailable {
                    reason: error.to_string(),
                })?;
        if !scoped.settings_path().is_file() {
            return Err(StartRefusal::NoSetup);
        }
        let settings =
            scoped
                .load_or_create_settings()
                .map_err(|error| StartRefusal::Unavailable {
                    reason: error.to_string(),
                })?;
        let Some(project) = project_for_scope(settings.settings().projects(), scope) else {
            return Err(StartRefusal::NoProject {
                scope: scope.label.clone(),
            });
        };
        if !project
            .tracker
            .as_ref()
            .is_some_and(|route| route.accepts_delegated_work)
        {
            return Err(StartRefusal::NotAccepting {
                project: project.name.clone(),
                scope: scope.label.clone(),
            });
        }
        let agent = project
            .agent
            .or_else(|| settings.settings().agent())
            .ok_or(StartRefusal::NoAgent)?;
        Ok((project, agent))
    }
}

impl DelegatedWork for OwnTasks {
    fn start_issue(
        &self,
        peer: EndpointId,
        issue: IssueCopy,
        label: String,
        delegation: Option<String>,
    ) -> StartFuture<'_, String> {
        Box::pin(async move {
            if self.delegation_paused {
                return Err(StartRefusal::Paused);
            }
            let owner = peer.to_string();
            let Some(scope) = issue.issue.scope.as_ref() else {
                return Err(StartRefusal::NoScope);
            };
            let (project, agent) = self.delegation_target(&owner, scope)?;
            let task = self
                .runner
                .create_issue_for_operator(
                    issue,
                    project,
                    agent,
                    InstallationIdentity {
                        id: owner.clone(),
                        label,
                    },
                    delegation,
                )
                .await
                .map_err(|error| StartRefusal::Unavailable {
                    reason: error.to_string(),
                })?;
            Ok(task.id)
        })
    }

    fn start_discussion(
        &self,
        peer: EndpointId,
        discussion: DelegatedDiscussion,
        label: String,
    ) -> StartFuture<'_, String> {
        Box::pin(async move {
            let owner = peer.to_string();
            let (project, agent) = self.delegation_target(&owner, &discussion.scope)?;
            let task = self
                .runner
                .create_discussion_for_operator(
                    discussion,
                    project,
                    agent,
                    InstallationIdentity { id: owner, label },
                )
                .await
                .map_err(|error| StartRefusal::Unavailable {
                    reason: error.to_string(),
                })?;
            Ok(task.id)
        })
    }

    fn complete(&self, task_id: String) -> DelegatedWorkFuture<'_, ()> {
        Box::pin(async move {
            self.runner
                .complete_task(&task_id)
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn stop(
        &self,
        task_id: String,
        reason: TaskExecutionPauseReason,
    ) -> DelegatedWorkFuture<'_, ()> {
        Box::pin(async move {
            if let Some(task) = self
                .runner
                .list()
                .await
                .map_err(|error| error.to_string())?
                .into_iter()
                .find(|task| task.id == task_id)
            {
                self.runner
                    .stop(task, reason)
                    .await
                    .map_err(|error| error.to_string())?;
            }
            Ok(())
        })
    }

    fn record_status(&self, task_id: String, status: TrackerStatus) -> DelegatedWorkFuture<'_, ()> {
        Box::pin(async move {
            self.runner
                .record_status(&task_id, status)
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn threads(&self, task_id: String) -> DelegatedWorkFuture<'_, Vec<Thread>> {
        Box::pin(async move {
            self.runner
                .recorder()
                .threads(&task_id)
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn resolve_thread(&self, task_id: String, thread_id: String) -> DelegatedWorkFuture<'_, ()> {
        Box::pin(async move {
            self.runner
                .resolve_and_resume(&task_id, &thread_id)
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn reopen_thread(&self, task_id: String, thread_id: String) -> DelegatedWorkFuture<'_, ()> {
        Box::pin(async move {
            self.runner
                .reopen_thread(&task_id, &thread_id)
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn events(&self, task_id: String) -> DelegatedWorkFuture<'_, Vec<(i64, TaskHistoryEvent)>> {
        Box::pin(async move {
            self.runner
                .events(&task_id)
                .await
                .map_err(|error| error.to_string())
        })
    }

    // The same thing the interface does with a message typed into a task: it is
    // recorded as an operator input and the agent reads it on its next turn. What it
    // must not do is stop the run to rewrite the intent, which throws away the
    // sandbox it was working in. A delivery id means the message came from a tracker
    // that can retry it, so the write proves the owner and records the id, and a
    // redelivery lands once.
    fn steer(
        &self,
        owner: String,
        task_id: String,
        message: String,
        delivery_id: Option<String>,
    ) -> DelegatedWorkFuture<'_, ()> {
        Box::pin(async move {
            let outcome = match delivery_id.as_deref() {
                Some(delivery_id) => {
                    self.runner
                        .express_input_for_operator(&owner, &task_id, message, Some(delivery_id))
                        .await
                }
                None => self.runner.express_input(&task_id, message).await,
            };
            outcome.map_err(|error| error.to_string())
        })
    }

    fn reply(
        &self,
        owner: String,
        task_id: String,
        thread_id: String,
        answer: String,
        reply_id: Option<String>,
    ) -> DelegatedWorkFuture<'_, ()> {
        Box::pin(async move {
            let outcome = match reply_id {
                Some(reply_id) => {
                    self.runner
                        .reply_for_operator(&owner, &task_id, &thread_id, Some(reply_id), answer)
                        .await
                }
                None => self.runner.reply(&task_id, &thread_id, answer).await,
            };
            outcome.map_err(|error| error.to_string())
        })
    }

    fn accept(&self, task_id: String, thread_id: String) -> DelegatedWorkFuture<'_, ()> {
        Box::pin(async move {
            self.runner
                .accept(&task_id, &thread_id)
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn react(&self, task_id: String, note: String) -> DelegatedWorkFuture<'_, ()> {
        Box::pin(async move {
            self.runner
                .react(&task_id, note)
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn delegation_of(&self, task_id: String) -> DelegatedWorkFuture<'_, Option<String>> {
        Box::pin(async move {
            Ok(self
                .runner
                .task(&task_id)
                .await
                .map_err(|error| error.to_string())?
                .and_then(|task| task.facts.tracker_delegation.clone()))
        })
    }

    fn work_for_issue(
        &self,
        issue_id: String,
        delegations: Vec<String>,
    ) -> DelegatedWorkFuture<'_, Option<BoundTask>> {
        Box::pin(async move {
            let wanted: Vec<&str> = delegations.iter().map(String::as_str).collect();
            let task = self
                .runner
                .work_for_issue(&issue_id, &wanted)
                .await
                .map_err(|error| error.to_string())?;
            Ok(task.and_then(|task| {
                Some(BoundTask {
                    task_id: task.id.clone(),
                    owner: task.operator_id()?.to_owned(),
                    issue: task.facts.tracker_issue.clone(),
                    delegation: task.facts.tracker_delegation.clone(),
                    session_agent: task.session_agent(),
                    status: task.facts.execution_status,
                    accepted: task.facts.accepted,
                    pause_reason: task.facts.execution_pause_reason.clone(),
                    ask: task.facts.leading_thread.as_ref().map(|ask| ask.kind),
                })
            }))
        })
    }

    fn session_agent(&self, task_id: String) -> DelegatedWorkFuture<'_, Option<String>> {
        Box::pin(async move {
            Ok(self
                .runner
                .list()
                .await
                .map_err(|error| error.to_string())?
                .into_iter()
                .find(|task| task.id == task_id)
                .and_then(|task| task.session_agent()))
        })
    }

    fn current_activity(&self, task_id: String) -> DelegatedWorkFuture<'_, Option<Activity>> {
        Box::pin(async move { Ok(self.runner.current_activity(&task_id)) })
    }

    fn queue_places(&self) -> DelegatedWorkFuture<'_, HashMap<String, QueuePlace>> {
        Box::pin(async move {
            self.runner
                .queue_places()
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn bound_tasks(&self) -> DelegatedWorkFuture<'_, Vec<BoundTask>> {
        Box::pin(async move {
            let tasks = self
                .runner
                .list()
                .await
                .map_err(|error| error.to_string())?;
            Ok(tasks
                .into_iter()
                .filter_map(|task| {
                    // Only a task still in play has anything to report. One that
                    // ended — accepted, completed or failed — has told its story,
                    // and adopting it again opens a second session and replays an
                    // acceptance the operator has already moved past.
                    if !matches!(
                        task.facts.execution_status,
                        TaskExecutionStatus::Pending
                            | TaskExecutionStatus::Running
                            | TaskExecutionStatus::Paused
                    ) {
                        return None;
                    }
                    // Paused is not the same as in play: a task the tracker ended,
                    // replaced or undelegated is a record, and adopting it again
                    // hands a new delegation's session to work that is over.
                    if task
                        .facts
                        .execution_pause_reason
                        .as_ref()
                        .is_some_and(TaskExecutionPauseReason::is_out_of_play)
                    {
                        return None;
                    }
                    let issue = task.facts.tracker_issue.clone();
                    if issue.is_none() && task.facts.tracker_delegation.is_none() {
                        return None;
                    }
                    let owner = task.operator_id()?.to_owned();
                    Some(BoundTask {
                        task_id: task.id.clone(),
                        owner,
                        issue,
                        delegation: task.facts.tracker_delegation.clone(),
                        session_agent: task.session_agent(),
                        status: task.facts.execution_status,
                        accepted: task.facts.accepted,
                        pause_reason: task.facts.execution_pause_reason.clone(),
                        ask: task.facts.leading_thread.as_ref().map(|ask| ask.kind),
                    })
                })
                .collect())
        })
    }

    fn is_kept(&self, task_id: String) -> DelegatedWorkFuture<'_, bool> {
        Box::pin(async move {
            Ok(self
                .runner
                .list()
                .await
                .map_err(|error| error.to_string())?
                .iter()
                .any(|task| task.id == task_id))
        })
    }
}
