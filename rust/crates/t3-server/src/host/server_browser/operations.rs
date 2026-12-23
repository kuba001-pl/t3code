//! What an agent asks of the browser (`runOperation`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::actions::{evaluate, stop_unresponsive_script};
use super::failure::{Failure, Result, detailed, execution, interrupted, operation};
use super::snapshot::Wanted;
use super::tab::{DialogResponse, NAVIGATION_TIMEOUT, Tab, fixed_size};
use super::text::{net_error, without_data_payload};
use super::{ServerBrowser, control::start};
use crate::browser::Lifecycle;
use crate::host::preview::normalize;

const STATUS_READ: Duration = Duration::from_millis(250);
const REVEAL_WAIT: Duration = Duration::from_secs(1);
const NOT_VISIBLE: &str = "No client has this tab on screen: the user is not looking at this \
thread, or its browser panel shows something else. The tab stays in this thread's browser panel. \
If the user should see it, tell them to open it there; opening it again will not show it.";
const SEVERAL_TABS: &str = "Multiple tabs belong to this agent session. Pass a tabId from \
preview_open or preview_status tabs.";
const DIALOG_FIRST: &str =
    "A browser dialog is pending. Read preview_status and use preview_dialog first.";

/// Device sizes in CSS pixels, from Chromium's list of emulated devices.
const PRESETS: [(&str, u32, u32); 17] = [
    ("iphone-se", 375, 667),
    ("iphone-xr", 414, 896),
    ("iphone-12-pro", 390, 844),
    ("iphone-14-pro-max", 430, 932),
    ("pixel-7", 412, 915),
    ("samsung-galaxy-s8-plus", 360, 740),
    ("samsung-galaxy-s20-ultra", 412, 915),
    ("ipad-mini", 768, 1024),
    ("ipad-air", 820, 1180),
    ("ipad-pro", 1024, 1366),
    ("surface-pro-7", 912, 1368),
    ("surface-duo", 540, 720),
    ("galaxy-z-fold-5", 344, 882),
    ("asus-zenbook-fold", 853, 1280),
    ("samsung-galaxy-a51-71", 412, 914),
    ("nest-hub", 1024, 600),
    ("nest-hub-max", 1280, 800),
];

/// One request of an agent, on its way through the browser.
#[derive(Clone)]
pub struct Request {
    pub operation: &'static str,
    pub thread: String,
    pub agent: Option<String>,
    pub tab: Option<String>,
    /// The agent named the tab itself.
    pub explicit: bool,
    pub input: Value,
    pub timeout: Duration,
}

impl Request {
    fn only_reads(&self) -> bool {
        matches!(self.operation, "status" | "snapshot" | "waitFor")
    }
}

fn no_agent() -> Failure {
    Failure::Interrupted {
        message: "The agent session is missing. Reconnect the provider.".into(),
        reason: None,
    }
}

fn dialog_pending(message: &str) -> Failure {
    interrupted(message, "dialogPending")
}

fn preset_or_size(input: &Value) -> Result<Value> {
    if input["mode"] == "fill" {
        return Ok(json!({"_tag": "fill"}));
    }
    if input["mode"] == "preset"
        && let Some(id) = input["preset"].as_str()
    {
        let (_, width, height) = PRESETS
            .iter()
            .find(|(known, _, _)| *known == id)
            .ok_or_else(|| execution(format!("Unknown preview viewport preset: {id}")))?;
        let upright = height >= width;
        let swap = if upright {
            input["orientation"] == "landscape"
        } else {
            input["orientation"] == "portrait"
        };
        let (width, height) = if swap {
            (height, width)
        } else {
            (width, height)
        };
        return Ok(json!({
            "_tag": "preset",
            "width": width,
            "height": height,
            "presetId": id,
        }));
    }
    if !(input["width"].is_number() && input["height"].is_number()) {
        return Err(execution(
            "Custom preview viewport requires width and height",
        ));
    }
    Ok(json!({"_tag": "freeform", "width": input["width"], "height": input["height"]}))
}

