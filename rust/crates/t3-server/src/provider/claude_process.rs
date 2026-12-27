//! How Claude Code runs (`spawnClaudeProcessGroup`): as leader of its own process group, watched by
//! a shell that ends the group once this server is gone, and followed while it works, so that jobs
//! which left the group end with it where no agent scope holds them.

use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use rustix::process::{Pid, Signal, kill_process, kill_process_group};
use tokio::process::Command;

use super::child::GroupChild;
use super::lock;
use crate::agent_scope::Unit;
use crate::provider_processes::{self, Process};

/// Names one CLI in the environment of every process it starts, so a detached job is found by it.
const MARKER: &str = "T3CODE_CLAUDE_CLI";
const POLL: Duration = Duration::from_secs(1);
const OPEN_POLL: Duration = Duration::from_millis(2);
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// The CLI starts once a line comes through the pipe `$1`, which only this server writes to; the
/// pipe's end stops the whole group, a crash of the server included. The shell enters the folder
/// itself: a mount that hangs would otherwise stall the server.
const WATCH_SCRIPT: &str = r#"exec 3<"$1" || exit 1
read -r _ <&3 || exit 1
{ trap '' TERM; read -r _ <&3; kill -TERM 0; sleep 5; kill -KILL 0; } </dev/null >/dev/null 2>&1 &
cd -P -- "$2" || exit 125
shift 2
exec "$@" 3<&-"#;

/// Starts a CLI. `prepare` sets its environment and pipes.
pub(super) async fn spawn(
    binary: &str,
    args: &[String],
    cwd: &Path,
    unit: Option<Unit>,
    prepare: impl FnOnce(&mut Command),
) -> std::io::Result<(GroupChild, Option<Arc<Tree>>)> {
    let folder = tempfile::Builder::new().prefix("t3-claude-").tempdir()?;
    let pipe = folder.path().join("alive");
    nix::unistd::mkfifo(
        &pipe,
        nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
    )?;
    let mut command = Command::new("/bin/sh");
    command.args(["-c", WATCH_SCRIPT, "t3-claude"]).arg(&pipe);
    // Relative to the server's folder; the `./` keeps CDPATH out of it.
    command.arg(if cwd.is_absolute() {
        cwd.to_owned()
    } else {
        Path::new(".").join(cwd)
    });
    command.arg(binary).args(args);
    prepare(&mut command);
    let marker = unit
        .is_none()
        .then(|| format!("{MARKER}={}", uuid::Uuid::new_v4()));
    if let Some((name, id)) = marker.as_deref().and_then(|marker| marker.split_once('=')) {
        command.env(name, id);
    }
    let mut child = GroupChild::spawn_in(&mut command, unit)?;
    let Some(pid) = child.pid() else {
        return Ok((child, None));
    };
    let Some(mut alive) = open_when_read(&mut child, &pipe).await? else {
        return Ok((child, None));
    };
    // Recorded before it may run, so a restarted server can end it if the watcher did not.
    let registration = crate::agent_scope::register(pid)?;
    // A CLI that died meanwhile is seen as the exit it is.
    let _ = alive.write_all(b"ready\n");
    let tree = marker.map(|marker| {
        let tree = Arc::new(Tree {
            pid,
            marker,
            state: Mutex::new(TreeState {
                // A CLI can end before the first read, and its jobs are still told by their age.
                started: provider_processes::process(pid).map(|process| process.started),
                ..TreeState::default()
            }),
        });
        tree.work();
        tree
    });
    let left = tree.clone();
    tokio::spawn(async move {
        // Held here, so the pipe ends when the CLI does, or with this server.
        let _alive = alive;
        provider_processes::exited(pid).await;
        // MCP servers in the group would outlive the CLI and hold its output open.
        if let Some(group) = Pid::from_raw(pid) {
            let _ = kill_process_group(group, Signal::KILL);
        }
        drop(registration);
        if let Some(left) = left {
            left.stop().await;
        }
    });
    Ok((child, tree))
}

/// The pipe's write end, once the shell reads it; nothing when the shell is gone before.
async fn open_when_read(
    child: &mut GroupChild,
    pipe: &Path,
) -> std::io::Result<Option<std::fs::File>> {
    let started = std::time::Instant::now();
    loop {
        let opened = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(nix::fcntl::OFlag::O_NONBLOCK.bits())
            .open(pipe);
        match opened {
            Ok(file) => return Ok(Some(file)),
            Err(error) if error.raw_os_error() != Some(nix::errno::Errno::ENXIO as i32) => {
                return Err(error);
            }
            Err(error) if started.elapsed() > OPEN_TIMEOUT => return Err(error),
            Err(_) => {}
        }
        if child.inner().try_wait()?.is_some() {
            return Ok(None);
        }
        tokio::time::sleep(OPEN_POLL).await;
    }
}

/// What one CLI started. Jobs start only while a CLI works, so only then its tree is read.
pub(super) struct Tree {
    pid: i32,
    marker: String,
    state: Mutex<TreeState>,
}

#[derive(Default)]
struct TreeState {
    started: Option<u64>,
    tracked: HashMap<i32, Process>,
    exited: bool,
}

#[derive(Default)]
struct Working {
    trees: Vec<Arc<Tree>>,
    polling: bool,
}

static WORKING: LazyLock<Mutex<Working>> = LazyLock::new(Mutex::default);
/// One read at a time, so each table is newer than all that was recorded.
static READING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

type Table = HashMap<i32, Process>;

