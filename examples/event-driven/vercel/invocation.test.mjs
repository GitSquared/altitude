import { strict as assert } from 'node:assert';
import { generateKeyPairSync, sign } from 'node:crypto';
import { chmod, mkdtemp, readdir, readFile, rm, writeFile } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { tmpdir } from 'node:os';
import test from 'node:test';
import { coldInvocation, serveToml } from './invocation.mjs';
import { createBlobBridge } from './blob.mjs';
import { coordinator } from '../coordinator.mjs';

const keypair = () => {
  const { privateKey, publicKey } = generateKeyPairSync('ed25519');
  return {
    privateKey,
    seed: privateKey.export({ format: 'der', type: 'pkcs8' }).subarray(-32).toString('base64'),
    id: publicKey.export({ format: 'der', type: 'spki' }).subarray(-32).toString('hex'),
  };
};
const field = value => {
  const bytes = Buffer.from(value), length = Buffer.alloc(8);
  length.writeBigUInt64LE(BigInt(bytes.length));
  return Buffer.concat([length, bytes]);
};
function proof(operator, audience, project) {
  const payload = { action: 'submit', project, intent: 'Check the README.', delivery_id: 'cold:test' };
  const expires_at = Math.floor(Date.now()/1000) + 25;
  const bytes = Buffer.concat([Buffer.from(`altitude-https-operator:v2\nsubmit\n${audience}\n${operator.id}\n${expires_at}`),
    field(project), field(payload.intent), Buffer.from([0]), field(payload.delivery_id)]);
  return { audience, operator: operator.id, expires_at, payload, signature: Array.from(sign(null, bytes, operator.privateKey)) };
}
const invokeSubmit = value => new Request('https://coordinator.example/operator/submit',
  {method:'POST', body:JSON.stringify(value)});

test('the recipe wires [linear] from deployer-provided secret environment names', () => {
  const base = {
    workerUrl: 'https://coordinator.example/worker', maxWorkers: 2,
    checkpoint: { endpoint: 'https://blob.example', bucket: 'b', region: 'r', prefix: 'p' },
  };
  const wired = serveToml({ ...base, linear: {
    clientId: 'client-1', publicUrl: 'https://coordinator.example',
    clientSecretEnv: 'LINEAR_CLIENT_SECRET', webhookSecretEnv: 'LINEAR_WEBHOOK_SECRET',
  } });
  assert.match(wired, /\[linear\]/);
  assert.match(wired, /client_id = "client-1"/);
  assert.match(wired, /public_url = "https:\/\/coordinator\.example"/);
  assert.match(wired, /client_secret_env = "LINEAR_CLIENT_SECRET"/);
  assert.match(wired, /webhook_secret_env = "LINEAR_WEBHOOK_SECRET"/);
  // No secret value is ever written into the file the deployment owns.
  assert.doesNotMatch(wired, /secret\s*=\s*"(?![A-Z_]+_SECRET")/);
  // A deployment that has not enabled Linear emits no section at all.
  assert.doesNotMatch(serveToml(base), /\[linear\]/);
});

test('async provisioning is opt-in and only then emits an enqueue hook', () => {
  const base = {
    workerUrl: 'https://coordinator.example/worker', maxWorkers: 2,
    checkpoint: { endpoint: 'https://blob.example', bucket: 'b', region: 'r', prefix: 'p' },
  };
  assert.doesNotMatch(serveToml(base), /enqueue/);
  const async = serveToml({ ...base, enqueue: 'node /app/vercel/enqueue.mjs' });
  assert.match(async, /^enqueue = "node \/app\/vercel\/enqueue\.mjs"$/m);
  assert.match(async, /^enqueue_timeout_secs = 30$/m);
  // The synchronous provision hook stays configured: the consumer runs it later.
  assert.match(async, /provision = /);
});

