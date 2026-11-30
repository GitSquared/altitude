-- A review the agent asks for reaches the operator when it asks: the agent watches its
-- pull requests with altitude and decides when the work is ready, so nothing holds a
-- review back any more. The holds this store recorded have no event to become. Their
-- rows are moved out of the log rather than deleted, because they are the record of
-- what those tasks asked, and reading a task's history can only decode what still
-- exists. A task paused on its pull requests stays paused on them, and the agent is
-- woken with what they say, so a review that was held is asked for again by the agent
-- that wanted it.

INSERT INTO retired_task_events (sequence, id, task_id, recorded_at_ms, payload, retired_because)
SELECT sequence, id, task_id, recorded_at_ms, payload,
    'altitude no longer holds a review back for its pull requests'
FROM task_event_logs
WHERE event_type IN ('review_deferred', 'review_deferral_cleared');

DELETE FROM task_event_logs
WHERE event_type IN ('review_deferred', 'review_deferral_cleared');

DROP VIEW task_deferred_reviews;
