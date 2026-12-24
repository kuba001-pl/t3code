//! One running `cloudflared` and what its output says about the tunnel
//! (`cloud/ManagedEndpointRuntime.ts`).

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use regex::Regex;
use tokio::process::{Child, Command};
use tokio::sync::{Notify, watch};
use tokio::task::AbortHandle;

use super::config::RuntimeConfig;
use crate::host::relay_client::Client;

/// A client stuck on a dead HTTP/2 socket can ignore SIGTERM for minutes.
const FORCE_KILL_AFTER: Duration = Duration::from_secs(5);

fn pattern(text: &str) -> Regex {
    Regex::new(text).expect("valid pattern")
}

static REGISTERED: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)\bRegistered tunnel connection\b"));
static UNREGISTERED: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"\bINF\b.*\bUnregistered tunnel connection\b"));
/// A browser that closes its request mid-stream is logged as an error; the tunnel is fine.
static ENDED_BY_BROWSER: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r#"\bERR\s+(?:Request failed\s+)?error="Incoming request ended abruptly: context canceled"(?:\s|$)"#,
    )
});
static WARNING: LazyLock<Regex> = LazyLock::new(|| pattern(r"\b(?:ERR|WRN|FTL|PNC)\b"));
static REGISTER_ERROR: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)\bRegister tunnel error from server side\b"));
/// The edge words a rejection in many ways; any `Unauthorized` one counts.
static REJECTION: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r#"(?i)error="(?:Unauthorized:[^"]*|Failed to get tunnel|Tunnel not found|Record for tunnel not found|Invalid tunnel secret)""#,
    )
});
static QUIC_TIMEOUT: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r"\btimeout: (?:no recent network activity|handshake did not complete in time)\b")
});
static QUIC_REGISTRATION: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"context deadline exceeded|rpc: connection closed"));
static METRICS: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"\bStarting metrics server on (127\.0\.0\.1:\d+)/metrics\b"));
static PROTOCOL: LazyLock<Regex> = LazyLock::new(|| pattern(r"\bprotocol=(\w+)"));
static CONN_INDEX: LazyLock<Regex> = LazyLock::new(|| pattern(r"\bconnIndex=(\d+)"));

fn first(pattern: &Regex, line: &str) -> Option<String> {
    pattern.captures(line).map(|found| found[1].to_owned())
}

/// What a line of output means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Output {
    Registered {
        protocol: Option<String>,
    },
    Unregistered,
    /// QUIC idle and handshake timeouts; an unreachable network is another matter.
    QuicTimeout {
        index: Option<String>,
    },
    QuicRegistrationTimeout,
    Rejected,
    Warning,
    Metrics(String),
    Other,
}

pub fn classify(line: &str) -> Output {
    if REGISTERED.is_match(line) {
        return Output::Registered {
            protocol: first(&PROTOCOL, line),
        };
    }
    if !ENDED_BY_BROWSER.is_match(line) {
        if WARNING.is_match(line) {
            return if QUIC_TIMEOUT.is_match(line) {
                Output::QuicTimeout {
                    index: first(&CONN_INDEX, line),
                }
            } else if line.contains("initial tunnel connection failed")
                && QUIC_REGISTRATION.is_match(line)
            {
                Output::QuicRegistrationTimeout
            } else if REGISTER_ERROR.is_match(line) && REJECTION.is_match(line) {
                Output::Rejected
            } else {
                Output::Warning
            };
        }
        if UNREGISTERED.is_match(line) {
            return Output::Unregistered;
        }
    }
    first(&METRICS, line).map_or(Output::Other, Output::Metrics)
}

pub struct Connector {
    pub pid: u32,
    pub client: Client,
    pub config: RuntimeConfig,
    pub started: Instant,
    /// `--protocol http2` came from the automatic fallback, so it is undone if it never registers.
    pub automatic_http2: bool,
    pub registered: watch::Sender<bool>,
    pub metrics: watch::Sender<Option<String>>,
    pub protocol: Mutex<Option<String>>,
    /// Its exit code, once it has one.
    exited: watch::Receiver<Option<Option<i32>>>,
    stop: Arc<Notify>,
    entry: Mutex<Option<PathBuf>>,
    watchers: Mutex<Vec<AbortHandle>>,
}

