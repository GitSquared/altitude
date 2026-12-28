use std::env;

// The deployment names, on the execution host, which of that host's environment
// variables a sandbox command may see. Only names are configured here: the values
// are read from the execution host when a command runs, and altitude writes them to
// none of its own settings, a sandbox record, a checkpoint or a log.
pub(crate) const SANDBOX_ENVIRONMENT_NAMES: &str = "ALTITUDE_SANDBOX_ENV";

// The names every sandbox manages for itself, whatever a provider knows about a
// particular sandbox: the deployment's allowlist may never replace the guest's own
// environment, so these are refused even where a provider holds no managed set.
const MANAGED_GUEST_NAMES: [&str; 5] = ["PATH", "HOME", "SHELL", "TERM", "BROWSER"];

fn is_name(name: &str) -> bool {
    let mut characters = name.chars();
    match characters.next() {
        Some(first) if first == '_' || first.is_ascii_alphabetic() => {}
        _ => return false,
    }
    characters.all(|character| character == '_' || character.is_ascii_alphanumeric())
}

fn parse_names(source: Option<&str>) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut invalid = 0usize;
    for name in source
        .into_iter()
        .flat_map(|names| names.split([',', ' ', '\t', '\n']))
        .map(str::trim)
    {
        if name.is_empty() {
            continue;
        }
        if !is_name(name) {
            invalid += 1;
            continue;
        }
        if !names.iter().any(|known| known == name) {
            names.push(name.to_owned());
        }
    }
    if invalid > 0 {
        // Never the entry itself: a deployer may have written `NAME=value`, and the
        // value would then be a secret in the log.
        tracing::warn!(
            invalid,
            "ignoring entries in {SANDBOX_ENVIRONMENT_NAMES} that are not variable names"
        );
    }
    names
}

fn resolve(
    names: &[String],
    managed: &[String],
    lookup: impl Fn(&str) -> Option<String>,
) -> Vec<(String, String)> {
    let mut environment = Vec::new();
    for name in names {
        // A name the guest already defines is the guest's: the sandbox's own PATH,
        // HOME, SHELL, TERM and profile defaults win over the execution host's.
        if MANAGED_GUEST_NAMES.contains(&name.as_str())
            || managed.iter().any(|managed| managed == name)
        {
            continue;
        }
        if let Some(value) = lookup(name) {
            environment.push((name.clone(), value));
        }
    }
    environment
}

// The values this execution host allows into a sandbox, resolved now. A name the
// guest already defines is left out, so the deployment can add to the guest's
// environment but cannot replace it.
pub(crate) fn sandbox_environment(managed: &[String]) -> Vec<(String, String)> {
    let names = parse_names(env::var(SANDBOX_ENVIRONMENT_NAMES).ok().as_deref());
    let environment = resolve(&names, managed, |name| match env::var(name) {
        Ok(value) => Some(value),
        Err(env::VarError::NotPresent) => None,
        Err(env::VarError::NotUnicode(_)) => {
            tracing::warn!(
                name,
                "ignoring a non-unicode value from {SANDBOX_ENVIRONMENT_NAMES}"
            );
            None
        }
    });
    if !environment.is_empty() {
        let names: Vec<&str> = environment.iter().map(|(name, _)| name.as_str()).collect();
        tracing::debug!(names = ?names, "adding the deployment's environment to the sandbox");
    }
    environment
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_split_and_invalid_ones_dropped() {
        assert_eq!(
            parse_names(Some(
                "GITHUB_TOKEN, SSH_AUTH_SOCK\nCARGO_HOME  GITHUB_TOKEN"
            )),
            ["GITHUB_TOKEN", "SSH_AUTH_SOCK", "CARGO_HOME"]
        );
        assert_eq!(parse_names(Some("1BAD, A-B, GOOD_1")), ["GOOD_1"]);
        assert!(parse_names(None).is_empty());
    }

    #[test]
    fn managed_names_win_and_missing_values_are_left_out() {
        let held = ["GITHUB_TOKEN", "SSH_AUTH_SOCK", "PATH", "COVERAGE"];
        let names: Vec<String> = held.iter().map(|name| (*name).to_owned()).collect();
        let managed = vec!["CLAUDE_CONFIG_DIR".to_owned(), "SSH_AUTH_SOCK".to_owned()];
        let values = resolve(&names, &managed, |name| match name {
            "GITHUB_TOKEN" => Some("token".to_owned()),
            "SSH_AUTH_SOCK" => Some("host-socket".to_owned()),
            "PATH" => Some("host-path".to_owned()),
            _ => None,
        });
        assert_eq!(values, [("GITHUB_TOKEN".to_owned(), "token".to_owned())]);
    }
}
