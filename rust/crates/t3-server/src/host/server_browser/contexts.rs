//! `ServerBrowserContexts` (`apps/server/src/preview/ServerBrowserContexts.ts`): one browser for
//! private contexts, started when needed and closed when idle, and one per saved profile.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use futures_util::future::{BoxFuture, join_all};
use regex::Regex;
use serde_json::{Value, json};

use super::control::{Turn, start};
use super::failure::{Failure, Result};
use super::install::VERSION;
use super::lock;
use crate::browser::{Browser, Context, ContextOptions, LaunchOptions, Page, Session, Size};

pub const INCOGNITO: &str = "incognito";
pub const RENDER_SCALE: f64 = 2.0;
const VIEWPORT: Size = Size {
    width: 1280,
    height: 800,
};

type Executable = Box<dyn Fn() -> BoxFuture<'static, Result<PathBuf>> + Send + Sync>;
type Diagnose =
    Box<dyn Fn(PathBuf, crate::browser::Error) -> BoxFuture<'static, Failure> + Send + Sync>;
type Closed = Box<dyn Fn(&Arc<Context>) + Send + Sync>;

pub struct Options {
    pub profiles: PathBuf,
    pub executable: Executable,
    pub diagnose: Diagnose,
    /// Closes the shared browser once it has held no context for this long.
    pub idle: Duration,
    pub closed: Closed,
}

type Key = (String, Option<String>);
type Opening = Turn<Result<Arc<Context>>>;

#[derive(Default)]
struct State {
    contexts: HashMap<Key, (u64, Opening)>,
    clearing: HashMap<Key, (u64, Turn<Result<()>>)>,
    browser: Option<(u64, Turn<Result<Arc<Browser>>>)>,
    closing: Option<Turn>,
    /// Counts up whenever the idle clock starts over.
    idle: u64,
    opening: usize,
    next: u64,
}

pub struct Contexts {
    options: Options,
    state: Mutex<State>,
}

/// `T3CODE_SERVER_BROWSER_SANDBOX=0`: only the operator turns the sandbox off, never an error.
pub fn sandbox_disabled() -> bool {
    std::env::var_os("T3CODE_SERVER_BROWSER_SANDBOX").is_some_and(|value| value == "0")
}

fn closed() -> Failure {
    Failure::Other("The preview browser is closed.".into())
}

fn chrome_token(major: &str) -> String {
    format!("Chrome/{major}.0.0.0")
}

/// Chrome froze its user agent apart from the major version. A page's override never reaches its
/// workers, so the browser itself must name Chrome.
fn chrome_user_agent() -> Option<String> {
    let system = match std::env::consts::OS {
        "macos" => "Macintosh; Intel Mac OS X 10_15_7",
        "linux" => "X11; Linux x86_64",
        "windows" => "Windows NT 10.0; Win64; x64",
        _ => return None,
    };
    let major = VERSION.split('.').next()?;
    Some(format!(
        "Mozilla/5.0 ({system}) AppleWebKit/537.36 (KHTML, like Gecko) {} Safari/537.36",
        chrome_token(major)
    ))
}

/// The user agent and its client hints change together; sites block a mismatch.
fn identity(product: &str, user_agent: &str) -> Option<Value> {
    let version = Regex::new(r"^(?:Headless)?Chrome/(([0-9]+)[0-9.]*)").expect("valid pattern");
    let headless = Regex::new(r"HeadlessChrome/[0-9.]+").expect("valid pattern");
    let found = version.captures(product)?;
    let (full, major) = (&found[1], &found[2]);
    let brands = |name: &dyn Fn(&str) -> String| {
        json!([
            {"brand": "Chromium", "version": name(major)},
            {"brand": "Google Chrome", "version": name(major)},
            {"brand": "Not A(Brand", "version": name("99")},
        ])
    };
    let arch = std::env::consts::ARCH;
    let linux = std::env::consts::OS == "linux";
    Some(json!({
        "userAgent": headless.replace(user_agent, chrome_token(major)),
        "userAgentMetadata": {
            "brands": brands(&str::to_owned),
            "fullVersionList": brands(&|value| {
                if value == major { full.to_owned() } else { format!("{value}.0.0.0") }
            }),
            "platform": match std::env::consts::OS {
                "macos" => "macOS",
                "linux" => "Linux",
                "windows" => "Windows",
                _ => "Unknown",
            },
            "platformVersion": if linux { kernel_release() } else { String::new() },
            "architecture": if arch == "aarch64" || arch.starts_with("arm") { "arm" } else { "x86" },
            "bitness": if cfg!(target_pointer_width = "64") { "64" } else { "32" },
            "model": "",
            "mobile": false,
            "wow64": false,
        },
    }))
}

