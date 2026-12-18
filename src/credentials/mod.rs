mod files;
pub mod freshness;
pub mod host;
pub mod keeper;
mod model;
mod shell;

use std::time::Duration;

use tokio::sync::{Mutex as AsyncMutex, watch};

use std::{
    collections::HashMap,
    error::Error,
    fmt, fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::process::Command;
use tokio::time::timeout;

use crate::vcs;

pub use model::{Credential, Service, Slot, agent_of, describe, new_id};

#[derive(Clone, Debug)]
pub enum Renewal {
    Renewed,
    // A caller asked under the lock and found the deadline had already moved.
    NotDue,
    NothingToRenew,
    // The profile's sign-in file is not there: there is no grant to refresh.
    NoSignIn,
    // The harness ran and was refused, or could not be run at all.
    Refused(String),
    // The harness ran and exited zero without moving the deadline.
    Unchanged,
}

// One renewal per profile at a time, however many callers want it: a timer and a
// task start asking at the same moment is one sandbox, not two. The lock is keyed by
// the profile so two different profiles still renew together.
#[derive(Clone, Default)]
struct RenewalGuards(Arc<Mutex<HashMap<String, Arc<AsyncMutex<()>>>>>);

impl RenewalGuards {
    fn for_profile(&self, profile: &str) -> Arc<AsyncMutex<()>> {
        let mut guards = self.0.lock().expect("renewal guards poisoned");
        Arc::clone(guards.entry(profile.to_owned()).or_default())
    }
}
pub use shell::{
    CredentialShell, CredentialShellCancel, CredentialShellEvent, credential_shell_id,
};

use crate::{
    agent::{AgentChannels, AgentEngines},
    config::Config,
    isolation::{
        CredentialSandbox, GuestPath, HarnessRun, IsolationEngine, IsolationError, IsolationStatus,
        PortRelays, ProfileRecipe, ProfileSummary, SignInCopy, Unwatched, mounts, renew_sign_in,
    },
    project::Project,
};

pub struct CredentialAnswer {
    pub signed_in: bool,
    pub output: String,
    pub is_verified: bool,
}

#[derive(Debug)]
pub enum CredentialsError {
    Isolation(IsolationError),
    Refused(String),
}

impl fmt::Display for CredentialsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Isolation(error) => error.fmt(formatter),
            Self::Refused(error) => formatter.write_str(error),
        }
    }
}

impl Error for CredentialsError {}

#[derive(Clone)]
pub struct Credentials<E> {
    isolation: E,
    config: Config,
    agents: AgentEngines,
    channels: AgentChannels,
    relays: PortRelays,
    renewals: RenewalGuards,
    // Recipes a test put in place of the real ones, so a scripted provider does not
    // have to install anything on the machine to answer for a profile.
    #[cfg(any(test, debug_assertions, feature = "testkit"))]
    overrides: HashMap<String, ProfileRecipe>,
}

impl<E> Credentials<E> {
    pub fn config(&self) -> &Config {
        &self.config
    }
}

impl<E> Credentials<E>
where
    E: IsolationEngine + Clone,
{
    pub fn new(isolation: E, config: Config, agents: AgentEngines, relays: PortRelays) -> Self {
        Self {
            isolation,
            channels: AgentChannels::new(config.agent_channel_dir()),
            relays,
            config,
            agents,
            renewals: RenewalGuards::default(),
            #[cfg(any(test, debug_assertions, feature = "testkit"))]
            overrides: HashMap::new(),
        }
    }

    // The same credentials, scoped to the operator whose profiles this machine holds:
    // a remote keeps each operator's sign-in under its own directory, and a renewal
    // has to read and write the one that operator's next task mounts.
    pub fn for_operator(&self, owner: &str) -> Result<Self, CredentialsError> {
        // A machine that holds one operator's profiles is not split by operator; the
        // isolation engine says the same thing, and the two have to agree.
        if !self.config.serves_operators() {
            return Ok(self.clone());
        }
        Ok(Self {
            isolation: self
                .isolation
                .for_operator(owner)
                .map_err(CredentialsError::Isolation)?,
            config: self
                .config
                .for_operator(owner)
                .map_err(|error| CredentialsError::Refused(error.to_string()))?,
            ..self.clone()
        })
    }

    #[cfg(any(test, debug_assertions, feature = "testkit"))]
    pub(crate) fn override_recipe(&mut self, profile: &str, recipe: ProfileRecipe) {
        self.overrides.insert(profile.to_owned(), recipe);
    }
}

