use super::*;

use uuid::Uuid;

// The position a task's append log stood at when it was read: the sequence of its
// newest event. Adding any event to the task moves it, so it is the compare-and-swap
// value for the whole log without a second table to keep in step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TaskRevision(i64);

// One coherent read of a task for a claim: its state, the append position it stood
// at, and whether the claim id is already in the log. The three come from one
// statement, so an ownership fact and the revision it belongs to cannot disagree
// because a write landed between two reads.
pub(super) struct ClaimRead {
    pub task: Task,
    pub revision: TaskRevision,
    pub was_recorded: bool,
}

#[derive(FromRow)]
struct ClaimRow {
    #[sqlx(flatten)]
    task: TaskRow,
    claim_was_recorded: bool,
}

// The projection plus the two facts a claim adds to it — the append position and
// whether this claim id is recorded — selected in one statement so they share a
// snapshot. `?1` is the task id and `?2` the claim id.
const CLAIM_READ: &str = concat!(
    "SELECT claimed.*, EXISTS (\n",
    "    SELECT 1 FROM task_event_logs\n",
    "    WHERE task_event_logs.task_id = ?1\n",
    "      AND event_type = 'start_claimed'\n",
    "      AND json_extract(payload, '$.data.claim_id') = ?2\n",
    ") AS claim_was_recorded\n",
    "FROM (",
    include_str!("read_task.sql"),
    " WHERE tasks.id = ?1 AND tasks.removed_at_ms IS NULL) AS claimed"
);

impl TaskStore {
    // The read a claim is decided from: the task, its append position, and whether
    // this claim id is recorded, all from one statement. A removed task has no
    // position to hold and is absent.
    pub(super) async fn read_claim(
        &self,
        task_id: &str,
        claim_id: &str,
    ) -> Result<Option<ClaimRead>, TaskError> {
        let row = sqlx::query_as::<_, ClaimRow>(CLAIM_READ)
            .bind(task_id)
            .bind(claim_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(TaskError::Database)?;
        Ok(row.map(|row| {
            let revision = TaskRevision(row.task.last_event_sequence);
            ClaimRead {
                task: Task::from(row.task),
                revision,
                was_recorded: row.claim_was_recorded,
            }
        }))
    }

    // The task as the latest kept snapshot has it, only if this caller still owns the
    // active claim. The write can land and then be spent or replaced before the caller
    // reads it back, so ownership is taken from this read rather than assumed from the
    // write's success.
    pub(super) async fn read_active_claim(
        &self,
        task_id: &str,
        claim_id: &str,
        owner: &str,
    ) -> Result<Option<Task>, TaskError> {
        let Some(read) = self.read_claim(task_id, claim_id).await? else {
            return Ok(None);
        };
        let holds =
            read.task.facts.active_start_claim().is_some_and(|claim| {
                claim.id.as_str() == claim_id && claim.owner.as_str() == owner
            });
        Ok(holds.then_some(read.task))
    }

    // The one write only a backend can make: append the claim iff the task is still
    // kept, the log is still at the position the read stood at, and this claim id was
    // never written. Every guard is a condition on a single write, which is the shape
    // an external store can serve without an interactive transaction: SQLite runs it
    // in autocommit, D1 in one batch, and a store that serializes writes per task runs
    // it as it is. A store that does not serialize still needs the revision advance to
    // be atomic, because a uniqueness rule on the claim id only stops the same request
    // twice, not two ids appending against one revision. `false` means nothing was
    // written, and the caller reads again to decide which condition refused.
    pub(super) async fn claim_if_current(
        &self,
        task_id: &str,
        expected: TaskRevision,
        claim_id: &str,
        owner: &str,
    ) -> Result<bool, TaskError> {
        let event = TaskHistoryEvent::StartClaimed {
            claim_id: claim_id.to_owned(),
            owner: owner.to_owned(),
        };
        let payload = serde_json::to_string(&event).map_err(TaskError::HistoryData)?;
        let written = sqlx::query(
            r#"
            INSERT INTO task_event_logs (id, task_id, recorded_at_ms, payload)
            SELECT ?1, tasks.id, ?2, ?3
            FROM tasks
            WHERE tasks.id = ?4
              AND tasks.removed_at_ms IS NULL
              AND COALESCE(
                  (SELECT MAX(sequence) FROM task_event_logs WHERE task_id = tasks.id), 0) = ?5
              AND NOT EXISTS (
                  SELECT 1 FROM task_event_logs
                  WHERE task_id = tasks.id
                    AND event_type = 'start_claimed'
                    AND json_extract(payload, '$.data.claim_id') = ?6
              )
            "#,
        )
        .bind(Uuid::new_v4().to_string())
        .bind(now_ms())
        .bind(payload)
        .bind(task_id)
        .bind(expected.0)
        .bind(claim_id)
        .execute(&self.pool)
        .await
        .map_err(TaskError::Database)?
        .rows_affected()
            == 1;
        Ok(written)
    }
}
