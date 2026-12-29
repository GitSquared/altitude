import { strict as assert } from 'node:assert';
import test from 'node:test';
import { nativeWorkerState, provisionConsumer, provisionEnqueuer, provisionRequest } from './enqueue.mjs';

const env = {
  ALTITUDE_WORKER_NAME: 'https-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee',
  ALTITUDE_WORKER_TOKEN: 'a'.repeat(64),
  ALTITUDE_MASTER_TICKET: 'https://coordinator.example/worker',
};
const recorded = {
  version: 1,
  worker: env.ALTITUDE_WORKER_NAME,
  grant: env.ALTITUDE_WORKER_TOKEN,
  url: env.ALTITUDE_MASTER_TICKET,
};

test('the hook publishes the exact recorded name, grant and endpoint, idempotently', async () => {
  const published = [];
  const enqueue = provisionEnqueuer({
    topic: 'altitude-worker-provision',
    queue: { async send(topic, message, options) { published.push({ topic, message, options }); } },
  });
  const request = await enqueue(env);
  assert.deepEqual(request, recorded);
  assert.deepEqual(published, [{
    topic: 'altitude-worker-provision',
    message: recorded,
    options: {},
  }]);
  // A retry or a cold restart publishes the same logical request, so the consumer's
  // idempotent provision hook cannot start a second VM.
  assert.deepEqual(await enqueue(env), published[0].message);
  assert.deepEqual(published[1].message, published[0].message);
  for (const bad of [
    { ALTITUDE_WORKER_NAME: 'nope' },
    { ALTITUDE_WORKER_TOKEN: 'x' },
    { ALTITUDE_MASTER_TICKET: 'http://coordinator.example/worker' },
    { ALTITUDE_MASTER_TICKET: 'https://user:pass@coordinator.example/worker' },
  ]) {
    assert.throws(() => provisionRequest({ ...env, ...bad }));
  }
  assert.throws(() => provisionEnqueuer({ queue: {} }));
});

test('the consumer provisions a wanted worker and cleans up a request whose task is gone', async () => {
  const calls = [];
  const hooks = {
    async provision(input) { calls.push(['provision', input.worker]); },
    async deprovision(worker) { calls.push(['deprovision', worker]); },
  };
  const request = provisionRequest(env);
  const consume = state => provisionConsumer({ hooks, workerState: async () => state });
  assert.deepEqual(await consume('wanted')(request), { status: 'provisioned' });
  assert.deepEqual(await consume('gone')(request), { status: 'unclaimed' });
  // A live or finishing turn already has its VM; the consumer leaves it alone.
  assert.deepEqual(await consume('active')(request), { status: 'active' });
  assert.deepEqual(await consume('releasing')(request), { status: 'releasing' });
  assert.deepEqual(calls, [['provision', request.worker], ['deprovision', request.worker]]);
  await assert.rejects(consume('wanted')({ version: 1, worker: 'other' }), /Invalid provision request/);
});

test('the native claim check reads the lifecycle the release path owns', async () => {
  const worker = env.ALTITUDE_WORKER_NAME;
  const state = (tasks, status = 0) => nativeWorkerState({
    binary: 'altitude', config: '/c', dataDir: '/d',
    run: () => ({ status, stdout: JSON.stringify(tasks) }),
  });
  assert.equal(await state([{ start_claim: { owner: worker } }])(worker), 'wanted');
  assert.equal(await state([{ has_sandbox: true, sandbox_id: worker }])(worker), 'active');
  assert.equal(await state([{ releasing_sandbox_id: worker }])(worker), 'releasing');
  // A sandbox_id without has_sandbox is a released projection, not a live worker.
  assert.equal(await state([{ sandbox_id: worker }])(worker), 'gone');
  assert.equal(await state([])(worker), 'gone');
  assert.equal(await state([], 1)(worker), 'active');
});