fn address(typed: &str) -> Result<String> {
    normalize(typed).map_err(|error| execution(error.message()))
}

fn navigation_url(input: &Value) -> Result<String> {
    if let Some(url) = input["url"].as_str() {
        return address(url);
    }
    let target = &input["target"];
    if target["kind"] == "url" {
        return address(target["url"].as_str().unwrap_or_default());
    }
    let path = target["path"].as_str().unwrap_or_default();
    let slash = if path.is_empty() || path.starts_with('/') {
        ""
    } else {
        "/"
    };
    let protocol = target["protocol"].as_str().unwrap_or("http");
    Ok(format!(
        "{protocol}://localhost:{}{slash}{path}",
        target["port"]
    ))
}

fn is_download(failure: &Failure) -> bool {
    failure.message().contains("Download is starting")
}

impl Tab {
    fn load_error(&self) -> Option<Value> {
        let state = self.state();
        if let Some(crash) = &state.crash {
            return Some(crash.clone());
        }
        if !self.page.url().starts_with("chrome-error://") {
            return None;
        }
        state.load_error.as_deref().cloned()
    }

    fn check_navigation(&self) -> Result<()> {
        let Some(mut failure) = self.load_error() else {
            return Ok(());
        };
        let url = failure["url"]
            .as_str()
            .and_then(|url| url::Url::parse(url).ok())
            .map_or_else(
                || "the requested page".to_owned(),
                |mut url| {
                    let _ = url.set_username("");
                    let _ = url.set_password(None);
                    url.set_query(None);
                    url.set_fragment(None);
                    without_data_payload(url.as_str()).into_owned()
                },
            );
        failure["url"] = json!(url);
        let description = failure["description"].as_str().unwrap_or_default();
        let message = format!("Navigation to {url} failed: {description}");
        Err(detailed(
            "PreviewAutomationExecutionError",
            message,
            failure,
        ))
    }

    /// Lets the page answer before it is left. A dialog also leaves it silent, but then its script
    /// is waiting, not stuck.
    async fn leave_busy_page(&self, budget: Option<Duration>) {
        if !self.has_dialog() {
            stop_unresponsive_script(&self.cdp, budget).await;
        }
    }