impl<E> Credentials<E>
where
    E: IsolationEngine + Clone,
{
    pub fn summary(&self, profile: &str) -> Option<ProfileSummary> {
        let recipe = self.recipe(profile).ok()?;
        Some(ProfileSummary {
            profile: recipe.profile.clone(),
            display: recipe.display,
            sign_in: recipe.sign_in,
            sign_in_command: recipe.sign_in_command,
            expires: expiry_of(self, &recipe.profile),
        })
    }
}

// A profile's recipe is built from the profile id and this build's providers, not
// from an operator's settings, so a machine that holds the profile's files can
// rebuild it from the id alone.
pub(crate) fn profile_recipe(
    profile: &str,
    agents: &AgentEngines,
) -> Result<ProfileRecipe, CredentialsError> {
    if let Some(recipe) = mounts::every(agents)
        .into_iter()
        .find(|recipe| recipe.profile == profile)
    {
        return Ok(recipe);
    }
    let service = Service::from_id(profile).ok_or_else(|| {
        CredentialsError::Refused(format!(
            "no profile recipe for {profile}; nothing can sign it in"
        ))
    })?;
    let mut recipe = match service {
        Service::Agent(kind) => agents.engine(kind).profile_recipe(),
        Service::VersionControl(kind) => vcs::profile_recipe(kind),
        Service::Tracker(_) => {
            return Err(CredentialsError::Refused(format!(
                "{profile} is a host-side credential, not a sandbox profile"
            )));
        }
    };
    recipe.profile = profile.to_owned();
    Ok(recipe)
}

