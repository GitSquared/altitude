import { spawnSync } from 'node:child_process';
import { realpathSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

const VERSION = 1;
const WORKER = /^https-[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/;
const GRANT = /^[a-f0-9]{64}$/;
const TOPIC = /^[A-Za-z0-9_-]+$/;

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
// provision hook is idempotent on the worker name, so a retry cannot start a second
// VM. The queue owns delivery, never task state.
export function provisionEnqueuer({ queue, topic = 'altitude-worker-provision', options = {} }) {
  if (typeof queue?.send !== 'function' || !TOPIC.test(topic)) {
    throw new Error('A durable queue and topic are required');
  }
  return async env => {
    const request = provisionRequest(env);
    await queue.send(topic, request, { ...options });
    return request;
  };
}

// The queue consumer. A request whose named worker no longer waits for one must not
// start a VM: the native task completed, was stopped, or was released. `wanted`
// provisions; `gone` releases whatever VM the name might still have; `active` and
// `releasing` leave it to the running turn and the native release path.
export function provisionConsumer({ hooks, workerState }) {
  if (typeof hooks?.provision !== 'function' || typeof hooks?.deprovision !== 'function' ||
      typeof workerState !== 'function') {
    throw new Error('provision/deprovision hooks and a worker-state check are required');
  }
  return async request => {
    if (request?.version !== VERSION || !WORKER.test(request.worker ?? '')) {
      throw new Error('Invalid provision request');
    }
    const state = await workerState(request.worker);
    if (state === 'gone') {
      await hooks.deprovision(request.worker);
      return { status: 'unclaimed' };
    }
    if (state === 'wanted') {
      await hooks.provision({ worker: request.worker, grant: request.grant, url: request.url });
      return { status: 'provisioned' };
    }
    return { status: state };
  };
}

// The claim check over the native record. `altitude serve state` names the sandbox a
// task is launching, holding or releasing; a name in none of them is a request whose
// task has moved on. An unreadable store is treated as still claimed, so doubt never
// releases a sandbox a live task might need.
export function nativeWorkerState({ binary, config, dataDir, env = process.env, run = spawnSync }) {
  return async worker => {
    const result = run(binary, ['serve', '--config', config, '--data-dir', dataDir, 'state'], {
      env, encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'],
    });
    if (result.status !== 0 || !result.stdout) return 'active';
    const tasks = JSON.parse(result.stdout);
    if (tasks.some(task => task.start_claim?.owner === worker)) return 'wanted';
    if (tasks.some(task => task.releasing_sandbox_id === worker)) return 'releasing';
    if (tasks.some(task => task.has_sandbox && task.sandbox_id === worker)) return 'active';
    return 'gone';
  };
}

async function cli() {
  const [action] = process.argv.slice(2);
  if (action !== 'enqueue') throw new Error('Expected enqueue');
  const { QueueClient } = await import('@vercel/queue');
  const queue = new QueueClient({
    region: process.env.ALTITUDE_QUEUE_REGION ?? 'fra1',
    deploymentId: process.env.VERCEL_DEPLOYMENT_ID,
  });
  const topic = process.env.ALTITUDE_PROVISION_TOPIC ?? 'altitude-worker-provision';
  await provisionEnqueuer({ queue, topic })(process.env);
}

if (process.argv[1] && realpathSync(process.argv[1]) === realpathSync(fileURLToPath(import.meta.url))) {
  // A grant must never reach a shared log; the native claim retries the hook.
  cli().catch(() => {
    console.error('Vercel provision enqueue failed; the native claim retries on the next tick.');
    process.exitCode = 1;
  });
}
