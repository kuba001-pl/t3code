//! The right panel's Device surface (`DevicePanel.tsx`, `DeviceWorkspace.tsx`,
//! `DeviceStreamView.tsx`, `DeviceControlsRail.tsx`): the device list, opening (booting) a
//! device, and its live screen with touch, keys and the controls rail.
//!
//! It subscribes to device state only while visible, and a device's stream runs only while it is
//! shown; closing the panel drops both, so a closed panel costs nothing.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext, Bounds, Context, Entity, FocusHandle, Focusable, FontWeight, Hsla,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, Pixels, Render, SharedString, StatefulInteractiveElement, Styled,
    Task, Window, canvas, div, px,
};
use serde::Deserialize;
use serde_json::{Value, json};
use t3_client::{CallError, StreamEvent};

use crate::bridge::{self, Pump};
use crate::device_phone;
use crate::device_stream::{self, DeviceStream, Phase, Status};
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::Session;
use crate::theme::{Theme, radius, radius_xl};
use crate::ui::{ButtonKind, Tipped, button, icon, theme};

#[path = "device_tools.rs"]
mod tools;

/// What the panel asks of its host.
pub enum DevicePanelEvent {
    /// Float the device over a thread's chat; `closes` also closes the panel (`floatActive`).
    Float {
        thread: String,
        device: Device,
        closes: bool,
    },
    /// Show the Device tab of a thread (`openDevice(..., automatic)`).
    Reveal(String),
    /// The shown device was closed or powered off: its tab goes (`closeSurface`).
    Closed(String),
    /// The surface is open but devices are off: "Set up devices" takes its place.
    NeedsSetup,
}

