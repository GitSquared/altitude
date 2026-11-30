-- Who expressed a task's founding intent was recorded as an "identity", a word that
-- also names a git identity, a credential and this installation. It is the operator,
-- and the facts read from it already say so.
UPDATE task_event_logs
SET payload = json_set(
    json_remove(payload, '$.data.identity_id', '$.data.identity_label'),
    '$.data.operator_id', json(payload -> '$.data.identity_id'),
    '$.data.operator_label', json(payload -> '$.data.identity_label'))
WHERE event_type = 'intent_expressed'
  AND json_type(payload, '$.data.identity_id') IS NOT NULL;
