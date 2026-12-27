//! OpenCode 1.x over HTTP (`packages/provider-opencode/src/server/OpenCodeRuntime.ts`,
//! `versionProbe.ts` and the `@opencode-ai/sdk` v2 client they use): which generation an instance
//! runs, a server per thread, its requests bound to one directory, and its event stream.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use base64::Engine as _;
use reqwest::Method;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};

use super::lock;
use super::opencode_adapter as adapter;
use super::opencode_server::{self as server, Launch, Process};
use super::status::probe_limit;

const HEALTH_TIMEOUT: Duration = Duration::from_secs(5);
/// The SDK's `sseDefaultRetryDelay` and its cap.
const SSE_RETRY: Duration = Duration::from_secs(3);
const SSE_RETRY_MAX: Duration = Duration::from_secs(30);

const BAD_URL: &str = "The OpenCode server URL is not a valid http:// or https:// URL.";
const UNREACHABLE: &str = "Couldn't reach the OpenCode server.";
const TIMED_OUT: &str = "Timed out while checking the OpenCode server version.";
const REJECTED: &str = "401 Unauthorized: the OpenCode server rejected the password.";
const UNKNOWN_SERVER: &str = "The server did not identify itself as OpenCode.";

/// A probe that found OpenCode 2, with what it launched.
struct Found {
    binary: String,
    server_url: String,
    version: String,
}

/// The instances whose last recorded probe found OpenCode 2 (`runtimeProbe.lastSuccess`). A 1.x
/// result is never kept: it can be upgraded in place while T3 runs.
fn found_v2() -> &'static Mutex<HashMap<String, Found>> {
    static FOUND: OnceLock<Mutex<HashMap<String, Found>>> = OnceLock::new();
    FOUND.get_or_init(Mutex::default)
}

/// Whether the instance is known to run OpenCode 2; Node treats it as 1.x until a probe says so.
pub fn is_known_v2(instance_id: &str) -> bool {
    lock(found_v2()).contains_key(instance_id)
}

/// Whether the instance's server runs `/goal` itself.
pub fn runs_goals(instance_id: &str) -> bool {
    lock(found_v2())
        .get(instance_id)
        .is_some_and(|found| adapter::has_native_goals(&found.version))
}

/// `getCapabilities`: what the instance's adapter declares before a session negotiates its own.
pub fn capabilities(instance_id: &str) -> Value {
    match lock(found_v2()).get(instance_id) {
        Some(found) => adapter::capabilities(adapter::has_native_goals(&found.version)),
        None => {
            let mut capabilities = adapter::capabilities_v1();
            capabilities["turns"]["supportsNativeGoals"] = json!(false);
            capabilities
        }
    }
}

/// `runtimeProbe.record`; `version` is none when the probe failed. Whether it is OpenCode 2.
pub fn record(instance_id: &str, launch: &Launch, version: Option<&str>) -> bool {
    let mut found = lock(found_v2());
    let Some(version) = version.filter(|version| super::status_opencode::is_v2(version)) else {
        found.remove(instance_id);
        return false;
    };
    found.insert(
        instance_id.to_owned(),
        Found {
            binary: launch.binary.clone(),
            server_url: launch.server_url.clone(),
            version: version.to_owned(),
        },
    );
    true
}

/// `resolveRuntime`: whether the instance's sessions and text generation speak the 2.x API.
pub async fn runs_v2(instance_id: &str, launch: &Launch) -> Result<bool, String> {
    let known = lock(found_v2()).get(instance_id).is_some_and(|found| {
        found.binary == launch.binary && found.server_url == launch.server_url
    });
    if known {
        return Ok(true);
    }
    let version = if launch.server_url.is_empty() {
        super::status_opencode::binary_version(launch).await?
    } else {
        server_version(launch).await?
    };
    Ok(record(instance_id, launch, Some(&version)))
}

