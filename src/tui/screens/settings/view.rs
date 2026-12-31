use crate::config::HttpsRemote;
use crate::{
    credentials::{Credential as NamedCredential, Service, Slot, host},
    project::GitIdentity,
    tui::{
        App,
        app::{CredentialStatus, RemoteStatus},
    },
};

use super::{
    pages::{hostname, public_account, tilde},
    panel::{Section, Setting},
    rows::{
        CredentialKind, CredentialRow, GitIdentityRow, ProjectDefaults, Row, RowKind,
        TrackerSummary, View, switch_row,
    },
};

impl App {
    pub(in crate::tui) fn settings_view(&self) -> View {
        let rows = match self.panel.section {
            Section::Agents | Section::VersionControl | Section::Trackers => {
                self.connector_rows(self.panel.section)
            }
            Section::Interface => vec![
                switch_row(Setting::KeyboardHints, self.shows_keyboard_hints()),
                switch_row(Setting::Animations, self.shows_animations()),
            ],
            Section::Projects => self
                .projects()
                .into_iter()
                .map(|project| {
                    let detail = project
                        .repository_display()
                        .unwrap_or_else(|| "no repository".to_owned());
                    Row {
                        label: project.name.clone(),
                        detail: Some(detail),
                        kind: RowKind::Project { project },
                    }
                })
                .collect(),
            Section::Remotes => self.remote_rows(),
        };
        // Named as the pages print them: one form for a credential everywhere, rather
        // than a page that has to describe what the list already decided.
        let credentials = self.described_credentials();
        let tracker_states = credentials
            .iter()
            .filter(|credential| {
                credential
                    .service()
                    .is_some_and(|service| service.slot() == Slot::Tracker)
            })
            .map(|credential| {
                (
                    credential.id.clone(),
                    self.tracker_state_for(&credential.id),
                )
            })
            .collect();
        View {
            rows,
            credentials,
            defaults: self.project_defaults(),
            tracker_states,
            profiles: self.profiles.clone(),
            base: self.base_description.clone(),
        }
    }

    pub(in crate::tui) fn project_defaults(&self) -> ProjectDefaults {
        let settings = self.settings_file.as_ref().map(|file| file.settings());
        ProjectDefaults {
            agent: settings
                .and_then(|settings| settings.default_credential(Slot::Agent))
                .map(str::to_owned),
            vcs: settings
                .and_then(|settings| settings.default_credential(Slot::VersionControl))
                .map(str::to_owned),
            tracker: settings
                .and_then(|settings| settings.default_credential(Slot::Tracker))
                .map(str::to_owned),
            git_identity: self.default_git_identity(),
        }
    }

    fn projects_bound_to(&self, id: &str, slot: Slot) -> Vec<String> {
        let fallback = self
            .settings_file
            .as_ref()
            .and_then(|file| file.settings().default_credential(slot));
        self.projects()
            .into_iter()
            .filter_map(|project| {
                let effective = match slot {
                    Slot::Agent => project.agent_credential.as_deref().or(fallback),
                    Slot::VersionControl => project.vcs_credential.as_deref().or(fallback),
                    Slot::Tracker => project
                        .tracker
                        .as_ref()
                        .and_then(|binding| binding.credential.as_deref().or(fallback)),
                };
                (effective == Some(id) && !project.name.trim().is_empty()).then_some(project.name)
            })
            .collect()
    }

    fn connector_rows(&self, section: Section) -> Vec<Row> {
        let mut rows = Vec::new();
        if section == Section::VersionControl {
            let default = self.default_git_identity();
            let saved = self.saved_git_identities();
            if let Some(git_identity) = default.clone()
                && !saved
                    .iter()
                    .any(|known| known.email.eq_ignore_ascii_case(&git_identity.email))
            {
                rows.push(self.git_identity_row(&git_identity, false, default.as_ref()));
            }
            for git_identity in &saved {
                rows.push(self.git_identity_row(git_identity, true, default.as_ref()));
            }
        }
        rows.extend(
            self.described_credentials()
                .into_iter()
                .filter_map(|credential| {
                    let service = credential.service()?;
                    (Some(service.slot()) == section.slot())
                        .then(|| self.credential_row(credential, service))
                }),
        );
        rows.extend(self.host_credential_rows(section));
        rows
    }

