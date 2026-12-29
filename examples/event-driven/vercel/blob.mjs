// Loopback checkpoint transport; storage stays in private Vercel Blob.
import { createHash, randomBytes } from 'node:crypto';
import { createServer } from 'node:http';

// The native coordinator expands the bounded wire archive before persistence.
export const CAPSULE_LIMIT = 16 * 1024 * 1024;
export const STABLE_PORT = 46102;
const HOST = '127.0.0.1';
const MAX_LEASE_MS = 5 * 60 * 1000;
const KEY = /^task-task_[a-z]{1,16}(?:-[a-z]{1,16}){2}-[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/;
const PREFIX = /^altitude\/[a-z][a-z0-9-]{0,63}$/;
const HEX_64 = /^[a-f0-9]{64}$/;
class Refusal extends Error {
  constructor(status, reason = 'invalid_wire_request') { super(); this.status = status; this.reason = reason; }
}
const SDK_ERRORS = [
  ['BlobOidcEnvironmentNotAllowedError', 'oidc_environment_not_allowed', 403],
  ['BlobAccessError', 'blob_access_denied', 403],
  ['BlobStoreNotFoundError', 'blob_store_not_found', 404],
  ['BlobStoreSuspendedError', 'blob_store_suspended', null],
  ['BlobClientTokenExpiredError', 'blob_token_expired', 403],
  ['BlobContentTypeNotAllowedError', 'blob_content_type_not_allowed', 400],
  ['BlobPathnameMismatchError', 'blob_pathname_mismatch', 400],
  ['BlobFileTooLargeError', 'blob_file_too_large', 413],
  ['BlobNotFoundError', 'blob_not_found', 404],
  ['BlobServiceRateLimited', 'blob_rate_limited', 429],
  ['BlobServiceNotAvailable', 'blob_service_unavailable', 503],
  ['BlobRequestAbortedError', 'blob_request_aborted', null],
  ['BlobPreconditionFailedError', 'blob_precondition_failed', 412],
  ['BlobUnknownError', 'blob_unknown_error', null],
];
export function classifyBlobError(sdk, error) {
  for (const [type, reason, status] of SDK_ERRORS) {
    if (typeof sdk[type] === 'function' && error instanceof sdk[type]) return { reason, status };
  }
  if (error instanceof Error && ['AbortError','TimeoutError'].includes(error.name))
    return { reason: 'blob_request_aborted', status: null };
  if (error instanceof TypeError && /^(?:fetch failed|network error|terminated)$/i.test(error.message))
    return { reason: 'blob_network_error', status: null };
  // Only SDK-generated messages and narrowly known patterns. Never return the
  // raw message, endpoint, pathname, token, or any capture other than HTTP status.
  if (typeof sdk.BlobError === 'function' && error instanceof sdk.BlobError) {
    const message = error.message.slice(0,512);
    const http = /^Vercel Blob: Failed to fetch blob: (4[0-9]{2}|5[0-9]{2})(?:\s|$)/.exec(message);
    if (http) return { reason: 'blob_read_http_error', status: Number(http[1]) };
    if (/^Vercel Blob: (?:oidcToken was passed|No blob credentials found)/.test(message))
      return { reason: 'blob_oidc_config', status: null };
    if (/^Vercel Blob: .{0,180}(?:already exists|allowOverwrite)/i.test(message))
      return { reason: 'blob_conflict', status: 409 };
    if (/^Vercel Blob: Bad request/i.test(message))
      return { reason: 'blob_bad_request', status: 400 };
  }
  return { reason: 'provider_error', status: null };
}

function outcome(sink, stage, reason, status = null) {
  sink({stage, reason, status});
}

const hash = data => createHash('sha256').update(data).digest('hex');
const status = (res, code, body) => {
  if (res.destroyed || res.headersSent) return;
  res.setHeader('Cache-Control', 'no-store');
  res.setHeader('Connection', 'close');
  if (body) {
    res.setHeader('Content-Type', 'application/octet-stream');
    res.setHeader('Content-Length', body.length);
  }
  res.writeHead(code);
  res.end(body);
};
function ignore(error) { return error instanceof Refusal ? error.status : 502; }

async function readUpload(req) {
  const sizeText = req.headers['content-length'];
  if (typeof sizeText !== 'string' || !/^[1-9]\d{0,7}$/.test(sizeText))
    throw new Refusal(400);
  const size = Number(sizeText);
  if (size > CAPSULE_LIMIT) throw new Refusal(413, 'body_too_large');
  if (req.headers['content-type'] !== 'application/octet-stream')
    throw new Refusal(415, 'content_type');
  const digest = req.headers['x-amz-content-sha256'];
  if (typeof digest !== 'string' || !HEX_64.test(digest)) throw new Refusal(400, 'checksum_missing');
  let length = 0;
  const chunks = [];
  for await (const chunk of req) {
    length += chunk.length;
    if (length > size) throw new Refusal(400);
    chunks.push(chunk);
  }
  const bytes = Buffer.concat(chunks, length);
  if (length !== size || hash(bytes) !== digest) throw new Refusal(400, 'checksum_mismatch');
  return bytes;
}

export async function readBlob(sdk, pathname, auth, sink = () => {}, stage = 'get') {
  let object;
  try {
    // The SDK exposes Content-Length from the origin but Undici may decode
    // gzip/Brotli automatically. Checkpoint bytes are opaque: ask for the
    // identity representation and reject unexpected content coding.
    object = await sdk.get(pathname, { ...auth, access: 'private', useCache: false,
      headers: { 'accept-encoding': 'identity' } });
  } catch (error) {
    const { reason, status } = classifyBlobError(sdk,error);
    outcome(sink,stage,reason,status);
    throw new Refusal(502,reason);
  }
  if (object === null) { outcome(sink,stage,'blob_not_found',404); return null; }
  if (object.statusCode !== 200 || !object.stream) throw new Refusal(502, 'read_metadata');
  const reader = object.stream.getReader();
  try {
    const meta = object.blob;
    const encoding = object.headers?.get('content-encoding');
    if (encoding !== null && encoding !== undefined && encoding.toLowerCase() !== 'identity')
      throw new Refusal(502, 'read_content_encoding');
    const length = object.headers?.get('content-length');
    if (meta?.pathname !== pathname || !Number.isSafeInteger(meta.size) ||
        meta.size < 0 || meta.size > CAPSULE_LIMIT ||
        (length != null && (!/^[1-9][0-9]{0,7}$/.test(length) || Number(length) !== meta.size)))
      throw new Refusal(502, 'read_metadata');
    // SDK 2.9 returns zero when Content-Length is absent, including a
    // chunked identity response. Even without that header the hard limit
    // and nonempty read still apply, and a known length must match exactly.
    const expected = meta.size > 0 ? meta.size : null;
    const chunks = [];
    let n = 0;
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      n += value.byteLength;
      if (n > (expected ?? CAPSULE_LIMIT)) throw new Refusal(502, 'read_length');
      chunks.push(Buffer.from(value));
    }
    if (n===0 || (expected!==null && n!==expected)) throw new Refusal(502, 'read_length');
    outcome(sink,stage,'provider_ok',200);
    return Buffer.concat(chunks, n);
  } finally {
    await reader.cancel().catch(() => {});
    reader.releaseLock();
  }
}