test('the recipe emits the bounded credential hook without inline tokens', () => {
  const base = {
    workerUrl: 'https://coordinator.example/worker', maxWorkers: 1,
    checkpoint: { endpoint: 'https://blob.example', bucket: 'b', region: 'r', prefix: 'p' },
  };
  assert.doesNotMatch(serveToml(base), /\[credentials\]/);
  const wired = serveToml({ ...base, credentials: { renew: 'node /app/renew.mjs' } });
  assert.match(wired, /\[credentials\]/);
  assert.match(wired, /^renew = "node \/app\/renew\.mjs"$/m);
  assert.match(wired, /^renew_timeout_secs = 60$/m);
  assert.match(wired, /^pass_timeout_secs = 90$/m);
  assert.throws(() => serveToml({ ...base, credentials: { renew: '' } }), /hook command/);
  assert.throws(() => serveToml({ ...base, credentials: { renew: 'true', renewTimeoutSecs: 0 } }), /timeout/);
  assert.throws(() => serveToml({ ...base, credentials: { renew: 'true', passTimeoutSecs: 0 } }), /pass timeout/);
});

test('the recipe refuses an inline Linear secret or a bad public URL', () => {
  const base = {
    workerUrl: 'https://coordinator.example/worker', maxWorkers: 1,
    checkpoint: { endpoint: 'https://blob.example', bucket: 'b', region: 'r', prefix: 'p' },
  };
  assert.throws(
    () => serveToml({ ...base, linear: { clientId: 'c', publicUrl: 'https://c.example', clientSecret: 'shh' } }),
    /environment/,
  );
  assert.throws(
    () => serveToml({ ...base, linear: { clientId: 'c', publicUrl: 'http://c.example' } }),
    /HTTPS/,
  );
  assert.throws(
    () => serveToml({ ...base, linear: { clientId: '', publicUrl: 'https://c.example' } }),
    /clientId/,
  );
  assert.throws(
    () => serveToml({ ...base, linear: { clientId: 'c', publicUrl: 'https://c.example', clientSecretEnv: 'not valid' } }),
    /environment variable/,
  );
});

test('credentialSeeds validates real operator ids and materializes the private seed in a cold invocation', async () => {
  const root = await mkdtemp(join(tmpdir(), 'altitude-cold-seed-'));
  const bridge = await createBlobBridge({}, { port: 0 });
  const owner = keypair(), operator = keypair();
  const token = 'e30.' + Buffer.from(JSON.stringify({owner_id:'team_fixture',project_id:'prj_fixture',exp:4102444800})).toString('base64url') + '.fixture';
  const probe = join(root, 'probe.txt');
  const binary = join(root, 'fake-altitude');
  const script = `#!/bin/sh
data=""
previous=""
for argument in "$@"; do
  if [ "$previous" = "--data-dir" ]; then data="$argument"; fi
  previous="$argument"
done
target="$data/serve/operators/${operator.id}/agents/claude/profile/.credentials.json"
{
  printf 'mode=%s\n' "$(stat -c '%a' "$target")"
  cat "$target"
} > "${probe}"
printf '%s\n' '{"version":1,"status":"idle"}'
`;
  await writeFile(binary, script, { mode: 0o755 });
  await chmod(binary, 0o755);
  const base = {
    binary, workerConfig: join(root, 'worker-config.mjs'), workerUrl: 'https://coordinator.example/worker',
    projectId: 'prj_fixture', teamId: 'team_fixture',
    databaseUrl: 'postgresql://fixture:fixture@127.0.0.1:1/fixture?sslmode=invalid-fixture',
    identity: owner.seed, workerSecret: 'a'.repeat(64),
    operators: { [operator.id]: '[defaults]\nagent = "pi"\n[[projects]]\nid = "demo"\nname = "demo"\n' },
    bridge, storeId: 'store_fixture1234', prefix: 'altitude/test',
    getOidcToken: async () => token, temporaryRoot: root,
    coordinatorEnv: { PROBE_OUT: probe },
  };
  try {
    assert.throws(
      () => coldInvocation({ ...base, credentialSeeds: { [owner.id]: { 'agents/claude': { '.credentials.json': '{}' } } } }),
      /unenrolled operator/,
    );
    assert.throws(
      () => coldInvocation({ ...base, credentialSeeds: { [operator.id]: { '../claude': { '.credentials.json': '{}' } } } }),
      /Invalid credential seed profile/,
    );
    const seed = '{"claudeAiOauth":{"refreshToken":"fixture-seed"}}';
    const invocation = coldInvocation({
      ...base,
      credentialSeeds: { [operator.id]: { 'agents/claude': { '.credentials.json': seed } } },
    });
    const result = await invocation({ version: 1, request: { type: 'tick' } });
    assert.equal(result.code, 0);
    assert.equal(result.document.status, 'idle');
    const recorded = await readFile(probe, 'utf8');
    assert.match(recorded, /^mode=600$/m);
    assert.match(recorded, /fixture-seed/);
    // The temporary invocation root and its seeded profile are removed.
    const leftovers = await readdir(root);
    assert.ok(!leftovers.some(name => name.startsWith('altitude-coordinator-')));
  } finally { await bridge.close(); await rm(root, { recursive: true, force: true }); }
});