    fn host_credential_rows(&self, section: Section) -> Vec<Row> {
        host::credentials(&self.config, &self.settings_credentials())
            .into_iter()
            .filter(|host_credential| section.services().contains(&host_credential.service))
            .map(|host_credential| Row {
                label: format!(
                    "{} credential on this machine",
                    host_credential.service.label()
                ),
                detail: Some(format!(
                    "found at {}",
                    tilde(&host_credential.source.display().to_string())
                )),
                kind: RowKind::HostCredential(host_credential),
            })
            .collect()
    }

    fn git_identity_row(
        &self,
        git_identity: &GitIdentity,
        saved: bool,
        default: Option<&GitIdentity>,
    ) -> Row {
        let label = if git_identity.label.is_empty() {
            git_identity.name.clone()
        } else {
            git_identity.label.clone()
        };
        let is_default =
            default.is_some_and(|known| known.email.eq_ignore_ascii_case(&git_identity.email));
        let used_by = self
            .projects()
            .into_iter()
            .filter_map(|project| {
                let uses = match project.git_identity.as_ref() {
                    Some(bound) => bound.email.eq_ignore_ascii_case(&git_identity.email),
                    None => is_default,
                };
                (uses && !project.name.trim().is_empty()).then_some(project.name)
            })
            .collect();
        Row {
            label,
            detail: Some(format!("git: {}", git_identity.email)),
            kind: RowKind::GitIdentity(GitIdentityRow {
                label: git_identity.label.clone(),
                name: Some(git_identity.name.clone()),
                email: Some(git_identity.email.clone()),
                signing_key: git_identity.signing_key.clone(),
                signs_commits: git_identity.signing_key.is_some(),
                used_by,
                saved: saved.then(|| git_identity.clone()),
            }),
        }
    }

    fn credential_row(&self, credential: NamedCredential, service: Service) -> Row {
        let label = credential.label.clone();
        let id = credential.id;
        let (kind, status) = if service.slot() == Slot::Tracker {
            let state = self.tracker_state_for(&id);
            (
                CredentialKind::Tracker {
                    profile: id.clone(),
                    directory: self.config.profile_dir(&id).display().to_string(),
                    status: state,
                },
                state.summary().to_owned(),
            )
        } else {
            let status = self.credential_status.get(&id).cloned().unwrap_or_default();
            (
                CredentialKind::Profile {
                    profile: id.clone(),
                    directory: self.config.profile_dir(&id).display().to_string(),
                    status: status.clone(),
                },
                status.summary().to_owned(),
            )
        };
        let used_by = self.projects_bound_to(&id, service.slot());
        let account = match &kind {
            CredentialKind::Profile {
                status:
                    CredentialStatus::Checked {
                        signed_in: true,
                        output,
                    },
                ..
            } => public_account(&id, output),
            _ => None,
        };
        Row {
            label: label.clone(),
            detail: Some(format!(
                "{}: {}",
                service.label(),
                account.unwrap_or(status)
            )),
            kind: RowKind::Credential(CredentialRow {
                label,
                kind,
                used_by,
            }),
        }
    }

    fn installation_credential(&self) -> CredentialRow {
        let identity = self.config.identity();
        let hostname = hostname();
        CredentialRow {
            label: hostname.clone(),
            kind: CredentialKind::Installation {
                hostname,
                label: identity
                    .as_ref()
                    .map(|identity| identity.label.clone())
                    .unwrap_or_else(|error| format!("unreadable: {error}")),
                key: identity
                    .as_ref()
                    .map(|identity| identity.id.clone())
                    .unwrap_or_else(|error| format!("unreadable: {error}")),
                data_dir: self.config.data_dir().display().to_string(),
            },
            used_by: Vec::new(),
        }
    }

    pub(in crate::tui) fn configured_remotes(&self) -> Vec<String> {
        self.settings_file
            .as_ref()
            .map(|file| file.settings().remotes().to_vec())
            .unwrap_or_default()
    }

