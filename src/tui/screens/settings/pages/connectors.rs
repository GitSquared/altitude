use super::*;

use std::path::Path;

use crate::config::HttpsRemote;
use crate::{
    remote::{Phase, RemoteKey},
    tracker::TrackerKind,
    tui::{
        app::{CredentialStatus, RemoteStatus, Sync, TrackerState},
        widgets::progress,
    },
};

use crate::tui::screens::settings::rows::{CredentialKind, CredentialRow, GitIdentityRow};

pub(crate) fn profile_connector(
    title: String,
    purpose: &'static str,
    profile: &str,
    directory: &str,
    status: &CredentialStatus,
) -> Connector {
    let reach = match status {
        CredentialStatus::Checking => Reach::Asking,
        CredentialStatus::Checked {
            signed_in: true, ..
        }
        | CredentialStatus::Saved => Reach::On,
        // Not asked, or nothing to ask: neither is a sign-out.
        CredentialStatus::Checked {
            signed_in: false, ..
        }
        | CredentialStatus::Unknown
        | CredentialStatus::Unanswered => Reach::Off,
    };
    let word = status.summary();
    let note = matches!(status, CredentialStatus::Saved).then(|| {
        "A credential is saved on this machine. Nothing has been built here to ask the \
         tool whether it still works."
            .to_owned()
    });
    let account = match status {
        CredentialStatus::Checked {
            signed_in: true,
            output,
        } => public_account(profile, output),
        _ => None,
    };
    Connector {
        title,
        reach,
        status: word.to_owned(),
        status_value: None,
        account,
        note,
        action: matches!(
            status,
            CredentialStatus::Checked {
                signed_in: false,
                ..
            } | CredentialStatus::Unanswered
        )
        .then_some("Press ↩ to sign in."),
        purpose,
        used_by: None,
        fields: vec![("saved at", tilde(directory))],
    }
}

pub(crate) fn credential_connector(credential: &CredentialRow, expires: Option<&str>) -> Connector {
    let mut connector = match &credential.kind {
        CredentialKind::Installation {
            hostname,
            label,
            key,
            data_dir,
        } => Connector {
            title: format!("{hostname} (this machine)"),
            reach: Reach::On,
            status: "key".to_owned(),
            status_value: Some(short_key(key)),
            account: None,
            note: None,
            action: Some("Press ↩ to learn more about altitude remotes."),
            purpose: "How a remote recognises this installation. It travels with \
                      every task you delegate, and a remote you have used remembers it.",
            used_by: None,
            fields: vec![
                ("name", label.clone()),
                ("key", short_key(key)),
                ("state", tilde(data_dir)),
            ],
        },
        CredentialKind::Tracker {
            profile,
            directory,
            status,
        } => {
            let mut connector = tracker_connector(*status, Path::new(directory));
            connector.title = credential.label.clone();
            let _ = profile;
            connector
        }
        CredentialKind::Profile {
            profile,
            directory,
            status,
        } => profile_connector(
            credential.label.clone(),
            profile_purpose(profile),
            profile,
            directory,
            status,
        ),
    };
    if credential.profile().is_some() {
        connector.used_by = Some(credential.used_by.clone());
    }
    // The list says what a credential is and whether it is signed in; how long it lasts
    // belongs to the row an operator has opened, in the provider's own words.
    if let Some(expires) = expires {
        connector.fields.push(("expires", expires.to_owned()));
    }
    connector
}

pub(crate) fn git_connector(git_identity: &GitIdentityRow) -> Connector {
    let is_set = git_identity.is_set();
    let status = match (is_set, git_identity.signs_commits) {
        (true, true) => "configured · signing enabled",
        (true, false) => "configured · signing disabled",
        (false, _) => "not set",
    };
    Connector {
        title: if !git_identity.label.is_empty() {
            git_identity.label.clone()
        } else {
            git_identity
                .name
                .clone()
                .unwrap_or_else(|| "Git identity".to_owned())
        },
        reach: if is_set { Reach::On } else { Reach::Off },
        status: status.to_owned(),
        status_value: None,
        account: None,
        note: None,
        action: Some("Press ↩ to configure Git."),
        purpose: "The name, email, and signing key your tasks commit under, read from the \
                  version-control profile's git config.",
        used_by: Some(git_identity.used_by.clone()),
        fields: vec![
            (
                "name",
                git_identity.name.clone().unwrap_or_else(|| "—".to_owned()),
            ),
            (
                "email",
                git_identity.email.clone().unwrap_or_else(|| "—".to_owned()),
            ),
            (
                "signing",
                match (&git_identity.signing_key, git_identity.signs_commits) {
                    (Some(key), true) => key.clone(),
                    (Some(key), false) => format!("{key} (not used yet)"),
                    (None, _) => "—".to_owned(),
                },
            ),
        ],
    }
}

pub(crate) fn tracker_connector(state: TrackerState, profile_dir: &Path) -> Connector {
    let kind = TrackerKind::sole();
    let (reach, note, action) = match state {
        TrackerState::Connected => (
            Reach::On,
            Some(format!(
                "This account syncs to your remotes, and decides which machine receives \
                 an issue delegated in {tracker}.",
                tracker = kind.label()
            )),
            None,
        ),
        TrackerState::Connecting => (Reach::Asking, None, None),
        TrackerState::NotConnected => (Reach::Off, None, Some("Press ↩ to sign in.")),
    };
    let status = state.summary();
    Connector {
        title: kind.label().to_owned(),
        reach,
        status: status.to_owned(),
        status_value: None,
        account: None,
        note,
        action,
        purpose: kind.purpose(),
        used_by: None,
        fields: vec![("profile", tilde(&profile_dir.display().to_string()))],
    }
}

