-- One admission slot per worker and coordinator; this does not make
-- an HTTPS worker a dispatchable member of the native Iroh fleet.
CREATE TABLE worker_admission (
    worker TEXT NOT NULL,
    coordinator TEXT NOT NULL,
    endpoint_key TEXT,
    lease_expiry_ms BIGINT,
    challenge_id TEXT,
    challenge_expiry_ms BIGINT,
    operation TEXT,
    PRIMARY KEY (worker, coordinator)
);
