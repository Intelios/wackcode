//! One change at a time per file, across every agent in the app.
//!
//! `edit` reads a file, changes it and writes it back; `write` replaces it. A chat's own calls
//! that change files already run one at a time, but sub-agents (a Team's crew above all) run side
//! by side in this process, and two of them changing one file at the same moment would each
//! write over the other's change without either knowing. So both tools hold the file's lock from
//! before they read until after they have written.
//!
//! Invariants:
//! - A file is known by its real path (links resolved, and for a file not yet made, its folder's),
//!   so two spellings of one file share a lock.
//! - The lock is held by the blocking work itself, not by the call waiting on it: stopping a run
//!   mid-write never lets another change in before the write has finished.
//! - A lock nobody holds or waits for is forgotten, so the table never grows past what is in use.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, Weak},
};

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

static LOCKS: LazyLock<Mutex<HashMap<PathBuf, Weak<AsyncMutex<()>>>>> = LazyLock::new(Default::default);

/// Waits until no other edit or write is changing `path`, and holds it until the guard drops.
pub async fn hold(path: &Path) -> OwnedMutexGuard<()> {
    let key = real(path);
    let lock = {
        let mut locks = LOCKS.lock().unwrap_or_else(|error| error.into_inner());
        locks.retain(|_, lock| lock.strong_count() > 0);
        match locks.get(&key).and_then(Weak::upgrade) {
            Some(lock) => lock,
            None => {
                let lock = Arc::new(AsyncMutex::new(()));
                locks.insert(key, Arc::downgrade(&lock));
                lock
            }
        }
    };
    lock.lock_owned().await
}

/// The path with links resolved, as far as it exists.
fn real(path: &Path) -> PathBuf {
    if let Ok(real) = path.canonicalize() {
        return real;
    }
    match (path.parent().and_then(|folder| folder.canonicalize().ok()), path.file_name()) {
        (Some(folder), Some(name)) => folder.join(name),
        _ => path.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn one_holder_at_a_time_per_file_and_spellings_share_it() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join("a.rs"), "").unwrap();
        let first = hold(&folder.path().join("a.rs")).await;
        let same = folder.path().join("./a.rs");
        assert!(tokio::time::timeout(Duration::from_millis(50), hold(&same)).await.is_err(), "a second holder waits");
        // Another file is not held up.
        let _other = tokio::time::timeout(Duration::from_millis(50), hold(&folder.path().join("b.rs"))).await.unwrap();
        drop(first);
        let _second = tokio::time::timeout(Duration::from_millis(50), hold(&same)).await.unwrap();
    }
}
