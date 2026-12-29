import { strict as assert } from 'node:assert';
import { execFile } from 'node:child_process';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { promisify } from 'node:util';
import test from 'node:test';
import { workerHooks, launchOnce, scopedAuth } from './worker.mjs';

const worker = 'https-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee';
const grant = 'a'.repeat(64);
const name = 'altitude-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee';
const identity = { name, persistent: false };
const token = 'e30.' + Buffer.from(JSON.stringify({ owner_id: 'team_fixture', project_id: 'prj_fixture', exp: 4102444800 })).toString('base64url') + '.fixture';
const url = 'https://coordinator.example/worker';
const options = { image: `example/worker@sha256:${'b'.repeat(64)}`, binary: '/usr/local/bin/altitude',
  timeout: 300_000, vcpus: 2, networkPolicy: { allow: ['coordinator.example'] }, env: { MODEL_API_BASE: 'https://coordinator.example/model' } };
const statusError = status => Object.assign(new Error('SDK request failed'), { response: { status } });
const execute = promisify(execFile);

test('lost launch receipt and repeated native claim cannot run the worker twice', async () => {
  const root = await mkdtemp(join(tmpdir(), 'altitude-worker-marker-'));
  try {
    const count = join(root, 'executions');
    const marker = join(root, 'launched');
    const script = launchOnce.replaceAll('/tmp/altitude-worker-launched', marker);
    let creates = 0, calls = 0, state;
    const sandbox = { ...identity, status: 'running', currentSession() { return this; }, async runCommand(command) {
      calls++;
      assert.equal(command.detached, true);
      assert.equal(command.env.ALTITUDE_WORKER_IMAGE, options.image);
      assert.equal(command.env.VERCEL_OIDC_TOKEN, undefined);
      // Execute the actual launch gate, substituting a harmless command for the
      // Linux worker binary and keeping the SDK itself offline.
      await execute(command.cmd, ['-ceu', script, 'test', '/bin/sh', '-ceu', 'printf "run\\n" >> "$1"', 'task', count]);
      if (calls === 1) throw Error('detached command response lost');
      return {};
    } };
    const api = {
      get: async input => { assert.equal(input.resume, false); if (!state) throw statusError(404); return state; },
      create: async input => { creates++; assert.equal(input.persistent, false); assert.deepEqual(input.ports, []); state = sandbox; return state; },
    };
    const hooks = workerHooks({ api, options });
    await assert.rejects(hooks.provision({ worker, grant, url }));
    await Promise.all([hooks.provision({ worker, grant, url }), hooks.provision({ worker, grant, url })]);
    assert.equal(creates, 1);
    assert.equal(await readFile(count, 'utf8'), 'run\n');
  } finally { await rm(root, { recursive: true, force: true }); }
});

test('release success requires observed stopped or absent VM; ambiguous state refuses', async () => {
  let status = 'running', stopCalls = 0, getFailure = 0;
  const api = { get: async ({ resume }) => {
    assert.equal(resume, false);
    if (getFailure) throw statusError(getFailure);
    return { ...identity, status, async stop() { stopCalls++; status = 'stopping'; } };
  }, create: async () => assert.fail('release must never create a sandbox') };
  const hooks = workerHooks({ api, options });
  await assert.rejects(hooks.deprovision(worker), /not yet verified/);
  assert.equal(stopCalls, 1);
  status = 'stopped';
  await hooks.deprovision(worker);
  assert.equal(stopCalls, 1);
  await assert.rejects(hooks.provision({ worker, grant, url }), /not running/);
  getFailure = 403;
  await assert.rejects(hooks.deprovision(worker));
  getFailure = 404;
  await hooks.deprovision(worker);
  assert.equal(stopCalls, 1);
});

test('named create conflict recovers only the same VM; coordinator secrets never pass through', async () => {
  let gets = 0, creates = 0, launches = 0;
  const api = { get: async input => {
    assert.equal(input.name, 'altitude-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee');
    if (++gets === 1) throw statusError(404);
    return { ...identity, status: 'running', currentSession() { return this; }, async runCommand(command) { launches++; assert.deepEqual(command.args.slice(-6), ['--master', url, '--token', grant, '--name', worker]); } };
  }, create: async () => { creates++; throw statusError(409); } };
  assert.throws(() => workerHooks({ api, options: { ...options, env: { DATABASE_URL: 'fixture' } } }), /credentials/);
  await workerHooks({ api, options }).provision({ worker, grant, url });
  assert.equal(creates, 1);
  assert.equal(launches, 1);
});

