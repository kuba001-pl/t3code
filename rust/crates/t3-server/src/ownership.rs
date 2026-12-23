//! Single-instance lock shared with the Node server (`apps/server/src/serverOwnership.ts`).
//!
//! `<stateDir>/server-owner.sqlite` holds no data. The owner keeps an open `BEGIN EXCLUSIVE`
//! transaction on it for its whole life; SQLite's POSIX locks make a second server, Node or Rust,
//! fail with SQLITE_BUSY. The OS drops the lock when the process dies, even on SIGKILL. Never open
//! this file a second time in-process: closing any descriptor of the inode drops the lock.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::Connection;
use serde_json::{Value, json};

/// Exit code the TS server uses for "state dir owned" (`desktopBootstrap.ts:6`).
pub const EXIT_CODE_STATE_DIR_OWNED: i32 = 78;

#[derive(Debug, thiserror::Error)]
pub enum OwnershipError {
    #[error(
        "A T3 Code server already owns {0}. Stop that server, or use a separate T3 home and pair \
         with it, then retry. No server was stopped. server-owner.sqlite is the ownership lock; do \
         not delete it while a server is running."
    )]
    AlreadyRunning(String),
    #[error("Could not acquire server ownership of {dir}: {cause}")]
    Failed { dir: String, cause: String },
}

pub struct Ownership {
    // Held for its open transaction; dropping it releases the lock.
    _lock: Connection,
    runtime_state_path: PathBuf,
    owner_id: String,
}

/// File identity, rechecked so a deleted or replaced lock file is reported.
#[cfg(unix)]
fn identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

#[cfg(not(unix))]
fn identity(path: &Path) -> Option<(u64, u64)> {
    std::fs::metadata(path).ok().map(|_| (0, 0))
}

impl Ownership {
    pub fn acquire(state_dir: &Path) -> Result<Self, OwnershipError> {
        let dir = state_dir.display().to_string();
        let failed = |cause: String| OwnershipError::Failed {
            dir: dir.clone(),
            cause,
        };
        std::fs::create_dir_all(state_dir).map_err(|e| failed(e.to_string()))?;
        let lock_path = state_dir.join("server-owner.sqlite");
        if !lock_path.exists() {
            std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(&lock_path)
                .map_err(|e| failed(e.to_string()))?;
        }
        let before = identity(&lock_path);
        let lock = Connection::open(&lock_path).map_err(|e| failed(e.to_string()))?;
        if let Err(error) = lock.execute_batch("PRAGMA busy_timeout = 250; BEGIN EXCLUSIVE;") {
            return Err(match error.sqlite_error_code() {
                Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
                    OwnershipError::AlreadyRunning(dir)
                }
                _ => failed(error.to_string()),
            });
        }
        let acquired = identity(&lock_path);

        let runtime_state_path = state_dir.join("server-runtime.json");
        // A pre-lock server records no ownerId and holds no lock; trust its live pid instead.
        if let Some(previous) = read_runtime_state(&runtime_state_path)
            && previous.get("ownerId").is_none()
            && previous
                .get("pid")
                .and_then(Value::as_u64)
                .is_some_and(|pid| pid != u64::from(std::process::id()) && is_pid_alive(pid))
        {
            return Err(OwnershipError::AlreadyRunning(dir));
        }

        if before == acquired {
            let watched = lock_path.clone();
            std::thread::Builder::new()
                .name("t3-ownership-watch".into())
                .spawn(move || {
                    loop {
                        std::thread::sleep(Duration::from_secs(5));
                        if identity(&watched) != acquired {
                            eprintln!(
                                "Server ownership lock at {} was deleted or replaced. Another server \
                                 may now share this T3 home. Stop any other server using this home, \
                                 then restart this server. Do not delete server-owner.sqlite while a \
                                 server is running.",
                                watched.display()
                            );
                            return;
                        }
                    }
                })
                .map_err(|e| failed(e.to_string()))?;
        }

        Ok(Self {
            _lock: lock,
            runtime_state_path,
            owner_id: uuid::Uuid::new_v4().to_string(),
        })
    }

    /// Writes `server-runtime.json` (`serverRuntimeState.ts`), which `t3 pair` and the other
    /// client-type CLI commands read to find this server.
    pub fn publish(&self, config: &crate::config::ServerConfig, port: u16) {
        let mut state = serde_json::Map::new();
        state.insert("version".into(), json!(1));
        state.insert("pid".into(), json!(std::process::id()));
        if let Some(host) = &config.host {
            state.insert("host".into(), json!(host));
        }
        if config.private_network_only {
            state.insert("privateNetworkOnly".into(), json!(true));
        }
        state.insert("port".into(), json!(port));
        state.insert("origin".into(), json!(config.origin(port)));
        if let Some(dev_url) = &config.dev_url {
            state.insert("devUrl".into(), json!(dev_url));
        }
        state.insert("startedAt".into(), json!(crate::time::now_iso()));
        state.insert("serverVersion".into(), json!(crate::server_version()));
        let policy = crate::host::managed_policy::current().map(|policy| policy.loaded());
        state.insert("managedPolicy".into(), json!(policy));
        state.insert("ownerId".into(), json!(self.owner_id));
        let text = format!("{}\n", Value::Object(state));
        if let Err(error) = write_atomically(&self.runtime_state_path, text.as_bytes()) {
            eprintln!(
                "could not write {}: {error}",
                self.runtime_state_path.display()
            );
        }
    }
}

impl Drop for Ownership {
    fn drop(&mut self) {
        let ours = read_runtime_state(&self.runtime_state_path)
            .and_then(|state| {
                state
                    .get("ownerId")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .is_some_and(|owner| owner == self.owner_id);
        if ours {
            let _ = std::fs::remove_file(&self.runtime_state_path);
        }
    }
}

/// `isServerOwnershipHeld`: whether a live server holds the lock on this state folder.
pub fn is_held(state_dir: &Path) -> bool {
    let path = state_dir.join("server-owner.sqlite");
    if !path.exists() {
        return false;
    }
    let Ok(lock) = Connection::open(&path) else {
        return false;
    };
    lock.execute_batch("PRAGMA busy_timeout = 0; BEGIN EXCLUSIVE; ROLLBACK;")
        .is_err_and(|error| {
            matches!(
                error.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
            )
        })
}

pub fn read_runtime_state(path: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

pub fn is_pid_alive(pid: u64) -> bool {
    if cfg!(target_os = "linux") {
        Path::new("/proc").join(pid.to_string()).exists()
    } else {
        // Without /proc (and without unsafe kill(2)) assume a recorded pid is alive.
        true
    }
}

pub fn write_atomically(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let temp = path.with_file_name(format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        uuid::Uuid::new_v4()
    ));
    std::fs::write(&temp, contents)?;
    std::fs::rename(&temp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&temp);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_owner_is_refused_until_the_first_drops() {
        let dir = std::env::temp_dir().join(format!("t3-owner-{}", uuid::Uuid::new_v4()));
        let first = Ownership::acquire(&dir).unwrap();
        first.publish(&crate::config::ServerConfig::for_tests(&dir), 1);
        assert!(dir.join("server-runtime.json").exists());
        // A second connection in this process stands in for another process: SQLite's own
        // in-process lock table refuses it the same way.
        assert!(matches!(
            Ownership::acquire(&dir),
            Err(OwnershipError::AlreadyRunning(_))
        ));
        drop(first);
        assert!(!dir.join("server-runtime.json").exists());
        drop(Ownership::acquire(&dir).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
