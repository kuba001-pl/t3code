//! Client for the `t3-resource-monitor` sidecar, as in
//! `apps/server/src/resourceTelemetry/{NativeTelemetryClient,ResourceMonitorBinary}.ts`.
//! The sidecar speaks NDJSON on stdin/stdout and samples the server's process tree.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::sync::{Notify, broadcast, oneshot};
use tokio::time::Instant;

use super::model::MonitorSnapshot;

const PROTOCOL_VERSION: u64 = 3;
const LIVE_SAMPLE_INTERVAL_MS: u64 = 1_000;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const SAMPLE_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const HISTORY_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const FAILURE_WINDOW_MS: i64 = 60_000;
const MAX_FAILURES_PER_WINDOW: usize = 5;
const DECODE_FAILED: &str = "Failed to decode resource monitor output.";

#[derive(Clone, Debug)]
pub struct Hello {
    pub sidecar_version: String,
    pub sidecar_pid: i64,
}

#[derive(Clone, Debug)]
pub struct NativeHealth {
    pub status: &'static str,
    pub hello: Option<Hello>,
    pub last_sample_at: Option<i64>,
    pub last_error: Option<String>,
    pub restart_count: u64,
    pub sample_interval_ms: u64,
}

#[derive(Clone, Debug)]
pub struct NativeSnapshot {
    pub generation: u64,
    pub snapshot: Arc<MonitorSnapshot>,
}

struct ClientState {
    status: &'static str,
    has_handle: bool,
    hello: Option<Hello>,
    last_sample_at: Option<i64>,
    last_error: Option<String>,
    restart_count: u64,
}

type Reply<T> = oneshot::Sender<Result<T, String>>;
type PendingHistory = (Vec<MonitorSnapshot>, Reply<Vec<MonitorSnapshot>>);

pub struct NativeClient {
    state: Mutex<ClientState>,
    /// Live snapshot subscribers; without one the sidecar samples only on request.
    live: AtomicUsize,
    control: tokio::sync::Mutex<()>,
    writer: tokio::sync::Mutex<Option<ChildStdin>>,
    pending_samples: Mutex<HashMap<String, Reply<NativeSnapshot>>>,
    pending_histories: Mutex<HashMap<String, PendingHistory>>,
    pub snapshots: broadcast::Sender<NativeSnapshot>,
    pub health_changes: broadcast::Sender<()>,
    retry: Notify,
    binary: Binary,
    cwd: PathBuf,
}

fn can_command(state: &ClientState) -> bool {
    state.has_handle && matches!(state.status, "healthy" | "degraded")
}

fn restart_delay(attempt: u32) -> Duration {
    Duration::from_millis(500u64.saturating_mul(1u64 << attempt.min(16)))
        .min(Duration::from_secs(10))
}

fn unavailable(state: &ClientState) -> String {
    format!(
        "Resource monitor is unavailable: {}",
        state
            .last_error
            .as_deref()
            .unwrap_or("sidecar is not running")
    )
}

fn timed_out(operation: &str, timeout: Duration) -> String {
    format!(
        "Resource monitor '{operation}' request timed out after {}ms.",
        timeout.as_millis()
    )
}

impl NativeClient {
    pub fn start(cwd: PathBuf) -> Arc<Self> {
        let client = Arc::new(Self {
            state: Mutex::new(ClientState {
                status: "starting",
                has_handle: false,
                hello: None,
                last_sample_at: None,
                last_error: None,
                restart_count: 0,
            }),
            live: AtomicUsize::new(0),
            control: tokio::sync::Mutex::new(()),
            writer: tokio::sync::Mutex::new(None),
            pending_samples: Mutex::new(HashMap::new()),
            pending_histories: Mutex::new(HashMap::new()),
            snapshots: broadcast::channel(8).0,
            health_changes: broadcast::channel(4).0,
            retry: Notify::new(),
            binary: Binary::detect(),
            cwd,
        });
        tokio::spawn(client.clone().supervise());
        client
    }

    fn sample_interval_ms(&self) -> u64 {
        if self.live.load(Ordering::SeqCst) > 0 {
            LIVE_SAMPLE_INTERVAL_MS
        } else {
            0
        }
    }

