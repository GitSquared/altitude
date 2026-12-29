-- A tracker session admits one task. The issue binding the store already keeps is
-- about the issue and only while the task is active, so a redelivery after the task
-- settled founded a second task. A delegation is identified by the session the tracker
-- opened for it; this row is written in the same transaction as the task, keyed by the
-- authorized workspace, operator and session, so two delivery ids for one session
-- converge on one task and another operator never captures it.
CREATE TABLE tracker_session_admission (
    workspace_id TEXT NOT NULL,
    operator_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    admitted_at_ms INTEGER NOT NULL,
    PRIMARY KEY (workspace_id, operator_id, session_id)
);