test('the token cannot select another project or team or authorize an expired grant', () => {
  const valid = { projectId: 'prj_fixture', teamId: 'team_fixture', token };
  assert.deepEqual(scopedAuth(valid), valid);
  for (const changes of [{ projectId:'prj_other' }, { teamId:'team_other' }, { platformProjectId:'prj_other' }, { token:'not-oidc' },
    { token:'e30.'+Buffer.from(JSON.stringify({ owner_id:'team_fixture', project_id:'prj_fixture', exp:1 })).toString('base64url')+'.fixture' }]) {
    assert.throws(() => scopedAuth({ ...valid, ...changes }));
  }
});

test('native serve once retries the exact named Vercel worker through its provision hook', { skip: !process.env.ALTITUDE_TEST_BINARY }, async () => {
  const { generateKeyPairSync } = await import('node:crypto');
  const { mkdir, writeFile, copyFile } = await import('node:fs/promises');
  const { fileURLToPath } = await import('node:url');
  const { nativeOnce } = await import('../coordinator.mjs');
  const { resolve } = await import('node:path');
  const root = await mkdtemp(join(tmpdir(), 'altitude-native-hook-'));
  try {
    const binary = resolve(process.env.ALTITUDE_TEST_BINARY);
    const { privateKey, publicKey } = generateKeyPairSync('ed25519');
    const owner = publicKey.export({ format: 'der', type: 'spki' }).subarray(-32).toString('hex');
    const cfg = join(root, 'serve.toml');
    const operatorDir = join(root, 'serve', 'operators', owner);
    const module = join(root, 'node_modules', '@vercel', 'sandbox');
    await mkdir(operatorDir, { recursive: true });
    await mkdir(module, { recursive: true });
    await writeFile(join(root, 'serve', 'identity.key'), privateKey.export({ format: 'der', type: 'pkcs8' }).subarray(-32).toString('base64') + '\n', { mode: 0o600 });
    await writeFile(join(operatorDir, 'config.toml'), '[defaults]\nagent = "pi"\n[[projects]]\nid = "demo"\nname = "demo"\n');
    const hook = join(root, 'worker.mjs');
    await copyFile(fileURLToPath(new URL('./worker.mjs', import.meta.url)), hook);
    const workerConfig = join(root, 'config.mjs');
    await writeFile(workerConfig, 'export default ' + JSON.stringify(options));
    // Only the provider API is replaced in this fixture: native claim, script
    // invocation, explicit SDK scope, marker and retry path are all real.
    await writeFile(join(module, 'package.json'), '{"type":"module","exports":"./index.mjs"}');
    await writeFile(join(module, 'index.mjs'), `
      import { readFile, writeFile, appendFile } from 'node:fs/promises';
      import { execFile } from 'node:child_process';
      import { promisify } from 'node:util';
      import { join } from 'node:path';
      const root = process.env.FIXTURE_ROOT;
      const state = join(root, 'sandbox-name');
      let currentName;
      const marker = join(root, 'provider-marker');
      const missing = () => Object.assign(new Error('missing'), { response: { status: 404 } });
      const verify = ({ projectId, teamId, token }) => {
        if (projectId !== 'prj_fixture' || teamId !== 'team_fixture' || token !== ${JSON.stringify(token)}) throw Error('unscoped');
      };
      const handle = { persistent: false, get name() { return currentName; }, status: 'running', currentSession() { return this; }, async runCommand(command) {
        await appendFile(join(root,'provider-commands'), 'call\\n');
        const script = command.args[1].replaceAll('/tmp/altitude-worker-launched', marker);
        await promisify(execFile)(command.cmd, ['-ceu', script, 'test', '/bin/sh', '-ceu', 'printf "run\\\\n" >> "$1"', 'task', join(root,'runs')]);
        return {};
      } };
      export const Sandbox = { async get(input) {
        verify(input);
        if (input.resume !== false) throw Error('resume');
        let current;
        try { current = await readFile(state, 'utf8'); } catch { throw missing(); }
        if (input.name !== current) throw Error('unexpected worker name');
        currentName=current;
        return handle;
      }, async create(input) {
        verify(input);
        if (input.persistent !== false) throw Error('persistent');
        await writeFile(state, input.name, { flag: 'wx' });
        currentName=input.name;
        return handle;
      } };
    `);
    const cmd = `${process.execPath} ${hook}`;
    await writeFile(cfg, `listen = "127.0.0.1:0"\n[store]\nkind = "sqlite"\n[workers]\nhttps_url = ${JSON.stringify(url)}\nprovision = ${JSON.stringify(cmd+' provision')}\ndeprovision = ${JSON.stringify(cmd+' deprovision')}\n`);
    const env = { PATH: process.env.PATH, HOME: root, XDG_CONFIG_HOME: join(root, 'settings'), XDG_DATA_HOME: join(root, 'data'),
      ALTITUDE_VERCEL_WORKER_CONFIG: workerConfig, ALTITUDE_VERCEL_PROJECT_ID: 'prj_fixture', ALTITUDE_VERCEL_TEAM_ID: 'team_fixture',
      VERCEL_OIDC_TOKEN: token, FIXTURE_ROOT: root };
    await execute(binary, ['serve','--config',cfg,'--data-dir',root,'task','create','--operator',owner,'--project','demo','--intent','Inspect demo.','--delivery-id','provider-fixture'], { env });
    const invoke = nativeOnce({ binary, config: cfg, dataDir: root, env });
    const tick = () => invoke({ version: 1, request: { type: 'tick' } });
    const first = await tick();
    assert.equal(first.document.status, 'dispatched');
    const second = await tick();
    assert.equal(second.document.status, 'dispatched');
    assert.equal(second.document.task_id, first.document.task_id);
    assert.match(await readFile(join(root,'sandbox-name'), 'utf8'), /^altitude-[a-f0-9-]{36}$/);
    assert.equal(await readFile(join(root,'provider-commands'), 'utf8'), 'call\ncall\n');
    assert.equal(await readFile(join(root,'runs'), 'utf8'), 'run\n');
  } finally { await rm(root, { recursive: true, force: true }); }
});

