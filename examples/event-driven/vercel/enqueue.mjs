import { spawnSync } from 'node:child_process';
import { realpathSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

const VERSION = 1;
const WORKER = /^https-[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/;
const GRANT = /^[a-f0-9]{64}$/;
// The same deployment-scoped identity the wake adapter uses, so a provision message
// cannot be replayed against another deployment's queue topic.
const DEPLOYMENT = /^dpl_[A-Za-z0-9]+$/;
const TOPIC = /^[A-Za-z0-9_-]+$/;
const STATE_TIMEOUT_MS = 10_000;
const STATE_MAX_BYTES = 8 * 1024 * 1024;

function endpoint(value) {
  let parsed;
  try { parsed = new URL(value); } catch { throw new Error('Invalid native worker endpoint'); }
  if (parsed.protocol !== 'https:' || parsed.username || parsed.password || parsed.search || parsed.hash) {
    throw new Error('Expected an HTTPS worker endpoint');
  }
  return value;
}

// The exact three values a `[workers] enqueue` tick recorded. The worker name is the
// durable identity, so a retry or a cold restart produces the same request.
export function provisionRequest(env) {
  const worker = env.ALTITUDE_WORKER_NAME;
  const grant = env.ALTITUDE_WORKER_TOKEN;
  if (!WORKER.test(worker ?? '')) throw new Error('Invalid native worker name');
  if (!GRANT.test(grant ?? '')) throw new Error('Invalid native worker grant');
  return { version: VERSION, worker, grant, url: endpoint(env.ALTITUDE_MASTER_TICKET) };
}

// The native enqueue hook, as `node enqueue.mjs enqueue` invokes it. It must publish
// the request durably before it returns. Duplicate requests are safe: the consumer's
// provision hook is idempotent on the worker name. The topic and deployment are
// explicit, so nothing is published to a silently auto-created queue. The queue owns
// delivery, never task state.
export function provisionEnqueuer({ queue, topic, deployment, options = {} }) {
  if (typeof queue?.send !== 'function' || !TOPIC.test(topic ?? '') || !DEPLOYMENT.test(deployment ?? '')) {
    throw new Error('An explicit queue topic and deployment scope are required');
  }
  return async env => {
    const request = provisionRequest(env);
    await queue.send(topic, { ...request, deployment }, options);
    return request;
  };
}

// The queue consumer. A request whose named worker no longer waits for one must not
// start a VM: the native task completed, was stopped, or was released. `wanted`
// provisions; `gone` releases whatever VM the name might still have; `active` and
// `releasing` leave it to the running turn and the native release path. An unreadable
// native record throws, so the delivery is retried instead of a sandbox released on
// doubt. The record is re-read after a slow provision, because the task may be removed
// while the VM comes up and no later redelivery is then guaranteed.
export function provisionConsumer({ hooks, workerState, deployment }) {
  if (typeof hooks?.provision !== 'function' || typeof hooks?.deprovision !== 'function' ||
      typeof workerState !== 'function' || !DEPLOYMENT.test(deployment ?? '')) {
    throw new Error('provision/deprovision hooks, a worker-state check and a deployment scope are required');
  }
  return async message => {
    if (message?.version !== VERSION || message.deployment !== deployment ||
        !WORKER.test(message.worker ?? '')) {
      throw new Error('Invalid provision request');
    }
    const worker = message.worker;
    const state = await workerState(worker);
    if (state === 'gone') {
      await hooks.deprovision(worker);
      return { status: 'unclaimed' };
    }
    if (state !== 'wanted') return { status: state };
    await hooks.provision({ worker, grant: message.grant, url: message.url });
    const after = await workerState(worker);
    if (after === 'gone') {
      await hooks.deprovision(worker);
      return { status: 'orphaned' };
    }
    return { status: 'provisioned', worker: after };
  };
}

// The claim check over the native record. `altitude serve state` names the sandbox a
// task is launching, holding or releasing; a name in none of them is a request whose
// task has moved on. A read that fails, times out or is not a task list throws, so a
// consumer retries the delivery and never treats unreadable state as proof of life.
export function nativeWorkerState({
  binary, config, dataDir, env = process.env, run = spawnSync, timeoutMs = STATE_TIMEOUT_MS,
}) {
  return async worker => {
    const result = run(binary, ['serve', '--config', config, '--data-dir', dataDir, 'state'], {
      env, encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'],
      timeout: timeoutMs, maxBuffer: STATE_MAX_BYTES,
    });
    if (result.error || result.signal || result.status !== 0 || typeof result.stdout !== 'string') {
      throw new Error('The native worker state could not be read');
    }
    let tasks;
    try { tasks = JSON.parse(result.stdout); } catch { throw new Error('The native worker state was not JSON'); }
    if (!Array.isArray(tasks)) throw new Error('The native worker state was not a task list');
    if (tasks.some(task => task.start_claim?.owner === worker)) return 'wanted';
    if (tasks.some(task => task.releasing_sandbox_id === worker)) return 'releasing';
    if (tasks.some(task => task.has_sandbox && task.sandbox_id === worker)) return 'active';
    return 'gone';
  };
}

async function cli() {
  const [action] = process.argv.slice(2);
  if (action !== 'enqueue') throw new Error('Expected enqueue');
  const topic = process.env.ALTITUDE_PROVISION_TOPIC;
  const deployment = process.env.VERCEL_DEPLOYMENT_ID;
  if (!TOPIC.test(topic ?? '') || !DEPLOYMENT.test(deployment ?? '')) {
    throw new Error('Set ALTITUDE_PROVISION_TOPIC and VERCEL_DEPLOYMENT_ID explicitly');
  }
  const { QueueClient } = await import('@vercel/queue');
  const queue = new QueueClient({
    region: process.env.ALTITUDE_QUEUE_REGION ?? 'fra1',
    deploymentId: deployment,
  });
  await provisionEnqueuer({ queue, topic, deployment })(process.env);
}

if (process.argv[1] && realpathSync(process.argv[1]) === realpathSync(fileURLToPath(import.meta.url))) {
  // A grant must never reach a shared log; the native claim retries the hook.
  cli().catch(() => {
    console.error('Vercel provision enqueue failed; the native claim retries on the next tick.');
    process.exitCode = 1;
  });
}
