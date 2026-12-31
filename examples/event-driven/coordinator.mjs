import { spawn } from 'node:child_process';

const CONTROL = 4096;
const OPERATOR = 256 * 1024;
const LINEAR = 1024 * 1024;
const WORKER = 3_560_792;
const OUTPUT = 4 * 1024 * 1024;
const operators = new Map([
  ['/operator/status', ['operator_status', 'task_status', CONTROL]],
  ['/operator/list', ['operator_list', 'task_list', CONTROL]],
  ['/operator/task', ['operator_task', 'task_status', CONTROL]],
  ['/operator/threads', ['operator_threads', 'thread_list', CONTROL]],
  ['/operator/submit', ['operator_submit', 'task_submitted', OPERATOR]],
  ['/operator/reply', ['operator_reply', 'task_replied', OPERATOR]],
  ['/operator/accept', ['operator_accept', 'task_accepted', OPERATOR]],
  ['/operator/takeover', ['operator_takeover', ['task_takeover', 'takeover_committed'], OPERATOR]],
  ['/operator/takeover_confirm', ['operator_takeover_confirm', 'takeover_committed', OPERATOR]],
]);
const workerReceipts = new Set([
  'worker_challenge', 'worker_admitted', 'worker_turn_started', 'worker_turn_declined',
  'worker_recorded', 'worker_turn_current', 'worker_probe', 'worker_probe_idle',
  'worker_probe_recorded', 'worker_checkpoint', 'worker_transfer',
  'worker_profile', 'worker_profile_absent',
]);
const wakeReceipts = new Set([
  'task_submitted', 'task_replied', 'task_accepted', 'admitted', 'duplicate', 'recorded',
  'worker_recorded', 'worker_turn_declined', 'worker_probe_recorded',
]);
const continueTicks = new Set(['queued', 'settled', 'rested', 'paused', 'completed', 'failed']);
// The longest delay the adapter will ask a queue to hold. A deployment whose wake
// retains messages for less than this must lower it; the Vercel adapter clamps again
// to its own TTL. A finite `retry_after_ms`, including 0 for due-now, is a reason to
// come back, so it is never dropped.
const MAX_RETRY_SECONDS = 540;
const envelope = request => ({ version: 1, request });
const response = (status, document) => Response.json(document, {
  status, headers: { 'cache-control': 'no-store' },
});
const unavailable = () => response(503, { version: 1, status: 'unavailable' });
const refused = (status = 400) => response(status, { version: 1, status: 'input_refused' });

async function bytes(request, maximum) {
  if (!request.body) throw new RangeError('missing body');
  const reader = request.body.getReader();
  let length = 0;
  const parts = [];
  try {
    while (true) {
      const { value, done } = await reader.read();
      if (done) break;
      length += value.byteLength;
      if (length > maximum) {
        await reader.cancel();
        throw new RangeError('oversized body');
      }
      parts.push(Buffer.from(value));
    }
  } finally {
    reader.releaseLock();
  }
  return Buffer.concat(parts, length);
}

async function object(request, maximum) {
  const value = JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(await bytes(request, maximum)));
  if (!value || typeof value !== 'object' || Array.isArray(value)) throw new TypeError('expected object');
  return value;
}