async fn read_table() -> Table {
    provider_processes::table()
        .await
        .into_iter()
        .map(|process| (process.pid, process))
        .collect()
}

impl TreeState {
    fn record(&mut self, cli: i32, table: &Table, is_running: bool) {
        // An empty table means the read failed; what is known is kept for a later one.
        if table.is_empty() {
            return;
        }
        let mut parents = Vec::new();
        if is_running {
            parents.push(cli);
            if self.started.is_none() {
                self.started = table.get(&cli).map(|process| process.started);
            }
        }
        self.tracked.retain(|pid, known| {
            let current = table.get(pid).filter(|now| now.started == known.started);
            if let Some(current) = current {
                known.clone_from(current);
                parents.push(*pid);
            }
            current.is_some()
        });
        let mut children: HashMap<i32, Vec<&Process>> = HashMap::new();
        for process in table.values() {
            children.entry(process.parent).or_default().push(process);
        }
        let mut seen: HashSet<i32> = parents.iter().copied().collect();
        while let Some(parent) = parents.pop() {
            for child in children.get(&parent).into_iter().flatten() {
                if seen.insert(child.pid) {
                    self.tracked.insert(child.pid, (*child).clone());
                    parents.push(child.pid);
                }
            }
        }
    }
}

impl Tree {
    /// Reads the tree every second from now until the turn settles.
    pub fn work(self: &Arc<Self>) {
        if lock(&self.state).exited {
            return;
        }
        let mut working = lock(&WORKING);
        if working.trees.iter().any(|tree| Arc::ptr_eq(tree, self)) {
            return;
        }
        working.trees.push(self.clone());
        if !std::mem::replace(&mut working.polling, true) {
            tokio::spawn(poll());
        }
    }

    fn rest(self: &Arc<Self>) {
        lock(&WORKING).trees.retain(|tree| !Arc::ptr_eq(tree, self));
    }

    /// One read; a job started since the last one is recorded.
    pub async fn refresh(&self) {
        let _one = READING.lock().await;
        if lock(&self.state).exited {
            return;
        }
        let table = read_table().await;
        let mut state = lock(&self.state);
        let is_running = !state.exited;
        state.record(self.pid, &table, is_running);
    }

    /// The turn ended: one last read.
    pub async fn settle(self: &Arc<Self>) {
        self.rest();
        self.refresh().await;
    }

    /// Ends what the CLI left. A detached job can leave the tree before a read sees it, so what
    /// started since the CLI did is also checked for the CLI's marker.
    async fn stop(self: Arc<Self>) {
        lock(&self.state).exited = true;
        self.rest();
        let (tracked, others) = {
            let _one = READING.lock().await;
            let table = read_table().await;
            let mut state = lock(&self.state);
            state.record(self.pid, &table, false);
            if table.is_empty() {
                return;
            }
            let others: Vec<Process> = table
                .into_values()
                .filter(|process| {
                    process.pid != self.pid
                        && !state.tracked.contains_key(&process.pid)
                        && state.started.is_some_and(|cli| process.started >= cli)
                })
                .collect();
            let tracked: Vec<Process> = state.tracked.values().cloned().collect();
            (tracked, others)
        };
        tracked.iter().for_each(kill);
        provider_processes::marked(others, &self.marker)
            .await
            .iter()
            .for_each(kill);
    }
}

/// A job leading its own group takes the processes it started since with it.
fn kill(process: &Process) {
    let Some(pid) = Pid::from_raw(process.pid) else {
        return;
    };
    let _ = if process.group == process.pid {
        kill_process_group(pid, Signal::KILL)
    } else {
        kill_process(pid, Signal::KILL)
    };
}

async fn poll() {
    loop {
        {
            let _one = READING.lock().await;
            let trees = {
                let mut working = lock(&WORKING);
                if working.trees.is_empty() {
                    working.polling = false;
                    return;
                }
                working.trees.clone()
            };
            let table = read_table().await;
            // A table read before a CLI started may list an older process under its id.
            let working = lock(&WORKING);
            for tree in trees {
                if working.trees.iter().any(|other| Arc::ptr_eq(other, &tree)) {
                    lock(&tree.state).record(tree.pid, &table, true);
                }
            }
        }
        tokio::time::sleep(POLL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runs(pid: i32) -> bool {
        provider_processes::process(pid).is_some()
    }

    async fn read_pid(path: &Path) -> i32 {
        for _ in 0..500 {
            if let Some(pid) = std::fs::read_to_string(path)
                .ok()
                .and_then(|text| text.trim().parse().ok())
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{} was not written", path.display());
    }

    async fn ends(pid: i32) -> bool {
        for _ in 0..500 {
            if !runs(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    /// `setsid` leaves the group, so only the tree, or the marker, still leads to the job.
    #[tokio::test]
    async fn jobs_that_left_the_group_end_with_the_cli() {
        let dir = tempfile::tempdir().unwrap();
        let script =
            "setsid -f sh -c 'echo $$ > job; exec sleep 300'; echo $$ > cli; exec sleep 300";
        let args = ["-c".to_owned(), script.to_owned()];
        let (mut child, tree) = spawn("/bin/sh", &args, dir.path(), None, |_| {})
            .await
            .unwrap();
        assert!(tree.is_some());
        let job = read_pid(&dir.path().join("job")).await;
        let cli = read_pid(&dir.path().join("cli")).await;
        assert_eq!(child.pid(), Some(cli));
        child.kill().await;
        assert!(ends(job).await, "the detached job outlived the CLI");
    }
}
