# Event-driven coordinator

This example adapts standard Web `Request`/`Response` objects to the same
`altitude serve once --json` protocol used by the native CLI. It does not own
an operator identity, create tasks independently, or implement an agent. A
resident SQLite remote is not an event-driven deployment; [Migrate from a
resident SQLite remote](#migrate-from-a-resident-sqlite-remote) is the manual
drain-and-rebuild runbook, not a live import.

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

## Operate from the TUI without a resident Iroh peer

The existing altitude TUI can use an event-driven HTTPS coordinator directly.
Add the coordinator as `https://host[:port]#<coordinator-id>` in Settings →
Remotes, or choose it as a project's host. The part after `#` is the coordinator
installation's public `EndpointId` (`serve/identity.key` derives it); it pins the
signed proof audience and is not a password. The endpoint must be an HTTPS origin
with no path, query, credentials, or other fragment. The TUI and
`altitude remote` both use the same authenticated operator proofs; TLS validates
the endpoint, and `ALTITUDE_REMOTE_HEADER` can add one private gateway header
(`Authorization:` or `X-*:`).

Enroll the operator's public key and the same project IDs on the coordinator
(`serve/operators/<operator-id>/config.toml`). Unlike an Iroh remote, an HTTPS
remote does not receive projects or credentials from the TUI; the deployment
enrolls and restores them with the coordinator.

The TUI lists the operator's own tasks, submits new intent tasks with a durable
delivery ID, reads and replies to threads with a durable reply ID, and accepts a
review. Transport errors and retryable `unavailable` responses replay the same
delivery or reply ID, so a lost response does not create a second task, reply or
worker turn. It refreshes by polling the authenticated `list` operation; there is
no resident Iroh watch or peer.

### Take over a paused task with a portable checkpoint

The TUI's take-over action and `altitude remote takeover` can move a paused
HTTPS task to this machine when its worker is gone and its checkpoint is in a
configured portable bucket. The coordinator does not copy an archive into the
operator response: it returns the task record plus a short-lived, single-object,
read-only capability signed for the configured checkpoint store (`[checkpoints]`
with a reachable S3-compatible or GCS store and `out_of_band = true`). The
operator machine downloads the checkpoint straight from that store, verifies the
provider checksum, length and durable BLAKE3 identity before placing it locally,
creates the task paused for operator takeover, and only then confirms the
handoff. Confirmation records the fenced transfer and removes the task from the
coordinator in one write.

Prerequisites and limits:

- The task must be paused, owned by the authenticated operator, have no active
  worker, sandbox or start claim, and have no outstanding worker release. An
  actively running, pending, starting or releasing task is refused; finish its
  turn or let a tick release the old worker first.
- Its checkpoint must be a portable blob reference with a provider checksum,
  recorded by an out-of-band checkpoint store. A local-only, inline, malformed or
  missing checkpoint is refused. The coordinator's checkpoint object must still
  match the durable manifest.
- The operator's local installation needs the same project ID and enough local
  configuration and credentials for that project to run. The local machine does
  not need the bucket credentials: only the scoped capability is used, and it is
  sent to the store without the HTTPS gateway's transport header or any other
  credential.
- The coordinator's task history record is bounded (1 MiB); larger histories are
  refused rather than sent inline. Checkpoint capability lifetime and size are
  the deployment's `[checkpoints]` `transfer_lifetime_secs` and
  `max_checkpoint_bytes`.
- Staging fences the remote task as a transfer, so replies cannot queue another
  remote turn and a tick cannot dispatch it. Retrying the same `transfer_id`
  after a lost response is idempotent on both sides; the CLI also accepts
  `--transfer-id <uuid>`. Confirmation is idempotent and only removes the remote
  task after the local task has landed.
- Before any network call, the operator machine persists a private pending
  transfer identity keyed by coordinator, owner and remote task (its data
  directory's `takeover-pending/`). A lost stage response, an exhausted retry or
  a crashed CLI/TUI keeps that identity, so running takeover again for the same
  task recovers the same `transfer_id` without the operator retaining it.
- A transfer id is bound to the exact coordinator, owner, remote task and local
  landing. Reusing an explicit UUID for another remote task is refused before
  staging or removal on both sides, so the second task is not lost and the first
  local task is untouched.
- The local task lands paused as a transfer and is not runnable until the
  coordinator confirms the handoff; only then does it become paused for the
  operator. If confirmation is lost after the coordinator has removed the task,
  press take over again on the local paused transfer card in the TUI (or run
  `altitude remote takeover REMOTE_TASK_ID --endpoint ... --coordinator ...`),
  which resumes the saved pending identity, completes the transfer once and
  clears the record. Pending identities are kept on every ambiguous error,
  including a refusal after a retry may have staged, and are never abandoned
  automatically while a local landing may exist. The only exception is a typed
  definitive collision response: that pending UUID can never stage this task, so
  it is cleared for an explicit retry with a fresh id, or rebound once to a fresh
  UUID when the colliding id came from local recovery.
- The transfer binding claim is made inside the stage transaction (SQLite write
  transaction, Postgres transaction-scoped advisory lock keyed by transfer id
  plus a locked task-row revision check), so concurrent cold invocations cannot
  stage two tasks under the same UUID or overwrite a concurrent guarded change to
  one task.
- No resident worker, remote shell, Iroh peer or second runtime is exposed. Local
  execution uses the operator machine's own configured isolation provider after
  takeover; the original Iroh/local handoff behavior is unchanged.

```sh
altitude remote takeover TASK --endpoint https://host --coordinator <id> \
  --transfer-id OPTIONAL-DURABLE-UUID
```

Deleting, resolving or reopening a thread, linking an issue directly, sending a
plain agent message, and handing an existing local task to an HTTPS remote are
also not offered; the CLI covers the supported operator actions:

```sh
altitude remote list --endpoint https://host --coordinator <id>
altitude remote threads TASK --endpoint https://host --coordinator <id>
altitude remote task TASK --endpoint https://host --coordinator <id>
altitude remote submit --endpoint https://host --coordinator <id> \
  --project PROJECT --intent TEXT --delivery-id ID
altitude remote reply --endpoint https://host --coordinator <id> \
  --task-id TASK --thread-id THREAD --body TEXT --reply-id ID
altitude remote accept --endpoint https://host --coordinator <id> \
  --task-id TASK --thread-id THREAD
altitude remote takeover TASK --endpoint https://host --coordinator <id> \
  --transfer-id OPTIONAL-DURABLE-UUID
```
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

## Claude credential renewal

A resident remote keeps each operator's sign-ins alive from its own loop. A
one-shot coordinator has no loop and must not grow a VM just to refresh Claude
Code: the renewal happens on the coordinator, from its durable state, before the
tick runs any task. The existing `ProfileRecipe` contract is reused: the profile's
expiry and refresh-window parsers decide when it is due, `sign_in_due_now` makes
the temporary copy refreshable, and interest is only confirmed when the renewed
deadline moves later.

### Configure the coordinator

The supported path is the coordinator's own `claude` CLI when it is installed in
the deployment image. If the image does not contain a supported harness, name a
bounded deployer-owned host hook:

```toml
[credentials]
renew = "/app/renew-claude"
renew_timeout_secs = 60
pass_timeout_secs = 90
```

`renew_timeout_secs` bounds one hook call and `pass_timeout_secs` bounds the total
renewal work of one tick across every profile, so a slow renewal cannot starve
the coordinator's task or provisioning work. The hook runs as a shell command
inside the coordinator's privilege boundary, not inside a sandbox or worker. It is
handed a private temporary directory (mode 0700; sign-in files mode 0600) in
`ALTITUDE_CREDENTIAL_PROFILE` and the provider's main sign-in file name in
`ALTITUDE_CREDENTIAL_SIGN_IN_FILE`. It must refresh or rotate the profile files in
that directory in place and exit with one of:

- `0`: the files now hold a renewed sign-in;
- `75`: a transient failure with an explicit **no-rotation guarantee** (the
  coordinator retries later with the stored credential);
- `77`: the provider refused the refresh grant (terminal; sign in again);
- `78`: the grant expired or can no longer be refreshed (terminal; sign in again).

After any completed process, including a non-zero exit, the coordinator reads the
private staged result before classifying it. A changed, valid sign-in candidate
is preserved and persisted before deadline validation, so a CLI that rotates and
writes the profile and then exits non-zero does not lose the new token. A
completed non-zero exit with no usable changed candidate is an ambiguous lost
result and fails closed as uncertain (unless it is the hook's explicit `75`
no-rotation or `77`/`78` terminal indicator). A signal, timeout or successful
exit with no usable result is also uncertain. The coordinator then keeps/reuses
the candidate for recovery or requires a new sign-in; it never clears pending and
retries a possibly spent token. Hook stdout and stderr are discarded and never
logged, so a provider or process that prints a token cannot leak it through an
error.

With no hook configured, the coordinator runs the profile's supported renewal
command directly with a sanitized environment (`HOME` and `TMPDIR` point at the
private temporary profile, and the profile's own environment variables are mapped
to that directory). The supported Claude CLI has no documented revocation or
no-rotation exit code, so a non-zero command exit with no usable rotated result is
uncertain rather than revoked or a safe transient; a stable rotated candidate
written before the non-zero exit is preserved. If that command is unavailable
(exit 127), the result names the missing coordinator dependency and suggests
`[credentials] renew`; no VM is started.

### Durable state, rotation and recovery

With `[store] kind = "postgres"`, the coordinator stores each profile's sign-in
files in the `credential_profile` table (run `altitude serve store init` after
upgrading). The coordinator is the only holder of the refresh material:

- A cold invocation restores the stored profile into its private data directory
  before reading expiry or provisioning a task. The first invocation on a fresh
  database imports an existing local profile file once. A local seed is adopted
  only when it has a strictly later expiry than the durable row (or the row has
  none); an old or same-expiry seed never overwrites a rotated credential and can
  never clear a terminal refusal.
- Renewal uses short transaction-scoped lock attempts (`pg_try_advisory_xact_lock`)
  and revision-fenced row updates, never a session-scoped advisory lock, so it is
  safe through transaction-mode Postgres poolers. Pool acquisition, lock attempts
  and provider calls all respect the tick's pass deadline; a competing invocation
  gets a bounded retryable outcome instead of waiting indefinitely. One committed
  profile row is the lock owner, so concurrent invocations (including distinct
  cold roots) make one provider call and one rotation.
- Before calling the external, non-idempotent provider, the claiming invocation
  commits durable ownership (`pending_at_ms`, `pending_until_ms`, `pending_owner`)
  in the row. The check and claim use fresh wall-clock time derived from monotonic
  elapsed at that profile (not a timestamp sampled once at the start of the pass),
  and the lease includes bounded commit headroom beyond the provider timeout so a
  sequential slow profile cannot leave its claim already expired while the call or
  final commit is underway. Another invocation seeing an unexpired claim returns
  retryable without calling the provider; a claim left past its lease is treated
  as an interrupted refresh and fails closed. After rotation the invocation writes the
  candidate to the private profile and retries the fenced durable row commit while
  it still holds the candidate. The rotated sign-in is committed **before** its
  deadline is validated. If the commit is unrecoverable, the coordinator attempts
  to record a terminal uncertain state, keeps the pending marker if that write also
  fails, and returns a precise re-sign-in reason instead of reusing a possibly
  spent refresh token. A cold boot with a strictly newer local candidate can
  restore and commit that candidate; an ephemeral cold boot without it fails
  closed and never retries the old grant. Perfect atomicity with an outside
  provider is impossible: a crash before the claim is committed happens before
  any provider call, and a crash after it leaves either the recoverable candidate
  or the fail-closed marker.
- Transient failures record a bounded retry time that survives a restart and are
  returned as a tick `retry_after_ms`, so the wake queue retries without spinning.
  `NotDue` and `Renewed` outcomes also return the delay until the next renewal is
  due, so an idle deployment arranges its next wake instead of waiting for an
  unrelated event. A revoked or expired grant is recorded against the sign-in
  fingerprint as a terminal state; later cold boots fail closed without calling
  the provider again until a strictly newer sign-in replaces the profile. The tick
  does not schedule a retry for a terminal credential.
- On a single-machine `serve once` (SQLite) the same lifecycle keeps its
  retry/terminal/in-flight metadata in a private state file under the data
  directory and uses a per-profile file lock whose wait respects the pass deadline;
  the profile files themselves remain the credential store.
- A persistent local credential file is never deleted solely because a refresh
  result was uncertain. Instead it is moved to a private
  `credential-renewal/quarantine/` directory under the scoped data directory
  (mode 0700/0600, unique names if repeated), preserving the bytes as recovery
  evidence while refusing to export or use the stale credential. Temporary hook
  profiles are removed normally.

The tick logs only profile, scope, deadline, outcome category and redacted reason.
Tokens never appear in arguments, environment values, logs, tick JSON, task
state, checkpoints or callbacks.

### Privilege boundaries and manual renewal

The coordinator data directory and Postgres row hold the refresh credential. The
temporary hook profile exists only for one bounded invocation and is removed when
it returns. The Iroh worker transport carries the existing stripped profile
rendering (`sign_in_without_renewal` removes the refresh token). An HTTPS worker
fetches the same rendering over the existing authenticated worker route: the
worker's grant, enrolled key and a per-request signed proof bind the fetch to the
exact task and turn (`ProfileSubject`), and the coordinator chooses the profile
from the task's project rather than from the request. A cold coordinator
invocation reads the durable Postgres credential row, so a rotated sign-in
reaches a worker even when the coordinator has no local profile copy.

The HTTPS response carries only the provider's main sign-in file, rendered
strictly access-only: refresh material, `.claude.json`, unrelated profile files,
coordinator environment values and worker/deployment secrets are not included.
The worker stages just that file at mode 0600 into a private turn-scoped overlay
of its profile copy, keeping deployment-owned files and environment credentials
intact; the overlay is removed on success, failure, decline and restart, and the
delivered bytes are never written into the base profile, a task event, a
checkpoint or a log. Missing, expired, pending or
terminal (revoked/expired/uncertain) coordinator auth fails closed for a profile
whose recipe supports access-only rendering, and the worker declines a fresh turn
it cannot prepare. Profiles without such a rendering, and deployments that rely
on worker image or environment credentials, are left untouched when no
coordinator profile is configured. Do not copy a coordinator `.credentials.json`
into a worker image or worker environment.

Some cases cannot be renewed automatically: once the provider's refresh window
ends, the grant is revoked, or the sign-in is lost (or an interrupted rotation
leaves an unrecoverable pending marker), the correct outcome is terminal with a
re-sign-in reason. Sign in again with Claude Code on a trusted machine using the
normal supported login flow, then seed an updated `.credentials.json` (and
`.claude.json` if present) with a strictly later expiry into the operator profile
directory before a tick, or update the deployment's credential seed secret. An
older or same-expiry seed is rejected and cannot resurrect a revoked grant. The
next tick imports the newer sign-in over the terminal row and renews normally.
Never put the credential into `serve.toml`, task text, a Linear/worker callback,
or a log.

## Migrate from a resident SQLite remote

`altitude serve` (the resident remote) and `altitude serve once --json` (the
event-driven coordinator) are separate deployment models. There is no live
SQLite-to-Postgres import and no automatic task migration: `serve store init`
creates the Postgres schema and explicitly does not import the local SQLite
database, the Postgres backend carries only the one-shot journey rather than the
resident's display projection, and the resident refuses `[store] kind =
"postgres"`. Plan a drain, archive, fresh install, synthetic validation and
traffic switch. Never run both coordinators against the same traffic or shared
refresh token.

Below, `OLD` / `NEW` are the base data directories passed to `--data-dir` (or
`ALTITUDE_DATA_DIR`). Serve state is under `OLD/serve/`: SQLite
`OLD/serve/altitude.db`, local checkpoints `OLD/serve/snapshots`, operator
settings and credentials `OLD/serve/operators/<operator-id>/`, Linear state
`OLD/serve/trackers/linear/`, and project memory/briefs/attachments under
`OLD/serve/projects/` and `OLD/serve/attachments/`. The default config path is
`~/.config/altitude/serve.toml` (or `ALTITUDE_CONFIG_DIR`), or the file passed
to `--config`.

### 1. Drain and stop the resident

There is no global drain switch on a resident remote. Stop new admissions first:

- disable the Linear webhook route at the ingress (or stop the Linear
  application's webhook delivery) so no new delegation is admitted;
- set `pause_delegated_work = true` in `serve.toml` if you can apply it to the
  resident (it refuses new tracker delegations, not operator submissions);
- tell operators not to submit through the TUI or any `altitude remote` client,
  and reject new operator submits at the HTTP ingress if one fronts the remote.

Then let existing work finish. Read the runnable facts of every kept task with
the old config (this read does not need a running resident):

```sh
altitude serve --config <old-serve.toml> --data-dir <OLD> state
altitude serve --config <old-serve.toml> --data-dir <OLD> state --due
```

`state --due` is only a quick check for kept tasks ready to start: it prints
tasks whose `execution_status` is `pending` and that are not borrowed
(`arrived_from` absent). It does **not** list running, paused, review or
release-owing tasks, so an empty result is not proof the drain is complete. Use
plain `state` (all kept tasks) and wait until every kept task is finished
(`completed` or `failed`), or every paused task has been answered/accepted or
deliberately moved somewhere else. A paused task awaiting a reply or review is
not drained: reply/accept it in the TUI, or leave the old installation
restorable and treat the task as archive-only. A task that still needs to run
can be taken over from the operator machine's TUI to a separate local
installation (the Iroh take-over action; it suspends the remote task and
transfers its files/history to the operator machine, removing it from the
resident store once confirmed). `altitude remote takeover` is **not** a
resident migration tool: it only handles paused HTTPS tasks with a portable
out-of-band checkpoint. Do not copy a task row or local snapshot by hand.

Verify no task still owes work: in the full `state` JSON every kept task has no
`start_claim`, `has_sandbox` is false, and `launching_sandbox_id` and
`releasing_sandbox_id` are absent/null, with no queued `pending_inputs` or
`pending_replies`. Then stop the resident with SIGTERM/SIGINT and wait for
`Remote stopped`. Its graceful shutdown suspends active work, asks the worker
fleet to deprovision known hosts, and releases the local database lock. Confirm
from your provider inventory that no named worker/host survives a failed or
interrupted deprovision (deprovision errors are logged rather than aborting the
shutdown), and that no `altitude serve` process is still running. Do not delete
a worker out from under a task the state still names.

### 2. Archive the old installation securely

Back up only after the resident is stopped and no credential renewer, Linear
refresh or worker is running. Copy the SQLite file and any `-wal`/`-shm` beside
it, the config file, and the old serve data that contains authored state or
secrets:

| Path (under `OLD/serve/` unless noted) | Why it is in the archive |
| --- | --- |
| `altitude.db` (+ `-wal`, `-shm`) | task history/facts, threads, intake receipts, Linear ledger in the resident |
| `operators/<id>/` | operator `config.toml`, credential profiles and tracker accounts (secret) |
| `trackers/linear/oauth.json`, `deliveries.json` | old Linear installation token pair and resident delivery cursor |
| `snapshots/` | local checkpoint capsules (workspace files and transcripts) |
| `projects/`, `attachments/` | project memory/briefs and thread pictures |
| `identity.key`, `identity`, `workers.secret`, `workers.removed` | old coordinator identity and worker trust material |
| `<config>/serve.toml` (or your `--config` file) | old configuration, including any inline secret or paths |

Also inspect `OLD/serve/transfers/`; an in-flight transfer should have been
settled by the drain, and anything left there is investigation material, not a
live transfer.

Use `umask 077`, keep the archive mode `0600` in a location with encrypted
storage, encrypt it with your standard age/GPG/backup tooling, record a SHA-256
manifest, and test that a copy can be decrypted and that the SQLite copy passes
`PRAGMA integrity_check` before relying on it. Treat the whole archive as
secret: it contains SQLite task data, local checkpoints, API tokens and
sign-in files. Never put it in the repository, a task description, a Linear
comment, a worker image, or the new coordinator's object store.

What stays in the archive and what does not move:

- **Archive only:** SQLite rows/events, threads and pull-request observations,
  Linear `deliveries.json` cursor, local checkpoint files, old
  `identity.key`/`workers.secret`, old `serve.toml`, and the old SQLite delivery
  receipts. `serve store init` does not import any of them.
- **Manual inputs, if you choose:** operator `config.toml` files can be
  re-enrolled/copied, and the old Linear `oauth.json` and operator profile
  sign-ins can be seeded once after the old process is permanently stopped (see
  below). These are credentials/config, not task state; never copy the old
  coordinator keys.
- **Do not expect to transfer:** old task IDs, task history, project memory,
  local checkpoints or in-flight workers. New Postgres starts empty; new tasks
  use the new object store's portable checkpoint references, never old local
  `snapshots/` paths. The old `snapshots/` directory is for restoring the old
  installation or reading work, not for live import.

### 3. Prepare the fresh coordinator

Use separate storage and separate secrets from the old resident:

1. Create a dedicated fresh Postgres database/schema and a dedicated object
   store bucket/store and stable prefix (or Vercel Blob store and prefix). Do
   not point the new deployment at the old SQLite file or reuse the old data
   directory.
2. Generate fresh coordinator material once, store it in the deployment's
   secret store, and restore the same values on every cold invocation:
   `serve/identity.key` (a canonical 32-byte base64 seed; its public endpoint
   is the new operator-remote coordinator ID) and `serve/workers.secret` (64
   hex characters; new worker grants and the HTTPS worker audience derive from
   it). Do not reuse the old values. For example:

   ```sh
   umask 077
   openssl rand -base64 32 > new-identity.key
   openssl rand -hex 32 > new-workers.secret
   ```

   For the Vercel recipe these are `identity` and `workerSecret` in
   `coldInvocation` (the identity is passed as base64 without a trailing
   newline). Never generate them per invocation.
3. Write a fresh `serve.toml` (or generate it with `serveToml` /
   `coldInvocation`) with `[store] kind = "postgres"`, `url_env = "DATABASE_URL"`
   (or set `DATABASE_URL`), `[workers]` with `https_url` and your
   provision/deprovision (and optional `enqueue`) hooks, and a new
   `[checkpoints]` block. For GCS, use Application Default Credentials and grant
   the coordinator identity only `roles/storage.objectAdmin` on the checkpoint
   bucket and `roles/iam.serviceAccountTokenCreator` on the signing service
   account (as described above); for S3, scope the environment credentials to
   the dedicated bucket/prefix. Set `out_of_band = true` only when workers can
   reach the store directly; a private loopback Blob bridge keeps it off and
   uses the inline bounded path. Never put credentials in the TOML.
4. Enroll operators by placing each operator's existing `config.toml` (their
   public key ID as directory name) under `NEW/serve/operators/<operator-id>/`
   and, for the Vercel recipe, listing those IDs/projects in the deployment's
   `operators` / `ALTITUDE_OPERATORS_JSON` map. Do not copy an operator's private
   `identity.key` to the coordinator. If you copy operator credential profile
   files, do it only after the old renewer is stopped; alternatively use the
   deployment's credential seed mechanism. The coordinator refreshes sign-ins
   itself (`[credentials] renew` when the image lacks the harness) and keeps
   rotated sign-ins in Postgres `credential_profile`; running the old resident's
   renewer and the new coordinator on one sign-in risks spending a single-use
   refresh token.
5. Initialize the Postgres schema **before** installing or importing Linear.
   Run this from a machine that can reach the new Postgres database, with
   `DATABASE_URL` (or the configured `url_env`) pointing at it and the same
   fresh `<new-serve.toml>` and `<NEW>` data directory every later `serve`
   command uses:

   ```sh
   altitude serve --config <new-serve.toml> --data-dir <NEW> store init
   ```

   Repeating this is safe and does not import SQLite. The schema must exist
   before `serve connect linear` writes the durable installation row; do not
   assume `connect linear` initializes it.
6. Configure Linear with `client_id`, `public_url`, and the secret environment
   variable names (`client_secret_env` / `webhook_secret_env`) rather than
   inline secrets when using the recipe. With the old resident stopped and its
   Linear refresh loop gone, either install fresh with `serve connect linear`
   (complete the OAuth flow against the new coordinator's public callback
   route), or copy the old `serve/trackers/linear/oauth.json` into
   `<NEW>/serve/trackers/linear/oauth.json` and run the command from a machine
   that reaches the new database, again with the same config and data
   directory:

   ```sh
   altitude serve --config <new-serve.toml> --data-dir <NEW> connect linear
   ```

   With no durable row it imports that local file into `linear_installation`
   instead of signing in again. Remove the local `oauth.json` from the
   runtime/deployment after import. Do not copy the old `deliveries.json`
   cursor; the new Postgres ledger starts empty. Only one coordinator may
   hold/refresh a Linear token pair or receive the app's webhooks.
7. Check that the new coordinator starts from an empty store with a tick
   (after Linear is installed, if `[linear]` is configured):

   ```sh
   printf '%s\n' '{"version":1,"request":{"type":"tick"}}' \
     | altitude serve --config <new-serve.toml> --data-dir <NEW> once --json
   ```

   An idle new store answers `{"status":"idle",...}`. If a crashed invocation
   leaves `store_busy`, reconcile only after independently verifying that owner
   is gone (`altitude serve --config <new-serve.toml> --data-dir <NEW> store
   reconcile --owner <holder> --yes`).

Keep deployment-runner auth scoped too: the tick route and queue consumer use
the deployment's existing authenticated queue/trusted scheduler (never a public
HTTP route), worker callbacks use the new per-worker grants and enrolled proof
keys, and Linear webhooks use the native signature check plus any ingress
controls. Put `ALTITUDE_REMOTE_HEADER` on the operator/worker origin only if
your gateway needs an extra header; it never replaces the native operator
proof. Workers receive only their grant and the scoped task data, never
Postgres, Linear, bucket or credential-refresh secrets.

### 4. Validate before switching traffic

Run the repository's offline synthetic fixtures (no cloud resources, real
tokens or corporate data) before touching production traffic:

```sh
cargo build --locked --bin altitude
ALTITUDE_TEST_POSTGRES='postgres://...' \
  cargo test --locked --bin altitude -- --test-threads=1
python3 scripts/operator_https_cli_smoke.py target/debug/altitude
python3 scripts/operator_https_resume_smoke.py target/debug/altitude
python3 scripts/operator_https_takeover_smoke.py target/debug/altitude
ALTITUDE_TEST_BINARY=target/debug/altitude \
  node --test examples/event-driven/coordinator.test.mjs \
  examples/event-driven/vercel/invocation.test.mjs
```

These cover a signed Linear webhook and reply/review/reporting journey on an
isolated Postgres schema (`intake_journey_postgres`), cold-coordinator profile
and checkpoint transfer, operator submit/reply/accept, a reply resuming a real
worker from its checkpoint, and portable-checkpoint takeover. Then run a
synthetic task through the actual deployed handler with its new identity,
Postgres and checkpoint store, using a dedicated test operator/project and a
harmless marker file (or a throwaway schema/prefix) rather than a real project:

- Submit with `altitude remote submit --endpoint <https-origin> --coordinator
  <new-id> --project <synthetic-project> --intent ... --delivery-id
  smoke:submit-1`; retry the same delivery ID and confirm it returns the same
  task ID, while an invalid proof is refused.
- Let a tick dispatch a synthetic worker; read `remote task` / `remote threads`;
  reply with `altitude remote reply ... --reply-id smoke:reply-1` (same reply ID
  replays once, changed body refused), then `altitude remote accept ...` on the
  review thread (`task_accepted`, replay `created: false`, status `completed`).
- Make the synthetic task write a known marker in its workspace and pause for a
  reply; the next cold tick/new worker must restore that marker from the new
  `[checkpoints]` object store (confirm the object exists under the new
  bucket/prefix; old local `snapshots/` are not involved).
- Verify the `/linear` route refuses a missing/forged signature, and validate
  one signed synthetic webhook (the `intake_journey_postgres` fixture, or a
  dedicated test issue/scratch installation) produces `admitted`/`duplicate`
  once with the same task ID before enabling the production Linear webhook.
- Remove the synthetic task/objects or leave them only in the throwaway
  database/prefix; never use real credentials or corporate data in the smoke.
- Synthetic validation is not credential-neutral if it uses real imported
  material: a tick can refresh an imported Linear token or renew/rotate an
  operator sign-in, which spends the old refresh token even before production
  traffic arrives. Prefer disposable test credentials/seeds for the smoke; if
  an actual imported credential was refreshed, treat it as rotated and do not
  restore the old archived copy during rollback.

### 5. Switch traffic, or roll back without dual admissions

Switch in one window: old resident stopped and unable to admit or refresh,
Linear webhook and operator HTTPS/queue routes pointed at the new coordinator
only, operators updated to the new coordinator ID
(`https://host[:port]#<new-id>` from the new `serve/identity.key`) with the
same project IDs enrolled, and new worker provisioning using the new
`workers.secret`. Confirm old worker hosts are gone and no old grant is
accepted. Do not leave old and new submit/webhook paths both live: separate
stores have separate intake receipts, so the same Linear delegation reaching
both would found two tasks.

Rollback rules:

- **Before any real production traffic or credential rotation:** if validation
  fails before production traffic and without refreshing an actual imported
  credential (synthetic validation may have rotated one; see above), keep old
  stopped, leave the old archive untouched, disable the new deployment's public
  routes and queue, and restart the old resident from its unchanged archive.
  No dual admission or unaccounted token rotation occurred.
- **After traffic has reached the new coordinator:** first freeze new
  admissions (disable the new Linear webhook and public operator-submit route
  at the ingress, and stop queue wakes that would dispatch new work) while
  keeping controlled operator, tick and worker access available. Use that
  access to finish or accept tasks admitted only to the new Postgres store,
  take over paused portable HTTPS tasks with `altitude remote takeover` if
  appropriate, or archive the new Postgres/object-store state and record the
  task IDs. New tasks are **not** in the old SQLite store; do not revert until
  they are finished, safely moved or archived, and do not replay them into both
  stores.
- Only after new tasks are finished/moved/archived, disable the new
  coordinator's routes, processes and credential renewers completely and
  verify no new invocation can admit tasks, provision workers or refresh
  Linear/Claude credentials. Never point the Linear webhook back while new can
  still answer it.
- Then restore the old installation from the archived SQLite, config, profiles,
  snapshots and old identity/worker secret into its old data directory, start
  it only after new is stopped, and restore its ingress/webhook. Old task state
  is frozen at the pre-cutover archive, so re-check `serve state` before
  accepting new work.
- **Token rotation conflicts:** Linear OAuth and Claude refresh tokens rotate
  on use. If the new coordinator imported or installed the pair and refreshed
  it (including during synthetic validation or while finishing new tasks), the
  old archived pair may be spent or revoked; do not start the old resident's
  refresh loop with it. With both coordinators stopped, reinstall Linear on old
  with `altitude serve connect linear` (or use a fresh install on whichever
  coordinator remains), and sign in again / seed a strictly newer sign-in for
  rotated operator credentials. If the new coordinator never used the pair,
  restoring the old archive is safe, but verify no new process touched or will
  touch it. Only one coordinator may hold and refresh a given token pair at a
  time.

Safe operator must verify: old tasks drained and workers gone; archive
encrypted, checksummed, restorable and never in the new object store; new
Postgres/schema and object-store prefix fresh and empty before synthetic tests;
new `identity.key` and `workers.secret` differ from old and are restored
consistently; Linear `oauth.json`/ledger not copied into the wrong place and
old webhook stopped; operator public configs/profiles enrolled without the
operator's private key; worker image has no coordinator secrets; synthetic
submit/reply/review/webhook/checkpoint restore passed; and only one webhook and
one credential renewer are active after the switch.

## Verify locally

```sh
ALTITUDE_TEST_BINARY=/absolute/path/to/altitude node --test examples/event-driven/coordinator.test.mjs
```

The test uses temporary SQLite and real signed native submissions, including a
lost wake acknowledgement and idempotent retry; it launches no worker, pays no
model provider, and uses no live credentials. The detached worker journey and
provider-specific infrastructure need their own end-to-end deployment tests.