impl gpui_kit::EventEmitter<DevicePanelEvent> for DevicePanel {}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformAvailability {
    pub platform: String,
    pub available: bool,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Host {
    pub id: String,
    #[serde(default)]
    pub kind: String,
    pub label: String,
    #[serde(default)]
    pub platforms: Vec<PlatformAvailability>,
    #[serde(default)]
    pub agent_device_installed: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Device {
    pub host_id: String,
    pub id: String,
    pub platform: String,
    pub name: String,
    pub version: String,
    pub booted: bool,
    pub physical: bool,
    #[serde(default)]
    pub thread_id: Option<String>,
    /// A booting device's long step (downloading its OS); this server only.
    #[serde(default)]
    pub progress: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSession {
    pub thread_id: String,
    pub device_id: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceState {
    pub host_status: String,
    #[serde(default)]
    pub host_status_detail: Option<String>,
    #[serde(default)]
    pub hosts: Vec<Host>,
    #[serde(default)]
    pub devices: Vec<Device>,
    #[serde(default)]
    pub sessions: Vec<DeviceSession>,
    #[serde(default)]
    pub booting_devices: Vec<Device>,
    #[serde(default)]
    pub host_statuses: HashMap<String, Value>,
    #[serde(default)]
    pub onboarding_completed: bool,
    #[serde(default)]
    pub agent_access_enabled: bool,
}

/// The rail's open menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RailMenu {
    Rotate,
    TextSize,
    More,
}

/// The text size menu's choices (`DeviceTextSize`), as the web labels them.
const TEXT_SIZES: [(&str, &str); 4] = [
    ("small", "Small"),
    ("default", "Default"),
    ("large", "Large"),
    ("extra-large", "Extra large"),
];

pub struct DevicePanel {
    session: Entity<Session>,
    visible: bool,
    /// The Device surface was opened from the launcher.
    pub surface: bool,
    state: Option<DeviceState>,
    load_error: Option<SharedString>,
    /// Each thread's shown device, by id (the web's per-thread device surface); it shows while
    /// that thread has a session for it.
    active: HashMap<String, String>,
    /// The live screen and the device it belongs to. Input goes wherever this points, so it is
    /// rebuilt whenever the shown device changes.
    stream: Option<(String, Entity<DeviceStream>)>,
    /// Sessions in the last state, so one the agent opens shows in its thread's panel.
    seen_sessions: Option<HashSet<(String, String)>>,
    /// Devices this panel is opening; their new sessions are the user's, not an agent's.
    user_opens: HashSet<String>,
    pending: Option<Device>,
    error: Option<SharedString>,
    /// A screenshot or device-control failure, shown above the screen (`DeviceWorkspace.tsx`).
    workspace_error: Option<SharedString>,
    stopping: HashSet<String>,
    capturing: bool,
    /// The shown device's `DeviceDetail`, by device id (`useDeviceControls`).
    detail: Option<(String, Value)>,
    /// A device action is running; the controls wait for it to settle.
    acting: bool,
    menu: Option<RailMenu>,
    /// The menu a press outside just closed.
    menu_closed: Option<(RailMenu, Instant)>,
    pointer_down: bool,
    focus: FocusHandle,
    view_bounds: Rc<Cell<Bounds<Pixels>>>,
    /// The stream's status and input state when the panel last re-rendered for them.
    stream_seen: Option<(Status, bool)>,
    /// "Set up devices" is open and reads the state.
    setup: bool,
    /// A device floats over some thread's chat.
    pub floating: bool,
    /// The device shown in the 3D view; the others show flat (`DeviceStreamView`'s presentation).
    phone_view: Option<String>,
    /// The 3D viewer while the 3D view shows.
    phone: Option<device_phone::PhoneView>,
    phone_bounds: Rc<Cell<Bounds<Pixels>>>,
    /// The screen area's window origin, for overlays placed from painted bounds.
    host_origin: Rc<Cell<gpui_kit::Point<Pixels>>>,
    /// The panel's width, for the tools panel's `@[700px]` layout.
    workspace_width: Rc<Cell<f32>>,
    /// The last screenshot failure (`screenshotError`); device-control failures are
    /// `workspace_error`.
    screenshot_error: Option<SharedString>,
    /// The Device tools panel (`toolsOpen`).
    tools_open: bool,
    tools: tools::ToolsState,
    /// "Overlay element frames" (`axOverlay`) and the frames last read.
    ax_overlay: bool,
    ax_elements: Rc<Vec<tools::AxElement>>,
    ax_task: Option<Task<()>>,
    _pump: Option<Pump>,
    state_task: Option<Task<()>>,
    tasks: Vec<Task<()>>,
}

impl Focusable for DevicePanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// `DeviceError.message` in `packages/contracts/src/device.ts`.
pub(crate) fn error_message(error: &CallError) -> SharedString {
    let CallError::Failed(failure) = error else {
        return error.to_string().into();
    };
    let t3_client::t3_protocol::errors::RpcError::Other(value) = failure.as_ref() else {
        return failure
            .message()
            .unwrap_or("Device request failed.")
            .to_owned()
            .into();
    };
    let field = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or_default();
    let text = match field("_tag") {
        "DeviceBootError" => {
            let explanation = match field("reason") {
                "disk_space" => "There is not enough free disk space on its device host.",
                "timeout" => "The device did not become ready in time.",
                _ => "The simulator or emulator could not start.",
            };
            let summary = format!("Device {} failed to boot: {explanation}", field("deviceId"));
            match value.get("diagnostics").and_then(Value::as_str) {
                Some(diagnostics) => format!("{summary}\n\n{diagnostics}"),
                None => summary,
            }
        }
        "DeviceOperationError" => {
            let code = value
                .get("exitCode")
                .and_then(Value::as_i64)
                .map(|c| format!(" (exit code {c})"))
                .unwrap_or_default();
            format!(
                "Device {} failed: The device command failed{code}.",
                field("operation")
            )
        }
        "DeviceNotFoundError" => format!(
            "Device {} was not found on host {}.",
            field("deviceId"),
            field("hostId")
        ),
        "DevicePlatformUnavailableError" => format!(
            "{} devices are unavailable on host {}: {}",
            field("platform"),
            field("hostId"),
            field("reason")
        ),
        "DeviceHostUnavailableError" => format!(
            "{} is unavailable: {}",
            value
                .get("hostLabel")
                .and_then(Value::as_str)
                .map_or_else(|| format!("Device host {}", field("hostId")), str::to_owned),
            field("reason")
        ),
        "DeviceActionUnavailableError" => format!(
            "Device {} is not supported on {}.",
            field("operation"),
            field("platform")
        ),
        _ => value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Device request failed.")
            .to_owned(),
    };
    text.into()
}

impl DevicePanel {
    pub fn new(session: Entity<Session>, cx: &mut Context<Self>) -> Self {
        // A thread switch changes the shown device: the stream (and input) follow it.
        cx.observe(&session, |this, _, cx| this.sync(cx)).detach();
        Self {
            session,
            visible: false,
            surface: false,
            state: None,
            load_error: None,
            active: HashMap::new(),
            stream: None,
            seen_sessions: None,
            user_opens: HashSet::new(),
            pending: None,
            error: None,
            workspace_error: None,
            stopping: HashSet::new(),
            capturing: false,
            detail: None,
            acting: false,
            menu: None,
            menu_closed: None,
            pointer_down: false,
            focus: cx.focus_handle(),
            view_bounds: Rc::new(Cell::new(Bounds::default())),
            stream_seen: None,
            setup: false,
            floating: false,
            phone_view: None,
            phone: None,
            phone_bounds: Rc::new(Cell::new(Bounds::default())),
            host_origin: Rc::new(Cell::new(gpui_kit::Point::default())),
            workspace_width: Rc::new(Cell::new(0.)),
            screenshot_error: None,
            tools_open: false,
            tools: tools::ToolsState::default(),
            ax_overlay: false,
            ax_elements: Rc::new(Vec::new()),
            ax_task: None,
            _pump: None,
            state_task: None,
            tasks: Vec::new(),
        }
    }

    /// The thread the panel belongs to; a draft's thread id before its first send.
    fn thread_id(&self, cx: &App) -> Option<String> {
        self.session.read(cx).surface_thread_id()
    }

    /// Shows the Device surface (the right panel's active tab) or hides it. Hidden, it holds
    /// no subscription and no stream.
    pub fn show(&mut self, shown: bool, cx: &mut Context<Self>) {
        self.visible = shown;
        self.surface = shown;
        self.sync(cx);
    }

    /// The tab's title: the shown device's name.
    pub fn tab_title(&self, cx: &App) -> Option<SharedString> {
        self.active_device(cx).map(|device| device.name.into())
    }

    /// The tab's icon: the shown device's platform.
    pub fn platform_icon(&self, cx: &App) -> &'static str {
        match self.active_device(cx).as_ref().map(|d| d.platform.as_str()) {
            Some("android") => "android",
            Some("ios") => "apple",
            _ => "smartphone",
        }
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        let shown = self.visible && self.surface;
        if !shown {
            self.drop_stream(cx);
            self.sync_phone(cx);
            self.ax_task = None;
        }
        if !shown && !self.watches(cx) {
            self._pump = None;
            self.state_task = None;
            cx.notify();
            return;
        }
        if self._pump.is_none() {
            self.subscribe(cx);
        }
        self.sync_stream(cx);
        cx.notify();
    }

    /// Hidden, device state is still read while a device floats or an agent can open one
    /// (`shouldWatchEnvironmentDevices`).
    fn watches(&self, cx: &App) -> bool {
        let session = self.session.read(cx);
        let on = |key: &str| session.server_settings[key] == Value::Bool(true);
        session.client().is_some()
            && (self.setup
                || self.floating
                || on("enableDeviceSupport") && on("enableAgentDeviceAccess"))
    }

    pub fn set_setup(&mut self, open: bool, cx: &mut Context<Self>) {
        self.setup = open;
        self.sync(cx);
    }

    pub fn state(&self) -> Option<&DeviceState> {
        self.state.as_ref()
    }

    pub fn needs_setup(&self, cx: &App) -> bool {
        crate::device_setup::needed(self.state(), &self.session.read(cx).server_settings)
    }

    pub fn set_floating(&mut self, floating: bool, cx: &mut Context<Self>) {
        self.floating = floating;
        self.sync(cx);
    }

    /// The thread's session for the device is live, or no state has been read yet.
    pub fn session_live(&self, thread: &str, device: &str) -> bool {
        self.state.as_ref().is_none_or(|state| {
            state
                .sessions
                .iter()
                .any(|s| s.thread_id == thread && s.device_id == device)
        })
    }

    pub fn host_label(&self, device: &Device) -> String {
        self.state
            .as_ref()
            .and_then(|s| s.hosts.iter().find(|h| h.id == device.host_id))
            .map_or(t("Device host").to_owned(), |h| h.label.clone())
    }

    /// The shown thread and the device its panel shows.
    pub fn shown_device(&self, cx: &App) -> Option<(String, Device)> {
        Some((self.thread_id(cx)?, self.active_device(cx)?))
    }

    /// Picks the device the shown thread's panel shows.
    pub fn choose(&mut self, device: String, cx: &mut Context<Self>) {
        self.set_active(Some(device), cx);
        self.sync_stream(cx);
        cx.notify();
    }

    fn subscribe(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.session.read(cx).client().cloned() else {
            self.load_error = Some(t("You're not connected to a server yet.").into());
            return;
        };
        let subscription = match client.stream::<DeviceState>("subscribeDeviceState", json!({})) {
            Ok(subscription) => subscription,
            Err(error) => {
                self.load_error = Some(error_message(&error));
                return;
            }
        };
        let (pump, mut batches) = bridge::pump(subscription);
        self._pump = Some(pump);
        self.state_task = Some(cx.spawn(async move |this, cx| {
            while let Some(batch) = batches.recv().await {
                let alive = this.update(cx, |this, cx| {
                    for event in batch {
                        match event {
                            Ok(StreamEvent::Item(state)) => {
                                this.show_agent_opened(&state, cx);
                                this.state = Some(state);
                                if this.visible && this.surface && this.needs_setup(cx) {
                                    cx.emit(DevicePanelEvent::NeedsSetup);
                                }
                                this.load_error = None;
                            }
                            Ok(StreamEvent::Resubscribed) => {}
                            Err(error) => this.load_error = Some(error_message(&error)),
                        }
                    }
                    this.sync_stream(cx);
                    cx.notify();
                });
                if alive.is_err() {
                    return;
                }
            }
        }));
    }

    /// `applyDeviceSnapshot`: a session that appears without this panel opening it (an agent's
    /// `device_open`) becomes its thread's shown device. The first state is the baseline.
    fn show_agent_opened(&mut self, state: &DeviceState, cx: &mut Context<Self>) {
        let now: HashSet<(String, String)> = state
            .sessions
            .iter()
            .filter(|s| state.devices.iter().any(|d| d.id == s.device_id))
            .map(|s| (s.thread_id.clone(), s.device_id.clone()))
            .collect();
        let previous = self.seen_sessions.replace(now.clone());
        let Some(previous) = previous else { return };
        let floats = auto_floats(cx);
        for (thread, id) in agent_opened(&previous, &now, &self.user_opens) {
            self.active.insert(thread.clone(), id.clone());
            let device = state.devices.iter().find(|d| d.id == id).cloned();
            match device.filter(|_| floats) {
                Some(device) => cx.emit(DevicePanelEvent::Float {
                    thread,
                    device,
                    closes: false,
                }),
                None => cx.emit(DevicePanelEvent::Reveal(thread)),
            }
        }
    }

    /// The open device for this thread, if its session still exists.
    fn active_device(&self, cx: &App) -> Option<Device> {
        shown_device(self.state.as_ref()?, &self.active, &self.thread_id(cx)?)
    }

    fn set_active(&mut self, device: Option<String>, cx: &App) {
        let Some(thread) = self.thread_id(cx) else {
            return;
        };
        match device {
            Some(device) => self.active.insert(thread, device),
            None => self.active.remove(&thread),
        };
    }

    /// Ends the stream and frees its last frame's texture: the GPU atlas keeps an image until
    /// it is dropped explicitly, and the stream swaps frames with `drop_image` only while it runs.
    fn drop_stream(&mut self, cx: &mut Context<Self>) {
        if let Some((_, stream)) = self.stream.take()
            && let Some(image) = stream.update(cx, |stream, _| stream.image.take())
        {
            cx.drop_image(image, None);
        }
    }

    /// Runs the stream of the device shown now and nothing else: a different device (a thread
    /// switch, another device opened) replaces the stream, so frames and input never reach the
    /// device that was shown before. Errors and settings of the old device go with it.
    fn sync_stream(&mut self, cx: &mut Context<Self>) {
        let wanted = self
            .visible
            .then(|| self.active_device(cx))
            .flatten()
            .filter(|d| d.booted)
            .map(|d| d.id);
        let current = self.stream.as_ref().map(|(id, _)| id.clone());
        if wanted == current {
            return;
        }
        if current.is_some() || wanted.is_some() {
            self.error = None;
            self.workspace_error = None;
        }
        self.detail = None;
        self.menu = None;
        self.screenshot_error = None;
        self.stream_seen = None;
        self.drop_stream(cx);
        self.sync_phone(cx);
        let Some(id) = wanted else {
            eprintln!("device: stream stopped");
            return;
        };
        let Some((base, token)) = self.session.read(cx).media().cloned() else {
            return;
        };
        eprintln!("device: stream -> {id}");
        let stream = cx.new(|cx| DeviceStream::new(base, token, id.clone(), cx));
        cx.observe(&stream, |this, stream, cx| {
            let stream = stream.read(cx);
            let screen = stream.screen;
            let shown = (stream.status.clone(), stream.input_connected);
            // In 3D a new frame only re-composes the phone; the panel re-renders for the rest.
            let changed = this.stream_seen.replace(shown.clone()) != Some(shown);
            if let Some(device) = this.active_device(cx)
                && let Some(phone) = this.phone.as_mut()
            {
                phone.set_screen(&device.platform, &device.name, screen);
                this.render_phone(cx);
                this.compose_phone(cx);
            }
            if changed || this.phone.is_none() {
                this.sync_phone(cx);
                cx.notify();
            }
        })
        .detach();
        self.stream = Some((id.clone(), stream));
        self.load_detail(&id, cx);
    }

    /// Reads the shown device's settings, which the rail's appearance and text size controls show.
    fn load_detail(&mut self, device_id: &str, cx: &mut Context<Self>) {
        let Some(client) = self.session.read(cx).client().cloned() else {
            return;
        };
        let input = json!({"deviceId": device_id});
        let call = bridge::spawn(async move { client.call::<Value>("device.detail", input).await });
        let id = device_id.to_owned();
        self.tasks.push(cx.spawn(async move |this, cx| {
            if let Some(Ok(detail)) = call.await {
                let _ = this.update(cx, |this, cx| {
                    if this.stream.as_ref().is_some_and(|(shown, _)| *shown == id) {
                        this.detail = Some((id, detail));
                        cx.notify();
                    }
                });
            }
        }));
    }

    /// `useDeviceControls().act`: one `device.action` at a time; its reply is the new detail.
    pub fn act(&mut self, body: Value, cx: &mut Context<Self>) {
        self.menu = None;
        let Some(device) = self.active_device(cx) else {
            return;
        };
        let known = self.detail.as_ref().is_some_and(|(id, _)| *id == device.id);
        let Some(client) = self.session.read(cx).client().cloned() else {
            return;
        };
        if self.acting || !known {
            cx.notify();
            return;
        }
        let mut input = body;
        input["hostId"] = json!(device.host_id);
        input["deviceId"] = json!(device.id);
        self.acting = true;
        self.workspace_error = None;
        cx.notify();
        let call = bridge::spawn(async move { client.call::<Value>("device.action", input).await });
        let id = device.id;
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = call.await;
            let _ = this.update(cx, |this, cx| {
                this.acting = false;
                this.action_settled(matches!(result, Some(Ok(_))));
                if this.detail.as_ref().is_some_and(|(shown, _)| *shown == id) {
                    match result {
                        Some(Ok(detail)) => this.detail = Some((id, detail)),
                        Some(Err(error)) => this.workspace_error = Some(error_message(&error)),
                        None => {}
                    }
                }
                cx.notify();
            });
        }));
    }

    /// The live stream of the device shown now.
    fn stream(&self) -> Option<&Entity<DeviceStream>> {
        self.stream.as_ref().map(|(_, stream)| stream)
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.session.read(cx).client().cloned() else {
            return;
        };
        let call =
            bridge::spawn(async move { client.call::<Value>("device.list", json!({})).await });
        self.tasks.push(cx.spawn(async move |this, cx| {
            if let Some(Err(error)) = call.await {
                let _ = this.update(cx, |this, cx| {
                    this.error = Some(error_message(&error));
                    cx.notify();
                });
            }
        }));
    }

    /// The rail's 3D view / Flat view for the shown device.
    #[cfg(automation)]
    pub fn set_phone_view(&mut self, phone: bool, cx: &mut Context<Self>) {
        self.phone_view = phone
            .then(|| self.active_device(cx).map(|d| d.id))
            .flatten();
        self.sync_phone(cx);
        cx.notify();
    }

    /// Opens (booting if needed) a device for this thread and shows it.
    pub fn open_device(&mut self, device_id: &str, cx: &mut Context<Self>) {
        let Some(thread) = self.thread_id(cx) else {
            self.error = Some(t("Devices are only available from a thread.").into());
            cx.notify();
            return;
        };
        let Some(device) = self
            .state
            .as_ref()
            .and_then(|s| s.devices.iter().find(|d| d.id == device_id))
            .cloned()
        else {
            self.error = Some(format!("Device {device_id} is not listed.").into());
            cx.notify();
            return;
        };
        let Some(client) = self.session.read(cx).client().cloned() else {
            return;
        };
        self.pending = Some(device.clone());
        self.user_opens.insert(device.id.clone());
        self.error = None;
        cx.notify();
        let input = json!({
            "threadId": thread,
            "hostId": device.host_id,
            "deviceId": device.id,
            "platform": device.platform,
        });
        let call = bridge::spawn(async move { client.call::<Value>("device.open", input).await });
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = call.await;
            let _ = this.update(cx, |this, cx| {
                this.pending = None;
                this.user_opens.remove(&device.id);
                match result {
                    Some(Ok(session)) => {
                        let opened = session
                            .get("deviceId")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        // A booted AVD's session is under its new id; that is the user's too.
                        if let Some(opened) = &opened
                            && let Some(seen) = this.seen_sessions.as_mut()
                            && let Some(thread) = session.get("threadId").and_then(Value::as_str)
                        {
                            seen.insert((thread.to_owned(), opened.clone()));
                        }
                        this.set_active(opened, cx);
                        this.menu = None;
                    }
                    Some(Err(error)) => this.error = Some(error_message(&error)),
                    None => {}
                }
                this.sync_stream(cx);
                cx.notify();
            });
        }));
    }

    pub fn stop_device(&mut self, device_id: &str, cx: &mut Context<Self>) {
        let Some(device) = self
            .state
            .as_ref()
            .and_then(|s| s.devices.iter().find(|d| d.id == device_id))
            .cloned()
        else {
            return;
        };
        let Some(client) = self.session.read(cx).client().cloned() else {
            return;
        };
        self.stopping.insert(device.id.clone());
        cx.notify();
        let input =
            json!({"hostId": device.host_id, "deviceId": device.id, "platform": device.platform});
        let call =
            bridge::spawn(async move { client.call::<Value>("device.shutdown", input).await });
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = call.await;
            let _ = this.update(cx, |this, cx| {
                this.stopping.remove(&device.id);
                if let Some(Err(error)) = result {
                    this.error = Some(error_message(&error));
                }
                cx.notify();
            });
        }));
    }

    /// "Close device panel" leaves the device running; "Power off device" shuts it down.
    pub fn close_device(&mut self, power_off: bool, cx: &mut Context<Self>) {
        self.menu = None;
        let Some(device) = self.active_device(cx) else {
            self.set_active(None, cx);
            self.sync_stream(cx);
            cx.notify();
            return;
        };
        if !power_off {
            self.set_active(None, cx);
            self.sync_stream(cx);
            if let Some(thread) = self.thread_id(cx) {
                cx.emit(DevicePanelEvent::Closed(thread));
            }
            cx.notify();
            return;
        }
        let (Some(thread), Some(client)) =
            (self.thread_id(cx), self.session.read(cx).client().cloned())
        else {
            return;
        };
        let input = json!({"threadId": thread, "hostId": device.host_id, "deviceId": device.id, "shutdown": true});
        let call = bridge::spawn(async move { client.call::<Value>("device.close", input).await });
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = call.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Some(Ok(_)) => {
                        this.active.remove(&thread);
                        this.sync_stream(cx);
                        cx.emit(DevicePanelEvent::Closed(thread));
                    }
                    Some(Err(error)) => this.error = Some(error_message(&error)),
                    None => {}
                }
                cx.notify();
            });
        }));
    }

    pub fn press(&mut self, button: &str, cx: &mut Context<Self>) {
        if let Some(stream) = self.stream() {
            stream.read(cx).button(button);
        }
    }

    /// A touch at normalized 0..1 coordinates of the screen.
    pub fn touch(&mut self, phase: Phase, x: f32, y: f32, cx: &mut Context<Self>) {
        if let Some(stream) = self.stream() {
            stream.read(cx).touch(phase, x, y);
        }
    }

    /// Types `text` as HID key presses, the way keys typed on the view are sent.
    #[cfg(automation)]
    pub fn type_text(&mut self, text: &str, cx: &mut Context<Self>) {
        let Some(stream) = self.stream() else { return };
        let stream = stream.read(cx);
        for c in text.chars() {
            let Some((usage, shift)) = device_stream::hid_usage_for_char(c) else {
                continue;
            };
            send_key(stream, usage, shift);
        }
    }

    /// A named key (`enter`, `backspace`, `escape`, `tab`, `space`).
    #[cfg(automation)]
    pub fn press_key(&mut self, key: &str, cx: &mut Context<Self>) {
        if let (Some(stream), Some(usage)) = (self.stream(), device_stream::hid_usage_for_key(key))
        {
            send_key(stream.read(cx), usage, false);
        }
    }

    /// `saveScreenshot` in `DeviceWorkspace.tsx`. The web offers the PNG as a download, which
    /// the desktop app saves through the system's Save dialog; this does the same. A capture
    /// always finishes, even if another device is shown meanwhile: the user asked for it.
    pub fn screenshot(&mut self, cx: &mut Context<Self>) {
        if self.capturing {
            return;
        }
        let Some(device) = self.active_device(cx) else {
            return;
        };
        let Some((base, token)) = self.session.read(cx).media().cloned() else {
            return;
        };
        self.capturing = true;
        self.screenshot_error = None;
        cx.notify();
        let url = base.join(&format!(
            "{}/serve-{}/api/screenshot?device={}",
            device_stream::HUB,
            if device.platform == "ios" {
                "sim"
            } else {
                "emu"
            },
            query(&device.id)
        ));
        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let name = format!("{}-{millis}.png", download_stem(&device.name));
        let call = bridge::spawn(async move {
            let url = url.map_err(|e| e.to_string())?;
            let response = t3_client::http::client()
                .post(url)
                .bearer_auth(token)
                .send()
                .await
                .map_err(|e| e.to_string())?;
            if !response.status().is_success() {
                return Err(response.status().to_string());
            }
            response
                .bytes()
                .await
                .map(|b| b.to_vec())
                .map_err(|e| e.to_string())
        });
        let captured = device.id;
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = call.await;
            let save = this.update(cx, |this, cx| {
                this.capturing = false;
                cx.notify();
                match result {
                    Some(Ok(png)) => {
                        let downloads = std::env::var_os("HOME")
                            .map(|home| std::path::PathBuf::from(home).join("Downloads"))
                            .unwrap_or_default();
                        Some((png, cx.prompt_for_new_path(&downloads, Some(&name))))
                    }
                    Some(Err(error)) => {
                        eprintln!("device: screenshot of {captured} failed: {error}");
                        if this.active_device(cx).is_some_and(|d| d.id == captured) {
                            this.screenshot_error =
                                Some(t("Screenshot capture failed. Try again.").into());
                        }
                        None
                    }
                    None => None,
                }
            });
            let Ok(Some((png, chosen))) = save else {
                return;
            };
            let Ok(Ok(Some(path))) = chosen.await else {
                return;
            };
            let written = cx
                .background_spawn({
                    let path = path.clone();
                    async move { std::fs::write(path, png) }
                })
                .await;
            match written {
                Ok(()) => eprintln!("device: saved {}", path.display()),
                Err(error) => eprintln!("device: saving {} failed: {error}", path.display()),
            }
        }));
    }

    /// Maps a window position into the shown frame, as normalized 0..1 coordinates.
    /// Under a failed stream's message (`session.reconnect()`).
    fn reconnect_button(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        crate::settings::widgets::outline_button(
            "device-reconnect",
            None,
            t("Reconnect"),
            false,
            theme,
        )
        .on_click(cx.listener(|this, _, _, cx| {
            this.drop_stream(cx);
            this.sync_stream(cx);
            cx.notify();
        }))
    }

    fn normalized(&self, position: gpui_kit::Point<Pixels>, cx: &App) -> Option<(f32, f32)> {
        self.stream()?.read(cx).image.as_ref()?;
        screen_point(self.view_bounds.get(), position)
    }

    /// Follows a press over the whole window until its release (`setPointerCapture`).
    fn capture(&self, active: bool, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let entity = cx.entity().downgrade();
        canvas(
            |_, _, _| {},
            move |_, (), window, _| {
                if !active {
                    return;
                }
                let moved = entity.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                    if phase.capture() {
                        let _ = moved.update(cx, |this, cx| {
                            if event.pressed_button == Some(MouseButton::Left) {
                                this.pointer_moved(event.position, cx);
                            } else {
                                // A release this window never saw.
                                this.pointer_released(event.position, cx);
                            }
                        });
                    }
                });
                window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                    if phase.capture() && event.button == MouseButton::Left {
                        let _ =
                            entity.update(cx, |this, cx| this.pointer_released(event.position, cx));
                    }
                });
            },
        )
        .absolute()
        .size_0()
    }

    fn pointer_moved(&mut self, position: gpui_kit::Point<Pixels>, cx: &mut Context<Self>) {
        if !self.pointer_down {
            self.phone_move(position, cx);
        } else if let Some((x, y)) = self.normalized(position, cx) {
            self.touch(Phase::Move, x, y, cx);
        }
    }

    fn pointer_released(&mut self, position: gpui_kit::Point<Pixels>, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.pointer_down) {
            self.phone_up(position, cx);
        } else if let Some((x, y)) = self.normalized(position, cx) {
            self.touch(Phase::End, x, y, cx);
        }
        cx.notify();
    }

    fn on_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        if let Some(stream) = self.stream() {
            send_keystroke(&stream.clone(), event, cx);
        }
    }
}

