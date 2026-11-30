-- What the agent raises for the operator is a thread, and that is the one word for it:
-- a signal was also a Unix signal and an ask was also a yes-or-no prompt. The history
-- is read back as it was written, so its event names and keys are rewritten as the ones
-- they now are, and the views reading them are made again over the new names.

DROP VIEW task_operator_signals;
DROP VIEW finished_tasks;

UPDATE task_event_logs
SET payload = json_object(
    'type', 'thread_opened',
    'data', json_object('thread', json(payload -> '$.data.signal')))
WHERE event_type = 'operator_signal_raised';

UPDATE task_event_logs
SET payload = json_set(
    json_remove(payload, '$.data.signal_id'),
    '$.type', CASE event_type
        WHEN 'operator_signal_message' THEN 'thread_message_posted'
        WHEN 'operator_signal_resolved' THEN 'thread_resolved'
        ELSE 'review_accepted'
    END,
    '$.data.thread_id', json_extract(payload, '$.data.signal_id'))
WHERE event_type IN (
    'operator_signal_message', 'operator_signal_resolved', 'operator_signal_confirmed');

UPDATE task_event_logs
SET payload = json_set(
    json_remove(payload, '$.data.answering_signal_id'),
    '$.data.answering_thread_id', json(payload -> '$.data.answering_signal_id'))
WHERE event_type = 'agent_run_started'
  AND json_type(payload, '$.data.answering_signal_id') IS NOT NULL;

UPDATE task_event_logs
SET payload = json_set(
    json_remove(payload, '$.data.signal_id'),
    '$.data.thread_id', json_extract(payload, '$.data.signal_id'))
WHERE event_type IN ('steer', 'wake')
  AND json_type(payload, '$.data.signal_id') IS NOT NULL;

CREATE VIEW finished_tasks AS
    SELECT task_id FROM task_event_logs
    WHERE event_type IN ('review_accepted', 'task_completed');

CREATE VIEW task_threads AS
WITH raised AS (
    SELECT
        sequence,
        task_id,
        recorded_at_ms,
        json_extract(payload, '$.data.thread.id') AS id,
        CASE json_extract(payload, '$.data.thread.kind')
            WHEN 'in_review' THEN 'ready_for_review'
            WHEN 'review' THEN 'ready_for_review'
            WHEN 'ready_for_review' THEN 'ready_for_review'
            ELSE 'blocking_question'
        END AS kind,
        CASE json_extract(payload, '$.data.thread.kind')
            WHEN 'update' THEN 1
            WHEN 'decision' THEN 1
            ELSE 0
        END AS asked_nobody,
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
    SELECT id, MIN(recorded_at_ms) AS at_ms
    FROM raised
    GROUP BY id
),
activity AS (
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
    )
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
        json_extract(payload, '$.data.resolved') AS resolved,
        json_extract(payload, '$.data.by') AS by
    FROM task_event_logs
    WHERE event_type = 'thread_resolved'
    UNION ALL
    SELECT
        json_extract(payload, '$.data.thread_id') AS id,
        task_id,
        sequence,
        1 AS resolved,
        'operator' AS by
    FROM task_event_logs
    WHERE event_type = 'review_accepted'
),
latest_resolution AS (
    SELECT id, task_id, MAX(sequence) AS sequence
    FROM resolution
    GROUP BY id, task_id
),
state AS (
    SELECT
        raised.task_id,
        raised.id,
        raised.sequence,
        raised.recorded_at_ms AS raised_at_ms,
        opened.at_ms AS opened_at_ms,
        raised.kind,
        raised.asked_nobody,
        raised.title,
        raised.body,
        CASE
            WHEN latest_resolution.sequence > COALESCE(activity.sequence, 0)
            THEN COALESCE((
                SELECT resolution.resolved
                FROM resolution
                WHERE resolution.id = raised.id
                  AND resolution.task_id = raised.task_id
                  AND resolution.sequence = latest_resolution.sequence
            ), 0)
            ELSE 0
        END AS resolved,
        (
            SELECT resolution.by
            FROM resolution
            WHERE resolution.id = raised.id
              AND resolution.task_id = raised.task_id
              AND resolution.sequence = latest_resolution.sequence
              AND latest_resolution.sequence > COALESCE(activity.sequence, 0)
        ) AS resolved_by,
        (
            SELECT task_event_logs.recorded_at_ms
            FROM task_event_logs
            WHERE task_event_logs.sequence = latest_resolution.sequence
              AND latest_resolution.sequence > COALESCE(activity.sequence, 0)
        ) AS resolved_at_ms,
        -- Raised, and the operator has not spoken in it since: the raise is the newest
        -- thing in the thread that is theirs. A thread they answered in is one they are
        -- already in, so what the agent says there is conversation and not a second time
        -- of asking, and asking again is raising it again.
        CASE
            WHEN raised.sequence = COALESCE(operator_activity.sequence, 0) THEN 1
            ELSE 0
        END AS wants_a_person
    FROM latest_raise
    JOIN raised
        ON raised.id = latest_raise.id AND raised.sequence = latest_raise.sequence
    JOIN opened ON opened.id = raised.id
    LEFT JOIN activity
        ON activity.id = raised.id AND activity.task_id = raised.task_id
    LEFT JOIN operator_activity
        ON operator_activity.id = raised.id AND operator_activity.task_id = raised.task_id
    LEFT JOIN latest_resolution
        ON latest_resolution.id = raised.id
        AND latest_resolution.task_id = raised.task_id
)
SELECT
    task_id,
    id,
    sequence,
    raised_at_ms,
    opened_at_ms,
    kind,
    title,
    body,
    CASE WHEN asked_nobody THEN 1 ELSE resolved END AS resolved,
    CASE WHEN asked_nobody THEN 'agent' ELSE resolved_by END AS resolved_by,
    CASE WHEN asked_nobody THEN raised_at_ms ELSE resolved_at_ms END AS resolved_at_ms,
    wants_a_person
FROM state;
