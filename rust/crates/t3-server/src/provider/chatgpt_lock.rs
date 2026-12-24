//! `CodexChatGptSessionLock.ts`: rotating tokens and their active profile change together, also
//! when several servers share a secret store. The lock is `proper-lockfile`'s, so Node servers
//! honour it: a `<file>.lock` folder whose modification time its owner keeps moving.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::auth_flow::SetupError;

const STALE: Duration = Duration::from_secs(120);
const UPDATE: Duration = Duration::from_secs(10);
const RETRIES: u32 = 80;
const RETRY: Duration = Duration::from_millis(500);

fn failure() -> SetupError {
    SetupError::new(
        "credential-lock",
        "Could not lock the ChatGPT connection for an update. Try again.",
    )
}

struct Held(PathBuf);

impl Drop for Held {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

fn modified(folder: &Path) -> Option<SystemTime> {
    std::fs::metadata(folder).ok()?.modified().ok()
}

fn touch(folder: &Path) -> Option<SystemTime> {
    let now = std::fs::FileTimes::new().set_modified(SystemTime::now());
    std::fs::File::open(folder).ok()?.set_times(now).ok()?;
    modified(folder)
}

/// Whether the lock was taken; one its owner no longer keeps is replaced.
fn take(folder: &Path) -> bool {
    match std::fs::create_dir(folder) {
        Ok(()) => true,
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            let age = modified(folder).and_then(|at| at.elapsed().ok());
            age.is_some_and(|age| age > STALE)
                && std::fs::remove_dir(folder).is_ok()
                && std::fs::create_dir(folder).is_ok()
        }
        Err(_) => false,
    }
}

/// Runs `task` while holding the lock of `file`; it is stopped when another server took it over.
pub(super) async fn with_lock<T>(
    file: Option<&Path>,
    task: impl Future<Output = Result<T, SetupError>>,
) -> Result<T, SetupError> {
    let Some(file) = file else {
        return task.await;
    };
    let mut folder = file.as_os_str().to_owned();
    folder.push(".lock");
    let folder = PathBuf::from(folder);
    let mut attempts = 0;
    while !take(&folder) {
        if attempts == RETRIES {
            return Err(failure());
        }
        attempts += 1;
        tokio::time::sleep(RETRY).await;
    }
    let mut known = modified(&folder);
    let held = Held(folder);
    let taken_over = async {
        loop {
            tokio::time::sleep(UPDATE).await;
            if known.is_none() || modified(&held.0) != known {
                return;
            }
            known = touch(&held.0);
        }
    };
    tokio::select! {
        done = task => done,
        () = taken_over => Err(failure()),
    }
}