/// `probeOpenCodeServer`: 2.x identifies itself on `/api/info`, 1.x on `/global/health`. The texts
/// are fixed, since the errors below them can name URLs and credentials.
pub async fn server_version(launch: &Launch) -> Result<String, String> {
    let base = url::Url::parse(&launch.server_url)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .ok_or(BAD_URL)?;
    let http = client()?;
    let limit = probe_limit(&launch.env, "OPENCODE", HEALTH_TIMEOUT);
    for path in ["/api/info", "/global/health"] {
        let mut url = base.clone();
        url.set_path(&format!("{}{path}", base.path().trim_end_matches('/')));
        let mut request = http.get(url);
        if !launch.server_password.is_empty() {
            request = request.header("authorization", basic_auth(&launch.server_password));
        }
        let answer = tokio::time::timeout(limit, async {
            let response = request.send().await?;
            let status = response.status().as_u16();
            let json = is_json(&response);
            Ok::<_, reqwest::Error>((status, json, response.bytes().await?))
        })
        .await
        .map_err(|_| TIMED_OUT)?;
        let (status, json, body) = answer.map_err(|_| UNREACHABLE)?;
        if status == 401 {
            return Err(REJECTED.to_owned());
        }
        if status != 200 || !json {
            continue;
        }
        let info: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let named = if path == "/api/info" {
            info["pid"].is_i64() || info["pid"].is_u64()
        } else {
            info["healthy"] == true
        };
        if let Some(version) = info["version"].as_str().filter(|_| named)
            && is_version(version)
        {
            return Ok(version.to_owned());
        }
    }
    Err(UNKNOWN_SERVER.to_owned())
}

fn client() -> Result<reqwest::Client, String> {
    crate::http_client::builder()
        .build()
        .map_err(|error| error.to_string())
}

/// The credentials in UTF-8, as the SDK client sends them.
fn basic_auth(password: &str) -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("opencode:{password}"))
    )
}

fn is_json(response: &reqwest::Response) -> bool {
    response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"))
}

/// `parseSemver(...) !== null`.
fn is_version(version: &str) -> bool {
    let core = version.trim().trim_start_matches('v');
    let core = core.split(['-', '+']).next().unwrap_or_default();
    let parts: Vec<&str> = core.split('.').collect();
    (2..=3).contains(&parts.len()) && parts.iter().all(|part| part.parse::<u64>().is_ok())
}

/// Why a request failed (`OpenCodeRuntimeError` around the SDK's own error).
#[derive(Debug, Clone)]
pub struct CallError {
    /// The HTTP status of an error reply.
    pub status: Option<u16>,
    /// The connection failed before the request was sent.
    unsent: bool,
    pub timed_out: bool,
    detail: String,
}

impl CallError {
    /// `isOpenCodeNotFound`.
    pub fn not_found(&self) -> bool {
        self.status == Some(404)
    }

    /// `isOpenCodePromptRejected`: only an error reply or an unsent request proves OpenCode did
    /// not take a prompt.
    pub fn rejected(&self) -> bool {
        self.status.is_some() || self.unsent
    }