    async fn navigate(
        self: &Arc<Self>,
        url: &str,
        readiness: Option<Lifecycle>,
        timeout: Duration,
    ) -> Result<()> {
        self.state().pending_initial_url = None;
        let deadline = Instant::now() + timeout;
        let left = move || {
            deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1))
        };
        self.leave_busy_page(Some(timeout / 2)).await;
        let (page, target) = (self.page.clone(), url.to_owned());
        let going = async move {
            Ok(page
                .goto(&target, Lifecycle::Commit, left())
                .await
                .map(drop)?)
        };
        let Some(readiness) = readiness else {
            let tab = self.clone();
            self.control.track(start(
                async move { drop(tab.settle_on_auth(going).await) },
                (),
            ));
            return Ok(());
        };
        let navigated = async {
            self.settle_on_auth(going).await?;
            if self.has_sign_in() {
                return Ok(());
            }
            // Once the target is there, a stalled part only delays readiness.
            self.settle_on_auth(async {
                match self.page.wait_for_load_state(readiness, left()).await {
                    Err(error) if !error.is_timeout() => Err(error.into()),
                    _ => Ok(()),
                }
            })
            .await
        };
        if let Err(error) = navigated.await {
            if is_download(&error) {
                return Err(execution(format!(
                    "{url} is a file this browser cannot show, so it was downloaded instead. \
                     preview_status lists it under downloads."
                )));
            }
            let message = error.message();
            if message.contains("ERR_") {
                let (_, description) = net_error(&message);
                return Err(execution(format!(
                    "Navigation to {url} failed: {description}"
                )));
            }
            return Err(error.into_operation(Some(timeout.as_millis())));
        }
        self.check_navigation()
    }

    fn shown_url(&self) -> Value {
        if let Some(mut error) = self.load_error() {
            return error["url"].take();
        }
        let url = self.page.url();
        if url == "about:blank" {
            Value::Null
        } else {
            json!(without_data_payload(&url))
        }
    }

    fn owner(&self) -> &'static str {
        if self.control.controller().is_some() {
            "human"
        } else if self.control.agent_id().is_some() {
            "agent"
        } else {
            "unclaimed"
        }
    }

    /// Applies what a client changed about the tab.
    pub async fn follow(self: &Arc<Self>, event: &Value) -> Result<()> {
        let snapshot = &event["snapshot"];
        let setting = snapshot
            .get("viewport")
            .cloned()
            .unwrap_or_else(|| json!({"_tag": "fill"}));
        let same = {
            let state = self.state();
            state.setting["_tag"] == setting["_tag"]
                && fixed_size(&state.setting) == fixed_size(&setting)
        };
        if !same {
            self.apply_setting(setting).await?;
        }
        self.apply_rendering(snapshot).await?;
        let request = &event["request"];
        if request["clear"] == "cookies" {
            self.cdp
                .send("Network.clearBrowserCookies", json!({}))
                .await?;
        }
        if request["clear"] == "cache" {
            self.cdp
                .send("Network.clearBrowserCache", json!({}))
                .await?;
        }
        if request["hardReload"] == true {
            self.state().pending_initial_url = None;
            self.leave_busy_page(None).await;
            self.cdp
                .send("Page.reload", json!({"ignoreCache": true}))
                .await?;
        }
        Ok(())
    }

    async fn execute(self: &Arc<Self>, request: &Request, deadline: Instant) -> Result<Value> {
        let input = &request.input;
        let done = |()| Value::Null;
        // Time a request spent waiting for its turn counts, so its work ends before its answer
        // is given up on.
        let hurried = || {
            let left = deadline
                .saturating_duration_since(Instant::now())
                .as_millis();
            let mut input = input.clone();
            if !input.is_object() {
                input = json!({});
            }
            input["timeoutMs"] = json!((left as u64).max(1));
            input
        };
        Ok(match request.operation {
            "navigate" => {
                let readiness = match input["readiness"].as_str() {
                    Some("none") => None,
                    Some("domContentLoaded") => Some(Lifecycle::DomContentLoaded),
                    _ => Some(Lifecycle::Load),
                };
                let timeout = input["timeoutMs"]
                    .as_u64()
                    .map_or(request.timeout, Duration::from_millis);
                self.acting("navigate", async {
                    self.navigate(&navigation_url(input)?, readiness, timeout)
                        .await
                })
                .await?;
                self.server.status(Some(self), request).await
            }
            "resize" => {
                let setting = preset_or_size(input)?;
                let mut resized = self.named();
                resized["viewport"] = setting.clone();
                self.server
                    .previews
                    .resize(&resized)
                    .map_err(|error| execution(error.message()))?;
                self.apply_setting(setting.clone()).await?;
                let size = self.page.viewport();
                json!({
                    "tabId": self.tab_id,
                    "setting": setting,
                    "viewport": {
                        "width": size.map_or(1280, |size| size.width),
                        "height": size.map_or(800, |size| size.height),
                    },
                })
            }
            "setColorScheme" => {
                let mut adjusted = self.named();
                adjusted["colorScheme"] = input["colorScheme"].clone();
                let snapshot = self
                    .server
                    .previews
                    .adjust(&adjusted)
                    .map_err(|error| execution(error.message()))?;
                self.apply_rendering(&snapshot).await?;
                json!({"tabId": self.tab_id, "colorScheme": input["colorScheme"]})
            }
            "snapshot" => {
                let wanted = Wanted {
                    full: input["fullScreenshot"] == true,
                    metadata_only: input["pixelsRequired"] == false,
                };
                let tab = self.clone();
                let mut snapshot = self
                    .with_screencasts_paused(async move { tab.snapshot(wanted).await })
                    .await?;
                if let Some(error) = self.load_error() {
                    snapshot["url"] = error["url"].clone();
                    snapshot["loadError"] = error;
                }
                snapshot
            }
            "click" => self
                .acting("click", self.click(&hurried()))
                .await
                .map(done)?,
            "hover" => self.acting("hover", self.hover(input)).await.map(done)?,
            "select" => self.acting("select", self.select(input)).await?,
            "drag" => self.acting("drag", self.drag(input)).await.map(done)?,
            "upload" => self.acting("upload", self.upload(input)).await.map(done)?,
            "type" => self
                .acting("type", self.type_into(&hurried()))
                .await
                .map(done)?,
            "press" => self.acting("press", self.press(input)).await.map(done)?,
            "scroll" => self.acting("scroll", self.scroll(input)).await.map(done)?,
            "evaluate" => evaluate(&self.cdp, input, request.timeout).await?,
            "waitFor" => self.wait_for(input).await.map(done)?,
            "recordingStart" => {
                let recording = self.start_recording().await?;
                json!({
                    "tabId": self.tab_id,
                    "recording": true,
                    "startedAt": recording.started_at,
                })
            }
            other => {
                return Err(execution(format!(
                    "The server browser does not know the operation {other}."
                )));
            }
        })
    }
}

