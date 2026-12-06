-- One delivery is one task. A caller that can retry a lost acknowledgment keeps a
-- durable id for the delivery; this is where the store remembers which task that id
-- committed. The row is written in the same transaction as the task and its founding
-- events, so a retried intake answers the committed task id rather than founding a
-- second task, and the record outlives the task so a replay still lands on the same id
-- after it settles or is removed. The key is scoped to the operator, so two operators
-- may use the same id; a caller with more than one event source namespaces its ids
-- itself. `request` is the normalized intent, project and agent the id was committed
-- to, so a reused id for a different request is refused rather than silently answered
-- with the wrong task.
CREATE TABLE task_intake (
    operator_id TEXT NOT NULL,
    delivery_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    request TEXT NOT NULL,
    received_at_ms INTEGER NOT NULL,
    PRIMARY KEY (operator_id, delivery_id)
);
