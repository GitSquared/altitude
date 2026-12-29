# Event-driven coordinator

This example adapts standard Web `Request`/`Response` objects to the same
`altitude serve once --json` protocol used by the native CLI. It does not own
an operator identity, create tasks independently, or implement an agent.

## What the deployment still owns

- A pinned `altitude` binary and a stable coordinator identity, `serve.toml`,
  and enrolled operator settings, restored before each invocation.
- Durable task state (`DATABASE_URL` plus `[store] kind = "postgres"`, initialized
  with `altitude serve store init`) and portable checkpoints. The native bucket
  configuration accepts an S3-compatible endpoint; another object store needs
  the deployment's compatible bridge. Do not put credentials in the TOML.
- An HTTP function routed to the handler below, and a durable internal wake queue.
- Worker provision/deprovision scripts and an image. Give worker hosts only the
  identity and permissions their workload needs; keep coordinator/database
  credentials on the coordinator.

```toml
listen = "127.0.0.1:0"

[store]
kind = "postgres"

[workers]
https_url = "https://your-coordinator.example/worker"
provision = "/app/provision-worker"
deprovision = "/app/deprovision-worker"
max = 8

# Route Linear delegations to the same handler. The installation lives in the
# Postgres store, not a per-invocation file; install or import it once with
# `altitude serve connect linear` from a machine that reaches the database.
# [linear]
# client_id = "<the application's client ID>"
# public_url = "https://your-coordinator.example"
# client_secret = "<the application's client secret>"
# webhook_secret = "<the application's webhook signing secret>"
```

The scripts receive `ALTITUDE_WORKER_NAME`, `ALTITUDE_WORKER_TOKEN`, and
`ALTITUDE_MASTER_TICKET` (the HTTPS worker endpoint). Use the existing worker
image/command described by `altitude serve worker --help`. Provision returns
once the worker has been launched; deprovision returns only after it is gone.
Provide the checkpoint configuration for your chosen storage before real work.

## Wire it to your platform

```js
import { coordinator, nativeOnce } from './coordinator.mjs';

const altitude = coordinator({
  invoke: nativeOnce({ binary: '/app/altitude', config: '/state/serve.toml', dataDir: '/state' }),
  wake: enqueueTick, // your durable queue's publish function, not an inline tick
});

// Route signed operator, worker and Linear POSTs through the same handler.
export const POST = request => altitude.fetch(request);

// Call only from the authenticated queue consumer, or a trusted scheduled wake.
export async function consumeTick() {
  const result = await altitude.tick();
  return result; // the consumer must inspect code/status and retry appropriately
}
```

`enqueueTick` must resolve only after the wake is durably recorded. The wake is
just a hint to find due tasks, not another task queue; duplicate wakes are safe.
Also schedule a periodic trusted tick to recover missed wakes and future-due
work. Back off on `store_busy` or `reconnecting`. Investigate `recovery_failed`
or `unavailable`; never clear a store owner unless the previous invocation is
independently verified gone. Do not expose `tick()` to arbitrary HTTP callers.
The handler returns a retryable 503 if admission was committed but enqueue failed;
replay the same native delivery rather than create a new task.

The adapter preserves raw Linear bytes, uses the native worker grant, and relies
on the binary to verify the caller's signed proofs. Layer infrastructure access
controls on top as needed. A private platform login does **not** substitute for
native operator authorization. See `altitude remote --help` for optional HTTPS
transport authentication.
## Idempotency and recovery

A Linear webhook is delivered at least once, and altitude does not claim exactly
once for the effects it has on Linear. Two different guarantees are at work.

- **Admission is exactly once per delivery.** A signed delegation is committed in
  one transaction that also writes a `task_intake` row keyed by the operator and the
  `linear-delivery` id, so a retry whose acknowledgement was lost answers with the
  same task instead of founding a second. The Postgres store's unique key is the
  authority, not the coordinator's memory. With an external store the intake also
  seeds a reporting cursor in `linear_ledger` and answers a redelivered delegation
  for a session already in play with that task, even when the retry carries a new
  delivery id.
