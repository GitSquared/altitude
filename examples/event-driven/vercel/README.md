# Vercel Sandbox worker hooks

Use these hooks with the [event-driven coordinator](../README.md) to let native
`altitude serve once --json` directly start and release a named Vercel Sandbox.
There is no second task store or worker launch ledger. Native altitude owns the
claim, grant and release obligation; the hook owns the physical VM side effect.

## Configure a worker

Install the pinned `@vercel/sandbox` dependency in this example. Supply a pinned
worker image with the Linux `altitude` binary and the tools/profiles your tasks
need. Build an image for your own workload using the worker requirements in
`altitude serve worker --help`. The hook uses your deployer's existing Vercel
project and team and does not create a Vercel project or a reusable VM.

Provide a trusted configuration module (`/app/worker-config.mjs`, for example):

```js
export default {
  image: 'your-registry/altitude-worker@sha256:<exact-image-digest>',
  binary: '/usr/local/bin/altitude',
  timeout: 300_000,
  vcpus: 2,
  region: 'fra1',
  networkPolicy: { allow: ['your-coordinator.example'] },
  env: {}, // only explicitly scoped worker variables; not coordinator credentials
};
```

The image must be ready to run as the sandbox's ordinary user. Adjust the
network allow-list for the tools each workload needs. For a protected Vercel
preview, use a deployment-scoped, short-lived ingress transform matching the
worker POST route; never copy a coordinator's OIDC or database credential into
the VM's environment.

Set `ALTITUDE_VERCEL_WORKER_CONFIG` to the absolute configuration path,
`ALTITUDE_VERCEL_PROJECT_ID`, `ALTITUDE_VERCEL_TEAM_ID`, and the Function's
short-lived `VERCEL_OIDC_TOKEN` in the **coordinator** environment. The token must match that exact project and team and be unexpired. The SDK
receives that explicit scope on every request. In `serve.toml`:

```toml
[workers]
https_url = "https://your-coordinator.example/worker"
provision = "node /app/vercel/worker.mjs provision"
deprovision = "node /app/vercel/worker.mjs deprovision"
max = 2
provision_timeout_secs = 120
deprovision_timeout_secs = 120
```

Allow the tick invocation enough time for these scripts. Use your existing
provider configuration for durable state, Blob/checkpoints, HTTP routing and
queue delivery. This is the compute-side recipe, not a complete hosted deployment.

A native worker name always maps to the same disposable Sandbox name. A retry
reuses a running VM, and an atomic marker in that VM prevents a second worker
launch if the first detached command's acknowledgement was lost. The hook launches against the exact SDK session, avoiding the SDK's
automatic resume behavior if the session stops between lookup and launch. A stopped
named VM is not resumed automatically: inspect the native claim
and provider state before recovery. Release exits successfully only if a fresh
lookup shows the exact disposable VM stopped or absent; auth failures, still-stopping
VMs, and ambiguous provider responses leave the native obligation pending.

### Async provisioning when the VM is slower than the invocation

`Sandbox.create` can take longer than the coordinator's function deadline. A tick
that runs the provision hook inline is killed with the VM half-made, and the
native start claim is left with no worker to answer it. The recipe opts out with
an `enqueue` hook, which the deployment wires to its own durable queue:

```toml
[workers]
https_url = "https://your-coordinator.example/worker"
provision = "node /app/vercel/worker.mjs provision"
deprovision = "node /app/vercel/worker.mjs deprovision"
enqueue = "node /app/vercel/enqueue.mjs enqueue"
enqueue_timeout_secs = 30
max = 2
```

The tick now returns `provisioning` (with a `retry_after_ms` the wake adapter
schedules) instead of waiting. `enqueue.mjs` receives `ALTITUDE_WORKER_NAME`,
`ALTITUDE_WORKER_TOKEN` and `ALTITUDE_MASTER_TICKET`, publishes one
`{version, deployment, worker, grant, url}` message to the deployment's existing
queue, and exits. The topic and deployment are explicit — set
`ALTITUDE_PROVISION_TOPIC` and `VERCEL_DEPLOYMENT_ID` in the coordinator
environment (optionally `ALTITUDE_QUEUE_REGION`) — so nothing is published to a
silently auto-created topic, and the consumer refuses a message from another
deployment. It must be idempotent on the worker name: publish a message keyed on
it, or drop a duplicate, so a retry or a cold restart cannot start two VMs.

The queue's consumer — a separate function with a longer timeout than the tick —
uses `provisionConsumer` from `enqueue.mjs`: it reads the native record with
`nativeWorkerState` before it acts, then runs `hooks.provision({worker, grant,
url})` with no deadline pressure.