test('native authentication and enrolled project survive independent cold coordinator invocations', {skip:!process.env.ALTITUDE_TEST_BINARY}, async () => {
  const root = await mkdtemp(join(tmpdir(), 'altitude-cold-test-'));
  const bridge = await createBlobBridge({}, {port:0});
  const owner = keypair(), operator = keypair(), other = keypair();
  const token = 'e30.' + Buffer.from(JSON.stringify({owner_id:'team_fixture',project_id:'prj_fixture',exp:4102444800})).toString('base64url') + '.fixture';
  const options = {
    binary:resolve(process.env.ALTITUDE_TEST_BINARY), workerConfig:join(root,'worker-config.mjs'), workerUrl:'https://coordinator.example/worker',
    projectId:'prj_fixture',teamId:'team_fixture',databaseUrl:'postgresql://fixture:fixture@127.0.0.1:1/fixture?sslmode=invalid-fixture',
    identity:owner.seed,workerSecret:'a'.repeat(64),operators:{[operator.id]:'[defaults]\nagent = "pi"\n[[projects]]\nid = "demo"\nname = "demo"\n'},
    bridge,storeId:'store_fixture1234',prefix:'altitude/test',getOidcToken:async()=>token,temporaryRoot:root,
  };
  try {
    assert.throws(()=>coldInvocation({...options,identity:''}), /Stable/);
    assert.throws(()=>coldInvocation({...options,databaseUrl:'file:///tmp/store.db'}), /Postgres/);
    for(let i=0;i<2;i++){
      const adapter=coordinator({invoke:coldInvocation(options), wake:()=>assert.fail('no task admitted')});
      const wrongAudience=await adapter.fetch(invokeSubmit(proof(operator,other.id,'demo')));
      assert.equal(wrongAudience.status,403);
      assert.equal((await wrongAudience.json()).reason,'invalid_proof');
      const forbidden=await adapter.fetch(invokeSubmit(proof(other,owner.id,'demo')));
      assert.equal(forbidden.status,403);
      assert.equal((await forbidden.json()).reason,'forbidden');
      const unknownProject=await adapter.fetch(invokeSubmit(proof(operator,owner.id,'wrong')));
      assert.equal((await unknownProject.json()).reason,'forbidden');
      // Correct identity and enrollment reach the deliberately unavailable external
      // Postgres. Never silently fall back to a fresh local SQLite store.
      const admitted=await adapter.fetch(invokeSubmit(proof(operator,owner.id,'demo')));
      assert.equal(admitted.status,503);
      assert.equal((await admitted.json()).status,'unavailable');
      assert.deepEqual(await readdir(root),[]);
    }
  } finally { await bridge.close(); await rm(root,{recursive:true,force:true}); }
});
