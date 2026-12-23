//! One tab of the server's browser: its page, what it reports, its dialogs and its end.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::watch;

use super::control::{Chain, SessionControl, Turn, start};
use super::failure::{Failure, Result};
use super::files::{Chooser, Download};
use super::recording::Recording;
use super::refs::Refs;
use super::text::{console_text, cut_text, is_app_link, net_error, prefix, reported_url};
use super::text::{truncate_title, without_data_payload};
use super::viewer::Viewer;
use super::{Key, RENDER_SCALE, ServerBrowser, lock, pdf, scripts};
use crate::browser::{self, Dialog, Lifecycle, Page, PageEvent, Request, Session, Size};
use crate::time::now_iso;

pub const NAVIGATION_TIMEOUT: Duration = Duration::from_secs(15);
const DIAGNOSTICS: usize = 200;
const ACTIONS: usize = 50;
const ABORTED_NAVIGATION_WAIT: Duration = Duration::from_secs(5);
pub const CLOSE_GRACE: Duration = Duration::from_secs(5);
const UNATTACHED: Size = Size {
    width: 1280,
    height: 800,
};

pub enum Answer {
    Page(Dialog),
    /// A paused request that asks for a sign-in.
    Auth {
        request: String,
    },
}

pub struct PendingDialog {
    pub id: String,
    pub auth_challenge: Option<String>,
    pub kind: String,
    pub message: String,
    pub default: String,
    answer: Answer,
}

#[derive(Default)]
pub struct DialogResponse {
    pub accept: bool,
    pub prompt: Option<String>,
    pub auth_challenge: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
}

pub struct AbortedNavigation {
    pub url: String,
    pub generation: u64,
}

pub struct State {
    pub used: Instant,
    pub viewers: Vec<Arc<Viewer>>,
    pub console: VecDeque<Value>,
    pub network: VecDeque<Value>,
    pub actions: VecDeque<Value>,
    pub downloads: Vec<Download>,
    pub chooser: Option<Arc<Chooser>>,
    pub dialog: Option<Arc<PendingDialog>>,
    pub setting: Value,
    color_scheme: String,
    zoom: f64,
    pub loading: bool,
    pub load_error: Option<Arc<Value>>,
    /// The renderer crash this page died of, or the one the page it replaced died of.
    pub crash: Option<Value>,
    /// What Reload loads after a crash; the reported address is shortened.
    pub crashed_url: Option<String>,
    pub closing: bool,
    pub recording: Option<Arc<Recording>>,
    pub recording_starts: usize,
    pub initial_navigation: Option<Turn<Result<()>>>,
    pub pending_initial_url: Option<String>,
    pub generation: u64,
    pub stopped_generation: Option<u64>,
    /// The world of the document whose title is watched, and the title it is to change from.
    title_watch: Option<(i64, String)>,
    last_report: Option<Value>,
    pub aborted: Option<AbortedNavigation>,
    /// How many captures want the screencasts still.
    pub capturing: usize,
    /// When the last copy or cut key was acknowledged; the next one starts after it.
    pub copy_keyed_until: u64,
    pub frame_sessions: Vec<(String, Session)>,
    /// Sessions with frames of other processes, for reading what they hide.
    pub reader_sessions: Vec<(String, Session)>,
}

pub struct Tab {
    pub server: Arc<ServerBrowser>,
    pub thread_id: String,
    pub tab_id: String,
    pub page: Arc<Page>,
    pub cdp: Session,
    pub control: SessionControl,
    pub refs: Arc<Refs>,
    pub isolated: bool,
    pub profile_id: Option<String>,
    pub opener: Option<String>,
    pub created: Instant,
    state: Mutex<State>,
    /// One capture at a time, in the order they were asked for.
    pub capture: tokio::sync::Mutex<()>,
    /// Reads of copied text, in key order and outside the input queue.
    pub copies: Chain,
    pub choosers: Chain,
    /// Counts sign-in prompts; each holds the navigation that met it.
    prompts: watch::Sender<u64>,
    /// Counts dialogs; an action that met one goes on without its answer.
    pub dialogs: watch::Sender<u64>,
    /// Counts snapshots, so one that failed is not taken again over a newer one.
    pub snapshots: AtomicU64,
    /// Counts viewers that joined, and the tab's end.
    pub joined: watch::Sender<u64>,
}

/// What a tab that failed to open leaves behind.
pub enum Opened {
    Context(Arc<browser::Context>),
    Page(Arc<Page>),
}

impl Opened {
    pub async fn close(self) {
        let _ = match self {
            Self::Context(context) => context.close().await,
            Self::Page(page) => page.close().await,
        };
    }
}

/// A popup its opener already shows, waiting for its tab.
pub struct Adopted {
    pub page: Arc<Page>,
    pub opener: String,
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value[key].as_str()
}

