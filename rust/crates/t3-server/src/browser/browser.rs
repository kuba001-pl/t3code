//! The browser itself: its contexts, the pages the browser opens in them, and their downloads.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{OnceCell, watch};

use super::connection::{Connection, Session, lock};
use super::error::{Error, Result};
use super::launch::{LaunchOptions, Process, start};
use super::page::{Page, PageEvent, Size, resume};

#[derive(Debug, Clone, Copy)]
pub struct ContextOptions {
    /// `None` leaves pages at the size their window has.
    pub viewport: Option<Size>,
    pub scale: f64,
    /// Gives pages the fonts Chrome with a window would use.
    pub fonts: bool,
}

/// Pages that share cookies and storage, apart from other contexts.
pub struct Context {
    browser: Weak<Browser>,
    /// `None` for the profile the browser itself was started with.
    id: Option<String>,
    pub(super) options: ContextOptions,
    closed: watch::Sender<bool>,
}

struct Known {
    contexts: HashMap<String, Arc<Context>>,
    default: Option<Arc<Context>>,
    pages: HashMap<String, Arc<Page>>,
    downloads: HashMap<String, Arc<Download>>,
}

pub struct Browser {
    pub(super) connection: Connection,
    process: Option<Process>,
    downloads: Option<PathBuf>,
    user_agent: String,
    second: OnceCell<Session>,
    known: Mutex<Known>,
    /// Set after the pages and contexts learned that they are gone.
    ended: watch::Sender<bool>,
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

impl Browser {
    async fn begin(
        connection: Connection,
        process: Option<Process>,
        default: Option<ContextOptions>,
    ) -> Result<Arc<Self>> {
        let root = connection.root();
        let version = root.send("Browser.getVersion", json!({})).await?;
        let user_agent = text(&version["userAgent"]).to_owned();
        let headless = user_agent.contains("Headless");
        let browser = Arc::new_cyclic(|browser| Self {
            downloads: process.as_ref().map(|process| process.downloads.clone()),
            connection: connection.clone(),
            process,
            user_agent,
            second: OnceCell::new(),
            known: Mutex::new(Known {
                contexts: HashMap::new(),
                default: default.map(|options| {
                    Arc::new(Context {
                        browser: browser.clone(),
                        id: None,
                        options: ContextOptions {
                            fonts: headless,
                            ..options
                        },
                        closed: watch::Sender::new(false),
                    })
                }),
                pages: HashMap::new(),
                downloads: HashMap::new(),
            }),
            ended: watch::Sender::new(false),
        });
        let weak = Arc::downgrade(&browser);
        root.listen(move |method, params| {
            if let Some(browser) = weak.upgrade() {
                browser.receive(method, params);
            }
        });
        let weak = Arc::downgrade(&browser);
        let ending = connection.clone();
        tokio::spawn(async move {
            ending.closed().await;
            if let Some(browser) = weak.upgrade() {
                browser.disconnected();
            }
        });
        let attached = root.post(
            "Target.setAutoAttach",
            json!({"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true}),
        );
        let context = lock(&browser.known).default.clone();
        let Some(context) = context else {
            attached.await?;
            return Ok(browser);
        };
        let downloads = context.allow_downloads(&browser);
        attached.await?;
        root.send("Target.getTargetInfo", json!({})).await?;
        downloads.await?;
        let pages: Vec<_> = lock(&browser.known).pages.values().cloned().collect();
        for page in pages {
            // A page that closed while starting is no reason to give up on the browser.
            let _ = page.ready().await;
        }
        Ok(browser)
    }

    pub async fn launch(options: &LaunchOptions) -> Result<Arc<Self>> {
        let (connection, process) = start(options)
            .await
            .map_err(|error| error.named("browserType.launch"))?;
        Self::begin(connection, Some(process), None).await
    }

    /// Starts a browser that keeps its profile in `options.profile`.
    pub async fn launch_persistent(
        options: &LaunchOptions,
        context: ContextOptions,
    ) -> Result<(Arc<Self>, Arc<Context>)> {
        let named = |error: Error| error.named("browserType.launchPersistentContext");
        let (connection, process) = start(options).await.map_err(named)?;
        let browser = Self::begin(connection, Some(process), Some(context))
            .await
            .map_err(named)?;
        let context = lock(&browser.known)
            .default
            .clone()
            .ok_or_else(Error::closed)?;
        Ok((browser, context))
    }

    /// Joins a browser that someone else runs, over its DevTools address.
    pub async fn connect(endpoint: &str, timeout: Duration) -> Result<Arc<Self>> {
        let connecting = async {
            let url = if endpoint.starts_with("ws") {
                endpoint.to_owned()
            } else {
                socket_url(endpoint).await?
            };
            let connection = Connection::over_socket(&url).await?;
            let options = ContextOptions {
                viewport: None,
                scale: 1.0,
                fonts: false,
            };
            Self::begin(connection, None, Some(options)).await
        };
        tokio::time::timeout(timeout, connecting)
            .await
            .unwrap_or_else(|_| {
                Err(Error::new(
                    super::error::Kind::Timeout,
                    format!("Timeout {}ms exceeded.", timeout.as_millis()),
                ))
            })
            .map_err(|error| error.named("browserType.connectOverCDP"))
    }

    pub fn is_connected(&self) -> bool {
        !self.connection.is_closed()
    }

    /// Resolves once the browser is gone and its pages know it.
    pub async fn disconnected_from(&self) {
        let _ = self.ended.subscribe().wait_for(|ended| *ended).await;
    }

    pub fn context_count(&self) -> usize {
        lock(&self.known).contexts.len()
    }

    pub(super) fn platform(&self) -> &'static str {
        if self.user_agent.contains("Windows") {
            "win"
        } else if self.user_agent.contains("Macintosh") {
            "mac"
        } else {
            "linux"
        }
    }

    /// A session with a target through a browser session apart from the one that drives pages.
    pub(super) async fn attach(&self, target: &str) -> Result<Session> {
        let second = self
            .second
            .get_or_try_init(|| self.connection.browser_session())
            .await?;
        let answer = second
            .send(
                "Target.attachToTarget",
                json!({"targetId": target, "flatten": true}),
            )
            .await?;
        let session = second.child(text(&answer["sessionId"]));
        session.on_close(|| {});
        Ok(session)
    }

    pub async fn new_context(self: &Arc<Self>, options: ContextOptions) -> Result<Arc<Context>> {
        let named = |error: Error| error.named("browser.newContext");
        let answer = self
            .connection
            .root()
            .send(
                "Target.createBrowserContext",
                json!({"disposeOnDetach": true}),
            )
            .await
            .map_err(named)?;
        let id = text(&answer["browserContextId"]).to_owned();
        let context = Arc::new(Context {
            browser: Arc::downgrade(self),
            id: Some(id.clone()),
            options: ContextOptions {
                fonts: self.user_agent.contains("Headless"),
                ..options
            },
            closed: watch::Sender::new(false),
        });
        context.allow_downloads(self).await.map_err(named)?;
        lock(&self.known).contexts.insert(id, context.clone());
        Ok(context)
    }

    pub async fn close(&self) {
        match &self.process {
            Some(process) => process.close(&self.connection).await,
            None => self.connection.close(),
        }
        self.disconnected_from().await;
    }

    fn receive(self: &Arc<Self>, method: &str, params: &Value) {
        match method {
            "Target.attachedToTarget" => self.target_attached(params),
            "Target.detachedFromTarget" => {
                let page = lock(&self.known).pages.remove(text(&params["targetId"]));
                if let Some(page) = page {
                    page.did_close();
                } else {
                    self.connection.root().end_child(text(&params["sessionId"]));
                }
            }
            "Browser.downloadWillBegin" => self.download_begins(params),
            "Browser.downloadProgress" => {
                let outcome = match text(&params["state"]) {
                    "completed" => Ok(()),
                    "canceled" => Err("canceled".to_owned()),
                    _ => return,
                };
                let download = lock(&self.known).downloads.remove(text(&params["guid"]));
                if let Some(download) = download {
                    download.finish(outcome);
                }
            }
            _ => {}
        }
    }

    fn target_attached(self: &Arc<Self>, params: &Value) {
        let info = &params["targetInfo"];
        let kind = text(&info["type"]);
        if kind == "browser" {
            return;
        }
        let session = self.connection.root().child(text(&params["sessionId"]));
        let target = text(&info["targetId"]);
        let (context, opener) = {
            let known = lock(&self.known);
            (
                known
                    .contexts
                    .get(text(&info["browserContextId"]))
                    .or(known.default.as_ref())
                    .cloned(),
                info["openerId"]
                    .as_str()
                    .and_then(|opener| known.pages.get(opener).cloned()),
            )
        };
        match (kind, context) {
            ("page", Some(context)) => {
                let page = Page::attach(self, context, session, target, opener.as_ref());
                lock(&self.known).pages.insert(target.to_owned(), page);
            }
            ("service_worker", Some(_)) => resume(&session),
            _ => {
                tokio::spawn(async move { session.detach().await });
            }
        }
    }

    fn download_begins(self: &Arc<Self>, params: &Value) {
        let Some(folder) = &self.downloads else {
            return;
        };
        let frame = text(&params["frameId"]);
        let pages: Vec<_> = lock(&self.known).pages.values().cloned().collect();
        let Some(page) = pages.into_iter().find(|page| page.has_frame(frame)) else {
            return;
        };
        page.begins_download();
        let shown = if page.is_ready() {
            Some(page)
        } else {
            page.opener
                .as_ref()
                .and_then(Weak::upgrade)
                .filter(|opener| opener.is_ready())
        };
        let Some(page) = shown else { return };
        let id = text(&params["guid"]).to_owned();
        let download = Arc::new(Download {
            path: folder.join(&id),
            url: text(&params["url"]).to_owned(),
            name: text(&params["suggestedFilename"]).to_owned(),
            context: page.context().id.clone(),
            outcome: watch::Sender::new(None),
        });
        lock(&self.known).downloads.insert(id, download.clone());
        page.emit(PageEvent::Download(DownloadHandle(download)));
    }

    fn end_downloads(&self, of: Option<&str>) {
        let ended: Vec<_> = {
            let mut known = lock(&self.known);
            let ids: Vec<String> = known
                .downloads
                .iter()
                .filter(|(_, download)| download.context.as_deref() == of)
                .map(|(id, _)| id.clone())
                .collect();
            ids.iter()
                .filter_map(|id| known.downloads.remove(id))
                .collect()
        };
        for download in ended {
            download.finish(Err(Error::closed().message));
        }
    }

    fn disconnected(self: &Arc<Self>) {
        let (pages, contexts, downloads) = {
            let mut known = lock(&self.known);
            let mut contexts: Vec<_> = std::mem::take(&mut known.contexts).into_values().collect();
            contexts.extend(known.default.clone());
            (
                std::mem::take(&mut known.pages),
                contexts,
                std::mem::take(&mut known.downloads),
            )
        };
        for page in pages.into_values() {
            page.did_close();
        }
        for download in downloads.into_values() {
            download.finish(Err(Error::closed().message));
        }
        for context in contexts {
            context.closed.send_replace(true);
        }
        self.ended.send_replace(true);
    }
}

async fn socket_url(endpoint: &str) -> Result<String> {
    let other = |error: &dyn std::fmt::Display| Error::other(error.to_string());
    let mut url = url::Url::parse(endpoint).map_err(|error| other(&error))?;
    let folder = url.path().trim_end_matches('/').to_owned();
    url.set_path(&format!("{folder}/json/version/"));
    let response = reqwest::Client::builder()
        .no_proxy()
        .build()
        .map_err(|error| other(&error))?
        .get(url.clone())
        .send()
        .await
        .map_err(|error| other(&error))?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(Error::other(format!(
            "Unexpected status {} when connecting to {url}.\n\
             This does not look like a DevTools server, try connecting via ws://.",
            response.status().as_u16()
        )));
    }
    let answer: Value = response.json().await.map_err(|error| other(&error))?;
    Ok(text(&answer["webSocketDebuggerUrl"]).to_owned())
}

impl Context {
    fn params(&self, mut params: Value) -> Value {
        if let Some(id) = &self.id {
            params["browserContextId"] = json!(id);
        }
        params
    }