    pub fn timed_out(operation: &str) -> Self {
        Self {
            status: None,
            unsent: false,
            timed_out: true,
            detail: format!("OpenCode {operation} timed out."),
        }
    }
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

/// The SDK client: every request names one directory.
#[derive(Clone)]
pub struct Client {
    url: String,
    auth: Option<String>,
    directory: String,
    http: reqwest::Client,
}

fn encode(text: &str) -> String {
    url::form_urlencoded::byte_serialize(text.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

impl Client {
    fn new(url: &str, password: Option<&str>, directory: &str) -> Result<Self, String> {
        Ok(Self {
            url: url.trim_end_matches('/').to_owned(),
            auth: password.filter(|p| !p.is_empty()).map(basic_auth),
            directory: directory.to_owned(),
            http: client()?,
        })
    }

    pub fn at(&self, directory: &str) -> Self {
        Self {
            directory: directory.to_owned(),
            ..self.clone()
        }
    }

    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        let directory = encode(&self.directory);
        let request = if method == Method::GET {
            let url = format!("{}{path}?directory={directory}", self.url);
            self.http.get(url)
        } else {
            self.http
                .request(method, format!("{}{path}", self.url))
                .header("x-opencode-directory", directory)
        };
        match &self.auth {
            Some(auth) => request.header("authorization", auth),
            None => request,
        }
    }

    pub async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, CallError> {
        let mut request = self.request(method, path);
        if let Some(body) = body {
            request = request
                .header("content-type", "application/json")
                .body(body.to_string());
        }
        let broken = |error: reqwest::Error| CallError {
            status: None,
            unsent: error.is_connect(),
            timed_out: false,
            detail: error.to_string(),
        };
        let response = request.send().await.map_err(broken)?;
        let status = response.status();
        let html = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|media| media.starts_with("text/html"));
        let bytes = response.bytes().await.map_err(broken)?;
        // An unknown route answers with OpenCode's web app.
        if !status.is_success() || html {
            return Err(CallError {
                status: (!status.is_success()).then(|| status.as_u16()),
                unsent: false,
                timed_out: false,
                detail: format!(
                    "status={} body={}",
                    status.as_u16(),
                    String::from_utf8_lossy(&bytes[..bytes.len().min(2_000)])
                ),
            });
        }
        if bytes.is_empty() {
            return Ok(json!({}));
        }
        serde_json::from_slice(&bytes).map_err(|error| CallError {
            status: None,
            unsent: false,
            timed_out: false,
            detail: error.to_string(),
        })
    }

    pub async fn get(&self, path: &str) -> Result<Value, CallError> {
        self.call(Method::GET, path, None).await
    }

    pub async fn post(&self, path: &str, body: &Value) -> Result<Value, CallError> {
        self.call(Method::POST, path, Some(body)).await
    }

    /// `verifyOpenCodeServerVersion`.
    async fn version(&self, launch: &Launch) -> Result<String, String> {
        let limit = probe_limit(&launch.env, "OPENCODE", HEALTH_TIMEOUT);
        let health = tokio::time::timeout(limit, self.get("/global/health"))
            .await
            .map_err(|_| TIMED_OUT.to_owned())?
            .map_err(|error| error.to_string())?;
        let version = health["version"]
            .as_str()
            .filter(|_| health["healthy"] == true)
            .ok_or("OpenCode server returned an invalid health response.")?;
        if !is_version(version) {
            return Err("OpenCode server returned an invalid version.".to_owned());
        }
        Ok(version.to_owned())
    }

    /// `event.subscribe`: events until the server ends the stream. A failed connection is tried
    /// again for as long as the receiver lives, as the SDK does. The second channel fires once
    /// the first connection was answered or failed.
    pub fn events(&self) -> (mpsc::UnboundedReceiver<Value>, oneshot::Receiver<()>) {
        let (events, receiver) = mpsc::unbounded_channel();
        let (answered, first) = oneshot::channel();
        let client = self.clone();
        tokio::spawn(async move {
            let mut answered = Some(answered);
            let mut stream = SseStream::default();
            let mut attempt = 0;
            loop {
                let mut request = client.request(Method::GET, "/event");
                if let Some(id) = &stream.last_id {
                    request = request.header("last-event-id", id);
                }
                let response = tokio::select! {
                    response = request.send() => response,
                    () = events.closed() => return,
                };
                if let Some(answered) = answered.take() {
                    let _ = answered.send(());
                }
                if let Ok(mut response) = response
                    && response.status().is_success()
                {
                    stream.buffer.clear();
                    loop {
                        let chunk = tokio::select! {
                            chunk = response.chunk() => chunk,
                            () = events.closed() => return,
                        };
                        match chunk {
                            Ok(Some(chunk)) => {
                                for event in stream.push(&chunk) {
                                    let _ = events.send(event);
                                }
                            }
                            Ok(None) => return,
                            Err(_) => break,
                        }
                    }
                }
                // The SDK never starts its backoff over.
                let delay = stream.retry.unwrap_or(SSE_RETRY) * 2u32.pow(attempt);
                attempt = (attempt + 1).min(4);
                tokio::select! {
                    () = tokio::time::sleep(delay.min(SSE_RETRY_MAX)) => {}
                    () = events.closed() => return,
                }
            }
        });
        (receiver, first)
    }
}

/// The SDK's reader of `text/event-stream` blocks.
#[derive(Default)]
struct SseStream {
    buffer: Vec<u8>,
    last_id: Option<String>,
    retry: Option<Duration>,
}

impl SseStream {
    fn push(&mut self, chunk: &[u8]) -> Vec<Value> {
        // A block ends with an empty line; only the new bytes and the one before can complete it.
        let mut from = self.buffer.len().saturating_sub(1);
        self.buffer
            .extend(chunk.iter().copied().filter(|byte| *byte != b'\r'));
        let mut events = Vec::new();
        let mut start = 0;
        while let Some(at) = self.buffer[from..]
            .windows(2)
            .position(|pair| pair == b"\n\n")
        {
            let end = from + at;
            let block = String::from_utf8_lossy(&self.buffer[start..end]).into_owned();
            events.extend(self.block(&block));
            start = end + 2;
            from = start;
        }
        self.buffer.drain(..start);
        events
    }