export async function upload(sdk, pathname, auth, data, sink = () => {}) {
  let answer;
  try {
    answer = await sdk.put(pathname, data, { ...auth, access: 'private',
      contentType: 'application/octet-stream', addRandomSuffix: false, allowOverwrite: false });
  } catch (error) {
    const { reason, status } = classifyBlobError(sdk,error);
    outcome(sink,'put',reason,status);
    // Includes an upstream lost acknowledgment. Never overwrite an existing
    // object and never acknowledge an ambiguous result unless exact bytes exist.
    const existing = await readBlob(sdk, pathname, auth, sink, 'get_after_put');
    if (!existing) throw new Refusal(502,reason);
    if (!existing.equals(data)) throw new Refusal(409,'existing_bytes_mismatch');
    outcome(sink,'put','exact_replay',200);
    return;
  }
  // An unexpected response is a failure, even if a stray object was created.
  if (answer?.pathname !== pathname) throw new Refusal(502,'put_metadata');
  outcome(sink,'put','provider_ok',200);
}

export async function erase(sdk, pathname, auth, sink = () => {}) {
  try {
    await sdk.del(pathname, auth);
  } catch (error) {
    const { reason, status } = classifyBlobError(sdk,error);
    outcome(sink,'delete',reason,status);
    if (reason !== 'blob_not_found') throw new Refusal(502,reason);
    return;
  }
  outcome(sink,'delete','provider_ok',204);
}