/// The device `thread` shows: its chosen device, while the thread still has a session for it.
fn shown_device(
    state: &DeviceState,
    active: &HashMap<String, String>,
    thread: &str,
) -> Option<Device> {
    let id = active.get(thread)?;
    state
        .sessions
        .iter()
        .any(|s| s.thread_id == thread && &s.device_id == id)
        .then(|| state.devices.iter().find(|d| &d.id == id).cloned())?
}

/// Sessions in `now` but not `previous` that this panel did not open: an agent's.
fn agent_opened(
    previous: &HashSet<(String, String)>,
    now: &HashSet<(String, String)>,
    user_opens: &HashSet<String>,
) -> Vec<(String, String)> {
    let mut opened: Vec<_> = now
        .difference(previous)
        .filter(|(_, device)| !user_opens.contains(device))
        .cloned()
        .collect();
    opened.sort();
    opened
}

/// The screen's place in `bounds`: the largest rectangle with the screen's aspect ratio,
/// centered, on whole device pixels. Also its size in device pixels, which frames are scaled to.
fn screen_rect(
    bounds: Bounds<Pixels>,
    (width, height): (u32, u32),
    scale: f32,
) -> Option<(Bounds<Pixels>, (u32, u32))> {
    let (bw, bh) = (
        f32::from(bounds.size.width) * scale,
        f32::from(bounds.size.height) * scale,
    );
    if width == 0 || height == 0 || bw < 1. || bh < 1. {
        return None;
    }
    let fit = (bw / width as f32).min(bh / height as f32);
    let (w, h) = (
        (width as f32 * fit).floor().max(1.),
        (height as f32 * fit).floor().max(1.),
    );
    let rect = native_rect(bounds, w as u32, h as u32, scale)?;
    Some((rect, (w as u32, h as u32)))
}

