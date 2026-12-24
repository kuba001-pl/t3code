//! One page of the browser: its frames, sessions and what it reports. The browser's messages
//! change this state in order; operations wait on it.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use serde_json::{Value, json};
use tokio::sync::watch;

use super::chromium::{Browser, Context, DownloadHandle};
use super::connection::{Session, lock};
use super::dom::Element;
use super::error::{Error, Kind, Result};
use super::frames::{Change, Lifecycle, ScriptContext, Tree, World};
use super::input::Input;

const FONTS: &str = include_str!("../../assets/browser/fonts.json");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

/// A request the page made.
#[derive(Debug)]
pub struct Request {
    pub url: String,
    pub method: String,
    pub frame: Option<String>,
    pub is_navigation: bool,
    pub redirected_from: Option<Arc<Request>>,
    /// For the page's listener to remember a request by.
    pub mark: AtomicU64,
}

#[derive(Debug, Clone)]
pub struct ConsoleMessage {
    pub kind: String,
    pub text: String,
    /// Messages of the browser itself carry none.
    pub has_arguments: bool,
    pub url: String,
    pub line: i64,
    pub column: i64,
}

pub enum PageEvent {
    Console(ConsoleMessage),
    Request(Arc<Request>),
    Response {
        request: Arc<Request>,
        url: String,
        status: i64,
    },
    RequestFailed {
        request: Arc<Request>,
        error: String,
    },
    Dialog(Dialog),
    Popup(Arc<Page>),
    Download(DownloadHandle),
    FileChooser(FileChooser),
    /// The id of the frame that shows something else now.
    Navigated(String),
    FrameDetached(String),
    Load,
    Crash,
    Close,
}

type Handler = Arc<dyn Fn(&Arc<Page>, PageEvent) + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Media {
    /// Empty for the browser's own.
    pub color_scheme: String,
    pub reduced_motion: String,
    pub contrast: String,
    pub forced_colors: String,
    pub media: String,
}

impl Default for Media {
    fn default() -> Self {
        Self {
            color_scheme: "light".into(),
            reduced_motion: "no-preference".into(),
            contrast: "no-preference".into(),
            forced_colors: "none".into(),
            media: String::new(),
        }
    }
}

struct FrameSession {
    session: Session,
    /// The frame moved back into its parent's process; this session is on its way out.
    swapped_in: bool,
}

pub(super) struct State {
    pub tree: Tree,
    /// By target id; the page's own under the page's target id.
    sessions: HashMap<String, FrameSession>,
    contexts: HashMap<(String, i64), (String, Option<World>)>,
    pub(super) requests: HashMap<String, Arc<Request>>,
    pub dialogs: Vec<Dialog>,
    popup_features: VecDeque<Vec<String>>,
    initialized: Option<Result<()>>,
    first_navigation: Option<Result<()>>,
    pub closed: bool,
    pub crashed: bool,
    viewport: Option<Size>,
    metrics: Option<Value>,
    window_id: Option<i64>,
    media: Media,
    choosing: bool,
    pub intercepted_drag: Option<Value>,
}

pub struct Page {
    pub(super) browser: Weak<Browser>,
    context: Arc<Context>,
    pub(super) target: String,
    pub(super) opener: Option<Weak<Self>>,
    pub(super) session: Session,
    world: String,
    pub(super) state: Mutex<State>,
    version: watch::Sender<u64>,
    handler: Mutex<Option<Handler>>,
    pub(super) input: tokio::sync::Mutex<Input>,
}