    fn allow_downloads(&self, browser: &Browser) -> impl Future<Output = Result<()>> + use<> {
        let mut params = self.params(json!({"behavior": "allowAndName", "eventsEnabled": true}));
        let answer = browser.downloads.as_ref().map(|folder| {
            params["downloadPath"] = json!(folder);
            browser
                .connection
                .root()
                .post("Browser.setDownloadBehavior", params)
        });
        async move {
            match answer {
                Some(answer) => answer.await.map(drop),
                None => Ok(()),
            }
        }
    }

    fn browser(&self) -> Result<Arc<Browser>> {
        self.browser.upgrade().ok_or_else(Error::closed)
    }

    pub fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }

    /// Resolves once the context is gone.
    pub async fn closed(&self) {
        let _ = self.closed.subscribe().wait_for(|closed| *closed).await;
    }

    pub fn pages(self: &Arc<Self>) -> Vec<Arc<Page>> {
        let Ok(browser) = self.browser() else {
            return Vec::new();
        };
        let known = lock(&browser.known);
        known
            .pages
            .values()
            .filter(|page| Arc::ptr_eq(page.context(), self) && page.is_ready())
            .cloned()
            .collect()
    }

    pub async fn new_page(self: &Arc<Self>) -> Result<Arc<Page>> {
        let opened = async {
            let browser = self.browser()?;
            if self.is_closed() {
                return Err(Error::closed());
            }
            let answer = browser
                .connection
                .root()
                .send(
                    "Target.createTarget",
                    self.params(json!({"url": "about:blank"})),
                )
                .await?;
            let page = lock(&browser.known)
                .pages
                .get(text(&answer["targetId"]))
                .cloned()
                .ok_or_else(Error::closed)?;
            page.ready().await?;
            Ok(page)
        };
        opened
            .await
            .map_err(|error| error.named("browserContext.newPage"))
    }

