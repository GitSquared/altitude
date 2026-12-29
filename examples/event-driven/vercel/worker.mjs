import { pathToFileURL, fileURLToPath } from 'node:url';
import { realpathSync } from 'node:fs';

// One disposable Sandbox per native worker name. A retry may find an existing
// VM, but must never spawn a second native worker process in it.
const NAME = /^https-[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/;
const GRANT = /^[a-f0-9]{64}$/;
const STOPPED = new Set(['stopped']);
const absent = error => error?.response?.status === 404;
const conflict = error => error?.response?.status === 409;

// Atomic marker is outside the task's isolated filesystem. Never remove the
// marker on error: a detached launch can succeed even if its receipt is lost.
export const launchOnce = `umask 077
if mkdir /tmp/altitude-worker-launched 2>/dev/null; then
  exec "$@"
fi
if test -d /tmp/altitude-worker-launched; then exit 0; fi
exit 1`;

function named(worker) {
  if (!NAME.test(worker ?? '')) throw new Error('Invalid native worker name');
  return `altitude-${worker.slice(6)}`;
}

function endpoint(value) {
  let parsed;
  try { parsed = new URL(value); } catch { throw new Error('Invalid worker endpoint'); }
  if (parsed.protocol !== 'https:' || parsed.username || parsed.password || parsed.search || parsed.hash) {
    throw new Error('Expected an HTTPS worker endpoint');
  }
  return value;
}

async function lookup(api, name) {
  try {
    const sandbox = await api.get({ name, resume: false });
    if (sandbox.name !== name || sandbox.persistent !== false) {
      throw new Error('Named sandbox does not match the disposable worker');
    }
    return sandbox;
  }
  catch (error) { if (absent(error)) return null; throw error; }
}

export function workerHooks({ api, options }) {
  if (!options || typeof options.image !== 'string' || !/@sha256:[a-f0-9]{64}$/.test(options.image) ||
      typeof options.binary !== 'string' || !options.binary.startsWith('/') ||
      !options.networkPolicy || options.networkPolicy === 'allow-all' ||
      !Number.isSafeInteger(options.timeout) || options.timeout <= 0 || !Number.isSafeInteger(options.vcpus) || options.vcpus <= 0) {
    throw new Error('Specify pinned worker image, binary, bounded resources and an explicit network policy');
  }
  const { image, binary, networkPolicy, timeout, vcpus, env = {}, region } = options;
  // Never inherit the coordinator's environment into a worker. Explicit values
  // are the deployer's policy; use sandbox egress transforms for brokered credentials.
  for (const key of Object.keys(env)) {
    if (/^(DATABASE_URL$|ALTITUDE_WORKER_|ALTITUDE_MASTER_TICKET$|VERCEL_(OIDC_TOKEN|TOKEN)$|BLOB_READ_WRITE_TOKEN$)/.test(key)) {
      throw new Error('Coordinator/transport credentials do not belong in worker environment');
    }
  }

  async function provision({ worker, grant, url }) {
    const name = named(worker);
    if (!GRANT.test(grant ?? '')) throw new Error('Invalid native worker grant');
    const master = endpoint(url);
    let sandbox = await lookup(api, name);
    if (!sandbox) {
      try {
        sandbox = await api.create({ name, persistent: false, image, region, timeout,
          resources: { vcpus }, ports: [], networkPolicy });
      } catch (error) {
        // A named create conflict might be the same native claim retried. Never
        // choose another name or unconditionally retry an uncertain create.
        if (!conflict(error)) throw error;
        sandbox = await lookup(api, name);
        if (!sandbox) throw new Error('Named sandbox conflict could not be reconciled');
      }
    }
    if (sandbox.name !== name || sandbox.persistent !== false) throw new Error('Named sandbox does not match the disposable worker');
    if (sandbox.status !== 'running') throw new Error('Named worker is not running; reconcile before retrying');
    // Sandbox.runCommand can auto-resume on a stop race; bind the exact session.
    const result = await sandbox.currentSession().runCommand({ cmd: '/bin/sh',
      args: ['-ceu', launchOnce, 'altitude-worker', binary, 'serve', 'worker', '--master', master,
        '--token', grant, '--name', worker], detached: true, env: { ...env, ALTITUDE_WORKER_IMAGE: image } });
    if (result?.exitCode != null && result.exitCode !== 0) throw new Error('Native worker launch refused');
  }

  async function deprovision(worker) {
    const name = named(worker);
    const sandbox = await lookup(api, name);
    if (!sandbox || STOPPED.has(sandbox.status)) return;
    await sandbox.stop();
    // `stop()` acknowledgement alone is not the native release obligation.
    // Re-read the exact name without resuming. Uncertain stops remain pending.
    const verified = await lookup(api, name);
    if (verified && !STOPPED.has(verified.status)) throw new Error('Worker stop is not yet verified');
  }

  return { provision, deprovision };
}

// The SDK derives its request team from JWT claims even when teamId is explicit.
export function scopedAuth({ projectId, teamId, token, platformProjectId }) {
  if (!/^prj_[A-Za-z0-9]+$/.test(projectId ?? '') || !/^team_[A-Za-z0-9]+$/.test(teamId ?? '') ||
      (platformProjectId && platformProjectId !== projectId)) {
    throw new Error('Explicit Vercel project and team are required');
  }
  let claims;
  try {
    if (!/^[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+$/.test(token ?? '')) throw new Error();
    claims = JSON.parse(Buffer.from(token.split('.')[1], 'base64url'));
  } catch { throw new Error('Vercel OIDC token required'); }
  if (claims.owner_id !== teamId || claims.project_id !== projectId ||
      !Number.isFinite(claims.exp) || claims.exp <= Date.now() / 1000) {
    throw new Error('Vercel OIDC scope or expiry mismatch');
  }
  // This is a local scope constraint, not JWT signature verification. Vercel verifies the token.
  return { projectId, teamId, token };
}

async function cli() {
  const [action] = process.argv.slice(2);
  const { ALTITUDE_VERCEL_WORKER_CONFIG: config, ALTITUDE_VERCEL_PROJECT_ID: projectId,
    ALTITUDE_VERCEL_TEAM_ID: teamId, VERCEL_OIDC_TOKEN: token,
    ALTITUDE_WORKER_NAME: worker, ALTITUDE_WORKER_TOKEN: grant, ALTITUDE_MASTER_TICKET: url } = process.env;
  if (!config) throw new Error('Worker configuration required');
  const auth = scopedAuth({ projectId, teamId, token, platformProjectId: process.env.VERCEL_PROJECT_ID });
  const { default: options } = await import(pathToFileURL(config).href);
  const { Sandbox } = await import('@vercel/sandbox');
  const hooks = workerHooks({ options, api: {
    get: input => Sandbox.get({ ...input, ...auth }),
    create: input => Sandbox.create({ ...input, ...auth }),
  } });
  if (action === 'provision') await hooks.provision({ worker, grant, url });
  else if (action === 'deprovision') await hooks.deprovision(worker);
  else throw new Error('Expected provision or deprovision');
}

if (process.argv[1] && realpathSync(process.argv[1]) === realpathSync(fileURLToPath(import.meta.url))) {
  // Provider SDK errors can include credentials. Let native state retain the
  // unresolved obligation without returning the raw request to an operator.
  cli().catch(() => { console.error('Vercel worker hook failed; inspect the exact named sandbox.'); process.exitCode = 1; });
}