/// `os.release()`
fn kernel_release() -> String {
    std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|release| release.trim().to_owned())
        .unwrap_or_default()
}

pub async fn present_as_chrome(session: &Session) -> Result<()> {
    let version = session.send("Browser.getVersion", json!({})).await?;
    let text = |key: &str| version[key].as_str().unwrap_or_default();
    if let Some(identity) = identity(text("product"), text("userAgent")) {
        session
            .send("Emulation.setUserAgentOverride", identity)
            .await?;
    }
    Ok(())
}

impl Contexts {
    pub fn new(options: Options) -> Arc<Self> {
        Arc::new(Self {
            options,
            state: Mutex::default(),
        })
    }

    async fn launch_options(&self, profile: Option<PathBuf>) -> Result<LaunchOptions> {
        let executable = (self.options.executable)().await?;
        let mut args: Vec<String> = vec![
            "--disable-gpu".into(),
            format!("--force-device-scale-factor={RENDER_SCALE}"),
            "--disable-blink-features=AutomationControlled".into(),
        ];
        args.extend(chrome_user_agent().map(|agent| format!("--user-agent={agent}")));
        Ok(LaunchOptions {
            executable,
            args,
            env: None,
            sandbox: !sandbox_disabled(),
            profile,
            scope: Some("preview-browser"),
        })
    }

    async fn diagnosed<T>(
        &self,
        options: &LaunchOptions,
        launched: crate::browser::Result<T>,
    ) -> Result<T> {
        match launched {
            Ok(launched) => Ok(launched),
            Err(error) => Err((self.options.diagnose)(options.executable.clone(), error).await),
        }
    }

    fn shared_browser(self: &Arc<Self>) -> (u64, Turn<Result<Arc<Browser>>>) {
        let mut state = lock(&self.state);
        if let Some(browser) = &state.browser {
            return browser.clone();
        }
        state.next += 1;
        let id = state.next;
        let this = self.clone();
        let launched = start(
            async move {
                let launched = async {
                    let options = this.launch_options(None).await?;
                    let launched = Browser::launch(&options).await;
                    this.diagnosed(&options, launched).await
                };
                let launched = launched.await;
                match &launched {
                    Ok(browser) => {
                        let (this, browser) = (Arc::downgrade(&this), Arc::downgrade(browser));
                        tokio::spawn(async move {
                            if let Some(browser) = browser.upgrade() {
                                browser.disconnected_from().await;
                            }
                            forget_browser(&this, id);
                        });
                    }
                    Err(_) => forget_browser(&Arc::downgrade(&this), id),
                }
                launched
            },
            Err(closed()),
        );
        state.browser = Some((id, launched.clone()));
        (id, launched)
    }

    async fn shared_context(self: &Arc<Self>, options: ContextOptions) -> Result<Arc<Context>> {
        {
            let mut state = lock(&self.state);
            state.idle += 1;
            state.opening += 1;
        }
        let (id, launched) = self.shared_browser();
        let opened = async {
            let context = launched.await?.new_context(options).await?;
            let (this, ending) = (self.clone(), context.clone());
            tokio::spawn(async move {
                ending.closed().await;
                this.retire_when_idle(id);
            });
            Ok(context)
        }
        .await;
        lock(&self.state).opening -= 1;
        self.retire_when_idle(id);
        opened
    }

