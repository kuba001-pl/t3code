//! One headless Chrome per capture (`htmlRender/headlessChrome.ts`). Chrome reads no files; the
//! main frame stays on T3's page, whose `.localhost` name is a secure context, and everything
//! else loads through `PublicProxy`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::StreamExt as _;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt as _;
use tokio::sync::watch;

use super::Error;
use super::proxy::PublicProxy;
use crate::browser::{Connection, Session};

const MAX_CONSOLE_MESSAGES: usize = 20;
const MAX_CONSOLE_TEXT: usize = 500;
const VIEWPORT_HEIGHT: u32 = 800;
const MAX_CAPTURE_HEIGHT: u32 = 4000;
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(20);
const EXIT_TIMEOUT: Duration = Duration::from_secs(2);
const PAGE_ORIGIN: &str = "http://t3-page.localhost";
const PAGE_NAME: &str = "page.html";
const MEASURE_CONCURRENCY: usize = 3;
const OUTPUT_TAIL: usize = 2048;

/// Waits for fonts and two paints, so late layout is captured.
const SETTLE: &str = "document.fonts.ready.then(() => new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve(true)))))";
/// `scrollHeight` is never below the viewport's height; a shorter page is its root's box.
const MEASURE: &str = "(() => { const root = document.documentElement; return root.scrollHeight > root.clientHeight ? root.scrollHeight : root.getBoundingClientRect().height; })()";

pub struct Launch {
    pub executable: PathBuf,
    pub sandbox: bool,
}

/// What a page needs to be loaded: its HTML, and the theme it reads from the fragment.
pub struct Document {
    pub html: String,
    pub fragment: String,
}

pub struct Capture {
    pub png: Vec<u8>,
    pub content_height: u32,
    pub captured_height: u32,
    pub console: Vec<Value>,
}

fn failed(reason: impl Into<String>) -> Error {
    Error::Browser {
        reason: reason.into(),
        output: None,
    }
}

fn clip(text: &str) -> String {
    let mut units = 0;
    for (at, char) in text.char_indices() {
        units += char.len_utf16();
        if units > MAX_CONSOLE_TEXT {
            return format!("{}…", &text[..at]);
        }
    }
    text.to_owned()
}

fn message(level: &str, text: &str) -> Value {
    json!({"level": level, "text": text})
}

fn shown_value(value: &Value) -> String {
    if let Some(text) = value["value"].as_str() {
        return text.to_owned();
    }
    let described = value["description"].as_str().map(str::to_owned);
    described.unwrap_or_else(|| match value.get("value") {
        Some(value) => value.to_string(),
        None => value["type"].as_str().unwrap_or_default().to_owned(),
    })
}

fn console_message(method: &str, params: &Value) -> Option<(&'static str, String)> {
    match method {
        "Runtime.consoleAPICalled" => {
            let level = match params["type"].as_str()? {
                "log" | "debug" | "dir" | "dirxml" | "table" | "trace" => "log",
                "info" => "info",
                "warning" => "warning",
                "error" | "assert" => "error",
                _ => return None,
            };
            let shown: Vec<_> = params["args"].as_array()?.iter().map(shown_value).collect();
            Some((level, shown.join(" ")))
        }
        "Runtime.exceptionThrown" => {
            let details = &params["exceptionDetails"];
            let text = details["exception"]["description"]
                .as_str()
                .or(details["text"].as_str())?;
            Some(("error", text.to_owned()))
        }
        "Log.entryAdded" => {
            let entry = &params["entry"];
            let level = match entry["level"].as_str()? {
                "error" => "error",
                "warning" => "warning",
                _ => return None,
            };
            let text = entry["text"].as_str()?;
            let url = entry["url"].as_str().filter(|url| !url.is_empty());
            Some((
                level,
                url.map_or_else(|| text.to_owned(), |url| format!("{text} {url}")),
            ))
        }
        _ => None,
    }
}

