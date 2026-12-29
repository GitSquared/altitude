import { coordinator } from '../coordinator.mjs';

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
        retentionSeconds: 600,
        delaySeconds: Number.isSafeInteger(options?.delaySeconds) && options.delaySeconds > 0 ? options.delaySeconds : 2,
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
