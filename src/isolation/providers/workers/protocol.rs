use serde::{Deserialize, Serialize};

use crate::isolation::{
    Command, CommandEvent, SandboxKind, SandboxOptions, TaskCapsule, VsockRoute,
};
use crate::project::Project;

pub(crate) const WORKER_ALPN: &[u8] = b"altitude/worker/2";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WorkerRequest {
    pub token: String,
    pub call: WorkerCall,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WorkerProfile {
    pub profile: String,
    pub files: Vec<(String, String)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) enum WorkerCall {
    // Make the one task sandbox this host was spawned for. The two profile ids
    // name the credentials to mount; the host rebuilds their recipes itself.
    Provision {
        id: String,
        capsule: Option<TaskCapsule>,
        project: Project,
        agent_profile: String,
        vcs_profile: String,
        vsock: Vec<VsockRoute>,
    },
    Create {
        id: String,
        options: SandboxOptions,
        kind: SandboxKind,
    },
    RunCommand {
        id: String,
        command: String,
    },
    Stop {
        id: String,
    },
    // A tree or a file moves as a stream on the same connection: the request names
    // the sandbox side, the bytes follow, and the reply says how it went.
    DeliverFile {
        id: String,
        guest_path: String,
    },
    DeliverFiles {
        id: String,
        root: String,
    },
    CollectFile {
        id: String,
        guest_path: String,
    },
    CollectFiles {
        id: String,
        root: String,
        excluded: Vec<String>,
    },
    // The whole workspace comes back as a stream. The host knows which tree is the
    // project checkout, because it was provisioned with the project. `Restore` is the
    // same bytes going the other way, onto a host that has just been provisioned.
    Capture {
        id: String,
    },
    Restore {
        id: String,
    },
    // A command sandbox a credential flow or a provider's read needs. The host
    // rebuilds the recipes from the pushed profiles, as `Provision` does.
    CredentialShell {
        id: String,
        layer_image: Option<String>,
        vsock: Vec<VsockRoute>,
        profile: String,
    },
    Watcher {
        id: String,
        project: Project,
    },
    // Answered once the sandbox is gone and the project cache it left is on the master or
    // has failed to be, so destroying the host after it cannot cut an upload short.
    Remove {
        id: String,
    },
    HasSandbox {
        id: String,
    },
    GuestFileExists {
        id: String,
        path: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) enum WorkerReply {
    // A provision is minutes of work on a host, and a host that says nothing for that
    // long cannot be told from one that died: it says what it is doing instead, and the
    // answer comes when there is one.
    Progress { label: String },
    // A line of this host's log, on its way to the master's: what a host has to say
    // about a failure in the middle of it is worth more than the failure alone.
    Log { line: String },
    // The host started a command and what follows on the stream is its output.
    Ready,
    Ok,
    // Bytes follow on the stream: a collected file or a tar of a collected tree,
    // and what the collecting machine counted.
    Blob { len: u64, files: u64, bytes: u64 },
    Bool(bool),
    Text(String),
    Failed(String),
}

impl WorkerReply {
    // What a host says on the way to its answer, never the answer itself.
    pub(crate) fn is_narration(&self) -> bool {
        matches!(self, Self::Progress { .. } | Self::Log { .. })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) enum CommandFrame {
    Drive(Command),
    Report(CommandEvent),
}