impl ServerBrowser {
    /// Does what an agent asked for, or says why not in the form agents are told.
    pub async fn run(self: &Arc<Self>, request: Request) -> Result<Value> {
        let deadline = Instant::now() + request.timeout;
        let result = self.operate(&request, deadline).await;
        self.mark_used(&request);
        result.map_err(|failure| failure.into_operation(None))
    }

    fn own_tabs(&self, request: &Request) -> usize {
        self.tabs()
            .iter()
            .filter(|tab| {
                tab.thread_id == request.thread
                    && request.agent.is_some()
                    && tab.control.agent_id() == request.agent.as_deref()
            })
            .count()
    }

    pub async fn status(&self, tab: Option<&Arc<Tab>>, request: &Request) -> Value {
        let profiles = self.profiles.status();
        let with_profiles = |status: &mut Value| {
            for (key, value) in profiles.as_object().into_iter().flatten() {
                status[key] = value.clone();
            }
        };
        let Some(tab) = tab else {
            let mut status = json!({
                "available": true,
                "visible": false,
                "tabId": null,
                "url": null,
                "title": null,
                "loading": false,
            });
            with_profiles(&mut status);
            return status;
        };
        let load_error = tab.load_error();
        let url = tab.shown_url();
        let title = if url.is_null() || tab.has_dialog() {
            Value::Null
        } else {
            let read = tokio::time::timeout(STATUS_READ, tab.page.title()).await;
            let title = read.ok().and_then(std::result::Result::ok);
            json!(title.filter(|title| !title.is_empty()))
        };
        let visible = tab.is_visible();
        let is_own = |tab: &Tab| tab.control.agent_id() == request.agent.as_deref();
        let mut status = json!({"available": true, "visible": visible});
        if !visible {
            status["notVisibleReason"] = json!(NOT_VISIBLE);
        }
        status["tabId"] = json!(tab.tab_id);
        status["url"] = url;
        status["title"] = title;
        status["loading"] = json!(tab.state().loading);
        if let Some(error) = load_error {
            status["loadError"] = error;
        }
        status["control"] = json!({
            "owner": tab.owner(),
            "ownedByCaller": is_own(tab),
            "generation": tab.control.generation(),
        });
        status["dialog"] = tab.dialog_status();
        status["fileChooser"] = match &tab.state().chooser {
            Some(open) => json!({"multiple": open.chooser.multiple, "accept": open.accept}),
            None => Value::Null,
        };
        status["viewportSetting"] = tab.state().setting.clone();
        if let Some(size) = tab.page.viewport() {
            status["viewport"] = json!({"width": size.width, "height": size.height});
        }
        let tabs: Vec<Value> = self
            .tabs()
            .iter()
            .filter(|other| other.thread_id == tab.thread_id)
            .map(|other| {
                let mut listed = json!({"tabId": other.tab_id, "url": other.shown_url()});
                if let Some(opener) = &other.opener {
                    listed["openerTabId"] = json!(opener);
                }
                listed["owner"] = json!(other.owner());
                listed["ownedByCaller"] = json!(is_own(other));
                listed["visible"] = json!(other.is_visible());
                if let Some(profile) = &other.profile_id {
                    listed["profileId"] = json!(profile);
                }
                listed
            })
            .collect();
        status["tabs"] = json!(tabs);
        with_profiles(&mut status);
        let downloads: Vec<Value> = tab
            .state()
            .downloads
            .iter()
            .map(|saved| {
                json!({
                    "fileName": saved.name,
                    "path": saved.path,
                    "sizeBytes": saved.size,
                    "url": saved.url,
                    "completedAt": saved.completed_at,
                })
            })
            .collect();
        status["downloads"] = json!(downloads);
        status
    }