// The caller supplies stable coordinator configuration, identity and operator state.
export function nativeOnce({ binary = 'altitude', config, dataDir, env = process.env, cwd, timeoutMs } = {}) {
  const args = ['serve'];
  if (config) args.push('--config', config);
  if (dataDir) args.push('--data-dir', dataDir);
  args.push('once', '--json');
  return input => new Promise((resolve, reject) => {
    const child = spawn(binary, args, { env, cwd, stdio: ['pipe', 'pipe', 'ignore'] });
    let length = 0, failure;
    const chunks = [];
    const stop = error => {
      if (!failure) { failure = error; child.kill('SIGKILL'); }
    };
    const timer = timeoutMs === undefined ? undefined : setTimeout(() => stop(new Error('native invocation timed out')), timeoutMs);
    child.on('error', error => { failure ??= error; });
    child.stdin.on('error', stop);
    child.stdout.on('data', chunk => {
      length += chunk.length;
      if (length > OUTPUT) stop(new Error('native response too large'));
      else if (!failure) chunks.push(chunk);
    });
    // The deployment may release its temporary files and credentials when this
    // promise settles. Wait for the child to actually close, including on failure.
    child.on('close', (code, signal) => {
      clearTimeout(timer);
      try {
        if (failure) throw failure;
        if (signal || code === null) throw new Error('native invocation failed');
        const document = JSON.parse(Buffer.concat(chunks).toString('utf8'));
        if (document?.version !== 1 || typeof document.status !== 'string') throw new Error('invalid native response');
        resolve({ code, document });
      } catch (error) {
        reject(error);
      }
    });
    child.stdin.end(JSON.stringify(input));
  });
}

// wake() must durably enqueue a tick before resolving. Duplicate wake hints are safe.
// tick() is deliberately not exposed by fetch(); the infrastructure invokes it internally.
export function coordinator({ invoke, wake }) {
  if (typeof invoke !== 'function' || typeof wake !== 'function') throw new TypeError('invoke and wake are required');

  async function fetch(request) {
    if (request.method !== 'POST') return response(405, { version: 1, status: 'input_refused' });
    const path = new URL(request.url).pathname;
    const route = operators.get(path);
    let input, allowed, limit;
    try {
      if (route) {
        const [type, statuses, bound] = route;
        limit = bound;
        input = envelope({ type, proof: await object(request, bound) });
        allowed = new Set(Array.isArray(statuses) ? statuses : [statuses]);
      } else if (path === '/worker') {
        const grant = /^Bearer ([a-f0-9]{64})$/i.exec(request.headers.get('authorization') ?? '')?.[1];
        if (!grant) return refused(403);
        limit = WORKER;
        input = envelope({ type: 'worker', grant, request: await object(request, WORKER) });
        allowed = workerReceipts;
      } else if (path === '/linear') {
        const signature = request.headers.get('linear-signature');
        const delivery_id = request.headers.get('linear-delivery');
        if (!signature || !delivery_id) return refused(403);
        limit = 4 * Math.ceil(LINEAR / 3) + CONTROL;
        input = envelope({ type: 'linear', body_base64: (await bytes(request, LINEAR)).toString('base64'), signature, delivery_id });
        allowed = new Set(['admitted', 'duplicate', 'ignored', 'recorded']);
      } else {
        return response(404, { version: 1, status: 'not_found' });
      }
      if (Buffer.byteLength(JSON.stringify(input)) > limit) return refused(413);
    } catch (error) {
      return refused(error instanceof RangeError ? 413 : 400);
    }
    try {
      const { code, document } = await invoke(input);
      if (document?.version !== 1) return unavailable();
      if (code === 0 && allowed.has(document.status)) {
        if (wakeReceipts.has(document.status)) await wake();
        return response(200, document);
      }
      if (document.status === 'not_found') return response(404, document);
      if (document.status === 'input_refused' || document.status === 'worker_refused') return response(403, document);
      return unavailable();
    } catch {
      // A receipt may already be committed. Replaying the same signed input is safe.
      return unavailable();
    }
  }

  async function tick() {
    const result = await invoke(envelope({ type: 'tick' }));
    if (result.code !== 0) return result;
    const document = result.document;
    if (continueTicks.has(document.status)) {
      await wake();
    } else if (Number.isFinite(document.retry_after_ms)) {
      // A one-shot pass that deferred a delivery or was refused by the provider says
      // how long to wait; 0 is due now. The queue schedules the wake, bounded to a
      // nonzero delay, so an idle tick never spins and a due hint is never dropped.
      const delaySeconds = Math.max(1, Math.min(MAX_RETRY_SECONDS, Math.ceil(document.retry_after_ms / 1000)));
      await wake({ delaySeconds });
    }
    return result;
  }

  return { fetch, tick };
}
