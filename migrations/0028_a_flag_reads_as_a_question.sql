-- A flag says what is true when it is set: a usage report has the provider's own cost.
UPDATE task_event_logs
SET payload = json_set(
    json_remove(payload, '$.data.cost_from_provider'),
    '$.data.has_provider_cost', json(payload -> '$.data.cost_from_provider'))
WHERE event_type = 'agent_usage_reported'
  AND json_type(payload, '$.data.cost_from_provider') IS NOT NULL;