impl Connector {
    /// Starts the relay client; its child process and its two output streams.
    pub fn spawn(
        client: Client,
        config: RuntimeConfig,
        http2: bool,
        state_dir: &std::path::Path,
    ) -> std::io::Result<(
        Arc<Self>,
        tokio::process::ChildStdout,
        tokio::process::ChildStderr,
    )> {
        let mut command = Command::new(&client.path);
        command
            .args(["tunnel", "--no-autoupdate", "--loglevel", "info"])
            .args(["--output", "default", "--metrics", "127.0.0.1:0"])
            .args(if http2 {
                &["--protocol", "http2"][..]
            } else {
                &[]
            })
            .arg("run")
            .env("TUNNEL_TOKEN", &config.connector_token)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // cloudflared otherwise still offers the edge a classical key agreement; the user's own
        // value wins.
        if std::env::var("TUNNEL_POST_QUANTUM").map_or(true, |value| value.trim().is_empty()) {
            command.env("TUNNEL_POST_QUANTUM", "true");
        }
        super::ledger::start_guard(state_dir);
        let mut child = command.spawn()?;
        let gone = || std::io::Error::other("the relay client has no output");
        let stdout = child.stdout.take().ok_or_else(gone)?;
        let stderr = child.stderr.take().ok_or_else(gone)?;
        let pid = child.id().ok_or_else(gone)?;
        let entry = super::ledger::track(state_dir, pid);
        let (exit, exited) = watch::channel(None);
        let stop = Arc::new(Notify::new());
        tokio::spawn(own(child, pid, stop.clone(), exit));
        let connector = Self {
            pid,
            client,
            config,
            started: Instant::now(),
            automatic_http2: http2,
            registered: watch::Sender::new(false),
            metrics: watch::Sender::new(None),
            protocol: Mutex::default(),
            exited,
            stop,
            entry: Mutex::new(entry),
            watchers: Mutex::default(),
        };
        Ok((Arc::new(connector), stdout, stderr))
    }

    pub fn is_running(&self) -> bool {
        self.exited.borrow().is_none()
    }

    pub fn is_registered(&self) -> bool {
        *self.registered.borrow()
    }

    /// Waits for the process to end; its exit code unless a signal ended it.
    pub async fn exit(&self) -> Option<i32> {
        let mut exited = self.exited.clone();
        let code = exited.wait_for(Option::is_some).await;
        code.ok().and_then(|code| code.flatten())
    }

    /// Terminates the process, by force when it does not listen, and leaves the rest to whoever
    /// supervises it.
    pub async fn kill(&self) {
        self.stop.notify_one();
        self.exit().await;
    }

    /// A task that ends with the connector.
    pub fn watch(&self, task: tokio::task::JoinHandle<()>) {
        self.watchers
            .lock()
            .expect("connector watchers")
            .push(task.abort_handle());
    }

    /// Ends the process and everything that watches it.
    pub async fn close(&self) {
        for watcher in self.watchers.lock().expect("connector watchers").drain(..) {
            watcher.abort();
        }
        self.kill().await;
        let entry = self.entry.lock().expect("connector entry").take();
        if let Some(entry) = entry
            && let Err(error) = std::fs::remove_file(entry)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("Could not forget a stopped relay client: {error}");
        }
    }
}

/// Owns the process, so that waiting for it and ending it never race for its pid.
async fn own(
    mut child: Child,
    pid: u32,
    stop: Arc<Notify>,
    exit: watch::Sender<Option<Option<i32>>>,
) {
    let status = tokio::select! {
        status = child.wait() => status,
        () = stop.notified() => {
            if let Ok(pid) = i32::try_from(pid) {
                let _ = kill(Pid::from_raw(pid), Signal::SIGTERM);
            }
            match tokio::time::timeout(FORCE_KILL_AFTER, child.wait()).await {
                Ok(status) => status,
                Err(_) => {
                    let _ = child.start_kill();
                    child.wait().await
                }
            }
        }
    };
    exit.send_replace(Some(status.ok().and_then(|status| status.code())));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_is_told_apart_as_node_tells_it() {
        let cases = [
            (
                "2026-01-01T00:00:00Z INF Registered tunnel connection connIndex=0 protocol=quic",
                Output::Registered {
                    protocol: Some("quic".into()),
                },
            ),
            (
                "2026-01-01T00:00:00Z INF Unregistered tunnel connection connIndex=1",
                Output::Unregistered,
            ),
            (
                r#"2026-01-01T00:00:00Z ERR  error="Incoming request ended abruptly: context canceled" connIndex=1"#,
                Output::Other,
            ),
            (
                r#"2026-01-01T00:00:00Z ERR Register tunnel error from server side error="Unauthorized: Tunnel not found" connIndex=0"#,
                Output::Rejected,
            ),
            (
                r#"2026-01-01T00:00:00Z WRN Failed to dial a quic connection error="timeout: no recent network activity" connIndex=2"#,
                Output::QuicTimeout {
                    index: Some("2".into()),
                },
            ),
            (
                r#"2026-01-01T00:00:00Z ERR initial tunnel connection failed error="context deadline exceeded""#,
                Output::QuicRegistrationTimeout,
            ),
            (
                "2026-01-01T00:00:00Z INF Starting metrics server on 127.0.0.1:4711/metrics",
                Output::Metrics("127.0.0.1:4711".into()),
            ),
        ];
        for (line, expected) in cases {
            assert_eq!(classify(line), expected, "{line}");
        }
    }
}
