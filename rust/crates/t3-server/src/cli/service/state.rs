//! `service-state.json`: the version the service runs and how its last update went
//! (`cloud/serviceProtocol.ts`), written so that a power cut leaves the old file or the new one.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::manager::{STATE_FILE, compare_versions, is_exact_version};

pub const PROTOCOL: u8 = 4;
pub const CONTEXT_ENV: &str = "T3_SERVICE_LAUNCHER_CONTEXT";

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum UpdateStatus {
    Pending,
    Committed,
    RolledBack,
    Failed,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Update {
    pub id: String,
    pub from_version: String,
    pub target_version: String,
    /// Of a pending update only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub db_path: Option<PathBuf>,
    pub status: UpdateStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl Update {
    pub fn is_pending(&self) -> bool {
        self.status == UpdateStatus::Pending
    }

    /// How it ended.
    pub fn ended(&self, status: UpdateStatus, reason: Option<String>) -> Self {
        Self {
            db_path: None,
            status,
            reason,
            ..self.clone()
        }
    }

    /// The version that runs with this record.
    fn selected(&self) -> &str {
        match self.status {
            UpdateStatus::Committed => &self.target_version,
            _ => &self.from_version,
        }
    }

    fn is_valid(&self) -> bool {
        !self.id.trim().is_empty()
            && is_exact_version(&self.from_version)
            && is_exact_version(&self.target_version)
            && self.is_pending() == self.db_path.is_some()
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct State {
    pub protocol: u8,
    pub active_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<Update>,
}

impl State {
    pub fn on(version: &str) -> Self {
        Self {
            protocol: PROTOCOL,
            active_version: version.to_owned(),
            update: None,
        }
    }

    /// Protocol 2 had only the version; 3 has this same shape.
    pub fn parse(text: &str) -> Option<Self> {
        let state: Self = serde_json::from_str(text).ok()?;
        let consistent = match &state.update {
            None => true,
            Some(update) => {
                state.protocol > 2
                    && update.is_valid()
                    && compare_versions(&update.target_version, &update.from_version).is_gt()
                    && update.selected() == state.active_version
            }
        };
        let known = (2..=PROTOCOL).contains(&state.protocol);
        (known && consistent && is_exact_version(&state.active_version)).then_some(Self {
            protocol: PROTOCOL,
            ..state
        })
    }

    pub fn path(base_dir: &Path) -> PathBuf {
        base_dir.join("runtime").join(STATE_FILE)
    }

    /// `None` when there is none; an error when it is not one this version understands.
    pub fn read(base_dir: &Path) -> io::Result<Option<Self>> {
        match fs::read_to_string(Self::path(base_dir)) {
            Ok(text) => Self::parse(&text)
                .map(Some)
                .ok_or_else(|| io::Error::other("Service state is invalid or unsupported.")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn write(&self, base_dir: &Path) -> io::Result<()> {
        let text = serde_json::to_string_pretty(self)?;
        replace_durably(&Self::path(base_dir), format!("{text}\n").as_bytes())
    }

    /// Whether `other` selects the same version for the same reason.
    pub fn is_same_selection(&self, other: &Self) -> bool {
        let update = |state: &Self| {
            let update = state.update.as_ref();
            update.map(|update| (update.id.clone(), update.status))
        };
        self.active_version == other.active_version && update(self) == update(other)
    }
}

/// What the launcher tells the server it starts.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Context {
    pub protocol: u8,
    pub child_version: String,
    /// The launcher's process, which tells its server from what that starts.
    pub launcher: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<Update>,
}

/// What the server asks of the launcher, over the socket it has as its standard input.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum Request {
    RequestUpdate {
        target_version: String,
        db_path: PathBuf,
    },
    Prepared {
        update_id: String,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum Reply {
    UpdateAccepted { update_id: String },
    UpdateRejected { reason: String },
    Committed { update_id: String },
}

pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

pub fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// Puts `contents` in place of the file, on the disk before the rename is.
pub fn replace_durably(path: &Path, contents: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("/"));
    create_private_dir(dir)?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let temp = dir.join(format!(".{name}.{}", uuid::Uuid::new_v4()));
    let written = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(contents)?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        sync_dir(dir)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written
}

/// `acquireServiceSelectionLock`: held while the state or the unit is read and rewritten. A
/// folder with its owner's name in it, so that Node's commands honour it as well.
pub struct SelectionLock {
    lock: PathBuf,
    owner: String,
}

const LOCK_WAIT: Duration = Duration::from_secs(30);
const LOCK_POLL: Duration = Duration::from_millis(50);

/// Coarse, since a process id means nothing after the machine started again.
fn boot_seconds() -> i64 {
    let uptime = fs::read_to_string("/proc/uptime").ok();
    let uptime = uptime.and_then(|text| text.split('.').next()?.parse::<i64>().ok());
    match uptime {
        Some(uptime) => crate::time::now_ms() / 1000 - uptime,
        None => mac_boot_seconds().unwrap_or_default(),
    }
}

fn mac_boot_seconds() -> Option<i64> {
    let output = std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", "kern.boottime"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.split_once("sec = ")?
        .1
        .split(',')
        .next()?
        .trim()
        .parse()
        .ok()
}

impl SelectionLock {
    pub fn acquire(path: &Path) -> io::Result<Self> {
        let dir = path.parent().unwrap_or(Path::new("/"));
        create_private_dir(dir)?;
        let mut lock = path.as_os_str().to_owned();
        lock.push(".selection-lock");
        let lock = PathBuf::from(lock);
        let boot = boot_seconds();
        let owner = format!("{}.{boot}.{}", std::process::id(), uuid::Uuid::new_v4());
        let mut candidate = lock.as_os_str().to_owned();
        candidate.push(format!(".{owner}"));
        let candidate = PathBuf::from(candidate);
        fs::DirBuilder::new().mode(0o700).create(&candidate)?;
        let result = fs::write(candidate.join(&owner), "")
            .and_then(|()| Self::publish(&candidate, &lock, boot));
        if result.is_err() {
            let _ = fs::remove_dir_all(&candidate);
        }
        result.map(|()| Self { lock, owner })
    }

    /// A rename cannot replace another populated folder.
    fn publish(candidate: &Path, lock: &Path, boot: i64) -> io::Result<()> {
        let deadline = Instant::now() + LOCK_WAIT;
        loop {
            match fs::rename(candidate, lock) {
                Ok(()) => return Ok(()),
                Err(error) => match error.kind() {
                    io::ErrorKind::AlreadyExists | io::ErrorKind::DirectoryNotEmpty => {}
                    _ => return Err(error),
                },
            }
            let held = fs::read_dir(lock).into_iter().flatten().flatten();
            let abandoned =
                held.filter(|owner| is_dead(&owner.file_name().to_string_lossy(), boot));
            for owner in abandoned {
                let _ = fs::remove_file(owner.path());
            }
            let _ = fs::remove_dir(lock);
            if Instant::now() >= deadline {
                return Err(io::Error::other(format!(
                    "Service selection is locked at {}. Retry when the other operation finishes.",
                    lock.display()
                )));
            }
            std::thread::sleep(LOCK_POLL);
        }
    }
}

impl Drop for SelectionLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.lock.join(&self.owner));
        let _ = fs::remove_dir(&self.lock);
    }
}

fn is_dead(owner: &str, boot: i64) -> bool {
    let mut parts = owner.split('.');
    let mut number = || parts.next().and_then(|part| part.parse::<i64>().ok());
    let (Some(pid), Some(owner_boot)) = (number(), number()) else {
        return false;
    };
    let pid = i32::try_from(pid).unwrap_or_default();
    (owner_boot - boot).abs() > 60
        || nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None)
            == Err(nix::errno::Errno::ESRCH)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_that_contradicts_its_version_is_refused() {
        let state = |active: &str, status: &str| {
            let db = if status == "pending" {
                r#","dbPath":"/db""#
            } else {
                ""
            };
            State::parse(&format!(
                r#"{{"protocol":4,"activeVersion":"{active}","update":{{"id":"u","fromVersion":"1.0.0","targetVersion":"1.1.0","status":"{status}"{db}}}}}"#
            ))
        };
        assert!(state("1.0.0", "pending").is_some());
        assert!(state("1.1.0", "pending").is_none());
        assert!(state("1.1.0", "committed").is_some());
        assert!(state("1.0.0", "committed").is_none());
        assert!(state("1.0.0", "rolled-back").is_some());
        let old = State::parse(r#"{"protocol":2,"activeVersion":"1.0.0"}"#).unwrap();
        assert_eq!(old, State::on("1.0.0"));
        assert!(State::parse(r#"{"protocol":5,"activeVersion":"1.0.0"}"#).is_none());
    }

    #[test]
    fn only_one_holds_the_selection_and_a_dead_owner_does_not() {
        let dir = std::env::temp_dir().join(format!("t3-lock-{}", uuid::Uuid::new_v4()));
        let path = dir.join("state.json");
        let first = SelectionLock::acquire(&path).unwrap();
        let waiting = std::thread::spawn({
            let path = path.clone();
            move || SelectionLock::acquire(&path).map(|_| Instant::now())
        });
        std::thread::sleep(Duration::from_millis(120));
        let released = Instant::now();
        drop(first);
        assert!(waiting.join().unwrap().unwrap() >= released);
        let left = dir.join("state.json.selection-lock");
        fs::create_dir(&left).unwrap();
        fs::write(left.join("1.12345.gone"), "").unwrap();
        assert!(SelectionLock::acquire(&path).is_ok());
        fs::remove_dir_all(dir).unwrap();
    }
}
