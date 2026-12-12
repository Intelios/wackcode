//! API keys and ChatGPT registrations on disk: `secrets.json`, readable only by the user (mode 0600).
//!
//! This is the only place a key is ever stored (with its one-step backup `secrets.json.bak`, also
//! mode 0600). Nothing else may write one to disk: not `state.json`, not a session file, not a
//! log. Backups exclude renewable sessions: restoring a rotated refresh token invalidates
//! the session. Every writer merges under a separate lock, including CLI token renewal.

use std::{
    collections::BTreeMap,
    fs::{self, Permissions},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use crate::store::{quarantine_file, sync_dir, write_durable};

const DAMAGED: &str = "The credentials file is damaged.";

pub struct SecretStore {
    path: PathBuf,
    keys: BTreeMap<String, String>,
}

enum ReadOutcome {
    Ok(BTreeMap<String, String>, Vec<u8>),
    ParseError,
    IoError(String),
}

fn read_secrets_file(path: &Path) -> ReadOutcome {
    // In case the file was copied or restored with looser permissions.
    if let Err(error) = fs::set_permissions(path, Permissions::from_mode(0o600)) {
        return ReadOutcome::IoError(format!("Could not protect the credentials file: {error}"));
    }
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => return ReadOutcome::IoError(format!("Could not read the credentials file: {error}")),
    };
    // The parser's message could quote the file, so it is not passed on.
    match serde_json::from_slice::<BTreeMap<String, String>>(&bytes) {
        Ok(keys) => ReadOutcome::Ok(keys, bytes),
        Err(_) => ReadOutcome::ParseError,
    }
}

pub(crate) const ACCOUNT_PREFIX: &str = "chatgpt:";

// The lock survives atomic replacement of secrets.json. No network I/O under this lock.
fn lock(folder: &Path) -> Result<fs::File, String> {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(folder.join("secrets.lock"))
        .map_err(|_| "Could not open the credentials lock.")?;
    file.lock().map_err(|_| "Could not lock the credentials file.")?;
    Ok(file)
}

impl SecretStore {
    pub fn load(folder: &Path) -> Result<Self, String> {
        let _guard = lock(folder)?;
        Self::load_locked(folder)
    }

    fn load_locked(folder: &Path) -> Result<Self, String> {
        let path = folder.join("secrets.json");
        let backup = folder.join("secrets.json.bak");
        let keys = if path.exists() {
            match read_secrets_file(&path) {
                ReadOutcome::Ok(keys, _) => {
                    if backup.exists() {
                        let _ = fs::set_permissions(&backup, Permissions::from_mode(0o600));
                    }
                    keys
                }
                ReadOutcome::IoError(error) => return Err(error),
                ReadOutcome::ParseError => {
                    if backup.exists() {
                        match read_secrets_file(&backup) {
                            ReadOutcome::Ok(keys, raw) => {
                                // Heal the primary file without overwriting the valid backup.
                                let _ = write_durable(&path, &raw, Some(0o600), false);
                                keys
                            }
                            ReadOutcome::IoError(error) => return Err(error),
                            ReadOutcome::ParseError => return Err(DAMAGED.to_string()),
                        }
                    } else {
                        return Err(DAMAGED.to_string());
                    }
                }
            }
        } else if backup.exists() {
            match read_secrets_file(&backup) {
                ReadOutcome::Ok(keys, raw) => {
                    let _ = write_durable(&path, &raw, Some(0o600), false);
                    keys
                }
                ReadOutcome::IoError(error) => return Err(error),
                ReadOutcome::ParseError => return Err(DAMAGED.to_string()),
            }
        } else {
            BTreeMap::new()
        };
        Ok(Self { path, keys })
    }

    /// True when `secrets.json` (or its backup) exists on disk and neither can be parsed.
    pub(crate) fn is_damaged(folder: &Path) -> bool {
        let path = folder.join("secrets.json");
        let backup = folder.join("secrets.json.bak");
        if path.exists() {
            match read_secrets_file(&path) {
                ReadOutcome::Ok(_, _) | ReadOutcome::IoError(_) => false,
                ReadOutcome::ParseError => {
                    !backup.exists() || matches!(read_secrets_file(&backup), ReadOutcome::ParseError)
                }
            }
        } else if backup.exists() {
            matches!(read_secrets_file(&backup), ReadOutcome::ParseError)
        } else {
            false
        }
    }

    /// Moves damaged credential files aside (keeping mode 0600) and starts with an empty store.
    pub(crate) fn quarantine_and_reset(folder: &Path, stamp: u64) -> Result<Self, String> {
        let _guard = lock(folder)?;
        let failed = |error: std::io::Error| format!("Could not reset the credentials file: {error}");
        let path = folder.join("secrets.json");
        let backup = folder.join("secrets.json.bak");
        if path.exists() {
            quarantine_file(&path, stamp, Some(0o600)).map_err(failed)?;
        }
        if backup.exists() {
            quarantine_file(&backup, stamp, Some(0o600)).map_err(failed)?;
        }
        sync_dir(folder).map_err(failed)?;
        Ok(Self { path, keys: BTreeMap::new() })
    }

    pub fn get(&self, id: &str) -> Option<&str> {
        if id.starts_with(ACCOUNT_PREFIX) { return None; }
        self.keys.get(id).map(String::as_str)
    }

    pub fn set(&mut self, id: &str, value: &str) -> Result<(), String> {
        self.change(id, Some(value))
    }

