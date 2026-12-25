//! The OpenCode 2 server an instance shares between its status probes and its sessions
//! (`OpenCode2Server`, `OpenCodeServerOwner`, `OpenCodeRuntime.startOpenCodeServerProcess`):
//! `opencode serve` on a free loopback port with a generated password, verified through
//! `GET /api/info`, stopped 30 seconds after its last borrower lets go. A configured
//! `serverUrl` is used as is and never stopped.

use std::collections::HashMap;
use std::future::Future;
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use base64::Engine as _;
use serde_json::Value;
use tokio::io::BufReader;
use tokio::process::Command;
use tokio::sync::{mpsc, watch};

use super::child::{GroupChild, next_line};
use super::lock;
use crate::agent_scope::{self, Agent};

pub(super) const IDLE_TTL: Duration = Duration::from_secs(30);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const INFO_TIMEOUT: Duration = Duration::from_secs(5);
const TERMINATE_GRACE: Duration = Duration::from_secs(1);
/// How long a server that exited while starting has for its last output.
const EXIT_DRAIN: Duration = Duration::from_millis(500);
const STARTUP_OUTPUT_MAX: usize = 64 * 1024;

/// A verified connection to an OpenCode 2 server.
pub struct Conn {
    pub url: String,
    pub version: String,
    pub external: bool,
    auth: Option<String>,
    http: reqwest::Client,
    /// The owned process's exit code once it exits; a configured server never does.
    pub exited: watch::Receiver<Option<i32>>,
    /// `T3CODE_OPENCODE_PROBE_TIMEOUT_MS`.
    longer_probes: Option<String>,
}

/// An HTTP failure: the status (0 when the server was not reached) and the decoded body.
#[derive(Debug, Clone)]
pub struct HttpError {
    pub status: u16,
    pub body: Value,
}

impl HttpError {
    /// The client's error tag (`SessionNotFoundError`…) when the body names one.
    pub fn tag(&self) -> Option<&str> {
        self.body["_tag"]
            .as_str()
            .or_else(|| self.body["name"].as_str())
            .or_else(|| self.body["error"]["_tag"].as_str())
    }

    pub fn message(&self) -> String {
        self.body["message"]
            .as_str()
            .or_else(|| self.body["data"]["message"].as_str())
            .map_or_else(
                || {
                    if self.status == 0 {
                        "Could not reach the OpenCode server.".to_owned()
                    } else {
                        format!("The OpenCode server returned HTTP {}.", self.status)
                    }
                },
                str::to_owned,
            )
    }

    /// `startFailureMessage` for a load: a declared error's own message, else the generic one
    /// (the client's undeclared-response error has no message).
    pub fn load_message(&self) -> String {
        self.body["_tag"]
            .as_str()
            .and(self.body["message"].as_str())
            .filter(|message| !message.is_empty())
            .unwrap_or("Provider turn failed.")
            .to_owned()
    }
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl Conn {
    fn build(launch: &Launch, url: &str, password: Option<&str>) -> Result<Self, String> {
        let http = crate::http_client::builder()
            .build()
            .map_err(|error| error.to_string())?;
        Ok(Self {
            url: url.trim_end_matches('/').to_owned(),
            version: String::new(),
            external: false,
            auth: password.filter(|p| !p.is_empty()).map(|password| {
                format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD
                        .encode(format!("opencode:{password}"))
                )
            }),
            http,
            exited: watch::channel(None).1,
            longer_probes: launch.env_value("T3CODE_OPENCODE_PROBE_TIMEOUT_MS"),
        })
    }

    /// `resolveProviderProbeTimeoutMs`: a setting for slow machines only extends a deadline.
    pub(super) fn probe_timeout(&self, default: Duration) -> Duration {
        super::status::probe_timeout(default, self.longer_probes.as_deref())
    }

    fn endpoint(&self, path: &str, query: &[(&str, &str)]) -> String {
        let mut url = format!("{}{path}", self.url);
        if !query.is_empty() {
            let encoded: String = url::form_urlencoded::Serializer::new(String::new())
                .extend_pairs(query)
                .finish();
            url.push('?');
            url.push_str(&encoded);
        }
        url
    }