struct Chrome {
    connection: Connection,
    pid: Option<u32>,
    exited: watch::Receiver<Option<ExitStatus>>,
    /// The end of what the browser wrote to stderr, once it is closed.
    output: watch::Receiver<Option<String>>,
    proxy: PublicProxy,
    _folder: tempfile::TempDir,
}

impl Drop for Chrome {
    fn drop(&mut self) {
        #[cfg(unix)]
        if self.exited.borrow().is_none()
            && let Some(pid) = self.pid.and_then(|pid| i32::try_from(pid).ok())
            && let Some(group) = rustix::process::Pid::from_raw(pid)
        {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
    }
}

#[cfg(unix)]
fn command(launch: &Launch, args: &[String]) -> tokio::process::Command {
    // Chrome reads commands on descriptor 3 and answers on 4; the shell moves the pipes there.
    let mut command = tokio::process::Command::new("/bin/sh");
    command
        .args(["-c", "exec \"$@\" 3<&0 4>&1 </dev/null >/dev/null", "sh"])
        .arg(&launch.executable)
        .args(args)
        .process_group(0);
    command
}

impl Chrome {
    #[cfg(not(unix))]
    async fn start(_launch: &Launch) -> Result<Self, Error> {
        Err(failed(
            "the browser cannot be started by this server on Windows yet",
        ))
    }

    #[cfg(unix)]
    async fn start(launch: &Launch) -> Result<Self, Error> {
        let folder = tempfile::Builder::new()
            .prefix("t3-html-preview-")
            .tempdir()
            .map_err(|_| failed("a temporary directory could not be created"))?;
        let proxy = PublicProxy::start()
            .await
            .map_err(|_| failed("the preview proxy could not start"))?;
        let mut args: Vec<String> = [
            "--headless=new",
            "--remote-debugging-pipe",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-gpu",
            "--hide-scrollbars",
            "--mute-audio",
            "--block-new-web-contents",
        ]
        .map(str::to_owned)
        .to_vec();
        args.push(format!("--proxy-server=socks5://127.0.0.1:{}", proxy.port));
        // Loopback would otherwise skip the proxy, and WebRTC would send UDP, which none carries.
        args.push("--proxy-bypass-list=<-loopback>".into());
        args.push("--force-webrtc-ip-handling-policy=disable_non_proxied_udp".into());
        if !launch.sandbox {
            args.push("--no-sandbox".into());
        }
        let profile = folder.path().join("profile");
        args.push(format!("--user-data-dir={}", profile.display()));
        args.push("about:blank".into());

        let unstarted = || failed("the browser could not be started");
        if rustix::fs::access(&launch.executable, rustix::fs::Access::EXEC_OK).is_err() {
            return Err(unstarted());
        }
        let mut child = command(launch, &args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| unstarted())?;
        let pid = child.id();
        let (Some(stdin), Some(stdout), Some(mut stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(unstarted());
        };
        let (written, output) = watch::channel(None);
        tokio::spawn(async move {
            let (mut tail, mut chunk) = (Vec::new(), [0; 4096]);
            while let Ok(read @ 1..) = stderr.read(&mut chunk).await {
                tail.extend_from_slice(&chunk[..read]);
                let extra = tail.len().saturating_sub(OUTPUT_TAIL);
                tail.drain(..extra);
            }
            written.send_replace(Some(String::from_utf8_lossy(&tail).into_owned()));
        });
        let (ended, exited) = watch::channel(None);
        tokio::spawn(async move {
            ended.send_replace(Some(child.wait().await.unwrap_or_default()));
        });
        Ok(Self {
            connection: Connection::over_pipe(stdout, stdin),
            pid,
            exited,
            output,
            proxy,
            _folder: folder,
        })
    }

    /// Why the browser went away. Its last words may still be on their way.
    async fn exit_error(&self) -> Error {
        const LAST_WORDS: Duration = Duration::from_secs(1);
        let (mut output, mut exited) = (self.output.clone(), self.exited.clone());
        let output = tokio::time::timeout(LAST_WORDS, output.wait_for(Option::is_some)).await;
        let output = output
            .ok()
            .and_then(|output| output.ok()?.clone())
            .unwrap_or_default();
        let status = tokio::time::timeout(LAST_WORDS, exited.wait_for(Option::is_some)).await;
        let status = status.ok().and_then(|status| *status.ok()?);
        let mut reason = "the browser exited unexpectedly".to_owned();
        if let Some(status) = status {
            if let Some(code) = status.code() {
                reason.push_str(&format!(" (exit code {code})"));
            }
            #[cfg(unix)]
            if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
                let name = rustix::process::Signal::from_named_raw(signal);
                let name = name.map_or_else(|| signal.to_string(), |name| format!("{name:?}"));
                let name = name.trim_start_matches("Signal::");
                reason.push_str(&format!(" (signal SIG{name})"));
            }
        }
        Error::Browser {
            reason,
            output: Some(output),
        }
    }