pub(crate) fn starting_up(phase: Option<&Phase>) -> String {
    match phase {
        Some(Phase::BaseImage {
            downloaded_bytes,
            total_bytes,
        }) if *total_bytes > 0 => {
            let percent = (downloaded_bytes.saturating_mul(100) / total_bytes).min(100);
            format!(
                "Downloading the base image · {percent}% of {}. A first start does this once, \
                 and every task after it starts quicker.",
                progress::amount(*total_bytes)
            )
        }
        Some(Phase::BaseImage { .. }) => "Downloading the base image. A first start does this \
             once, and every task after it starts quicker."
            .to_owned(),
        Some(Phase::BasePackages) => {
            "Installing the base tools. A first start installs them once.".to_owned()
        }
        Some(Phase::Project { .. }) => {
            "Building a project's environment. A first build installs its tools, so it takes \
             a while and is only done once."
                .to_owned()
        }
        Some(Phase::Runtime) => {
            "Installing what runs sandboxes here. A first start installs it once.".to_owned()
        }
        // An older remote does not say which part it is on.
        Some(Phase::Ready) | None => {
            "It is building what it needs to run a task. A first build installs the project's \
             tools, so it takes a while and is only done once."
                .to_owned()
        }
    }
}

pub(crate) fn remote_connector(
    title: String,
    address: &str,
    remembered: Option<&RemoteKey>,
    status: &RemoteStatus,
    sync: Sync,
) -> Connector {
    let https = HttpsRemote::from_address(address);
    let is_https = https.is_some();
    let (reach, word, note, action) = match status {
        RemoteStatus::Reached if is_https => (Reach::On, "connected", None, None),
        // Nothing of this machine's runs there, so nothing will ever be sent: a
        // word saying it is on its way is a wait that never ends.
        RemoteStatus::Reached if sync == Sync::NoProjects => (
            Reach::Off,
            "no projects yet",
            Some(
                "This machine runs none of your projects, so there is nothing to send it. \
                 Choose it as a project's host in Settings → Projects."
                    .to_owned(),
            ),
            None,
        ),
        // What it holds keeps until the task it is running there is gone.
        RemoteStatus::Reached if sync == Sync::UntilItsTaskEnds => (
            Reach::Off,
            "waiting for its task",
            Some(
                "One of your tasks is still running there, so what it needs to run stays \
                 until the task is gone."
                    .to_owned(),
            ),
            None,
        ),
        RemoteStatus::Reached if sync == Sync::Configuration => (
            Reach::Asking,
            "sending setup…",
            // What is actually sent: the projects that run on it, and the credentials
            // those projects use. Nothing else of this machine's goes.
            Some("Sending the projects that run there, and the credentials they use.".to_owned()),
            None,
        ),
        // One project's environment, which a first push builds from nothing. It is
        // this machine's own work being done over there, which is the wait the
        // words before it were too coarse to tell apart.
        RemoteStatus::Preparing(Some(Phase::Project { name })) => (
            Reach::Asking,
            "installing tools…",
            Some(format!(
                "Building {name}'s environment. A first build installs the project's tools, \
                 so it takes a while and is only done once."
            )),
            None,
        ),
        // It is starting itself up: installing what it needs and building the images tasks start from
        // before it can run anything. Nothing here is being sent anywhere, which is
        // the difference this word exists for.
        RemoteStatus::Preparing(phase) => (
            Reach::Asking,
            "starting up…",
            Some(starting_up(phase.as_ref())),
            None,
        ),
        RemoteStatus::Reached => (Reach::On, "synced", None, None),
        RemoteStatus::Asking => (Reach::Asking, "connecting…", None, None),
        RemoteStatus::Syncing => (
            Reach::Asking,
            "sending setup…",
            Some("Sending the projects that run there, and the credentials they use.".to_owned()),
            None,
        ),
        RemoteStatus::Changed => (
            Reach::Off,
            "disconnected",
            Some("It is not the machine this client knew.".to_owned()),
            Some("Press ↩ to trust its new key."),
        ),
        RemoteStatus::Incompatible { local, remote } => (
            Reach::Off,
            "update required",
            Some(format!(
                "This machine runs altitude v{local}; {title} runs v{remote}."
            )),
            Some("Update both machines to the same version."),
        ),
        RemoteStatus::Silent(reason) => (
            Reach::Off,
            "disconnected",
            // The reason is a sentence of its own: a machine that refused the
            // configuration did answer, so the line says what happened rather
            // than guessing that nothing came back.
            Some(format!("{reason}.")),
            Some("Press ↩ to try again."),
        ),
        RemoteStatus::Unknown => (
            Reach::Off,
            "disconnected",
            None,
            Some("Press ↩ to reach it."),
        ),
    };
    // Its own name is the row's title, and its key is what this client
    // remembers: neither is an account of ours, so the status line says nothing
    // "as".
    let mut fields = vec![("address", address.to_owned())];
    if let Some(https) = https {
        fields = vec![
            ("endpoint", https.origin().to_owned()),
            ("coordinator", short_key(&https.coordinator().to_string())),
        ];
    } else {
        match remembered {
            Some(key) => {
                fields.push(("key", short_key(&key.key)));
                fields.push(("version", key.version.clone()));
                fields.push(("met", met_ago(key.seen_at_ms)));
            }
            None => fields.push(("key", "never met".to_owned())),
        }
    }
    Connector {
        title,
        reach,
        status: word.to_owned(),
        status_value: None,
        account: None,
        note,
        action,
        purpose: "A machine that keeps running your tasks after you close altitude, so work \
                  carries on while you are away. Yours alone, or shared with a team.",
        used_by: None,
        fields,
    }
}
