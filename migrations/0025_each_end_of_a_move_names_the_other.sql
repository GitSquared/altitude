-- A staged transfer named the machine at the other end as its `peer`, and both ends
-- write one: the sender naming where the task goes, the receiver naming where it came
-- from. A history holding both read the same field as two different machines. The
-- receiver's record is a transfer arriving from its source now, and the sender's names
-- its destination.
--
-- History is carried between machines without transfer events, so a staged row in a
-- task that also landed that transfer is the receiver's.
UPDATE task_event_logs
SET payload = json_set(
    json_remove(payload, '$.data.peer'),
    '$.type', 'transfer_arriving',
    '$.data.source', json_extract(payload, '$.data.peer'))
WHERE event_type = 'transfer_staged'
  AND EXISTS (
      SELECT 1 FROM task_event_logs AS landed
      WHERE landed.task_id = task_event_logs.task_id
        AND landed.event_type = 'transfer_landed'
        AND json_extract(landed.payload, '$.data.transfer_id')
            = json_extract(task_event_logs.payload, '$.data.transfer_id'));

UPDATE task_event_logs
SET payload = json_set(
    json_remove(payload, '$.data.peer'),
    '$.data.destination', json_extract(payload, '$.data.peer'))
WHERE event_type = 'transfer_staged'
  AND json_type(payload, '$.data.peer') IS NOT NULL;

UPDATE task_event_logs
SET payload = json_set(
    json_remove(payload, '$.data.recipient'),
    '$.data.destination', json_extract(payload, '$.data.recipient'))
WHERE event_type = 'transfer_committed';