    async fn send(&self, session: &Session, method: &str, params: Value) -> Result<Value, Error> {
        match session.send(method, params).await {
            Ok(answer) => Ok(answer),
            Err(_) if self.connection.is_closed() => Err(self.exit_error().await),
            Err(_) => Err(failed(format!("{method} failed"))),
        }
    }

    /// Asks the browser to go and waits for it, as a confined one may miss signals.
    async fn close(self) {
        if !self.connection.is_closed() {
            let asked = self.connection.root().post("Browser.close", json!({}));
            let mut exited = self.exited.clone();
            let _ = tokio::time::timeout(EXIT_TIMEOUT, exited.wait_for(Option::is_some)).await;
            drop(asked);
        }
    }
}

#[derive(Default)]
struct Events {
    loaded: bool,
    console: Vec<Value>,
    omitted: usize,
}

struct Page<'a> {
    chrome: &'a Chrome,
    session: Session,
    target: String,
    width: u32,
    fragment: String,
    events: Arc<Mutex<Events>>,
    changed: watch::Receiver<()>,
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

impl<'a> Page<'a> {
    async fn open(
        chrome: &'a Chrome,
        context: &str,
        body: Arc<str>,
        fragment: &str,
        width: u32,
        appearance: &str,
    ) -> Result<Self, Error> {
        let root = chrome.connection.root();
        let created = chrome
            .send(
                &root,
                "Target.createTarget",
                json!({"url": "about:blank", "browserContextId": context}),
            )
            .await?;
        let target = text(&created, "targetId").to_owned();
        let attached = chrome
            .send(
                &root,
                "Target.attachToTarget",
                json!({"targetId": target, "flatten": true}),
            )
            .await?;
        let session = root.child(text(&attached, "sessionId"));
        let events = Arc::new(Mutex::new(Events::default()));
        let (change, changed) = watch::channel(());
        let (own, seen, main_frame) = (session.clone(), events.clone(), target.clone());
        session.listen(move |method, params| match method {
            "Page.loadEventFired" => {
                seen.lock().expect("page events").loaded = true;
                change.send_replace(());
            }
            "Fetch.requestPaused" => answer_request(&own, params, &main_frame, &body),
            _ => {
                let Some((level, text)) = console_message(method, params) else {
                    return;
                };
                let mut seen = seen.lock().expect("page events");
                if seen.console.len() >= MAX_CONSOLE_MESSAGES {
                    seen.omitted += 1;
                } else {
                    let text = text.replace(&format!("{PAGE_ORIGIN}/{PAGE_NAME}"), PAGE_NAME);
                    seen.console.push(message(level, &clip(&text)));
                }
            }
        });
        let page = Self {
            chrome,
            session,
            target,
            width,
            fragment: fragment.to_owned(),
            events,
            changed,
        };
        for (method, params) in [
            ("Page.enable", json!({})),
            ("Runtime.enable", json!({})),
            ("Log.enable", json!({})),
            (
                "Emulation.setEmulatedMedia",
                json!({"features": [{"name": "prefers-color-scheme", "value": appearance}]}),
            ),
            // A preview has no use for WebRTC, whose servers' names resolve outside the proxy.
            (
                "Page.addScriptToEvaluateOnNewDocument",
                json!({
                    "source": "delete window.RTCPeerConnection; delete window.webkitRTCPeerConnection;",
                    "runImmediately": true,
                }),
            ),
            (
                "Fetch.enable",
                json!({"patterns": [
                    {"urlPattern": format!("{PAGE_ORIGIN}/*")},
                    {"urlPattern": "*", "resourceType": "Document"},
                ]}),
            ),
            (
                "Emulation.setDeviceMetricsOverride",
                json!({
                    "width": width,
                    "height": VIEWPORT_HEIGHT,
                    "deviceScaleFactor": 1,
                    "mobile": false,
                }),
            ),
        ] {
            page.send(method, params).await?;
        }
        Ok(page)
    }