```js
import { provisionConsumer, nativeWorkerState } from './enqueue.mjs';

const workerState = nativeWorkerState({
  binary: '/app/bin/altitude', config: '/state/serve.toml', dataDir: '/state',
});
export async function consumeProvision(request) {
  return provisionConsumer({
    hooks, workerState, deployment: process.env.VERCEL_DEPLOYMENT_ID,
  })(request);
}
```

The VM then dials back to `/worker`, and the native callbacks run exactly one
turn. Be precise about the wakes: `wakeReceipts` wakes on `worker_recorded`,
`worker_turn_declined` and `worker_probe_recorded`, not on `worker_admitted` or
`worker_turn_started`. What keeps a cold coordinator coming back while the VM
starts is the `provisioning` tick's `retry_after_ms`, and what settles the turn is
`worker_recorded`. A provision whose acknowledgement is lost, or a VM that never
starts, is retried by the next `provisioning` tick rather than mistaken for a live
worker. No queue message needs to carry task state: the native store decides which
claim is due, and the worker grant only authorizes the one named VM.

`nativeWorkerState` is how the consumer knows a request no longer waits for a
worker. It runs `altitude serve state` (bounded by a timeout) and reads the same
record the release path owns: a task whose `start_claim.owner` is the name wants it
(`wanted`); a task holding it is `active`; a task that finished and still owes a
release is `releasing`; and a name none of them mention is `gone`.
`provisionConsumer` provisions `wanted`, leaves `active`/`releasing` to the running
turn and the native release path, and runs `deprovision` for `gone`.

Because the task can be removed while the slow `provision` runs, the consumer
re-reads the record after provisioning and releases the VM only if it is now
definitely `gone` — `active`, `releasing` or still `wanted` is acknowledged. A
read that fails, times out or is not a task list throws, so the delivery is
retried rather than a sandbox released on doubt or a possibly orphaned delivery
acknowledged.

What the deployment must still own:

- The consumer needs the same `ALTITUDE_VERCEL_*`, `VERCEL_OIDC_TOKEN` and
  `ALTITUDE_VERCEL_WORKER_CONFIG` values as the coordinator, scoped to the same
  project and team.
- Release (`deprovision`) is still run inline by the tick after a turn. A slow
  `stop()` needs the same queue treatment; the native obligation stays pending
  until a fresh lookup shows the VM stopped or absent.

## Verify

```sh
ALTITUDE_TEST_BINARY=/absolute/path/to/altitude node --test examples/event-driven/vercel/worker.test.mjs
```

This runs real native `serve once` against temporary SQLite, invokes the actual
provision script with a local SDK fixture, and verifies repeated dispatch keeps
the same named VM and launches exactly one process. It also checks the release
contract and scoped credentials. No provider API call, VM, network credential
or model inference is used by these tests. A real pinned worker image and live
Vercel provision/release journey remain the deployer's acceptance test.

With the pinned SDK installed, also exercise its actual HTTP serialization and
stop-race behavior offline (the test substitutes an HTTP transport, not the SDK):

```sh
ALTITUDE_TEST_VERCEL_SDK=@vercel/sandbox node --test examples/event-driven/vercel/worker.test.mjs
```

