use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::{tracker::TrackerKind, version::VERSION};

const SERVE_MODE: &str = "Run altitude serve on a headless server to let your team run agents beyond their own machines, and delegate work to them directly from your task tracker.";

const POSTER_MODE: &str =
    "Render the terrain altitude opens with, fullscreen and moving, until q or Esc quits.";

const ROOT_HELP_TEMPLATE: &str = "\
{name} {version}
{about}

{usage-heading} {usage}

{all-args}{after-help}";

const SANDBOX_ENVIRONMENT_NOTE: &str = "\
A sandbox starts from its own PATH, HOME, SHELL and TERM plus the agent and project
profile values; altitude injects nothing else from the machine running it. To let a
setup step or an agent see a variable that machine holds, name it in
ALTITUDE_SANDBOX_ENV (comma- or space-separated); its value is read when a command runs.
altitude itself does not write that value to settings, a checkpoint or a log, but a
command that receives it can read it and write it wherever its sandbox reaches: this
controls what is injected, and the testbed isolation is a chroot, not a security
boundary against code that chooses to exfiltrate.";

#[derive(Debug, Parser)]
#[command(
    name = "altitude",
    display_name = crate::brand::TITLE,
    version = VERSION,
    about = env!("CARGO_PKG_DESCRIPTION"),
    long_about = format!(
        "{}\n\nStart altitude without any argument for the interactive TUI application to manage tasks and agents.\n\n{SERVE_MODE}", env!("CARGO_PKG_DESCRIPTION")
    ),
    help_template = ROOT_HELP_TEMPLATE,
    after_help = SANDBOX_ENVIRONMENT_NOTE,
    max_term_width = 90
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    #[command(long_about = SERVE_MODE, after_help = SERVE_AFTER_HELP)]
    Serve(ServeArgs),
    #[command(long_about = POSTER_MODE)]
    Poster,
    #[command(long_about = PROBE_MODE)]
    Probe(ProbeArgs),
    /// Talk to an HTTPS operator surface: list, task, threads, submit, reply, accept or take over.
    #[command(
        after_help = "To use an HTTPS remote from the TUI, add 'https://host[:port]#<coordinator-id>' in Settings → Remotes or as a project's host. The coordinator id is the coordinator installation's EndpointId; it pins the proof audience and is not a password. For an HTTPS gateway that requires additional authentication, set ALTITUDE_REMOTE_HEADER to 'Authorization: value' or 'X-Name: value'. The header is sent only to the selected HTTPS origin; the native operator proof is still required."
    )]
    Remote {
        #[command(subcommand)]
        command: RemoteCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum RemoteCommand {
    /// Read one owned task status as JSON (the v1 status read).
    Status {
        task_id: String,
        /// HTTPS origin of the operator adapter.
        #[arg(long)]
        endpoint: String,
        /// Expected coordinator installation ID.
        #[arg(long)]
        coordinator: iroh::EndpointId,
    },
    /// List your own tasks as JSON.
    List {
        /// HTTPS origin of the operator adapter.
        #[arg(long)]
        endpoint: String,
        /// Expected coordinator installation ID.
        #[arg(long)]
        coordinator: iroh::EndpointId,
    },
    /// Read one owned task and the thread it is waiting on, as JSON.
    Task {
        task_id: String,
        /// HTTPS origin of the operator adapter.
        #[arg(long)]
        endpoint: String,
        /// Expected coordinator installation ID.
        #[arg(long)]
        coordinator: iroh::EndpointId,
    },
    /// Read one owned task's threads as JSON.
    Threads {
        task_id: String,
        /// HTTPS origin of the operator adapter.
        #[arg(long)]
        endpoint: String,
        /// Expected coordinator installation ID.
        #[arg(long)]
        coordinator: iroh::EndpointId,
    },
    /// Admit one task for an owned project, keyed by a durable delivery ID.
    Submit {
        /// HTTPS origin of the operator adapter.
        #[arg(long)]
        endpoint: String,
        /// Expected coordinator installation ID.
        #[arg(long)]
        coordinator: iroh::EndpointId,
        /// The project the task runs in; it must exist in your settings on the remote.
        #[arg(long)]
        project: String,
        /// What the task is asked to do.
        #[arg(long)]
        intent: String,
        /// The agent harness, claude or pi; defaults to the project's or the settings'.
        #[arg(long)]
        agent: Option<String>,
        /// Your durable ID for this delivery; a retry under the same ID lands once.
        #[arg(long)]
        delivery_id: String,
    },
    /// Record your words in an owned task's thread, keyed by a durable reply ID.
    Reply {
        /// HTTPS origin of the operator adapter.
        #[arg(long)]
        endpoint: String,
        /// Expected coordinator installation ID.
        #[arg(long)]
        coordinator: iroh::EndpointId,
        /// The task to reply in.
        #[arg(long)]
        task_id: String,
        /// The thread to reply in; the task status names it.
        #[arg(long)]
        thread_id: String,
        /// What to say; a retry under the same reply ID lands once.
        #[arg(long)]
        body: String,
        /// Your durable ID for this reply; a changed body under the same ID is refused.
        #[arg(long)]
        reply_id: String,
    },
    /// Accept one of your own review threads: the terminal control operation.
    Accept {
        /// HTTPS origin of the operator adapter.
        #[arg(long)]
        endpoint: String,
        /// Expected coordinator installation ID.
        #[arg(long)]
        coordinator: iroh::EndpointId,
        /// The task whose review is being accepted.
        #[arg(long)]
        task_id: String,
        /// The review thread to accept; the task status names it.
        #[arg(long)]
        thread_id: String,
    },
    /// Take over a paused task with a portable checkpoint into this machine.
    Takeover {
        /// The task to take over.
        task_id: String,
        /// HTTPS origin of the operator adapter.
        #[arg(long)]
        endpoint: String,
        /// Expected coordinator installation ID.
        #[arg(long)]
        coordinator: iroh::EndpointId,
        /// Your durable ID for this handoff, for retrying after a lost reply.
        #[arg(long)]
        transfer_id: Option<String>,
    },
}

const PROBE_MODE: &str = "Send one intent to a project on a remote and print every change it makes, until it stops. The exit code is the verdict: nothing running and nothing wrong is a success.";

#[derive(Debug, Args)]
pub struct ProbeArgs {
    #[arg(long, value_name = "JSON", display_order = 1)]
    pub remote: String,

    #[arg(long, value_name = "PATH", display_order = 2)]
    pub settings: PathBuf,

    #[arg(long, value_name = "NAME", default_value = "canary", display_order = 3)]
    pub host: String,

    #[arg(long, value_name = "PATH", display_order = 4)]
    pub data_dir: PathBuf,

    #[arg(long, value_name = "ID", display_order = 5)]
    pub project: Option<String>,

    #[arg(long, value_name = "TEXT", display_order = 6)]
    pub prompt: String,

    #[arg(long, value_name = "NAME", default_value = "claude", display_order = 7)]
    pub agent: String,

    #[arg(long, value_name = "SECS", default_value_t = 1800, display_order = 8)]
    pub patience: u64,
}

const ONCE_ABOUT: &str = "Run at most one queued task, then exit";

const ONCE_MODE: &str = "\
Claim at most one due task from the configured store. Run one turn, print one \
result line, and exit. If another turn is needed, save the workspace and leave \
it queued for the next invocation.

With --linear-request, this command instead verifies one signed Linear \
delegation-create, commits the task and its issue and session binding without \nrunning anything, prints an acknowledgement, and exits. The request-free tick is \nunchanged, and a later `altitude serve once` claims the committed task.

Compute uses the remote's local isolation or the two scripts in [workers]. SQLite \
is the default task store. To try Postgres with this command, set [store] kind = \
\"postgres\", provide DATABASE_URL, and run altitude serve store init once.

For event-driven infrastructure, keep the same coordinator identity and operator \
settings across invocations, and supply database and checkpoint credentials from \
the host environment. Configure [workers] provision, deprovision, max and \
https_url (the HTTPS endpoint workers call). Set [workers] enqueue when the \
deployer's provision outlives the invocation: the tick records the request and \
returns, and your queue consumer runs provision later. See altitude serve worker \
--help.

Expose the native request routes through your HTTP adapter; forward the correct \
versioned envelope to stdin without manufacturing operator or worker proofs. \
Keep ticks on an authenticated internal wake-up route. Schedule a tick after \
intake or a runnable reply; retry a busy store with backoff. An independently \
verified stopped invocation can be reconciled, never one merely assumed gone. \
A tick refreshes due sign-ins on the coordinator itself, without a VM; configure \
[credentials] renew with a bounded deployer-owned hook when the image lacks the \
supported renewal command.

Exit 0 means the invocation finished. Read the result line to distinguish idle, \
paused, failed, and other outcomes. Exit 1 means the invocation could not finish.";

const SERVE_AFTER_HELP: &str = "\
Choose the deployment that fits your workload:
 1. Local: run `altitude`. No remote infrastructure is required.
 2. Resident remote: run `altitude serve` on an always-on machine. The remote
    owns SQLite, local checkpoints and isolation by default.
 3. Resident remote with detached workers: add [workers] to serve.toml. The
    remote stays up; your scripts provision and release execution hosts over
    Iroh. See `altitude serve worker --help` for the script contract.
 4. Event-driven remote: run `altitude serve once --json` on each intake,
    operator request, worker request or tick. Use a durable store and checkpoint
    storage, and set [workers] https_url for disposable HTTPS workers. See
    `altitude serve once --help` for the infrastructure contract.

Both serve commands read serve.toml. [store], [checkpoints], and [workers]
select independent providers; choose only what you need. Resident serve
supports SQLite; Postgres is available for one-shot use.

A remote can run work delegated from a task tracker. That needs, on this machine:
\x20 1. an OAuth application in the tracker, owned by whoever administers it here
\x20 2. an HTTPS address that reaches this machine, with a reverse proxy to the
\x20    tracker's webhook port (127.0.0.1:25849 by default)
\x20 3. the application installed once, by `altitude serve connect linear`

Without one, this remote still runs work sent from altitude, and reports through
each operator's own credential.

Set LOG_LEVEL=debug for detailed logs. Terminal colors are automatic; set NO_COLOR to disable them.

The sandbox's own environment is fixed: PATH, HOME, SHELL and TERM are the guest's,
and the agent and project profiles add their own; nothing the execution host happens
to carry leaks in. To let a setup step or an agent see a variable this host holds —
SSH_AUTH_SOCK, a registry token — list its name in ALTITUDE_SANDBOX_ENV (comma- or
space-separated) in the environment the remote or worker runs in. Values are read when
a command runs; altitude itself writes them to none of its settings, checkpoints,
sandbox records or logs, but a command that receives one can read it and write it
wherever its sandbox reaches, and the testbed isolation is a chroot rather than a
security boundary against code that chooses to exfiltrate. A name the guest already
defines is ignored. A deployment that used to rely on ambient inheritance must name
here every variable it needs a step or agent to see.";

const CONNECT_AFTER_HELP: &str = "\
The steps:
\x20 1. Choose the HTTPS address that reaches the remote.
\x20 2. Create the tracker's OAuth application with that address's redirect
\x20    and webhook URLs.
\x20 3. Put its client ID, secrets, and that address in serve.toml.
\x20 4. Route the two URLs from that address to the remote.
\x20 5. Run this command on the remote.

Every fact it prints belongs to this machine: the steps are the same ones
altitude shows anywhere, but the addresses, ports and credentials are this host's own.";

#[derive(Debug, Args)]
pub struct ServeArgs {
    #[arg(long, value_name = "PATH", display_order = 1)]
    pub config: Option<PathBuf>,

    #[arg(long, value_name = "ADDR:PORT", display_order = 2)]
    pub listen: Option<String>,

    #[arg(long, value_name = "PATH", display_order = 3)]
    pub data_dir: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Option<ServeCommand>,
}

#[derive(Debug, Subcommand)]
pub enum ServeCommand {
    Clients,
    Evict {
        key: String,
    },
    #[command(about = WORKER_TOKEN_ABOUT)]
    WorkerToken {
        #[arg(long, value_name = "NAME")]
        name: String,
        #[arg(
            long,
            help = "Issue an HTTPS admission token instead of an Iroh worker token"
        )]
        https: bool,
    },
    Install,
    Uninstall,
    #[command(about = ONCE_ABOUT, long_about = ONCE_MODE)]
    Once(OnceArgs),
    #[command(hide = true, long_about = REPLY_MODE)]
    Reply(ReplyArgs),
    #[command(hide = true, long_about = STATE_MODE)]
    State(StateArgs),
    #[command(about = STORE_ABOUT, long_about = STORE_MODE)]
    Store(StoreArgs),
    #[command(hide = true, long_about = TASK_MODE)]
    Task(TaskArgs),
    #[command(after_help = CONNECT_AFTER_HELP)]
    Connect(ConnectArgs),
    #[command(long_about = WORKER_MODE, after_help = WORKER_GUIDE)]
    Worker(WorkerArgs),
}