    async fn send(&self, method: &str, params: Value) -> Result<Value, Error> {
        self.chrome.send(&self.session, method, params).await
    }

    /// Loads the page and tells how high it is.
    async fn load(&self) -> Result<u32, Error> {
        self.events.lock().expect("page events").loaded = false;
        let url = format!("{PAGE_ORIGIN}/{PAGE_NAME}{}", self.fragment);
        let navigation = self.send("Page.navigate", json!({"url": url})).await?;
        if !text(&navigation, "errorText").is_empty() {
            return Err(failed("the page could not be opened"));
        }
        let mut changed = self.changed.clone();
        let loaded = async {
            while !self.events.lock().expect("page events").loaded {
                if changed.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        };
        tokio::select! {
            () = loaded => {}
            () = self.chrome.connection.closed() => return Err(self.chrome.exit_error().await),
        }
        self.send(
            "Runtime.evaluate",
            json!({"expression": SETTLE, "awaitPromise": true}),
        )
        .await?;
        let measured = self
            .send(
                "Runtime.evaluate",
                json!({"expression": MEASURE, "returnByValue": true}),
            )
            .await?;
        let height = measured["result"]["value"]
            .as_f64()
            .ok_or_else(|| failed("Runtime.evaluate returned an unexpected result"))?;
        Ok(height.max(0.0).ceil() as u32)
    }

    async fn screenshot(&self, height: u32) -> Result<Vec<u8>, Error> {
        let clip = json!({"x": 0, "y": 0, "width": self.width, "height": height, "scale": 1});
        let captured = self
            .send(
                "Page.captureScreenshot",
                json!({"format": "png", "captureBeyondViewport": true, "clip": clip}),
            )
            .await?;
        STANDARD
            .decode(text(&captured, "data"))
            .map_err(|_| failed("Page.captureScreenshot returned an unexpected result"))
    }

    fn console(&self) -> Vec<Value> {
        let events = self.events.lock().expect("page events");
        let mut console = events.console.clone();
        if events.omitted > 0 {
            let text = format!("{} more console messages were omitted.", events.omitted);
            console.push(message("warning", &text));
        }
        console
    }

    async fn close(self) {
        let root = self.chrome.connection.root();
        let _ = root
            .send("Target.closeTarget", json!({"targetId": self.target}))
            .await;
    }
}

/// T3's own page, and other sites in frames; the main frame goes nowhere else.
fn answer_request(session: &Session, params: &Value, main_frame: &str, body: &str) {
    let request = &params["requestId"];
    let url = text(&params["request"], "url");
    let url = url.split('#').next().unwrap_or_default();
    let own = url
        .strip_prefix(PAGE_ORIGIN)
        .and_then(|path| path.strip_prefix('/'));
    if own == Some(PAGE_NAME) {
        drop(session.post(
            "Fetch.fulfillRequest",
            json!({
                "requestId": request,
                "responseCode": 200,
                "responseHeaders": [{"name": "Content-Type", "value": "text/html; charset=utf-8"}],
                "body": body,
            }),
        ));
        return;
    }
    let other_site_frame =
        params["resourceType"] == "Document" && params["frameId"] != main_frame && own.is_none();
    if other_site_frame {
        drop(session.post("Fetch.continueRequest", json!({"requestId": request})));
    } else {
        drop(session.post(
            "Fetch.failRequest",
            json!({"requestId": request, "errorReason": "AccessDenied"}),
        ));
    }
}

/// Chrome's default context can hold up intercepted requests during a navigation.
async fn new_context(chrome: &Chrome) -> Result<String, Error> {
    let root = chrome.connection.root();
    let created = chrome
        .send(&root, "Target.createBrowserContext", json!({}))
        .await?;
    Ok(text(&created, "browserContextId").to_owned())
}

pub async fn capture(
    launch: &Launch,
    document: Document,
    width: u32,
    appearance: &str,
) -> Result<Capture, Error> {
    let body: Arc<str> = STANDARD.encode(&document.html).into();
    let chrome = Chrome::start(launch).await?;
    let captured = tokio::time::timeout(CAPTURE_TIMEOUT, async {
        let context = new_context(&chrome).await?;
        let fragment = &document.fragment;
        let page = Page::open(&chrome, &context, body, fragment, width, appearance).await?;
        let content_height = page.load().await?;
        let captured_height = content_height.clamp(1, MAX_CAPTURE_HEIGHT);
        let png = page.screenshot(captured_height).await?;
        let mut console = page.console();
        for (host, address) in chrome.proxy.fake_ip_hosts() {
            let note = format!(
                "DNS returned blocked 198.18.0.0/15 addresses, which may come from Clash or Mihomo fake-IP DNS. Inline the resource, add its host to fake-ip-filter, or switch DNS to redir-host. Affected host: {host} ({address})"
            );
            console.push(message("warning", &clip(&note)));
        }
        Ok(Capture {
            png,
            content_height,
            captured_height,
            console,
        })
    })
    .await;
    chrome.close().await;
    captured.unwrap_or_else(|_| {
        Err(failed(format!(
            "the page did not finish loading within {} seconds",
            CAPTURE_TIMEOUT.as_secs()
        )))
    })
}

/// How high the page is at each width. Each is a load of its own, as a page may only lay itself
/// out while it loads.
pub async fn measure(
    launch: &Launch,
    document: Document,
    widths: &[u32],
    limit: Duration,
) -> Result<HashMap<u32, u32>, Error> {
    let body: Arc<str> = STANDARD.encode(&document.html).into();
    let chrome = Chrome::start(launch).await?;
    let measured = tokio::time::timeout(limit, async {
        let context = new_context(&chrome).await?;
        let (chrome, context, fragment) = (&chrome, &context, &document.fragment);
        let loads: Vec<_> = widths
            .iter()
            .map(|width| {
                let (width, body) = (*width, body.clone());
                async move {
                    let page = Page::open(chrome, context, body, fragment, width, "dark").await?;
                    let height = page.load().await;
                    page.close().await;
                    Ok::<_, Error>((width, height?))
                }
            })
            .collect();
        let mut loads = futures_util::stream::iter(loads).buffer_unordered(MEASURE_CONCURRENCY);
        let mut heights = HashMap::new();
        while let Some(height) = loads.next().await {
            let (width, height) = height?;
            heights.insert(width, height);
        }
        Ok(heights)
    })
    .await;
    chrome.close().await;
    measured.unwrap_or_else(|_| {
        Err(failed(format!(
            "measuring took longer than {} seconds",
            limit.as_secs()
        )))
    })
}
