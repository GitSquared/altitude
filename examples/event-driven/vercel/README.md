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