const WORKER_TOKEN_ABOUT: &str =
    "Print the token a host named NAME joins this remote with, for a host made outside it";

#[derive(Debug, Args)]
pub struct OnceArgs {
    #[arg(
        long,
        conflicts_with_all = ["linear_request", "linear_signature", "linear_delivery"],
        help = "Read one versioned JSON request from stdin and write one JSON result"
    )]
    pub json: bool,

    #[arg(
        long,
        value_name = "PATH",
        display_order = 1,
        requires_all = ["linear_signature", "linear_delivery"],
        help = "Commit this raw signed Linear webhook body and exit, instead of running a task"
    )]
    pub linear_request: Option<PathBuf>,

    #[arg(
        long,
        value_name = "HEX",
        display_order = 2,
        requires = "linear_request",
        help = "The `linear-signature` header value Linear signed the body with"
    )]
    pub linear_signature: Option<String>,

    #[arg(
        long,
        value_name = "ID",
        display_order = 3,
        requires = "linear_request",
        help = "The `linear-delivery` header value Linear gave this webhook"
    )]
    pub linear_delivery: Option<String>,
}

const REPLY_MODE: &str = "Record an operator's reply in the task store this remote's [store] selects, without the interface. The operator is named explicitly, so the reply is recorded under the identity the caller claims and never silently under this machine's. The store must agree the task belongs to that operator, and a store error refuses the reply rather than being read as an absent one. The reply id is the durable identity a retried caller keeps: an Iroh request id, or a hosted webhook's verified delivery id.";