    async fn require_tab(self: &Arc<Self>, request: &Request) -> Result<Arc<Tab>> {
        let Some(agent) = &request.agent else {
            return Err(no_agent());
        };
        if !request.explicit && self.own_tabs(request) > 1 {
            return Err(interrupted(SEVERAL_TABS, "tabRequired"));
        }
        let tab = match &request.tab {
            None => self.latest_tab(&request.thread, Some(agent)),
            Some(tab) => self.find_tab(&request.thread, tab).await.ok(),
        };
        let tab = tab.ok_or_else(|| {
            operation(
                "PreviewAutomationTabNotFoundError",
                "No server preview tab is open for this thread. Call preview_open first.",
            )
        })?;
        if !request.only_reads() && !tab.control.agent_may_act(agent) {
            return Err(interrupted(
                "This tab belongs to another agent session. You can read it, but open your own \
                 tab to act.",
                "agentMismatch",
            ));
        }
        Ok(tab)
    }

    async fn operate(self: &Arc<Self>, request: &Request, deadline: Instant) -> Result<Value> {
        match request.operation {
            "status" => {
                let tab = match &request.tab {
                    None => self.latest_tab(&request.thread, request.agent.as_deref()),
                    Some(tab) => self.tab(&(request.thread.clone(), tab.clone())),
                };
                return Ok(self.status(tab.as_ref(), request).await);
            }
            "open" => return self.open(request, deadline).await,
            "recordingStop" => return self.stop_recording(request).await,
            _ => {}
        }
        let tab = self.require_tab(request).await?;
        let agent = request.agent.as_deref().unwrap_or_default();
        // Closing and answering must unblock an action that waits for a dialog, so neither
        // queues behind it.
        if matches!(request.operation, "close" | "dialog") {
            if request.operation == "close" && tab.control.agent_id().is_none() {
                return Err(interrupted(
                    "This tab has no agent owner. Ask the user to close it in the browser panel.",
                    "unclaimedTab",
                ));
            }
            if tab.control.controller().is_some() {
                return Err(interrupted("A human controls this tab.", "humanControl"));
            }
            if request.operation == "close" {
                self.close_tabs(&tab.thread_id, Some(&tab.tab_id)).await;
                tab.drop_from(false, false);
                return Ok(json!({}));
            }
            let input = &request.input;
            let accept = input["accept"] == true;
            if accept && tab.has_sign_in() {
                return Err(dialog_pending(
                    "Enter HTTP sign-in credentials in the Browser panel.",
                ));
            }
            let text = |key: &str| input[key].as_str().map(str::to_owned);
            tab.resolve_dialog(DialogResponse {
                accept,
                prompt: text("promptText"),
                auth_challenge: text("authChallengeId"),
                ..DialogResponse::default()
            })
            .await?;
            return Ok(self.status(Some(&tab), request).await);
        }
        if request.only_reads() && !tab.control.agent_can_act_now(agent) {
            tab.control.assert_open()?;
            if tab.has_dialog() {
                return Err(dialog_pending(
                    "A browser dialog is pending. Read preview_status.",
                ));
            }
            return tab.execute(request, deadline).await;
        }
        let (own, wanted) = (tab.clone(), request.clone());
        tab.control
            .agent(agent, Some(deadline), async move {
                if own.has_dialog() {
                    return Err(dialog_pending(DIALOG_FIRST));
                }
                let generation = own.control.generation();
                let result = own.execute(&wanted, deadline).await;
                if generation != own.control.generation() {
                    own.refs.revoke();
                }
                result
            })
            .await
    }