    /// One request; a 2xx answers its JSON body (`null` when empty).
    pub async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<Value, HttpError> {
        let mut request = self
            .http
            .request(method, self.endpoint(path, query))
            .header("accept", "application/json");
        if let Some(auth) = &self.auth {
            request = request.header("authorization", auth);
        }
        if let Some(body) = body {
            request = request
                .header("content-type", "application/json")
                .body(serde_json::to_vec(body).unwrap_or_default());
        }
        let response = request.send().await.map_err(|_| HttpError {
            status: 0,
            body: Value::Null,
        })?;
        let status = response.status().as_u16();
        let bytes = response.bytes().await.unwrap_or_default();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        if (200..300).contains(&status) {
            Ok(body)
        } else {
            Err(HttpError { status, body })
        }
    }

    pub async fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value, HttpError> {
        self.call(reqwest::Method::GET, path, query, None).await
    }

    pub async fn post(&self, path: &str, body: &Value) -> Result<Value, HttpError> {
        self.call(reqwest::Method::POST, path, &[], Some(body))
            .await
    }

    /// A file as OpenCode reads it from a location.
    pub(super) async fn read_file(&self, directory: &str, file: &str) -> Option<Vec<u8>> {
        let file: String = url::form_urlencoded::byte_serialize(file.as_bytes()).collect();
        let path = format!("/api/fs/read/{}", file.replace('+', "%20"));
        let mut request = self.http.get(self.endpoint(&path, &location(directory)));
        if let Some(auth) = &self.auth {
            request = request.header("authorization", auth);
        }
        let response = request.send().await.ok()?.error_for_status().ok()?;
        Some(response.bytes().await.ok()?.to_vec())
    }

    /// `GET /api/event`: each server-sent event's JSON, until the stream ends.
    pub async fn subscribe(&self) -> Result<mpsc::UnboundedReceiver<Value>, HttpError> {
        let mut request = self
            .http
            .get(self.endpoint("/api/event", &[]))
            .header("accept", "text/event-stream");
        if let Some(auth) = &self.auth {
            request = request.header("authorization", auth);
        }
        let mut response = request.send().await.map_err(|_| HttpError {
            status: 0,
            body: Value::Null,
        })?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(HttpError {
                status,
                body: Value::Null,
            });
        }
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut buffer: Vec<u8> = Vec::new();
            let mut data = String::new();
            loop {
                let chunk = tokio::select! {
                    chunk = response.chunk() => chunk,
                    () = tx.closed() => return,
                };
                let Ok(Some(chunk)) = chunk else {
                    return;
                };
                buffer.extend_from_slice(&chunk);
                while let Some(end) = buffer.iter().position(|b| *b == b'\n') {
                    let line: Vec<u8> = buffer.drain(..=end).collect();
                    let line = String::from_utf8_lossy(&line);
                    let line = line.trim_end_matches(['\n', '\r']);
                    if line.is_empty() {
                        if !data.is_empty() {
                            if let Ok(event) = serde_json::from_str::<Value>(&data)
                                && tx.send(event).is_err()
                            {
                                return;
                            }
                            data.clear();
                        }
                    } else if let Some(rest) = line.strip_prefix("data:") {
                        if !data.is_empty() {
                            data.push('\n');
                        }
                        data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
                    }
                }
            }
        });
        Ok(rx)
    }

    /// `server.info`: the version, which also proves the password.
    async fn verify(&mut self) -> Result<(), String> {
        let info =
            tokio::time::timeout(self.probe_timeout(INFO_TIMEOUT), self.get("/api/info", &[]))
                .await
                .map_err(|_| "Timed out waiting for the OpenCode server.".to_owned())?
                .map_err(|error| match error.status {
                    0 => "Could not reach the OpenCode server.".to_owned(),
                    401 => "The OpenCode server rejected the server password.".to_owned(),
                    status if !(200..300).contains(&status) => {
                        format!("The OpenCode server returned HTTP {status}.")
                    }
                    _ => "The server is not an OpenCode 2 server.".to_owned(),
                })?;
        let valid = info["version"].is_string()
            && info["pid"].as_i64().is_some_and(|pid| pid >= 0)
            && info["urls"].is_array()
            && info["paths"]["tmp"].is_string();
        if !valid {
            return Err("The server is not an OpenCode 2 server.".to_owned());
        }
        self.version = info["version"].as_str().unwrap_or_default().to_owned();
        Ok(())
    }
}