const STATE_MODE: &str = "Read one task, or every task, from the task store this remote's [store] selects, without the interface. What is printed is the task's runnable facts and nothing of the display projection: whether it is kept and accepted, where it stands in execution, which sandbox and capsule it holds and which releases it still owes, and the operator words its next run has not read. Reading a task never writes to the store.";

#[derive(Debug, Args)]
pub struct StateArgs {
    #[arg(
        long,
        value_name = "ID",
        display_order = 1,
        help = "Read this one task; without it, every task in the store is printed"
    )]
    pub task: Option<String>,

    #[arg(
        long,
        display_order = 2,
        help = "Print only the tasks that are due to start, as a kickoff pass would see them"
    )]
    pub due: bool,
}

const STORE_ABOUT: &str = "Prepare Postgres for one-shot use";

const STORE_MODE: &str = "Initialize the Postgres database selected by [store] for one-shot use. Supply the connection URL through DATABASE_URL. Repeating init is safe; it prepares the schema and does not import the local SQLite database.";

const RECONCILE_ABOUT: &str = "Clear the invocation owner a crashed one-shot left behind, so the next invocation may recover. There is no automatic takeover by expiry, so this is the only way that row goes away. Name the exact owner `store_busy` reported and pass --yes once you have established it is gone; a stale or replayed command clears nothing but the owner it names.";

