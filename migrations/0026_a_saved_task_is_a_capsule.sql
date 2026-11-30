-- "Snapshot" named five things. What a stopped task resumes from is its capsule, and
-- whether a task holds a running sandbox or a capsule is said as a predicate; the
-- history keeps both under those names. A capsule's path is moved and not rewritten:
-- the directory it points into kept its old name on disk.
UPDATE task_event_logs
SET payload = json_set(
    json_remove(payload, '$.data.sandbox_available'),
    '$.data.has_sandbox', json(payload -> '$.data.sandbox_available'))
WHERE json_type(payload, '$.data.sandbox_available') IS NOT NULL;

UPDATE task_event_logs
SET payload = json_set(
    json_remove(payload, '$.data.snapshot_available'),
    '$.data.has_capsule', json(payload -> '$.data.snapshot_available'))
WHERE json_type(payload, '$.data.snapshot_available') IS NOT NULL;

UPDATE task_event_logs
SET payload = json_set(
    json_remove(payload, '$.data.snapshot_path'),
    '$.data.capsule_path', json(payload -> '$.data.snapshot_path'))
WHERE json_type(payload, '$.data.snapshot_path') IS NOT NULL;

UPDATE task_event_logs
SET payload = json_set(payload, '$.type', 'capsule_saved')
WHERE event_type = 'task_snapshot_saved';

UPDATE task_event_logs
SET payload = json_set(payload, '$.type', 'capsule_removed')
WHERE event_type = 'snapshot_removed';
