use std::future::Future;

use crate::task::queue::is_due_facts;
use crate::task::{StartClaim, Task, TaskError, TaskExecutionStatus};

// A claim is read → decide → commit, so the decision can be shared and the two
// backend-specific operations can be the only thing a store owns: one coherent read
// of the facts the decision touches, and one guarded append. The verdict between
// them is pure, so a second store decides exactly as this one does and no
// eligibility rule is restated per backend.

// The position a task's append log stood at when it was read: the sequence of its
// newest event. Adding any event to the task moves it, so it is the compare-and-swap
// value for the whole log without a second table to keep in step. A backend whose
// projection cannot compute it directly may mirror it in a column the log maintains.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TaskRevision(pub(super) i64);

// The facts a claim decides on. The rule touches only these, so a backend projecting
// a subset of a task fills them from its own read rather than building a whole Task.
#[derive(Clone, Debug)]
pub(super) struct ClaimFacts {
    pub execution_status: TaskExecutionStatus,
    pub borrowed: bool,
    pub accepted: bool,
    // The newest unspent start claim the log holds, whether or not the task is
    // Pending: which statuses may hold one is asked by `active_claim`, so the rule is
    // not repeated in every projection.
    pub last_claim: Option<StartClaim>,
}

impl ClaimFacts {
    // The claim a task holds: only a Pending task holds one, because the run a claim
    // produced is what moves it on.
    pub(super) fn active_claim(&self) -> Option<&StartClaim> {
        if self.execution_status == TaskExecutionStatus::Pending {
            self.last_claim.as_ref()
        } else {
            None
        }
    }
}

impl From<&Task> for ClaimFacts {
    fn from(task: &Task) -> Self {
        Self {
            execution_status: task.facts.execution_status.clone(),
            borrowed: task.facts.is_borrowed(),
            accepted: task.facts.accepted,
            last_claim: task.facts.start_claim.clone(),
        }
    }
}

// One coherent read for a claim: the facts the decision touches, the append position
// they stood at, and whether the claim id is already in the log. The three come from
// one statement, so an ownership fact and the revision it belongs to cannot disagree
// because a write landed between two reads.
pub(super) struct ClaimRead {
    pub facts: ClaimFacts,
    pub revision: TaskRevision,
    pub was_recorded: bool,
}

// What one read of a task says a claim should do.
pub(super) enum ClaimVerdict {
    // This caller's own claim is the one the task holds: the write that was retried
    // already landed, so it is recognised rather than written again.
    AlreadyClaimed,
    // The task is due and unclaimed; append the claim.
    Claim,
    // Somebody else holds it, the task is no longer claimable, or this claim id was
    // written and has since been consumed or replaced.
    Refuse,
}

// The common eligibility rule, asked by every backend from the read it just made and
// touching no I/O of its own. `was_recorded` is the claim id's presence in the log,
// which is what tells a retry of an old claim from a fresh one. The active claim is
// the caller's only when both its id and its owner match, so a replayed id from
// another owner is not mistaken for ownership.
pub(super) fn claim_verdict(
    facts: &ClaimFacts,
    claim_id: &str,
    owner: &str,
    was_recorded: bool,
) -> ClaimVerdict {
    match facts.active_claim() {
        Some(active) if active.id.as_str() == claim_id && active.owner.as_str() == owner => {
            ClaimVerdict::AlreadyClaimed
        }
        Some(_) => ClaimVerdict::Refuse,
        // A claim id the log holds but the task no longer does is one that produced a
        // run or was given back: a retry of it must not confer ownership again.
        None if was_recorded => ClaimVerdict::Refuse,
        None if is_claimable(facts) => ClaimVerdict::Claim,
        None => ClaimVerdict::Refuse,
    }
}

// The queue's own rule that a task may start, asked from the facts alone so a store
// projecting a subset decides eligibility exactly as the queue does.
fn is_claimable(facts: &ClaimFacts) -> bool {
    is_due_facts(&facts.execution_status, facts.borrowed) && !facts.accepted
}

// The two operations a claim needs from a store. Everything else — the bounded
// retry, the verdict, the ownership rule — is above this line, so a backend owns its
// projection and its atomic write and nothing of the eligibility policy.
pub(super) trait ClaimBackend {
    fn read_claim(
        &self,
        task_id: &str,
        claim_id: &str,
    ) -> impl Future<Output = Result<Option<ClaimRead>, TaskError>> + Send;

    fn claim_if_current(
        &self,
        task_id: &str,
        expected: TaskRevision,
        claim_id: &str,
        owner: &str,
    ) -> impl Future<Output = Result<bool, TaskError>> + Send;
}

// What a bounded claim ended as. `Held` and `Applied` both mean this caller's claim
// is the task's active one; only the path to it differs.
pub(crate) enum ClaimOutcome {
    Applied,
    Held,
    Refused,
}

// A guarded write re-reads when the append position moved under it, so a start that
// races ordinary work is retried a bounded number of times before the caller is told
// there was nothing to claim. The bound is what stops a task that is being written to
// continuously from holding an admission pass.
const CLAIM_ATTEMPTS: usize = 4;

// The bounded start, written once over any backend: decide from one read of the
// task, then append the claim only if the task has not changed under it. A caller
// that loses the race re-reads and the same rule refuses it, so only one caller
// records a claim. A retry with the same claim id recognises the write it already
// made, or refuses if that claim was consumed or replaced; a lost acknowledgment
// never becomes a second claim.
pub(super) async fn claim<B: ClaimBackend + Sync>(
    backend: &B,
    task_id: &str,
    claim_id: &str,
    owner: &str,
) -> Result<ClaimOutcome, TaskError> {
    for _ in 0..CLAIM_ATTEMPTS {
        let Some(read) = backend.read_claim(task_id, claim_id).await? else {
            return Ok(ClaimOutcome::Refused);
        };
        match claim_verdict(&read.facts, claim_id, owner, read.was_recorded) {
            ClaimVerdict::AlreadyClaimed => {
                // The active claim and the recorded flag come from one snapshot, so
                // the claim that holds the task is the same one the log holds.
                debug_assert!(read.was_recorded, "an active claim must be recorded");
                return Ok(ClaimOutcome::Held);
            }
            ClaimVerdict::Refuse => return Ok(ClaimOutcome::Refused),
            ClaimVerdict::Claim => {
                if backend
                    .claim_if_current(task_id, read.revision, claim_id, owner)
                    .await?
                {
                    return Ok(ClaimOutcome::Applied);
                }
                // The guard refused: the task was removed, the log moved, or this
                // claim id landed between the read and the write. Read again and let
                // the verdict say which, so a moved log is retried and every other
                // reason stops.
            }
        }
    }
    Ok(ClaimOutcome::Refused)
}