    fn retire_when_idle(self: &Arc<Self>, browser: u64) {
        let turn = {
            let mut state = lock(&self.state);
            if state.closing.is_some() || state.opening > 0 {
                return;
            }
            state.idle += 1;
            state.idle
        };
        let this = Arc::downgrade(self);
        let delay = self.options.idle;
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            if let Some(this) = this.upgrade() {
                this.retire(browser, turn).await;
            }
        });
    }

    async fn retire(&self, id: u64, turn: u64) {
        let launched = {
            let state = lock(&self.state);
            match &state.browser {
                Some((known, launched)) if *known == id && state.idle == turn => launched.clone(),
                _ => return,
            }
        };
        let Ok(browser) = launched.await else { return };
        {
            let mut state = lock(&self.state);
            let current = state
                .browser
                .as_ref()
                .is_some_and(|(known, _)| *known == id);
            if !current || state.opening > 0 || browser.context_count() > 0 {
                return;
            }
            // Forgotten first, so a request during the close launches a fresh browser.
            state.browser = None;
        }
        browser.close().await;
    }

    pub async fn context_for(
        self: &Arc<Self>,
        profile: &str,
        isolation: Option<String>,
    ) -> Result<Arc<Context>> {
        let key: Key = (profile.to_owned(), isolation);
        let known = lock(&self.state).contexts.get(&key).cloned();
        if let Some((id, known)) = known
            && let Ok(context) = known.await
            && context.is_closed()
        {
            // Its own cleanup has yet to run.
            self.forget(&key, id);
        }
        let opening = {
            let mut state = lock(&self.state);
            if state.closing.is_some() {
                return Err(closed());
            }
            if let Some((_, known)) = state.contexts.get(&key) {
                known.clone()
            } else {
                let cleared = state
                    .clearing
                    .get(&key)
                    .map(|(_, clearing)| clearing.clone());
                state.next += 1;
                let id = state.next;
                let (this, own) = (self.clone(), key.clone());
                let opening = start(
                    async move {
                        if let Some(cleared) = cleared {
                            let _ = cleared.await;
                        }
                        let opened = this.open(&own, id).await;
                        if opened.is_err() {
                            this.forget(&own, id);
                        }
                        opened
                    },
                    Err(closed()),
                );
                state.contexts.insert(key, (id, opening.clone()));
                opening
            }
        };
        opening.await
    }

    fn forget(&self, key: &Key, id: u64) {
        let mut state = lock(&self.state);
        if state
            .contexts
            .get(key)
            .is_some_and(|(known, _)| *known == id)
        {
            state.contexts.remove(key);
        }
    }

    fn is_closing(&self) -> bool {
        lock(&self.state).closing.is_some()
    }

    async fn open(self: &Arc<Self>, key: &Key, id: u64) -> Result<Arc<Context>> {
        if self.is_closing() {
            return Err(closed());
        }
        let (context, own_browser) = self.create(key).await?;
        let (this, ending, own) = (self.clone(), context.clone(), key.clone());
        tokio::spawn(async move {
            ending.closed().await;
            // A context does not keep its browser running; a profile's browser lives as long as it.
            drop(own_browser);
            this.forget(&own, id);
            (this.options.closed)(&ending);
        });
        for page in context.pages() {
            let _ = page.close().await;
        }
        if self.is_closing() {
            let _ = context.close().await;
            return Err(closed());
        }
        Ok(context)
    }

    /// The context, and the browser that belongs to it alone.
    async fn create(
        self: &Arc<Self>,
        (profile, isolation): &Key,
    ) -> Result<(Arc<Context>, Option<Arc<Browser>>)> {
        let options = ContextOptions {
            viewport: Some(VIEWPORT),
            scale: RENDER_SCALE,
            fonts: false,
        };
        if isolation.is_some() || profile == INCOGNITO {
            return Ok((self.shared_context(options).await?, None));
        }
        let folder = self.folder(profile);
        tokio::fs::create_dir_all(&folder)
            .await
            .map_err(|error| Failure::Other(error.to_string()))?;
        let launch = self.launch_options(Some(folder)).await?;
        let launched = Browser::launch_persistent(&launch, options).await;
        let (browser, context) = self.diagnosed(&launch, launched).await?;
        Ok((context, Some(browser)))
    }

    pub fn folder(&self, profile: &str) -> PathBuf {
        self.options
            .profiles
            .join(crate::host::preview::profile_folder(profile))
    }

    /// A page for the server's own use; its context goes with it.
    pub async fn scratch_page(self: &Arc<Self>) -> Result<Arc<Page>> {
        if self.is_closing() {
            return Err(closed());
        }
        let context = self
            .shared_context(ContextOptions {
                viewport: Some(Size {
                    width: 1280,
                    height: 720,
                }),
                scale: 1.0,
                fonts: false,
            })
            .await?;
        match context.new_page().await {
            Ok(page) => Ok(page),
            Err(error) => {
                let _ = context.close().await;
                Err(error.into())
            }
        }
    }

    /// Ends the profile's browser and removes what it stored.
    pub async fn clear_profile(self: &Arc<Self>, profile: &str) -> std::io::Result<()> {
        if profile == INCOGNITO {
            return Ok(());
        }
        let key: Key = (profile.to_owned(), None);
        let folder = self.folder(profile);
        let clearing = {
            let mut state = lock(&self.state);
            if let Some((_, clearing)) = state.clearing.get(&key) {
                clearing.clone()
            } else {
                let open = state.contexts.remove(&key);
                state.next += 1;
                let id = state.next;
                let (this, own, target) = (self.clone(), key.clone(), folder.clone());
                let clearing = start(
                    async move {
                        if let Some((_, open)) = open
                            && let Ok(context) = open.await
                        {
                            let _ = context.close().await;
                        }
                        let cleared = remove_all(&target)
                            .await
                            .map_err(|error| Failure::Other(error.to_string()));
                        let mut state = lock(&this.state);
                        if state
                            .clearing
                            .get(&own)
                            .is_some_and(|(known, _)| *known == id)
                        {
                            state.clearing.remove(&own);
                        }
                        cleared
                    },
                    Err(closed()),
                );
                state.clearing.insert(key, (id, clearing.clone()));
                clearing
            }
        };
        match clearing.await {
            Ok(()) => Ok(()),
            // The defect a client is told of names the system's own error.
            Err(_) => remove_all(&folder).await,
        }
    }

    pub fn close(self: &Arc<Self>) -> Turn {
        let mut state = lock(&self.state);
        if let Some(closing) = &state.closing {
            return closing.clone();
        }
        let clearing: Vec<_> = state
            .clearing
            .values()
            .map(|(_, work)| work.clone())
            .collect();
        let open: Vec<_> = state
            .contexts
            .values()
            .map(|(_, work)| work.clone())
            .collect();
        let this = self.clone();
        let closing = start(
            async move {
                let contexts = open.into_iter().map(|open| async move {
                    if let Ok(context) = open.await {
                        let _ = context.close().await;
                    }
                });
                tokio::join!(join_all(clearing), join_all(contexts));
                let browser = lock(&this.state).browser.clone();
                if let Some((_, browser)) = browser
                    && let Ok(browser) = browser.await
                {
                    browser.close().await;
                }
                lock(&this.state).contexts.clear();
            },
            (),
        );
        state.closing = Some(closing.clone());
        closing
    }
}

