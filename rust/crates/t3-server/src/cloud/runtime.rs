//! The managed tunnel (`cloud/ManagedEndpointRuntime.ts`): keeps one relay client running for the
//! wanted configuration, restarts it with a growing delay, moves it to HTTP/2 when QUIC keeps
//! failing, and asks for a new tunnel when Cloudflare rejects this one.

use std::collections::HashSet;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::sync::Notify;

use super::config::RuntimeConfig;
use super::connector::{Connector, Output, classify};
use crate::host::relay_client::{CLOUDFLARED_VERSION, Client, RelayClient, Status};
use crate::observability::sink::RotatingFile;
use crate::secrets::SecretStore;
use crate::time;

/// Without a delay an instantly failing relay client restarts about a hundred times a second.
const STABLE_UPTIME: Duration = Duration::from_secs(30);
const BACKOFF_BASE: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// A new tunnel can be refused for a moment while Cloudflare spreads its token.
const REJECTIONS_BEFORE_RECOVERY: u32 = 4;
/// An unknown wording of a rejection leaves a dead tunnel unconnected, so ask now and then.
const REGISTRATION_TIMEOUT: Duration = Duration::from_secs(180);
/// cloudflared looks up its edges only at startup and can go on dialing stale addresses.
const READINESS_INTERVAL: Duration = Duration::from_secs(30);
const METRICS_TIMEOUT: Duration = Duration::from_secs(5);
const NOT_READY_CHECKS_BEFORE_RESTART: u32 = 6;
const NOT_READY_CHECKS_MAX: u32 = 60;
/// cloudflared never leaves QUIC after one success. One UDP stall times out every connection at
/// once, so timeouts this close to an outage's start are one outage.
const QUIC_STALLS_BEFORE_HTTP2: usize = 30;
const QUIC_OUTAGES_BEFORE_HTTP2: usize = 3;
const QUIC_OUTAGE_SPAN: Duration = Duration::from_secs(10);
const QUIC_STALL_WINDOW: Duration = Duration::from_secs(300);
/// cloudflared exits when its first QUIC registration times out, before its own fallback runs.
const QUIC_STARTUP_FAILURES_BEFORE_HTTP2: u32 = 3;
/// QUIC gets another try at a later start; reuse never renews this.
const HTTP2_FALLBACK_TTL_MS: i64 = 24 * 60 * 60_000;
const HTTP2_FALLBACK: &str = "cloud-endpoint-http2-fallback";
const INSTALL_RETRY_INTERVAL: Duration = Duration::from_secs(600);
const LOG_MAX_BYTES: u64 = 1024 * 1024;

/// `CloudManagedEndpointRuntimeStatus`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeStatus {
    Disabled,
    Unsupported {
        provider_kind: String,
    },
    Failed {
        failure: &'static str,
        reason: String,
        tunnel: Tunnel,
    },
    Running {
        pid: u32,
        tunnel: Tunnel,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tunnel {
    id: Option<String>,
    name: Option<String>,
}

impl Tunnel {
    fn of(config: &RuntimeConfig) -> Self {
        Self {
            id: config.tunnel_id.clone(),
            name: config.tunnel_name.clone(),
        }
    }

    fn add_to(&self, mut object: Value) -> Value {
        for (name, value) in [("tunnelId", &self.id), ("tunnelName", &self.name)] {
            if let Some(value) = value {
                object[name] = json!(value);
            }
        }
        object
    }
}

impl RuntimeStatus {
    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running { .. })
    }

    /// `isRetryableManagedEndpointRuntimeStatus`.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Failed {
                failure: "not-installed" | "spawn-failed",
                ..
            }
        )
    }

    pub fn encode(&self) -> Value {
        let kind = super::config::CLOUDFLARE_TUNNEL;
        match self {
            Self::Disabled => json!({"status": "disabled"}),
            Self::Unsupported { provider_kind } => {
                json!({"status": "unsupported", "providerKind": provider_kind})
            }
            Self::Failed {
                failure,
                reason,
                tunnel,
            } => tunnel.add_to(json!({
                "status": "failed",
                "providerKind": kind,
                "failure": failure,
                "reason": reason,
            })),
            Self::Running { pid, tunnel } => tunnel.add_to(json!({
                "status": "running",
                "providerKind": kind,
                "pid": pid,
            })),
        }
    }
}

/// What the running relay client says about itself.
#[derive(Debug, Clone, PartialEq)]
pub struct ConnectorFacts {
    pub pid: u32,
    pub ready_connections: Option<f64>,
    pub hostname: Option<String>,
    /// The local address the hostname leads to.
    pub origin: Option<String>,
    pub protocol: Option<String>,
}