- **Remote effects are at least once and are made idempotent by identity.** A status,
  a thread, or a comment is written under a stable id derived from the task, the
  event and its position, so a write that is repeated after a crash lands on the same
  object rather than a second one. The reporting cursor advances only after a report
  is written, so a crash between the two repeats the write on the next boot, never
  skips it. Linear remains the authority for whether an object already exists; a
  provider that renames or deletes one is not something altitude can undo.

Recovery is re-read, not replay. A cold boot rereads the external store's
installation, its ledger, and the task log; a refresh that is not due does nothing;
a refresh whose write lost a race is refused by the revision fence and retried. A
crash between the provider call and the store write leaves the old token pair for a
later boot, which relies on the provider's own grace for the old refresh token. A
crashed store owner is not cleared automatically; `serve store reconcile` with an
ownership proof is the only path.

### The bounded reporting pass in a cold invocation

A resident runs its tracker pass from a loop and flushes the ledger after each
pass. A cold coordinator has no loop, so every `serve once --json` tick runs
exactly one bounded pass: it opens the installation and the ledger, serves the
tracker's host from the native task store, processes queued deliveries, adopts
bound tasks, writes every pending report, and flushes under the revision fence. It
runs before the turn it is about and again after it, so a reply recorded since the
last wake resumes the task this tick claims and the question or completion the turn
produced reaches Linear in the same invocation. A `linear` request that is not a
delegation-create — a reply, an issue move, a reaction — is recorded in the same
durable ledger and flushed before that invocation returns; a `recorded` receipt
wakes the queue, which runs the tick that answers it.

Concurrency is the store owner plus the ledger's revision fence. One invocation
owns the store at a time, so two ticks do not recover or work beside each other; a
write that a concurrent pass has already moved past is reported stale and retried
rather than overwriting the newer cursor. Every failure after the owner is taken
gives it back checked, so an ordinary credential, configuration or database error
does not strand the row and force the operator to reconcile it by hand.

The pass returns when its next work is due. A deferred delivery gives its backoff
deadline and a report the provider refused gives a short bounded retry; the tick
carries that as `retry_after_ms` and the adapter schedules a delayed queue wake for
it. A delivery refused once is therefore retried by a later wake with no new
webhook, and an idle tick never spins: with nothing pending it carries no deadline
and only an event runs the next pass. A due-now hint (0) is still a hint and gets
the smallest bounded delay; a long native backoff is capped. The deployment's wake
must retain a message longer than the largest delay it will be asked to hold: the
Vercel adapter keeps its 600-second retention and caps the delay at 540, so a long
backoff cannot outlive the message. The one-shot never sleeps itself.

What the cold pass deliberately does not do:

- It runs one pass, not the resident's startup sweeps: the un-webhooked delegation
  scan and the session verification stay the resident's. A cold coordinator relies
  on the webhook and on the cursor the intake seeded.
- It has no queue view and no in-memory activity, so queue notices and live
  activity stay the resident's. A cold pass reports what the task's history says,
  not what a run is saying as it happens.
- It starts delegated work through the Linear intake, not through the pass. A
  session-create that reaches the ledger with no admitted task is refused rather
  than founding one.
- Stopping a task that still holds a sandbox or a capsule records the pause but
  cannot release the resource; that release belongs to the machine holding it.
- Only the durable ledger defers to one write per pass. The resident file backend
  still writes on every mutation.

## Async worker provisioning

A cold invocation has a deadline. A deployer's VM can take longer than it, so a
tick that runs `provision` inline can be killed before the worker it started ever
reports in, leaving a durable start claim and nothing to drive it. The opt-in
`enqueue` hook decouples the two.

```toml
[workers]
https_url = "https://your-coordinator.example/worker"
provision = "/app/provision-worker"
deprovision = "/app/deprovision-worker"
enqueue = "/app/enqueue-worker"
enqueue_timeout_secs = 30
```