#[derive(Debug, Args)]
pub struct StoreArgs {
    #[command(subcommand)]
    pub command: StoreCommand,
}

const TASK_MODE: &str = "Create a runnable task in the task store this remote's [store] selects, without the interface. The caller names the operator the task belongs to and the project it runs in; the operator's own settings, not this machine's, decide whether that project exists. A `--delivery-id` is the durable identity of the intake: a retry under the same id and the same request returns the same committed task and writes nothing, while a reused id for a different intent, project or agent is refused.";

const CREATE_TASK_ABOUT: &str = "Create one task through the same task rules the resident uses, keyed by a delivery id the caller keeps across retries. The task is created pending, so the next `serve once` claims it.";

const FAIL_STOPPED_WORKER_ABOUT: &str = "Record the ordinary failure of an HTTPS worker that stopped after its turn durably started but before returning a result, keeping the release obligation that worker still owes. Name the exact task, turn and worker, and pass --yes only once you have established the named worker cannot execute that turn again; a turn that already ended with a genuine checkpoint or a different result is refused, never replaced.";

#[derive(Debug, Args)]
pub struct TaskArgs {
    #[command(subcommand)]
    pub command: TaskCommand,
}

#[derive(Debug, Subcommand)]
pub enum TaskCommand {
    #[command(about = CREATE_TASK_ABOUT)]
    Create(CreateTaskArgs),
    #[command(hide = true, about = FAIL_STOPPED_WORKER_ABOUT)]
    FailStoppedWorker {
        #[arg(
            long,
            value_name = "ID",
            display_order = 1,
            help = "The task whose turn stopped"
        )]
        task: String,
        #[arg(
            long,
            value_name = "ID",
            display_order = 2,
            help = "The exact turn the stopped worker started"
        )]
        turn: String,
        #[arg(
            long,
            value_name = "NAME",
            display_order = 3,
            help = "The exact HTTPS worker that stopped"
        )]
        worker: String,
        #[arg(
            long,
            display_order = 4,
            help = "Confirm you have established the named worker cannot execute this turn again"
        )]
        yes: bool,
    },
}

