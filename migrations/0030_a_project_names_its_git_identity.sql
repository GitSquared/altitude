-- A project's author for commits was its "commits", and the list it was chosen from
-- "identities", a word that also names a credential and this installation. It is the
-- project's git identity; the project a founding intent recorded says so too.
UPDATE task_event_logs
SET payload = json_set(
    json_remove(payload, '$.data.project.commits'),
    '$.data.project.git_identity', json(payload -> '$.data.project.commits'))
WHERE event_type = 'intent_expressed'
  AND json_type(payload, '$.data.project.commits') IS NOT NULL;
