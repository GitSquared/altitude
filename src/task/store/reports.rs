use super::*;

use sqlx::types::Json;

use crate::task::{Task, TaskError, TaskHistoryEvent};
use crate::vcs::{MergeState, PullRequest, PullRequestObservation, PullRequestState};

impl TaskStore {
    pub async fn link_pull_request(
        &self,
        task_id: &str,
        pull_request: &PullRequest,
    ) -> Result<(Task, bool), TaskError> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(TaskError::Database)?;
        let event = TaskHistoryEvent::PullRequestLinked {
            pull_request: pull_request.clone(),
        };
        let payload = serde_json::to_string(&event).map_err(TaskError::HistoryData)?;
        let inserted = sqlx::query(
            r#"
            INSERT INTO task_event_logs (id, task_id, recorded_at_ms, payload)
            VALUES (?1, ?2, ?3, ?4)
            ON CONFLICT(id) DO NOTHING
        "#,
        )
        .bind(format!("pull-request:{task_id}:{}", pull_request.id))
        .bind(task_id)
        .bind(now_ms())
        .bind(payload)
        .execute(&mut *transaction)
        .await
        .map_err(TaskError::Database)?
        .rows_affected()
            > 0;
        let task = Self::read_task(&mut transaction, task_id).await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok((task, inserted))
    }

    pub async fn record_pull_request_observations(
        &self,
        task_id: &str,
        observations: &[PullRequestObservation],
    ) -> Result<(Task, bool), TaskError> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(TaskError::Database)?;
        let mut moved = false;
        for observation in observations {
            let previous: Option<Json<PullRequestObservation>> = sqlx::query_scalar(
                r#"
                SELECT observation
                FROM task_pull_request_observations
                WHERE task_id = ?1
                    AND json_extract(observation, '$.pull_request_id') = ?2
                ORDER BY sequence DESC
                LIMIT 1
                "#,
            )
            .bind(task_id)
            .bind(&observation.pull_request_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(TaskError::Database)?;
            if previous
                .as_ref()
                .is_some_and(|previous| same_observation(&previous.0, observation))
            {
                continue;
            }
            moved = true;
            Self::write_events(
                &mut transaction,
                task_id,
                &[TaskHistoryEvent::PullRequestObserved {
                    observation: observation.clone(),
                }],
            )
            .await?;
        }
        let task = Self::read_task(&mut transaction, task_id).await?;
        transaction.commit().await.map_err(TaskError::Database)?;
        Ok((task, moved))
    }
}

// GitHub works mergeability out lazily, and a pull request it has not finished with
// reads as unknown for a minute before it reads as what it was. That is the provider
// thinking, not the pull request moving: counted as news, it put a wait back
// on its fastest look every other minute for as long as one check stayed pending. So
// an unknown merge state over what was already known says nothing, and the last
// known observation stands.
pub(super) fn same_observation(
    previous: &PullRequestObservation,
    observation: &PullRequestObservation,
) -> bool {
    observation == previous
        || observation.state.merge_state == MergeState::Unknown
            && PullRequestState {
                merge_state: previous.state.merge_state,
                ..observation.state.clone()
            } == previous.state
}
