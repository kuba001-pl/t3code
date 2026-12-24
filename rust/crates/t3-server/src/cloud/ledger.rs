//! Relay clients this server started (`cloud/RelayClientLedger.ts`): `<stateDir>/relay-clients/
//! <pid>.json`, so the next server can stop the ones a crashed server left behind.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::{Value, json};

use crate::ownership::is_pid_alive;

const STOP_POLL_INTERVAL: Duration = Duration::from_millis(50);
const STOP_POLL_ATTEMPTS: u32 = 40;

struct Observed {
    start_time: String,
    command: String,
    zombie: bool,
}

#[cfg(target_os = "linux")]
fn observe(pid: u32) -> Option<Observed> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields: Vec<&str> = stat[stat.rfind(')')? + 1..].split_whitespace().collect();
    let command = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let command = String::from_utf8_lossy(&command);
    let command = command.strip_suffix('\0').unwrap_or(&command);
    Some(Observed {
        start_time: (*fields.get(19)?).to_owned(),
        command: command.replace('\0', " "),
        zombie: fields.first() == Some(&"Z"),
    })
}

/// `ps` needs the C locale and UTC for a start time that always reads the same.
#[cfg(not(target_os = "linux"))]
fn observe(pid: u32) -> Option<Observed> {
    let output = std::process::Command::new("/bin/ps")
        .args(["-ww", "-o", "pid=,stat=,lstart=,args=", "-p"])
        .arg(pid.to_string())
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let line = regex::Regex::new(
        r"(?m)^\s*(\d+)\s+(\S+)\s+(\w{3} \w{3} +\d{1,2} \d{2}:\d{2}:\d{2} \d{4})\s+(.*)$",
    )
    .expect("ps line");
    let text = String::from_utf8_lossy(&output.stdout);
    line.captures_iter(&text)
        .find(|line| line[1].parse() == Ok(pid))
        .map(|line| Observed {
            zombie: line[2].starts_with('Z'),
            start_time: line[3].to_owned(),
            command: line[4].trim_end().to_owned(),
        })
}

/// A process by more than its pid, which another one may have by now.
struct Identity {
    pid: u32,
    start_time: String,
    /// Missing for a server: a process may rewrite its own arguments.
    command: Option<String>,
}

#[derive(PartialEq, Eq)]
enum Fate {
    Running,
    Gone,
    /// The pid exists but cannot be read, so nothing follows from it.
    Unknown,
}

impl Identity {
    fn decode(value: &Value) -> Option<Self> {
        Some(Self {
            pid: u32::try_from(value["pid"].as_u64()?).ok()?,
            start_time: value["startTime"].as_str()?.to_owned(),
            command: match value.get("command") {
                None => None,
                Some(command) => Some(command.as_str()?.to_owned()),
            },
        })
    }

    fn fate(&self) -> Fate {
        match observe(self.pid) {
            None if is_pid_alive(u64::from(self.pid)) => Fate::Unknown,
            Some(now)
                if !now.zombie
                    && now.start_time == self.start_time
                    && self.command.as_ref().is_none_or(|it| *it == now.command) =>
            {
                Fate::Running
            }
            _ => Fate::Gone,
        }
    }

    /// Stops a relay client nobody owns. Whether it is gone.
    async fn stop(&self) -> bool {
        let mut fate = self.fate();
        if fate != Fate::Running {
            return fate == Fate::Gone;
        }
        eprintln!(
            "Stopping a relay client left by a previous T3 Code server: pid {}",
            self.pid
        );
        let Ok(pid) = i32::try_from(self.pid) else {
            return false;
        };
        for signal in [Signal::SIGTERM, Signal::SIGKILL] {
            let _ = kill(Pid::from_raw(pid), signal);
            for _ in 0..STOP_POLL_ATTEMPTS {
                tokio::time::sleep(STOP_POLL_INTERVAL).await;
                fate = self.fate();
                if fate != Fate::Running {
                    return fate == Fate::Gone;
                }
            }
        }
        false
    }
}

fn directory(state_dir: &Path) -> PathBuf {
    state_dir.join("relay-clients")
}