/// Where one session is in introducing itself; its events count once its frames are known.
#[derive(Default)]
struct Introduction {
    ready: AtomicBool,
    lifecycle: AtomicBool,
    early: Mutex<Vec<Value>>,
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

/// `renderPreview`: a console argument as Playwright writes it.
fn preview(object: &Value) -> String {
    let plain = |value: &Value| match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    if object["type"] == "undefined" {
        return "undefined".into();
    }
    if let Some(value) = object.get("value") {
        return plain(value);
    }
    if let Some(value) = object["unserializableValue"].as_str() {
        return value.to_owned();
    }
    let properties = object["preview"]["properties"].as_array();
    if object["description"] == "Object"
        && let Some(properties) = properties
    {
        let tokens: Vec<String> = properties
            .iter()
            .map(|p| {
                format!(
                    "{}: {}",
                    text(&p["name"]),
                    p.get("value").map_or("undefined", text)
                )
            })
            .collect();
        return format!("{{{}}}", tokens.join(", "));
    }
    if object["subtype"] == "array"
        && let Some(properties) = properties
    {
        return sparse_array(properties);
    }
    text(&object["description"]).to_owned()
}

/// `sparseArrayToString`
fn sparse_array(entries: &[Value]) -> String {
    let mut tokens: Vec<String> = Vec::new();
    let mut last: i64 = -1;
    let empty = |tokens: &mut Vec<String>, last: i64, index: i64| {
        let missing = index - last - 1;
        if missing == 1 {
            tokens.push("empty".into());
        } else if missing > 1 {
            tokens.push(format!("empty x {missing}"));
        }
    };
    for entry in entries {
        let Ok(index) = text(&entry["name"]).parse::<i64>() else {
            continue;
        };
        if index < 0 {
            continue;
        }
        empty(&mut tokens, last, index);
        tokens.push(entry.get("value").map_or("undefined", text).to_owned());
        last = index;
    }
    format!("[{}]", tokens.join(", "))
}

pub(super) fn exception_message(details: &Value) -> String {
    let exception = &details["exception"];
    if exception.is_object() {
        if let Some(description) = exception["description"].as_str().filter(|d| !d.is_empty()) {
            return description.to_owned();
        }
        return match exception.get("value") {
            None => "undefined".into(),
            Some(Value::String(value)) => value.clone(),
            Some(value) => value.to_string(),
        };
    }
    text(&details["text"]).to_owned()
}

/// Keeps `navigator.setAppBadge` in a worker from ending its renderer: the headless shell has no
/// service behind it.
pub(super) const BADGE_STUB: &str = "if (typeof WorkerNavigator === \"function\") for (const name of [\"setAppBadge\", \"clearAppBadge\"]) WorkerNavigator.prototype[name] = () => Promise.resolve();";

/// Lets a new target run, with the stub in place before its first script.
pub(super) fn resume(session: &Session) {
    drop(session.post("Runtime.evaluate", json!({"expression": BADGE_STUB})));
    drop(session.post("Runtime.runIfWaitingForDebugger", json!({})));
}

impl Page {
    pub(super) fn attach(
        browser: &Arc<Browser>,
        context: Arc<Context>,
        session: Session,
        target: &str,
        opener: Option<&Arc<Self>>,
    ) -> Arc<Self> {
        let mut viewport = context.options.viewport;
        if viewport.is_some()
            && let Some(opener) = opener
        {
            let features = lock(&opener.state).popup_features.pop_front();
            let number = |name: &str| {
                features
                    .iter()
                    .flatten()
                    .find_map(|feature| feature.strip_prefix(name))
                    .and_then(|value| value.trim().parse().ok())
            };
            if let (Some(width), Some(height)) = (number("width="), number("height=")) {
                viewport = Some(Size { width, height });
            }
        }
        let page = Arc::new(Self {
            browser: Arc::downgrade(browser),
            context,
            target: target.to_owned(),
            opener: opener.map(Arc::downgrade),
            session: session.clone(),
            world: format!("__t3_utility_world_{}", uuid::Uuid::new_v4().simple()),
            state: Mutex::new(State {
                tree: Tree::default(),
                sessions: HashMap::from([(
                    target.to_owned(),
                    FrameSession {
                        session: session.clone(),
                        swapped_in: false,
                    },
                )]),
                contexts: HashMap::new(),
                requests: HashMap::new(),
                dialogs: Vec::new(),
                popup_features: VecDeque::new(),
                initialized: None,
                first_navigation: None,
                closed: false,
                crashed: false,
                viewport,
                metrics: None,
                window_id: None,
                media: Media::default(),
                choosing: false,
                intercepted_drag: None,
            }),
            version: watch::Sender::new(0),
            handler: Mutex::new(None),
            input: tokio::sync::Mutex::default(),
        });
        let this = Arc::downgrade(&page);
        let own = session.clone();
        // Only pages with a size of their own are given a window to resize.
        session.then("Browser.getWindowForTarget", json!({}), move |answer| {
            let Some(page) = this.upgrade() else { return };
            if page.context.options.viewport.is_some() {
                lock(&page.state).window_id =
                    answer.ok().and_then(|answer| answer["windowId"].as_i64());
            }
            page.introduce(own, page.target.clone());
        });
        page
    }

    fn is_main(&self, target: &str) -> bool {
        self.target == target
    }

    pub(super) fn bump(&self) {
        self.version.send_modify(|version| *version += 1);
    }

