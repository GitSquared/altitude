-- altitude no longer stops an agent for going quiet: what made agents circle was the
-- watch on their pull requests waking them on news that was not news, and that watch
-- now wakes them only when the pull requests change. A task stopped that way is
-- waiting on the operator like any other stopped task, and its pull requests are
-- watched for its agent.
UPDATE task_event_logs
SET payload = json_set(payload, '$.data.execution_pause_reason', 'awaiting_operator')
WHERE json_extract(payload, '$.data.execution_pause_reason') = 'agent_went_quiet';

-- A wake on pull requests was recorded with nothing said about what the agent was
-- shown, so it cannot stand in for what the next look is compared with. Without it the
-- first look shows the agent where its pull requests stand.
INSERT INTO retired_task_events (sequence, id, task_id, recorded_at_ms, payload, retired_because)
SELECT sequence, id, task_id, recorded_at_ms, payload,
    'a wake on pull requests now records what the agent was shown'
FROM task_event_logs
WHERE event_type = 'woken_by_pull_requests';

DELETE FROM task_event_logs WHERE event_type = 'woken_by_pull_requests';
