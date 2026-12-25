//! Which CLIs a server started (`process/providerProcesses.ts`): one record per launch in
//! `<state dir>/provider-processes`, so a server that starts after a crash can end what the crashed
//! one left. A process is only ever trusted by its id and start time together.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};

const REAP_ATTEMPTS: usize = 100;
const REAP_INTERVAL: Duration = Duration::from_millis(10);

/// A running process as `/proc/<pid>/stat` shows it; zombies are not running.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Process {
    pub pid: i32,
    pub parent: i32,
    pub group: i32,
    /// Clock ticks after boot; seconds since 1970 where `ps` tells it.
    pub started: u64,
}

pub fn process(pid: i32) -> Option<Process> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    (*fields.first()? != "Z").then_some(())?;
    Some(Process {
        pid,
        parent: fields.get(1)?.parse().ok()?,
        group: fields.get(2)?.parse().ok()?,
        started: fields.get(19)?.parse().ok()?,
    })
}

/// Returns once the process is gone, without collecting its exit status.
#[cfg_attr(
    target_os = "linux",
    expect(
        deprecated,
        reason = "the replacement is unsafe for types that may close their descriptor; an `OwnedFd` cannot"
    )
)]
pub async fn exited(pid: i32) {
    #[cfg(target_os = "linux")]
    if let Some(id) = Pid::from_raw(pid)
        && let Ok(fd) = rustix::process::pidfd_open(id, rustix::process::PidfdFlags::NONBLOCK)
        && let Ok(fd) = tokio::io::unix::AsyncFd::with_interest(fd, tokio::io::Interest::READABLE)
    {
        let _ = fd.readable().await;
        return;
    }
    let started = process(pid);
    while started.is_some() && process(pid) == started {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Every running process; empty when the table cannot be read.
#[cfg(target_os = "linux")]
pub async fn table() -> Vec<Process> {
    let read = || -> std::io::Result<Vec<Process>> {
        Ok(std::fs::read_dir("/proc")?
            .filter_map(|entry| process(entry.ok()?.file_name().to_str()?.parse().ok()?))
            .collect())
    };
    let table = tokio::task::spawn_blocking(read).await;
    table.ok().and_then(Result::ok).unwrap_or_default()
}

/// Which of these carry `marker` (`NAME=value`) in the environment they were launched with.
#[cfg(target_os = "linux")]
pub async fn marked(processes: Vec<Process>, marker: &str) -> Vec<Process> {
    let marker = marker.as_bytes().to_vec();
    let find = move || {
        let has = |process: &Process| {
            std::fs::read(format!("/proc/{}/environ", process.pid))
                .is_ok_and(|environ| environ.split(|byte| *byte == 0).any(|pair| pair == marker))
        };
        processes.into_iter().filter(has).collect()
    };
    tokio::task::spawn_blocking(find).await.unwrap_or_default()
}

/// `ps` in the C locale and UTC, or nothing.
#[cfg(not(target_os = "linux"))]
async fn ps(args: &[&str]) -> String {
    let output = tokio::process::Command::new("ps")
        .args(args)
        .env("LC_ALL", "C")
        .env("TZ", "UTC0")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    // `ps -p` fails when any of the processes is gone but still lists the rest.
    match tokio::time::timeout(Duration::from_secs(5), output).await {
        Ok(Ok(output)) => String::from_utf8_lossy(&output.stdout).into_owned(),
        _ => String::new(),
    }
}

#[cfg(not(target_os = "linux"))]
pub async fn table() -> Vec<Process> {
    parse_table(&ps(&["-A", "-o", "pid=,ppid=,pgid=,lstart="]).await)
}

#[cfg(not(target_os = "linux"))]
pub async fn marked(processes: Vec<Process>, marker: &str) -> Vec<Process> {
    if processes.is_empty() {
        return processes;
    }
    let ids = |pids: &mut dyn Iterator<Item = i32>| {
        pids.map(|pid| pid.to_string())
            .collect::<Vec<_>>()
            .join(",")
    };
    let all = ids(&mut processes.iter().map(|process| process.pid));
    // It appends each process's environment to its arguments.
    let listed = ps(&["-E", "-ww", "-o", "pid=,command=", "-p", &all]).await;
    let found = marked_in(&processes, &listed, marker);
    let launchd = ids(&mut found
        .iter()
        .filter(|(_, root)| root.parent == 1)
        .map(|(_, root)| root.pid));
    let programs = if launchd.is_empty() {
        String::new()
    } else {
        ps(&["-ww", "-o", "pid=,comm=", "-p", &launchd]).await
    };
    without_apps(found, &programs)
}

/// `ps -A -o pid=,ppid=,pgid=,lstart=`.
#[cfg(any(test, not(target_os = "linux")))]
fn parse_table(table: &str) -> Vec<Process> {
    let parse = |line: &str| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [pid, parent, group, started @ ..] = &fields[..] else {
            return None;
        };
        let started = jiff::civil::DateTime::strptime("%a %b %d %H:%M:%S %Y", started.join(" "))
            .ok()?
            .to_zoned(jiff::tz::TimeZone::UTC)
            .ok()?;
        Some(Process {
            pid: pid.parse().ok()?,
            parent: parent.parse().ok()?,
            group: group.parse().ok()?,
            started: u64::try_from(started.timestamp().as_second()).ok()?,
        })
    };
    table.lines().filter_map(parse).collect()
}

/// The marked processes, each with the topmost of its ancestors below launchd.
#[cfg(any(test, not(target_os = "linux")))]
fn marked_in(processes: &[Process], listed: &str, marker: &str) -> Vec<(Process, Process)> {
    let is_marked = |process: &&Process| {
        listed.lines().any(|line| {
            let mut words = line.split_whitespace();
            words.next().and_then(|pid| pid.parse().ok()) == Some(process.pid)
                && words.any(|word| word == marker)
        })
    };
    let root = |process: &Process| {
        let mut current = process.clone();
        let mut seen = vec![current.pid];
        while current.parent != 1
            && let Some(parent) = processes.iter().find(|found| found.pid == current.parent)
            && !seen.contains(&parent.pid)
        {
            seen.push(parent.pid);
            current = parent.clone();
        }
        current
    };
    processes
        .iter()
        .filter(is_marked)
        .map(|process| (process.clone(), root(process)))
        .collect()
}

/// Leaves out macOS apps the CLI only opened: launchd runs them, and they are the user's. An app is
/// told by its program, never by an argument; one whose program is unknown is spared too.
#[cfg(any(test, not(target_os = "linux")))]
fn without_apps(found: Vec<(Process, Process)>, programs: &str) -> Vec<Process> {
    static APP: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^/(?:.+/)?[^/]+\.app/Contents/MacOS/.+").expect("app pattern")
    });
    let program = |pid: i32| {
        programs.lines().find_map(|line| {
            let (found, program) = line.trim().split_once(char::is_whitespace)?;
            (found.parse() == Ok(pid)).then(|| program.trim_start())
        })
    };
    found
        .into_iter()
        .filter(|(_, root)| {
            root.parent != 1 || program(root.pid).is_some_and(|program| !APP.is_match(program))
        })
        .map(|(process, _)| process)
        .collect()
}