    /// Waits until `check` finds something in the page's state.
    pub(super) async fn wait<T>(&self, mut check: impl FnMut(&mut State) -> Option<T>) -> T {
        let mut changes = self.version.subscribe();
        loop {
            changes.borrow_and_update();
            let found = check(&mut lock(&self.state));
            if let Some(found) = found {
                return found;
            }
            if changes.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }

    pub fn on_event(&self, handler: impl Fn(&Arc<Self>, PageEvent) + Send + Sync + 'static) {
        *lock(&self.handler) = Some(Arc::new(handler));
    }

    pub(super) fn emit(self: &Arc<Self>, event: PageEvent) {
        let handler = {
            let mut handler = lock(&self.handler);
            // Nothing follows, and the listener often holds the page itself.
            if matches!(event, PageEvent::Close) {
                handler.take()
            } else {
                handler.clone()
            }
        };
        if let Some(handler) = handler {
            handler(self, event);
        } else if let PageEvent::Dialog(dialog) = event {
            tokio::spawn(async move {
                let _ = if dialog.kind == "beforeunload" {
                    dialog.accept(None).await
                } else {
                    dialog.dismiss().await
                };
            });
        }
    }

    /// Everything one session of the page is told when it begins.
    fn introduce(self: &Arc<Self>, session: Session, target: String) {
        let is_main = self.is_main(&target);
        let introduction = Arc::new(Introduction::default());
        let weak = Arc::downgrade(self);
        let (known, own, name) = (introduction.clone(), session.clone(), target.clone());
        session.listen(move |method, params| {
            if let Some(page) = weak.upgrade() {
                page.receive(&known, &own, &name, method, params);
            }
        });
        let mut answers = Vec::new();
        let mut post = |method: &str, params: Value| answers.push(session.post(method, params));
        post("Page.enable", json!({}));
        let weak = Arc::downgrade(self);
        let (known, own, name) = (introduction.clone(), session.clone(), target.clone());
        session.then("Page.getFrameTree", json!({}), move |answer| {
            if let (Some(page), Ok(answer)) = (weak.upgrade(), answer) {
                page.learn_frames(&known, &own, &name, &answer["frameTree"]);
            }
        });
        post("Log.enable", json!({}));
        let known = introduction;
        session.then(
            "Page.setLifecycleEventsEnabled",
            json!({"enabled": true}),
            move |_| known.lifecycle.store(true, Ordering::Release),
        );
        post("Runtime.enable", json!({}));
        post(
            "Page.addScriptToEvaluateOnNewDocument",
            json!({"source": "", "worldName": self.world}),
        );
        post("Network.enable", json!({}));
        post(
            "Target.setAutoAttach",
            json!({"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true}),
        );
        if is_main {
            post(
                "Emulation.setFocusEmulationEnabled",
                json!({"enabled": true}),
            );
            for (method, params) in self.viewport_commands() {
                post(method, params);
            }
        }
        if self.context.options.fonts {
            let fonts: Value = serde_json::from_str(FONTS).unwrap_or_default();
            let platform = self.browser.upgrade().map_or("linux", |b| b.platform());
            post("Page.setFontFamilies", fonts[platform].clone());
        }
        let (media, choosing) = {
            let state = lock(&self.state);
            (state.media.clone(), state.choosing)
        };
        post("Emulation.setEmulatedMedia", media_params(&media));
        if choosing {
            post(
                "Page.setInterceptFileChooserDialog",
                json!({"enabled": true}),
            );
        }
        drop(session.post("Runtime.evaluate", json!({"expression": BADGE_STUB})));
        post("Runtime.runIfWaitingForDebugger", json!({}));
        if !is_main {
            return;
        }
        let page = self.clone();
        tokio::spawn(async move {
            let mut outcome = Ok(());
            for answer in answers {
                if let Err(error) = answer.await
                    && outcome.is_ok()
                {
                    outcome = Err(error);
                }
            }
            if outcome.is_ok() {
                outcome = page
                    .wait(|state| match &state.first_navigation {
                        Some(done) => Some(done.clone()),
                        None if state.closed => Some(Err(Error::closed())),
                        None => None,
                    })
                    .await;
            }
            page.introduced(outcome);
        });
    }

    fn introduced(self: &Arc<Self>, outcome: Result<()>) {
        let shown = outcome.is_ok();
        let closed = {
            let mut state = lock(&self.state);
            state.initialized = Some(outcome);
            state.closed
        };
        self.bump();
        if !shown || closed {
            return;
        }
        if let Some(opener) = self.opener.as_ref().and_then(Weak::upgrade)
            && !lock(&opener.state).closed
        {
            opener.emit(PageEvent::Popup(self.clone()));
        }
    }

    pub(super) async fn ready(&self) -> Result<()> {
        self.wait(|state| state.initialized.clone()).await
    }

    pub(super) fn is_ready(&self) -> bool {
        matches!(lock(&self.state).initialized, Some(Ok(())))
    }

    /// A page that only starts a download never shows a document.
    pub(super) fn begins_download(&self) {
        let mut state = lock(&self.state);
        if state.initialized.is_none() && state.first_navigation.is_none() {
            state.first_navigation = Some(Err(Error::other("Starting new page download")));
            drop(state);
            self.bump();
        }
    }

    fn learn_frames(
        self: &Arc<Self>,
        introduction: &Introduction,
        session: &Session,
        target: &str,
        tree: &Value,
    ) {
        let mut changes = Vec::new();
        let mut local = Vec::new();
        let is_main = self.is_main(target);
        {
            let mut state = lock(&self.state);
            learn(
                &mut state.tree,
                tree,
                is_main,
                target,
                &mut local,
                &mut changes,
            );
        }
        introduction.ready.store(true, Ordering::Release);
        self.bump();
        let early = std::mem::take(&mut *lock(&introduction.early));
        for params in early {
            self.target_attached(session, target, &params);
        }
        for frame in &local {
            drop(session.post(
                "Page.createIsolatedWorld",
                json!({"frameId": frame, "grantUniveralAccess": true, "worldName": self.world}),
            ));
        }
        let url = text(&tree["frame"]["url"]);
        if !(is_main && (url.is_empty() || url == ":")) {
            introduction.lifecycle.store(true, Ordering::Release);
            self.first_navigation_done();
        }
    }

    fn first_navigation_done(&self) {
        let mut state = lock(&self.state);
        if state.first_navigation.is_none() {
            state.first_navigation = Some(Ok(()));
            drop(state);
            self.bump();
        }
    }

    /// The target that speaks for a frame: the frame itself when it runs in another process.
    fn owner<'a>(&'a self, state: &'a State, frame: &str) -> &'a str {
        let mut frame = frame;
        loop {
            if let Some((target, _)) = state.sessions.get_key_value(frame) {
                return target;
            }
            match state
                .tree
                .frames
                .get(frame)
                .and_then(|f| f.parent.as_deref())
            {
                Some(parent) => frame = parent,
                None => return &self.target,
            }
        }
    }

    pub(super) fn session_for(&self, frame: &str) -> Result<(String, Session)> {
        let state = lock(&self.state);
        if !state.tree.frames.contains_key(frame) {
            return Err(Error::new(Kind::Protocol, "Frame has been detached."));
        }
        let target = self.owner(&state, frame);
        state
            .sessions
            .get(target)
            .map(|known| (target.to_owned(), known.session.clone()))
            .ok_or_else(Error::closed)
    }

    fn is_stale(&self, state: &State, frame: &str, target: &str) -> bool {
        !state.tree.frames.contains_key(frame)
            || (self.owner(state, frame) != target
                && !state
                    .sessions
                    .get(target)
                    .is_some_and(|known| known.swapped_in))
    }

    fn receive(
        self: &Arc<Self>,
        introduction: &Introduction,
        session: &Session,
        target: &str,
        method: &str,
        params: &Value,
    ) {
        match method {
            "Target.attachedToTarget" => {
                if introduction.ready.load(Ordering::Acquire) {
                    self.target_attached(session, target, params);
                } else {
                    lock(&introduction.early).push(params.clone());
                }
                return;
            }
            "Target.detachedFromTarget" => {
                self.target_detached(session, params);
                return;
            }
            "Inspector.targetCrashed" => {
                session.mark_crashed();
                self.crashed();
                return;
            }
            "Page.windowOpen" => {
                let features = params["windowFeatures"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|feature| text(feature).to_owned())
                    .collect();
                lock(&self.state).popup_features.push_back(features);
                return;
            }
            _ if method.starts_with("Network.") => {
                self.network(method, params);
                return;
            }
            _ => {}
        }
        if !introduction.ready.load(Ordering::Acquire) {
            return;
        }
        if method == "Page.lifecycleEvent" {
            if introduction.lifecycle.load(Ordering::Acquire) {
                self.lifecycle(target, params);
            }
            return;
        }
        self.rendered(session, target, method, params);
    }

    fn lifecycle(self: &Arc<Self>, target: &str, params: &Value) {
        let reached = match text(&params["name"]) {
            "load" => Lifecycle::Load,
            "DOMContentLoaded" => Lifecycle::DomContentLoaded,
            _ => return,
        };
        let id = text(&params["frameId"]);
        let loaded = {
            let mut state = lock(&self.state);
            if self.is_stale(&state, id, target) {
                return;
            }
            let is_main = state.tree.main.as_deref() == Some(id);
            let new = state
                .tree
                .frames
                .get_mut(id)
                .is_some_and(|frame| frame.reached.insert(reached));
            new && is_main && reached == Lifecycle::Load
        };
        self.bump();
        if loaded {
            self.emit(PageEvent::Load);
        }
    }

    fn rendered(self: &Arc<Self>, session: &Session, target: &str, method: &str, params: &Value) {
        let mut changes = Vec::new();
        match method {
            "Page.frameAttached" => {
                let id = text(&params["frameId"]);
                let mut state = lock(&self.state);
                if id != target
                    && let Some(known) = state.sessions.get_mut(id)
                {
                    known.swapped_in = true;
                    state.tree.remove_children(id, &mut changes);
                } else {
                    let parent = params["parentFrameId"].as_str();
                    if parent.is_none_or(|parent| state.tree.frames.contains_key(parent)) {
                        state.tree.attach(id, parent);
                    }
                }
            }
            "Page.frameDetached" => {
                let id = text(&params["frameId"]);
                let mut state = lock(&self.state);
                if state.sessions.contains_key(id) {
                    return;
                }
                if params["reason"] == "swap" {
                    state.tree.remove_children(id, &mut changes);
                } else {
                    state.tree.detach(id, &mut changes);
                }
            }
            "Page.frameNavigated" => {
                let frame = &params["frame"];
                let id = text(&frame["id"]);
                {
                    let mut state = lock(&self.state);
                    if self.is_stale(&state, id, target) {
                        return;
                    }
                    let url = frame_url(frame);
                    let document = text(&frame["loaderId"]);
                    state
                        .tree
                        .committed(id, &url, document, false, &mut changes);
                }
                self.first_navigation_done();
            }
            "Page.frameRequestedNavigation" => {
                let id = text(&params["frameId"]);
                let mut state = lock(&self.state);
                if params["disposition"] == "currentTab" && !self.is_stale(&state, id, target) {
                    state.tree.requested_navigation(id);
                }
            }
            "Page.navigatedWithinDocument" => {
                let id = text(&params["frameId"]);
                let mut state = lock(&self.state);
                if !self.is_stale(&state, id, target) {
                    state
                        .tree
                        .moved_within_document(id, text(&params["url"]), &mut changes);
                }
            }
            "Runtime.executionContextCreated" => {
                self.context_created(session, target, &params["context"]);
            }
            "Runtime.executionContextDestroyed" => {
                self.context_destroyed(session, params["executionContextId"].as_i64());
            }
            "Runtime.executionContextsCleared" => self.context_destroyed(session, None),
            "Page.javascriptDialogOpening" => self.dialog_opened(session, target, params),
            "Page.javascriptDialogClosed" => lock(&self.state).dialogs.clear(),
            "Input.dragIntercepted" => {
                lock(&self.state).intercepted_drag = Some(params["data"].clone());
            }
            "Page.fileChooserOpened" => self.chooser_opened(params),
            "Runtime.consoleAPICalled" => {
                let context = params["executionContextId"].as_i64().unwrap_or_default();
                let key = (session.id().unwrap_or_default().to_owned(), context);
                if context != 0 && lock(&self.state).contexts.contains_key(&key) {
                    self.emit(PageEvent::Console(console_message(params)));
                }
                return;
            }
            "Log.entryAdded" => {
                let entry = &params["entry"];
                for argument in entry["args"].as_array().into_iter().flatten() {
                    if let Some(object) = argument["objectId"].as_str() {
                        drop(session.post("Runtime.releaseObject", json!({"objectId": object})));
                    }
                }
                if entry["source"] != "worker" {
                    self.emit(PageEvent::Console(ConsoleMessage {
                        kind: text(&entry["level"]).to_owned(),
                        text: text(&entry["text"]).to_owned(),
                        has_arguments: false,
                        url: text(&entry["url"]).to_owned(),
                        line: entry["lineNumber"].as_i64().unwrap_or_default(),
                        column: 0,
                    }));
                }
                return;
            }
            _ => return,
        }
        self.bump();
        self.announce(changes);
    }

    fn announce(self: &Arc<Self>, changes: Vec<Change>) {
        for change in changes {
            self.emit(match change {
                Change::Navigated(id) => PageEvent::Navigated(id),
                Change::Detached(id) => PageEvent::FrameDetached(id),
            });
        }
    }

    fn context_created(&self, session: &Session, target: &str, context: &Value) {
        let frame = text(&context["auxData"]["frameId"]);
        let mut state = lock(&self.state);
        if self.is_stale(&state, frame, target) {
            return;
        }
        let world = if context["auxData"]["isDefault"] == true {
            Some(World::Main)
        } else if context["name"].as_str() == Some(&self.world) {
            Some(World::Utility)
        } else {
            None
        };
        let id = context["id"].as_i64().unwrap_or_default();
        let made = ScriptContext {
            session: session.clone(),
            id,
            helper: Arc::default(),
        };
        if let Some(known) = state.tree.frames.get_mut(frame) {
            match world {
                Some(World::Main) => known.main = Some(made),
                Some(World::Utility) => known.utility = Some(made),
                None => {}
            }
        }
        let key = (session.id().unwrap_or_default().to_owned(), id);
        state.contexts.insert(key, (frame.to_owned(), world));
    }

    /// `None` ends every context of the session.
    fn context_destroyed(&self, session: &Session, id: Option<i64>) {
        let owner = session.id().unwrap_or_default();
        let mut state = lock(&self.state);
        state
            .contexts
            .retain(|(session, known), _| session != owner || id.is_some_and(|id| id != *known));
        let ended = |context: &mut ScriptContext| {
            context.session.same(session) && id.is_none_or(|id| id == context.id)
        };
        for frame in state.tree.frames.values_mut() {
            frame.main.take_if(ended);
            frame.utility.take_if(ended);
        }
    }

    fn dialog_opened(self: &Arc<Self>, session: &Session, target: &str, params: &Value) {
        let dialog = Dialog {
            page: Arc::downgrade(self),
            session: session.clone(),
            of_main: self.is_main(target),
            kind: text(&params["type"]).to_owned(),
            message: text(&params["message"]).to_owned(),
            default: text(&params["defaultPrompt"]).to_owned(),
            handled: Arc::default(),
        };
        lock(&self.state).dialogs.push(dialog.clone());
        self.bump();
        self.emit(PageEvent::Dialog(dialog));
    }

    fn chooser_opened(self: &Arc<Self>, params: &Value) {
        let Some(node) = params["backendNodeId"].as_i64() else {
            return;
        };
        let frame = text(&params["frameId"]).to_owned();
        let page = self.clone();
        tokio::spawn(async move {
            let opened = async {
                let element = page.adopt(node, &frame, World::Utility).await?;
                let multiple = element
                    .call("(helper, node) => !!node.multiple", json!(null))
                    .await?;
                Ok::<_, Error>((element, multiple == true))
            };
            if let Ok((element, multiple)) = opened.await {
                page.emit(PageEvent::FileChooser(FileChooser {
                    element: Arc::new(element),
                    multiple,
                }));
            }
        });
    }

    fn target_attached(self: &Arc<Self>, session: &Session, target: &str, params: &Value) {
        let child = session.child(text(&params["sessionId"]));
        let info = &params["targetInfo"];
        let id = text(&info["targetId"]).to_owned();
        match text(&info["type"]) {
            "iframe" => {
                let mut changes = Vec::new();
                {
                    let mut state = lock(&self.state);
                    if !state.tree.frames.contains_key(&id)
                        && let Some(parent) = info["parentFrameId"].as_str()
                    {
                        let parent = if state.tree.frames.contains_key(parent) {
                            Some(parent.to_owned())
                        } else {
                            state.tree.main.clone()
                        };
                        state.tree.attach(&id, parent.as_deref());
                    }
                    if !state.tree.frames.contains_key(&id) {
                        return;
                    }
                    state.tree.remove_children(&id, &mut changes);
                    let owner = session.id().unwrap_or_default();
                    state
                        .contexts
                        .retain(|(session, _), (frame, _)| session != owner || *frame != id);
                    if let Some(frame) = state.tree.frames.get_mut(&id) {
                        let ended = |context: &mut ScriptContext| context.session.same(session);
                        frame.main.take_if(ended);
                        frame.utility.take_if(ended);
                    }
                    state.sessions.insert(
                        id.clone(),
                        FrameSession {
                            session: child.clone(),
                            swapped_in: false,
                        },
                    );
                }
                self.bump();
                self.announce(changes);
                self.introduce(child, id);
            }
            "worker" => self.worker_attached(&child, target),
            _ => {
                tokio::spawn(async move { child.detach().await });
            }
        }
    }

    fn worker_attached(self: &Arc<Self>, session: &Session, target: &str) {
        let weak = Arc::downgrade(self);
        let (own, name) = (session.clone(), target.to_owned());
        session.listen(move |method, params| {
            let Some(page) = weak.upgrade() else { return };
            match method {
                "Target.attachedToTarget" => page.target_attached(&own, &name, params),
                "Target.detachedFromTarget" => page.target_detached(&own, params),
                "Runtime.consoleAPICalled" => {
                    page.emit(PageEvent::Console(console_message(params)));
                }
                _ if method.starts_with("Network.") => page.network(method, params),
                _ => {}
            }
        });
        drop(session.post("Runtime.enable", json!({})));
        drop(session.post("Network.enable", json!({})));
        resume(session);
        drop(session.post(
            "Target.setAutoAttach",
            json!({"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true}),
        ));
    }

    fn target_detached(self: &Arc<Self>, session: &Session, params: &Value) {
        let id = text(&params["targetId"]).to_owned();
        session.end_child(text(&params["sessionId"]));
        let left = {
            let mut state = lock(&self.state);
            match state.sessions.get(&id) {
                None => return,
                Some(known) if known.swapped_in => {
                    state.sessions.remove(&id);
                    return;
                }
                Some(_) => id,
            }
        };
        // The parent may be about to say that the frame moved into it, so ask it something first.
        let page = self.clone();
        session.then("Page.enable", json!({}), move |_| {
            let mut changes = Vec::new();
            {
                let mut state = lock(&page.state);
                let moved = state
                    .sessions
                    .get(&left)
                    .is_some_and(|known| known.swapped_in);
                if !moved {
                    state.tree.detach(&left, &mut changes);
                }
                state.sessions.remove(&left);
            }
            page.bump();
            page.announce(changes);
        });
    }

    fn network(self: &Arc<Self>, method: &str, params: &Value) {
        let id = text(&params["requestId"]);
        match method {
            "Network.requestWillBeSent" => {
                let url = text(&params["request"]["url"]);
                if url.starts_with("data:") {
                    return;
                }
                let mut before = None;
                let frame = params["frameId"].as_str().map(str::to_owned);
                let navigates =
                    params["requestId"] == params["loaderId"] && params["type"] == "Document";
                let request;
                {
                    let mut state = lock(&self.state);
                    if params["redirectResponse"].is_object() {
                        before = state.requests.remove(id);
                    }
                    if let Some(frame) = &frame
                        && !state.tree.frames.contains_key(frame)
                    {
                        if *frame != self.target {
                            return;
                        }
                        state.tree.attach(frame, None);
                    }
                    request = Arc::new(Request {
                        mark: AtomicU64::new(0),
                        url: url.to_owned(),
                        method: text(&params["request"]["method"]).to_owned(),
                        frame: frame.clone(),
                        is_navigation: navigates,
                        redirected_from: before.clone(),
                    });
                    state.requests.insert(id.to_owned(), request.clone());
                    if navigates
                        && let Some(frame) =
                            frame.and_then(|frame| state.tree.frames.get_mut(&frame))
                    {
                        frame.pending = Some(super::frames::PendingDocument {
                            id: params["loaderId"].as_str().map(str::to_owned),
                            request: Some(id.to_owned()),
                        });
                    }
                }
                self.bump();
                if let Some(before) = before
                    && !is_favicon(&before)
                {
                    let response = &params["redirectResponse"];
                    self.emit(PageEvent::Response {
                        request: before,
                        url: text(&response["url"]).to_owned(),
                        status: response["status"].as_i64().unwrap_or_default(),
                    });
                }
                if !is_favicon(&request) {
                    self.emit(PageEvent::Request(request));
                }
            }
            "Network.responseReceived" => {
                let request = lock(&self.state).requests.get(id).cloned();
                if let Some(request) = request.filter(|request| !is_favicon(request)) {
                    self.emit(PageEvent::Response {
                        url: request.url.clone(),
                        request,
                        status: params["response"]["status"].as_i64().unwrap_or_default(),
                    });
                }
            }
            "Network.loadingFinished" => {
                lock(&self.state).requests.remove(id);
            }
            "Network.loadingFailed" => {
                let error = params["errorText"]
                    .as_str()
                    .filter(|error| !error.is_empty())
                    .or(params["blockedReason"].as_str())
                    .unwrap_or_default();
                let request = {
                    let mut state = lock(&self.state);
                    let Some(request) = state.requests.remove(id) else {
                        return;
                    };
                    let waiting = request.frame.as_ref().and_then(|frame| {
                        let pending = state.tree.frames.get(frame)?.pending.as_ref()?;
                        (pending.request.as_deref() == Some(id))
                            .then(|| (frame.clone(), pending.id.clone()))
                    });
                    if let Some((frame, document)) = waiting {
                        let mut reason = error.to_owned();
                        if params["canceled"] == true {
                            reason.push_str("; maybe frame was detached?");
                        }
                        state.tree.aborted(&frame, &reason, document.as_deref());
                    }
                    request
                };
                self.bump();
                if !is_favicon(&request) {
                    self.emit(PageEvent::RequestFailed {
                        request,
                        error: error.to_owned(),
                    });
                }
            }
            _ => {}
        }
    }

    fn crashed(self: &Arc<Self>) {
        lock(&self.state).crashed = true;
        self.bump();
        self.emit(PageEvent::Crash);
    }

    pub(super) fn did_close(self: &Arc<Self>) {
        let sessions = {
            let mut state = lock(&self.state);
            if state.closed {
                return;
            }
            state.closed = true;
            state
                .initialized
                .get_or_insert_with(|| Err(Error::closed()));
            state.dialogs.clear();
            std::mem::take(&mut state.sessions)
        };
        for known in sessions.values() {
            known.session.dispose();
        }
        self.session.dispose();
        self.bump();
        self.emit(PageEvent::Close);
        *lock(&self.handler) = None;
    }

    fn viewport_commands(&self) -> Vec<(&'static str, Value)> {
        let mut state = lock(&self.state);
        let Some(size) = state.viewport else {
            return Vec::new();
        };
        let metrics = json!({
            "mobile": false,
            "width": size.width,
            "height": size.height,
            "screenWidth": size.width,
            "screenHeight": size.height,
            "deviceScaleFactor": self.context.options.scale,
            "screenOrientation": {"angle": 0, "type": "landscapePrimary"},
        });
        if state.metrics.as_ref() == Some(&metrics) {
            return Vec::new();
        }
        state.metrics = Some(metrics.clone());
        let mut commands = Vec::new();
        if let Some(window) = state.window_id {
            let bounds = self.context.window_for(size);
            commands.push((
                "Browser.setWindowBounds",
                json!({
                    "windowId": window,
                    "bounds": {"width": bounds.width, "height": bounds.height},
                }),
            ));
        }
        commands.push(("Emulation.setDeviceMetricsOverride", metrics));
        commands
    }

    pub fn viewport(&self) -> Option<Size> {
        lock(&self.state).viewport
    }

    pub async fn set_viewport(&self, size: Size) -> Result<()> {
        lock(&self.state).viewport = Some(size);
        let answers: Vec<_> = self
            .viewport_commands()
            .into_iter()
            .map(|(method, params)| self.session.post(method, params))
            .collect();
        for answer in answers {
            if let Err(error) = answer.await {
                lock(&self.state).metrics = None;
                return Err(error.named("page.setViewportSize"));
            }
        }
        Ok(())
    }

    pub async fn emulate_media(&self, change: impl FnOnce(&mut Media)) -> Result<()> {
        let (media, sessions) = {
            let mut state = lock(&self.state);
            change(&mut state.media);
            (state.media.clone(), sessions(&state))
        };
        for session in sessions {
            session
                .send("Emulation.setEmulatedMedia", media_params(&media))
                .await
                .map_err(|error| error.named("page.emulateMedia"))?;
        }
        Ok(())
    }

    /// Whether file pickers go to the page's listener instead of opening.
    pub async fn intercept_choosers(&self, enabled: bool) {
        let sessions = {
            let mut state = lock(&self.state);
            if std::mem::replace(&mut state.choosing, enabled) == enabled {
                return;
            }
            sessions(&state)
        };
        for session in sessions {
            let _ = session
                .send(
                    "Page.setInterceptFileChooserDialog",
                    json!({"enabled": enabled}),
                )
                .await;
        }
    }

    pub fn context(&self) -> &Arc<Context> {
        &self.context
    }

    pub fn target_id(&self) -> &str {
        &self.target
    }

    pub fn is_closed(&self) -> bool {
        lock(&self.state).closed
    }

    pub fn url(&self) -> String {
        lock(&self.state)
            .tree
            .main_frame()
            .map(|frame| frame.url.clone())
            .unwrap_or_default()
    }

    pub(super) fn has_frame(&self, frame: &str) -> bool {
        lock(&self.state).tree.frames.contains_key(frame)
    }

    pub fn main_frame(&self) -> Option<String> {
        lock(&self.state).tree.main.clone()
    }

    /// Every frame's id, parents first.
    pub fn frames(&self) -> Vec<String> {
        lock(&self.state).tree.in_order()
    }

    pub fn frame_parent(&self, frame: &str) -> Option<String> {
        lock(&self.state)
            .tree
            .frames
            .get(frame)
            .and_then(|frame| frame.parent.clone())
    }

    /// Whether a frame runs in a process of its own, with its own session.
    pub fn has_own_session(&self, frame: &str) -> bool {
        lock(&self.state).sessions.contains_key(frame)
    }

    /// A session of T3's own with the page, beside the one that drives it.
    pub async fn new_session(&self) -> Result<Session> {
        self.new_session_for(&self.target).await
    }

    pub async fn new_session_for(&self, target: &str) -> Result<Session> {
        let browser = self.browser.upgrade().ok_or_else(Error::closed)?;
        browser
            .attach(target)
            .await
            .map(|session| session.reported_as("cdpSession.send"))
            .map_err(|error| error.named("browserContext.newCDPSession"))
    }

    /// Lets the page object with a `beforeunload` dialog first; does not wait for the end.
    pub async fn close_politely(&self) -> Result<()> {
        self.session
            .send("Page.close", json!({}))
            .await
            .map_err(|error| error.named("page.close"))?;
        Ok(())
    }

    pub async fn closed(&self) {
        self.wait(|state| state.closed.then_some(())).await;
    }

    pub async fn close(&self) -> Result<()> {
        if self.is_closed() {
            return Ok(());
        }
        let browser = self.browser.upgrade().ok_or_else(Error::closed)?;
        browser
            .connection
            .root()
            .send("Target.closeTarget", json!({"targetId": self.target}))
            .await
            .map_err(|error| error.named("page.close"))?;
        self.closed().await;
        Ok(())
    }
}

pub(super) fn sessions(state: &State) -> Vec<Session> {
    state
        .sessions
        .values()
        .map(|known| known.session.clone())
        .collect()
}

fn is_favicon(request: &Request) -> bool {
    request.url.ends_with("/favicon.ico")
}

fn media_params(media: &Media) -> Value {
    json!({
        "media": media.media,
        "features": [
            {"name": "prefers-color-scheme", "value": media.color_scheme},
            {"name": "prefers-reduced-motion", "value": media.reduced_motion},
            {"name": "forced-colors", "value": media.forced_colors},
            {"name": "prefers-contrast", "value": media.contrast},
        ],
    })
}

fn console_message(params: &Value) -> ConsoleMessage {
    let arguments = params["args"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let place = &params["stackTrace"]["callFrames"][0];
    let texts: Vec<String> = arguments.iter().map(preview).collect();
    ConsoleMessage {
        kind: text(&params["type"]).to_owned(),
        text: texts.join(" "),
        has_arguments: !arguments.is_empty(),
        url: text(&place["url"]).to_owned(),
        line: place["lineNumber"].as_i64().unwrap_or_default(),
        column: place["columnNumber"].as_i64().unwrap_or_default(),
    }
}

fn frame_url(frame: &Value) -> String {
    format!("{}{}", text(&frame["url"]), text(&frame["urlFragment"]))
}

fn learn(
    tree: &mut Tree,
    node: &Value,
    is_main: bool,
    target: &str,
    local: &mut Vec<String>,
    changes: &mut Vec<Change>,
) {
    let frame = &node["frame"];
    let id = text(&frame["id"]);
    let own_process = !is_main && id == target;
    if !own_process {
        let parent = frame["parentId"].as_str();
        if parent.is_none_or(|parent| tree.frames.contains_key(parent)) {
            tree.attach(id, parent);
        }
    }
    let url = text(&frame["url"]);
    if !(own_process && (url.is_empty() || url == ":")) {
        let document = text(&frame["loaderId"]);
        tree.committed(id, &frame_url(frame), document, true, changes);
    }
    if !tree.frames.contains_key(id) {
        return;
    }
    local.push(id.to_owned());
    for child in node["childFrames"].as_array().into_iter().flatten() {
        learn(tree, child, is_main, target, local, changes);
    }
}

/// An open `alert`, `confirm`, `prompt` or `beforeunload` of a page.
#[derive(Clone)]
pub struct Dialog {
    page: Weak<Page>,
    session: Session,
    of_main: bool,
    pub kind: String,
    pub message: String,
    pub default: String,
    handled: Arc<AtomicBool>,
}

impl Dialog {
    pub async fn accept(&self, prompt: Option<&str>) -> Result<()> {
        self.answer(true, prompt).await
    }

    pub async fn dismiss(&self) -> Result<()> {
        self.answer(false, None).await
    }

    async fn answer(&self, accept: bool, prompt: Option<&str>) -> Result<()> {
        let word = if accept { "accept" } else { "dismiss" };
        if self.handled.swap(true, Ordering::AcqRel) {
            return Err(Error::other(format!(
                "dialog.{word}: Cannot {word} dialog which is already handled!"
            )));
        }
        if let Some(page) = self.page.upgrade() {
            {
                let mut state = lock(&page.state);
                state
                    .dialogs
                    .retain(|dialog| !Arc::ptr_eq(&dialog.handled, &self.handled));
                if self.of_main
                    && self.kind == "beforeunload"
                    && !accept
                    && let Some(main) = state.tree.main.clone()
                {
                    state
                        .tree
                        .aborted(&main, "navigation cancelled by beforeunload dialog", None);
                }
            }
            page.bump();
        }
        let mut params = json!({"accept": accept});
        if let Some(prompt) = prompt {
            params["promptText"] = json!(prompt);
        }
        self.session
            .send("Page.handleJavaScriptDialog", params)
            .await
            .map_err(|error| error.named(&format!("dialog.{word}")))?;
        Ok(())
    }
}

/// A file picker the page wanted to open.
#[derive(Clone)]
pub struct FileChooser {
    pub(super) element: Arc<Element>,
    pub multiple: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_arguments_read_as_playwright_writes_them() {
        let said = console_message(&json!({"type": "log", "args": [
            {"type": "string", "value": "a"},
            {"type": "number", "value": 1.5},
            {"type": "undefined"},
            {"type": "number", "unserializableValue": "NaN", "description": "NaN"},
            {"type": "object", "description": "Object", "preview": {"properties": [
                {"name": "b", "type": "number", "value": "2"}]}},
            {"type": "object", "subtype": "array", "description": "Array(4)", "preview": {"properties": [
                {"name": "0", "value": "1"}, {"name": "3", "value": "x"}]}},
            {"type": "function", "description": "() => {}"},
        ]}));
        assert_eq!(
            said.text,
            "a 1.5 undefined NaN {b: 2} [1, empty x 2, x] () => {}"
        );
    }
}
