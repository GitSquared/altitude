-- A wake is what starts the agent's next turn, so the words a queued turn opens with
-- are its opening rather than a second thing called a wake. And the operator's words
-- typed in altitude's interface are named for that interface: "altitude" was also the
-- name altitude's own notices went by.
UPDATE task_event_logs
SET payload = json_set(
    json_remove(payload, '$.data.wake'),
    '$.data.opening', json(payload -> '$.data.wake'))
WHERE event_type = 'execution_queued'
  AND json_type(payload, '$.data.wake') IS NOT NULL;

UPDATE task_event_logs
SET payload = json_set(payload, '$.data.input.source.kind', 'interface')
WHERE event_type IN ('steer', 'wake')
  AND json_extract(payload, '$.data.input.source.kind') = 'altitude';