fn forget_browser(contexts: &Weak<Contexts>, id: u64) {
    if let Some(contexts) = contexts.upgrade() {
        let mut state = lock(&contexts.state);
        if state
            .browser
            .as_ref()
            .is_some_and(|(known, _)| *known == id)
        {
            state.browser = None;
        }
    }
}

/// `rm -rf`
async fn remove_all(folder: &std::path::Path) -> std::io::Result<()> {
    let removed = match tokio::fs::symlink_metadata(folder).await {
        Ok(entry) if entry.is_dir() => tokio::fs::remove_dir_all(folder).await,
        Ok(_) => tokio::fs::remove_file(folder).await,
        Err(error) => Err(error),
    };
    match removed {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_browser_names_chrome_in_its_agent_and_its_hints() {
        let named = identity(
            "HeadlessChrome/158.0.8127.88",
            "Mozilla/5.0 (X11; Linux x86_64) HeadlessChrome/158.0.8127.88 Safari/537.36",
        )
        .unwrap();
        assert_eq!(
            named["userAgent"],
            "Mozilla/5.0 (X11; Linux x86_64) Chrome/158.0.0.0 Safari/537.36"
        );
        let hints = &named["userAgentMetadata"];
        assert_eq!(
            hints["brands"][1],
            json!({"brand": "Google Chrome", "version": "158"})
        );
        assert_eq!(hints["fullVersionList"][0]["version"], "158.0.8127.88");
        assert_eq!(hints["fullVersionList"][2]["version"], "99.0.0.0");
        assert!(identity("Firefox/1", "").is_none());
    }
}
