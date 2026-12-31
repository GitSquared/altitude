import { strict as assert } from 'node:assert';
import { generateKeyPairSync, sign } from 'node:crypto';
import { mkdtemp, mkdir, writeFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import test from 'node:test';
import { coordinator, nativeOnce } from './coordinator.mjs';

const post = (path, body, headers = {}) => new Request(`https://coordinator.example${path}`, {
  method: 'POST', headers, body: typeof body === 'string' ? body : JSON.stringify(body),
});
const keypair = () => {
  const { privateKey, publicKey } = generateKeyPairSync('ed25519');
  return {
    privateKey,
    seed: privateKey.export({ format: 'der', type: 'pkcs8' }).subarray(-32).toString('base64'),
    id: publicKey.export({ format: 'der', type: 'spki' }).subarray(-32).toString('hex'),
  };
};
const field = value => {
  const bytes = Buffer.from(value);
  const length = Buffer.alloc(8);
  length.writeBigUInt64LE(BigInt(bytes.length));
  return Buffer.concat([length, bytes]);
};
function submitProof(operator, audience) {
  const payload = { action: 'submit', project: 'demo', intent: 'Check the README.', delivery_id: 'adapter:test' };
  const expires_at = Math.floor(Date.now() / 1000) + 25;
  const bytes = Buffer.concat([
    Buffer.from(`altitude-https-operator:v2\nsubmit\n${audience}\n${operator.id}\n${expires_at}`),
    field(payload.project), field(payload.intent), Buffer.from([0]), field(payload.delivery_id),
  ]);
  return { audience, operator: operator.id, expires_at, payload, signature: Array.from(sign(null, bytes, operator.privateKey)) };
}

// Exercise the real binary and its durable idempotency behind the reusable HTTP adapter.
// A real successful commit is not acknowledged until the infrastructure queues a wake.
test('native intake, replay after lost wake, and protected routes', { skip: !process.env.ALTITUDE_TEST_BINARY }, async () => {
  const root = await mkdtemp(join(tmpdir(), 'altitude-adapter-'));
  try {
    const binary = resolve(process.env.ALTITUDE_TEST_BINARY);
    const cfg = join(root, 'serve.toml');
    const owner = keypair(), operator = keypair();
    const operatorDir = join(root, 'serve', 'operators', operator.id);
    await mkdir(operatorDir, { recursive: true });
    await writeFile(cfg, 'listen = "127.0.0.1:0"\n[store]\nkind = "sqlite"\n[workers]\nhttps_url = "https://coordinator.example/worker"\nprovision = "/usr/bin/false"\ndeprovision = "/usr/bin/false"\n');
    await writeFile(join(root, 'serve', 'identity.key'), owner.seed + '\n', { mode: 0o600 });
    await writeFile(join(operatorDir, 'config.toml'), '[defaults]\nagent = "pi"\n[[projects]]\nid = "demo"\nname = "demo"\n');
    const env = { PATH: process.env.PATH, HOME: root, XDG_CONFIG_HOME: join(root, 'config'), XDG_DATA_HOME: join(root, 'data') };
    let wakes = 0;
    const adapter = coordinator({ invoke: nativeOnce({ binary, config: cfg, dataDir: root, env }), wake: async () => {
      if (++wakes === 1) throw Error('lost queue delivery');
    } });
    assert.equal((await adapter.tick()).document.status, 'idle');
    assert.equal(wakes, 0);
    assert.equal((await adapter.fetch(post('/tick', {}))).status, 404);
    assert.equal((await adapter.fetch(post('/worker', {}))).status, 403);
    assert.equal((await adapter.fetch(post('/worker', { action: 'challenge', worker: 'unknown', operation: 'register' }, { authorization: `Bearer ${'a'.repeat(64)}` }))).status, 403);
    const proof = submitProof(operator, owner.id);
    assert.equal((await adapter.fetch(post('/operator/reply', proof))).status, 403);
    assert.equal((await adapter.fetch(post('/operator/submit', { ...proof, signature: Array(64).fill(0) }))).status, 403);
    assert.equal(wakes, 0);
    assert.equal((await adapter.fetch(post('/operator/submit', proof))).status, 503);
    const retry = await adapter.fetch(post('/operator/submit', proof));
    assert.equal(retry.status, 200);
    const receipt = await retry.json();
    assert.equal(receipt.status, 'task_submitted');
    assert.equal(receipt.created, false);
    const replay = await (await adapter.fetch(post('/operator/submit', proof))).json();
    assert.equal(replay.task_id, receipt.task_id);
    assert.equal(wakes, 3);
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test('operator list and threads routes keep their own action and wake nobody', async () => {
  const requests = [];
  const adapter = coordinator({ invoke: async input => {
    requests.push(input);
    const type = input.request.type;
    const document = type === 'operator_list'
      ? { version: 1, status: 'task_list', tasks: [] }
      : { version: 1, status: 'thread_list', task_id: 't1', threads: [] };
    return { code: 0, document };
  }, wake: () => { throw Error('a read must not wake'); } });
  const list = await adapter.fetch(post('/operator/list', { action: 'list' }));
  assert.equal(list.status, 200);
  assert.equal((await list.json()).status, 'task_list');
  const threads = await adapter.fetch(post('/operator/threads', { action: 'threads', task_id: 't1' }));
  assert.equal(threads.status, 200);
  assert.equal((await threads.json()).status, 'thread_list');
  assert.deepEqual(requests.map(input => input.request.type), ['operator_list', 'operator_threads']);
});

test('takeover routes unwrap and acknowledge without waking a worker', async () => {
  const requests = [];
  const adapter = coordinator({ invoke: async input => {
    requests.push(input);
    const type = input.request.type;
    const document = type === 'operator_takeover'
      ? { version: 1, status: 'task_takeover' }
      : { version: 1, status: 'takeover_committed' };
    return { code: 0, document };
  }, wake: () => { throw Error('a takeover handoff must not wake a worker'); } });
  const takeover = await adapter.fetch(post('/operator/takeover', { action: 'takeover' }));
  assert.equal(takeover.status, 200);
  assert.equal((await takeover.json()).status, 'task_takeover');
  const confirm = await adapter.fetch(post('/operator/takeover_confirm', { action: 'takeover_confirm' }));
  assert.equal(confirm.status, 200);
  assert.equal((await confirm.json()).status, 'takeover_committed');
  assert.deepEqual(requests.map(input => input.request.type), ['operator_takeover', 'operator_takeover_confirm']);
});

test('retain the exact signed Linear body; refuse oversized or malformed input', async () => {
  const requests = [];
  const adapter = coordinator({ invoke: async input => {
    requests.push(input);
    return { code: 0, document: { version: 1, status: 'ignored' } };
  }, wake: () => { throw Error('ignored event must not wake'); } });
  const raw = '{\n  "text": "é"\n}';
  assert.equal((await adapter.fetch(post('/linear', raw, { 'linear-signature': 'a'.repeat(64), 'linear-delivery': 'id' }))).status, 200);
  assert.equal(Buffer.from(requests[0].request.body_base64, 'base64').toString(), raw);
  assert.equal((await adapter.fetch(post('/operator/status', '{}x'))).status, 400);
  assert.equal((await adapter.fetch(post('/operator/status', 'a'.repeat(4097)))).status, 413);
  assert.equal(requests.length, 1);
});

// A deferred delivery or a report the provider refused makes the native tick return
// how long to wait. The adapter schedules a delayed wake instead of leaving the work
// to a future webhook that may never come; a genuinely idle tick wakes nobody.
test('a retry hint schedules a delayed wake, and an idle tick does not', async () => {
  const wakes = [];
  const deferred = coordinator({
    invoke: async () => ({ code: 0, document: { version: 1, status: 'idle', retry_after_ms: 30000 } }),
    wake: async options => { wakes.push(options); },
  });
  await deferred.tick();
  assert.deepEqual(wakes, [{ delaySeconds: 30 }]);
  // A due-now hint is a hint too: the smallest bounded delay, never dropped.
  const due = coordinator({
    invoke: async () => ({ code: 0, document: { version: 1, status: 'idle', retry_after_ms: 0 } }),
    wake: async options => { wakes.push(options); },
  });
  await due.tick();
  assert.deepEqual(wakes[1], { delaySeconds: 1 });
  // A very long native backoff is capped below any sane queue TTL.
  const long = coordinator({
    invoke: async () => ({ code: 0, document: { version: 1, status: 'idle', retry_after_ms: 10_000_000 } }),
    wake: async options => { wakes.push(options); },
  });
  await long.tick();
  assert.deepEqual(wakes[2], { delaySeconds: 540 });
  const quiet = coordinator({
    invoke: async () => ({ code: 0, document: { version: 1, status: 'idle' } }),
    wake: () => { throw Error('an idle tick with no retry must not wake'); },
  });
  assert.equal((await quiet.tick()).document.status, 'idle');
});

// A reply or issue move the native tracker recorded in its durable ledger is a
// reason to run the bounded reporting pass, so a recorded receipt wakes the queue
// exactly as an admitted delegation does.
test('a recorded Linear delivery wakes the bounded pass', async () => {
  let wakes = 0;
  const adapter = coordinator({ invoke: async () => ({ code: 0, document: { version: 1, status: 'recorded' } }),
    wake: async () => { wakes += 1; } });
  const body = '{"type":"Comment"}';
  assert.equal((await adapter.fetch(post('/linear', body, { 'linear-signature': 'a'.repeat(64), 'linear-delivery': 'reply-1' }))).status, 200);
  assert.equal(wakes, 1);
});