/// Whether the saved move to HTTP/2 still holds. `Suspect`: its connector did not register, and
/// a QUIC registration next proves it stale.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Hint {
    None,
    Saved,
    Suspect,
}

/// Opened by its first line, so that a command on the same home does not leave a file.
#[derive(Default)]
enum Log {
    #[default]
    Unopened,
    Open(RotatingFile),
    Unavailable,
}

struct State {
    active: Option<Arc<Connector>>,
    desired: Option<RuntimeConfig>,
    restart_delay: Duration,
    http2: bool,
    hint: Hint,
    quic_stalls: Vec<Instant>,
    quic_startup_failures: u32,
    not_ready_checks_before_restart: u32,
    install_failed_at: Option<Instant>,
    installing: bool,
    retrying_install: bool,
    pruned: bool,
    /// The relay client shares the server's process group, so Ctrl-C ends it too, and first.
    stopping: bool,
}

struct Inner {
    state_dir: PathBuf,
    secrets: Arc<SecretStore>,
    client: Arc<RelayClient>,
    /// Without T3 Connect no relay client ever runs, whoever asks for one.
    allowed: bool,
    transport_chosen_by_user: bool,
    log_path: PathBuf,
    log: Mutex<Log>,
    http: reqwest::Client,
    reconciling: tokio::sync::Mutex<()>,
    link_state: tokio::sync::Mutex<()>,
    state: Mutex<State>,
    recovery: (Mutex<Option<RuntimeConfig>>, Notify),
    tunnel_connected: Notify,
    readiness_changed: Notify,
}

#[derive(Clone)]
pub struct Runtime(Arc<Inner>);

