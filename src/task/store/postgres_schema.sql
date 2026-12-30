-- The Postgres task log, the portion a read and an authorized reply use. The SQLite
-- migrations under `migrations/` are the source of truth for the schema's shape; this
-- is the same facts in Postgres's dialect, so an operator can provision an external
-- store without a second implementation of the log. It is idempotent: running it again
-- against an existing store changes nothing.
--
-- The display tables and views (`0006`-`0027`) are deliberately absent. The reduced
-- reads project a task and its reply from `tasks` and `task_event_logs` alone, so an
-- external store does not need the dashboard to answer a runnable task.

CREATE TABLE IF NOT EXISTS tasks (
    id TEXT PRIMARY KEY,
    agent_kind TEXT CHECK (agent_kind IS NULL OR agent_kind IN ('claude', 'pi')),
    host TEXT NOT NULL,
    removed_at_ms BIGINT,
    created_at_ms BIGINT NOT NULL,
    -- The append position of the task's newest event, kept by the trigger below. It is
    -- the compare-and-swap value every guarded write compares against, so the whole
    -- guard is a condition on one row rather than an interactive transaction.
    revision BIGINT NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS task_event_logs (
    sequence BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    id TEXT NOT NULL UNIQUE,
    task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    recorded_at_ms BIGINT NOT NULL,
    payload JSONB NOT NULL,
    event_type TEXT GENERATED ALWAYS AS (payload ->> 'type') STORED NOT NULL
);

CREATE INDEX IF NOT EXISTS task_event_logs_task_sequence
    ON task_event_logs(task_id, sequence);
CREATE INDEX IF NOT EXISTS task_event_logs_task_type
    ON task_event_logs(task_id, event_type, sequence);

-- A task that was taken or completed is never run again. The same view the SQLite
-- migration creates, over the same two events.
CREATE OR REPLACE VIEW finished_tasks AS
    SELECT task_id FROM task_event_logs
    WHERE event_type IN ('review_accepted', 'task_completed');

-- One delivery is one task. A caller that can retry a lost acknowledgment keeps a
-- durable id for the delivery; this is where the store remembers which task that id
-- committed, written in the same transaction as the task and its founding events. The
-- key is scoped to the operator, and `request` is the normalized intent, project and
-- agent, so a reused id for a different request is refused. The row outlives the task.
CREATE TABLE IF NOT EXISTS task_intake (
    operator_id TEXT NOT NULL,
    delivery_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    request TEXT NOT NULL,
    received_at_ms BIGINT NOT NULL,
    PRIMARY KEY (operator_id, delivery_id)
);

-- A tracker session admits one task. The issue binding is about the issue and only
-- while the task is active, so a redelivery after the task settled founded a second
-- task. A delegation is identified by the session the tracker opened for it; this row
-- is written in the same transaction as the task, keyed by the authorized workspace,
-- operator and session, so two delivery ids for one session converge on one task and
-- another operator never captures it.
CREATE TABLE IF NOT EXISTS tracker_session_admission (
    workspace_id TEXT NOT NULL,
    operator_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    admitted_at_ms BIGINT NOT NULL,
    PRIMARY KEY (workspace_id, operator_id, session_id)
);

-- The single invocation that may recover or prepare work against this store. The
-- local `Instance` file lock fences one machine's data directory; it fences nothing
-- on a shared store, so a one-shot takes this owner before it recovers anything. There
-- is no expiry: a crashed holder leaves the row, and the next invocation reports it for
-- the operator to reconcile once absence is established.
CREATE TABLE IF NOT EXISTS store_invocation (
    id TEXT PRIMARY KEY,
    owner TEXT NOT NULL,
    acquired_at_ms BIGINT NOT NULL
);

-- The revision is the log's own position, maintained on every append so a guarded
-- write can compare the whole log through one column. A raw insert that disables the
-- trigger would let the two disagree, so every append has to go through the log.
CREATE OR REPLACE FUNCTION bump_task_revision() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE tasks SET revision = NEW.sequence WHERE id = NEW.task_id;
    RETURN NEW;
END $$;

DROP TRIGGER IF EXISTS task_event_logs_revision ON task_event_logs;
CREATE TRIGGER task_event_logs_revision AFTER INSERT ON task_event_logs
    FOR EACH ROW EXECUTE FUNCTION bump_task_revision();

-- One admission slot per worker and coordinator; this does not make
-- an HTTPS worker a dispatchable member of the native Iroh fleet.
CREATE TABLE IF NOT EXISTS worker_admission (
    worker TEXT NOT NULL,
    coordinator TEXT NOT NULL,
    endpoint_key TEXT,
    lease_expiry_ms BIGINT,
    challenge_id TEXT,
    challenge_expiry_ms BIGINT,
    operation TEXT,
    PRIMARY KEY (worker, coordinator)
);
-- The Linear app installation and its rotating OAuth token pair. On the
-- coordinator's external store so a cold boot reads the same authorization
-- instead of a per-invocation file. `client_id` names the app; `credentials` is
-- the opaque token pair as JSON and is never logged. `revision` fences a refresh
-- so a writer that read an older pair cannot overwrite a newer one, and
-- `needs_reinstall` records a revoked authorization so a cold boot fails closed
-- instead of retrying a refresh the provider will always refuse.
CREATE TABLE IF NOT EXISTS linear_installation (
    client_id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL,
    credentials TEXT NOT NULL,
    revision BIGINT NOT NULL DEFAULT 1,
    needs_reinstall BOOLEAN NOT NULL DEFAULT FALSE,
    updated_at_ms BIGINT NOT NULL
);

-- The Linear delivery queue and its reporting cursor, one opaque JSON document per
-- coordinator. The resident keeps this in a per-boot file; on the coordinator's
-- external store it survives a cold boot, so a delivery already recorded is not
-- recorded again and a report already written is not written again. `revision` is
-- the fence: a writer that read an older document than the one stored is refused
-- rather than allowed to overwrite it.
CREATE TABLE IF NOT EXISTS linear_ledger (
    ledger_id TEXT PRIMARY KEY,
    body TEXT NOT NULL,
    revision BIGINT NOT NULL DEFAULT 1,
    updated_at_ms BIGINT NOT NULL
);

-- A single bounded read-only command/result slot. Occupancy does not imply
-- reachability over Iroh or permission to run arbitrary worker commands.
CREATE TABLE IF NOT EXISTS worker_probe (
    worker TEXT NOT NULL,
    coordinator TEXT NOT NULL,
    endpoint_key TEXT NOT NULL,
    probe_id TEXT NOT NULL,
    sandbox_id TEXT NOT NULL,
    deadline_ms BIGINT NOT NULL,
    delivery_id TEXT,
    delivery_expiry_ms BIGINT NOT NULL DEFAULT 0,
    result BIGINT CHECK (result IN (0, 1)),
    PRIMARY KEY (worker, coordinator)
);
-- One provider profile's rotating sign-in files for a one-shot coordinator. The
-- coordinator refreshes the credential in place and persists the rotated files
-- here before validating them; a cold invocation with an ephemeral profile
-- directory restores them from this row. `revision` fences stale writers,
-- `terminal` records a refused or expired grant against its fingerprint so a
-- cold boot does not retry a refresh the provider will always fail, and
-- `failures`/`next_attempt_at_ms` make transient backoff survive a restart,
-- `pending_at_ms`/`pending_until_ms`/`pending_owner` mark a refresh claimed by one
-- committed invocation before it is sent to the external provider, so concurrent
-- invocations and failed commits never silently reuse a possibly spent grant.
CREATE TABLE IF NOT EXISTS credential_profile (
    scope TEXT NOT NULL,
    profile TEXT NOT NULL,
    files TEXT NOT NULL,
    revision BIGINT NOT NULL DEFAULT 1,
    terminal TEXT CHECK (terminal IS NULL OR terminal IN ('expired', 'revoked', 'uncertain')),
    refused_fingerprint TEXT,
    failures INTEGER NOT NULL DEFAULT 0,
    next_attempt_at_ms BIGINT NOT NULL DEFAULT 0,
    pending_at_ms BIGINT NOT NULL DEFAULT 0,
    pending_until_ms BIGINT NOT NULL DEFAULT 0,
    pending_owner TEXT NOT NULL DEFAULT '',
    updated_at_ms BIGINT NOT NULL,
    PRIMARY KEY (scope, profile)
);