impl<E> Credentials<E>
where
    E: IsolationEngine + Clone + 'static,
{
    pub fn is_build_ready(&self, profile: &str) -> bool {
        self.credential_build(profile)
            .is_ok_and(|(_, layer_image)| layer_image.is_some())
    }

    pub async fn answers(
        &self,
        mut profiles: Vec<String>,
    ) -> Result<Vec<(String, CredentialAnswer)>, CredentialsError> {
        profiles.sort_unstable();
        // Two credentials of one service mount the same guest paths, so they
        // cannot share a check sandbox. Different services can, which keeps the
        // common page to one build.
        let mut by_service: Vec<(Option<Service>, Vec<String>)> = Vec::new();
        for profile in profiles {
            let service = Service::from_id(&profile);
            if let Some((_, group)) = by_service.iter_mut().find(|(known, _)| *known == service) {
                group.push(profile);
            } else {
                by_service.push((service, vec![profile]));
            }
        }
        let mut batches = Vec::new();
        let mut shared = Vec::new();
        for (_, group) in by_service {
            if group.len() == 1 {
                shared.extend(group);
            } else {
                batches.extend(group.into_iter().map(|profile| vec![profile]));
            }
        }
        if !shared.is_empty() {
            batches.push(shared);
        }
        let mut answers = Vec::new();
        for batch in batches {
            answers.extend(self.answer_batch(batch).await?);
        }
        answers.sort_by(|left, right| left.0.cmp(&right.0));
        Ok(answers)
    }

    // Whether a profile is worth renewing right now, decided under the same lock that
    // renews it: a caller that waited while another renewed sees the new deadline and
    // does nothing. The lock is what keeps a timer and a task start from making two
    // sandboxes for one sign-in.
    pub async fn renew_if_due(&self, profile: &str) -> Result<Renewal, CredentialsError> {
        if !self.can_renew(profile) {
            return Ok(Renewal::NothingToRenew);
        }
        let guard = self.renewals.for_profile(profile);
        let _held = guard.lock().await;
        let Some(expiry) = self.sign_in_expiry(profile).map(freshness::Expiry::new) else {
            return Ok(Renewal::NoSignIn);
        };
        if !expiry.is_due() {
            return Ok(Renewal::NotDue);
        }
        self.renew_now(profile).await
    }

    // A sign-in is renewed by the harness that owns it. Where this machine has that
    // harness it could run it here, but altitude does not ask an operator's machine to
    // provide one: the renewal runs in a sandbox, which is where a harness lives when the
    // machine has none — and on a remote whose isolation is workers, that sandbox is a
    // worker, spawned for this and gone after.
    async fn renew_now(&self, profile: &str) -> Result<Renewal, CredentialsError> {
        let recipe = self.recipe(profile)?;
        // Whether a credential can renew itself is the harness's business, not this
        // layer's: the one that can is asked for the command, and the ones that cannot
        // say nothing.
        let Some(command) = recipe.sign_in_renewal else {
            return Ok(Renewal::NothingToRenew);
        };
        let before = self.sign_in_expiry(profile);
        if before.is_none() {
            return Ok(Renewal::NoSignIn);
        }
        let recipes = vec![recipe.clone()];
        // A sandbox is only handed out for a layer that exists, so a machine that has
        // never built this profile's harness gets one built first.
        let mut layer_image = self
            .isolation
            .project_layer_image(Project::profile_build(), recipes.clone());
        if layer_image.is_none() {
            let (quiet, _) = watch::channel(IsolationStatus::Starting);
            self.isolation.prepare(&quiet).await.ok();
            layer_image = self
                .isolation
                .project_layer_image(Project::profile_build(), recipes.clone());
        }
        // The sign-in files the provider names are what a renewal has to keep: they come
        // back out of the sandbox into the directory this machine owns the profile in.
        let take_back = recipes
            .first()
            .and_then(|recipe| recipe.directories.first())
            .map(|directory| match directory.guest_path {
                GuestPath::Absolute(root) | GuestPath::HomeRelative(root) => root.to_owned(),
            })
            .map(|root| {
                recipe
                    .sign_in_files
                    .iter()
                    .map(|name| {
                        (
                            format!("{root}/{name}"),
                            renewed_sign_in_path(&self.config, profile, name),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let sandbox = CredentialSandbox {
            id: renewal_id(&self.config, profile),
            recipes,
            layer_image,
            vsock: Vec::new(),
            sign_in_copy: SignInCopy::DueNow,
        };
        let harness_run = renew_sign_in(
            &self.isolation,
            sandbox,
            command.to_owned(),
            take_back,
            &Unwatched,
        )
        .await
        .map_err(CredentialsError::Isolation)?;
        self.adopt_renewed_sign_in(profile, &recipe);
        // What the command said about itself is not the question. The profile's own file
        // is: a renewal that does not push the deadline later has not renewed anything.
        // Claude writes a deadline of zero into a sign-in it failed to refresh, and on a
        // machine that mounts the profile that lands in the operator's own copy.
        let is_later = matches!(
            (self.sign_in_expiry(profile), before),
            (Some(after), Some(before)) if after > before
        );
        if !is_later {
            return Ok(match harness_run {
                HarnessRun::Exited(0) => Renewal::Unchanged,
                HarnessRun::Exited(_) => {
                    Renewal::Refused("its harness refused to renew; a sign-in is needed".to_owned())
                }
                HarnessRun::CouldNotRun => {
                    Renewal::Refused("its harness could not be run to renew".to_owned())
                }
            });
        }
        Ok(Renewal::Renewed)
    }

    // The one way a renewal's files replace the profile's: only a sign-in that can still
    // renew and lasts longer than the one here. Anything else coming back would leave this
    // machine holding a refresh that was already spent, or none at all.
    fn adopt_renewed_sign_in(&self, profile: &str, recipe: &ProfileRecipe) {
        let directory = self.config.profile_dir(profile);
        let renewed_path = |name: &str| renewed_sign_in_path(&self.config, profile, name);
        let read = |path: &Path| fs::read_to_string(path).ok();
        let deadline_of =
            |path: &Path| read(path).and_then(|contents| (recipe.read_sign_in_expiry?)(&contents));
        let can_renew = |path: &Path| match (recipe.sign_in_without_renewal, read(path)) {
            (Some(without_renewal), Some(contents)) => {
                without_renewal(&contents).is_some_and(|stripped| stripped != contents)
            }
            (None, contents) => contents.is_some(),
            (Some(_), None) => false,
        };
        let is_better = recipe.sign_in_file.is_some_and(|name| {
            let renewed = renewed_path(name);
            can_renew(&renewed)
                && match (deadline_of(&renewed), deadline_of(&directory.join(name))) {
                    (Some(renewed), Some(here)) => renewed > here,
                    (Some(_), None) => true,
                    _ => false,
                }
        });
        for name in recipe.sign_in_files {
            let renewed = renewed_path(name);
            if !renewed.exists() {
                continue;
            }
            if is_better && fs::rename(&renewed, directory.join(name)).is_ok() {
                continue;
            }
            let _ = fs::remove_file(&renewed);
        }
    }

    async fn answer_batch(
        &self,
        profiles: Vec<String>,
    ) -> Result<Vec<(String, CredentialAnswer)>, CredentialsError> {
        let mut answers = Vec::new();
        for profile in profiles {
            let recipe = self.recipe(&profile)?;
            let directory = self.profile_directory(&profile);
            let check = Command::new("/bin/sh")
                .arg("-c")
                .arg(recipe.status_command)
                .current_dir(&directory)
                .env("HOME", &directory)
                .env("CLAUDE_CONFIG_DIR", &directory)
                .output();
            let answer = match timeout(CHECK_PATIENCE, check).await {
                Ok(Ok(output)) if output.status.code() == Some(SHELL_COMMAND_NOT_FOUND) => {
                    self.saved_credential(&profile)
                }
                Ok(Ok(output)) => CredentialAnswer {
                    signed_in: output.status.success(),
                    output: String::from_utf8_lossy(&output.stdout).trim().to_owned(),
                    is_verified: true,
                },
                // A check that will not run says nothing about the files it was meant to
                // read, so the answer falls back to what they are.
                _ => self.saved_credential(&profile),
            };
            // A status check reads whether a sign-in is there, not whether it still works.
            let answer = if answer.signed_in && self.sign_in_has_ended(&profile) {
                CredentialAnswer {
                    signed_in: false,
                    output: "the sign-in has ended; sign in again".to_owned(),
                    is_verified: true,
                }
            } else {
                answer
            };
            answers.push((profile, answer));
        }
        Ok(answers)
    }

    pub fn forget(&self, profile: &str) -> Result<(), CredentialsError> {
        files::forget(&self.profile_directory(profile), profile).map_err(CredentialsError::Refused)
    }

    fn credential_build(
        &self,
        profile: &str,
    ) -> Result<(Vec<ProfileRecipe>, Option<String>), CredentialsError> {
        let recipes = vec![self.recipe(profile)?];
        let layer_image = self
            .isolation
            .project_layer_image(Project::profile_build(), recipes.clone());
        Ok((recipes, layer_image))
    }

    fn saved_credential(&self, profile: &str) -> CredentialAnswer {
        let signed_in = files::has_saved_credential(&self.profile_directory(profile), profile);
        CredentialAnswer {
            signed_in,
            output: if signed_in {
                "a saved credential is here".to_owned()
            } else {
                String::new()
            },
            is_verified: false,
        }
    }

    fn profile_directory(&self, profile: &str) -> PathBuf {
        self.config.profile_dir(profile)
    }
}

// For files that have travelled instead of staying on this machine: a host is handed a
// profile's files, and asking whether they still work uses the provider that made them.
pub fn freshness_of(
    profile: &str,
    agents: &AgentEngines,
    files: &[(String, String)],
) -> Option<freshness::Expiry> {
    let recipe = profile_recipe(profile, agents).ok()?;
    let file = recipe.sign_in_file?;
    let contents = files
        .iter()
        .find(|(path, _)| path.ends_with(file))
        .map(|(_, contents)| contents.as_str())?;
    (recipe.read_sign_in_expiry?)(contents).map(freshness::Expiry::new)
}

// Read from the directory the operator's copy lives in, so the list says the same thing
// the check would find out later.
fn expiry_of(credentials: &Credentials<impl IsolationEngine>, profile: &str) -> Option<String> {
    credentials
        .sign_in_expiry(profile)
        .map(freshness::Expiry::new)
        .map(|expiry| {
            expiry.describe(
                credentials.can_renew(profile),
                credentials.sign_in_renewable_until(profile),
            )
        })
}

impl<E: IsolationEngine> Credentials<E> {
    pub(crate) fn recipe(&self, profile: &str) -> Result<ProfileRecipe, CredentialsError> {
        #[cfg(any(test, debug_assertions, feature = "testkit"))]
        if let Some(recipe) = self.overrides.get(profile) {
            return Ok(recipe.clone());
        }
        profile_recipe(profile, &self.agents)
    }

    // Whether using the sign-in can still extend it: the provider has a way, and the
    // sign-in has not passed the last moment that way works.
    pub fn can_renew(&self, profile: &str) -> bool {
        self.recipe(profile)
            .is_ok_and(|recipe| recipe.sign_in_renewal.is_some())
            && self
                .sign_in_renewable_until(profile)
                .is_none_or(|until| until > freshness::now_ms())
    }

    // Spent, and nothing this machine can do brings it back: only signing in again does.
    pub fn sign_in_has_ended(&self, profile: &str) -> bool {
        self.sign_in_expiry(profile)
            .is_some_and(|expires_at| expires_at <= freshness::now_ms())
            && !self.can_renew(profile)
    }

    // What this profile's own provider says about the sign-in in it: the file it keeps, and
    // the deadline inside it. The credential layer carries the answer and nothing else.
    pub fn sign_in_expiry(&self, profile: &str) -> Option<i64> {
        let recipe = self.recipe(profile).ok()?;
        (recipe.read_sign_in_expiry?)(&self.sign_in_contents(&recipe, profile)?)
    }

    pub fn sign_in_renewable_until(&self, profile: &str) -> Option<i64> {
        let recipe = self.recipe(profile).ok()?;
        (recipe.read_sign_in_renewable_until?)(&self.sign_in_contents(&recipe, profile)?)
    }

    fn sign_in_contents(&self, recipe: &ProfileRecipe, profile: &str) -> Option<String> {
        let name = recipe.sign_in_file?;
        fs::read_to_string(self.config.profile_dir(profile).join(name)).ok()
    }
}

// The rule both machines share, in the layer that owns the question: a copy whose sign-in
// ends sooner never replaces one that lasts longer. Answers whether the copy already on
// this machine should be kept instead of the one arriving.
pub fn stored_outlasts(
    profile_dir: &Path,
    profile: &str,
    agents: &AgentEngines,
    arriving: &[(String, String)],
) -> bool {
    let Some(arriving) = freshness_of(profile, agents, arriving) else {
        return false;
    };
    let Ok(recipe) = profile_recipe(profile, agents) else {
        return false;
    };
    let here = recipe
        .sign_in_files
        .iter()
        .filter_map(|name| {
            let contents = fs::read_to_string(profile_dir.join(name)).ok()?;
            Some((name.to_string(), contents))
        })
        .collect::<Vec<_>>();
    let Some(here) = freshness_of(profile, agents, &here) else {
        return false;
    };
    here.outlasts(arriving)
}

// Beside the profile rather than in it: everything in the profile travels to the next
// sandbox made from it.
fn renewed_sign_in_path(config: &Config, profile: &str, name: &str) -> PathBuf {
    let directory = config.profile_dir(profile);
    directory
        .parent()
        .unwrap_or(&directory)
        .join(format!(".{name}.renewed"))
}

// Prefixed like every throwaway profile sandbox, so one left by a crash is recognisable and
// swept.
// Unique per operator as well as per profile: on a remote every operator's keeper renews
// the same profile names, and a worker is placed by its sandbox's id, so two renewals
// sharing one would take each other's worker away.
fn renewal_id(config: &Config, profile: &str) -> String {
    let scope = blake3::hash(config.scoped_data_dir().to_string_lossy().as_bytes()).to_hex();
    format!(
        "credentials-renew-{}-{}",
        &scope[..8],
        profile.replace('/', "-")
    )
}

// A status command is a file test or a version probe: one that has not answered by now has
// told us what it is going to.
const CHECK_PATIENCE: Duration = Duration::from_secs(30);
const SHELL_COMMAND_NOT_FOUND: i32 = 127;