fn push_bounded(entries: &mut VecDeque<Value>, entry: Value, limit: usize) {
    entries.push_back(entry);
    if entries.len() > limit {
        entries.pop_front();
    }
}

pub fn fixed_size(setting: &Value) -> Option<Size> {
    let side = |key: &str| u32::try_from(setting[key].as_u64()?).ok();
    Some(Size {
        width: side("width")?,
        height: side("height")?,
    })
}

impl Tab {
    pub fn state(&self) -> std::sync::MutexGuard<'_, State> {
        lock(&self.state)
    }

    pub fn key(&self) -> Key {
        (self.thread_id.clone(), self.tab_id.clone())
    }

    /// The tab as the table of previews names it.
    pub fn named(&self) -> Value {
        json!({"threadId": self.thread_id, "tabId": self.tab_id})
    }

    pub fn viewers(&self) -> Vec<Arc<Viewer>> {
        self.state().viewers.clone()
    }

    pub fn is_visible(&self) -> bool {
        !self.state().viewers.is_empty()
    }

    pub fn controller(&self) -> Option<Arc<Viewer>> {
        let controller = self.control.controller()?;
        self.viewers()
            .into_iter()
            .find(|viewer| viewer.id == controller)
    }

    /// Sets the tab up on a page of its own, or on the popup `adopted`.
    pub async fn open(
        server: &Arc<ServerBrowser>,
        snapshot: &Value,
        opened: &mut Vec<Opened>,
        crashed_url: Option<String>,
    ) -> Result<Arc<Self>> {
        let key = super::key_of(snapshot);
        let adopted = lock(&server.tables).adopted.remove(&key);
        server.previews.mark_headless(snapshot);
        let owner = text(snapshot, "automationOwner").map(str::to_owned);
        let profile_id = text(snapshot, "profileId").map(str::to_owned);
        let isolated = adopted.is_none()
            && ((owner.is_some() && profile_id.is_none())
                || profile_id.as_deref() == Some(super::contexts::INCOGNITO));
        let context = match &adopted {
            Some(adopted) => adopted.page.context().clone(),
            None => {
                let isolation = isolated.then(|| format!("{}\0{}", key.0, key.1));
                let profile = profile_id.as_deref().unwrap_or("default");
                server.contexts.context_for(profile, isolation).await?
            }
        };
        if isolated {
            opened.push(Opened::Context(context.clone()));
        }
        if adopted
            .as_ref()
            .is_some_and(|adopted| adopted.page.is_closed())
        {
            return Err(Failure::Other("The popup closed before it opened.".into()));
        }
        context.allow_clipboard_write().await?;
        let page = match &adopted {
            Some(adopted) => adopted.page.clone(),
            None => context.new_page().await?,
        };
        opened.push(Opened::Page(page.clone()));
        let cdp = page.new_session().await?;
        let refs = Arc::new(Refs::default());
        let revoked = refs.clone();
        let crash =
            (adopted.is_none() && snapshot["navStatus"]["_tag"] == "LoadFailed").then(|| {
                let failed = &snapshot["navStatus"];
                json!({
                    "url": failed["url"],
                    "code": failed["code"],
                    "description": failed["description"],
                })
            });
        let setting = snapshot
            .get("viewport")
            .filter(|setting| setting.is_object())
            .cloned()
            .unwrap_or_else(|| json!({"_tag": "fill"}));
        let tab = Arc::new(Self {
            server: server.clone(),
            thread_id: key.0.clone(),
            tab_id: key.1.clone(),
            page: page.clone(),
            cdp: cdp.clone(),
            control: SessionControl::new(owner, move || revoked.revoke()),
            refs,
            isolated,
            profile_id,
            opener: adopted.as_ref().map(|adopted| adopted.opener.clone()),
            created: Instant::now(),
            state: Mutex::new(State {
                used: Instant::now(),
                viewers: Vec::new(),
                console: VecDeque::new(),
                network: VecDeque::new(),
                actions: VecDeque::new(),
                downloads: Vec::new(),
                chooser: None,
                dialog: None,
                setting: setting.clone(),
                color_scheme: "system".into(),
                zoom: 1.0,
                loading: false,
                load_error: None,
                crash,
                crashed_url,
                closing: false,
                recording: None,
                recording_starts: 0,
                initial_navigation: None,
                pending_initial_url: None,
                generation: 0,
                stopped_generation: None,
                title_watch: None,
                last_report: None,
                aborted: None,
                capturing: 0,
                copy_keyed_until: 0,
                frame_sessions: Vec::new(),
                reader_sessions: Vec::new(),
            }),
            capture: tokio::sync::Mutex::new(()),
            copies: Chain::default(),
            choosers: Chain::default(),
            prompts: watch::Sender::new(0),
            dialogs: watch::Sender::new(0),
            snapshots: AtomicU64::new(0),
            joined: watch::Sender::new(0),
        });
        let weak = Arc::downgrade(&tab);
        cdp.listen(move |method, params| {
            if let Some(tab) = weak.upgrade() {
                tab.heard(method, params);
            }
        });
        pdf::install(&cdp).await?;
        // A popup's first request precedes this, so its hints still name the headless browser.
        super::contexts::present_as_chrome(&cdp).await?;
        super::files::record_copies(&cdp).await?;
        page.set_viewport(fixed_size(&setting).unwrap_or(UNATTACHED))
            .await?;
        tab.apply_rendering(snapshot).await?;
        let own = tab.clone();
        page.on_event(move |_, event| own.on_event(event));
        page.intercept_choosers(true).await;
        if adopted.is_some() {
            // Its frames may have loaded before the tab listened.
            for frame in page.frames() {
                tab.record_frame_copies(frame);
            }
        }
        if !server.publish(&tab) {
            tab.control.close();
            return Err(Failure::TabNotFound);
        }
        if page.is_closed() {
            tab.drop_from(true, false);
        }
        let nav_url = text(&snapshot["navStatus"], "url").unwrap_or_default();
        if adopted.is_some() {
            // Popups navigate on their own and can finish loading before the tab listens.
            let own = tab.clone();
            tokio::spawn(async move {
                let loaded = own
                    .page
                    .wait_for_load_state(Lifecycle::Load, NAVIGATION_TIMEOUT)
                    .await;
                if loaded.is_ok() {
                    own.report_loaded().await;
                }
            });
        }
        if snapshot["navStatus"]["_tag"] == "Loading"
            && (adopted.is_none() || pdf::is_asset(nav_url))
        {
            tab.navigate_first(nav_url, adopted.is_some());
        }
        Ok(tab)
    }

    fn navigate_first(self: &Arc<Self>, url: &str, adopted: bool) {
        {
            let mut state = self.state();
            state.loading = true;
            state.pending_initial_url = url::Url::parse(url).ok().map(|mut url| {
                url.set_fragment(None);
                url.to_string()
            });
        }
        let (tab, url) = (self.clone(), url.to_owned());
        let navigation = start(
            async move {
                let page = tab.page.clone();
                tab.settle_on_auth(async move {
                    let navigated = if adopted && page.url() == url {
                        page.reload(Lifecycle::Commit, NAVIGATION_TIMEOUT).await
                    } else {
                        page.goto(&url, Lifecycle::Commit, NAVIGATION_TIMEOUT).await
                    };
                    navigated.map(drop).map_err(|error| {
                        Failure::from(error).into_operation(Some(NAVIGATION_TIMEOUT.as_millis()))
                    })
                })
                .await
            },
            Err(Failure::TabNotFound),
        );
        self.state().initial_navigation = Some(navigation.clone());
        if self.control.agent_id().is_some() {
            self.control
                .track(start(async move { drop(navigation.await) }, ()));
        }
    }

    /// What T3's own session with the page is told.
    fn heard(self: &Arc<Self>, method: &str, params: &Value) {
        match method {
            "Fetch.authRequired" => self.request_auth(params),
            "Runtime.bindingCalled" if params["name"] == scripts::TITLE_BINDING => {
                self.title_changed(params["executionContextId"].as_i64().unwrap_or_default());
            }
            // Only another document sends this; a select's handle dies with its document.
            "Page.frameNavigated" if params["frame"]["parentId"].is_null() => {
                for viewer in self.viewers() {
                    viewer.withdraw_select_menu();
                }
            }
            _ => {}
        }
    }

    fn on_event(self: &Arc<Self>, event: PageEvent) {
        match event {
            PageEvent::Request(request) => self.requested(&request),
            PageEvent::RequestFailed { request, error } => self.request_failed(&request, &error),
            PageEvent::Response {
                request,
                url,
                status,
            } => {
                let entry = json!({
                    "url": without_data_payload(&url),
                    "method": request.method,
                    "status": status,
                    "failed": false,
                    "timestamp": now_iso(),
                });
                push_bounded(&mut self.state().network, entry, DIAGNOSTICS);
            }
            PageEvent::Console(message) => {
                let said = console_text(&message.text, message.has_arguments);
                let entry = json!({
                    "level": message.kind,
                    "text": prefix(&said, 2000),
                    "timestamp": now_iso(),
                });
                push_bounded(&mut self.state().console, entry, DIAGNOSTICS);
            }
            PageEvent::Load => {
                {
                    let mut state = self.state();
                    state.pending_initial_url = None;
                    state.loading = false;
                }
                self.report_when_loaded();
            }
            PageEvent::Navigated(frame) => {
                self.refs.revoke();
                self.check_chooser();
                let main = self.page.main_frame().as_deref() == Some(&frame);
                // Navigations within a document fire no load event.
                if main && !self.state().loading {
                    self.report_when_loaded();
                }
                self.record_frame_copies(frame);
            }
            PageEvent::FrameDetached(_) => self.refs.revoke(),
            PageEvent::Dialog(dialog) => self.dialog_opened(dialog),
            PageEvent::Download(download) => {
                let tab = self.clone();
                tokio::spawn(async move { tab.save_download(download).await });
            }
            PageEvent::FileChooser(chooser) => {
                let tab = self.clone();
                drop(
                    self.choosers
                        .push(async move { tab.offer_chooser(chooser).await }),
                );
            }
            PageEvent::Popup(popup) => {
                let tab = self.clone();
                tokio::spawn(async move { tab.adopt_popup(popup).await });
            }
            PageEvent::Close => self.drop_from(true, false),
            PageEvent::Crash => self.reopen_after_crash(),
        }
    }

    fn is_main_navigation(&self, request: &Request) -> bool {
        request.is_navigation && request.frame.is_some() && request.frame == self.page.main_frame()
    }

    fn requested(self: &Arc<Self>, request: &Arc<Request>) {
        if !self.is_main_navigation(request) {
            return;
        }
        // Chromium aborts an app link's request and keeps the page, so it is no navigation, but a
        // redirect into one ends the navigation that led there.
        if is_app_link(&request.url) {
            let from = request.redirected_from.as_ref();
            let generation = from.map_or(0, |from| from.mark.load(Ordering::Relaxed));
            if generation > 0 {
                self.settle_aborted(generation, &request.url, None);
            }
            return;
        }
        let (sign_in, stopped) = {
            let mut state = self.state();
            // The first request can arrive after Stop has already settled its navigation.
            let stopped = state.pending_initial_url.as_deref() == Some(&request.url)
                && state.stopped_generation == Some(state.generation);
            state.pending_initial_url = None;
            state.generation += 1;
            request.mark.store(state.generation, Ordering::Relaxed);
            state.aborted = None;
            // A new navigation abandons a pending sign-in, whose request is still paused.
            let sign_in = state.dialog.take_if(|dialog| dialog.kind == "auth");
            state.loading = true;
            state.load_error = None;
            state.crash = None;
            state.crashed_url = None;
            if stopped {
                state.stopped_generation = Some(state.generation);
            }
            (sign_in, stopped.then_some(state.generation))
        };
        if let Some(sign_in) = sign_in {
            self.dismiss(sign_in);
            self.broadcast_control();
        }
        if let Some(generation) = stopped {
            self.settle_stopped(generation);
            return;
        }
        self.report(json!({
            "_tag": "Loading",
            "url": reported_url(&request.url),
            "title": "",
        }));
    }

    fn request_failed(self: &Arc<Self>, request: &Arc<Request>, error: &str) {
        let entry = json!({
            "url": without_data_payload(&request.url),
            "method": request.method,
            "status": null,
            "failed": true,
            "errorText": error,
            "timestamp": now_iso(),
        });
        push_bounded(&mut self.state().network, entry, DIAGNOSTICS);
        if is_app_link(&request.url) || !self.is_main_navigation(request) {
            return;
        }
        // Newer navigations own the status.
        let generation = request.mark.load(Ordering::Relaxed);
        let stopped = {
            let state = self.state();
            if generation != state.generation {
                return;
            }
            state.stopped_generation == Some(generation)
        };
        if error.contains("ERR_ABORTED") {
            // Usually a download, whose own event settles the status.
            if stopped {
                self.settle_stopped(generation);
            } else {
                self.await_download(generation, request.url.clone());
            }
            return;
        }
        let (code, description) = net_error(error);
        let url = reported_url(&request.url);
        {
            let mut state = self.state();
            state.loading = false;
            state.load_error = Some(Arc::new(
                json!({"url": url, "code": code, "description": description}),
            ));
        }
        self.report(json!({
            "_tag": "LoadFailed",
            "url": url,
            "title": "",
            "code": code,
            "description": description,
        }));
    }

    fn await_download(self: &Arc<Self>, generation: u64, url: String) {
        self.state().aborted = Some(AbortedNavigation {
            url: url.clone(),
            generation,
        });
        let tab = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::time::sleep(ABORTED_NAVIGATION_WAIT).await;
            let Some(tab) = tab.upgrade() else { return };
            {
                let mut state = tab.state();
                let waited = state
                    .aborted
                    .take_if(|aborted| aborted.generation == generation);
                if waited.is_none() || state.closing {
                    return;
                }
            }
            tab.settle_aborted(generation, &url, None);
        });
    }

    pub fn settle_stopped(self: &Arc<Self>, generation: u64) {
        {
            let mut state = self.state();
            if state.generation != generation || !state.loading {
                return;
            }
            state.aborted = None;
            state.loading = false;
        }
        if self.page.url() == "about:blank" {
            self.report(json!({"_tag": "Idle"}));
        } else {
            self.report_when_loaded();
        }
    }

    pub fn settle_aborted(self: &Arc<Self>, generation: u64, url: &str, offered: Option<Value>) {
        {
            let mut state = self.state();
            if state.generation != generation {
                return;
            }
            state.loading = false;
        }
        if self.page.url() != "about:blank" {
            self.report_when_loaded();
            return;
        }
        let mut status = json!({
            "_tag": "LoadFailed",
            "url": reported_url(url),
            "title": "",
            "code": -3,
            "description": "ERR_ABORTED",
        });
        if let Some(offered) = offered {
            status["download"] = offered;
        }
        self.report(status);
    }

    /// Tells clients where the tab is, once the browser says how far back and forward it goes.
    fn report(self: &Arc<Self>, nav_status: Value) {
        let (generation, load_error) = {
            let state = self.state();
            (state.generation, state.load_error.clone())
        };
        let tab = self.clone();
        self.cdp
            .then("Page.getNavigationHistory", json!({}), move |history| {
                let history = history.unwrap_or_default();
                let index = history["currentIndex"].as_u64().unwrap_or_default();
                let count = history["entries"].as_array().map_or(0, Vec::len) as u64;
                let mut input = tab.named();
                {
                    let mut state = tab.state();
                    // A status the dead page still had under way must not replace the crash.
                    if state.crash.is_some() {
                        return;
                    }
                    let same = same_error(state.load_error.as_ref(), load_error.as_ref());
                    if nav_status["_tag"] == "Success" && (state.generation != generation || !same)
                    {
                        return;
                    }
                    input["navStatus"] = nav_status;
                    input["canGoBack"] = json!(index > 0);
                    input["canGoForward"] = json!(index + 1 < count);
                    if state.last_report.as_ref() == Some(&input) {
                        return;
                    }
                    state.last_report = Some(input.clone());
                }
                let _ = tab.server.previews.report_status(&input, true);
            });
    }

    pub fn report_when_loaded(self: &Arc<Self>) {
        let tab = self.clone();
        tokio::spawn(async move { tab.report_loaded().await });
    }

    async fn report_loaded(self: &Arc<Self>) {
        let url = self.page.url();
        // Chromium's own error page loads after the failure and must not clear it.
        if url == "about:blank" || url.starts_with("chrome-error://") {
            return;
        }
        let (generation, load_error) = {
            let state = self.state();
            (state.generation, state.load_error.clone())
        };
        let title = self.page.title().await;
        let title = truncate_title(&title).to_owned();
        {
            let state = self.state();
            if state.generation != generation
                || !same_error(state.load_error.as_ref(), load_error.as_ref())
                || state.loading
                || self.page.url() != url
            {
                return;
            }
        }
        self.report(json!({"_tag": "Success", "url": reported_url(&url), "title": title}));
        self.watch_title(title).await;
    }

    /// A title change fires no event, so one watch per document reports the next one.
    async fn watch_title(&self, title: String) {
        let world = async {
            let world = scripts::isolated_world(&self.cdp, None, scripts::TITLE_WORLD).await?;
            // Without `Runtime.enable`, a binding reaches only the worlds that exist by then.
            self.cdp
                .send(
                    "Runtime.addBinding",
                    json!({
                        "name": scripts::TITLE_BINDING,
                        "executionContextName": scripts::TITLE_WORLD,
                    }),
                )
                .await?;
            Ok::<_, browser::Error>(world)
        };
        let Ok(world) = world.await else { return };
        let watch = (world, title);
        {
            let mut state = self.state();
            if state.title_watch.as_ref() == Some(&watch) {
                return;
            }
            state.title_watch = Some(watch.clone());
        }
        let watching = self
            .cdp
            .send(
                "Runtime.evaluate",
                json!({"contextId": world, "expression": scripts::title_change(&watch.1)}),
            )
            .await
            .is_ok_and(|answer| answer["exceptionDetails"].is_null());
        if !watching {
            self.state().title_watch.take_if(|known| *known == watch);
        }
    }

    fn title_changed(self: &Arc<Self>, world: i64) {
        {
            let mut state = self.state();
            if state
                .title_watch
                .take_if(|(known, _)| *known == world)
                .is_none()
            {
                return;
            }
            // A dropped tab's page can still change its title while it unloads.
            if state.closing || state.load_error.is_some() {
                return;
            }
        }
        self.report_when_loaded();
    }

    /// The page's size in its own pixels, which zoom shrinks.
    pub fn layout_size(&self) -> Option<Size> {
        let size = self.page.viewport()?;
        let zoom = self.state().zoom;
        let side = |side: u32| ((f64::from(side) / zoom).round() as u32).max(1);
        Some(Size {
            width: side(size.width),
            height: side(size.height),
        })
    }

    pub async fn apply_zoom(&self) -> Result<()> {
        let (Some(size), Some(layout)) = (self.page.viewport(), self.layout_size()) else {
            return Ok(());
        };
        let zoom = self.state().zoom;
        #[expect(clippy::float_cmp, reason = "exactly the value set for no zoom")]
        if zoom == 1.0 {
            self.page.set_viewport(size).await?;
            return Ok(());
        }
        self.cdp
            .send(
                "Emulation.setDeviceMetricsOverride",
                json!({
                    "width": layout.width,
                    "height": layout.height,
                    "deviceScaleFactor": RENDER_SCALE * zoom,
                    "mobile": false,
                }),
            )
            .await?;
        Ok(())
    }

    pub fn broadcast_viewport(&self) {
        if let Some(size) = self.layout_size().filter(|_| !self.state().closing) {
            for viewer in self.viewers() {
                viewer.tell(json!({
                    "type": "viewport",
                    "width": size.width,
                    "height": size.height,
                }));
            }
        }
    }

    pub async fn apply_setting(&self, setting: Value) -> Result<()> {
        let size = fixed_size(&setting);
        self.state().setting = setting;
        let latest = self
            .viewers()
            .iter()
            .filter_map(|viewer| viewer.requested_size())
            .max_by_key(|(order, _)| *order)
            .map(|(_, size)| size);
        self.page
            .set_viewport(size.or(latest).unwrap_or(UNATTACHED))
            .await?;
        self.apply_zoom().await?;
        self.broadcast_viewport();
        Ok(())
    }

    pub async fn apply_rendering(&self, snapshot: &Value) -> Result<()> {
        let scheme = text(snapshot, "colorScheme").unwrap_or("system");
        let changed = {
            let mut state = self.state();
            let changed = state.color_scheme != scheme;
            scheme.clone_into(&mut state.color_scheme);
            changed
        };
        if changed {
            let scheme = if scheme == "system" { "" } else { scheme };
            self.page
                .emulate_media(|media| scheme.clone_into(&mut media.color_scheme))
                .await?;
        }
        let zoom = snapshot["zoomFactor"].as_f64().unwrap_or(1.0);
        let changed = {
            let mut state = self.state();
            let changed = (state.zoom - zoom).abs() > 0.0;
            state.zoom = zoom;
            changed
        };
        if changed {
            self.apply_zoom().await?;
            self.broadcast_viewport();
        }
        Ok(())
    }

    /// The dialog as agents see it.
    pub fn dialog_status(&self) -> Value {
        let state = self.state();
        let Some(dialog) = &state.dialog else {
            return Value::Null;
        };
        let mut status = json!({
            "type": dialog.kind,
            "message": cut_text(&dialog.message, 4000),
            "defaultValue": cut_text(&dialog.default, 4000),
        });
        if let Some(challenge) = &dialog.auth_challenge {
            status["authChallengeId"] = json!(challenge);
        }
        status
    }

    pub fn broadcast_control(&self) {
        let mut dialog = self.dialog_status();
        if let Some(id) = self.state().dialog.as_ref().map(|dialog| dialog.id.clone())
            && let Value::Object(fields) = &mut dialog
        {
            fields.shift_insert(0, "dialogId".into(), json!(id));
        }
        let controller = self.control.controller();
        let generation = self.control.generation();
        for viewer in self.viewers() {
            let who = match &controller {
                Some(controller) if *controller == viewer.id => "you",
                Some(_) => "another-viewer",
                None if self.control.agent_id().is_some() => "agent",
                None => "unclaimed",
            };
            viewer.tell(json!({
                "type": "control",
                "canOperate": viewer.can_operate,
                "controller": who,
                "generation": generation,
                "dialog": dialog,
            }));
        }
    }

    fn dialog_opened(self: &Arc<Self>, dialog: Dialog) {
        let before = {
            let mut state = self.state();
            // Closing is already decided, so an unsaved-changes guard must not keep the page.
            if state.closing && dialog.kind == "beforeunload" {
                tokio::spawn(async move { dialog.accept(None).await });
                return;
            }
            state.dialog.replace(Arc::new(PendingDialog {
                id: uuid::Uuid::new_v4().to_string(),
                auth_challenge: None,
                kind: dialog.kind.clone(),
                message: dialog.message.clone(),
                default: dialog.default.clone(),
                answer: Answer::Page(dialog),
            }))
        };
        if let Some(sign_in) = before.filter(|dialog| dialog.kind == "auth") {
            self.dismiss(sign_in);
        }
        self.broadcast_control();
        self.dialogs.send_modify(|dialogs| *dialogs += 1);
    }

    fn dismiss(self: &Arc<Self>, dialog: Arc<PendingDialog>) {
        let tab = self.clone();
        tokio::spawn(async move { tab.answer(&dialog, &DialogResponse::default()).await });
    }

    /// Credentials go straight to the browser; they are never stored or reported.
    async fn answer(
        &self,
        dialog: &PendingDialog,
        response: &DialogResponse,
    ) -> browser::Result<()> {
        match &dialog.answer {
            Answer::Page(page) if response.accept => page.accept(response.prompt.as_deref()).await,
            Answer::Page(page) => page.dismiss().await,
            Answer::Auth { request } => {
                let answer = if response.accept {
                    json!({
                        "response": "ProvideCredentials",
                        "username": response.username.as_deref().unwrap_or_default(),
                        "password": response.password.as_deref().unwrap_or_default(),
                    })
                } else {
                    json!({"response": "CancelAuth"})
                };
                self.cdp
                    .send(
                        "Fetch.continueWithAuth",
                        json!({"requestId": request, "authChallengeResponse": answer}),
                    )
                    .await
                    .map(drop)
            }
        }
    }

    pub async fn resolve_dialog(&self, response: DialogResponse) -> Result<()> {
        let dialog = {
            let mut state = self.state();
            let Some(dialog) = state.dialog.clone() else {
                return Err(Failure::Other("No dialog is pending.".into()));
            };
            if dialog.auth_challenge != response.auth_challenge {
                return Err(Failure::Other(
                    "The browser dialog has changed. Read its current status before responding."
                        .into(),
                ));
            }
            // A wrong password is challenged again at once, and an abandoned request cannot be
            // answered.
            if dialog.kind == "auth" {
                state.dialog = None;
            }
            dialog
        };
        let is_pending = |known: &mut Arc<PendingDialog>| Arc::ptr_eq(known, &dialog);
        let answered = self.answer(&dialog, &response).await;
        let gone = {
            let mut state = self.state();
            if answered.is_ok() {
                state.dialog.take_if(is_pending);
            }
            !state
                .dialog
                .as_ref()
                .is_some_and(|known| Arc::ptr_eq(known, &dialog))
        };
        if gone {
            self.refs.revoke();
            self.broadcast_control();
        }
        Ok(answered?)
    }

    fn request_auth(self: &Arc<Self>, params: &Value) {
        let request = params["requestId"].as_str().unwrap_or_default().to_owned();
        let challenge = &params["authChallenge"];
        let realm = challenge["realm"].as_str().unwrap_or_default();
        let dialog = Arc::new(PendingDialog {
            id: uuid::Uuid::new_v4().to_string(),
            auth_challenge: Some(uuid::Uuid::new_v4().to_string()),
            kind: "auth".into(),
            message: format!(
                "{}{} asks you to sign in.{}",
                if challenge["source"] == "Proxy" {
                    "The proxy "
                } else {
                    ""
                },
                challenge["origin"].as_str().unwrap_or_default(),
                if realm.is_empty() {
                    String::new()
                } else {
                    format!(" It says: {realm}")
                }
            ),
            default: String::new(),
            answer: Answer::Auth { request },
        });
        {
            let mut state = self.state();
            // Only one dialog can be answered at a time.
            if state.closing || state.dialog.is_some() {
                drop(state);
                self.dismiss(dialog);
                return;
            }
            state.dialog = Some(dialog);
        }
        self.broadcast_control();
        self.prompts.send_modify(|prompts| *prompts += 1);
    }

    /// A sign-in prompt holds its navigation, so waiting for one ends when the prompt shows.
    pub async fn settle_on_auth(&self, work: impl Future<Output = Result<()>>) -> Result<()> {
        let mut prompts = self.prompts.subscribe();
        tokio::select! {
            done = work => done,
            _ = prompts.changed() => Ok(()),
        }
    }

    pub fn has_sign_in(&self) -> bool {
        self.state()
            .dialog
            .as_ref()
            .is_some_and(|dialog| dialog.kind == "auth")
    }

    pub fn has_dialog(&self) -> bool {
        self.state().dialog.is_some()
    }

    /// Notes what the agent did, and how it went, for snapshots.
    pub async fn acting<T>(&self, action: &str, run: impl Future<Output = Result<T>>) -> Result<T> {
        let id = uuid::Uuid::new_v4().to_string();
        let event = json!({
            "id": id,
            "action": action,
            "status": "running",
            "startedAt": now_iso(),
        });
        push_bounded(&mut self.state().actions, event, ACTIONS);
        let result = run.await;
        let mut state = self.state();
        if let Some(event) = state.actions.iter_mut().find(|event| event["id"] == *id) {
            event["status"] = json!(if result.is_ok() {
                "succeeded"
            } else {
                "failed"
            });
            event["completedAt"] = json!(now_iso());
            if let Err(failure) = &result {
                let message = failure.message();
                event["error"] = json!(message.split('\n').next());
            }
        }
        result
    }

    /// Takes the tab out of the browser. Its page may still object to nothing.
    pub fn drop_from(self: &Arc<Self>, close_session: bool, reopening: bool) {
        if !self.server.forget(self) {
            return;
        }
        let (dialog, crashed, recording, viewers) = {
            let mut state = self.state();
            state.closing = true;
            state.aborted = None;
            (
                state.dialog.is_some(),
                state.crash.is_some(),
                state.recording.clone(),
                state.viewers.clone(),
            )
        };
        self.joined.send_modify(|joined| *joined += 1);
        let reconnect = reopening && !close_session && !self.server.is_session_closed(self);
        for viewer in viewers {
            viewer.end(reconnect);
        }
        self.control.close();
        let tab = self.clone();
        tokio::spawn(async move {
            // A crashed page never answers `beforeunload`, and a pending dialog blocks it.
            let polite = !dialog && !crashed;
            if !tab.page.is_closed() {
                if !polite || tab.page.close_politely().await.is_err() {
                    let _ = tab.page.close().await;
                }
                // One that never finishes unloading would outlive its tab.
                if tokio::time::timeout(CLOSE_GRACE, tab.page.closed())
                    .await
                    .is_err()
                {
                    let _ = tab.page.close().await;
                }
            }
            if tab.isolated {
                let _ = tab.page.context().close().await;
            }
        });
        if let Some(recording) = recording {
            tokio::spawn(async move { recording.encoder.close().await });
        }
        let folder = self.download_folder();
        tokio::spawn(async move { tokio::fs::remove_dir_all(folder).await });
        if close_session {
            let server = self.server.clone();
            let (thread, tab) = (self.thread_id.clone(), self.tab_id.clone());
            tokio::spawn(async move { server.close_tabs(&thread, Some(&tab)).await });
        }
    }

    /// A crashed page cannot be loaded again, so a fresh one takes over its tab.
    fn reopen_after_crash(self: &Arc<Self>) {
        if !self.server.has(self) {
            return;
        }
        let crash = json!({
            "url": reported_url(&self.page.url()),
            "code": -2,
            "description": "Page crashed",
        });
        self.state().crash = Some(crash.clone());
        let tab = self.clone();
        // Reserved before the dead page leaves, so a lookup in between waits for its replacement.
        self.server.reopen(self, async move {
            // The table must name the crash before a new page reads it, or it would load again.
            let mut status = tab.named();
            status["navStatus"] = json!({
                "_tag": "LoadFailed",
                "url": crash["url"],
                "title": "",
                "code": crash["code"],
                "description": crash["description"],
            });
            status["canGoBack"] = json!(false);
            status["canGoForward"] = json!(false);
            let _ = tab.server.previews.report_status(&status, true);
            tab.drop_from(false, true);
            // A context that is still closing would take the new page down with it.
            if tab.isolated {
                let _ = tab.page.context().close().await;
            }
            let snapshot = tab
                .server
                .previews
                .find(&tab.named())
                .filter(|snapshot| snapshot["runtime"] == "server")
                .ok_or(Failure::TabNotFound)?;
            let reopened = tab.server.create_tab(&snapshot, Some(tab.page.url())).await;
            if let Err(error) = &reopened {
                eprintln!(
                    "server preview tab failed to reopen after a crash: {}",
                    error.message()
                );
            }
            reopened
        });
    }

    async fn adopt_popup(self: Arc<Self>, popup: Arc<Page>) {
        if self.state().closing {
            let _ = popup.close().await;
            return;
        }
        let url = popup.url();
        let controller = self.controller();
        let agent = self.control.agent_id().map(str::to_owned);
        let mut input = json!({"threadId": self.thread_id});
        let scheme = url.split(':').next().unwrap_or_default();
        if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
            input["url"] = json!(url);
        }
        input["runtime"] = json!("server");
        if let Some(profile) = &self.profile_id {
            input["profileId"] = json!(profile);
        }
        input["colorScheme"] = json!(self.state().color_scheme);
        input["openerTabId"] = json!(self.tab_id);
        if let Some(agent) = &agent {
            input["automationOwner"] = json!(agent);
            input["reveal"] = json!(false);
        }
        let adopted = Adopted {
            page: popup.clone(),
            opener: self.tab_id.clone(),
        };
        match self.server.open_tab(input, Some(adopted), false).await {
            Ok(tab) => {
                if agent.is_none()
                    && let Some(controller) = controller
                {
                    controller.tell(json!({"type": "popup", "tabId": tab.tab_id}));
                }
            }
            Err(_) => {
                let _ = popup.close().await;
            }
        }
    }
}

fn same_error(left: Option<&Arc<Value>>, right: Option<&Arc<Value>>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => Arc::ptr_eq(left, right),
        (None, None) => true,
        _ => false,
    }
}
