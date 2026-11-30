-- What reaches the agent is a steer or a wake, and each carries its cue: what was said
-- to the task, or the thread the operator replied in. An input and the bare marker
-- written after it in the same write were two events for one fact; they become one.
-- These rows are the operator's words, so they are rewritten rather than retired.

CREATE TEMP TABLE marked AS
SELECT marker.sequence AS marker, previous.sequence AS previous, previous.event_type AS kind
FROM task_event_logs AS marker
JOIN task_event_logs AS previous
  ON previous.task_id = marker.task_id
 AND previous.sequence = (
     SELECT MAX(earlier.sequence) FROM task_event_logs AS earlier
     WHERE earlier.task_id = marker.task_id AND earlier.sequence < marker.sequence)
WHERE marker.event_type IN ('steer', 'wake')
  AND json_type(marker.payload, '$.data') IS NULL
  AND (previous.event_type = 'task_input_expressed'
       OR (previous.event_type = 'operator_signal_message'
           AND json_extract(previous.payload, '$.data.author') = 'operator'));

-- A marker after an input carries that input, and the input's own row goes.
UPDATE task_event_logs
SET payload = json_object(
    'type', event_type,
    'data', json_object('input', json((
        SELECT previous.payload -> '$.data.input'
        FROM task_event_logs AS previous
        JOIN marked ON marked.previous = previous.sequence
        WHERE marked.marker = task_event_logs.sequence))))
WHERE sequence IN (SELECT marker FROM marked WHERE kind = 'task_input_expressed');

DELETE FROM task_event_logs
WHERE sequence IN (SELECT previous FROM marked WHERE kind = 'task_input_expressed');

-- A marker after the operator's reply names the thread; the words stay in the thread.
UPDATE task_event_logs
SET payload = json_object(
    'type', event_type,
    'data', json_object('signal_id', (
        SELECT json_extract(previous.payload, '$.data.signal_id')
        FROM task_event_logs AS previous
        JOIN marked ON marked.previous = previous.sequence
        WHERE marked.marker = task_event_logs.sequence)))
WHERE sequence IN (SELECT marker FROM marked WHERE kind = 'operator_signal_message');

-- A marker with nothing before it to carry says nothing that can be read back.
INSERT INTO retired_task_events (sequence, id, task_id, recorded_at_ms, payload, retired_because)
SELECT sequence, id, task_id, recorded_at_ms, payload,
    'a steer or wake now carries what it delivered, and this one followed nothing'
FROM task_event_logs
WHERE event_type IN ('steer', 'wake') AND json_type(payload, '$.data') IS NULL;

DELETE FROM task_event_logs
WHERE event_type IN ('steer', 'wake') AND json_type(payload, '$.data') IS NULL;

-- An input no marker followed reached a task without starting a turn: a notice, or a
-- message from before the markers existed.
UPDATE task_event_logs
SET payload = json_set(payload, '$.type', 'steer')
WHERE event_type = 'task_input_expressed';

DROP TABLE marked;