#[derive(Debug, Args)]
pub struct CreateTaskArgs {
    #[arg(
        long,
        value_name = "ID",
        display_order = 1,
        help = "The operator the task belongs to; their settings must hold the project"
    )]
    pub operator: String,

    #[arg(
        long,
        value_name = "LABEL",
        display_order = 2,
        help = "How the operator is named to the agent; defaults to the operator id"
    )]
    pub operator_label: Option<String>,

    #[arg(
        long,
        value_name = "ID",
        display_order = 3,
        help = "The project the task runs in"
    )]
    pub project: String,

    #[arg(
        long,
        value_name = "AGENT",
        display_order = 4,
        help = "The agent harness, claude or pi; defaults to the project's or the settings'"
    )]
    pub agent: Option<String>,

    #[arg(
        long,
        value_name = "TEXT",
        display_order = 5,
        help = "What the task is asked to do"
    )]
    pub intent: String,

    #[arg(
        long,
        value_name = "ID",
        display_order = 6,
        help = "The caller's durable id for this delivery; include the source if you have more than one (for example `linear:<id>`). A retry under the same id and request returns the same task"
    )]
    pub delivery_id: String,
}

#[derive(Debug, Subcommand)]
pub enum StoreCommand {
    #[command(about = "Create the task tables in the configured Postgres database")]
    Init,
    #[command(hide = true, about = RECONCILE_ABOUT)]
    Reconcile {
        #[arg(
            long,
            value_name = "ID",
            help = "The invocation owner shown by store_busy that you have verified absent"
        )]
        owner: String,
        #[arg(long, help = "Confirm you have established the named holder is gone")]
        yes: bool,
    },
}

#[derive(Debug, Args)]
pub struct ReplyArgs {
    #[arg(long, value_name = "ID", display_order = 1)]
    pub task: String,

    #[arg(long, value_name = "ID", display_order = 2)]
    pub thread: String,

    #[arg(long, value_name = "TEXT", display_order = 3)]
    pub body: String,

    #[arg(long, value_name = "ID", display_order = 4)]
    pub reply_id: String,

    #[arg(
        long,
        value_name = "ID",
        display_order = 5,
        help = "The operator identity the reply is recorded under; it must own the task"
    )]
    pub operator: String,
}

const WORKER_MODE: &str =
    "Run altitude serve as a disposable host that runs one task's sandbox for a remote.";

