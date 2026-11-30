use std::{
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    time::SystemTime,
};

use serde::{Deserialize, Serialize};

use crate::tracker::{ACCOUNT_FILE, TrackerAccount, TrackerKind};

use crate::remote::identity::write_private;

pub struct HeldAccount {
    pub owner: String,
    pub account: TrackerAccount,
    pub arrived: SystemTime,
}

pub fn held_accounts(operators_dir: &Path) -> Vec<HeldAccount> {
    let Ok(entries) = fs::read_dir(operators_dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .flat_map(|entry| {
            let owner = entry.file_name().to_string_lossy().into_owned();
            TrackerKind::ALL
                .iter()
                .flat_map(move |provider| held_accounts_of(&entry.path(), &owner, *provider))
                .collect::<Vec<_>>()
        })
        .collect()
}

pub fn held_accounts_of(
    operator_dir: &Path,
    owner: &str,
    provider: TrackerKind,
) -> Vec<HeldAccount> {
    if yielded_providers(operator_dir).contains(&provider) {
        return Vec::new();
    }
    let provider_dir = operator_dir.join(provider.profile());
    let Ok(entries) = fs::read_dir(&provider_dir) else {
        return Vec::new();
    };
    // An account is a named credential under the provider, or the provider's own default
    // one, whose profile sits directly in the provider's directory: the id a first
    // sign-in from the get-started screen takes.
    let account_dirs = entries
        .flatten()
        .map(|entry| entry.path())
        .chain([provider_dir]);
    let mut accounts: Vec<HeldAccount> = account_dirs
        .filter_map(|account_dir| {
            let account_file = account_dir.join("profile").join(ACCOUNT_FILE);
            let arrived = fs::metadata(&account_file).ok()?.modified().ok()?;
            let account = fs::read(&account_file)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<TrackerAccount>(&bytes).ok())
                .filter(|account| account.provider == provider)?;
            Some(HeldAccount {
                owner: owner.to_owned(),
                account,
                arrived,
            })
        })
        .collect();
    accounts.sort_by(|left, right| left.account.user_id.cmp(&right.account.user_id));
    accounts
}

pub fn yield_account(operator_dir: &Path, provider: TrackerKind) -> io::Result<()> {
    remember_yielded(operator_dir, provider, true)
}

pub fn claim_account(operator_dir: &Path, provider: TrackerKind) -> io::Result<()> {
    remember_yielded(operator_dir, provider, false)
}

#[derive(Default, Serialize, Deserialize)]
struct Yielded {
    #[serde(default)]
    providers: Vec<TrackerKind>,
}

fn yielded_path(operator_dir: &Path) -> PathBuf {
    operator_dir.join("yielded.json")
}

fn yielded_providers(operator_dir: &Path) -> Vec<TrackerKind> {
    fs::read_to_string(yielded_path(operator_dir))
        .ok()
        .and_then(|text| serde_json::from_str::<Yielded>(&text).ok())
        .map(|yielded| yielded.providers)
        .unwrap_or_default()
}

fn remember_yielded(operator_dir: &Path, provider: TrackerKind, yielded: bool) -> io::Result<()> {
    let path = yielded_path(operator_dir);
    let mut held = yielded_providers(operator_dir);
    let had = held.contains(&provider);
    if yielded == had {
        return Ok(());
    }
    if yielded {
        held.push(provider);
    } else {
        held.retain(|held| *held != provider);
    }
    if held.is_empty() {
        return match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        };
    }
    let text =
        serde_json::to_string_pretty(&Yielded { providers: held }).map_err(io::Error::other)?;
    write_private(&path, &text).map_err(io::Error::other)
}
