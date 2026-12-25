//! A record of the server this app started, so the next start can stop one that outlived an app
//! that crashed (`DesktopBackendRecovery.ts`). Such a server ends by itself within seconds; this
//! is for one that hangs. The app's single-instance lock guards the record.

use std::path::{Path, PathBuf};
use std::time::Duration;

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};

const TERMINATE_GRACE: Duration = Duration::from_secs(5);
const KILL_GRACE: Duration = Duration::from_secs(1);
const POLL: Duration = Duration::from_millis(100);

/// A process id with the moment it started, which together name one process for good.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Identity {
    pid: i32,
    started: String,
}

#[derive(Serialize, Deserialize)]
struct Record {
    app: Identity,
    server: Identity,
}

#[cfg(target_os = "linux")]
fn identify(pid: i32) -> Option<Identity> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name is in parentheses and may hold any character.
    let fields: Vec<&str> = stat.rsplit_once(") ")?.1.split(' ').collect();
    // A zombie holds nothing and cannot be stopped.
    let ticks = fields.get(19).filter(|_| fields[0] != "Z")?;
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let started = format!("{}:{ticks}", boot.trim());
    Some(Identity { pid, started })
}

#[cfg(not(target_os = "linux"))]
fn identify(pid: i32) -> Option<Identity> {
    let shown = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "stat=,lstart="])
        .envs([("LC_ALL", "C"), ("TZ", "UTC")])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&shown.stdout).into_owned();
    let (state, started) = text.trim().split_once(' ')?;
    (!state.starts_with('Z')).then(|| Identity {
        pid,
        started: started.trim().to_owned(),
    })
}

impl Identity {
    fn is_running(&self) -> bool {
        identify(self.pid).as_ref() == Some(self)
    }

    async fn ends_within(&self, grace: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + grace;
        while self.is_running() {
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(POLL).await;
        }
        true
    }
}

fn path(config_dir: &Path) -> PathBuf {
    config_dir.join("local-server.json")
}

/// Removes the record once the server has been seen to end.
pub struct Tracked(PathBuf);

impl Tracked {
    pub fn ended(self) {
        let _ = std::fs::remove_file(self.0);
    }
}

pub fn track(config_dir: &Path, server: u32) -> Option<Tracked> {
    let own = i32::try_from(std::process::id()).ok()?;
    let record = Record {
        app: identify(own)?,
        server: identify(i32::try_from(server).ok()?)?,
    };
    let path = path(config_dir);
    let text = serde_json::to_vec(&record).ok()?;
    match crate::credentials::write_private(&path, &text) {
        Ok(()) => Some(Tracked(path)),
        Err(error) => {
            eprintln!("could not record the local server: {error}");
            None
        }
    }
}

/// Stops the server of an app that is gone.
pub async fn recover(config_dir: &Path) {
    let path = path(config_dir);
    let Ok(text) = std::fs::read(&path) else {
        return;
    };
    if let Ok(Record { app, server }) = serde_json::from_slice(&text) {
        if app.is_running() {
            return;
        }
        if server.is_running() {
            eprintln!(
                "stopping a server left by an earlier start (pid {})",
                server.pid
            );
            let pid = Pid::from_raw(server.pid);
            let _ = kill(pid, Signal::SIGTERM);
            if !server.ends_within(TERMINATE_GRACE).await {
                let _ = kill(pid, Signal::SIGKILL);
                if !server.ends_within(KILL_GRACE).await {
                    return;
                }
            }
        }
    }
    let _ = std::fs::remove_file(path);
}
