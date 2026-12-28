import { strict as assert } from 'node:assert';
import { createHash, randomBytes } from 'node:crypto';
import { request } from 'node:http';
import test from 'node:test';
import { createBlobBridge } from './blob.mjs';

const key = 'task-task_alpha-beta-gamma-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee';
const scope = { storeId: 'store_fixture1234', oidcToken: 'offline-fixture', prefix: 'altitude/test' };
const digest = data => createHash('sha256').update(data).digest('hex');

function wire(lease, method, bytes, override = {}) {
  const { endpoint, bucket, prefix } = lease.settings;
  const target = new URL(endpoint + '/' + bucket + '/' + prefix + '/' + key);
  const headers = { 'x-amz-security-token': lease.env.AWS_SESSION_TOKEN, ...override };
  if (bytes) {
    headers['content-type'] = 'application/octet-stream';
    headers['content-length'] = String(bytes.length);
    headers['x-amz-content-sha256'] = digest(bytes);
  }
  return new Promise((resolve, reject) => {
    const req = request(target, { method, headers }, res => {
      const chunks = [];
      res.on('data', chunk => chunks.push(chunk));
      res.on('end', () => resolve({ status: res.statusCode, data: Buffer.concat(chunks) }));
      res.on('error', reject);
    });
    req.on('error', reject);
    req.end(bytes);
  });
}

test('private Blob checkpoints survive a cold bridge restart without trusting a lost upload receipt', async () => {
  const objects = new Map();
  let puts = 0, deletes = 0, reads = 0;
  let loseReceipt = true;
  const check = (path, auth) => {
    assert.equal(path, scope.prefix + '/' + key);
    assert.equal(auth.oidcToken, scope.oidcToken);
    assert.equal(auth.storeId, scope.storeId);
    assert.notEqual(auth.access, 'public');
  };
  const sdk = {
    async put(path, bytes, auth) {
      check(path, auth); puts++;
      assert.equal(auth.access, 'private');
      assert.equal(auth.addRandomSuffix, false);
      assert.equal(auth.allowOverwrite, false);
      if (objects.has(path)) throw Error('already exists');
      objects.set(path, Buffer.from(bytes));
      if (loseReceipt) { loseReceipt = false; throw Error('receipt lost'); }
      return { pathname: path };
    },
    async get(path, auth) {
      check(path, auth); reads++;
      assert.equal(auth.access, 'private');
      assert.equal(auth.useCache, false);
      const data = objects.get(path);
      if (!data) return null;
      return { statusCode: 200, blob: { pathname: path, size: data.length },
        headers: new Headers({ 'content-length': String(data.length) }),
        stream: new Blob([data]).stream() };
    },
    async del(path, auth) { check(path, auth); deletes++; objects.delete(path); },
  };

  let bridge = await createBlobBridge(sdk, { port: 0 });
  try {
    let lease = bridge.issue(scope);
    const endpoint = lease.settings.endpoint;
    const port = Number(new URL(endpoint).port);
    // Above 10 MB but below the native 16 MiB expansion limit.
    const bytes = randomBytes(12 * 1024 * 1024);
    assert.equal((await wire(lease,'PUT',bytes)).status,200);
    assert.equal(puts,1);
    assert.equal(reads,1);
    assert.equal((await wire(lease,'PUT',bytes)).status,200);
    assert.equal((await wire(lease,'PUT',Buffer.alloc(bytes.length))).status,409);
    assert.equal(digest(objects.get(scope.prefix + '/' + key)), digest(bytes));

    const old = lease;
    lease.dispose();
    assert.equal((await wire(old,'GET')).status,403);
    await bridge.close();
    bridge = await createBlobBridge(sdk, { port });
    lease = bridge.issue(scope);
    assert.deepEqual(lease.settings, old.settings);
    assert.notEqual(lease.env.AWS_SESSION_TOKEN, old.env.AWS_SESSION_TOKEN);
    assert.equal((await wire(old,'GET')).status,403);
    assert.equal(digest((await wire(lease,'GET')).data),digest(bytes));
    assert.equal((await wire(lease,'DELETE')).status,204);
    assert.equal(deletes,1);
    assert.equal((await wire(lease,'GET')).status,404);
    lease.dispose();
  } finally { await bridge.close(); }
});