export async function createBlobBridge(sdk, { port = STABLE_PORT, rejectUnscoped = () => {} } = {}) {
  let unscoped = 0;
  const leases = new Map();
  function retire(token, lease) {
    leases.delete(token);
    lease.active?.();
    lease.oidcToken = undefined;
  }
  async function handle(req, res, lookup) {
    const token = req.headers['x-amz-security-token'];
    // A one-child capability, not a purported general SigV4 implementation.
    // It is never Vercel's OIDC or a bucket credential.
    const lease = typeof token === 'string' && HEX_64.test(token) ? leases.get(token) : undefined;
    if (!lease) throw new Refusal(403,'unknown_lease');
    lookup.lease = lease;
    if (lease.expiresAt <= Date.now()) {
      retire(token, lease);
      throw new Refusal(403,'lease_expired');
    }
    if (req.headers.host !== HOST + ':' + server.address().port) throw new Refusal(400,'host_mismatch');
    if (!['PUT', 'GET', 'DELETE'].includes(req.method)) throw new Refusal(405);
    if (req.headers.expect || req.headers['transfer-encoding']) throw new Refusal(400);
    if (req.method !== 'PUT' && req.headers['content-length'] && req.headers['content-length'] !== '0')
      throw new Refusal(400);
    const base = '/' + lease.bucket + '/' + lease.prefix + '/';
    const leaf = req.url?.startsWith(base) ? req.url.slice(base.length) : '';
    if (!KEY.test(leaf)) throw new Refusal(404,'key_out_of_scope');
    if (lease.busy) throw new Refusal(429);
    lease.busy = true;
    const controller = new AbortController();
    const timeout = setTimeout(() => controller.abort(), Math.min(20_000, lease.expiresAt - Date.now()));
    const cancel = () => controller.abort();
    lease.active = cancel;
    res.once('close', cancel);
    try {
      const pathname = lease.prefix + '/' + leaf;
      const auth = { storeId: lease.storeId, oidcToken: lease.oidcToken, abortSignal: controller.signal };
      if (req.method === 'PUT') {
        await upload(sdk, pathname, auth, await readUpload(req), lease.report);
        status(res, 200);
      } else if (req.method === 'GET') {
        const data = await readBlob(sdk, pathname, auth, lease.report);
        status(res, data ? 200 : 404, data);
      } else {
        await erase(sdk, pathname, auth, lease.report);
        status(res, 204);
      }
    } finally {
      clearTimeout(timeout);
      res.removeListener('close', cancel);
      lease.active = undefined;
      lease.busy = false;
    }
  }
  const server = createServer({ maxHeaderSize: 8192, headersTimeout: 2500,
    requestTimeout: 25000, connectionsCheckingInterval: 1000 }, (req, res) => {
    const lookup = {};
    handle(req, res, lookup).catch(error => {
      const http = ignore(error);
      if (lookup.lease) {
        const reason = error instanceof Refusal ? error.reason : classifyBlobError(sdk,error).reason;
        const stage = ({PUT:'put_rejected',GET:'get_rejected',DELETE:'delete_rejected'})[req.method] ?? 'http_rejected';
        outcome(lookup.lease.report,stage,reason,http);
      } else if (unscoped++ < 8) {
        const reason = error instanceof Refusal ? error.reason : 'local_http_error';
        outcome(rejectUnscoped,'http_rejected',reason,http);
      }
      status(res,http);
    });
  });
  server.maxConnections = 32;
  // Do not emit 100 Continue for an unauthenticated or malformed request.
  server.on('checkContinue', (req, res) => {
    if (unscoped++ < 8) outcome(rejectUnscoped,'http_rejected','expect_unsupported',417);
    status(res,417);
  });
  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(port, HOST, () => {
      server.removeListener('error', reject);
      resolve();
    });
  });
  server.unref();
  const endpoint = 'http://' + HOST + ':' + server.address().port;
  return {
    issue({ storeId, oidcToken, prefix, lifetimeMs = MAX_LEASE_MS }) {
      for (const [key, lease] of leases) {
        if (lease.expiresAt <= Date.now()) retire(key, lease);
      }
      if (leases.size >= 8) throw new Error('checkpoint bridge capacity');
      if (typeof storeId !== 'string' || !/^(?:store_)?[a-zA-Z0-9]{8,64}$/.test(storeId) ||
          typeof oidcToken !== 'string' || !oidcToken || typeof prefix !== 'string' || !PREFIX.test(prefix) ||
          !Number.isSafeInteger(lifetimeMs) || lifetimeMs <= 0 || lifetimeMs > MAX_LEASE_MS)
        throw new Error('invalid private Blob bridge scope');
      const bucket = 'blob-' + hash(storeId.replace(/^store_/, '')).slice(0, 40);
      const token = randomBytes(32).toString('hex');
      const diagnostics = [];
      const lease = { bucket, storeId, oidcToken, prefix, busy: false,
        expiresAt: Date.now() + lifetimeMs,
        report(entry) { if (diagnostics.length < 20) diagnostics.push(entry); },
      };
      leases.set(token, lease);
      return {
        settings: { endpoint, bucket, region: 'us-east-1', prefix, path_style: true },
        diagnostics,
        env: {
          AWS_ACCESS_KEY_ID: 'altitude-loopback',
          AWS_SECRET_ACCESS_KEY: randomBytes(32).toString('hex'),
          AWS_SESSION_TOKEN: token,
          NO_PROXY: HOST,
        },
        dispose() {
          retire(token, lease);
        },
      };
    },
    close() {
      for (const [token, lease] of leases) retire(token, lease);
      return new Promise((resolve, reject) => {
        server.close(error => error ? reject(error) : resolve());
        server.closeAllConnections();
      });
    },
  };
}