With `enqueue` set, a tick that claims work does **not** run `provision`. It
commits the same native start/launch claim and worker name, mints the same worker
grant, runs the enqueue hook, and returns `provisioning` with a bounded
`retry_after_ms`. The hook is handed the same three variables as `provision`:

```
ALTITUDE_WORKER_NAME     the durable name this request is keyed on
ALTITUDE_WORKER_TOKEN    the worker grant the eventual VM presents
ALTITUDE_MASTER_TICKET   the HTTPS worker endpoint the VM calls back to
```

It must **durably record the request and return** — publish a message to the
queue you already own, write a row, call your scheduler. It must be **idempotent
on `ALTITUDE_WORKER_NAME`**: the same tick, a cold restart and a redelivery all
call it again, and a second call must reconcile with the first request rather
than start a second VM. The hook's only own obligation is that the request is
recorded before it exits 0; the worker itself never trusts the queue.

The deployment's own consumer runs `provision` when the message arrives, however
long that takes, and the VM dials back to `https_url`. That authenticated worker
is what drives the one turn: it registers, receives the offer, accepts it, runs,
and finishes. Those callbacks are the existing native protocol; async provisioning
adds a queue hand-off before them and changes nothing about them.

### Retry, reconciliation and stale callbacks

A tick whose task holds a launch claim and no sandbox reports `provisioning`
(never `dispatched`) and re-runs the enqueue hook, so a lost or delayed hand-off
is retried by a later wake instead of being mistaken for an active worker. The
`provisioning` retry is what keeps the coordinator coming back while the VM
starts; the worker's `worker_admitted` and `worker_turn_started` callbacks are not
wakes, so a task that has accepted a turn stops being a provisioning request and
waits for the finish receipt (`worker_recorded`) to settle it. An enqueue hook
that exits non-zero fails the invocation retryably and leaves the claim in place,
so the next wake tries again rather than stranding the task.

The turn is bounded by the native binding: the offer, the acceptance and the
finish all name the same task, claim, coordinator, worker key and sandbox, and a
callback that names anything else is refused. A stop-race cannot settle a turn a
different binding owns, and a replayed acceptance or finish does not start a
second turn.

### What async provisioning does not do

- **It cannot cancel a recorded request.** If the task is stopped or removed
after the hook accepted, altitude does not know how to reach the deployer's queue.
The consumer must decide from the native record, not from the message: the Vercel
recipe's `enqueue.mjs` shows the check (`nativeWorkerState`, then
`provisionConsumer`) that provisions only a worker a task still claims, drops a
request whose task is gone, and releases the named VM. Because a task can be
removed while the slow provision runs, the consumer re-reads the record after it
and releases the VM only when it is definitely gone; a read that fails, times out
or is not a task list throws, so the delivery is retried rather than a sandbox
released on doubt or an orphan acknowledged. A consumer that gives up should
destroy the named worker; the operator reconciles the task with `altitude serve
once --json` reads and the native `serve once fail-stopped-worker` path.
- **It does not bound a request's age.** Every wake retries until the worker's
turn starts or the task leaves the queue. A deployment that wants a deadline must
implement it in the enqueue hook or the consumer.
- **It does not change release.** `deprovision` still runs inline on the next tick
after a turn records its sandbox as releasing. A provider whose release also
takes longer than the invocation needs the same hand-off treatment.
- **It does not make `provision` optional.** The consumer runs the same script,
and the resident and Iroh one-shot paths keep the synchronous contract; setting
`enqueue` without `https_url` is refused.

## Verify locally

```sh
ALTITUDE_TEST_BINARY=/absolute/path/to/altitude node --test examples/event-driven/coordinator.test.mjs
```

The test uses temporary SQLite and real signed native submissions, including a
lost wake acknowledgement and idempotent retry; it launches no worker, pays no
model provider, and uses no live credentials. The detached worker journey and
provider-specific infrastructure need their own end-to-end deployment tests.