Provider API reference: [Vercel Sandbox](https://vercel.com/docs/sandbox).

## Private checkpoints with Vercel Blob

With a private Blob store already linked to the coordinator deployment, use
`createBlobBridge` from `blob.mjs`. It adapts the native checkpoint transport
to Vercel Blob's SDK on a **loopback-only** port; no S3 service is created.
Native state records the durable object reference, not a local file or a
credential. Keep the port, store ID and prefix stable across cold boots and
deployments; dedicate a prefix to one coordinator. A changed endpoint or store
ID changes native checkpoint identity.

```js
import * as blob from '@vercel/blob';
import { createBlobBridge } from './blob.mjs';

const bridge = await createBlobBridge(blob); // create once per coordinator instance
const lease = bridge.issue({
  storeId: process.env.BLOB_STORE_ID,
  oidcToken: process.env.VERCEL_OIDC_TOKEN,
  prefix: 'altitude/your-coordinator',
});
try {
  // Materialize lease.settings in the native [checkpoints] table.
  // Pass lease.env only to the native coordinator invocation.
  // Do not forward them to the worker or expose the bridge over HTTP.
} finally {
  lease.dispose();
}
```

The bridge issues a distinct ephemeral capability for each invocation, with
a five-minute maximum lifetime. This is a private loopback compatibility
transport, not an S3 authentication server. It validates each checkpoint key,
size and upload checksum, and never overwrites a stored checkpoint. If a
provider acknowledgement is lost, it accepts a replay only when exact bytes
are present. Native's expanded checkpoint limit is 16 MiB. Keep the bridge
lease alive through the native invocation; do not renew it in the worker.
In a deployment, use the same fixed port on every coordinator instance.

```sh
node --test examples/event-driven/vercel/blob.test.mjs
```

The test uses the real local HTTP bridge with an in-memory SDK transport:
it exercises a 12 MiB opaque checkpoint, lost-write acknowledgement, conflicting
replay, cold restart with unchanged store identity and new lease, and exact
read/delete. No hosted resources are created.

## Claude credential renewal without a VM

A one-shot coordinator refreshes due Claude profiles on the coordinator itself
before a tick runs work. Keep the refresh credential out of every worker image,
worker environment and task. When the coordinator image has the supported Claude
harness, it can run the existing renewal command directly; otherwise point
`serve.toml` at a deployer-owned bounded hook:

```toml
[credentials]
renew = "node /app/renew-claude.mjs"
renew_timeout_secs = 60
pass_timeout_secs = 90
```

`coldInvocation` accepts the same section as
`credentials: { renew: 'node /app/renew-claude.mjs', renewTimeoutSecs: 60, passTimeoutSecs: 90 }`.
The hook receives a private temporary profile directory in
`ALTITUDE_CREDENTIAL_PROFILE` and must update its sign-in files in place. Exit 0
means rotated, 75 transient with an explicit no-rotation guarantee, 77 revoked, 78
expired. The coordinator reads the staged result after any completed process,
including non-zero exits, and preserves a changed valid rotated candidate before
validation; any other non-zero exit, signal or timeout with no usable candidate
is uncertain and fails closed instead of clearing pending and reusing a spent
token. Output is discarded. No token is written to `serve.toml`. The pass budget
caps total renewal work across profiles in one invocation.

The native coordinator stores rotated profile files in the Postgres
`credential_profile` table (initialized by `altitude serve store init`). It uses
short transaction-scoped lock attempts and a revision fence rather than a
session-scoped advisory lock, so it is safe with transaction-pooling DSNs; database
acquisition and lock attempts respect the pass deadline. Before the provider call
it commits row ownership (`pending_at_ms`, `pending_until_ms`, `pending_owner`)
using fresh wall-clock time at that profile's claim/check and a lease with bounded
commit headroom beyond the provider timeout, so sequential slow profiles cannot
expire their own claim while calling or committing. A concurrent invocation
seeing an active claim returns retryable without a provider call. It retries the candidate commit while held and commits the rotation
before validating the new deadline. If the commit remains unrecoverable, it
attempts to record a terminal uncertain state (keeping the pending marker if that
also fails) and fails closed with a re-sign-in reason rather than reusing the
possibly spent grant. A cold boot can restore and commit the candidate only when
a strictly newer local profile file is present; otherwise the pending/terminal
uncertainty fails closed. A cold boot with no local file restores the stored
profile; transient failures persist a retry time and return a tick `retry_after_ms`;
renewed/not-due credentials return the delay to their next due time so an idle
deployment schedules a future wake. Revoked/expired grants persist a terminal
fingerprint and are not retried until a strictly newer sign-in replaces the
profile. If a refresh result is uncertain, the coordinator quarantines a local
credential file under `credential-renewal/quarantine/` (preserving evidence and
bytes) instead of deleting it, and refuses to export or use it. The coordinator's
temporary profile directory and hook copy are private (0700/0600) and removed
after the invocation. The refresh token never enters the worker, checkpoint, task
state, tick JSON or logs.

An HTTPS worker fetches the renewed sign-in through the existing authenticated
`/worker` route, bound by its grant, enrolled key and signed task/turn proof. The
coordinator reads the durable `credential_profile` row on a cold invocation and
returns only the provider's main sign-in file rendered access-only with
`sign_in_without_renewal`: refresh material, `.claude.json`, unrelated profile
files and coordinator secrets never travel to the worker. The worker stages that
one file at mode 0600 in a private turn-scoped overlay, removes it on success,
failure, decline and restart, and leaves the base profile, deployment-owned
environment credentials and other profile files alone. Missing, expired, pending
or terminal coordinator auth is refused rather than delivered; a worker declines
a fresh turn it cannot authenticate. Profiles that have no access-only rendering
(or deployments with no coordinator renewal configured) are not fetched, so
their worker image/data-directory credentials keep working. Do not copy the
coordinator profile or refresh token into a worker image.

To import or replace a sign-in (initial setup or after an unavoidable manual
re-login), pass an optional deployment secret seed to `coldInvocation`:

```js
credentialSeeds: {
  [operatorId]: {
    'agents/claude': {
      '.credentials.json': process.env.ALTITUDE_CLAUDE_CREDENTIALS_JSON,
    },
  },
}
```

This writes the seed only into the private temporary operator profile before the
tick. A tick imports it into Postgres only when its expiry is strictly later than
the stored credential (or the stored row has none); that clears a terminal
refusal. An old seed, including a deployment seed left over from before a
rotation or revocation, is rejected and overwritten by the durable row, so it can
never resurrect a spent refresh grant. Once the durable row is populated, remove
the seed secret if desired. The operator's Claude login itself remains external:
when the refresh window ends or the grant is revoked, sign in again with the
normal Claude Code flow on a trusted machine and update the seed or coordinator
profile with the new later-expiry sign-in. Never commit a credential seed or pass
it to a worker.

## Connect the cold-boot coordinator and durable wakes

The native binary remains the task engine. The Vercel deployment supplies a
known Linux build, the worker image/config above, a **dedicated external
Postgres database**, a private Blob store, and the queue callback. Initialize
the selected native external store once with `altitude serve store init`
using a native config selecting Postgres and its connection environment.
Do not initialize new state on every cold boot.

Keep the following values in the deployment's secret configuration:

- The base64 contents of the native coordinator's `serve/identity.key`
  (32 bytes), and the contents of `serve/workers.secret` (64 hex characters).
  Restore these exact keys on every deployment. New values mean a different
  identity or invalid existing worker grants.
- The native operator public key(s) and their ordinary `config.toml` contents,
  enrolled by the deployer. Neither the task's input nor the worker selects
  these settings. Never include a private operator key.
- The dedicated Postgres connection, private Blob store ID, a stable Blob
  prefix, explicit Vercel project/team IDs and pinned worker image/config.
- If the Linear webhook is enabled, the application's client ID and its client
  and webhook signing secrets, under the environment names the `[linear]`
  section reads. The client ID and public URL may live in the recipe; the two
  secrets are deployment variables the recipe names and never writes down.

For example, the shared server-side module for the HTTP handler and the
trusted queue route can be this small:

```js
import { QueueClient } from '@vercel/queue';
import { getVercelOidcToken } from '@vercel/oidc';
import * as blob from '@vercel/blob';
import { createBlobBridge } from './blob.mjs';
import { coldInvocation } from './invocation.mjs';
import { queuedCoordinator } from './wake.mjs';

const bridge = await createBlobBridge(blob);
const invoke = coldInvocation({
  binary: '/app/bin/altitude',
  workerUrl: 'https://your-coordinator.example/worker',
  workerConfig: '/app/worker-config.mjs',
  projectId: process.env.ALTITUDE_VERCEL_PROJECT_ID,
  teamId: process.env.ALTITUDE_VERCEL_TEAM_ID,
  databaseUrl: process.env.DATABASE_URL,
  identity: process.env.ALTITUDE_COORDINATOR_IDENTITY,
  workerSecret: process.env.ALTITUDE_WORKERS_SECRET,
  operators: JSON.parse(process.env.ALTITUDE_OPERATORS_JSON),
  bridge,
  storeId: process.env.BLOB_STORE_ID,
  prefix: 'altitude/your-coordinator',
  getOidcToken: getVercelOidcToken,
  // Optional: emit [linear] and read its two secrets from the deployment env.
  linear: {
    clientId: process.env.ALTITUDE_LINEAR_CLIENT_ID,
    publicUrl: 'https://your-coordinator.example',
    clientSecretEnv: 'ALTITUDE_LINEAR_CLIENT_SECRET',
    webhookSecretEnv: 'ALTITUDE_LINEAR_WEBHOOK_SECRET',
  },
  coordinatorEnv: {
    ALTITUDE_LINEAR_CLIENT_SECRET: process.env.LINEAR_CLIENT_SECRET,
    ALTITUDE_LINEAR_WEBHOOK_SECRET: process.env.LINEAR_WEBHOOK_SECRET,
  },
});
const queue = new QueueClient({
  region: 'fra1',
  deploymentId: process.env.VERCEL_DEPLOYMENT_ID,
});
export const altitude = queuedCoordinator({
  invoke, queue, topic: 'altitude-wake',
  deployment: process.env.VERCEL_DEPLOYMENT_ID,
});
export const wakeCallback = queue.handleCallback(altitude.consume, {
  visibilityTimeoutSeconds: 300,
  retry: (_error, meta) => meta.deliveryCount >= 3
    ? { acknowledge: true } : { afterSeconds: 15 },
});
```

Route the existing root-level `/operator/*` and `/worker` POST requests to
`altitude.fetch(request)`. Use a separate queue-only route exporting
`wakeCallback`, and register the same queue topic in the deployment's trigger
configuration. E.g. for an App Router callback function:

```json
{
  "functions": {
    "app/api/wake/route.js": {
      "maxDuration": 300,
      "experimentalTriggers": [
        {"type":"queue/v2beta","topic":"altitude-wake","maxDeliveries":3,"maxConcurrency":1}
      ]
    }
  }
}
```

Keep the callback protected as an infrastructure route and use the SDK to
validate and receive actual queue messages; never expose `altitude.consume`
or `altitude.tick` directly to an ordinary HTTP caller. Use one deployment
scope and topic, and a trusted periodic tick for missed wakeups and
future-due work. Alert on repeated native failures. A wake message contains
no task, grant, operator proof or credential; an async provision message
carries only the worker's own name, URL and scoped grant. Native task state
decides which work is due, not the queue. The coordinator child has a
260-second limit; give the function more time than that and size resources/concurrency
for its configured worker-hook timeouts. A crashed store owner is not
automatically cleared.

This example covers the native CLI path. Enabling the Linear webhook uses the
same `serve once --json` handler: pass `linear` to `coldInvocation` (or add
`[linear]` to the coordinator's `serve.toml` by hand), naming the two secret
environment variables rather than writing the secrets down, create the tables
with `altitude serve store init`, and install or import the authorized app once
with `altitude serve connect linear` from a machine that reaches the database.
With `[store] kind = "postgres"` that command writes the installation into the
`linear_installation` row instead of a per-invocation file, importing an
existing local `oauth.json` if there is one; a cold boot rereads the same
installation and refreshes the token only when it is due, under a lock one
installation shares. The same store holds the Linear ledger: a signed
delegation is committed once (the store's delivery receipt), the reporting
cursor for the task it founded is seeded in `linear_ledger`, and a redelivered
delegation for that session is answered with the task already in play rather
than founding a second. The `[linear]` secrets and the token pair stay on the
coordinator and never reach a worker. The `serve.toml` file the recipe writes
contains the secret environment variable names, not their values; the test in
`invocation.test.mjs` asserts it refuses an inline secret or a non-HTTPS public
URL. Each `tick` runs one bounded pass over that cursor: before the turn it
records any reply queued since the last wake, so a signed reply put the task back
in line for the tick to claim, and after the turn it posts what the run produced —
a question, a review or completion — and flushes the ledger. A signed reply or
issue move the intake does not admit is recorded by the `/linear` route and a
`recorded` receipt wakes the queue exactly as `admitted` does. The delegation,
question, reply, resume and completion journey across separate cold invocations is
proven on an isolated Postgres schema against a local provider fixture in the
crate's own tests. What stays provider-specific is a real acceptance run against
Linear: those tests call a local GraphQL fixture and never Linear itself.

The local tests use the published native binary to show that valid signed
input reaches the enrolled project and external-store path after separate
cold boots, while foreign proofs/projects are refused. They deliberately
use an invalid external database configuration so no database or cloud
resource is contacted, and verify ephemeral files are removed. A queue
fixture proves only scoped wake hints are accepted and failed ticks retry.
For a runnable hosted deployment, supply the worker image and framework
entry points; the real Postgres/Blob/Sandbox acceptance journey remains a
separate test of your configuration.

## Migrating from a resident SQLite remote

A resident `altitude serve` remote cannot be converted into this deployment by
pointing the recipe at its database. Prepare a fresh Postgres database, fresh
object-store store/prefix, fresh coordinator `serve/identity.key` and
`serve/workers.secret`, then drain and archive the old resident, enroll its
operators and (only with the old process stopped) its Linear installation or
fresh sign-in, and validate with a synthetic task before moving traffic. The
drain, archive, validation and contention-free rollback runbook is
[Migrate from a resident SQLite remote](../README.md#migrate-from-a-resident-sqlite-remote).
Do not import `altitude.db`, copy old local `snapshots/` into the Blob prefix,
or run both coordinators against the same Linear webhook or refresh token.