test('pinned Vercel SDK never resumes a stopped session after a launch race', { skip: !process.env.ALTITUDE_TEST_VERCEL_SDK }, async () => {
  const { Sandbox } = await import(process.env.ALTITUDE_TEST_VERCEL_SDK);
  const credentials = { teamId: 'team_fixture', projectId: 'prj_fixture', token: 'offline-transport-fixture' };
  let created = false, status = 'running', commands = 0, stops = 0, resumes = 0;
  let stopRace = false;
  const sessionId = 'sbx_session';
  const session = () => ({ id: sessionId, memory: 4096, vcpus: 2, region: 'fra1', timeout: 300000,
    status, requestedAt: 1, createdAt: 1, updatedAt: 1, cwd: '/vercel/sandbox' });
  const sandbox = () => ({ name, persistent: false, createdAt: 1, updatedAt: 1, currentSessionId: sessionId, status });
  const snapshot = () => ({ sandbox: sandbox(), session: session(), routes: [] });
  const fail = (status, code) => Response.json({ error: { code, message: code } }, { status });
  const fetch = async (input, init) => {
    const target = new URL(input);
    assert.equal(target.hostname, 'vercel.com');
    assert.equal(target.searchParams.get('teamId'), credentials.teamId);
    assert.equal(init.headers.Authorization, 'Bearer offline-transport-fixture');
    if (target.pathname === '/api/v3/sandboxes' && init.method === 'POST') {
      assert.equal(created, false);
      const body = JSON.parse(init.body);
      assert.equal(body.projectId, credentials.projectId);
      assert.equal(body.persistent, false);
      assert.equal(body.name, name);
      assert.equal(body.image, options.image);
      created = true; return Response.json(snapshot());
    }
    if (target.pathname === '/api/v2/sandboxes/' + name) {
      assert.equal(target.searchParams.get('projectId'), credentials.projectId);
      if (target.searchParams.get('resume') !== 'false') {
        resumes++; throw Error('unexpected resume');
      }
      return created ? Response.json(snapshot()) : fail(404, 'not_found');
    }
    if (target.pathname === '/api/v2/sandboxes/sessions/' + sessionId + '/cmd') {
      commands++;
      if (stopRace) { status = 'stopped'; return fail(409, 'sandbox_stopped'); }
      const body = JSON.parse(init.body);
      assert.equal(body.command, '/bin/sh');
      assert.equal(body.env.VERCEL_OIDC_TOKEN, undefined);
      return Response.json({ command: { id: 'command_fixture', name: body.command, args: body.args,
        cwd: '/vercel/sandbox', sessionId, exitCode: null, startedAt: 1 } });
    }
    if (target.pathname === '/api/v2/sandboxes/sessions/' + sessionId + '/stop') {
      stops++; status = 'stopped';
      return Response.json({ sandbox: sandbox(), session: session() });
    }
    assert.fail('Unexpected SDK request ' + target.pathname);
  };
  const hooks = workerHooks({ options, api: {
    create: input => Sandbox.create({ ...input, ...credentials, fetch }),
    get: input => Sandbox.get({ ...input, ...credentials, fetch }),
  } });
  await hooks.provision({ worker, grant, url });
  stopRace = true;
  await assert.rejects(hooks.provision({ worker, grant, url }));
  assert.equal(commands, 2);
  assert.equal(resumes, 0);
  await hooks.deprovision(worker);
  assert.equal(stops, 0);
  // A separately running exact named worker is stopped and then looked up.
  status = 'running';
  await hooks.deprovision(worker);
  assert.equal(stops, 1);
});