    async fn reused_tab(self: &Arc<Self>, request: &Request) -> Result<Option<Arc<Tab>>> {
        if request.input["reuseExistingTab"] == false {
            return Ok(None);
        }
        if !request.explicit && self.own_tabs(request) > 1 {
            return Err(interrupted(
                "Multiple tabs are open. Pass tabId or reuseExistingTab=false.",
                "tabRequired",
            ));
        }
        let Some(tab) = &request.tab else {
            return Ok(None);
        };
        let found = match self.find_tab(&request.thread, tab).await {
            Err(Failure::TabNotFound) => None,
            found => Some(found?),
        };
        if request.explicit && found.is_none() {
            let named = json!({"threadId": request.thread, "tabId": tab});
            let desktop = self
                .previews
                .find(&named)
                .is_some_and(|snapshot| snapshot["runtime"] != "server");
            return Err(if desktop {
                execution(
                    "This tab belongs to the desktop runtime. This environment's server browser \
                     cannot control desktop tabs. Omit tabId to open a server tab instead.",
                )
            } else {
                operation(
                    "PreviewAutomationTabNotFoundError",
                    "The requested server preview tab does not exist.",
                )
            });
        }
        // Another session's tab must be named; having read it grants no takeover.
        Ok(found
            .filter(|tab| request.explicit || tab.control.agent_id() == request.agent.as_deref()))
    }

    async fn open(self: &Arc<Self>, request: &Request, deadline: Instant) -> Result<Value> {
        let Some(agent) = &request.agent else {
            return Err(no_agent());
        };
        let input = &request.input;
        let url = input["url"].as_str().map(address).transpose()?;
        let existing = self.reused_tab(request).await?;
        let reused = existing.is_some();
        let tab = if let Some(tab) = existing {
            if tab.has_dialog() {
                return Err(dialog_pending(DIALOG_FIRST));
            }
            tab
        } else {
            let profile = self
                .profiles
                .resolve(input["profileId"].as_str())
                .map_err(|message| operation("PreviewAutomationUnknownProfileError", message))?;
            self.close_idle();
            let mut wanted = json!({"threadId": request.thread});
            if let Some(url) = &url {
                wanted["url"] = json!(url);
            }
            if let Some(profile) = profile {
                wanted["profileId"] = json!(profile);
            }
            wanted["runtime"] = json!("server");
            wanted["reveal"] = json!(false);
            wanted["automationOwner"] = json!(agent);
            // Opening goes on when the agent stops waiting: a launch must end before its place
            // is free again.
            let server = self.clone();
            start(
                async move { server.open_tab(wanted, None, true).await },
                Err(Failure::TabNotFound),
            )
            .await?
        };
        let (own, wanted) = (tab.clone(), request.clone());
        tab.control
            .agent(agent, Some(deadline), async move {
                own.show(&wanted, url.as_deref(), reused, deadline).await
            })
            .await
    }