    /// Lets every site in the context write to the clipboard without asking.
    pub async fn allow_clipboard_write(&self) -> Result<()> {
        self.browser()?
            .connection
            .root()
            .send(
                "Browser.grantPermissions",
                self.params(json!({"permissions": ["clipboardSanitizedWrite"]})),
            )
            .await
            .map_err(|error| error.named("browserContext.grantPermissions"))?;
        Ok(())
    }

    pub async fn close(&self) -> Result<()> {
        let Ok(browser) = self.browser() else {
            return Ok(());
        };
        if self.is_closed() {
            return Ok(());
        }
        let Some(id) = &self.id else {
            browser.close().await;
            return Ok(());
        };
        let disposed = browser
            .connection
            .root()
            .send(
                "Target.disposeBrowserContext",
                json!({"browserContextId": id}),
            )
            .await;
        if disposed.is_err() && browser.is_connected() {
            return disposed
                .map(drop)
                .map_err(|error| error.named("browserContext.close"));
        }
        browser.end_downloads(Some(id));
        let pages: Vec<_> = {
            let mut known = lock(&browser.known);
            known.contexts.remove(id);
            let left: Vec<String> = known
                .pages
                .iter()
                .filter(|(_, page)| std::ptr::eq(Arc::as_ptr(page.context()), self))
                .map(|(target, _)| target.clone())
                .collect();
            left.iter()
                .filter_map(|target| known.pages.remove(target))
                .collect()
        };
        for page in pages {
            page.did_close();
        }
        self.closed.send_replace(true);
        Ok(())
    }
}