pub(crate) const WORKER_GUIDE: &str = "\
A worker is a host a remote spawns for one task: the whole host is the sandbox, so
nothing inside it needs a nested isolation. The remote does not provision it
itself; it runs the scripts in serve.toml, which are handed:

  ALTITUDE_MASTER_TICKET   the address to dial (this worker's --master)
  ALTITUDE_WORKER_TOKEN    this host's own token (this worker's --token)
  ALTITUDE_WORKER_NAME     the name it registers under (this worker's --name)

To set workers up on a remote:

 1. Write a provision script that brings a machine up and starts a worker on it:
      altitude serve worker --master \"$ALTITUDE_MASTER_TICKET\" \\
        --token \"$ALTITUDE_WORKER_TOKEN\" --name \"$ALTITUDE_WORKER_NAME\"
    It exits 0 once that host can reach the remote. A worker refuses to run in a
    terminal, so a provision script cannot leave a person looking at a prompt.
 2. Write a deprovision script that destroys the host named by
    ALTITUDE_WORKER_NAME and exits 0 once it is gone.
 3. Point the remote's serve.toml at both, with the most it may run at once:
      [workers]
      provision = \"/etc/altitude/provision-worker.sh\"
      deprovision = \"/etc/altitude/deprovision-worker.sh\"
      max = 8

    For `altitude serve once`, optionally add:
      https_url = \"https://coordinator.example.com/worker\"

    This is the worker request endpoint, passed as ALTITUDE_MASTER_TICKET.
    It selects the HTTPS one-turn protocol instead of Iroh. The HTTP adapter
    accepts the worker grant and request and forwards a versioned JSON envelope
    to `altitude serve once --json`; it must preserve the native signed proof.
    The provision script starts the worker but does not wait for its turn to
    finish. Never expose an unauthenticated tick route.

    If your provision takes longer than the invocation, add an idempotent
    enqueue hook instead of waiting for it:
      enqueue = \"/etc/altitude/enqueue-worker.sh\"

    The tick commits the launch claim, runs the hook with the same environment
    as provision, and returns `provisioning` with a retry deadline. The hook
    must durably record the request, keyed on ALTITUDE_WORKER_NAME, and your
    queue consumer runs the provision script later. The worker's own callbacks
    then drive the turn. A delayed or failed provision is reported as
    provisioning, never as an active worker.
 4. Run it as an ordinary user, not root. The sandbox is an unprivileged user and
    mount namespace over the account's home, so the host needs unprivileged user
    namespaces (the kernel default on modern systems) and no more than that. Every
    step a profile or a project runs is in that account's view: it can write its home
    and the caches mounted there, and nothing under /usr or /etc — a step that reached
    for apt was doing work that belongs to the image.
 5. Stock the host image, because the host is the sandbox and the account can install
    nothing: what a task needs has to be here already.
      git, gh, openssh-client   the version-control profile checks for them
      python3                   the bridge altitude's tools arrive through
      the agent harness         or the network to fetch it
    The Dockerfile's worker target and compose.worker.example.yaml are a starting
    point.
 6. Say what the image is. Set ALTITUDE_WORKER_IMAGE to the image's own name.
    Each host builds its own installs layer - the agent harness, git and gh - the
    first time it runs a task. The name keys the project caches a host restores from
    its master, so a rebuilt image starts from its own rather than the one before.

A project's caches travel through the master: the host restores them from its master when
its sandbox starts, and leaves them there when the sandbox ends if the task changed
them. The task does not wait for that upload, but the host is destroyed only once it
finishes, for at most ten minutes.

The remote spawns a host when a task needs one and destroys it when the task ends.
Run this by hand only to debug a provision script.

The sandbox's own environment is fixed: PATH, HOME, SHELL and TERM are the guest's,
and the agent and project profiles add their own; nothing the execution host happens
to carry leaks in. To let a setup step or an agent see a variable this host holds —
SSH_AUTH_SOCK, a registry token — list its name in ALTITUDE_SANDBOX_ENV (comma- or
space-separated) in the worker's environment. Values are read when a command runs;
altitude itself writes them to none of its settings, checkpoints, sandbox records or
logs, but a command that receives one can read it and write it wherever its sandbox
reaches, and this host is a chroot rather than a security boundary against code that
chooses to exfiltrate. A name the guest already defines is ignored. A worker image that
used to rely on ambient inheritance must name here every variable it needs a step or
agent to see.";

#[derive(Debug, Args)]
pub struct WorkerArgs {
    #[arg(
        long,
        value_name = "TICKET",
        display_order = 1,
        help = "The coordinator's Iroh ticket or HTTPS worker endpoint, passed as ALTITUDE_MASTER_TICKET"
    )]
    pub master: String,

    #[arg(
        long,
        value_name = "TOKEN",
        display_order = 2,
        help = "This host's token: ALTITUDE_WORKER_TOKEN, or `altitude serve worker-token --name NAME [--https]` on the remote"
    )]
    pub token: String,

    #[arg(
        long,
        value_name = "NAME",
        display_order = 3,
        help = "The name this host was provisioned under"
    )]
    pub name: String,

    #[arg(
        long,
        display_order = 4,
        help = "Run even from a terminal, for debugging a provision script"
    )]
    pub yes: bool,
}

#[derive(Debug, Args)]
pub struct ConnectArgs {
    #[arg(value_enum)]
    pub tracker: Tracker,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum Tracker {
    Linear,
}

impl From<Tracker> for TrackerKind {
    fn from(tracker: Tracker) -> Self {
        match tracker {
            Tracker::Linear => Self::Linear,
        }
    }
}