    fn remote_rows(&self) -> Vec<Row> {
        let installation = self.installation_credential();
        // This installation comes first: it is the identity a remote knows this
        // machine by.
        let detail = installation.summary().to_owned();
        let mut rows = vec![Row {
            label: installation.label.clone(),
            detail: Some(detail),
            kind: RowKind::Credential(installation),
        }];
        rows.extend(self.configured_remotes().into_iter().map(|address| {
            let https = HttpsRemote::from_address(&address);
            let remembered = if https.is_some() {
                None
            } else {
                self.remembered_keys
                    .iter()
                    .find(|key| key.address.eq_ignore_ascii_case(&address))
                    .cloned()
            };
            let status = self
                .remote_status
                .get(&address)
                .cloned()
                .unwrap_or(RemoteStatus::Unknown);
            let trackers = if https.is_some() {
                None
            } else {
                self.remote_trackers.get(&address).cloned()
            };
            // What this machine gives the remote's tracker work: the credential that
            // travels with the projects running there, and the team each project
            // claims. The remote holds the app; these are the other half of the
            // answer, and they are this machine's to know.
            let binding = if https.is_some() {
                None
            } else {
                self.tracker_binding(&address)
            };
            Row {
                // A name is what the remote called itself, so an address
                // that has never answered shows itself instead.
                label: match (&https, &remembered) {
                    (Some(remote), _) => remote.origin().to_owned(),
                    (None, Some(key)) => key.label.clone(),
                    (None, None) => address.clone(),
                },
                detail: Some(address.clone()),
                kind: RowKind::Remote {
                    sync: self.sync_for(&address),
                    address,
                    remembered,
                    status,
                    trackers,
                    binding,
                },
            }
        }));
        rows.extend(self.discovered_rows());
        rows
    }

    fn tracker_binding(&self, address: &str) -> Option<TrackerSummary> {
        let projects: Vec<_> = self
            .projects()
            .into_iter()
            .filter(|project| project.host.as_deref() == Some(address))
            .collect();
        let default = self
            .settings_file
            .as_ref()
            .and_then(|file| file.settings().default_credential(Slot::Tracker))
            .map(str::to_owned);
        let mut credentials: Vec<String> = Vec::new();
        let mut workspace = None;
        let mut teams = Vec::new();
        for project in &projects {
            let Some(binding) = &project.tracker else {
                continue;
            };
            if let Some(credential) = binding.credential.clone().or_else(|| default.clone()) {
                // The account says whose credential it is and which workspace it is
                // in; the label says what the operator called it. Both are read
                // here rather than asked over the network.
                let label = self
                    .settings_file
                    .as_ref()
                    .and_then(|file| file.settings().credential(&credential))
                    .map(|credential| credential.label.clone())
                    .unwrap_or_else(|| credential.clone());
                let account = self.profile_account(&credential);
                let shown = account
                    .as_ref()
                    .map(|account| account.display_name.clone())
                    .unwrap_or_else(|| label.clone());
                if !credentials.contains(&shown) {
                    credentials.push(shown);
                }
                // A name the credential adopted carries its own workspace —
                // `ada@acme` — so it answers the question an account recorded
                // before workspaces were fetched cannot.
                if workspace.is_none() {
                    workspace = account.and_then(|account| account.workspace).or_else(|| {
                        label
                            .split_once('@')
                            .map(|(_, workspace)| workspace.to_owned())
                    });
                }
            }
            teams.push((
                binding
                    .scope
                    .clone()
                    .unwrap_or_else(|| "whole account".to_owned()),
                project.name.clone(),
            ));
        }
        (!credentials.is_empty() || !teams.is_empty()).then_some(TrackerSummary {
            workspace,
            credentials,
            teams,
        })
    }

    fn discovered_rows(&self) -> Vec<Row> {
        let configured = self.configured_remotes();
        let mut discovered = self
            .discovered_remotes
            .values()
            .filter(|remote| {
                !configured
                    .iter()
                    .any(|address| address.eq_ignore_ascii_case(&remote.address))
                    && !self.remembered_keys.iter().any(|key| {
                        key.key == remote.id.to_string() && configured.contains(&key.address)
                    })
            })
            .cloned()
            .collect::<Vec<_>>();
        discovered.sort_by(|left, right| {
            left.label
                .cmp(&right.label)
                .then_with(|| left.address.cmp(&right.address))
        });
        discovered
            .into_iter()
            .map(|remote| Row {
                label: if remote.label.trim().is_empty() {
                    remote.address.clone()
                } else {
                    remote.label.clone()
                },
                detail: Some(if remote.compatibility.is_compatible() {
                    remote.address.clone()
                } else {
                    format!("{} · update required", remote.address)
                }),
                kind: RowKind::Discovered(remote),
            })
            .collect()
    }

    pub(in crate::tui) fn selected_row(&self) -> Option<Row> {
        self.settings_view()
            .rows
            .into_iter()
            .nth(self.panel.selected())
    }
}
