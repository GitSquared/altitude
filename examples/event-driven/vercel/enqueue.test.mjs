import { strict as assert } from 'node:assert';
import test from 'node:test';
import { nativeWorkerState, provisionConsumer, provisionEnqueuer, provisionRequest } from './enqueue.mjs';

const deployment = 'dpl_fixture';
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
const message = { ...recorded, deployment };

test('the hook publishes the exact recorded name, grant and endpoint, idempotently', async () => {
  const published = [];
  const enqueue = provisionEnqueuer({
    topic: 'altitude-worker-provision',
    deployment,
    queue: { async send(topic, body, options) { published.push({ topic, body, options }); } },
  });
  assert.deepEqual(await enqueue(env), recorded);
  assert.deepEqual(published, [{
    topic: 'altitude-worker-provision',
    body: { ...recorded, deployment },
    options: {},
  }]);
  // A retry or a cold restart publishes the same logical request, so the consumer's
  // idempotent provision hook cannot start a second VM.
  await enqueue(env);
  assert.deepEqual(published[1].body, published[0].body);
  for (const bad of [
    { ALTITUDE_WORKER_NAME: 'nope' },
    { ALTITUDE_WORKER_TOKEN: 'x' },
    { ALTITUDE_MASTER_TICKET: 'http://coordinator.example/worker' },
    { ALTITUDE_MASTER_TICKET: 'https://user:pass@coordinator.example/worker' },
  ]) {
    assert.throws(() => provisionRequest({ ...env, ...bad }));
  }
  // A queue topic and deployment scope are explicit, never a silent default.
  assert.throws(() => provisionEnqueuer({ queue: { send() {} }, deployment }));
  assert.throws(() => provisionEnqueuer({ queue: { send() {} }, topic: 'bad topic', deployment }));
  assert.throws(() => provisionEnqueuer({ queue: { send() {} }, topic: 'altitude-worker-provision' }));
});

test('the consumer provisions a wanted worker and cleans up only a definitely gone one', async () => {
  const calls = [];
  const hooks = {
    async provision(input) { calls.push(['provision', input.worker]); },
    async deprovision(worker) { calls.push(['deprovision', worker]); },
  };
  const consume = states => provisionConsumer({ hooks, deployment, workerState: async () => states.shift() });
  // A run that stays live through provisioning is acknowledged, never stopped.
  assert.deepEqual(await consume(['wanted', 'active'])(message), { status: 'provisioned', worker: 'active' });
  assert.deepEqual(await consume(['wanted', 'wanted'])(message), { status: 'provisioned', worker: 'wanted' });
  assert.deepEqual(await consume(['wanted', 'releasing'])(message), { status: 'provisioned', worker: 'releasing' });
  assert.deepEqual(calls, [
    ['provision', message.worker], ['provision', message.worker], ['provision', message.worker],
  ]);
  calls.length = 0;
  // An already live or releasing turn is left to the turn and the release path.
  for (const state of ['active', 'releasing']) {
    assert.deepEqual(await consume([state])(message), { status: state });
  }
  assert.deepEqual(calls, []);
  // A request whose task is already gone releases whatever the name still holds.
  assert.deepEqual(await consume(['gone'])(message), { status: 'unclaimed' });
  assert.deepEqual(calls, [['deprovision', message.worker]]);
});

test('a worker orphaned while provisioning is released, because no redelivery follows', async () => {
  const calls = [];
  const hooks = {
    async provision(input) { calls.push(['provision', input.worker]); },
    async deprovision(worker) { calls.push(['deprovision', worker]); },
  };
  const states = ['wanted', 'gone'];
  const consumer = provisionConsumer({ hooks, deployment, workerState: async () => states.shift() });
  assert.deepEqual(await consumer(message), { status: 'orphaned' });
  assert.deepEqual(calls, [['provision', message.worker], ['deprovision', message.worker]]);
});

test('an unreadable native record is a retryable failure, never proof of life', async () => {
  const hooks = { async provision() { assert.fail('must not provision'); }, async deprovision() { assert.fail('must not release'); } };
  for (const state of [
    async () => { throw new Error('unreadable'); },
  ]) {
    await assert.rejects(provisionConsumer({ hooks, deployment, workerState: state })(message), /unreadable/);
  }
  // The record is required to be a task list, and a delivery for another deployment
  // or version is refused before any hook runs.
  await assert.rejects(provisionConsumer({ hooks, deployment, workerState: async () => 'active' })({ ...message, deployment: 'dpl_other' }), /Invalid provision request/);
  await assert.rejects(provisionConsumer({ hooks, deployment, workerState: async () => 'active' })({ ...message, version: 2 }), /Invalid provision request/);
});

test('the native claim check reads the lifecycle the release path owns', async () => {
  const worker = env.ALTITUDE_WORKER_NAME;
  const state = (stdout, overrides = {}) => nativeWorkerState({
    binary: 'altitude', config: '/c', dataDir: '/d',
    run: () => ({ status: 0, stdout: JSON.stringify(stdout), ...overrides }),
  });
  assert.equal(await state([{ start_claim: { owner: worker } }])(worker), 'wanted');
  assert.equal(await state([{ has_sandbox: true, sandbox_id: worker }])(worker), 'active');
  assert.equal(await state([{ releasing_sandbox_id: worker }])(worker), 'releasing');
  // A sandbox_id without has_sandbox is a released projection, not a live worker.
  assert.equal(await state([{ sandbox_id: worker }])(worker), 'gone');
  assert.equal(await state([])(worker), 'gone');
  // A failed, killed, timed-out or non-list read is a retry, not a claim of life.
  await assert.rejects(state([], { status: 1 })(worker), /could not be read/);
  await assert.rejects(state([], { error: new Error('etimedout') })(worker), /could not be read/);
  await assert.rejects(state([], { signal: 'SIGTERM' })(worker), /could not be read/);
  await assert.rejects(nativeWorkerState({
    binary: 'altitude', config: '/c', dataDir: '/d', run: () => ({ status: 0, stdout: 'not json' }),
  })(worker), /not JSON/);
  await assert.rejects(state({ tasks: [] })(worker), /not a task list/);
});
