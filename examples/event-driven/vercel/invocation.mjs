import { mkdtemp, mkdir, writeFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join, isAbsolute } from 'node:path';
import { fileURLToPath } from 'node:url';
import { nativeOnce } from '../coordinator.mjs';
import { scopedAuth } from './worker.mjs';

const HOOK = fileURLToPath(new URL('./worker.mjs', import.meta.url));
const quote = value => JSON.stringify(value);
const shellQuote = value => "'" + value.replaceAll("'", "'\\''") + "'";
const key = /^[a-f0-9]{64}$/;
function https(value) {
  const url = new URL(value);
  if (url.protocol !== 'https:' || url.username || url.password || url.search || url.hash)
    throw Error('Expected an HTTPS worker endpoint');
  return value;
}
const envName = /^[A-Za-z_][A-Za-z0-9_]*$/;
// The [linear] section names the secret environment variables; the values stay in
// the coordinator's environment and never reach the TOML, a log or a worker.
function linearSection(linear) {
  if (linear === undefined) return '';
  if (!linear || typeof linear !== 'object' || Array.isArray(linear)) throw Error('Linear configuration must be an object');
  const { clientId, publicUrl, clientSecretEnv = 'ALTITUDE_LINEAR_CLIENT_SECRET', webhookSecretEnv = 'ALTITUDE_LINEAR_WEBHOOK_SECRET' } = linear;
  if (typeof clientId !== 'string' || !clientId.trim()) throw Error('Linear clientId required');
  https(publicUrl);
  if (!envName.test(clientSecretEnv) || !envName.test(webhookSecretEnv))
    throw Error('Linear secret environment variable names required');
  if ('clientSecret' in linear || 'webhookSecret' in linear)
    throw Error('Linear secrets belong in the coordinator environment, not serve.toml');
  return `[linear]
client_id = ${quote(clientId)}
public_url = ${quote(publicUrl)}
client_secret_env = ${quote(clientSecretEnv)}
webhook_secret_env = ${quote(webhookSecretEnv)}

`;
}

export function serveToml({ workerUrl, maxWorkers, checkpoint, linear, enqueue }) {
  const hook = shellQuote(process.execPath) + ' ' + shellQuote(HOOK);
  // Async provisioning opts out of the inline provision wait: the coordinator runs
  // this deployer hook instead, and a deployment consumer runs `provision` later.
  const enqueueLine = enqueue === undefined
    ? ''
    : `enqueue = ${quote(enqueue)}\nenqueue_timeout_secs = 30\n`;
  return `listen = "127.0.0.1:0"
[store]
kind = "postgres"
url_env = "DATABASE_URL"
[workers]
https_url = ${quote(https(workerUrl))}
provision = ${quote(hook + ' provision')}
deprovision = ${quote(hook + ' deprovision')}
max = ${maxWorkers}
provision_timeout_secs = 120
deprovision_timeout_secs = 120
${enqueueLine}[checkpoints]
endpoint = ${quote(checkpoint.endpoint)}
bucket = ${quote(checkpoint.bucket)}
region = ${quote(checkpoint.region)}
prefix = ${quote(checkpoint.prefix)}
path_style = true
${linearSection(linear)}`;
}

// Restore stable native identity and enrolled operator config, not task state.
// The deployment owns Postgres, private Blob and the coordinator's credentials.
export function coldInvocation({
  binary, workerUrl, workerConfig, projectId, teamId, databaseUrl,
  identity, workerSecret, operators, bridge, storeId, prefix, getOidcToken,
  maxWorkers = 2, coordinatorEnv = {}, temporaryRoot = tmpdir(), linear, enqueue,
} = {}) {
  const seed = Buffer.from(identity ?? '', 'base64');
  if (seed.length !== 32 || seed.toString('base64') !== identity || !key.test(workerSecret ?? ''))
    throw Error('Stable coordinator identity and worker secret required');
  let databaseProtocol;
  try { databaseProtocol = new URL(databaseUrl).protocol; } catch {}
  if (!isAbsolute(binary ?? '') || !isAbsolute(workerConfig ?? '') || !isAbsolute(temporaryRoot) ||
      !Number.isSafeInteger(maxWorkers) || maxWorkers < 1 ||
      !['postgres:', 'postgresql:'].includes(databaseProtocol))
    throw Error('Pinned binary, worker configuration and external Postgres required');
  https(workerUrl);
  const enrolled = Object.entries(operators ?? {});
  if (!enrolled.length || enrolled.some(([id, toml]) => !key.test(id) || typeof toml !== 'string' || !toml.trim()))
    throw Error('Enrolled native operator configurations required');
  if (!bridge || typeof getOidcToken !== 'function') throw Error('Private Blob bridge and OIDC required');
  if (linear !== undefined) linearSection(linear);

  return async input => {
    const token = await getOidcToken();
    scopedAuth({ projectId, teamId, token, platformProjectId: coordinatorEnv.VERCEL_PROJECT_ID });
    const lease = bridge.issue({ storeId, prefix, oidcToken: token });
    let root;
    try {
      root = await mkdtemp(join(temporaryRoot, 'altitude-coordinator-'));
      const data = join(root, 'data'), home = join(root, 'home');
      const serve = join(data, 'serve'), config = join(root, 'serve.toml');
      await mkdir(serve, { recursive: true, mode: 0o700 });
      await mkdir(home, { mode: 0o700 });
      const privateFile = (file, value) => writeFile(file, value, { mode: 0o600, flag: 'wx' });
      await privateFile(config, serveToml({ workerUrl, maxWorkers, checkpoint: lease.settings, linear, enqueue }));
      await privateFile(join(serve, 'identity.key'), identity + '\n');
      await privateFile(join(serve, 'workers.secret'), workerSecret + '\n');
      for (const [id, toml] of enrolled) {
        const directory = join(serve, 'operators', id);
        await mkdir(directory, { recursive: true, mode: 0o700 });
        await privateFile(join(directory, 'config.toml'), toml);
      }
      const env = {
        PATH: '/usr/local/bin:/usr/bin:/bin', ...coordinatorEnv, ...lease.env,
        HOME: home, TMPDIR: root, ALTITUDE_CONFIG_DIR: home, ALTITUDE_CACHE_DIR: join(root, 'cache'),
        DATABASE_URL: databaseUrl, VERCEL_OIDC_TOKEN: token, ALTITUDE_VERCEL_PROJECT_ID: projectId,
        ALTITUDE_VERCEL_TEAM_ID: teamId, ALTITUDE_VERCEL_WORKER_CONFIG: workerConfig,
      };
      return await nativeOnce({ binary, config, dataDir: data, cwd: root, env, timeoutMs: 260_000 })(input);
    } finally {
      lease.dispose();
      if (root) await rm(root, { recursive: true, force: true });
    }
  };
}