impl Runtime {
    pub fn new(
        state_dir: PathBuf,
        log_path: PathBuf,
        secrets: Arc<SecretStore>,
        client: Arc<RelayClient>,
        allowed: bool,
    ) -> Self {
        let transport_chosen_by_user = std::env::var_os("TUNNEL_TRANSPORT_PROTOCOL").is_some();
        let fell_back = secrets
            .get(HTTP2_FALLBACK)
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|hint| hint["fellBackAt"].as_f64())
            .map(|at| time::now_ms() - at as i64)
            .is_some_and(|age| (0..HTTP2_FALLBACK_TTL_MS).contains(&age));
        let http2 = fell_back && !transport_chosen_by_user;
        Self(Arc::new(Inner {
            state_dir,
            secrets,
            client,
            allowed,
            transport_chosen_by_user,
            log_path,
            log: Mutex::default(),
            http: crate::http_client::builder()
                .timeout(METRICS_TIMEOUT)
                .no_proxy()
                .build()
                .expect("a client with a timeout builds"),
            reconciling: tokio::sync::Mutex::default(),
            link_state: tokio::sync::Mutex::default(),
            state: Mutex::new(State {
                active: None,
                desired: None,
                restart_delay: Duration::ZERO,
                http2,
                hint: if http2 { Hint::Saved } else { Hint::None },
                quic_stalls: Vec::new(),
                quic_startup_failures: 0,
                not_ready_checks_before_restart: NOT_READY_CHECKS_BEFORE_RESTART,
                install_failed_at: None,
                installing: false,
                retrying_install: false,
                pruned: false,
                stopping: false,
            }),
            recovery: (Mutex::default(), Notify::new()),
            tunnel_connected: Notify::new(),
            readiness_changed: Notify::new(),
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().expect("tunnel state")
    }

    /// `withLinkStateLock`: held while a link and its tunnel change together.
    pub async fn lock_link(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.0.link_state.lock().await
    }

    /// The server is on its way out: a relay client that ends now is not started again.
    pub fn begin_shutdown(&self) {
        self.state().stopping = true;
    }

    /// The configuration whose tunnel has to be made again, as soon as there is one.
    pub async fn recovery_requested(&self) -> RuntimeConfig {
        loop {
            self.0.recovery.1.notified().await;
            if let Some(config) = self.0.recovery.0.lock().expect("recovery").take() {
                return config;
            }
        }
    }

    pub fn request_recovery(&self, config: RuntimeConfig) {
        *self.0.recovery.0.lock().expect("recovery") = Some(config);
        self.0.recovery.1.notify_one();
    }

    /// A relay client has registered a connection.
    pub async fn tunnel_connected(&self) {
        self.0.tunnel_connected.notified().await;
    }

    /// A relay client has registered a connection, or became ready or unready.
    pub async fn readiness_changed(&self) {
        self.0.readiness_changed.notified().await;
    }

    /// One line of `relay-client.ndjson`, in the shape of Node's logger.
    fn log(&self, level: &str, message: &str, attributes: Value) {
        let entry = json!({
            "message": [message, attributes],
            "level": level,
            "timestamp": time::now_iso(),
            "annotations": {},
            "spans": {},
            "fiberId": "#1",
        });
        let mut line = entry.to_string();
        line.push('\n');
        if line.len() as u64 > LOG_MAX_BYTES {
            line = json!({
                "timestamp": time::now_iso(),
                "level": level,
                "message": [
                    "Relay client log entry omitted: exceeds 1 MiB",
                    {"bytes": line.len()},
                ],
            })
            .to_string();
            line.push('\n');
        }
        let mut log = self.0.log.lock().expect("relay client log");
        if matches!(*log, Log::Unopened) {
            *log = match RotatingFile::open(self.0.log_path.clone(), LOG_MAX_BYTES, 2) {
                Ok(file) => Log::Open(file),
                Err(error) => {
                    eprintln!("Relay client log unavailable: {error}");
                    Log::Unavailable
                }
            };
        }
        if let Log::Open(file) = &mut *log
            && let Err(error) = file.write(line.as_bytes())
        {
            eprintln!("Relay client log unavailable: {error}");
            *log = Log::Unavailable;
        }
    }

    fn log_connector(&self, level: &str, message: &str, connector: &Connector, more: Value) {
        let attributes = Tunnel::of(&connector.config).add_to(json!({"pid": connector.pid}));
        self.log(level, message, merged(attributes, more));
    }

    async fn close(&self, connector: Option<Arc<Connector>>) {
        if let Some(connector) = connector {
            connector.close().await;
            self.log(
                "INFO",
                "Relay client stopped",
                json!({"pid": connector.pid}),
            );
        }
    }

    async fn stop_active(&self) {
        let active = self.state().active.take();
        self.close(active).await;
    }

    /// Runs the relay client of `requested`, or none. The caller goes on once it was started, not
    /// once the tunnel is connected.
    pub async fn apply(&self, requested: Option<&RuntimeConfig>) -> RuntimeStatus {
        // A request that goes away must not leave a relay client half stopped.
        let (runtime, config) = (self.clone(), requested.filter(|_| self.0.allowed).cloned());
        let applied = tokio::spawn(async move {
            let _one = runtime.0.reconciling.lock().await;
            {
                let mut state = runtime.state();
                // The same tunnel again keeps its delay, or each recovery would restart a crash loop.
                if config.is_none() || state.desired != config {
                    state.restart_delay = Duration::ZERO;
                }
                state.desired.clone_from(&config);
            }
            runtime.reconcile(config).await
        });
        applied.await.expect("tunnel change panicked")
    }

    /// Makes what runs match `config`. The caller holds the reconcile lock.
    async fn reconcile(&self, config: Option<RuntimeConfig>) -> RuntimeStatus {
        let Some(config) = config else {
            self.stop_active().await;
            return RuntimeStatus::Disabled;
        };
        if !config.is_tunnel() {
            self.stop_active().await;
            return RuntimeStatus::Unsupported {
                provider_kind: config.provider_kind,
            };
        }
        let tunnel = Tunnel::of(&config);
        let running = {
            let state = self.state();
            let active = state.active.as_ref();
            active
                .filter(|active| active.config == config && active.is_running())
                .map(|active| active.pid)
        };
        if let Some(pid) = running {
            return RuntimeStatus::Running { pid, tunnel };
        }
        self.stop_active().await;

        let status = self.0.client.resolve().await;
        if needs_pinned(&status) {
            self.ensure_pinned();
        }
        let client = match status {
            Status::Available(client) => client,
            Status::Unsupported { platform, arch } => {
                return RuntimeStatus::Failed {
                    failure: "unsupported-platform",
                    reason: format!("Relay client is unsupported on {platform}-{arch}."),
                    tunnel,
                };
            }
            Status::Missing => {
                return RuntimeStatus::Failed {
                    failure: "not-installed",
                    reason: "The relay client is not installed.".into(),
                    tunnel,
                };
            }
        };
        let http2 = self.state().http2;
        let (source, version) = (client.source, client.version.clone());
        let spawned = Connector::spawn(client, config, http2, &self.0.state_dir);
        let (connector, stdout, stderr) = match spawned {
            Ok(spawned) => spawned,
            Err(error) => {
                let more = tunnel.add_to(json!({"cause": error.to_string()}));
                self.log("WARN", "Failed to start relay client", more);
                if http2 {
                    self.roll_back_http2("failed to start");
                }
                return RuntimeStatus::Failed {
                    failure: "spawn-failed",
                    reason: error.to_string(),
                    tunnel,
                };
            }
        };
        self.log_connector(
            "INFO",
            "Relay client process started; waiting for tunnel connection",
            &connector,
            json!({
                "source": source,
                "version": version,
                "protocol": if http2 { "http2" } else { "auto" },
            }),
        );
        let pid = connector.pid;
        self.state().active = Some(connector.clone());
        let runtime = self.clone();
        let observed = connector.clone();
        connector.watch(tokio::spawn(async move {
            runtime.observe(observed, stdout, stderr).await;
        }));
        let (runtime, watched) = (self.clone(), connector.clone());
        connector.watch(tokio::spawn(async move {
            runtime.watch_registration(&watched).await;
        }));
        let (runtime, watched) = (self.clone(), connector.clone());
        connector.watch(tokio::spawn(async move {
            runtime.watch_readiness(&watched).await;
        }));
        tokio::spawn(self.clone().supervise(connector));
        RuntimeStatus::Running { pid, tunnel }
    }

    fn is_active(&self, connector: &Arc<Connector>) -> bool {
        let state = self.state();
        state
            .active
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, connector))
    }

