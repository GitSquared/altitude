import { strict as assert } from 'node:assert';
import { generateKeyPairSync, sign } from 'node:crypto';
import { mkdtemp, readdir, rm } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { tmpdir } from 'node:os';
import test from 'node:test';
import { coldInvocation } from './invocation.mjs';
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