/// With `T3_DEVICE_TRACE` set, logs each newly painted frame: the delay from the device
/// publishing it to this paint, and whether it paints texel for pixel.
fn trace_paint(
    image: &Arc<gpui_kit::RenderImage>,
    published_ns: u64,
    place: Bounds<Pixels>,
    scale: f32,
) {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    static LAST: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(usize::MAX);
    if !*ENABLED.get_or_init(|| std::env::var_os("T3_DEVICE_TRACE").is_some()) {
        return;
    }
    if LAST.swap(image.id.0, std::sync::atomic::Ordering::Relaxed) == image.id.0 {
        return;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let size = image.size(0);
    eprintln!(
        "[device-paint] publish->paint {:.2}ms image {}x{} drawn {:.1}x{:.1}",
        now.saturating_sub(published_ns) as f64 / 1e6,
        size.width.0,
        size.height.0,
        f32::from(place.size.width) * scale,
        f32::from(place.size.height) * scale,
    );
}

/// A `width` x `height` device-pixel rectangle centered in `bounds` on whole device pixels, so an
/// image that size paints texel for pixel. `None` when it does not fit.
fn native_rect(
    bounds: Bounds<Pixels>,
    width: u32,
    height: u32,
    scale: f32,
) -> Option<Bounds<Pixels>> {
    let (bw, bh) = (
        f32::from(bounds.size.width) * scale,
        f32::from(bounds.size.height) * scale,
    );
    let (w, h) = (width as f32, height as f32);
    if w > bw + 0.5 || h > bh + 0.5 || w < bw - 2.5 && h < bh - 2.5 {
        return None;
    }
    let x = (f32::from(bounds.origin.x) * scale + (bw - w) / 2.).round();
    let y = (f32::from(bounds.origin.y) * scale + (bh - h) / 2.).round();
    Some(Bounds::new(
        gpui_kit::point(px(x / scale), px(y / scale)),
        gpui_kit::size(px(w / scale), px(h / scale)),
    ))
}

/// Where in a drawn screen a window position falls, clamped to its edges (`normalizedPoint`).
pub fn screen_point(
    screen: Bounds<Pixels>,
    position: gpui_kit::Point<Pixels>,
) -> Option<(f32, f32)> {
    let (w, h) = (f32::from(screen.size.width), f32::from(screen.size.height));
    (w > 0. && h > 0.).then(|| {
        (
            (f32::from(position.x - screen.origin.x) / w).clamp(0., 1.),
            (f32::from(position.y - screen.origin.y) / h).clamp(0., 1.),
        )
    })
}

/// "Auto-show floating preview" (`browserAutoShowFloatingPreview`), on unless turned off.
pub fn auto_floats(cx: &mut App) -> bool {
    crate::settings::store::client_value("browserAutoShowFloatingPreview", cx) != Value::Bool(false)
}

pub fn input_notice(detail: Option<&SharedString>) -> String {
    match detail {
        Some(detail) => tr!("Input disconnected ({detail}), reconnecting…", detail),
        None => t("Input disconnected, reconnecting…").into(),
    }
}

/// A line over the bottom of the device screen.
pub fn notice_pill(text: String, theme: &Theme) -> gpui_kit::Div {
    div()
        .absolute()
        .left_0()
        .right_0()
        .bottom_0()
        .flex()
        .justify_center()
        .p(dp(8.))
        .child(
            div()
                .rounded(dp(6.))
                .bg(theme.background.opacity(0.85))
                .px(dp(8.))
                .py_1()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(text),
        )
}

/// A key typed on the device screen: pasted text, a named key or a character.
pub fn send_keystroke(stream: &Entity<DeviceStream>, event: &KeyDownEvent, cx: &mut App) {
    let keystroke = &event.keystroke;
    if (keystroke.modifiers.control || keystroke.modifiers.platform) && keystroke.key == "v" {
        let text = cx.read_from_clipboard().and_then(|item| item.text());
        let stream = stream.read(cx);
        for (usage, shift) in text
            .iter()
            .flat_map(|text| text.chars())
            .filter_map(device_stream::hid_usage_for_char)
        {
            send_key(stream, usage, shift);
        }
        return;
    }
    let stream = stream.read(cx);
    if keystroke.modifiers.control || keystroke.modifiers.platform || keystroke.modifiers.alt {
        return;
    }
    if let Some(usage) = device_stream::hid_usage_for_key(&keystroke.key) {
        send_key(stream, usage, false);
        return;
    }
    let typed = keystroke.key_char.as_deref().unwrap_or(&keystroke.key);
    let mut chars = typed.chars();
    if let (Some(c), None) = (chars.next(), chars.next())
        && let Some((usage, shift)) = device_stream::hid_usage_for_char(c)
    {
        send_key(stream, usage, shift);
    }
}

fn send_key(stream: &DeviceStream, usage: u16, shift: bool) {
    if shift {
        stream.key(0xe1, true);
    }
    stream.key(usage, true);
    stream.key(usage, false);
    if shift {
        stream.key(0xe1, false);
    }
}

fn query(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

/// The download name's stem: `name.replace(/[^a-z0-9-]/gi, "-")`.
fn download_stem(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

fn group_title(platform: &str, physical: bool) -> &'static str {
    match (platform, physical) {
        ("ios", true) => t("iOS Devices"),
        ("ios", false) => t("iOS Simulators"),
        (_, true) => t("Android Devices"),
        _ => t("Android Emulators"),
    }
}

/// `Button size="icon-sm" variant="ghost"`: a 28px square icon button.
fn icon_button(
    id: impl Into<gpui_kit::ElementId>,
    name: &str,
    color: Hsla,
    disabled: bool,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let hover = theme.accent;
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(28.))
        .rounded(radius())
        .when(disabled, |b| b.opacity(0.64))
        .when(!disabled, |b| {
            b.cursor_pointer().hover(move |style| style.bg(hover))
        })
        .child(icon(name, dp(16.), color))
}

/// `DeviceLoadingView.tsx`, with a still glyph where the web spins (nothing repaints on idle).
pub fn loading_view(
    name: &str,
    description: &str,
    stage_two: bool,
    message: &str,
    error: bool,
    action: Option<AnyElement>,
    theme: &Theme,
) -> gpui_kit::Div {
    let bar = |on: bool| {
        div().h(dp(4.)).flex_1().rounded_full().bg(if on {
            theme.foreground.opacity(0.6)
        } else {
            theme.muted
        })
    };
    div()
        .flex()
        .size_full()
        .items_center()
        .justify_center()
        .bg(theme.background)
        .px(dp(24.))
        .py(dp(40.))
        .child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap(dp(12.))
                .max_w(dp(384.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(dp(48.))
                        .rounded(radius_xl())
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.muted.opacity(0.3))
                        .child(icon("smartphone", dp(24.), theme.muted_foreground)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .child(name.to_owned()),
                        )
                        .when(!description.is_empty(), |d| {
                            d.child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(description.to_owned()),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .when(!error, |d| {
                            d.child(icon("circle-dashed", dp(12.), theme.muted_foreground))
                        })
                        .child(message.to_owned()),
                )
                .when(!error, |d| {
                    d.child(
                        div()
                            .flex()
                            .w(dp(96.))
                            .gap_1()
                            .child(bar(true))
                            .child(bar(stage_two)),
                    )
                })
                .children(action),
        )
}

impl DevicePanel {
    /// `DeviceNotice` in `DevicePanel.tsx`.
    fn notice_bar(&self, text: SharedString, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let color = theme.error_foreground;
        div()
            .flex()
            .items_start()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.destructive.opacity(0.05))
            .px(dp(12.))
            .py(dp(8.))
            .text_xs()
            .text_color(color)
            .child(div().mt(dp(2.)).child(icon("circle-alert", dp(14.), color)))
            .child(div().flex_1().min_w_0().child(text))
            .child(
                icon_button("dismiss-error", "x", color, false, theme)
                    .size(dp(24.))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.error = None;
                        cx.notify();
                    })),
            )
            .into_any_element()
    }

    fn device_list(
        &self,
        state: &DeviceState,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let host_label = |id: &str| {
            state
                .hosts
                .iter()
                .find(|h| h.id == id)
                .map_or(t("Device host").to_owned(), |h| h.label.clone())
        };
        let mut groups: Vec<(&str, Vec<&Device>)> = Vec::new();
        for platform in ["ios", "android"] {
            let mut devices: Vec<&Device> = state
                .devices
                .iter()
                .filter(|d| d.platform == platform)
                .collect();
            devices.sort_by(|a, b| b.booted.cmp(&a.booted).then(a.name.cmp(&b.name)));
            if !devices.is_empty() {
                groups.push((platform, devices));
            }
        }
        let pending = self.pending.as_ref().map(|d| d.id.clone());
        // `deviceHubReadiness`: this server has only the local host.
        let host_ready = state.host_status == "ready";
        let mut column = div()
            .flex()
            .flex_col()
            .gap(dp(24.))
            .w_full()
            .max_w(dp(576.))
            .mx_auto();
        if groups.is_empty() {
            column = column
                .items_center()
                .my_auto()
                .child(icon(
                    "smartphone",
                    dp(24.),
                    theme.muted_foreground.opacity(0.6),
                ))
                .child(div().max_w(dp(384.)).text_center().child(
                    if state.host_status == "failed" {
                        state
                            .host_status_detail
                            .clone()
                            .unwrap_or(t("The device hub failed to start.").into())
                    } else {
                        t("No simulators or emulators were found on this environment.").into()
                    },
                ));
        }
        for (platform, devices) in groups.iter().filter(|_| host_ready) {
            let physical = devices.iter().any(|d| d.physical);
            let mut list = div()
                .flex()
                .flex_col()
                .rounded(radius_xl())
                .border_1()
                .border_color(theme.border)
                .overflow_hidden();
            for (index, device) in devices.iter().enumerate() {
                let stopping = self.stopping.contains(&device.id);
                let is_pending = pending.as_deref() == Some(device.id.as_str());
                let meta = format!(
                    "{} · {} {}· {}",
                    host_label(&device.host_id),
                    device.version,
                    if device.physical { "· Physical " } else { "" },
                    if device.booted {
                        crate::i18n::meaning(0xa61d_c7b7_3109_0016, "Running")
                    } else {
                        crate::i18n::meaning(0xdea7_9f0b_74ad_af77, "Stopped")
                    }
                );
                let open_id = device.id.clone();
                let stop_id = device.id.clone();
                let row = div()
                    .flex()
                    .items_center()
                    .gap(dp(12.))
                    .px(dp(12.))
                    .py(dp(12.))
                    .when(index > 0, |r| r.border_t_1().border_color(theme.border))
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .size(dp(32.))
                            .rounded(radius())
                            .border_1()
                            .border_color(theme.border.opacity(0.6))
                            .child(icon("smartphone", dp(16.), theme.foreground)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .truncate()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .child(device.name.clone()),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(meta),
                            ),
                    )
                    .when(device.booted && !device.physical, |row| {
                        row.child(
                            div()
                                .id(SharedString::from(format!("stop-{}", device.id)))
                                .flex()
                                .flex_none()
                                .items_center()
                                .justify_center()
                                .size(dp(28.))
                                .rounded(radius())
                                .border_1()
                                .border_color(theme.input)
                                .when(stopping || is_pending, |b| b.opacity(0.5))
                                .cursor_pointer()
                                .child(icon(
                                    if stopping { "circle-dashed" } else { "square" },
                                    dp(14.),
                                    theme.foreground,
                                ))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.stop_device(&stop_id, cx);
                                })),
                        )
                    })
                    .child(
                        button(
                            SharedString::from(format!("open-{}", device.id)),
                            if device.booted {
                                crate::i18n::meaning(0x115c_69de_3202_f664, "Open")
                            } else {
                                crate::i18n::meaning(0x1062_57ae_43a8_93f4, "Start")
                            },
                            ButtonKind::Outline,
                            theme,
                        )
                        .when(pending.is_some() || stopping, |b| b.opacity(0.5))
                        .child(icon(
                            if is_pending {
                                "circle-dashed"
                            } else if device.booted {
                                "arrow-up-right"
                            } else {
                                "play"
                            },
                            dp(14.),
                            theme.foreground,
                        ))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.pending.is_none() {
                                this.open_device(&open_id, cx);
                            }
                        })),
                    );
                list = list.child(row);
            }
            column = column.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(dp(12.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(icon("smartphone", dp(16.), theme.muted_foreground))
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(group_title(platform, physical)),
                            ),
                    )
                    .child(list),
            );
        }
        let android_uncertain = state.host_statuses.values().any(|status| {
            status
                .get("incompletePlatforms")
                .and_then(Value::as_array)
                .is_some_and(|p| p.iter().any(|p| p == "android"))
        });
        let android_unavailable = state
            .hosts
            .iter()
            .flat_map(|h| &h.platforms)
            .any(|p| p.platform == "android" && !p.available);
        if host_ready
            && !android_uncertain
            && !android_unavailable
            && !state.devices.iter().any(|d| d.platform == "android")
        {
            column = column.child(div().max_w(dp(384.)).text_xs().child(
                t("No Android virtual devices found. Create one in Android Studio's Device Manager, then refresh."),
            ));
        }
        let stoppable: Vec<String> = state
            .devices
            .iter()
            .filter(|d| d.booted && !d.physical)
            .map(|d| d.id.clone())
            .collect();
        column = column.child(
            div()
                .flex()
                .flex_wrap()
                .gap_2()
                .when(groups.is_empty(), Styled::justify_center)
                .child(
                    button(
                        "refresh-devices",
                        t("Refresh devices"),
                        ButtonKind::Outline,
                        theme,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                )
                .when(!stoppable.is_empty(), |d| {
                    d.child(
                        button(
                            "stop-all",
                            t("Stop all devices"),
                            ButtonKind::Outline,
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            for id in &stoppable {
                                this.stop_device(id, cx);
                            }
                        })),
                    )
                }),
        );
        div()
            .id("device-list")
            .flex()
            .flex_col()
            .size_full()
            .overflow_y_scroll()
            .px(dp(20.))
            .py(dp(32.))
            .text_sm()
            .text_color(theme.muted_foreground)
            .child(column)
            .into_any_element()
    }

    /// `DeviceControlsRail.tsx` for this server's local host (`runsHostCommands`): Home, Android's
    /// Back, Recents and Rotate menu or iOS's Rotate, appearance, text size, Device tools, Save
    /// screenshot, the More menu, and the 3D / Flat / Magic Keyboard / Restore 3D view toggles.
    fn rail(&self, device: &Device, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let stream = self.stream().map(|s| s.read(cx));
        let input = stream.is_some_and(|s| s.input_connected);
        let streaming = stream.is_some_and(|s| s.status == Status::Streaming);
        let settings = self
            .detail
            .as_ref()
            .filter(|(id, _)| *id == device.id)
            .map(|(_, detail)| detail.get("settings").cloned().unwrap_or_default());
        let controls_disabled = self.acting || settings.is_none();
        let setting = |key: &str| {
            settings
                .as_ref()
                .and_then(|s| s.get(key))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        let appearance = setting("appearance");
        let text_size = setting("textSize");
        let color = theme.muted_foreground;
        let rail_button = |id: &'static str, name: &str, label: &str, enabled: bool| {
            icon_button(id, name, color, !enabled, theme).tip(label.to_owned())
        };
        // `variant="secondary"` while pressed.
        let rail_toggle =
            |id: &'static str, name: &str, label: &str, enabled: bool, pressed: bool| {
                let ink = if pressed { theme.foreground } else { color };
                icon_button(id, name, ink, !enabled, theme)
                    .when(pressed, |b| b.bg(theme.accent))
                    .tip(label.to_owned())
            };
        let divider = || {
            div()
                .my_1()
                .h(px(1.))
                .w(dp(20.))
                .flex_none()
                .bg(theme.border.opacity(0.7))
        };
        let item = |id: SharedString, glyph: Option<&str>, label: &str, destructive: bool| {
            let (color, ink) = if destructive {
                (theme.error_foreground, theme.error_foreground)
            } else {
                (theme.foreground, theme.muted_foreground)
            };
            let hover = theme.accent;
            crate::menu::reachable(div().id(id), label.to_owned(), hover)
                .flex()
                .items_center()
                .gap_2()
                .h(dp(28.))
                .px(dp(8.))
                .rounded(dp(6.))
                .text_sm()
                .line_height(dp(20.))
                .text_color(color)
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .children(glyph.map(|glyph| {
                    icon(glyph, dp(16.), ink.opacity(0.8))
                        .ml(dp(-2.))
                        .mr(dp(-2.))
                }))
                .child(div().flex_1().whitespace_nowrap().child(label.to_owned()))
        };
        let popup = || {
            crate::menu::surface(theme)
                .id("device-rail-menu")
                .flex()
                .flex_col()
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.menu_closed = this.menu.take().map(|menu| (menu, Instant::now()));
                    cx.notify();
                }))
        };
        // `MenuPopup side="left"`: 4px beside its trigger, centred on it or ending with it.
        let beside = |menu: crate::menu::Surface, rows: Option<u8>| {
            div()
                .absolute()
                .right(dp(32.))
                .map(|place| match rows {
                    Some(rows) => place.top(dp(9. - 14. * f32::from(rows))),
                    None => place.bottom_0(),
                })
                .child(menu)
        };
        let open = self.menu;
        let menu_trigger =
            |id: &'static str, glyph: &str, label: &str, menu: RailMenu, enabled: bool| {
                icon_button(id, glyph, color, !enabled, theme)
                    .when(open == Some(menu), |b| b.bg(theme.accent))
                    .when(open != Some(menu), |b| b.tip(label.to_owned()))
                    .when(enabled, |b| {
                        b.on_click(cx.listener(move |this, _, _, cx| {
                            // The press that closed the menu was on its own trigger.
                            let closed = this.menu_closed.take().is_some_and(|(open, at)| {
                                open == menu && at.elapsed() < Duration::from_millis(400)
                            });
                            this.menu = if closed || this.menu == Some(menu) {
                                None
                            } else {
                                Some(menu)
                            };
                            cx.notify();
                        }))
                    })
            };
        let mut pill = div()
            .flex()
            .flex_col()
            .flex_none()
            .items_center()
            .gap_1()
            .p(dp(8.))
            .rounded_full()
            .border_1()
            .border_color(theme.border.opacity(0.5))
            // Opaque: GPUI paints the shadow under the box, which CSS clips away.
            .bg(theme.background)
            .shadow_sm()
            .map(crate::ui::css_blur)
            .child(
                rail_button(
                    "rail-home",
                    "house",
                    crate::i18n::meaning(0x3195_1cb0_a848_89e1, "Home"),
                    input,
                )
                .on_click(cx.listener(|this, _, _, cx| this.press("home", cx))),
            );
        let keyboard_attached = self
            .phone
            .as_ref()
            .is_some_and(|p| p.device_id == device.id && p.keyboard);
        if device.platform == "android" {
            let rotate = (open == Some(RailMenu::Rotate)).then(|| {
                popup()
                    .child(
                        item("rotate-portrait".into(), None, t("Portrait"), false).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.act(
                                    json!({"type": "setOrientation", "value": "portrait"}),
                                    cx,
                                );
                            }),
                        ),
                    )
                    .child(
                        item("rotate-landscape".into(), None, t("Landscape"), false).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.act(
                                    json!({"type": "setOrientation", "value": "landscape_left"}),
                                    cx,
                                );
                            }),
                        ),
                    )
            });
            pill = pill
                .child(
                    rail_button("rail-back", "chevron-left", t("Back"), input)
                        .on_click(cx.listener(|this, _, _, cx| this.press("back", cx))),
                )
                .child(
                    rail_button("rail-recents", "square", t("Recents"), input)
                        .on_click(cx.listener(|this, _, _, cx| this.press("app_switcher", cx))),
                )
                .child(
                    div()
                        .relative()
                        .child(menu_trigger(
                            "rail-rotate",
                            "rotate-ccw",
                            t("Rotate device"),
                            RailMenu::Rotate,
                            !controls_disabled,
                        ))
                        .children(rotate.map(|menu| beside(menu, Some(2)))),
                );
        } else {
            // `handle.rotate()`: the next of serve-sim's four orientations.
            let enabled = input && !keyboard_attached;
            pill = pill.child(
                rail_button("rail-rotate", "rotate-ccw", t("Rotate device"), enabled)
                    .when(enabled, |b| {
                        b.on_click(cx.listener(|this, _, _, cx| this.rotate_ios(cx)))
                    }),
            );
        }
        let next_dark = appearance.as_deref() != Some("dark");
        let sizes = (open == Some(RailMenu::TextSize)).then(|| {
            let mut menu = popup();
            for (value, label) in TEXT_SIZES {
                let checked = text_size.as_deref() == Some(value);
                menu = menu.child(
                    item(format!("text-size-{value}").into(), None, t(label), false)
                        .justify_between()
                        .when(checked, |row| {
                            row.child(icon("check", dp(14.), theme.foreground))
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.act(json!({"type": "setTextSize", "value": value}), cx);
                        })),
                );
            }
            menu
        });
        let more = (open == Some(RailMenu::More)).then(|| {
            popup()
                .child(
                    item(
                        "menu-float".into(),
                        Some("picture-in-picture-2"),
                        t("Float device over chat"),
                        false,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.float_active(cx))),
                )
                .child(
                    item(
                        "menu-close".into(),
                        Some("x"),
                        t("Close device panel"),
                        false,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.close_device(false, cx))),
                )
                .child(div().my_1().mx_2().h(px(1.)).bg(theme.border))
                .child(
                    item(
                        "menu-power".into(),
                        Some("power"),
                        t("Power off device"),
                        true,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.close_device(true, cx))),
                )
        });
        let appearance_enabled = !controls_disabled && appearance.is_some();
        pill = pill
            .child(divider())
            .child(
                rail_button(
                    "rail-appearance",
                    if appearance.as_deref() == Some("dark") {
                        "sun"
                    } else {
                        "moon"
                    },
                    if next_dark {
                        t("Switch device to dark mode")
                    } else {
                        t("Switch device to light mode")
                    },
                    appearance_enabled,
                )
                .when(appearance_enabled, |b| {
                    b.on_click(cx.listener(move |this, _, _, cx| {
                        let value = if next_dark { "dark" } else { "light" };
                        this.act(json!({"type": "setAppearance", "value": value}), cx);
                    }))
                }),
            )
            .child(
                div()
                    .relative()
                    .child(menu_trigger(
                        "rail-text-size",
                        "type",
                        t("Device text size"),
                        RailMenu::TextSize,
                        !controls_disabled && text_size.is_some(),
                    ))
                    .children(sizes.map(|menu| beside(menu, Some(4)))),
            )
            .child(
                rail_toggle(
                    "rail-tools",
                    "sliders-horizontal",
                    t("Device tools"),
                    true,
                    self.tools_open,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.tools_open = !this.tools_open;
                    this.menu = None;
                    cx.notify();
                })),
            )
            .child(
                rail_button(
                    "rail-screenshot",
                    "camera",
                    if self.capturing {
                        t("Capturing screenshot")
                    } else {
                        t("Save screenshot")
                    },
                    streaming && !self.capturing,
                )
                .on_click(cx.listener(|this, _, _, cx| this.screenshot(cx))),
            )
            .child(
                div()
                    .relative()
                    .child(menu_trigger(
                        "rail-more",
                        "ellipsis",
                        t("More device actions"),
                        RailMenu::More,
                        true,
                    ))
                    .children(more.map(|menu| beside(menu, None))),
            );
        let phone = self.phone_shown(device, cx);
        let reason = self.phone_unavailable(device);
        let three_d = streaming && reason.is_none();
        let keyboard = phone
            && t3_device3d::resolve_model(&device.platform, &device.name)
                == Some(t3_device3d::ModelId::IpadPro13M5);
        let device_id = device.id.clone();
        pill = pill
            .child(divider())
            .child(
                rail_toggle(
                    "rail-3d",
                    "box",
                    reason.as_deref().unwrap_or(t("3D view")),
                    three_d,
                    phone,
                )
                .when(three_d, |b| {
                    b.on_click(cx.listener(move |this, _, _, cx| {
                        this.phone_view = Some(device_id.clone());
                        this.menu = None;
                        this.sync_phone(cx);
                        cx.notify();
                    }))
                }),
            )
            .child(
                rail_toggle("rail-flat", "smartphone", t("Flat view"), streaming, !phone).when(
                    streaming,
                    |b| {
                        b.on_click(cx.listener(|this, _, _, cx| {
                            this.phone_view = None;
                            this.menu = None;
                            this.sync_phone(cx);
                            cx.notify();
                        }))
                    },
                ),
            )
            .when(keyboard, |pill| {
                pill.child(
                    rail_toggle(
                        "rail-keyboard",
                        "keyboard",
                        if keyboard_attached {
                            t("Detach Magic Keyboard")
                        } else {
                            t("Attach Magic Keyboard")
                        },
                        true,
                        keyboard_attached,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_keyboard(cx))),
                )
            })
            .when(phone, |pill| {
                pill.child(
                    rail_button("rail-restore-3d", "maximize", t("Restore 3D view"), true)
                        .on_click(cx.listener(|this, _, _, cx| this.reset_view(cx))),
                )
            });
        div()
            .absolute()
            .top_0()
            .bottom_0()
            .right_0()
            .w(dp(56.))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2()
            .py(dp(12.))
            .pr(dp(8.))
            .child(pill)
            .into_any_element()
    }

    /// The 3D view shows for this device (`showPhone`).
    fn phone_shown(&self, device: &Device, cx: &App) -> bool {
        self.phone_view.as_deref() == Some(device.id.as_str())
            && self.visible
            && self.phone_unavailable(device).is_none()
            && self
                .stream()
                .is_some_and(|s| s.read(cx).status == Status::Streaming)
    }

    fn phone_unavailable(&self, device: &Device) -> Option<String> {
        device_phone::unavailable(
            t3_device3d::resolve_model(&device.platform, &device.name),
            self.ax_overlay,
        )
    }

    /// Keeps the 3D viewer in step with the shown device: made when 3D shows, dropped otherwise.
    fn sync_phone(&mut self, cx: &mut Context<Self>) {
        let shown = self
            .active_device(cx)
            .filter(|device| self.phone_shown(device, cx));
        let Some(device) = shown else {
            if let Some(phone) = self.phone.take()
                && let Some(image) = phone.image
            {
                cx.drop_image(image, None);
            }
            return;
        };
        if self
            .phone
            .as_ref()
            .is_some_and(|p| p.device_id == device.id)
        {
            return;
        }
        if let Some(image) = self.phone.take().and_then(|p| p.image) {
            cx.drop_image(image, None);
        }
        let mut phone =
            device_phone::PhoneView::new(device.id.clone(), &device.platform, &device.name);
        let screen = self.stream().and_then(|s| s.read(cx).screen);
        phone.set_screen(&device.platform, &device.name, screen);
        let model = phone
            .model
            .filter(|m| *m != t3_device3d::ModelId::IphoneDuo);
        let needs_load = model.is_some() && !phone.viewer.has_imported_model();
        self.phone = Some(phone);
        if needs_load {
            let id = device.id.clone();
            let load = cx.background_spawn(async move { device_phone::load(model) });
            self.tasks.push(cx.spawn(async move |this, cx| {
                let loaded = load.await;
                let _ = this.update(cx, |this, cx| {
                    if let Some(phone) = this.phone.as_mut().filter(|p| p.device_id == id) {
                        phone.viewer.set_model(loaded);
                        this.render_phone(cx);
                    }
                });
            }));
        }
        self.render_phone(cx);
    }

    /// Renders the phone off the UI thread when something changed; while a spring or gesture
    /// runs, each finished render asks for the next, and the last one is sharp.
    fn render_phone(&mut self, cx: &mut Context<Self>) {
        let theme = theme(cx).clone();
        let frame = self.stream().and_then(|s| s.read(cx).image.clone());
        let Some(phone) = self.phone.as_mut() else {
            return;
        };
        if !phone.wants_render() {
            return;
        }
        let Some(job) = phone.job(theme.background, theme.foreground) else {
            return;
        };
        phone.rendering = true;
        let id = phone.device_id.clone();
        let frame_id = frame.as_ref().map(|f| f.id);
        let work = cx.background_spawn(async move {
            let rendered = Arc::new(t3_device3d::render::render(&job));
            let bgra = compose_with(&rendered, frame.as_deref());
            (rendered, bgra)
        });
        self.tasks.retain(|task| !task.is_ready());
        self.tasks.push(cx.spawn(async move |this, cx| {
            let (rendered, bgra) = work.await;
            let _ = this.update(cx, |this, cx| {
                let Some(phone) = this.phone.as_mut().filter(|p| p.device_id == id) else {
                    return;
                };
                phone.rendering = false;
                let image = bgra_image(bgra, rendered.width, rendered.height);
                phone.rendered = Some(rendered);
                phone.frame_id = frame_id;
                if let Some(old) = std::mem::replace(&mut phone.image, image) {
                    cx.drop_image(old, None);
                }
                cx.notify();
                this.render_phone(cx);
                this.compose_phone(cx);
            });
        }));
    }

    /// A new device frame on the rendered phone: only the screen pixels are drawn again.
    fn compose_phone(&mut self, cx: &mut Context<Self>) {
        let frame = self.stream().and_then(|s| s.read(cx).image.clone());
        let Some(phone) = self.phone.as_mut() else {
            return;
        };
        let (Some(rendered), Some(frame)) = (phone.rendered.clone(), frame) else {
            return;
        };
        if phone.frame_id == Some(frame.id) || phone.rendering {
            return;
        }
        if phone.composing {
            phone.compose_again = true;
            return;
        }
        phone.composing = true;
        phone.frame_id = Some(frame.id);
        let id = phone.device_id.clone();
        let work = cx.background_spawn(async move {
            let bgra = compose_with(&rendered, Some(&frame));
            (bgra, rendered.width, rendered.height)
        });
        self.tasks.retain(|task| !task.is_ready());
        self.tasks.push(cx.spawn(async move |this, cx| {
            let (bgra, w, h) = work.await;
            let _ = this.update(cx, |this, cx| {
                let Some(phone) = this.phone.as_mut().filter(|p| p.device_id == id) else {
                    return;
                };
                phone.composing = false;
                // A render that started meanwhile composes the newer frame itself.
                if !phone.rendering
                    && let Some(old) = std::mem::replace(&mut phone.image, bgra_image(bgra, w, h))
                {
                    cx.drop_image(old, None);
                }
                cx.notify();
                if std::mem::take(&mut phone.compose_again) {
                    this.compose_phone(cx);
                }
            });
        }));
    }

    /// `resetView`: back to the rest pose, and an iPad with its keyboard turns landscape.
    fn reset_view(&mut self, cx: &mut Context<Self>) {
        let Some(device) = self.active_device(cx) else {
            return;
        };
        let keyboard = self.phone.as_ref().is_some_and(|p| p.keyboard);
        if device.platform == "ios" {
            let landscape = self
                .stream()
                .and_then(|s| s.read(cx).screen)
                .is_some_and(|(w, h)| w > h);
            let wanted = if keyboard {
                "landscape_right"
            } else {
                "portrait"
            };
            if landscape != keyboard
                && let Some(stream) = self.stream()
            {
                stream.read(cx).orient(wanted);
            }
        }
        if let Some(phone) = self.phone.as_mut() {
            phone.viewer.reset_pose(t3_device3d::viewer::now());
        }
        self.render_phone(cx);
    }

    fn toggle_keyboard(&mut self, cx: &mut Context<Self>) {
        let Some(phone) = self.phone.as_mut() else {
            return;
        };
        phone.gesture = None;
        phone.keyboard = !phone.keyboard;
        if phone.keyboard
            && let Some((_, stream)) = &self.stream
            && stream.read(cx).screen.is_none_or(|(w, h)| w <= h)
        {
            stream.read(cx).orient("landscape_right");
        }
        let keyboard = phone.keyboard;
        let model = device_phone::cached(None);
        let id = phone.device_id.clone();
        if !keyboard || model.is_some() {
            phone.viewer.set_accessory(model.filter(|_| keyboard));
            self.render_phone(cx);
        } else {
            let load = cx.background_spawn(async move { device_phone::load(None) });
            self.tasks.push(cx.spawn(async move |this, cx| {
                let loaded = load.await;
                let _ = this.update(cx, |this, cx| {
                    if let Some(phone) = this
                        .phone
                        .as_mut()
                        .filter(|p| p.device_id == id && p.keyboard)
                    {
                        phone.viewer.set_accessory(loaded);
                        this.render_phone(cx);
                    }
                });
            }));
        }
        cx.notify();
    }

    /// iOS `rotate`: serve-sim's next orientation after the current one.
    fn rotate_ios(&mut self, cx: &mut Context<Self>) {
        let Some(stream) = self.stream() else { return };
        let stream = stream.read(cx);
        let current = if stream.screen.is_some_and(|(w, h)| w > h) {
            1
        } else {
            0
        };
        stream.orient(IOS_ORIENTATIONS[(current + 1) % IOS_ORIENTATIONS.len()]);
    }

    /// `floatActive`: the device moves to the mini player over the chat and the panel closes.
    fn float_active(&mut self, cx: &mut Context<Self>) {
        self.menu = None;
        let Some(device) = self.active_device(cx) else {
            return;
        };
        if let Some(thread) = self.thread_id(cx) {
            cx.emit(DevicePanelEvent::Float {
                thread,
                device,
                closes: true,
            });
        }
        cx.notify();
    }

    /// A view point (0..1 of the phone's canvas) for a window position.
    fn phone_point(&self, position: gpui_kit::Point<Pixels>) -> Option<(f32, f32)> {
        let b = self.phone_bounds.get();
        if b.size.width <= px(0.) || b.size.height <= px(0.) {
            return None;
        }
        Some((
            f32::from(position.x - b.origin.x) / f32::from(b.size.width),
            f32::from(position.y - b.origin.y) / f32::from(b.size.height),
        ))
    }

    /// `interaction.begin`: on the screen it is a touch, elsewhere (or with Alt) it turns.
    fn phone_down(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        let Some(point) = self.phone_point(event.position) else {
            return;
        };
        let force_orbit = event.modifiers.alt;
        let Some(phone) = self.phone.as_mut() else {
            return;
        };
        if phone.gesture.is_some() {
            return;
        }
        let now = t3_device3d::viewer::now();
        let screen = (!force_orbit)
            .then(|| phone.viewer.screen_point(point.0, point.1, false))
            .flatten();
        match screen {
            Some(screen) => {
                phone.gesture = Some(device_phone::Gesture::Touch(screen));
                phone.viewer.set_interaction(true, false, now);
                self.touch(Phase::Begin, screen.0, screen.1, cx);
            }
            None => {
                phone.gesture = Some(device_phone::Gesture::Orbit(point));
                phone.viewer.set_interaction(true, true, now);
            }
        }
        self.render_phone(cx);
    }

    fn phone_move(&mut self, position: gpui_kit::Point<Pixels>, cx: &mut Context<Self>) {
        let Some(point) = self.phone_point(position) else {
            return;
        };
        let Some(phone) = self.phone.as_mut() else {
            return;
        };
        match phone.gesture {
            Some(device_phone::Gesture::Touch(_)) => {
                if let Some(screen) = phone.viewer.screen_point(point.0, point.1, true) {
                    phone.gesture = Some(device_phone::Gesture::Touch(screen));
                    self.touch(Phase::Move, screen.0, screen.1, cx);
                }
            }
            Some(device_phone::Gesture::Orbit(last)) => {
                phone.viewer.orbit(
                    point.0 - last.0,
                    point.1 - last.1,
                    t3_device3d::viewer::now(),
                );
                phone.gesture = Some(device_phone::Gesture::Orbit(point));
                self.render_phone(cx);
            }
            None => {}
        }
    }

    fn phone_up(&mut self, position: gpui_kit::Point<Pixels>, cx: &mut Context<Self>) {
        self.phone_move(position, cx);
        let Some(phone) = self.phone.as_mut() else {
            return;
        };
        let now = t3_device3d::viewer::now();
        match phone.gesture.take() {
            Some(device_phone::Gesture::Touch(screen)) => {
                phone.viewer.set_interaction(false, false, now);
                self.touch(Phase::End, screen.0, screen.1, cx);
            }
            Some(device_phone::Gesture::Orbit(_)) => {
                phone.viewer.set_interaction(false, true, now);
            }
            None => return,
        }
        self.render_phone(cx);
    }

    /// `bindPhoneTrackpad`: a two-finger scroll turns the phone; it lets go 1.2s after the last.
    fn phone_scroll(
        &mut self,
        event: &gpui_kit::ScrollEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let b = self.phone_bounds.get();
        let Some(phone) = self.phone.as_mut() else {
            return;
        };
        cx.stop_propagation();
        // Ctrl is a pinch, which the phone viewer does not zoom.
        if event.modifiers.control || phone.gesture.is_some() {
            return;
        }
        let delta = event.delta.pixel_delta(window.line_height());
        let Some((dx, dy)) = device_phone::wheel_orbit(
            f32::from(delta.x),
            f32::from(delta.y),
            f32::from(b.size.width),
            f32::from(b.size.height),
        ) else {
            return;
        };
        let now = t3_device3d::viewer::now();
        phone.viewer.orbit(dx, dy, now);
        phone.wheel = true;
        let ended = event.touch_phase == gpui_kit::TouchPhase::Ended;
        let id = phone.device_id.clone();
        phone.wheel_timer = (!ended).then(|| {
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(1200))
                    .await;
                let _ = this.update(cx, |this, cx| this.end_wheel(&id, cx));
            })
        });
        if ended {
            let id = phone.device_id.clone();
            self.end_wheel(&id, cx);
        }
        self.render_phone(cx);
    }

    fn end_wheel(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(phone) = self.phone.as_mut().filter(|p| p.device_id == id) else {
            return;
        };
        if !std::mem::take(&mut phone.wheel) {
            return;
        }
        phone.wheel_timer = None;
        if phone.gesture.is_none() {
            phone
                .viewer
                .set_interaction(false, true, t3_device3d::viewer::now());
        }
        self.render_phone(cx);
    }

    fn device_view(&self, device: &Device, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let host = self
            .state
            .as_ref()
            .and_then(|s| s.hosts.iter().find(|h| h.id == device.host_id))
            .map_or(t("Device host").to_owned(), |h| h.label.clone());
        let description = if device.version.is_empty() {
            host
        } else {
            format!("{host} · {}", device.version)
        };
        let Some(stream) = self.stream().map(|s| s.read(cx)) else {
            return loading_view(
                &device.name,
                &description,
                true,
                t("Connecting video…"),
                false,
                None,
                theme,
            )
            .into_any_element();
        };
        let status = stream.status.clone();
        let image = stream.image.clone();
        let input_connected = stream.input_connected;
        let input_detail = stream.input_detail.clone();
        let bounds = self.view_bounds.clone();
        let screen_size = stream.screen;
        let target = stream.target.clone();
        let published_ns = stream.published_ns;
        let phone = self.phone_shown(device, cx);
        let phone_target = target.clone();
        let ax = self.ax_elements.clone();
        // Flat (`fitDeviceFrame`): the screen fills the height beside the rail's 56px inset.
        // Absolute, so the frame's own size never stretches the panel.
        let flat = div()
            .absolute()
            .top_0()
            .bottom_0()
            .left_0()
            .right(dp(56.))
            // Painted directly: one sprite upload per new frame, nothing else. Frames arrive at
            // the drawn size in device pixels and are placed on whole pixels, so they paint 1:1.
            .child(
                canvas(
                    move |b, window, _| {
                        let scale = window.scale_factor();
                        let drawn = screen_size.and_then(|s| screen_rect(b, s, scale));
                        if let Some((_, (w, h))) = drawn {
                            target.set(w, h);
                        }
                        drawn
                    },
                    move |_, drawn, window, _| {
                        let (Some(image), Some((rect, _))) = (image, drawn) else {
                            return;
                        };
                        bounds.set(rect);
                        let size = image.size(0);
                        let place = native_rect(
                            rect,
                            size.width.0.max(0) as u32,
                            size.height.0.max(0) as u32,
                            window.scale_factor(),
                        )
                        .unwrap_or(rect);
                        let _ = window.paint_image(
                            place,
                            place,
                            gpui_kit::Corners::all(px(0.)),
                            image.clone(),
                            0,
                            false,
                        );
                        trace_paint(&image, published_ns, place, window.scale_factor());
                    },
                )
                .size_full(),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    window.focus(&this.focus, cx);
                    this.menu = None;
                    if this.view_bounds.get().contains(&event.position)
                        && let Some((x, y)) = this.normalized(event.position, cx)
                    {
                        this.pointer_down = true;
                        this.touch(Phase::Begin, x, y, cx);
                    }
                    cx.notify();
                }),
            )
            .child(self.capture(self.pointer_down, cx));
        // The accessibility overlay (`axElements`): frames over the flat screen.
        let overlay = (!phone && !ax.is_empty()).then(|| {
            let info = theme.info_foreground;
            let rect = self.view_bounds.get();
            let mut layer = div().absolute().top_0().left_0().size_full();
            for element in ax.iter() {
                let (x, y) = (
                    rect.origin.x + rect.size.width * element.x,
                    rect.origin.y + rect.size.height * element.y,
                );
                layer = layer.child(
                    div()
                        .absolute()
                        .left(x - self.host_origin.get().x)
                        .top(y - self.host_origin.get().y)
                        .w(rect.size.width * element.width)
                        .h(rect.size.height * element.height)
                        .border_1()
                        .border_color(info.opacity(0.8))
                        .bg(info.opacity(0.1))
                        .when(!element.label.is_empty(), |frame| {
                            frame.child(
                                div()
                                    .absolute()
                                    .top(dp(-14.))
                                    .left_0()
                                    .max_w_full()
                                    .truncate()
                                    .rounded(dp(2.))
                                    .bg(info)
                                    .px_1()
                                    .text_size(dp(10.))
                                    .line_height(dp(14.))
                                    .text_color(gpui_kit::white())
                                    .child(element.label.clone()),
                            )
                        }),
                );
            }
            layer
        });
        // 3D (`DevicePhoneViewport`): the phone fills the whole area under the rail.
        let phone_layer = phone.then(|| {
            let picture = self.phone.as_ref().and_then(|p| p.image.clone());
            let phone_bounds = self.phone_bounds.clone();
            let entity = cx.entity().downgrade();
            let target = phone_target;
            let extent = self
                .phone
                .as_ref()
                .map(|p| p.viewer.screen_extent())
                .unwrap_or_default();
            div()
                .id("device-phone")
                .absolute()
                .top_0()
                .bottom_0()
                .left_0()
                .right_0()
                .child(
                    canvas(
                        move |b, window, cx| {
                            let scale = window.scale_factor();
                            // Frames are scaled to the screen's drawn size, as in flat view.
                            if extent.0 > 0. {
                                target.set(
                                    (extent.0 * scale).round() as u32,
                                    (extent.1 * scale).round() as u32,
                                );
                            }
                            if phone_bounds.replace(b).size != b.size {
                                let entity = entity.clone();
                                let size =
                                    (f32::from(b.size.width), f32::from(b.size.height), scale);
                                window.defer(cx, move |_, cx| {
                                    let _ = entity.update(cx, |this, cx| {
                                        if let Some(phone) = this.phone.as_mut()
                                            && phone.viewport != size
                                        {
                                            phone.viewport = size;
                                            phone.viewer.resize(size.0, size.1, size.2);
                                            this.render_phone(cx);
                                        }
                                    });
                                });
                            }
                        },
                        move |b, _, window, _| {
                            if let Some(image) = picture {
                                let _ = window.paint_image(
                                    b,
                                    b,
                                    gpui_kit::Corners::all(px(0.)),
                                    image,
                                    0,
                                    false,
                                );
                            }
                        },
                    )
                    .size_full(),
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, event: &MouseDownEvent, window, cx| {
                        window.focus(&this.focus, cx);
                        this.menu = None;
                        this.phone_down(event, cx);
                        cx.notify();
                    }),
                )
                .child(self.capture(self.phone.as_ref().is_some_and(|p| p.gesture.is_some()), cx))
                .on_scroll(
                    cx.listener(|this, event: &gpui_kit::ScrollEvent, window, cx| {
                        this.phone_scroll(event, window, cx);
                    }),
                )
        });
        let origin = self.host_origin.clone();
        let host_area = div()
            .id("device-screen")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| this.on_key(event, cx)))
            .relative()
            .flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .items_center()
            .justify_center()
            .overflow_hidden()
            .child(
                canvas(move |b, _, _| origin.set(b.origin), |_, _, _, _| {})
                    .absolute()
                    .size_full(),
            )
            .when(!phone, |d| d.child(flat))
            .children(overlay)
            .children(phone_layer)
            .when(status == Status::Streaming && !input_connected, |d| {
                d.child(notice_pill(input_notice(input_detail.as_ref()), theme))
            })
            .when(status != Status::Streaming, |d| {
                let (message, error) = match &status {
                    Status::Failed(message) => (message.to_string(), true),
                    _ => (t("Connecting video…").to_owned(), false),
                };
                d.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                        .child(loading_view(
                            &device.name,
                            &description,
                            true,
                            &message,
                            error,
                            error.then(|| self.reconnect_button(theme, cx).into_any_element()),
                            theme,
                        )),
                )
            });
        let wide = self.workspace_width.get() >= 700.;
        let width_probe = self.workspace_width.clone();
        let probe_entity = cx.entity().downgrade();
        let tools = self
            .tools_open
            .then(|| self.tools_panel(device, wide, theme, cx));
        div()
            .relative()
            .flex()
            .size_full()
            .min_h_0()
            .bg(theme.background)
            .child(
                canvas(
                    move |b, window, cx| {
                        let width = f32::from(b.size.width);
                        // Crossing the `@[700px]` container width lays the tools panel out again.
                        if (width_probe.replace(width) >= 700.) != (width >= 700.) {
                            let entity = probe_entity.clone();
                            window.defer(cx, move |_, cx| {
                                let _ = entity.update(cx, |_, cx| cx.notify());
                            });
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .children(
                        self.screenshot_error
                            .clone()
                            .or_else(|| {
                                (!self.tools_open)
                                    .then(|| self.workspace_error.clone())
                                    .flatten()
                            })
                            .map(|error| {
                                div()
                                    .px(dp(12.))
                                    .py(dp(8.))
                                    .text_xs()
                                    .text_color(theme.error_foreground)
                                    .child(error)
                            }),
                    )
                    .child(
                        div()
                            .relative()
                            .flex()
                            .flex_1()
                            .min_h_0()
                            .child(host_area)
                            .child(self.rail(device, theme, cx)),
                    ),
            )
            .children(tools)
            .into_any_element()
    }
}

/// serve-sim's orientations, in the order its rotate cycles them.
const IOS_ORIENTATIONS: [&str; 4] = [
    "portrait",
    "landscape_left",
    "portrait_upside_down",
    "landscape_right",
];

fn compose_with(
    rendered: &t3_device3d::render::Rendered,
    frame: Option<&gpui_kit::RenderImage>,
) -> Vec<u8> {
    let frame = frame.and_then(|f| {
        let size = f.size(0);
        Some((
            f.as_bytes(0)?,
            size.width.0.max(0) as u32,
            size.height.0.max(0) as u32,
        ))
    });
    t3_device3d::render::compose(rendered, frame)
}

fn bgra_image(bgra: Vec<u8>, width: u32, height: u32) -> Option<Arc<gpui_kit::RenderImage>> {
    // GPUI images are BGRA, carried in `image`'s RGBA buffer type.
    let buffer = image::RgbaImage::from_raw(width, height, bgra)?;
    Some(Arc::new(gpui_kit::RenderImage::new(vec![
        image::Frame::new(buffer),
    ])))
}

impl Render for DevicePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.prepare_tools(window, cx);
        let theme = theme(cx).clone();
        let active = self.active_device(cx);
        let blocked = self.state.is_some() && self.needs_setup(cx);
        if !self.surface || blocked {
            return div().into_any_element();
        }
        let mut root = div()
            .flex()
            .flex_col()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground);
        let thread = self.thread_id(cx);
        let booting: Vec<String> = self
            .state
            .as_ref()
            .map(|s| {
                s.booting_devices
                    .iter()
                    .filter(|d| d.thread_id == thread)
                    .map(|d| d.name.clone())
                    .collect()
            })
            .unwrap_or_default();
        if active.is_none() && !booting.is_empty() {
            root = root.child(
                div()
                    .border_b_1()
                    .border_color(theme.border)
                    .px(dp(12.))
                    .py(dp(8.))
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(tr!(
                        "Starting {}… This can take a minute.",
                        _ = booting.join(", ")
                    )),
            );
        }
        if let Some(error) = self.error.clone() {
            root = root.child(self.notice_bar(error, &theme, cx));
        }
        let body = if thread.is_none() {
            loading_view(
                t("Devices"),
                "",
                false,
                t("Devices are only available from a thread."),
                true,
                None,
                &theme,
            )
            .into_any_element()
        } else if let Some(device) = &active {
            self.device_view(device, &theme, cx)
        } else if let Some(pending) = &self.pending {
            let host = self
                .state
                .as_ref()
                .and_then(|s| s.hosts.iter().find(|h| h.id == pending.host_id))
                .map_or(t("Device host").to_owned(), |h| h.label.clone());
            let progress = self.state.as_ref().and_then(|s| {
                s.booting_devices
                    .iter()
                    .find(|d| d.id == pending.id)
                    .and_then(|d| d.progress.clone())
                    .filter(|_| {
                        self.session.read(cx).server_settings["x86simEnabled"] == Value::Bool(true)
                    })
            });
            loading_view(
                &pending.name,
                &if pending.version.is_empty() {
                    host
                } else {
                    format!("{host} · {}", pending.version)
                },
                false,
                progress.as_deref().unwrap_or(if pending.booted {
                    t("Opening device…")
                } else {
                    t("Starting device…")
                }),
                false,
                None,
                &theme,
            )
            .into_any_element()
        } else if let Some(state) = &self.state {
            self.device_list(state, &theme, cx)
        } else {
            let (message, error) = match &self.load_error {
                Some(error) => (error.to_string(), true),
                None => (t("Finding devices…").to_owned(), false),
            };
            loading_view(t("Devices"), "", false, &message, error, None, &theme).into_any_element()
        };
        // Absolute fill: a definite size for the body, whatever the frame or list measures.
        root.child(
            div().relative().flex_1().min_h_0().child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left_0()
                    .right_0()
                    .child(body),
            ),
        )
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_the_rust_servers_state() {
        let state: DeviceState = serde_json::from_value(json!({
            "hostStatus": "ready",
            "hostStatuses": {"local": {"status": "ready"}},
            "hosts": [{"id": "local", "label": "This machine", "kind": "local",
                "platforms": [{"platform": "ios", "available": true, "reason": "no input"}],
                "hubInstalled": true, "agentDeviceInstalled": false}],
            "devices": [{"hostId": "local", "id": "emulator-5554", "platform": "android",
                "name": "t3-pixel", "version": "Android 17", "booted": true, "physical": false,
                "backend": "android"}],
            "sessions": [{"threadId": "t", "hostId": "local", "deviceId": "emulator-5554",
                "platform": "android", "openedAt": "2026-12-12T00:00:00.000Z"}],
            "bootingDevices": [],
            "onboardingCompleted": true, "agentAccessEnabled": true,
            "hubBasePath": "/api/device-hub", "revision": 3,
        }))
        .unwrap();
        assert_eq!(state.devices[0].name, "t3-pixel");
        assert!(state.hosts[0].platforms[0].available);
        assert_eq!(state.sessions[0].device_id, "emulator-5554");
    }

    fn two_threads() -> DeviceState {
        serde_json::from_value(json!({
            "hostStatus": "ready",
            "devices": [
                {"hostId": "local", "id": "emulator-5554", "platform": "android",
                    "name": "t3-pixel", "version": "Android 17", "booted": true, "physical": false},
                {"hostId": "local", "id": "iphone-18-pro", "platform": "ios",
                    "name": "iphone-18-pro", "version": "iOS 27.2", "booted": true, "physical": false},
            ],
            "sessions": [
                {"threadId": "a", "deviceId": "emulator-5554"},
                {"threadId": "b", "deviceId": "iphone-18-pro"},
            ],
        }))
        .unwrap()
    }

    #[test]
    fn each_thread_shows_its_own_device() {
        let state = two_threads();
        let active: HashMap<String, String> = [
            ("a".to_owned(), "emulator-5554".to_owned()),
            ("b".to_owned(), "iphone-18-pro".to_owned()),
        ]
        .into();
        let shown = |thread| shown_device(&state, &active, thread).map(|d| d.id);
        assert_eq!(shown("a").as_deref(), Some("emulator-5554"));
        // After a thread switch the panel names, streams and sends input to the other device.
        assert_eq!(shown("b").as_deref(), Some("iphone-18-pro"));
        assert_eq!(shown("c"), None);
        // A device the thread has no session for is not shown, even if it was chosen.
        let stale: HashMap<String, String> = [("b".to_owned(), "emulator-5554".to_owned())].into();
        assert!(shown_device(&state, &stale, "b").is_none());
    }

    #[test]
    fn sessions_the_panel_did_not_open_are_the_agents() {
        let pair = |t: &str, d: &str| (t.to_owned(), d.to_owned());
        let previous: HashSet<_> = [pair("a", "emulator-5554")].into();
        let now: HashSet<_> = [
            pair("a", "emulator-5554"),
            pair("b", "iphone-18-pro"),
            pair("a", "emulator-5556"),
        ]
        .into();
        let user: HashSet<String> = ["emulator-5556".to_owned()].into();
        assert_eq!(
            agent_opened(&previous, &now, &user),
            [pair("b", "iphone-18-pro")]
        );
    }

    #[test]
    fn spells_out_device_errors() {
        let error = CallError::Failed(Box::new(t3_client::t3_protocol::errors::RpcError::Other(
            json!({"_tag": "DeviceBootError", "hostId": "local", "deviceId": "t3-pixel",
                "reason": "timeout", "cause": {}}),
        )));
        assert_eq!(
            error_message(&error).as_ref(),
            "Device t3-pixel failed to boot: The device did not become ready in time."
        );
    }
}