    /// Waits for the relay client to end and starts the next one. Boxed, as it starts itself.
    fn supervise(self, connector: Arc<Connector>) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async move {
            let code = connector.exit().await;
            if !self.is_active(&connector) {
                return;
            }
            let registered = connector.is_registered();
            if connector.automatic_http2 && !registered {
                self.roll_back_http2("exited before registering");
                let mut state = self.state();
                if state.hint == Hint::Saved {
                    state.hint = Hint::Suspect;
                }
            } else if !registered {
                self.keep_suspect_hint();
            }
            let uptime = connector.started.elapsed();
            // On a dead resolver cloudflared retries for longer than this without ever registering.
            let stable = uptime >= STABLE_UPTIME && registered;
            let delay = {
                let mut state = self.state();
                let (delay, next) = if stable || state.restart_delay.is_zero() {
                    (Duration::ZERO, BACKOFF_BASE)
                } else {
                    let delay = state.restart_delay;
                    (delay, (delay * 2).min(BACKOFF_MAX))
                };
                state.restart_delay = next;
                delay
            };
            if !delay.is_zero() {
                self.log_connector(
                    "WARN",
                    "Relay client is crash-looping; delaying restart",
                    &connector,
                    json!({
                        "uptimeMillis": uptime.as_millis() as u64,
                        "restartDelayMillis": delay.as_millis() as u64,
                    }),
                );
                // Outside the lock, so a new configuration need not wait for it.
                tokio::time::sleep(delay).await;
            }
            let _one = self.0.reconciling.lock().await;
            if !self.is_active(&connector) {
                return;
            }
            self.stop_active().await;
            let desired = {
                let state = self.state();
                let desired = state.desired.clone().filter(|_| !state.stopping);
                desired.filter(|desired| *desired == connector.config)
            };
            let Some(desired) = desired else {
                return;
            };
            let more = code.map_or_else(|| json!({}), |code| json!({"exitCode": code}));
            self.log_connector("WARN", "Relay client exited; restarting", &connector, more);
            self.request_recovery(desired.clone());
            self.reconcile(Some(desired)).await;
        })
    }

    async fn watch_registration(&self, connector: &Arc<Connector>) {
        loop {
            tokio::time::sleep(REGISTRATION_TIMEOUT).await;
            if connector.is_registered() {
                return;
            }
            if connector.automatic_http2 {
                self.log_connector(
                    "WARN",
                    "Relay client has not registered over HTTP/2; restarting it",
                    connector,
                    json!({}),
                );
                // Its supervisor returns to the automatic transport.
                connector.kill().await;
                return;
            }
            self.log_connector(
                "WARN",
                "Relay client has not registered a tunnel connection; requesting recovery",
                connector,
                json!({}),
            );
            self.request_recovery(connector.config.clone());
        }
    }

    /// Restarts a relay client that says for minutes that it has no connection. A request that
    /// fails says nothing about the tunnel.
    async fn watch_readiness(&self, connector: &Arc<Connector>) {
        let Some(address) = metrics_address(connector).await else {
            return;
        };
        let url = format!("http://{address}/ready");
        let (mut not_ready, mut last) = (0, None);
        loop {
            tokio::time::sleep(READINESS_INTERVAL).await;
            let Ok(response) = self.0.http.get(&url).send().await else {
                continue;
            };
            let ready = match response.status().as_u16() {
                200 => true,
                503 => false,
                _ => continue,
            };
            if last.replace(ready) != Some(ready) {
                self.0.readiness_changed.notify_one();
            }
            if ready {
                not_ready = 0;
                self.state().not_ready_checks_before_restart = NOT_READY_CHECKS_BEFORE_RESTART;
                continue;
            }
            not_ready += 1;
            let threshold = self.state().not_ready_checks_before_restart;
            if not_ready < threshold {
                continue;
            }
            not_ready = 0;
            self.state().not_ready_checks_before_restart =
                (threshold * 2).min(NOT_READY_CHECKS_MAX);
            self.log_connector(
                "WARN",
                "Relay client has no tunnel connection; restarting it",
                connector,
                json!({"notReadyChecks": threshold}),
            );
            connector.kill().await;
        }
    }

    /// QUIC failing as well is an outage, not proof that the saved hint is stale.
    fn keep_suspect_hint(&self) {
        let mut state = self.state();
        if state.hint == Hint::Suspect {
            state.hint = Hint::Saved;
        }
    }

    fn forget_stale_hint(&self) {
        {
            let mut state = self.state();
            if state.hint != Hint::Suspect {
                return;
            }
            state.hint = Hint::None;
        }
        if self.0.secrets.remove(HTTP2_FALLBACK).is_err() {
            self.log(
                "WARN",
                "Could not remove the relay client HTTP/2 fallback",
                json!({}),
            );
        }
    }

    /// The next move to HTTP/2 needs new evidence.
    fn roll_back_http2(&self, reason: &str) {
        {
            let mut state = self.state();
            state.http2 = false;
            state.quic_stalls.clear();
            state.quic_startup_failures = 0;
        }
        self.log(
            "WARN",
            "Relay client did not connect over HTTP/2; returning to auto",
            json!({"reason": reason}),
        );
    }

    fn remember_http2(&self) {
        {
            let mut state = self.state();
            state.http2 = true;
            if std::mem::replace(&mut state.hint, Hint::Saved) != Hint::None {
                return;
            }
        }
        let hint = json!({"fellBackAt": time::now_ms()}).to_string();
        if self.0.secrets.set(HTTP2_FALLBACK, hint.as_bytes()).is_err() {
            self.log(
                "WARN",
                "Could not persist the relay client HTTP/2 fallback",
                json!({}),
            );
        }
    }

    async fn switch_to_http2(&self, connector: &Arc<Connector>, only_if_unregistered: bool) {
        let _one = self.0.reconciling.lock().await;
        // A registration that came first proves that QUIC works after all.
        if only_if_unregistered && connector.is_registered() {
            return;
        }
        if !self.is_active(connector) {
            return;
        }
        let desired = {
            let mut state = self.state();
            let desired = state.desired.clone().filter(|_| !state.http2);
            state.http2 |= desired.is_some();
            desired
        };
        let Some(desired) = desired else {
            return;
        };
        self.log_connector(
            "WARN",
            "Relay client keeps losing QUIC connections; switching to HTTP/2",
            connector,
            json!({}),
        );
        self.stop_active().await;
        // A relay client that did not start has no supervisor to ask for a recovery.
        if !self.reconcile(Some(desired.clone())).await.is_running() {
            self.request_recovery(desired);
        }
    }

    fn note_quic_startup_failure(&self, connector: &Arc<Connector>) {
        if self.0.transport_chosen_by_user || self.state().http2 || !self.is_active(connector) {
            return;
        }
        self.keep_suspect_hint();
        {
            let mut state = self.state();
            state.quic_startup_failures += 1;
            if state.quic_startup_failures < QUIC_STARTUP_FAILURES_BEFORE_HTTP2 {
                return;
            }
            state.quic_startup_failures = 0;
            // The relay client is on its way out, and its supervisor starts the next over HTTP/2.
            state.http2 = true;
        }
        self.log_connector(
            "WARN",
            "Relay client keeps failing QUIC registration; switching to HTTP/2",
            connector,
            json!({}),
        );
    }

    fn note_quic_stall(
        &self,
        connector: &Arc<Connector>,
        outages: &mut QuicOutages,
        index: Option<String>,
    ) {
        if self.0.transport_chosen_by_user || self.state().http2 || !self.is_active(connector) {
            return;
        }
        let now = Instant::now();
        let registered = connector.is_registered();
        let stalls = {
            let mut state = self.state();
            state
                .quic_stalls
                .retain(|at| now.duration_since(*at) < QUIC_STALL_WINDOW);
            state.quic_stalls.push(now);
            state.quic_stalls.len()
        };
        let outages_seen = outages.note(now, registered, index);
        let repeated = outages_seen >= QUIC_OUTAGES_BEFORE_HTTP2;
        if !repeated && stalls < QUIC_STALLS_BEFORE_HTTP2 {
            return;
        }
        outages.outages.clear();
        self.state().quic_stalls.clear();
        self.log_connector(
            "WARN",
            "Relay client QUIC connections keep timing out; requesting HTTP/2",
            connector,
            json!({
                "reason": if repeated { "repeated-outages" } else { "sustained-stall" },
                "outages": outages_seen,
                "stalls": stalls,
                "windowMs": QUIC_STALL_WINDOW.as_millis() as u64,
            }),
        );
        // On its own, as stopping the relay client ends the task this runs in.
        let (runtime, connector) = (self.clone(), connector.clone());
        tokio::spawn(async move {
            runtime.switch_to_http2(&connector, !registered).await;
        });
    }

    async fn observe(
        &self,
        connector: Arc<Connector>,
        stdout: impl AsyncRead + Unpin,
        stderr: impl AsyncRead + Unpin,
    ) {
        let mut stdout = BufReader::new(stdout).split(b'\n');
        let mut stderr = BufReader::new(stderr).split(b'\n');
        let (mut outages, mut rejections) = (QuicOutages::default(), 0);
        let (mut stdout_open, mut stderr_open) = (true, true);
        while stdout_open || stderr_open {
            let line = tokio::select! {
                line = stdout.next_segment(), if stdout_open => {
                    line.ok().flatten().or_else(|| { stdout_open = false; None })
                }
                line = stderr.next_segment(), if stderr_open => {
                    line.ok().flatten().or_else(|| { stderr_open = false; None })
                }
            };
            let line = String::from_utf8_lossy(&line.unwrap_or_default()).into_owned();
            let line = crate::mcp_oauth::js_trim(&line);
            if !line.is_empty() {
                self.read_line(&connector, line, &mut outages, &mut rejections);
            }
        }
    }

    fn read_line(
        &self,
        connector: &Arc<Connector>,
        line: &str,
        outages: &mut QuicOutages,
        rejections: &mut u32,
    ) {
        let output = line.replace(&connector.config.connector_token, "<redacted>");
        let said = |level: &str, message: &str| {
            self.log_connector(level, message, connector, json!({"output": output}));
        };
        let warning = "Relay client reported a transport warning";
        match classify(line) {
            Output::Registered { protocol } => {
                *rejections = 0;
                outages.open = false;
                connector.registered.send_replace(true);
                self.state().quic_startup_failures = 0;
                connector
                    .protocol
                    .lock()
                    .expect("connector protocol")
                    .clone_from(&protocol);
                // One that an update has replaced still talks, but decides nothing.
                if !self.0.transport_chosen_by_user && self.is_active(connector) {
                    match protocol.as_deref() {
                        Some("http2") => self.remember_http2(),
                        Some("quic") => self.forget_stale_hint(),
                        _ => {}
                    }
                }
                said("INFO", "Relay client tunnel connection registered");
                self.0.tunnel_connected.notify_one();
                self.0.readiness_changed.notify_one();
                if connector.client.is_pinned()
                    && !std::mem::replace(&mut self.state().pruned, true)
                {
                    let client = self.0.client.clone();
                    tokio::task::spawn_blocking(move || client.prune());
                }
            }
            Output::Unregistered => said("INFO", "Relay client tunnel connection unregistered"),
            Output::QuicTimeout { index } => {
                self.note_quic_stall(connector, outages, index);
                said("WARN", warning);
            }
            Output::QuicRegistrationTimeout => {
                self.note_quic_startup_failure(connector);
                said("WARN", warning);
            }
            Output::Rejected => {
                *rejections += 1;
                if *rejections >= REJECTIONS_BEFORE_RECOVERY {
                    *rejections = 0;
                    said(
                        "WARN",
                        "Relay client tunnel was rejected; requesting recovery",
                    );
                    self.request_recovery(connector.config.clone());
                } else {
                    said("WARN", warning);
                }
            }
            Output::Warning => said("WARN", warning),
            Output::Metrics(address) => {
                connector.metrics.send_if_modified(|known| {
                    let new = known.is_none();
                    known.get_or_insert(address);
                    new
                });
            }
            Output::Other => {}
        }
    }

    /// Installs the pinned release in the background, unless that failed a moment ago, and goes on
    /// trying while it is wanted.
    fn ensure_pinned(&self) {
        let start_retries = {
            let mut state = self.state();
            !std::mem::replace(&mut state.retrying_install, true)
        };
        let failed_lately = self
            .state()
            .install_failed_at
            .is_some_and(|at| at.elapsed() < INSTALL_RETRY_INTERVAL);
        if !failed_lately {
            tokio::spawn(self.clone().install_pinned());
        }
        if start_retries {
            let runtime = self.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(INSTALL_RETRY_INTERVAL).await;
                    let wanted = {
                        let state = runtime.state();
                        // An older relay client that runs still has to give way to the pinned one.
                        let settled = state.active.as_ref().is_some_and(|active| {
                            !needs_pinned(&Status::Available(active.client.clone()))
                        });
                        !settled && state.desired.as_ref().is_some_and(RuntimeConfig::is_tunnel)
                    };
                    if !wanted {
                        break;
                    }
                    runtime.clone().install_pinned().await;
                }
                runtime.state().retrying_install = false;
            });
        }
    }

    /// Boxed: moving to the new release starts a relay client, which may ask for an install.
    fn install_pinned(self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async move {
            if std::mem::replace(&mut self.state().installing, true) {
                return;
            }
            self.log(
                "INFO",
                "Installing the pinned relay client",
                json!({"version": CLOUDFLARED_VERSION}),
            );
            match self.0.client.install(&|_| {}).await {
                Ok(installed) => {
                    self.state().install_failed_at = None;
                    self.move_to(&installed).await;
                }
                Err(error) => {
                    self.state().install_failed_at = Some(Instant::now());
                    self.log(
                        "WARN",
                        "Could not install the pinned relay client",
                        json!({
                            "reason": error.reason,
                            "message": error.message,
                            "cause": error.cause,
                        }),
                    );
                }
            }
            self.state().installing = false;
        })
    }

    /// Replaces the running relay client, which goes on until the new one has registered.
    async fn move_to(&self, installed: &Client) {
        let _one = self.0.reconciling.lock().await;
        let (desired, active) = {
            let state = self.state();
            (state.desired.clone(), state.active.clone())
        };
        let Some(desired) = desired.filter(RuntimeConfig::is_tunnel) else {
            return;
        };
        if active.as_ref().is_some_and(|active| {
            active.client.path == installed.path && active.client.version == installed.version
        }) {
            return;
        }
        // A scanner can hold up a fresh binary; a later try is better than the old one again.
        let resolved = self.0.client.resolve().await;
        if !matches!(&resolved, Status::Available(client)
            if client.path == installed.path && client.version == installed.version)
        {
            return;
        }
        let mut more = json!({"version": installed.version});
        if let Some(active) = &active {
            more["previousVersion"] = json!(active.client.version);
        }
        self.log(
            "INFO",
            "Relay client installed; moving the connector to it",
            more,
        );
        let previous = self.state().active.take();
        let status = self.reconcile(Some(desired.clone())).await;
        let next = self.state().active.clone();
        let Some(next) = next else {
            self.log(
                "WARN",
                "Relay client did not start after the update",
                status.encode(),
            );
            match previous {
                Some(previous) if previous.is_running() => self.state().active = Some(previous),
                previous => {
                    self.close(previous).await;
                    self.request_recovery(desired);
                }
            }
            return;
        };
        if let Some(previous) = previous {
            let runtime = self.clone();
            tokio::spawn(async move {
                let mut registered = next.registered.subscribe();
                tokio::select! {
                    _ = registered.wait_for(|registered| *registered) => {}
                    _ = next.exit() => {}
                }
                runtime.close(Some(previous)).await;
            });
        }
    }

    /// `restartConnector`: ends the relay client with this pid if `still_dead` holds once no other
    /// change is under way. Its supervisor starts the next one.
    pub async fn restart(&self, pid: u32, still_dead: impl Future<Output = bool>) -> bool {
        let _one = self.0.reconciling.lock().await;
        let active = self.state().active.clone();
        let Some(active) = active.filter(|active| active.pid == pid) else {
            return false;
        };
        if !still_dead.await {
            return false;
        }
        eprintln!(
            "Cloudflare has no live connection from the relay client; restarting it: pid {pid}"
        );
        active.kill().await;
        true
    }

    /// The public host name of the running tunnel.
    pub async fn hostname(&self) -> Option<String> {
        self.inspect().await?.hostname
    }

    /// `inspectConnector`: `None` without a running relay client.
    pub async fn inspect(&self) -> Option<ConnectorFacts> {
        let active = self.state().active.clone()?;
        if !active.is_running() {
            return None;
        }
        let protocol = active.protocol.lock().expect("connector protocol").clone();
        let mut facts = ConnectorFacts {
            pid: active.pid,
            ready_connections: None,
            hostname: None,
            origin: None,
            protocol,
        };
        let address = active.metrics.borrow().clone();
        let Some(address) = address else {
            return Some(facts);
        };
        let read = async |path: &str| -> Option<Value> {
            let url = format!("http://{address}/{path}");
            let response = self.0.http.get(url).send().await.ok()?;
            response.json().await.ok()
        };
        let (ready, config) = tokio::join!(read("ready"), read("config"));
        facts.ready_connections = ready.and_then(|ready| ready["readyConnections"].as_f64());
        let rules = config
            .as_ref()
            .and_then(|it| it["config"]["ingress"].as_array());
        let text = |rule: &Value, name: &str| rule[name].as_str().map(str::to_owned);
        let rule = rules.into_iter().flatten().find(|rule| {
            rule["hostname"]
                .as_str()
                .is_some_and(|name| !name.is_empty())
        });
        if let Some(rule) = rule {
            facts.hostname = text(rule, "hostname");
            facts.origin = text(rule, "service");
        }
        Some(facts)
    }
}