    fn block(&mut self, block: &str) -> Option<Value> {
        let mut data: Vec<&str> = Vec::new();
        for line in block.split('\n') {
            if let Some(text) = line.strip_prefix("data:") {
                data.push(text.trim_start());
            } else if let Some(id) = line.strip_prefix("id:") {
                self.last_id = Some(id.trim_start().to_owned());
            } else if let Some(retry) = line.strip_prefix("retry:") {
                self.retry = retry.trim().parse().ok().map(Duration::from_millis);
            }
        }
        (!data.is_empty())
            .then(|| serde_json::from_str(&data.join("\n")).ok())
            .flatten()
    }
}

/// A server a session (or the instance's helper) talks to.
pub struct Connection {
    pub client: Client,
    pub version: String,
    pub external: bool,
    process: Option<Process>,
}

impl Connection {
    /// The exit code of an owned server, once it exits.
    pub fn exited(&self) -> Option<watch::Receiver<Option<i32>>> {
        self.process.as_ref().map(|process| process.exited.clone())
    }

    pub fn is_running(&self) -> bool {
        self.process
            .as_ref()
            .is_none_or(|process| process.exited.borrow().is_none())
    }

    pub async fn close(&self) {
        if let Some(process) = &self.process {
            process.stop().await;
        }
    }
}

/// `connectToOpenCodeServer`: the configured server, else one started for this caller alone.
pub async fn connect(launch: &Launch, directory: &str) -> Result<Connection, String> {
    let configured = Some(launch.server_password.as_str()).filter(|password| !password.is_empty());
    if !launch.server_url.is_empty() {
        let client = Client::new(&launch.server_url, configured, directory)?;
        let version = client.version(launch).await?;
        return Ok(Connection {
            client,
            version,
            external: true,
            process: None,
        });
    }
    let password = configured
        .map(str::to_owned)
        .or_else(|| launch.env_value("OPENCODE_SERVER_PASSWORD"))
        .filter(|password| !password.is_empty())
        .unwrap_or_else(server::password);
    let process = server::start_process(launch, &[("OPENCODE_SERVER_PASSWORD", &password)]).await?;
    let ready = async {
        let client = Client::new(&process.url, Some(&password), directory)?;
        let version = client.version(launch).await?;
        Ok::<_, String>((client, version))
    }
    .await;
    match ready {
        Ok((client, version)) => Ok(Connection {
            client,
            version,
            external: false,
            process: Some(process),
        }),
        Err(error) => {
            process.stop().await;
            Err(error)
        }
    }
}

/// `parseOpenCodeModelSlug`: `provider/model`, split at the first slash.
pub fn parse_model(slug: &str) -> Option<(&str, &str)> {
    slug.trim()
        .split_once('/')
        .filter(|(provider, model)| !provider.is_empty() && !model.is_empty())
}

/// `toOpenCodeFileParts`: the attachments OpenCode reads itself, as `file://` parts.
pub fn file_parts(dir: &Path, attachments: &[Value]) -> Vec<Value> {
    const MAX_BYTES: u64 = 20 * 1024 * 1024;
    const IMAGES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];
    attachments
        .iter()
        .filter_map(|attachment| {
            if attachment["type"] == "file" && attachment["source"]["_tag"] == "pasted-text" {
                return None;
            }
            let mime = attachment["mimeType"].as_str()?;
            let kind = mime.trim().to_lowercase();
            let image = IMAGES.contains(&kind.as_str());
            if attachment["sizeBytes"].as_u64()? > MAX_BYTES
                || !(image || kind == "text/plain" || kind == "application/pdf")
            {
                return None;
            }
            let path = super::attachments::resolve_path(dir, attachment)?;
            // OpenCode inlines the file under `mime`; Anthropic rejects a type the bytes disprove.
            let sniffed = image.then(|| sniff(&path)).flatten().unwrap_or(mime);
            let url = url::Url::from_file_path(&path).ok()?;
            Some(
                json!({"type": "file", "mime": sniffed, "filename": attachment["name"],
                "url": url.as_str()}),
            )
        })
        .collect()
}

