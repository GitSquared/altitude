use std::{collections::HashMap, future::Future, pin::Pin, sync::Arc};

use crate::{
    agent::Activity,
    remote::StartFuture,
    task::{
        QueuePlace, TaskExecutionPauseReason, TaskExecutionStatus, TaskHistoryEvent, Thread,
        ThreadKind,
    },
    tracker::{DelegatedDiscussion, IssueCopy, IssueReader, IssueReference, TrackerStatus},
};
use serde::{Deserialize, Serialize};

pub type DelegatedWorkFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, String>> + Send + 'a>>;

pub type HostTask<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackerReadiness {
    Ready,
    NotInstalled,
    Unavailable,
}

impl TrackerReadiness {
    pub fn said(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::NotInstalled => "not installed",
            Self::Unavailable => "cannot sign in",
        }
    }
}

pub struct BoundTask {
    pub task_id: String,
    pub owner: String,
    // None for work asked for in a discussion that belongs to no issue: its
    // delegation, the discussion, is then the only thing binding it.
    pub issue: Option<IssueReference>,
    pub delegation: Option<String>,
    pub session_agent: Option<String>,
    pub status: TaskExecutionStatus,
    pub accepted: bool,
    pub pause_reason: Option<TaskExecutionPauseReason>,
    pub ask: Option<ThreadKind>,
}

pub trait DelegatedWork: Send + Sync + 'static {
    fn start_issue(
        &self,
        peer: iroh::EndpointId,
        issue: IssueCopy,
        label: String,
        delegation: Option<String>,
    ) -> StartFuture<'_, String>;
    fn start_discussion(
        &self,
        peer: iroh::EndpointId,
        discussion: DelegatedDiscussion,
        label: String,
    ) -> StartFuture<'_, String>;
    fn stop(
        &self,
        task_id: String,
        reason: TaskExecutionPauseReason,
    ) -> DelegatedWorkFuture<'_, ()>;
    fn complete(&self, task_id: String) -> DelegatedWorkFuture<'_, ()>;
    fn record_status(&self, task_id: String, status: TrackerStatus) -> DelegatedWorkFuture<'_, ()>;
    fn threads(&self, task_id: String) -> DelegatedWorkFuture<'_, Vec<Thread>>;
    fn resolve_thread(&self, task_id: String, thread_id: String) -> DelegatedWorkFuture<'_, ()>;
    fn reopen_thread(&self, task_id: String, thread_id: String) -> DelegatedWorkFuture<'_, ()>;
    fn events(&self, task_id: String) -> DelegatedWorkFuture<'_, Vec<(i64, TaskHistoryEvent)>>;
    fn steer(
        &self,
        owner: String,
        task_id: String,
        message: String,
        delivery_id: Option<String>,
    ) -> DelegatedWorkFuture<'_, ()>;
    fn reply(
        &self,
        owner: String,
        task_id: String,
        thread_id: String,
        answer: String,
        reply_id: Option<String>,
    ) -> DelegatedWorkFuture<'_, ()>;
    fn react(&self, task_id: String, note: String) -> DelegatedWorkFuture<'_, ()>;
    fn accept(&self, task_id: String, thread_id: String) -> DelegatedWorkFuture<'_, ()>;
    fn is_kept(&self, task_id: String) -> DelegatedWorkFuture<'_, bool>;

    fn bound_tasks(&self) -> DelegatedWorkFuture<'_, Vec<BoundTask>>;
    fn delegation_of(&self, task_id: String) -> DelegatedWorkFuture<'_, Option<String>>;
    fn work_for_issue(
        &self,
        issue_id: String,
        delegations: Vec<String>,
    ) -> DelegatedWorkFuture<'_, Option<BoundTask>>;
    fn session_agent(&self, task_id: String) -> DelegatedWorkFuture<'_, Option<String>>;

    fn queue_places(&self) -> DelegatedWorkFuture<'_, HashMap<String, QueuePlace>>;
    fn current_activity(&self, task_id: String) -> DelegatedWorkFuture<'_, Option<Activity>>;
}

pub trait TrackerIntegration: Send + Sync + 'static {
    fn workspace_label(&self) -> &str;
    fn webhook_address(&self) -> &str;
    fn issue_reader(&self) -> Option<Arc<dyn IssueReader>>;
    fn deliver_soon(&self);
    fn forget_task<'a>(&'a self, task_id: &'a str) -> HostTask<'a>;
    fn announce_shutdown<'a>(&'a self, work: &'a dyn DelegatedWork) -> HostTask<'a>;
    fn run(self: Arc<Self>, work: Arc<dyn DelegatedWork>);
}
