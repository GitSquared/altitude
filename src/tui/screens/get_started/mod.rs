use std::{mem, slice};

use crossterm::event::{KeyCode, MouseEvent};
use ratatui::layout::Rect;

use crate::{
    agent::AgentKind,
    tracker::TrackerKind,
    tui::{
        app::{CredentialStatus, TrackerState},
        popups::repositories::Repositories,
        widgets::{
            chrome::Hint,
            focus::FocusRing,
            select::{self, Menu, Offer, Pointer, Select},
            text::Field,
        },
    },
    vcs::{Repository, VcsProviderKind},
};

use super::settings::GitIdentityRow;

const CARD_WIDTH: u16 = 80;

const LABEL_WIDTH: usize = 15;

const ACTION_WIDTH: usize = 16;

const HELP_ROWS: u16 = 6;

mod draw;
mod rows;

pub use draw::draw;
use rows::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Marker {
    Done,
    Blocking,
    Unset,
    Question,
}

impl Marker {
    fn glyph(self) -> &'static str {
        match self {
            Self::Done => "✓",
            Self::Blocking => "●",
            Self::Unset => "○",
            Self::Question => "?",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Name,
    Agent,
    VersionControl,
    GitIdentity,
    Tracker,
    Remote,
    Ready,
    Settings,
}

#[derive(Clone)]
pub struct RemoteOffer {
    pub label: String,
    pub address: String,
}

#[derive(Clone)]
pub struct SetupState {
    pub agent: Option<AgentKind>,
    pub agent_status: CredentialStatus,
    pub vcs: VcsProviderKind,
    pub vcs_status: CredentialStatus,
    pub vcs_listing: bool,
    pub repository: Option<String>,
    pub host: Option<String>,
    pub offer: Option<RemoteOffer>,
    pub tracker: TrackerState,
    pub git_identity: GitIdentityRow,
    pub has_key: bool,
}

pub struct GitIdentityEditor {
    pub open: bool,
    pub name: Field,
    pub email: Field,
    pub signs_commits: bool,
    pub field: GitIdentityEditorField,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum GitIdentityEditorField {
    Name,
    Email,
    Sign,
    Key,
}

const GIT_IDENTITY_EDITOR_FIELDS: [GitIdentityEditorField; 4] = [
    GitIdentityEditorField::Name,
    GitIdentityEditorField::Email,
    GitIdentityEditorField::Sign,
    GitIdentityEditorField::Key,
];

impl GitIdentityEditor {
    fn from(git_identity: &GitIdentityRow) -> Self {
        Self {
            open: false,
            name: Field::with(git_identity.name.as_deref().unwrap_or_default()),
            email: Field::with(git_identity.email.as_deref().unwrap_or_default()),
            signs_commits: git_identity.signs_commits,
            field: GitIdentityEditorField::Name,
        }
    }

    pub fn reload(&mut self, git_identity: &GitIdentityRow) {
        *self = Self::from(git_identity);
    }

    pub fn move_focus(&mut self, forward: bool) {
        let at = GIT_IDENTITY_EDITOR_FIELDS
            .iter()
            .position(|field| *field == self.field)
            .unwrap_or(0);
        let next = if forward {
            (at + 1) % GIT_IDENTITY_EDITOR_FIELDS.len()
        } else {
            (at + GIT_IDENTITY_EDITOR_FIELDS.len() - 1) % GIT_IDENTITY_EDITOR_FIELDS.len()
        };
        self.field = GIT_IDENTITY_EDITOR_FIELDS[next];
    }

    pub fn takes_text(&self) -> bool {
        matches!(
            self.field,
            GitIdentityEditorField::Name | GitIdentityEditorField::Email
        )
    }
}

pub struct GetStarted {
    pub focus: Focus,
    // Rebuilt by every draw, so it describes the card on screen rather than the
    // card as it was when someone last edited a constant beside it.
    focus_ring: FocusRing<Focus>,
    pub name: Field,
    pub name_editing: bool,
    pub agent: Select<AgentKind>,
    pub vcs: Select<VcsProviderKind>,
    pub tracker: Select<TrackerKind>,
    pub repository: Select<Repository>,
    pub git_identity_editor: GitIdentityEditor,
    pub repositories: Option<Repositories>,
    // Rebuilt by every draw, so a click lands on the row that was drawn there
    // rather than on the card as it was when a constant beside it last moved.
    hits: Vec<(Rect, Focus)>,
    list_rows: Vec<(Rect, usize)>,
}

impl GetStarted {
    pub fn new(
        name: &str,
        agent: Option<AgentKind>,
        repository: Option<&str>,
        cached_repositories: &[Repository],
        git_identity: &GitIdentityRow,
        agents: &[AgentKind],
    ) -> Self {
        let chosen = agent
            .and_then(|chosen| agents.iter().position(|candidate| *candidate == chosen))
            .unwrap_or(0);
        let focus = if name.trim().is_empty() {
            Focus::Name
        } else if agent.is_none() {
            Focus::Agent
        } else if repository.is_none() {
            Focus::VersionControl
        } else {
            Focus::Ready
        };
        Self {
            focus,
            focus_ring: FocusRing::default(),
            name: Field::with(name),
            name_editing: false,
            git_identity_editor: GitIdentityEditor::from(git_identity),
            repositories: None,
            hits: Vec::new(),
            list_rows: Vec::new(),
            agent: Select::new(
                "agent",
                agents
                    .iter()
                    .copied()
                    .map(|kind| Offer::new(kind, kind.to_string()))
                    .collect(),
                chosen,
            ),
            vcs: Select::new(
                "version control",
                VcsProviderKind::ALL
                    .iter()
                    .copied()
                    .map(|kind| Offer::new(kind, kind.label()))
                    .collect(),
                0,
            ),
            tracker: Select::new(
                "task tracker",
                TrackerKind::ALL
                    .iter()
                    .copied()
                    .map(|kind| Offer::new(kind, kind.label()))
                    .collect(),
                0,
            ),
            repository: repository_select(cached_repositories, repository),
        }
    }