pub struct ProviderProcesses {
    dir: PathBuf,
    boot: String,
    hostname: String,
    state_dir: String,
    owner: Process,
    /// Another running server uses this home; its agents share the slice.
    pub has_other_live_owner: bool,
    /// The server's identity, published before its first provider.
    _own: Registration,
}

/// Removes the record when dropped.
pub struct Registration(PathBuf);

impl Drop for Registration {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct Owner<'a> {
    boot: &'a str,
    hostname: &'a str,
    state_dir: &'a str,
    process: &'a Process,
}

/// A rename keeps a starting server from seeing a partial write.
fn write_record(
    dir: &Path,
    owner: &Owner<'_>,
    cli: Option<&Process>,
) -> std::io::Result<Registration> {
    let id = uuid::Uuid::new_v4().to_string();
    let started = |process: &Process| format!("{}:{}", owner.boot, process.started);
    let processes: Vec<Value> = cli
        .into_iter()
        .map(|cli| json!({"pid": cli.pid, "startTime": started(cli), "pgid": cli.group}))
        .collect();
    let record = json!({
        "version": 1,
        "instanceId": id,
        "hostname": owner.hostname,
        "stateDir": owner.state_dir,
        "owner": {"pid": owner.process.pid, "startTime": started(owner.process)},
        "processes": processes,
    });
    let path = dir.join(format!("{id}.json"));
    let pending = dir.join(format!("{id}.json.pending"));
    std::fs::write(&pending, record.to_string())?;
    std::fs::rename(&pending, &path)?;
    Ok(Registration(path))
}

/// A recorded process: its id, start time and, for a CLI, its group. Anything else than what a
/// server writes never authorizes a signal.
fn recorded(value: &Value) -> Option<(i32, String)> {
    let pid = i32::try_from(value["pid"].as_i64()?).ok()?;
    (pid >= 2).then(|| Some((pid, value["startTime"].as_str()?.to_owned())))?
}

struct Record {
    owner: (i32, String),
    clis: Vec<(i32, String)>,
}

fn read_record(path: &Path, hostname: &str, state_dir: &str) -> Option<Record> {
    let record: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let is_ours = record["version"] == 1
        && record["instanceId"].is_string()
        && record["hostname"] == hostname
        && record["stateDir"] == state_dir;
    let clis = record["processes"].as_array().filter(|_| is_ours)?;
    Some(Record {
        owner: recorded(&record["owner"])?,
        clis: clis
            .iter()
            .map(|cli| cli["pgid"].as_i64().and(recorded(cli)))
            .collect::<Option<_>>()?,
    })
}

