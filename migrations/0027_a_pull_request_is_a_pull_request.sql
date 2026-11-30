-- What the agent links and altitude watches was a code contribution in the record and a
-- pull request everywhere it is spoken of; it is a pull request in the record too. The
-- server it lives on is its forge: "host" is a machine everywhere else in altitude. A
-- link's row id carries the name as well, and it is what keeps a pull request from being
-- linked twice, so it is rewritten with the rest.
DROP VIEW task_code_contributions;
DROP VIEW task_code_contribution_observations;

UPDATE task_event_logs
SET payload = json_object(
    'type', 'pull_request_linked',
    'data', json_object('pull_request', json(payload -> '$.data.contribution')))
WHERE event_type = 'code_contribution_linked';

UPDATE task_event_logs
SET payload = json_set(
    json_remove(payload, '$.data.pull_request.host'),
    '$.data.pull_request.forge', json_extract(payload, '$.data.pull_request.host'))
WHERE event_type = 'pull_request_linked'
  AND json_type(payload, '$.data.pull_request.host') IS NOT NULL;

UPDATE task_event_logs
SET payload = json_set(
    json_remove(payload, '$.data.observation.contribution_id'),
    '$.type', 'pull_request_observed',
    '$.data.observation.pull_request_id',
    json_extract(payload, '$.data.observation.contribution_id'))
WHERE event_type = 'code_contribution_observed';

UPDATE task_event_logs
SET id = 'pull-request:' || substr(id, length('code-contribution:') + 1)
WHERE id LIKE 'code-contribution:%';

CREATE VIEW task_pull_requests AS
SELECT task_id, sequence,
    payload -> '$.data.pull_request' AS pull_request
FROM task_event_logs
WHERE event_type = 'pull_request_linked';

CREATE VIEW task_pull_request_observations AS
SELECT task_id, sequence,
    payload -> '$.data.observation' AS observation
FROM task_event_logs
WHERE event_type = 'pull_request_observed';