/// Where an instance's server comes from.
#[derive(Clone)]
pub struct Launch {
    pub binary: String,
    pub server_url: String,
    pub server_password: String,
    /// The T3 server's cwd, where an owned server runs.
    pub cwd: std::path::PathBuf,
    pub env: Vec<(String, String)>,
}

impl Launch {
    pub fn of(config: &Value, cwd: &std::path::Path) -> Self {
        let text = |key: &str| config[key].as_str().unwrap_or_default().trim().to_owned();
        let binary = text("binaryPath");
        Self {
            binary: if binary.is_empty() {
                "opencode".to_owned()
            } else {
                binary
            },
            server_url: text("serverUrl"),
            server_password: config["serverPassword"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            cwd: cwd.to_path_buf(),
            env: Vec::new(),
        }
    }

    /// A variable as the server sees it: the instance's own, else the inherited one.
    pub fn env_value(&self, name: &str) -> Option<String> {
        self.env
            .iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .or_else(|| std::env::var(name).ok())
    }
}

struct Owned {
    conn: Arc<Conn>,
    process: Process,
}

#[derive(Default)]
struct Owner {
    live: Option<Owned>,
    external: Option<Arc<Conn>>,
    borrowers: usize,
    /// Bumped by every borrow and release, so an idle close knows nobody came back.
    generation: u64,
}

type Owners = Mutex<HashMap<String, Arc<tokio::sync::Mutex<Owner>>>>;

fn owners() -> &'static Owners {
    static OWNERS: OnceLock<Owners> = OnceLock::new();
    OWNERS.get_or_init(Owners::default)
}

fn owner(instance_id: &str) -> Arc<tokio::sync::Mutex<Owner>> {
    lock(owners())
        .entry(instance_id.to_owned())
        .or_default()
        .clone()
}