fn sniff(path: &Path) -> Option<&'static str> {
    use std::io::Read as _;
    let mut head = Vec::with_capacity(12);
    std::fs::File::open(path)
        .ok()?
        .take(12)
        .read_to_end(&mut head)
        .ok()?;
    super::attachments::image_mime_from_bytes(&head)
}

/// The instance's helper server (`OpenCodeServerOwner`), shared by its status probe, workspace
/// reads and text generation, and stopped 30 seconds after the last of them.
#[derive(Default)]
struct Helper {
    live: Option<Arc<Connection>>,
    borrowers: usize,
    generation: u64,
}

type Helpers = Mutex<HashMap<String, Arc<tokio::sync::Mutex<Helper>>>>;

fn helpers() -> &'static Helpers {
    static HELPERS: OnceLock<Helpers> = OnceLock::new();
    HELPERS.get_or_init(Helpers::default)
}

fn helper(instance_id: &str) -> Arc<tokio::sync::Mutex<Helper>> {
    lock(helpers())
        .entry(instance_id.to_owned())
        .or_default()
        .clone()
}

/// Runs `use_client` with the server's version, on the configured server or the instance's helper
/// server.
pub async fn with_client<T, F, Fut>(
    instance_id: &str,
    launch: &Launch,
    directory: &str,
    use_client: F,
) -> Result<T, String>
where
    F: FnOnce(Client, String) -> Fut,
    Fut: Future<Output = T>,
{
    if !launch.server_url.is_empty() {
        let connection = connect(launch, directory).await?;
        return Ok(use_client(connection.client, connection.version).await);
    }
    let shared = helper(instance_id);
    let connection = {
        let mut state = shared.lock().await;
        state.generation += 1;
        if state.live.as_ref().is_some_and(|live| !live.is_running())
            && let Some(dead) = state.live.take()
        {
            dead.close().await;
        }
        let connection = match &state.live {
            Some(live) => live.clone(),
            None => {
                let started = Arc::new(connect(launch, directory).await?);
                state.borrowers = 0;
                state.live = Some(started.clone());
                started
            }
        };
        state.borrowers += 1;
        connection
    };
    let result = use_client(connection.client.at(directory), connection.version.clone()).await;
    let mut state = shared.lock().await;
    if !state
        .live
        .as_ref()
        .is_some_and(|live| Arc::ptr_eq(live, &connection))
    {
        return Ok(result);
    }
    state.borrowers -= 1;
    state.generation += 1;
    let generation = state.generation;
    if state.borrowers == 0 {
        let shared = shared.clone();
        tokio::spawn(async move {
            tokio::time::sleep(server::IDLE_TTL).await;
            let mut state = shared.lock().await;
            if state.generation == generation
                && let Some(live) = state.live.take()
            {
                live.close().await;
            }
        });
    }
    Ok(result)
}

/// Server shutdown, or an instance's release: its helper server stops.
pub async fn close_helper(instance_id: Option<&str>) {
    let all: Vec<_> = lock(helpers())
        .iter()
        .filter(|(id, _)| instance_id.is_none_or(|wanted| *id == wanted))
        .map(|(_, helper)| helper.clone())
        .collect();
    for helper in all {
        let mut state = helper.lock().await;
        state.generation += 1;
        if let Some(live) = state.live.take() {
            live.close().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_blocks_survive_any_chunking() {
        let wire = "data: {\"type\":\"a\"}\n\nid: 7\nretry: 10\ndata: {\"type\":\ndata: \"b\"}\r\n\r\n: hi\n\n";
        for size in 1..wire.len() {
            let mut stream = SseStream::default();
            let events: Vec<Value> = wire
                .as_bytes()
                .chunks(size)
                .flat_map(|chunk| stream.push(chunk))
                .collect();
            assert_eq!(
                events,
                [json!({"type": "a"}), json!({"type": "b"})],
                "{size}"
            );
            assert_eq!(stream.last_id.as_deref(), Some("7"));
            assert_eq!(stream.retry, Some(Duration::from_millis(10)));
        }
    }
}