struct Download {
    path: PathBuf,
    url: String,
    name: String,
    context: Option<String>,
    outcome: watch::Sender<Option<std::result::Result<(), String>>>,
}

impl Download {
    fn finish(&self, outcome: std::result::Result<(), String>) {
        self.outcome
            .send_if_modified(|known| known.is_none() && known.replace(outcome).is_none());
    }

    async fn finished(&self) -> std::result::Result<(), String> {
        let mut outcome = self.outcome.subscribe();
        let outcome = outcome.wait_for(Option::is_some).await;
        match outcome {
            Ok(outcome) => outcome.clone().unwrap_or(Ok(())),
            Err(_) => Err(Error::closed().message),
        }
    }
}

/// A file a page gave to the browser. The browser writes it to a folder of its own.
pub struct DownloadHandle(Arc<Download>);

impl DownloadHandle {
    pub fn url(&self) -> &str {
        &self.0.url
    }

    pub fn suggested_filename(&self) -> &str {
        &self.0.name
    }

    /// Waits for the end of the download and says why it did not arrive.
    pub async fn failure(&self) -> Option<String> {
        self.0.finished().await.err()
    }

    pub async fn save_as(&self, path: &Path) -> Result<()> {
        let saved = async {
            self.0.finished().await.map_err(Error::other)?;
            if let Some(folder) = path.parent() {
                tokio::fs::create_dir_all(folder)
                    .await
                    .map_err(|error| Error::other(error.to_string()))?;
            }
            tokio::fs::copy(&self.0.path, path)
                .await
                .map_err(|error| Error::other(error.to_string()))
        };
        saved
            .await
            .map(drop)
            .map_err(|error| error.named("download.saveAs"))
    }

    pub async fn delete(&self) {
        if self.0.finished().await.is_ok() {
            let _ = tokio::fs::remove_file(&self.0.path).await;
        }
    }
}
