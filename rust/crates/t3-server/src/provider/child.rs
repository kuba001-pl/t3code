//! Provider CLIs run as leaders of their own process group, as Node's spawner starts them
//! (`detached: true`): stopping one signals the whole group, so the MCP servers, shells and
//! background jobs it started stop with it instead of outliving the session.

use std::time::Duration;

use rustix::process::{Pid, Signal, kill_process_group};
use tokio::io::{AsyncBufRead, AsyncBufReadExt};
use tokio::process::{Child, Command};

use crate::agent_scope::Unit;

pub struct GroupChild {
    child: Child,
    pgid: Option<Pid>,
    /// Set once the group was killed and the leader reaped, so a reused id is never signalled.
    done: bool,
}

impl GroupChild {
    pub fn spawn(command: &mut Command) -> std::io::Result<Self> {
        Self::spawn_in(command, None)
    }

    /// Starts the leader in `unit`, which stops once the leader is gone.
    pub fn spawn_in(command: &mut Command, unit: Option<Unit>) -> std::io::Result<Self> {
        command.process_group(0).kill_on_drop(true);
        let child = command.spawn()?;
        let pgid = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(Pid::from_raw);
        if let (Some(unit), Some(pid)) = (unit, pgid) {
            unit.stop_after(pid.as_raw_nonzero().get());
        }
        Ok(Self {
            child,
            pgid,
            done: false,
        })
    }

    pub fn inner(&mut self) -> &mut Child {
        &mut self.child
    }

    pub(super) fn pid(&self) -> Option<i32> {
        self.pgid.map(|pid| pid.as_raw_nonzero().get())
    }

    pub(super) fn signal(&self, signal: Signal) {
        if let (false, Some(pgid)) = (self.done, self.pgid) {
            let _ = kill_process_group(pgid, signal);
        }
    }

    /// Kills every process in the group and reaps the leader.
    pub async fn kill(&mut self) {
        self.signal(Signal::KILL);
        let _ = self.child.kill().await;
        self.done = true;
    }

    /// Gives the leader `grace` to exit (after SIGTERM to the group when `term`), then kills
    /// what is left of the group (`forceKillAfter`, and the group kill on exit).
    pub async fn stop(&mut self, term: bool, grace: Duration) {
        if term {
            self.signal(Signal::TERM);
        }
        let _ = tokio::time::timeout(grace, self.child.wait()).await;
        self.kill().await;
    }
}

impl Drop for GroupChild {
    fn drop(&mut self) {
        self.signal(Signal::KILL);
    }
}

/// The next line of a CLI's output, without its line ending. Invalid UTF-8 is replaced rather
/// than ending the stream (Node's line readers decode the same way). `None` at end of output.
pub async fn next_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buffer: &mut Vec<u8>,
) -> Option<String> {
    buffer.clear();
    match reader.read_until(b'\n', buffer).await {
        Ok(0) | Err(_) => None,
        Ok(_) => {
            while matches!(buffer.last(), Some(b'\n' | b'\r')) {
                buffer.pop();
            }
            Some(String::from_utf8_lossy(buffer).into_owned())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn killing_the_leader_stops_its_children() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("child.pid");
        let mut command = Command::new("/bin/sh");
        command.args([
            "-c",
            &format!("sleep 300 & echo $! > {}; wait", pidfile.display()),
        ]);
        let mut group = GroupChild::spawn(&mut command).unwrap();
        let mut grandchild = None;
        for _ in 0..200 {
            if let Some(pid) = std::fs::read_to_string(&pidfile)
                .ok()
                .and_then(|text| text.trim().parse::<i32>().ok())
            {
                grandchild = Some(pid);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let grandchild = grandchild.expect("the shell started its child");
        group.stop(true, Duration::from_millis(500)).await;
        let alive = |pid: i32| {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .is_ok_and(|stat| !stat.contains(") Z "))
        };
        for _ in 0..200 {
            if !alive(grandchild) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the grandchild {grandchild} outlived its group");
    }

    #[tokio::test]
    async fn invalid_utf8_does_not_end_the_stream() {
        let mut reader: &[u8] = b"{\"a\":1}\r\n\xff\xfe\nlast";
        let mut buffer = Vec::new();
        assert_eq!(
            next_line(&mut reader, &mut buffer).await.as_deref(),
            Some("{\"a\":1}")
        );
        assert_eq!(
            next_line(&mut reader, &mut buffer).await.as_deref(),
            Some("\u{fffd}\u{fffd}")
        );
        assert_eq!(
            next_line(&mut reader, &mut buffer).await.as_deref(),
            Some("last")
        );
        assert_eq!(next_line(&mut reader, &mut buffer).await, None);
    }
}