    pub fn remove(&mut self, id: &str) -> Result<(), String> {
        self.change(id, None)
    }

    fn change(&mut self, id: &str, value: Option<&str>) -> Result<(), String> {
        if id.starts_with(ACCOUNT_PREFIX) {
            return Err("Use Settings › Providers to manage ChatGPT.".into());
        }
        let folder = self.path.parent().unwrap();
        let _guard = lock(folder)?;
        let mut latest = Self::load_locked(folder)?;
        match value {
            Some(v) => {
                latest.keys.insert(id.into(), v.into());
            }
            None => {
                latest.keys.remove(id);
            }
        }
        latest.save()?;
        *self = latest;
        Ok(())
    }

    pub(crate) fn account(&self, id: &str) -> Option<&str> {
        self.keys.get(&format!("{ACCOUNT_PREFIX}{id}")).map(String::as_str)
    }

    /// Compare the session read before an async operation with the one on disk. Sign-out
    /// or reauthorization during a refresh must win, even across app and CLI processes.
    pub(crate) fn replace_account(&mut self, id: &str, expected: Option<&str>, value: Option<&str>) -> Result<(), String> {
        let folder = self.path.parent().unwrap();
        let _guard = lock(folder)?;
        let mut latest = Self::load_locked(folder)?;
        if latest.account(id) != expected {
            return Err("The ChatGPT session changed. Try again.".into());
        }
        let key = format!("{ACCOUNT_PREFIX}{id}");
        match value {
            Some(v) => {
                latest.keys.insert(key, v.into());
            }
            None => {
                latest.keys.remove(&key);
            }
        }
        latest.save()?;
        *self = latest;
        Ok(())
    }

    /// Save under the writer lock. Only API, MCP and search keys can be recovered
    /// from the backup. A rotated refresh token must never be restored from it.
    fn save(&self) -> Result<(), String> {
        let started = std::time::Instant::now();
        let failed = |error: std::io::Error| format!("Could not save the credentials file: {error}");
        let json = serde_json::to_vec_pretty(&self.keys).map_err(|_| {
            crate::diagnostics::record_disk_call(crate::diagnostics::DiskCategory::SecretsSave, "secrets.json", 0, started.elapsed(), false);
            "Could not save the credentials file.".to_string()
        })?;
        // Keep the previous non-OAuth keys even when a token rotates.
        if self.path.exists() {
            let mut previous = Self::load_locked(self.path.parent().unwrap())?.keys;
            previous.retain(|key, _| !key.starts_with(ACCOUNT_PREFIX));
            let backup = serde_json::to_vec_pretty(&previous).map_err(|_| DAMAGED)?;
            write_durable(&self.path.with_extension("json.bak"), &backup, Some(0o600), false).map_err(failed)?;
        }
        let result = write_durable(&self.path, &json, Some(0o600), false).map_err(failed);
        // Records count, byte size and duration only — never key names or values.
        crate::diagnostics::record_disk_call(
            crate::diagnostics::DiskCategory::SecretsSave,
            "secrets.json",
            json.len() as u64,
            started.elapsed(),
            result.is_ok(),
        );
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_round_trip_in_a_private_file() {
        let folder = tempfile::tempdir().unwrap();
        let mut store = SecretStore::load(folder.path()).unwrap();
        assert!(store.get("a").is_none());
        store.set("a", "sk-one").unwrap();
        store.set("b", "sk-two").unwrap();
        store.remove("a").unwrap();

        let path = folder.path().join("secrets.json");
        let backup = folder.path().join("secrets.json.bak");
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(&backup).unwrap().permissions().mode() & 0o777, 0o600);
        // A copy with looser permissions is tightened when it is next opened.
        fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        let reloaded = SecretStore::load(folder.path()).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(reloaded.get("a").is_none());
        assert_eq!(reloaded.get("b"), Some("sk-two"));
    }

    #[test]
    fn a_damaged_file_is_reported_without_quoting_it() {
        let folder = tempfile::tempdir().unwrap();
        fs::write(folder.path().join("secrets.json"), "{\"a\": \"sk-leak").unwrap();
        let error = SecretStore::load(folder.path()).err().unwrap();
        assert!(!error.contains("sk-leak"));
        assert!(SecretStore::is_damaged(folder.path()));
    }

    #[test]
    fn damaged_secrets_recovers_from_backup_without_clobbering_it() {
        let folder = tempfile::tempdir().unwrap();
        let mut store = SecretStore::load(folder.path()).unwrap();
        store.set("a", "sk-first").unwrap();
        store.set("b", "sk-second").unwrap();
        // Backup holds the previous save ("a" only); corrupt the primary file to simulate crash.
        fs::write(folder.path().join("secrets.json"), "").unwrap();

        let recovered = SecretStore::load(folder.path()).unwrap();
        assert_eq!(recovered.get("a"), Some("sk-first"));
        assert!(recovered.get("b").is_none());
        assert_eq!(fs::metadata(folder.path().join("secrets.json")).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(folder.path().join("secrets.json.bak")).unwrap().permissions().mode() & 0o777, 0o600);
        // Backup still parses cleanly (was not overwritten by the empty primary file).
        assert!(serde_json::from_str::<BTreeMap<String, String>>(
            &fs::read_to_string(folder.path().join("secrets.json.bak")).unwrap()
        ).is_ok());
    }
}