    pub fn health(&self) -> NativeHealth {
        let state = self.state.lock().unwrap();
        NativeHealth {
            status: state.status,
            hello: state.hello.clone(),
            last_sample_at: state.last_sample_at,
            last_error: state.last_error.clone(),
            restart_count: state.restart_count,
            sample_interval_ms: self.sample_interval_ms(),
        }
    }

    fn publish_health(&self) {
        let _ = self.health_changes.send(());
    }

    fn update(&self, change: impl FnOnce(&mut ClientState)) {
        change(&mut self.state.lock().unwrap());
    }

    pub fn retry(&self) -> bool {
        let state = self.state.lock().unwrap();
        if matches!(state.status, "healthy" | "starting") || state.has_handle {
            return false;
        }
        self.retry.notify_one();
        true
    }

    async fn write_command(&self, command: Value) -> Result<(), String> {
        let failed = format!(
            "Resource monitor command '{}' failed.",
            command["type"].as_str().unwrap_or_default()
        );
        let mut writer = self.writer.lock().await;
        let stdin = writer.as_mut().ok_or_else(|| failed.clone())?;
        let line = format!("{command}\n");
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|_| failed.clone())?;
        stdin.flush().await.map_err(|_| failed)
    }

    /// Adds or removes a live subscriber, switching the sidecar's timer and streaming to match.
    pub async fn change_live(&self, delta: isize) {
        let _guard = self.control.lock().await;
        let before = self.live.load(Ordering::SeqCst);
        let after = before.saturating_add_signed(delta);
        self.live.store(after, Ordering::SeqCst);
        let commandable = can_command(&self.state.lock().unwrap());
        if commandable {
            let interval = |live: usize| if live > 0 { LIVE_SAMPLE_INTERVAL_MS } else { 0 };
            if interval(before) != interval(after) {
                let _ = self
                    .write_command(
                        json!({"version": PROTOCOL_VERSION, "type": "setSampleInterval",
                        "sampleIntervalMs": interval(after)}),
                    )
                    .await;
            }
            if (before > 0) != (after > 0) {
                let _ = self
                    .write_command(json!({"version": PROTOCOL_VERSION, "type": "setStreaming",
                        "enabled": after > 0}))
                    .await;
            }
        }
        self.publish_health();
    }

    pub async fn sample_now(&self) -> Result<NativeSnapshot, String> {
        let (tx, rx) = oneshot::channel();
        let id = self.request(|id| self.pending_samples.lock().unwrap().insert(id, tx))?;
        let result = self
            .await_reply(
                json!({"version": PROTOCOL_VERSION, "type": "sampleNow", "requestId": id}),
                rx,
                ("sampleNow", SAMPLE_REQUEST_TIMEOUT),
            )
            .await;
        self.pending_samples.lock().unwrap().remove(&id);
        result
    }

    pub async fn read_history(&self, window_ms: i64) -> Result<Vec<MonitorSnapshot>, String> {
        let (tx, rx) = oneshot::channel();
        let id = self.request(|id| {
            self.pending_histories
                .lock()
                .unwrap()
                .insert(id, (Vec::new(), tx))
        })?;
        let result = self
            .await_reply(
                json!({"version": PROTOCOL_VERSION, "type": "readHistory", "requestId": id,
                    "windowMs": window_ms.max(0)}),
                rx,
                ("readHistory", HISTORY_REQUEST_TIMEOUT),
            )
            .await;
        self.pending_histories.lock().unwrap().remove(&id);
        result
    }

    fn request<T>(&self, register: impl FnOnce(String) -> T) -> Result<String, String> {
        let state = self.state.lock().unwrap();
        if !can_command(&state) {
            return Err(unavailable(&state));
        }
        let id = uuid::Uuid::new_v4().to_string();
        register(id.clone());
        Ok(id)
    }

    async fn await_reply<T>(
        &self,
        command: Value,
        rx: oneshot::Receiver<Result<T, String>>,
        (operation, timeout): (&str, Duration),
    ) -> Result<T, String> {
        self.write_command(command).await?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) | Err(_) => Err(timed_out(operation, timeout)),
        }
    }

    fn fail_pending(&self, error: &str) {
        for (_, tx) in self.pending_samples.lock().unwrap().drain() {
            let _ = tx.send(Err(error.to_owned()));
        }
        for (_, (_, tx)) in self.pending_histories.lock().unwrap().drain() {
            let _ = tx.send(Err(error.to_owned()));
        }
    }

    async fn supervise(self: Arc<Self>) {
        let mut failures: Vec<i64> = Vec::new();
        let mut attempt = 0u32;
        loop {
            let error = self.run_attempt().await;
            let now = crate::time::now_ms();
            failures.retain(|failed_at| now - failed_at <= FAILURE_WINDOW_MS);
            if failures.is_empty() {
                attempt = 0;
            }
            failures.push(now);
            let exhausted = failures.len() >= MAX_FAILURES_PER_WINDOW;
            self.update(|state| {
                state.status = if exhausted { "unavailable" } else { "degraded" };
                state.hello = None;
                state.last_error = Some(error.clone());
                state.restart_count += 1;
            });
            self.publish_health();
            self.fail_pending(&error);
            if exhausted {
                self.retry.notified().await;
                failures.clear();
                attempt = 0;
                self.update(|state| {
                    state.status = "starting";
                    state.hello = None;
                    state.last_error = None;
                });
                self.publish_health();
                continue;
            }
            let manually_retried = tokio::select! {
                () = tokio::time::sleep(restart_delay(attempt)) => false,
                () = self.retry.notified() => true,
            };
            attempt = if manually_retried { 0 } else { attempt + 1 };
        }
    }

    /// One sidecar lifetime; always ends with the error that ended it.
    async fn run_attempt(self: &Arc<Self>) -> String {
        let path = match self.binary.resolve() {
            Ok(path) => path,
            Err(error) => return error,
        };
        let spawned = Command::new(&path)
            .current_dir(&self.cwd)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn();
        let Ok(mut child) = spawned else {
            return format!("Failed to start resource monitor '{}'.", path.display());
        };
        *self.writer.lock().await = child.stdin.take();
        let generation = {
            let mut state = self.state.lock().unwrap();
            state.status = "starting";
            state.has_handle = true;
            state.hello = None;
            state.restart_count
        };
        self.publish_health();
        let (hello_tx, hello_rx) = oneshot::channel();
        let stdout = child.stdout.take().expect("piped stdout");
        let mut reader = tokio::spawn(self.clone().read_events(stdout, hello_tx, generation));
        if let Some(mut stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut sink = Vec::new();
                let _ = stderr.read_to_end(&mut sink).await;
            });
        }

        let error = async {
            let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
            let hello = match tokio::time::timeout_at(deadline, hello_rx).await {
                Ok(Ok(hello)) => hello,
                result => {
                    // A reader that ended before the handshake still waits out the timeout.
                    if matches!(result, Ok(Err(_))) {
                        tokio::time::sleep_until(deadline).await;
                    }
                    return format!(
                        "Resource monitor handshake timed out after {}ms.",
                        HANDSHAKE_TIMEOUT.as_millis()
                    );
                }
            };
            {
                let _guard = self.control.lock().await;
                let interval = self.sample_interval_ms();
                if let Err(error) = self
                    .write_command(json!({"version": PROTOCOL_VERSION, "type": "configure",
                        "rootPid": std::process::id(), "sampleIntervalMs": interval,
                        "externalProcesses": []}))
                    .await
                {
                    return error;
                }
                if self.live.load(Ordering::SeqCst) > 0
                    && let Err(error) = self
                        .write_command(json!({"version": PROTOCOL_VERSION, "type": "setStreaming",
                            "enabled": true}))
                        .await
                {
                    return error;
                }
                self.update(|state| {
                    state.status = "healthy";
                    state.hello = Some(hello);
                });
                self.publish_health();
            }
            if let Err(error) = self
                .write_command(
                    json!({"version": PROTOCOL_VERSION, "type": "setExternalProcesses",
                    "processes": []}),
                )
                .await
            {
                return error;
            }
            tokio::select! {
                status = child.wait() => {
                    let code = status.ok().and_then(|status| status.code()).unwrap_or(0);
                    format!("Resource monitor exited with code {code}.")
                }
                result = &mut reader => match result {
                    Ok(Err(error)) => error,
                    _ => "Resource monitor event stream closed unexpectedly.".to_owned(),
                },
            }
        }
        .await;
        reader.abort();
        *self.writer.lock().await = None;
        drop(child);
        self.update(|state| state.has_handle = false);
        error
    }

    async fn read_events(
        self: Arc<Self>,
        stdout: ChildStdout,
        hello_tx: oneshot::Sender<Hello>,
        generation: u64,
    ) -> Result<(), String> {
        let mut hello_tx = Some(hello_tx);
        let mut lines = BufReader::new(stdout).lines();
        while let Some(line) = lines
            .next_line()
            .await
            .map_err(|_| DECODE_FAILED.to_owned())?
        {
            if line.is_empty() {
                continue;
            }
            let event: Value = serde_json::from_str(&line).map_err(|_| DECODE_FAILED.to_owned())?;
            if let Some(version) = event.get("version").and_then(Value::as_f64)
                && version != PROTOCOL_VERSION as f64
            {
                return Err(format!(
                    "Resource monitor protocol {} is incompatible with expected protocol {PROTOCOL_VERSION}.",
                    super::num(version)
                ));
            }
            if event.get("version").and_then(Value::as_u64) != Some(PROTOCOL_VERSION) {
                return Err(DECODE_FAILED.to_owned());
            }
            self.process_event(event, &mut hello_tx, generation)?;
        }
        Ok(())
    }

    fn process_event(
        &self,
        event: Value,
        hello_tx: &mut Option<oneshot::Sender<Hello>>,
        generation: u64,
    ) -> Result<(), String> {
        fn decode<T: for<'de> Deserialize<'de>>(event: Value) -> Result<T, String> {
            serde_json::from_value(event).map_err(|_| DECODE_FAILED.to_owned())
        }
        match event["type"].as_str() {
            Some("hello") => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Event {
                    sidecar_version: String,
                    sidecar_pid: i64,
                }
                let event: Event = decode(event)?;
                if event.sidecar_version.trim().is_empty() || event.sidecar_pid < 1 {
                    return Err(DECODE_FAILED.to_owned());
                }
                let hello = Hello {
                    sidecar_version: event.sidecar_version,
                    sidecar_pid: event.sidecar_pid,
                };
                self.update(|state| {
                    state.status = "starting";
                    state.hello = Some(hello.clone());
                    state.last_error = None;
                });
                self.publish_health();
                if let Some(tx) = hello_tx.take() {
                    let _ = tx.send(hello);
                }
            }
            Some("snapshot") => {
                let snapshot: MonitorSnapshot = decode(event)?;
                self.mark_sampled(Some(snapshot.sampled_at_unix_ms));
                let native = NativeSnapshot {
                    generation,
                    snapshot: Arc::new(snapshot),
                };
                let _ = self.snapshots.send(native.clone());
                if let Some(id) = native.snapshot.request_id.as_deref()
                    && let Some(tx) = self.pending_samples.lock().unwrap().remove(id)
                {
                    let _ = tx.send(Ok(native));
                }
            }
            Some("historyChunk") => {
                #[derive(Deserialize)]
                #[serde(rename_all = "camelCase")]
                struct Event {
                    request_id: String,
                    done: bool,
                    snapshots: Vec<MonitorSnapshot>,
                }
                let event: Event = decode(event)?;
                self.mark_sampled(event.snapshots.last().map(|s| s.sampled_at_unix_ms));
                let mut pending = self.pending_histories.lock().unwrap();
                if let Some((collected, _)) = pending.get_mut(&event.request_id) {
                    collected.extend(event.snapshots);
                    if event.done
                        && let Some((collected, tx)) = pending.remove(&event.request_id)
                    {
                        let _ = tx.send(Ok(collected));
                    }
                }
            }
            Some("processTable" | "memoryPressure") => {}
            Some("error") => {
                #[derive(Deserialize)]
                struct Event {
                    code: String,
                    message: String,
                    recoverable: bool,
                }
                let event: Event = decode(event)?;
                self.update(|state| {
                    state.status = "degraded";
                    state.last_error = Some(event.message.clone());
                });
                self.publish_health();
                if !event.recoverable {
                    return Err(format!("Resource monitor command '{}' failed.", event.code));
                }
            }
            _ => return Err(DECODE_FAILED.to_owned()),
        }
        Ok(())
    }

    fn mark_sampled(&self, sampled_at: Option<i64>) {
        let changed = {
            let mut state = self.state.lock().unwrap();
            let changed = state.status != "healthy" || state.last_error.is_some();
            state.status = "healthy";
            if sampled_at.is_some() {
                state.last_sample_at = sampled_at;
            }
            state.last_error = None;
            changed
        };
        if changed {
            self.publish_health();
        }
    }
}

