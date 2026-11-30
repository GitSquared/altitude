-- Reopening a thread was a resolution with its flag turned off; it is its own event now.
-- A thread's raise carried the id of the task that opened it, a second copy of a fact
-- the log row already holds, and one that named the old task once the history moved.
-- And whether a thread is resolved is decided by resolving, reopening and accepting
-- alone: a message joins the conversation and leaves the thread as it was, which is
-- what the agent and the operator are told, and the view now agrees.

UPDATE task_event_logs
SET payload = json_object(
    'type', 'thread_reopened',
    'data', json_object(
        'thread_id', json_extract(payload, '$.data.thread_id'),
        'by', json_extract(payload, '$.data.by')))
WHERE event_type = 'thread_resolved'
  AND json_extract(payload, '$.data.resolved') = 0;

UPDATE task_event_logs
SET payload = json_remove(payload, '$.data.resolved')
WHERE event_type = 'thread_resolved';

UPDATE task_event_logs
SET payload = json_remove(payload, '$.data.thread.task_id')
WHERE event_type = 'thread_opened';

DROP VIEW task_threads;

CREATE VIEW task_threads AS
WITH raised AS (
    SELECT
        sequence,
        task_id,
        recorded_at_ms,
        json_extract(payload, '$.data.thread.id') AS id,
        json_extract(payload, '$.data.thread.kind') AS kind,
        json_extract(payload, '$.data.thread.title') AS title,
        json_extract(payload, '$.data.thread.body') AS body
    FROM task_event_logs
    WHERE event_type = 'thread_opened'
),
latest_raise AS (
    SELECT id, task_id, MAX(sequence) AS sequence
    FROM raised
    GROUP BY id, task_id
),
opened AS (
    SELECT id, task_id, MIN(recorded_at_ms) AS at_ms
    FROM raised
    GROUP BY id, task_id
),
operator_activity AS (
    SELECT id, task_id, MAX(sequence) AS sequence
    FROM (
        SELECT id, task_id, sequence FROM raised
        UNION ALL
        SELECT
            json_extract(payload, '$.data.thread_id') AS id,
            task_id,
            sequence
        FROM task_event_logs
        WHERE event_type = 'thread_message_posted'
          AND json_extract(payload, '$.data.author') = 'operator'
    )
    GROUP BY id, task_id
),
resolution AS (
    SELECT
        json_extract(payload, '$.data.thread_id') AS id,
        task_id,
        sequence,
        recorded_at_ms,
        CASE event_type WHEN 'thread_reopened' THEN 0 ELSE 1 END AS resolved,
        CASE event_type
            WHEN 'review_accepted' THEN 'operator'
            ELSE json_extract(payload, '$.data.by')
        END AS by
    FROM task_event_logs
    WHERE event_type IN ('thread_resolved', 'thread_reopened', 'review_accepted')
),
latest_resolution AS (
    SELECT id, task_id, MAX(sequence) AS sequence
    FROM resolution
    GROUP BY id, task_id
),
settled AS (
    SELECT resolution.*
    FROM resolution
    JOIN latest_resolution
        ON latest_resolution.id = resolution.id
        AND latest_resolution.task_id = resolution.task_id
        AND latest_resolution.sequence = resolution.sequence
)
SELECT
    raised.task_id,
    raised.id,
    raised.sequence,
    raised.recorded_at_ms AS raised_at_ms,
    opened.at_ms AS opened_at_ms,
    raised.kind,
    raised.title,
    raised.body,
    -- Raising a thread again asks again, so only a resolution after the newest raise
    -- counts.
    CASE
        WHEN settled.sequence > raised.sequence AND settled.resolved = 1 THEN 1
        ELSE 0
    END AS resolved,
    CASE
        WHEN settled.sequence > raised.sequence AND settled.resolved = 1 THEN settled.by
    END AS resolved_by,
    CASE
        WHEN settled.sequence > raised.sequence AND settled.resolved = 1
        THEN settled.recorded_at_ms
    END AS resolved_at_ms,
    -- Raised, and the operator has not spoken in it since: the raise is the newest
    -- thing in the thread that is theirs.
    CASE
        WHEN raised.sequence = COALESCE(operator_activity.sequence, 0) THEN 1
        ELSE 0
    END AS wants_a_person
FROM latest_raise
JOIN raised
    ON raised.id = latest_raise.id
    AND raised.task_id = latest_raise.task_id
    AND raised.sequence = latest_raise.sequence
JOIN opened ON opened.id = raised.id AND opened.task_id = raised.task_id
LEFT JOIN operator_activity
    ON operator_activity.id = raised.id AND operator_activity.task_id = raised.task_id
LEFT JOIN settled
    ON settled.id = raised.id AND settled.task_id = raised.task_id;