pub(super) fn password() -> String {
    let mut bytes = [0u8; 32];
    let _ = getrandom::fill(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn free_port() -> Result<u16, String> {
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .map(|addr| addr.port())
        .map_err(|error| format!("Failed to find available port: {error}"))
}

/// A server process that announced its address.
pub(super) struct Process {
    pub child: Arc<tokio::sync::Mutex<GroupChild>>,
    pub url: String,
    pub exited: watch::Receiver<Option<i32>>,
}

impl Process {
    pub async fn stop(&self) {
        self.child.lock().await.stop(true, TERMINATE_GRACE).await;
    }
}

struct StartError {
    detail: String,
    /// OpenCode's shared database was locked (`databaseLocked`).
    locked: bool,
}

/// `startOpenCodeServerProcess`: `opencode serve` on a free loopback port; locks on the shared
/// `opencode.db` are transient, so those starts are tried again.
pub(super) async fn start_process(
    launch: &Launch,
    env: &[(&str, &str)],
) -> Result<Process, String> {
    let mut retries = 0;
    loop {
        match start_attempt(launch, env).await {
            Ok(process) => return Ok(process),
            Err(error) if error.locked && retries < 3 => {
                retries += 1;
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            Err(error) => return Err(error.detail),
        }
    }
}

/// Collects one output stream until the server is up, then only drains it.
fn read_output(
    stream: Option<impl tokio::io::AsyncRead + Unpin + Send + 'static>,
    text: Arc<Mutex<Option<String>>>,
    url: Option<mpsc::UnboundedSender<String>>,
) -> tokio::task::JoinHandle<()> {
    static LISTENING: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)server listening on\s+(https?://[^\s]+)")
            .expect("listening pattern")
    });
    tokio::spawn(async move {
        let Some(stream) = stream else { return };
        let mut reader = BufReader::new(stream);
        let mut buffer = Vec::new();
        while let Some(line) = next_line(&mut reader, &mut buffer).await {
            if let Some(url) = &url
                && let Some(captures) = LISTENING.captures(&line)
            {
                let _ = url.send(captures[1].to_owned());
            }
            if let Some(text) = lock(&text).as_mut()
                && text.len() < STARTUP_OUTPUT_MAX
            {
                text.push_str(&line);
                text.push('\n');
            }
        }
    })
}

async fn start_attempt(launch: &Launch, env: &[(&str, &str)]) -> Result<Process, StartError> {
    let plain = |detail: String| StartError {
        detail,
        locked: false,
    };
    let port = free_port().map_err(plain)?;
    let config = launch
        .env_value("OPENCODE_CONFIG_CONTENT")
        .unwrap_or_else(|| "{}".to_owned());
    let args = [
        "serve".to_owned(),
        "--hostname=127.0.0.1".to_owned(),
        format!("--port={port}"),
    ];
    let agent = Agent {
        shared: true,
        ..Agent::named("opencode")
    };
    let scoped = agent_scope::wrap(&agent, &launch.binary, &args, &launch.env).await;
    let mut command = Command::new(&scoped.command);
    command
        .args(&scoped.args)
        .current_dir(&launch.cwd)
        .envs(launch.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .env("OPENCODE_CONFIG_CONTENT", config)
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = GroupChild::spawn_in(&mut command, scoped.unit)
        .map_err(|error| plain(format!("Failed to spawn OpenCode server process: {error}")))?;
    let stdout = Arc::new(Mutex::new(Some(String::new())));
    let stderr = Arc::new(Mutex::new(Some(String::new())));
    let (url_tx, mut url_rx) = mpsc::unbounded_channel::<String>();
    // The receiver outlives the reader, so an early end of output is seen as the exit it is.
    let readers = [
        read_output(
            child.inner().stdout.take(),
            stdout.clone(),
            Some(url_tx.clone()),
        ),
        read_output(child.inner().stderr.take(), stderr.clone(), None),
    ];
    let limit = super::status::probe_limit(&launch.env, "OPENCODE", STARTUP_TIMEOUT);
    let started = tokio::time::timeout(limit, async {
        tokio::select! {
            biased;
            url = url_rx.recv() => Ok(url.unwrap_or_default()),
            exit = child.inner().wait() => Err(exit),
        }
    })
    .await;
    drop(url_tx);
    let url = match started {
        Ok(Ok(url)) => url,
        Ok(Err(exit)) => {
            for reader in readers {
                let _ = tokio::time::timeout(EXIT_DRAIN, reader).await;
            }
            child.kill().await;
            let code = exit.ok().and_then(|status| status.code()).unwrap_or(0);
            let stderr = lock(&stderr).take().unwrap_or_default();
            let stdout = lock(&stdout).take().unwrap_or_default();
            let mut detail =
                format!("OpenCode server exited before startup completed (code: {code}).");
            for (name, text) in [("stdout", stdout.trim()), ("stderr", stderr.trim())] {
                if !text.is_empty() {
                    detail.push_str(&format!("\n\n{name}:\n{text}"));
                }
            }
            let stderr = stderr.to_lowercase();
            return Err(StartError {
                detail,
                locked: stderr.contains("sqlite_busy") || stderr.contains("database is locked"),
            });
        }
        Err(_) => {
            child.stop(true, TERMINATE_GRACE).await;
            return Err(plain(format!(
                "Timed out waiting for OpenCode server start after {}ms.",
                limit.as_millis()
            )));
        }
    };
    lock(&stdout).take();
    lock(&stderr).take();
    let (exit_tx, exited) = watch::channel(None);
    let child = Arc::new(tokio::sync::Mutex::new(child));
    let watched = Arc::downgrade(&child);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let Some(child) = watched.upgrade() else {
                break;
            };
            let mut child = child.lock().await;
            match child.inner().try_wait() {
                Ok(None) => {}
                // Node reports a killed server as code 0.
                exit => {
                    let code = exit.ok().flatten().and_then(|status| status.code());
                    let _ = exit_tx.send(Some(code.unwrap_or(0)));
                    break;
                }
            }
        }
    });
    Ok(Process { child, url, exited })
}

async fn spawn(launch: &Launch) -> Result<Owned, String> {
    let password = password();
    let process = start_process(
        launch,
        &[
            ("OPENCODE_PASSWORD", &password),
            ("OPENCODE_SERVER_PASSWORD", &self::password()),
        ],
    )
    .await?;
    let mut conn = match Conn::build(launch, &process.url, Some(&password)) {
        Ok(conn) => conn,
        Err(error) => {
            process.stop().await;
            return Err(error);
        }
    };
    if let Err(error) = conn.verify().await {
        process.stop().await;
        return Err(error);
    }
    conn.exited = process.exited.clone();
    Ok(Owned {
        conn: Arc::new(conn),
        process,
    })
}