/// Where the sidecar binary may live, in `ResourceMonitorBinary.ts` order.
struct Binary {
    platform: &'static str,
    architecture: &'static str,
    candidates: Vec<PathBuf>,
    supported: bool,
}

impl Binary {
    fn detect() -> Self {
        let platform = match std::env::consts::OS {
            "macos" => "darwin",
            "windows" => "win32",
            other => other,
        };
        let architecture = match std::env::consts::ARCH {
            "x86_64" => "x64",
            "aarch64" => "arm64",
            "x86" => "ia32",
            other => other,
        };
        let name = if platform == "win32" {
            "t3-resource-monitor.exe"
        } else {
            "t3-resource-monitor"
        };
        let known_arch = matches!(architecture, "x64" | "arm64");
        let platform_key = (known_arch && matches!(platform, "darwin" | "linux" | "win32"))
            .then(|| format!("{platform}-{architecture}"));
        let rust_target = match (platform, architecture) {
            ("darwin", "arm64") => Some("aarch64-apple-darwin"),
            ("darwin", "x64") => Some("x86_64-apple-darwin"),
            ("linux", "arm64") if cfg!(target_env = "gnu") => Some("aarch64-unknown-linux-gnu"),
            ("linux", "x64") if cfg!(target_env = "gnu") => Some("x86_64-unknown-linux-gnu"),
            ("win32", "arm64") => Some("aarch64-pc-windows-msvc"),
            ("win32", "x64") => Some("x86_64-pc-windows-msvc"),
            _ => None,
        };
        let mut candidates: Vec<PathBuf> = std::env::var("T3CODE_RESOURCE_MONITOR_PATH")
            .ok()
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .into_iter()
            .collect();
        if let (Some(key), Some(target)) = (platform_key, rust_target) {
            if let Some(dir) = std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(Path::to_path_buf))
            {
                candidates.push(dir.join("resource-monitor").join(key).join(name));
                candidates.push(dir.join("resource-monitor").join(name));
                candidates.push(dir.join("..").join("resource-monitor").join(name));
            }
            let crate_dir =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../native/resource-monitor");
            for output in [
                PathBuf::from("target").join(target).join("release"),
                PathBuf::from("target/release"),
                PathBuf::from("target/debug"),
            ] {
                candidates.push(crate_dir.join(output).join(name));
            }
        }
        Self {
            platform,
            architecture,
            supported: !candidates.is_empty(),
            candidates,
        }
    }

    fn resolve(&self) -> Result<PathBuf, String> {
        if !self.supported {
            return Err(format!(
                "Resource monitoring is unsupported on {}/{}.",
                self.platform, self.architecture
            ));
        }
        for candidate in &self.candidates {
            let Ok(metadata) = std::fs::metadata(candidate) else {
                continue;
            };
            #[cfg(unix)]
            let not_executable = {
                use std::os::unix::fs::PermissionsExt;
                metadata.permissions().mode() & 0o111 == 0
            };
            #[cfg(not(unix))]
            let not_executable = false;
            // Windows skips exec-bit checks, so directories would otherwise pass until spawn.
            if metadata.is_dir() || not_executable {
                return Err(format!(
                    "Resource monitor binary at '{}' is not executable.",
                    candidate.display()
                ));
            }
            return Ok(candidate.clone());
        }
        Err(format!(
            "Resource monitor binary was not found for {}/{}.",
            self.platform, self.architecture
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backs_off_exponentially_up_to_ten_seconds() {
        let delays: Vec<u128> = (0..7)
            .map(|attempt| restart_delay(attempt).as_millis())
            .collect();
        assert_eq!(
            delays,
            vec![500, 1_000, 2_000, 4_000, 8_000, 10_000, 10_000]
        );
    }
}
