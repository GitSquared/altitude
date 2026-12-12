-- A single bounded read-only command/result slot. Occupancy does not imply
-- reachability over Iroh or permission to run arbitrary worker commands.
CREATE TABLE worker_probe (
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