impl ProviderProcesses {
    /// Publishes this server, then ends the CLIs of servers that are gone.
    pub async fn start(state_dir: &Path) -> std::io::Result<Self> {
        let dir = state_dir.join("provider-processes");
        let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?
            .trim()
            .to_owned();
        let hostname = rustix::system::uname()
            .nodename()
            .to_string_lossy()
            .into_owned();
        let state_dir = state_dir.to_string_lossy().into_owned();
        let own_pid = rustix::process::getpid().as_raw_nonzero().get();
        let owner = process(own_pid)
            .ok_or_else(|| std::io::Error::other("Cannot identify provider owner"))?;
        std::fs::create_dir_all(&dir)?;
        let own = Owner {
            boot: &boot,
            hostname: &hostname,
            state_dir: &state_dir,
            process: &owner,
        };
        let registration = write_record(&dir, &own, None)?;
        let is_running = |(pid, started): &(i32, String)| {
            process(*pid).is_some_and(|found| format!("{boot}:{}", found.started) == *started)
        };
        let mut has_other_live_owner = false;
        for entry in std::fs::read_dir(&dir)?.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            let Some(record) = read_record(&path, &hostname, &state_dir) else {
                continue;
            };
            if is_running(&record.owner) {
                has_other_live_owner |= record.owner.0 != own_pid;
                continue;
            }
            let mut survived = false;
            for cli in &record.clis {
                if cli.0 == own_pid || !is_running(cli) {
                    continue;
                }
                if let Some(pid) = Pid::from_raw(cli.0) {
                    let _ = kill_process(pid, Signal::KILL);
                }
                let mut attempts = 0;
                while is_running(cli) && attempts < REAP_ATTEMPTS {
                    attempts += 1;
                    tokio::time::sleep(REAP_INTERVAL).await;
                }
                survived |= is_running(cli);
            }
            // A CLI that cannot be killed must not keep the server down; its record stays, so the
            // next start tries again.
            if survived {
                crate::cli::warn(&format!(
                    "Could not stop a provider left by a previous server. file={}",
                    path.display()
                ));
                continue;
            }
            let _ = std::fs::remove_file(&path);
        }
        Ok(Self {
            dir,
            boot,
            hostname,
            state_dir,
            owner,
            has_other_live_owner,
            _own: registration,
        })
    }

    /// Records a CLI this server started.
    pub fn register(&self, pid: i32) -> std::io::Result<Registration> {
        let cli = process(pid)
            .filter(|cli| cli.parent == self.owner.pid)
            .ok_or_else(|| std::io::Error::other("Cannot identify spawned provider"))?;
        let owner = Owner {
            boot: &self.boot,
            hostname: &self.hostname,
            state_dir: &self.state_dir,
            process: &self.owner,
        };
        write_record(&self.dir, &owner, Some(&cli))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_detached_job_is_told_from_an_app_the_cli_opened() {
        let table = parse_table(
            "  90     1    90 Fri Dec 25 01:00:00 2026\n  91    90    90 Fri Dec 25 01:00:01 2026\n \
             92     1    92 Sat Dec  5 09:08:07 2026\n  93     1    93 Fri Dec 25 01:00:03 2026\n",
        );
        assert_eq!(table.len(), 4);
        assert_eq!(table[2].started, 1_796_461_687);
        let listed = "90 /Applications/Notes.app/Contents/MacOS/Notes CLI=1\n91 helper CLI=1\n\
                      92 node /x/Notes.app/Contents/MacOS/Notes CLI=1\n93 sleep CLI=2\n";
        let programs = "90 /Applications/Notes.app/Contents/MacOS/Notes\n92 /usr/bin/node\n";
        let kept = without_apps(marked_in(&table, listed, "CLI=1"), programs);
        assert_eq!(kept.iter().map(|job| job.pid).collect::<Vec<_>>(), [92]);
    }

    /// Another server's record, or one of a process whose id was reused, never costs a process.
    #[tokio::test]
    async fn only_the_clis_of_a_dead_server_on_this_home_are_ended() {
        let home = tempfile::tempdir().unwrap();
        let mut left = Vec::new();
        for _ in 0..4 {
            left.push(
                tokio::process::Command::new("sleep")
                    .arg("300")
                    .kill_on_drop(true)
                    .spawn()
                    .unwrap(),
            );
        }
        let pids: Vec<i32> = left
            .iter()
            .map(|child| child.id().and_then(|id| i32::try_from(id).ok()).unwrap())
            .collect();
        let processes = ProviderProcesses::start(home.path()).await.unwrap();
        let state_dir = processes.state_dir.clone();
        let dead = Process {
            started: processes.owner.started + 1,
            ..processes.owner.clone()
        };
        let record = |state_dir: &str, owner: &Process, pid: i32, later: u64| {
            let owner = Owner {
                boot: &processes.boot,
                hostname: &processes.hostname,
                state_dir,
                process: owner,
            };
            let mut cli = process(pid).unwrap();
            cli.started += later;
            std::mem::forget(write_record(&processes.dir, &owner, Some(&cli)).unwrap());
        };
        record(&state_dir, &dead, pids[0], 0);
        record("/another/home", &dead, pids[1], 0);
        record(&state_dir, &processes.owner, pids[2], 0);
        record(&state_dir, &dead, pids[3], 1);
        let _next = ProviderProcesses::start(home.path()).await.unwrap();
        let running: Vec<bool> = pids.iter().map(|pid| process(*pid).is_some()).collect();
        assert_eq!(running, [false, true, true, true]);
    }
}