/// Borrows the instance's server, starting (or reconnecting to) it when needed.
pub async fn borrow(instance_id: &str, launch: &Launch) -> Result<Arc<Conn>, String> {
    let owner = owner(instance_id);
    let mut state = owner.lock().await;
    state.generation += 1;
    if !launch.server_url.is_empty() {
        if let Some(conn) = &state.external
            && conn.url == launch.server_url.trim_end_matches('/')
        {
            return Ok(conn.clone());
        }
        let mut conn = Conn::build(launch, &launch.server_url, Some(&launch.server_password))?;
        conn.external = true;
        conn.verify().await?;
        let conn = Arc::new(conn);
        super::opencode_catalog::connected(instance_id, &conn);
        state.external = Some(conn.clone());
        return Ok(conn);
    }
    if let Some(live) = &state.live {
        let running = matches!(live.process.child.lock().await.inner().try_wait(), Ok(None));
        if running && live.conn.exited.borrow().is_none() {
            let conn = live.conn.clone();
            state.borrowers += 1;
            return Ok(conn);
        }
        let live = state.live.take();
        if let Some(live) = live {
            live.process.stop().await;
        }
    }
    let owned = spawn(launch).await?;
    let conn = owned.conn.clone();
    super::opencode_catalog::connected(instance_id, &conn);
    state.live = Some(owned);
    state.borrowers = 1;
    Ok(conn)
}

/// Lets go of a borrowed server; the last borrower leaves it running for [`IDLE_TTL`].
pub async fn release(instance_id: &str, conn: &Arc<Conn>) {
    if conn.external {
        return;
    }
    let owner = owner(instance_id);
    let mut state = owner.lock().await;
    if !state
        .live
        .as_ref()
        .is_some_and(|live| Arc::ptr_eq(&live.conn, conn))
    {
        return;
    }
    state.borrowers = state.borrowers.saturating_sub(1);
    state.generation += 1;
    if state.borrowers > 0 {
        return;
    }
    let generation = state.generation;
    let instance = instance_id.to_owned();
    tokio::spawn(async move {
        tokio::time::sleep(IDLE_TTL).await;
        let idle = self::owner(&instance);
        let mut state = idle.lock().await;
        if state.generation != generation || state.borrowers > 0 {
            return;
        }
        if let Some(live) = state.live.take() {
            live.process.stop().await;
        }
    });
}

/// The next borrow of a configured server connects to it again (`forget`).
pub(super) async fn forget(instance_id: &str) {
    owner(instance_id).lock().await.external = None;
}

/// Server shutdown, or one instance's release: the owned servers stop.
pub async fn close(instance_id: Option<&str>) {
    let all: Vec<Arc<tokio::sync::Mutex<Owner>>> = lock(owners())
        .iter()
        .filter(|(id, _)| instance_id.is_none_or(|wanted| *id == wanted))
        .map(|(_, owner)| owner.clone())
        .collect();
    for owner in all {
        let mut state = owner.lock().await;
        state.external = None;
        state.generation += 1;
        state.borrowers = 0;
        if let Some(live) = state.live.take() {
            live.process.stop().await;
        }
    }
}

/// A short-lived borrow for one read (status probes).
pub async fn with_conn<T, F, Fut>(
    instance_id: &str,
    launch: &Launch,
    use_conn: F,
) -> Result<T, String>
where
    F: FnOnce(Arc<Conn>) -> Fut,
    Fut: Future<Output = T>,
{
    let conn = borrow(instance_id, launch).await?;
    let result = use_conn(conn.clone()).await;
    release(instance_id, &conn).await;
    Ok(result)
}

/// The `location[directory]` query every per-directory read sends.
pub fn location(directory: &str) -> [(&'static str, &str); 1] {
    [("location[directory]", directory)]
}

/// A JSON body with the client's absent optionals sent as null.
pub fn with_nulls(mut body: Value, keys: &[&str]) -> Value {
    if let Value::Object(fields) = &mut body {
        for key in keys {
            fields.entry(*key).or_insert(Value::Null);
        }
    }
    body
}
