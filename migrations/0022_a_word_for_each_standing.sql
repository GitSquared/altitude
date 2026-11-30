-- "Standing" named six things. What an account's usage limits read is its usage limits,
-- and where a pull request's merge is is its merge state; the history keeps both under
-- those names.
UPDATE task_event_logs
SET payload = json_object(
    'type', 'usage_limits_reported',
    'data', json_object('usage_limits', json(payload -> '$.data.standing')))
WHERE event_type = 'agent_standing_reported';

UPDATE task_event_logs
SET payload = json_set(
    json_remove(payload, '$.data.observation.state.standing'),
    '$.data.observation.state.merge_state',
    json_extract(payload, '$.data.observation.state.standing'))
WHERE event_type = 'code_contribution_observed'
  AND json_type(payload, '$.data.observation.state.standing') IS NOT NULL;
