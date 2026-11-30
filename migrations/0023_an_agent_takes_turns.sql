-- One time the agent runs was an agent run in the record and a turn everywhere it is
-- spoken of, the agent's own prompt included. It is a turn in the record too.
UPDATE task_event_logs
SET payload = json_set(
    json_remove(payload, '$.data.agent_run_id'),
    '$.type', CASE event_type
        WHEN 'agent_run_started' THEN 'turn_started'
        WHEN 'agent_run_ended' THEN 'turn_ended'
        ELSE event_type
    END,
    '$.data.turn_id', json_extract(payload, '$.data.agent_run_id'))
WHERE event_type IN ('agent_run_started', 'agent_run_ended', 'control_requested')
  AND json_type(payload, '$.data.agent_run_id') IS NOT NULL;
