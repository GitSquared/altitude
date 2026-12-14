-- Read facts as recorded. Absence leaves the previous value; JSON null is an explicit value.
SELECT tasks.id, tasks.agent_kind, tasks.host,
    EXISTS (SELECT 1 FROM finished_tasks WHERE finished_tasks.task_id = tasks.id) AS accepted,
    -- The append position the read stood at: the newest event's sequence. It is the
    -- revision a guarded write compares against, so it has to be a number even for a
    -- task with no events yet.
    COALESCE((SELECT MAX(sequence) FROM task_event_logs WHERE task_id = tasks.id), 0) AS last_event_sequence,
    (SELECT payload ->> '$.data.intent'
     FROM task_event_logs
     WHERE task_id = tasks.id
       AND json_type(payload, '$.data.intent') IS NOT NULL
     ORDER BY sequence DESC LIMIT 1) AS intent,
    (SELECT payload ->> '$.data.title'
     FROM task_event_logs
     WHERE task_id = tasks.id
       AND json_type(payload, '$.data.title') IS NOT NULL
     ORDER BY sequence DESC LIMIT 1) AS title,
    (SELECT payload ->> '$.data.operator_id'
     FROM task_event_logs
     WHERE task_id = tasks.id
       AND event_type = 'intent_expressed'
     ORDER BY sequence ASC LIMIT 1) AS operator_id,
    (SELECT payload ->> '$.data.operator_label'
     FROM task_event_logs
     WHERE task_id = tasks.id
       AND event_type = 'intent_expressed'
     ORDER BY sequence ASC LIMIT 1) AS operator_label,
    (SELECT payload -> '$.data.project'
     FROM task_event_logs
     WHERE task_id = tasks.id
       AND json_type(payload, '$.data.project') IS NOT NULL
     ORDER BY sequence DESC LIMIT 1) AS project,
    (SELECT payload ->> '$.data.agent_conversation_id'
     FROM task_event_logs
     WHERE task_id = tasks.id
       AND json_type(payload, '$.data.agent_conversation_id') IS NOT NULL
     ORDER BY sequence DESC LIMIT 1) AS agent_conversation_id,
    (SELECT payload ->> '$.data.model'
     FROM task_event_logs
     WHERE task_id = tasks.id
       AND json_type(payload, '$.data.model') IS NOT NULL
     ORDER BY sequence DESC LIMIT 1) AS model,
    (SELECT payload -> '$.data.steps'
     FROM task_event_logs
     WHERE task_id = tasks.id
       AND event_type = 'plan_updated'
     ORDER BY sequence DESC LIMIT 1) AS plan,
    CASE WHEN EXISTS (SELECT 1 FROM finished_tasks WHERE finished_tasks.task_id = tasks.id)
         THEN 'completed'
         ELSE (SELECT payload ->> '$.data.execution_status'
               FROM task_event_logs
               WHERE task_id = tasks.id AND json_type(payload, '$.data.execution_status') IS NOT NULL
               ORDER BY sequence DESC LIMIT 1)
    END AS execution_status,
    (SELECT payload ->> '$.data.execution_pause_reason'
     FROM task_event_logs
     WHERE task_id = tasks.id
       AND json_type(payload, '$.data.execution_pause_reason') IS NOT NULL
     ORDER BY sequence DESC LIMIT 1) AS execution_pause_reason,
    (SELECT payload ->> '$.data.execution_mode'
     FROM task_event_logs
     WHERE task_id = tasks.id
       AND json_type(payload, '$.data.execution_mode') IS NOT NULL
     ORDER BY sequence DESC LIMIT 1) AS execution_mode,
    (SELECT payload ->> '$.data.sandbox_id'
     FROM task_event_logs
     WHERE task_id = tasks.id
       AND json_type(payload, '$.data.sandbox_id') IS NOT NULL
       -- The release bookkeeping names a source sandbox, not the one the task holds:
       -- a retried release landing after a resume must not overwrite it.
       AND event_type NOT IN ('sandbox_releasing', 'sandbox_released')
     ORDER BY sequence DESC LIMIT 1) AS sandbox_id,
    -- A source sandbox this machine still owes a release: the newest
    -- `sandbox_releasing` whose id no later `sandbox_released` has answered. It is
    -- kept apart from `sandbox_id`, which a resume overwrites with the new sandbox.
    (SELECT releasing.payload ->> '$.data.sandbox_id'
     FROM task_event_logs AS releasing
     WHERE releasing.task_id = tasks.id
       AND releasing.event_type = 'sandbox_releasing'
       AND NOT EXISTS (
           SELECT 1 FROM task_event_logs AS released
           WHERE released.task_id = tasks.id
             AND released.event_type = 'sandbox_released'
             AND json_extract(released.payload, '$.data.sandbox_id')
                 = json_extract(releasing.payload, '$.data.sandbox_id')
             AND released.sequence > releasing.sequence)
     ORDER BY releasing.sequence DESC LIMIT 1) AS releasing_sandbox_id,
    -- A launch whose outcome is not recorded: the identity to reuse for a retry,
    -- as long as no provision or removal has superseded it.
    (SELECT payload ->> '$.data.sandbox_id'
     FROM task_event_logs
     WHERE task_id = tasks.id
       AND event_type = 'sandbox_provisioning'
       AND sequence > COALESCE(
         (SELECT MAX(sequence) FROM task_event_logs
          WHERE task_id = tasks.id
            AND event_type IN ('sandbox_provisioned', 'sandbox_removed')), 0)
     ORDER BY sequence DESC LIMIT 1) AS launching_sandbox_id,
    (SELECT payload ->> '$.data.has_sandbox'
     FROM task_event_logs
     WHERE task_id = tasks.id
       AND json_type(payload, '$.data.has_sandbox') IS NOT NULL
     ORDER BY sequence DESC LIMIT 1) AS has_sandbox,
    (SELECT payload ->> '$.data.capsule_path'
     FROM task_event_logs
     WHERE task_id = tasks.id
       AND json_type(payload, '$.data.capsule_path') IS NOT NULL
     ORDER BY sequence DESC LIMIT 1) AS capsule_path,
    (SELECT payload ->> '$.data.has_capsule'
     FROM task_event_logs
     WHERE task_id = tasks.id
       AND json_type(payload, '$.data.has_capsule') IS NOT NULL
     ORDER BY sequence DESC LIMIT 1) AS has_capsule,
    (SELECT payload ->> '$.data.clears_at_ms'
     FROM task_event_logs
     WHERE task_id = tasks.id
       AND event_type = 'limit_held'
     ORDER BY sequence DESC LIMIT 1) AS resumes_at_ms,
    (SELECT payload ->> '$.data.window'
     FROM task_event_logs
     WHERE task_id = tasks.id
       AND event_type = 'limit_held'
     ORDER BY sequence DESC LIMIT 1) AS limit_window,
    (SELECT payload -> '$.data.usage_limits'
     FROM task_event_logs
     WHERE task_id = tasks.id
       AND event_type = 'usage_limits_reported'
     ORDER BY sequence DESC LIMIT 1) AS usage_limits,
    (SELECT json_object(
         'cost_usd_micros', coalesce(SUM(json_extract(payload, '$.data.cost_usd_micros')), 0),
         -- The total is the provider's figure only if every part of it was: one run
         -- priced by the harness's own table makes the sum an estimate.
         -- A flag has to leave here as JSON true or false: a number reads as a number
         -- on the way back in, and the facts would not decode at all.
         'has_provider_cost', CASE WHEN coalesce(MIN(json_extract(payload, '$.data.has_provider_cost')), 0) = 1
                                    THEN json('true') ELSE json('false') END,
         -- And it is charged for only if every part of it was, for the same reason.
         'is_charged', CASE WHEN coalesce(MIN(json_extract(payload, '$.data.is_charged')), 0) = 1
                            THEN json('true') ELSE json('false') END)
     FROM task_event_logs
     WHERE task_id = tasks.id
       AND event_type = 'agent_usage_reported') AS usage,
    -- The error of the failure the task is in, if it is in one: a run that started
    -- afterwards is the task going back to work, and the error it left behind is
    -- history rather than a state.
    (SELECT payload ->> '$.data.error'
     FROM task_event_logs
     WHERE task_id = tasks.id
       AND json_type(payload, '$.data.error') IS NOT NULL
       AND sequence > COALESCE(
         (SELECT MAX(sequence) FROM task_event_logs
          WHERE task_id = tasks.id AND event_type = 'turn_started'), 0)
     ORDER BY sequence DESC LIMIT 1) AS last_error,
    (SELECT json_object(
         'id', 'm' || e.sequence,
         'author', 'operator',
         'body', COALESCE(
             json_extract(e.payload, '$.data.input.body'),
             json_extract(e.payload, '$.data.body')),
         'at_ms', e.recorded_at_ms)
     FROM task_event_logs AS e
     WHERE e.task_id = tasks.id
       AND (
           (e.event_type IN ('steer', 'wake')
               AND json_type(e.payload, '$.data.input') IS NOT NULL
               AND json_extract(e.payload, '$.data.input.source.kind') IS NOT 'pull_requests')
           OR (e.event_type = 'thread_message_posted'
               AND json_extract(e.payload, '$.data.author') = 'operator')
       )
     ORDER BY e.sequence DESC LIMIT 1) AS latest_operator_message,
    (SELECT payload -> '$.data.issue.issue.reference'
     FROM task_event_logs
     WHERE task_id = tasks.id AND event_type = 'tracker_issue_bound'
     ORDER BY sequence DESC LIMIT 1) AS tracker_issue,
    (SELECT COALESCE(payload ->> '$.data.delegation', payload ->> '$.data.discussion')
     FROM task_event_logs
     WHERE task_id = tasks.id
       AND event_type IN ('tracker_issue_bound', 'tracker_discussion_bound')
     ORDER BY sequence DESC LIMIT 1) AS tracker_delegation,
    (SELECT payload ->> '$.data.status'
     FROM task_event_logs
     WHERE task_id = tasks.id AND event_type = 'tracker_synced'
     ORDER BY sequence DESC LIMIT 1) AS tracker_status,
    (SELECT payload ->> '$.data.address'
     FROM task_event_logs
     WHERE task_id = tasks.id AND event_type = 'task_arrived_from'
     ORDER BY sequence DESC LIMIT 1) AS arrived_from,
    -- The ask a task is in the middle of, and whether it still wants a person, read
    -- once: the row, the pause notice and the agent's own guard all ask this line
    -- whether it waits on a person, rather than deciding again for themselves.
    -- The flag leaves as JSON true or false for the reason the usage total gives.
    (SELECT json_object(
         'kind', kind,
         'title', title,
         'wants_a_person', CASE WHEN wants_a_person THEN json('true') ELSE json('false') END)
     FROM task_threads
     WHERE task_id = tasks.id AND resolved = 0
     ORDER BY raised_at_ms DESC LIMIT 1) AS leading_thread,
    -- The claim a task holds while its sandbox is prepared. It is superseded by the
    -- run it produces and by a deliberate release, and a newer claim replaces an
    -- older one; what a task that is not Pending holds is decided when this is read,
    -- not here.
    (SELECT json_object(
         'id', json_extract(claim.payload, '$.data.claim_id'),
         'owner', json_extract(claim.payload, '$.data.owner'),
         'at_ms', claim.recorded_at_ms)
     FROM task_event_logs AS claim
     WHERE claim.task_id = tasks.id
       AND claim.event_type = 'start_claimed'
       AND claim.sequence > COALESCE((
           SELECT MAX(superseding.sequence) FROM task_event_logs AS superseding
           WHERE superseding.task_id = tasks.id
             AND superseding.event_type IN ('start_relinquished', 'turn_started')
       ), 0)
     ORDER BY claim.sequence DESC LIMIT 1) AS start_claim,
    -- What the run that is about to start opens with, said by whatever queued the task.
    (SELECT json_extract(queued.payload, '$.data.opening')
     FROM task_event_logs AS queued
     WHERE queued.task_id = tasks.id
       AND queued.event_type = 'execution_queued'
       AND json_extract(queued.payload, '$.data.opening') IS NOT NULL
       AND queued.sequence > COALESCE(
         (SELECT MAX(sequence) FROM task_event_logs
          WHERE task_id = tasks.id AND event_type = 'turn_started'), 0)
     ORDER BY queued.sequence DESC LIMIT 1) AS opening,
    -- What the operator said while the agent was working. Read by the next turn, so a
    -- message that arrives mid-run is answered rather than lost.
    COALESCE((SELECT json_group_array(json(input))
     FROM (
         SELECT json_extract(expressed.payload, '$.data.input') AS input
         FROM task_event_logs AS expressed
         WHERE expressed.task_id = tasks.id
           AND expressed.event_type IN ('steer', 'wake')
           AND json_type(expressed.payload, '$.data.input') IS NOT NULL
           AND expressed.sequence > COALESCE(
             (SELECT MAX(sequence) FROM task_event_logs
              WHERE task_id = tasks.id AND event_type = 'turn_started'), 0)
         ORDER BY expressed.sequence
     )), '[]') AS pending_inputs,
    -- What the operator wrote in a thread while the agent was working: a reply is a
    -- message in its thread, and the next turn reads it from there.
    COALESCE((SELECT json_group_array(json(reply))
     FROM (
         SELECT json_object(
             'thread_id', json_extract(posted.payload, '$.data.thread_id'),
             'body', json_extract(posted.payload, '$.data.body')) AS reply
         FROM task_event_logs AS posted
         WHERE posted.task_id = tasks.id
           AND posted.event_type = 'thread_message_posted'
           AND json_extract(posted.payload, '$.data.author') = 'operator'
           AND posted.sequence > COALESCE(
             (SELECT MAX(sequence) FROM task_event_logs
              WHERE task_id = tasks.id AND event_type = 'turn_started'), 0)
         ORDER BY posted.sequence
     )), '[]') AS pending_replies,
    tasks.created_at_ms AS created_at_ms,
    -- The age a list shows: when one of the facts it prints last moved. The log
    -- has plenty of events that change nothing on a row — a plan refreshed every
    -- turn, a model observed, a tracker echoing a status back — and counting those
    -- would make every age mean "recently" and nothing else.
    COALESCE((SELECT MAX(recorded_at_ms) FROM task_event_logs
              WHERE task_id = tasks.id
                AND event_type IN (
                    'intent_expressed', 'task_title_set', 'task_arrived_from',
                    'turn_started', 'turn_ended',
                    'control_requested', 'execution_queued', 'execution_paused',
                    'execution_recovered', 'execution_failed', 'task_completed',
                    'task_handed_back', 'thread_opened', 'thread_resolved', 'thread_reopened',
                    'review_accepted',
                    'pull_request_linked', 'pull_request_observed',
                    'tracker_issue_bound', 'tracker_discussion_bound', 'transfer_staged', 'transfer_arriving', 'transfer_landed',
                    'transfer_committed', 'transfer_abandoned',
                    'limit_held', 'agent_usage_reported'
                )), tasks.created_at_ms) AS shown_updated_at_ms,
    (SELECT json_group_array(json(pull_request))
     FROM task_pull_requests WHERE task_id = tasks.id) AS pull_requests,
    (SELECT json_group_array(json(observation))
     FROM task_pull_request_observations
     WHERE task_id = tasks.id AND sequence IN (
         SELECT MAX(sequence) FROM task_pull_request_observations
         WHERE task_id = tasks.id
         GROUP BY json_extract(observation, '$.pull_request_id')
     )) AS observations
FROM tasks
