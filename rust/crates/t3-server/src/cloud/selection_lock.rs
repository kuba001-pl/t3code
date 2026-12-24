//! `cloud/serviceSelectionLock.ts`: a lock directory both servers and their command lines honor.
//! Its one file names the owner by pid and boot, so a lock whose owner died can be taken over.

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::ownership::is_pid_alive;
use crate::time;

const RETRY_INTERVAL: Duration = Duration::from_millis(50);
const TIMEOUT: Duration = Duration::from_secs(30);
/// Owners from boots further apart than this are from different boots.
const SAME_BOOT_S: i64 = 60;

#[cfg(target_os = "linux")]
fn uptime_seconds() -> Option<f64> {
    let uptime = std::fs::read_to_string("/proc/uptime").ok()?;
    uptime.split_whitespace().next()?.parse().ok()
}

#[cfg(not(target_os = "linux"))]
fn uptime_seconds() -> Option<f64> {
    let output = std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", "kern.boottime"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    let seconds = text.split("sec = ").nth(1)?.split(',').next()?;
    Some(time::now_ms() as f64 / 1000.0 - seconds.trim().parse::<f64>().ok()?)
}

fn boot_epoch_seconds() -> i64 {
    (time::now_ms() as f64 / 1000.0 - uptime_seconds().unwrap_or_default()).round() as i64
}

/// Held until it is dropped. Not reentrant.
pub struct SelectionLock {
    directory: PathBuf,
    owner: String,
}

impl SelectionLock {
    pub async fn acquire(selection: &Path) -> io::Result<Self> {
        let mut directory = selection.as_os_str().to_owned();
        directory.push(".selection-lock");
        let directory = PathBuf::from(directory);
        if let Some(parent) = selection.parent() {
            create_private_dir(parent, true)?;
        }
        let owner = format!(
            "{}.{}.{}",
            std::process::id(),
            boot_epoch_seconds(),
            uuid::Uuid::new_v4()
        );
        let mut candidate = directory.as_os_str().to_owned();
        candidate.push(format!(".{owner}"));
        create_private_dir(Path::new(&candidate), false)?;
        let candidate = Candidate(PathBuf::from(candidate));
        create_private_file(&candidate.0.join(&owner))?;
        let deadline = Instant::now() + TIMEOUT;
        loop {
            // A rename cannot replace a directory with something in it.
            match std::fs::rename(&candidate.0, &directory) {
                Ok(()) => return Ok(Self { directory, owner }),
                Err(error) if is_taken(&error) => {}
                Err(error) => return Err(error),
            }
            remove_dead_owner(&directory)?;
            remove_empty(&directory)?;
            if Instant::now() >= deadline {
                return Err(io::Error::other(format!(
                    "Service selection is locked at {}. Retry when the other operation finishes.",
                    directory.display()
                )));
            }
            tokio::time::sleep(RETRY_INTERVAL).await;
        }
    }
}

/// The lock before it is published; gone however the attempt ends, a cancelled one included.
struct Candidate(PathBuf);

impl Drop for Candidate {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Drop for SelectionLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.directory.join(&self.owner));
        let _ = remove_empty(&self.directory);
    }
}

fn is_taken(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::AlreadyExists | io::ErrorKind::DirectoryNotEmpty
    ) || (cfg!(windows) && error.kind() == io::ErrorKind::PermissionDenied)
}

fn remove_empty(directory: &Path) -> io::Result<()> {
    match std::fs::remove_dir(directory) {
        Err(error) if error.kind() != io::ErrorKind::NotFound && !is_taken(&error) => Err(error),
        _ => Ok(()),
    }
}

/// Removes the file of an owner that is gone, never one that replaced it.
fn remove_dead_owner(directory: &Path) -> io::Result<()> {
    let owners: Vec<PathBuf> = match std::fs::read_dir(directory) {
        Ok(entries) => entries.flatten().map(|entry| entry.path()).collect(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let [owner] = &owners[..] else {
        return Ok(());
    };
    let name = owner
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let mut parts = name.split('.');
    let pid = parts.next().and_then(|pid| pid.parse::<u64>().ok());
    let pid = pid.filter(|pid| *pid > 0).ok_or_else(|| {
        io::Error::other(format!(
            "Invalid service selection lock owner at {}.",
            directory.display()
        ))
    })?;
    let earlier_boot = parts
        .next()
        .and_then(|boot| boot.parse::<i64>().ok())
        .is_some_and(|boot| (boot - boot_epoch_seconds()).abs() > SAME_BOOT_S);
    if !earlier_boot && is_pid_alive(pid) {
        return Ok(());
    }
    match std::fs::remove_file(owner) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn create_private_dir(path: &Path, recursive: bool) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(recursive);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

fn create_private_file(path: &Path) -> io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_the_lock_of_a_dead_owner_is_taken_over() {
        let home = tempfile::tempdir().unwrap();
        let selection = home.path().join("request");
        let directory = home.path().join("request.selection-lock");
        let held = SelectionLock::acquire(&selection).await.unwrap();
        let wait = tokio::time::timeout(
            Duration::from_millis(150),
            SelectionLock::acquire(&selection),
        );
        assert!(wait.await.is_err(), "its owner is alive");
        drop(held);
        assert!(!directory.exists());

        // A pid from an earlier boot is dead even when it is in use again.
        std::fs::create_dir(&directory).unwrap();
        let owner = format!("{}.1000.x", std::process::id());
        std::fs::write(directory.join(owner), "").unwrap();
        let taken = SelectionLock::acquire(&selection).await.unwrap();
        let names = std::fs::read_dir(home.path()).unwrap().count();
        assert_eq!(names, 1, "no candidate is left behind");
        drop(taken);
    }
}
