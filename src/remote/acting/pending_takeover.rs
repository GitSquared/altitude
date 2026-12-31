use std::{
    fs,
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{config::Config, isolation::private_directory};

const PENDING_DIRECTORY: &str = "takeover-pending";

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingTransfer {
    version: u32,
    coordinator: String,
    owner: String,
    remote_task_id: String,
    transfer_id: String,
}

pub(crate) struct PendingTakeover {
    path: PathBuf,
    record: PendingTransfer,
    created: bool,
}

impl PendingTakeover {
    pub(crate) fn transfer_id(&self) -> &str {
        &self.record.transfer_id
    }

    pub(crate) fn created(&self) -> bool {
        self.created
    }

    pub(crate) fn clear(&self) -> Result<(), String> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!(
                "could not clear the pending takeover record {}: {error}",
                self.path.display()
            )),
        }
    }
}

fn canonical_uuid(value: &str) -> Result<(), String> {
    if uuid::Uuid::parse_str(value).is_ok_and(|parsed| parsed.to_string() == value) {
        Ok(())
    } else {
        Err(format!("{value:?} is not a canonical transfer id"))
    }
}

fn key_name(coordinator: &str, owner: &str, remote_task_id: &str) -> String {
    let mut hash = blake3::Hasher::new_derive_key("altitude https pending takeover v1");
    for field in [coordinator, owner, remote_task_id] {
        hash.update(&(field.len() as u64).to_le_bytes());
        hash.update(field.as_bytes());
    }
    format!("{}.json", &hash.finalize().to_hex()[..32])
}

fn read_record(path: &Path) -> Result<PendingTransfer, String> {
    let bytes =
        fs::read(path).map_err(|error| format!("could not read {}: {error}", path.display()))?;
    let record: PendingTransfer = serde_json::from_slice(&bytes).map_err(|error| {
        format!(
            "{} is not a valid pending takeover: {error}",
            path.display()
        )
    })?;
    if record.version != 1
        || record.coordinator.is_empty()
        || record.owner.is_empty()
        || record.remote_task_id.is_empty()
    {
        return Err(format!(
            "{} is not a valid pending takeover",
            path.display()
        ));
    }
    canonical_uuid(&record.transfer_id)?;
    Ok(record)
}

fn write_record(path: &Path, record: &PendingTransfer) -> Result<(), String> {
    let bytes = serde_json::to_vec(record).map_err(|error| error.to_string())?;
    let parent = path
        .parent()
        .ok_or_else(|| "pending takeover has no directory".to_owned())?;
    let incoming = parent.join(format!(".tmp-{}", uuid::Uuid::new_v4()));
    let result = (|| -> Result<(), String> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&incoming)
            .map_err(|error| error.to_string())?;
        file.write_all(&bytes).map_err(|error| error.to_string())?;
        file.sync_all().map_err(|error| error.to_string())?;
        fs::rename(&incoming, path).map_err(|error| error.to_string())?;
        if let Ok(directory) = fs::File::open(parent) {
            let _ = directory.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&incoming);
    }
    result
}

pub(crate) fn bind(
    config: &Config,
    coordinator: &str,
    owner: &str,
    remote_task_id: &str,
    requested: Option<&str>,
) -> Result<PendingTakeover, String> {
    if coordinator.is_empty() || owner.is_empty() || remote_task_id.is_empty() {
        return Err("a pending takeover needs a coordinator, owner and remote task id".into());
    }
    if let Some(requested) = requested {
        canonical_uuid(requested)?;
    }
    let directory = config.data_dir().join(PENDING_DIRECTORY);
    private_directory(&directory).map_err(|error| error.to_string())?;
    let path = directory.join(key_name(coordinator, owner, remote_task_id));
    let existing = match fs::read(&path) {
        Ok(_) => {
            let record = read_record(&path)?;
            if record.coordinator != coordinator
                || record.owner != owner
                || record.remote_task_id != remote_task_id
            {
                return Err(format!(
                    "the pending takeover {} names another task",
                    path.display()
                ));
            }
            Some(record)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(format!(
                "could not read the pending takeover {}: {error}",
                path.display()
            ));
        }
    };
    let transfer_id = match (existing.as_ref(), requested) {
        (Some(record), Some(requested)) if record.transfer_id != requested => {
            return Err(format!(
                "a takeover of this task is already pending with transfer id {}; retry with that id",
                record.transfer_id
            ));
        }
        (Some(record), _) => record.transfer_id.clone(),
        (None, Some(requested)) => requested.to_owned(),
        (None, None) => uuid::Uuid::new_v4().to_string(),
    };
    canonical_uuid(&transfer_id)?;
    for entry in fs::read_dir(&directory).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        let entry_path = entry.path();
        if entry_path == path || entry_path.extension().and_then(|ext| ext.to_str()) != Some("json")
        {
            continue;
        }
        let record = read_record(&entry_path)?;
        if record.transfer_id == transfer_id
            && (record.coordinator != coordinator
                || record.owner != owner
                || record.remote_task_id != remote_task_id)
        {
            return Err(format!(
                "transfer id {} is already pending for another task on this machine; use a new transfer id",
                transfer_id
            ));
        }
    }
    let record = existing.unwrap_or_else(|| PendingTransfer {
        version: 1,
        coordinator: coordinator.to_owned(),
        owner: owner.to_owned(),
        remote_task_id: remote_task_id.to_owned(),
        transfer_id: transfer_id.clone(),
    });
    let created = !path.exists();
    if created {
        write_record(&path, &record)?;
    }
    Ok(PendingTakeover {
        path,
        record,
        created,
    })
}