/// The QUIC outages one relay client reported.
#[derive(Default)]
struct QuicOutages {
    outages: Vec<(Instant, HashSet<String>)>,
    /// A timeout came after the last registration, so later ones continue that outage.
    open: bool,
}

impl QuicOutages {
    /// How many outages count with this timeout.
    fn note(&mut self, now: Instant, registered: bool, index: Option<String>) -> usize {
        self.outages
            .retain(|(start, _)| now.duration_since(*start) < QUIC_STALL_WINDOW);
        let continues = self.outages.last().is_some_and(|(start, _)| {
            now.duration_since(*start) < QUIC_OUTAGE_SPAN || (registered && self.open)
        });
        if !continues {
            self.outages.push((now, HashSet::new()));
        }
        if let Some((_, indexes)) = self.outages.last_mut() {
            indexes.extend(index);
        }
        self.open = true;
        // Before it registers only connection 0 dials, so there each outage counts.
        self.outages
            .iter()
            .filter(|(_, indexes)| !registered || indexes.len() >= 2)
            .count()
    }
}

/// A user's own binary, from PATH or the override, is left alone.
fn needs_pinned(status: &Status) -> bool {
    match status {
        Status::Missing => true,
        Status::Available(client) => client.source == "managed" && !client.is_pinned(),
        Status::Unsupported { .. } => false,
    }
}