    async fn stop_recording(self: &Arc<Self>, request: &Request) -> Result<Value> {
        if !request.explicit && self.own_tabs(request) > 1 {
            return Err(interrupted(SEVERAL_TABS, "tabRequired"));
        }
        let agent = request.agent.clone().unwrap_or_default();
        let mut recording = self.tabs();
        recording.retain(|tab| {
            let state = tab.state();
            tab.thread_id == request.thread
                && tab.control.agent_may_act(&agent)
                && (state.recording.is_some() || state.recording_starts > 0)
        });
        let target = request.tab.clone().or_else(|| {
            self.latest_tab(&request.thread, request.agent.as_deref())
                .map(|tab| tab.tab_id.clone())
        });
        let named = recording
            .iter()
            .find(|tab| Some(&tab.tab_id) == target.as_ref());
        let only = recording
            .first()
            .filter(|_| !request.explicit && recording.len() == 1);
        let Some(tab) = named.or(only).cloned() else {
            return Err(operation(
                "PreviewAutomationRecordingNotActiveError",
                "No recording is active for this thread.",
            ));
        };
        // Without a deadline: a late stop still has to end the capture, and cannot act twice.
        let own = tab.clone();
        tab.control
            .agent(&agent, None, async move { own.stop_recording().await })
            .await
    }
}

impl Tab {
    /// Brings an agent's tab to the address it was opened with, and on screen if asked.
    async fn show(
        self: &Arc<Self>,
        request: &Request,
        url: Option<&str>,
        reused: bool,
        deadline: Instant,
    ) -> Result<Value> {
        let timeout = request.timeout.min(NAVIGATION_TIMEOUT);
        // The first page of a new tab may already ask for a sign-in, which its status tells.
        if self.has_dialog() && (reused || !self.has_sign_in()) {
            return Err(dialog_pending(DIALOG_FIRST));
        }
        if reused {
            if let Some(url) = url {
                self.navigate(url, Some(Lifecycle::Load), timeout).await?;
            }
        } else {
            let loaded = async {
                let first = self.state().initial_navigation.clone();
                if let Some(first) = first {
                    first.await?;
                }
                if url.is_some() && !self.has_sign_in() {
                    let _ = self
                        .settle_on_auth(async {
                            Ok(self
                                .page
                                .wait_for_load_state(Lifecycle::Load, timeout)
                                .await?)
                        })
                        .await;
                }
                self.check_navigation()
            };
            if let Err(failure) = loaded.await {
                // A failed open names no tab, so a hidden one left behind would be in the way
                // later. A download fails it too, but needs its tab to be saved.
                if !is_download(&failure) {
                    self.server
                        .close_tabs(&self.thread_id, Some(&self.tab_id))
                        .await;
                    self.drop_from(false, false);
                }
                return Err(failure);
            }
        }
        let input = &request.input;
        let reveal = input
            .get("open")
            .filter(|open| open.is_boolean())
            .unwrap_or(&input["show"]);
        if *reveal != false {
            let force = *reveal == true;
            self.server
                .previews
                .request_reveal(&self.named(), force)
                .map_err(|error| execution(error.message()))?;
            if force {
                // Only a tab asked for by name is sure to reach a client.
                let left = deadline.saturating_duration_since(Instant::now());
                let mut joined = self.joined.subscribe();
                if !self.is_visible() {
                    let _ = tokio::time::timeout(REVEAL_WAIT.min(left), joined.changed()).await;
                }
            }
        }
        Ok(self.server.status(Some(self), request).await)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{navigation_url, preset_or_size};

    #[test]
    fn presets_turn_only_when_they_do_not_stand_that_way_already() {
        let turned = |preset: &str, orientation: &str| {
            let input = json!({"mode": "preset", "preset": preset, "orientation": orientation});
            let size = preset_or_size(&input).unwrap_or_default();
            (size["width"].as_u64(), size["height"].as_u64())
        };
        assert_eq!(turned("pixel-7", "landscape"), (Some(915), Some(412)));
        assert_eq!(turned("nest-hub", "landscape"), (Some(1024), Some(600)));
        assert_eq!(turned("nest-hub", "portrait"), (Some(600), Some(1024)));
    }

    #[test]
    fn a_port_target_becomes_a_local_address() {
        let url = |target| navigation_url(&json!({"target": target})).unwrap_or_default();
        assert_eq!(
            url(json!({"kind": "environment-port", "port": 5173, "path": "a?b"})),
            "http://localhost:5173/a?b"
        );
        assert_eq!(
            url(json!({"kind": "environment-port", "port": 1, "protocol": "https"})),
            "https://localhost:1"
        );
    }
}
