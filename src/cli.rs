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

const ONCE_MODE: &str = "Claim at most one task this machine may start, drive it and every turn it starts to a durable rest, print one line saying what happened, and exit. Ordinary admission stays off, so it starts nothing else. It runs this remote's own sandbox; a remote configured with [workers] is refused. 0 means the invocation completed — nothing was due, a task rested (including a failure it recorded), its next turn is already queued, or another owner settled it; 1 means it could not.";

const SERVE_AFTER_HELP: &str = "\
A remote can run work delegated from a task tracker. That needs, on this machine:
\x20 1. an OAuth application in the tracker, owned by whoever administers it here
\x20 2. an HTTPS address that reaches this machine, with a reverse proxy to the
\x20    tracker's webhook port (127.0.0.1:25849 by default)
\x20 3. the application installed once, by `altitude serve connect linear`

Without one, this remote still runs work sent from altitude, and reports through
each operator's own credential.

Set LOG_LEVEL=debug for detailed logs. Terminal colors are automatic; set NO_COLOR to disable them.";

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
    },
    Install,
    Uninstall,
    #[command(long_about = ONCE_MODE)]
    Once,
    #[command(long_about = STATE_MODE)]
    State(StateArgs),
    #[command(long_about = REPLY_MODE)]
    Reply(ReplyArgs),
    #[command(after_help = CONNECT_AFTER_HELP)]
    Connect(ConnectArgs),
    #[command(long_about = WORKER_MODE, after_help = WORKER_GUIDE)]
    Worker(WorkerArgs),
}

const WORKER_TOKEN_ABOUT: &str =
    "Print the token a host named NAME joins this remote with, for a host made outside it";

const STATE_MODE: &str = "Walk the pause -> reply -> resume journey once against the task store this remote's [store] selects, with no sandbox and no agent: claim a due task, record its start, and bring it to a rest. SQLite is the default; a Postgres store is opt-in. The opt-in store answers only the journey's operations: it cannot yet run an agent turn, serve the resident remote, show the task list, plan, threads or pull requests, sync a tracker, transfer a task between machines, or manage the worker fleet, so `serve` and `serve once` still read SQLite. Prints one line: idle, paused <task> <thread>, or completed <task>.";

const REPLY_MODE: &str = "Record an operator's reply in the task store this remote's [store] selects, without the interface. The reply id is the durable identity a retried caller keeps: an Iroh request id, or a hosted webhook's verified delivery id.";

#[derive(Debug, Args)]
pub struct StateArgs {
    #[arg(long, value_name = "ID", display_order = 1)]
    pub task: Option<String>,

    #[arg(long, value_enum, default_value_t = StateRest::Paused, display_order = 2)]
    pub rest: StateRest,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum StateRest {
    Paused,
    Completed,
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

    #[arg(long, value_name = "ID", display_order = 5)]
    pub operator: Option<String>,
}

const WORKER_MODE: &str =
    "Run altitude serve as a disposable host that runs one task's sandbox for a remote.";

// Shown as the worker subcommand's help, and printed by the worker itself when it
// is launched from a terminal, so that a stray invocation reads this rather than
// turning the machine it was typed on into a host.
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
Run this by hand only to debug a provision script.";

#[derive(Debug, Args)]
pub struct WorkerArgs {
    #[arg(
        long,
        value_name = "TICKET",
        display_order = 1,
        help = "The master's address ticket, from its worker settings or debug log"
    )]
    pub master: String,

    #[arg(
        long,
        value_name = "TOKEN",
        display_order = 2,
        help = "This host's token: ALTITUDE_WORKER_TOKEN, or `altitude serve worker-token --name NAME` on the remote"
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