/// Records a started relay client; the returned file is to be removed once it has stopped.
pub fn track(state_dir: &Path, pid: u32) -> Option<PathBuf> {
    let owner = std::process::id();
    // A program that has only just been started has no arguments for a moment.
    let started = (0..100).find_map(|_| {
        let client = observe(pid)?;
        if client.command.is_empty() && !client.zombie {
            std::thread::sleep(Duration::from_millis(1));
            return None;
        }
        Some(client)
    });
    let recorded = started
        .filter(|client| !client.zombie)
        .zip(observe(owner))
        .and_then(|(client, server)| {
            let entry = json!({
                "version": 1,
                "client": {"pid": pid, "startTime": client.start_time, "command": client.command},
                "owner": {"pid": owner, "startTime": server.start_time},
            });
            let directory = directory(state_dir);
            std::fs::create_dir_all(&directory).ok()?;
            let path = directory.join(format!("{pid}.json"));
            // A temporary file of this kind is private to its owner, as Node's is.
            let mut file = tempfile::NamedTempFile::new_in(&directory).ok()?;
            std::io::Write::write_all(&mut file, entry.to_string().as_bytes()).ok()?;
            file.as_file().sync_all().ok()?;
            file.persist(&path).ok()?;
            Some(path)
        });
    if recorded.is_none() {
        eprintln!(
            "Could not record the relay client; it will keep running if this server crashes: pid {pid}"
        );
    }
    recorded
}

/// The hidden command that runs [`guard`].
pub const GUARD: &str = "__relay-client-guard";

/// Node starts its child processes through a helper that ends them when the server is killed; a
/// tunnel must not stay open without its server here either. One helper serves all relay clients.
pub fn start_guard(state_dir: &Path) {
    static GUARDED: Mutex<Option<std::process::Child>> = Mutex::new(None);
    let mut guarded = GUARDED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(guard) = guarded.as_mut()
        && matches!(guard.try_wait(), Ok(None))
    {
        return;
    }
    let started = std::env::current_exe().and_then(|program| {
        let mut command = std::process::Command::new(program);
        // Away from the terminal's signals, which are for the server.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        command
            .arg(GUARD)
            .arg(state_dir)
            .env_clear()
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
    });
    match started {
        Ok(guard) => *guarded = Some(guard),
        Err(error) => eprintln!("A killed server would leave its relay client running: {error}"),
    }
}

/// Waits for the server, which holds the other end of the input, and stops what it left behind.
pub async fn guard(state_dir: &Path) {
    let mut input = tokio::io::stdin();
    let _ = tokio::io::copy(&mut input, &mut tokio::io::sink()).await;
    // A dying process closes its files before it is seen to be gone.
    for delay in [50, 250, 1000] {
        tokio::time::sleep(Duration::from_millis(delay)).await;
        reap_orphans(state_dir).await;
    }
}

/// Stops the relay clients whose server is gone, before this server starts one of its own.
pub async fn reap_orphans(state_dir: &Path) {
    let entries = std::fs::read_dir(directory(state_dir));
    for path in entries.into_iter().flatten().flatten().map(|e| e.path()) {
        let named_by_pid = path
            .file_name()
            .and_then(|name| name.to_str()?.strip_suffix(".json"))
            .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()));
        if !named_by_pid {
            continue;
        }
        let entry: Value = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let owner = Identity::decode(&entry["owner"]);
        let client = Identity::decode(&entry["client"]);
        if let (1, Some(owner), Some(client)) =
            (entry["version"].as_i64().unwrap_or(0), owner, client)
            && (owner.fate() != Fate::Gone || !client.stop().await)
        {
            continue;
        }
        if let Err(error) = std::fs::remove_file(&path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("Could not clean up a recorded relay client: {error}");
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_a_client_whose_server_is_gone_is_stopped() {
        let home = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let path = track(home.path(), child.id()).unwrap();
        reap_orphans(home.path()).await;
        assert!(child.try_wait().unwrap().is_none(), "its server still runs");

        let mut entry: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        entry["owner"]["startTime"] = json!("1");
        let recorded = entry["client"]["startTime"].take();
        entry["client"]["startTime"] = json!("2");
        std::fs::write(&path, entry.to_string()).unwrap();
        reap_orphans(home.path()).await;
        assert!(
            child.try_wait().unwrap().is_none(),
            "another process has the pid"
        );
        assert!(!path.exists());

        entry["client"]["startTime"] = recorded;
        std::fs::write(&path, entry.to_string()).unwrap();
        reap_orphans(home.path()).await;
        assert!(!child.wait().unwrap().success());
        assert!(!path.exists());
    }
}
