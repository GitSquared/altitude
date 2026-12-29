import { coordinator } from '../coordinator.mjs';

// Vercel Queues holds a delayed message only for its TTL, and the delay must be
// inside it with room to be delivered. Keep the largest scheduled delay a margin
// below the retention, so a long native backoff is delivered rather than dropped.
const RETENTION_SECONDS = 600;
const DELIVERY_MARGIN_SECONDS = 60;
const MAX_DELAY_SECONDS = RETENTION_SECONDS - DELIVERY_MARGIN_SECONDS;

function wakeDelay(value) {
  if (!Number.isFinite(value) || value <= 0) return 2;
  return Math.min(MAX_DELAY_SECONDS, Math.max(1, Math.ceil(value)));
}

// Each deployment has its own queue topic/scope. Messages only wake the real
// native task store; a message cannot instruct the coordinator to run a task.
export function queuedCoordinator({ invoke, queue, topic, deployment }) {
  if (typeof queue?.send !== 'function' || !/^[A-Za-z0-9_-]+$/.test(topic ?? '') ||
      !/^dpl_[A-Za-z0-9]+$/.test(deployment ?? '')) throw Error('Explicit deployment and queue topic required');
  const message = { version: 1, deployment };
  const altitude = coordinator({
    invoke,
    wake: async options => {
      // The native pass may say when to come back; the queue holds the hint until then.
      await queue.send(topic, message, {
        retentionSeconds: RETENTION_SECONDS,
        delaySeconds: wakeDelay(options?.delaySeconds),
      });
    },
  });
  async function consume(payload, metadata) {
    if (metadata?.topicName !== topic || !payload || Object.keys(payload).sort().join(',') !== 'deployment,version' ||
        payload.version !== 1 || payload.deployment !== deployment) return;
    const result = await altitude.tick();
    if (result.code !== 0) throw Error('Native tick needs reconciliation: ' + result.document.status);
  }
  return { fetch: altitude.fetch, consume, tick: altitude.tick };
}