async fn metrics_address(connector: &Connector) -> Option<String> {
    let mut metrics = connector.metrics.subscribe();
    let known = metrics.wait_for(Option::is_some).await;
    known.ok().and_then(|address| address.clone())
}

fn merged(mut attributes: Value, more: Value) -> Value {
    if let (Some(attributes), Value::Object(more)) = (attributes.as_object_mut(), more) {
        attributes.extend(more);
    }
    attributes
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn config(token: &str) -> RuntimeConfig {
        RuntimeConfig {
            provider_kind: "cloudflare_tunnel".into(),
            connector_token: token.into(),
            tunnel_id: Some("t1".into()),
            tunnel_name: None,
        }
    }

    /// A home whose managed `cloudflared` is a script.
    fn runtime(home: &std::path::Path, script: &str) -> Runtime {
        let arch = if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "x64"
        };
        let system = if cfg!(target_os = "macos") {
            "darwin"
        } else {
            "linux"
        };
        let binary = home
            .join("tools/cloudflared")
            .join(CLOUDFLARED_VERSION)
            .join(format!("{system}-{arch}/cloudflared"));
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        let text = format!(
            "#!/bin/sh\n[ \"$1\" = version ] && echo cloudflared version {CLOUDFLARED_VERSION} && exit\n{script}\n"
        );
        std::fs::write(&binary, text).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        Runtime::new(
            home.join("userdata"),
            home.join("userdata/logs/relay-client.ndjson"),
            Arc::new(SecretStore::new(home.join("userdata/secrets"))),
            Arc::new(RelayClient::new(home)),
            true,
        )
    }

    #[tokio::test]
    async fn a_tunnel_runs_until_it_is_taken_away_and_never_logs_its_token() {
        let home = tempfile::tempdir().unwrap();
        let script = "echo \"INF Registered tunnel connection $TUNNEL_TOKEN protocol=quic\" >&2\nexec sleep 30";
        let runtime = runtime(home.path(), script);
        let RuntimeStatus::Running { pid, .. } = runtime.apply(Some(&config("hunter2"))).await
        else {
            panic!("the relay client starts");
        };
        runtime.tunnel_connected().await;
        let again = runtime.apply(Some(&config("hunter2"))).await;
        assert!(matches!(again, RuntimeStatus::Running { pid: same, .. } if same == pid));
        assert_eq!(runtime.apply(None).await, RuntimeStatus::Disabled);
        assert!(!crate::ownership::is_pid_alive(u64::from(pid)));
        let state = home.path().join("userdata");
        assert_eq!(
            std::fs::read_dir(state.join("relay-clients"))
                .unwrap()
                .count(),
            0
        );
        let log = std::fs::read_to_string(state.join("logs/relay-client.ndjson")).unwrap();
        assert!(
            log.contains("<redacted>") && !log.contains("hunter2"),
            "{log}"
        );
    }

    #[tokio::test]
    async fn a_relay_client_that_ends_is_started_again_and_asks_for_a_recovery() {
        let home = tempfile::tempdir().unwrap();
        let runtime = runtime(home.path(), "exit 3");
        assert!(runtime.apply(Some(&config("a"))).await.is_running());
        assert!(runtime.recovery_requested().await == config("a"));
        runtime.apply(None).await;
        assert!(runtime.inspect().await.is_none());
    }
}
