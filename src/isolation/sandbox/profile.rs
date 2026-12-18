#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignInCommand {
    Direct(&'static str),
    Interactive(&'static str),
}

impl SignInCommand {
    pub fn command(self) -> &'static str {
        match self {
            Self::Direct(command) | Self::Interactive(command) => command,
        }
    }

    pub fn is_interactive(self) -> bool {
        matches!(self, Self::Interactive(_))
    }
}

#[derive(Clone)]
pub struct ProfileRecipe {
    pub profile: String,
    pub display: &'static str,
    pub sign_in: &'static str,
    pub sign_in_command: SignInCommand,
    pub status_command: &'static str,
    // The sign-in the profile holds, if it holds one: the file that states when it stops
    // working and how to read that out of it, the command that renews it by using it, and
    // the files that hold it. A provider with no sign-in says so with `None`s.
    pub sign_in_file: Option<&'static str>,
    pub read_sign_in_expiry: Option<fn(&str) -> Option<i64>>,
    // The last moment using the sign-in can still renew it, for a provider whose sign-in
    // has one: past it, only signing in again brings the profile back.
    pub read_sign_in_renewable_until: Option<fn(&str) -> Option<i64>>,
    pub sign_in_renewal: Option<&'static str>,
    pub sign_in_files: &'static [&'static str],
    // A sandbox that keeps its own copy is given the sign-in without what renews it, so
    // only the machine holding the profile ever spends a refresh: one copy refreshing
    // would leave every other copy holding a refresh that no longer works. A sign-in with
    // nothing to remove comes back unchanged.
    pub sign_in_without_renewal: Option<fn(&str) -> Option<String>>,
    // The copy a renewal is handed, stated as already expired: the harness refreshes
    // only close to the deadline, and the machine renews well ahead of it.
    pub sign_in_due_now: Option<fn(&str) -> Option<String>>,
    pub label: &'static str,
    pub setup_command: &'static str,
    pub directories: Vec<PersistentDirectory>,
    pub env_vars: Vec<(&'static str, &'static str)>,
}

#[derive(Clone)]
pub enum GuestPath {
    Absolute(&'static str),
    HomeRelative(&'static str),
}

#[derive(Clone)]
pub struct PersistentDirectory {
    pub relative_path: &'static str,
    pub guest_path: GuestPath,
    pub defaults: Vec<DefaultFile>,
    pub managed: Vec<(&'static str, &'static str)>,
    pub instructions: &'static str,
    pub task_local_subdirectories: Vec<&'static str>,
}

impl PersistentDirectory {
    pub fn at(
        relative_path: &'static str,
        guest_path: GuestPath,
        instructions: &'static str,
    ) -> Self {
        Self {
            relative_path,
            guest_path,
            defaults: Vec::new(),
            managed: Vec::new(),
            instructions,
            task_local_subdirectories: Vec::new(),
        }
    }

    pub fn root(
        guest_path: GuestPath,
        instructions: &'static str,
        defaults: Vec<DefaultFile>,
    ) -> Self {
        Self {
            relative_path: "",
            guest_path,
            defaults,
            managed: Vec::new(),
            instructions,
            task_local_subdirectories: Vec::new(),
        }
    }

    pub fn with_task_local_subdirectories(mut self, paths: &[&'static str]) -> Self {
        self.task_local_subdirectories = paths.to_vec();
        self
    }

    pub fn with_managed_file(mut self, path: &'static str, contents: &'static str) -> Self {
        self.managed.push((path, contents));
        self
    }
}

#[derive(Clone)]
pub struct DefaultFile {
    pub path: &'static str,
    pub contents: &'static str,
}