    pub fn move_focus(&mut self, forward: bool) {
        self.focus = self.focus_ring.next(self.focus, forward);
    }

    pub fn is_typing(&self) -> bool {
        self.name_editing
            || (self.git_identity_editor.open && self.git_identity_editor.takes_text())
            || self.agent.is_filtering()
            || self.vcs.is_filtering()
            || self.tracker.is_filtering()
            || self
                .repositories
                .as_ref()
                .is_some_and(|browser| browser.select.is_filtering())
    }

    pub fn choose_repository(&mut self, repository: &Repository) {
        self.repository = repository_select(slice::from_ref(repository), Some(&repository.url));
    }

    pub(in crate::tui) fn hit(&self, column: u16, row: u16) -> Option<Focus> {
        self.hits.iter().find_map(|(area, focus)| {
            (column >= area.x && column < area.right() && row >= area.y && row < area.bottom())
                .then_some(*focus)
        })
    }

    fn open_list(&mut self) -> Option<&mut dyn Menu> {
        select::opened([
            &mut self.agent as &mut dyn Menu,
            &mut self.vcs,
            &mut self.tracker,
        ])
    }

    // What an event says to the list the card has open, in keys: a click on a row
    // is that row's press, and a click that misses the list is the escape that
    // leaves it. The wheel only moves the list, and says nothing back.
    pub(in crate::tui) fn list_mouse(&mut self, mouse: MouseEvent) -> Option<KeyCode> {
        let rows = mem::take(&mut self.list_rows);
        let Some(list) = self.open_list() else {
            self.list_rows = rows;
            return None;
        };
        let key = match list.pointer(mouse, &rows) {
            Pointer::Row => Some(KeyCode::Enter),
            Pointer::Wheel => None,
            Pointer::Away => Some(KeyCode::Esc),
        };
        self.list_rows = rows;
        key
    }

    pub fn reset_name(&mut self, name: &str) {
        self.name = Field::with(name);
    }

    pub fn hints(&self, setup: &SetupState) -> Vec<Hint> {
        if self.git_identity_editor.open {
            return match self.git_identity_editor.field {
                GitIdentityEditorField::Name | GitIdentityEditorField::Email => vec![
                    Hint::new("type", "the value"),
                    Hint::new("tab", "next"),
                    Hint::new("↩", "save"),
                    Hint::new("esc", "save and leave"),
                ],
                GitIdentityEditorField::Sign => vec![
                    Hint::new("↩", "turn it on or off"),
                    Hint::new("tab", "next"),
                    Hint::new("esc", "save and leave"),
                ],
                GitIdentityEditorField::Key => vec![
                    Hint::new("↩", "show or make the key"),
                    Hint::new("tab", "next"),
                    Hint::new("esc", "save and leave"),
                ],
            };
        }
        if let Some(browser) = &self.repositories {
            return browser.select.hints();
        }
        if self.agent.is_open() {
            return self.agent.hints();
        }
        if self.vcs.is_open() {
            return self.vcs.hints();
        }
        if self.tracker.is_open() {
            return self.tracker.hints();
        }
        if self.name_editing {
            return vec![
                Hint::new("type", "the name"),
                Hint::new("↩", "save"),
                Hint::new("esc", "save and leave"),
            ];
        }
        if self.focus == Focus::Name {
            return vec![Hint::new("↩", "edit the name"), Hint::new("j/k", "move")];
        }
        let mut hints = vec![Hint::new("j/k", "move")];
        match self.focus {
            Focus::Agent => match setup.agent {
                Some(_) => {
                    hints.insert(0, Hint::new("↩", "sign in"));
                    hints.insert(1, Hint::new("space", "change"));
                }
                None => hints.insert(0, Hint::new("↩", "choose")),
            },
            Focus::VersionControl => {
                hints.insert(
                    0,
                    Hint::new(
                        "↩",
                        if signed_in(&setup.vcs_status) {
                            "choose repository"
                        } else {
                            "choose provider"
                        },
                    ),
                );
            }
            Focus::GitIdentity => hints.insert(0, Hint::new("↩", "edit")),
            Focus::Tracker => hints.insert(
                0,
                Hint::new(
                    "↩",
                    if setup.tracker == TrackerState::Connected {
                        "manage"
                    } else {
                        "connect"
                    },
                ),
            ),
            Focus::Remote => {
                if setup.host.is_none() && setup.offer.is_some() {
                    hints.insert(0, Hint::new("↩", "add it"));
                }
            }
            Focus::Ready => hints.insert(
                0,
                Hint::new(
                    "↩",
                    if ready(setup, &self.name) {
                        "start"
                    } else {
                        "not yet"
                    },
                ),
            ),
            Focus::Settings => hints.insert(0, Hint::new("↩", "open settings")),
            Focus::Name => {}
        }
        hints
    }
}

pub fn ready(setup: &SetupState, name: &Field) -> bool {
    !name.is_blank()
        && setup.agent.is_some()
        && signed_in(&setup.agent_status)
        && setup.repository.is_some()
        && signed_in(&setup.vcs_status)
        && setup.git_identity.is_set()
}

pub fn signed_in(status: &CredentialStatus) -> bool {
    matches!(
        status,
        CredentialStatus::Checked {
            signed_in: true,
            ..
        } | CredentialStatus::Saved
    )
}
