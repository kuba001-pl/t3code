//! The right panel's Device surface (`DevicePanel.tsx`, `DeviceWorkspace.tsx`,
//! `DeviceStreamView.tsx`, `DeviceControlsRail.tsx`): the device list, opening (booting) a
//! device, and its live screen with touch, keys and the controls rail.
//!
//! It subscribes to device state only while visible, and a device's stream runs only while it is
//! shown; closing the panel drops both, so a closed panel costs nothing.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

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
use crate::device_frame;
use crate::device_stream::{self, DeviceStream, Phase, Status};
use crate::session::{Selection, Session};
use crate::theme::{RADIUS, RADIUS_XL, TOPBAR_HEIGHT, Theme};
use crate::ui::{ButtonKind, button, icon, theme};

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformAvailability {
    pub platform: String,
    pub available: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Host {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub platforms: Vec<PlatformAvailability>,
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

#[derive(Clone, Debug, Deserialize)]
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
    /// The shown device's `DeviceDetail.settings`, by device id (`useDeviceControls`).
    detail: Option<(String, Value)>,
    /// A device action is running; the controls wait for it to settle.
    acting: bool,
    menu: Option<RailMenu>,
    pointer_down: bool,
    focus: FocusHandle,
    view_bounds: Rc<Cell<Bounds<Pixels>>>,
    /// The device shown in the 3D view; the others show flat (`DeviceStreamView`'s presentation).
    phone_view: Option<String>,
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
        cx.observe(&session, |this, _, cx| {
            this.sync_stream(cx);
            cx.notify();
        })
        .detach();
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
            pointer_down: false,
            focus: cx.focus_handle(),
            view_bounds: Rc::new(Cell::new(Bounds::default())),
            phone_view: None,
            _pump: None,
            state_task: None,
            tasks: Vec::new(),
        }
    }

    fn thread_id(&self, cx: &App) -> Option<String> {
        match &self.session.read(cx).selection {
            Selection::Thread(id) => Some(id.clone()),
            _ => None,
        }
    }

    /// Shows or hides the panel. Hidden, it holds no subscription and no stream.
    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        self.visible = visible;
        self.sync(cx);
    }

    /// Opens the Device surface (the launcher's "Device" row).
    pub fn open_surface(&mut self, cx: &mut Context<Self>) {
        self.surface = true;
        self.sync(cx);
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        let wanted = self.visible && self.surface;
        if !wanted {
            self._pump = None;
            self.state_task = None;
            self.drop_stream(cx);
            cx.notify();
            return;
        }
        if self._pump.is_none() {
            self.subscribe(cx);
        }
        self.sync_stream(cx);
        cx.notify();
    }

    fn subscribe(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.session.read(cx).client().cloned() else {
            self.load_error = Some("Not connected to a server.".into());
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
        let current = self.thread_id(cx);
        for (thread, device) in agent_opened(&previous, &now, &self.user_opens) {
            if current.as_ref() == Some(&thread) {
                self.surface = true;
            }
            self.active.insert(thread, device);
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

    /// Runs the stream of the device shown now and nothing else: a different device (a thread
    /// switch, another device opened) replaces the stream, so frames and input never reach the
    /// device that was shown before. Errors and settings of the old device go with it.
    /// Ends the stream and frees its last frame's texture: the GPU atlas keeps an image until
    /// it is dropped explicitly, and the stream swaps frames with `drop_image` only while it runs.
    fn drop_stream(&mut self, cx: &mut Context<Self>) {
        if let Some((_, stream)) = self.stream.take()
            && let Some(image) = stream.update(cx, |stream, _| stream.image.take())
        {
            cx.drop_image(image, None);
        }
    }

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
        self.drop_stream(cx);
        let Some(id) = wanted else {
            eprintln!("device: stream stopped");
            return;
        };
        let Some((base, token)) = self.session.read(cx).media().cloned() else {
            return;
        };
        eprintln!("device: stream -> {id}");
        let stream = cx.new(|cx| DeviceStream::new(base, token, id.clone(), cx));
        cx.observe(&stream, |_, _, cx| cx.notify()).detach();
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
                        this.detail = Some((id, settings_of(&detail)));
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
                if this.detail.as_ref().is_some_and(|(shown, _)| *shown == id) {
                    match result {
                        Some(Ok(detail)) => this.detail = Some((id, settings_of(&detail))),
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

    /// Opens (booting if needed) a device for this thread and shows it.
    /// The rail's 3D view / Flat view for the shown device.
    pub fn set_phone_view(&mut self, phone: bool, cx: &mut Context<Self>) {
        self.phone_view = phone
            .then(|| self.active_device(cx).map(|d| d.id))
            .flatten();
        cx.notify();
    }

    pub fn open_device(&mut self, device_id: &str, cx: &mut Context<Self>) {
        let Some(thread) = self.thread_id(cx) else {
            self.error = Some("Devices are only available from a thread.".into());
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
        self.set_active(None, cx);
        self.sync_stream(cx);
        cx.notify();
        if !power_off {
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
            if let Some(Err(error)) = call.await {
                let _ = this.update(cx, |this, cx| {
                    this.error = Some(error_message(&error));
                    cx.notify();
                });
            }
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
        self.workspace_error = None;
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
            let response = reqwest::Client::new()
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
                            this.workspace_error =
                                Some("Screenshot capture failed. Try again.".into());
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
    fn normalized(&self, position: gpui_kit::Point<Pixels>, cx: &App) -> Option<(f32, f32)> {
        self.stream()?.read(cx).image.as_ref()?;
        let fitted = self.view_bounds.get();
        if fitted.size.width <= px(0.) || fitted.size.height <= px(0.) {
            return None;
        }
        let x = f32::from(position.x - fitted.origin.x) / f32::from(fitted.size.width);
        let y = f32::from(position.y - fitted.origin.y) / f32::from(fitted.size.height);
        ((0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y)).then_some((x, y))
    }

    fn on_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        if keystroke.modifiers.control || keystroke.modifiers.platform || keystroke.modifiers.alt {
            return;
        }
        let Some(stream) = self.stream() else { return };
        let stream = stream.read(cx);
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
    image: &std::sync::Arc<gpui_kit::RenderImage>,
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

fn settings_of(detail: &Value) -> Value {
    detail.get("settings").cloned().unwrap_or_default()
}

fn group_title(platform: &str, physical: bool) -> &'static str {
    match (platform, physical) {
        ("ios", true) => "iOS Devices",
        ("ios", false) => "iOS Simulators",
        (_, true) => "Android Devices",
        _ => "Android Emulators",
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
        .size(px(28.))
        .rounded(RADIUS)
        .when(disabled, |b| b.opacity(0.5))
        .when(!disabled, |b| {
            b.cursor_pointer().hover(move |style| style.bg(hover))
        })
        .child(icon(name, px(16.), color))
}

/// `DeviceLoadingView.tsx`, with a still glyph where the web spins (nothing repaints on idle).
fn loading_view(
    name: &str,
    description: &str,
    stage_two: bool,
    message: &str,
    error: bool,
    theme: &Theme,
) -> gpui_kit::Div {
    let bar = |on: bool| {
        div().h(px(4.)).flex_1().rounded_full().bg(if on {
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
        .px(px(24.))
        .py(px(40.))
        .child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(12.))
                .max_w(px(384.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(48.))
                        .rounded(RADIUS_XL)
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.muted.opacity(0.3))
                        .child(icon("smartphone", px(24.), theme.muted_foreground)),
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
                        .text_color(if error {
                            theme.error_foreground
                        } else {
                            theme.muted_foreground
                        })
                        .when(!error, |d| {
                            d.child(icon("circle-dashed", px(12.), theme.muted_foreground))
                        })
                        .child(message.to_owned()),
                )
                .when(!error, |d| {
                    d.child(
                        div()
                            .flex()
                            .w(px(96.))
                            .gap_1()
                            .child(bar(true))
                            .child(bar(stage_two)),
                    )
                }),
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
            .px(px(12.))
            .py(px(8.))
            .text_xs()
            .text_color(color)
            .child(div().mt(px(2.)).child(icon("circle-alert", px(14.), color)))
            .child(div().flex_1().min_w_0().child(text))
            .child(
                icon_button("dismiss-error", "x", color, false, theme)
                    .size(px(24.))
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
                .map_or("Device host".to_owned(), |h| h.label.clone())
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
            .gap(px(24.))
            .w_full()
            .max_w(px(576.))
            .mx_auto();
        if groups.is_empty() {
            column = column
                .items_center()
                .my_auto()
                .child(icon(
                    "smartphone",
                    px(24.),
                    theme.muted_foreground.opacity(0.6),
                ))
                .child(div().max_w(px(384.)).text_center().child(
                    if state.host_status == "failed" {
                        state
                            .host_status_detail
                            .clone()
                            .unwrap_or("The device hub failed to start.".into())
                    } else {
                        "No simulators or emulators were found on this environment.".into()
                    },
                ));
        }
        for (platform, devices) in groups.iter().filter(|_| host_ready) {
            let physical = devices.iter().any(|d| d.physical);
            let mut list = div()
                .flex()
                .flex_col()
                .rounded(RADIUS_XL)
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
                    if device.booted { "Running" } else { "Stopped" }
                );
                let open_id = device.id.clone();
                let stop_id = device.id.clone();
                let row = div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .px(px(12.))
                    .py(px(12.))
                    .when(index > 0, |r| r.border_t_1().border_color(theme.border))
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .size(px(32.))
                            .rounded(RADIUS)
                            .border_1()
                            .border_color(theme.border.opacity(0.6))
                            .child(icon("smartphone", px(16.), theme.foreground)),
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
                                .size(px(28.))
                                .rounded(RADIUS)
                                .border_1()
                                .border_color(theme.input)
                                .when(stopping || is_pending, |b| b.opacity(0.5))
                                .cursor_pointer()
                                .child(icon(
                                    if stopping { "circle-dashed" } else { "square" },
                                    px(14.),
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
                            if device.booted { "Open" } else { "Start" },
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
                            px(14.),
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
                    .gap(px(12.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(icon("smartphone", px(16.), theme.muted_foreground))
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
            column = column.child(div().max_w(px(384.)).text_xs().child(
                "No Android virtual devices found. Create one in Android Studio's Device Manager, then refresh.",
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
                        "Refresh devices",
                        ButtonKind::Outline,
                        theme,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                )
                .when(!stoppable.is_empty(), |d| {
                    d.child(
                        button("stop-all", "Stop all devices", ButtonKind::Outline, theme)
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
            .px(px(20.))
            .py(px(32.))
            .text_sm()
            .text_color(theme.muted_foreground)
            .child(column)
            .into_any_element()
    }

    /// `DeviceControlsRail.tsx` for this server's local host: Home, Android's Back, Recents and
    /// Rotate menu, appearance, text size, Save screenshot and the More menu. Not here: the
    /// Device tools panel, Float device over chat, the 3D/flat views and iOS rotation (x86sim
    /// cannot rotate).
    fn rail(&self, device: &Device, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let stream = self.stream().map(|s| s.read(cx));
        let input = stream.is_some_and(|s| s.input_connected);
        let streaming = stream.is_some_and(|s| s.status == Status::Streaming);
        let settings = self
            .detail
            .as_ref()
            .filter(|(id, _)| *id == device.id)
            .map(|(_, settings)| settings.clone());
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
        let color = theme.foreground;
        let rail_button = |id: &'static str, name: &str, enabled: bool| {
            icon_button(id, name, color, !enabled, theme)
        };
        let divider = || {
            div()
                .my_1()
                .h(px(1.))
                .w(px(20.))
                .flex_none()
                .bg(theme.border.opacity(0.7))
        };
        let item = |id: SharedString, glyph: Option<&str>, label: &str, destructive: bool| {
            let color = if destructive {
                theme.error_foreground
            } else {
                theme.foreground
            };
            let hover = theme.accent;
            div()
                .id(id)
                .flex()
                .items_center()
                .gap_2()
                .h(px(32.))
                .px(px(8.))
                .rounded(RADIUS)
                .text_sm()
                .text_color(color)
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .children(glyph.map(|glyph| icon(glyph, px(16.), color)))
                .child(div().flex_1().child(label.to_owned()))
        };
        // `MenuPopup side="left"`: beside its trigger, painted over the screen.
        let popup = |align_end: bool| {
            div()
                .absolute()
                .right(px(36.))
                .when(align_end, Styled::bottom_0)
                .when(!align_end, Styled::top_0)
                .flex()
                .flex_col()
                .p_1()
                .rounded(RADIUS)
                .border_1()
                .border_color(theme.border)
                .bg(theme.popover)
                .shadow_md()
        };
        let open = self.menu;
        let menu_trigger = |id: &'static str, glyph: &str, menu: RailMenu, enabled: bool| {
            rail_button(id, glyph, enabled)
                .when(open == Some(menu), |b| b.bg(theme.accent))
                .when(enabled, |b| {
                    b.on_click(cx.listener(move |this, _, _, cx| {
                        this.menu = if this.menu == Some(menu) {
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
            .items_center()
            .gap_1()
            .p(px(8.))
            .rounded_full()
            .border_1()
            .border_color(theme.border.opacity(0.5))
            .bg(theme.background.opacity(0.8))
            .child(
                rail_button("rail-home", "house", input)
                    .on_click(cx.listener(|this, _, _, cx| this.press("home", cx))),
            );
        if device.platform == "android" {
            let rotate = (open == Some(RailMenu::Rotate)).then(|| {
                popup(false)
                    .min_w(px(128.))
                    .child(
                        item("rotate-portrait".into(), None, "Portrait", false).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.act(
                                    json!({"type": "setOrientation", "value": "portrait"}),
                                    cx,
                                );
                            }),
                        ),
                    )
                    .child(
                        item("rotate-landscape".into(), None, "Landscape", false).on_click(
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
                    rail_button("rail-back", "chevron-left", input)
                        .on_click(cx.listener(|this, _, _, cx| this.press("back", cx))),
                )
                .child(
                    rail_button("rail-recents", "square", input)
                        .on_click(cx.listener(|this, _, _, cx| this.press("app_switcher", cx))),
                )
                .child(
                    div()
                        .relative()
                        .child(menu_trigger(
                            "rail-rotate",
                            "rotate-ccw",
                            RailMenu::Rotate,
                            !controls_disabled,
                        ))
                        .children(rotate),
                );
        }
        let next_dark = appearance.as_deref() != Some("dark");
        let sizes = (open == Some(RailMenu::TextSize)).then(|| {
            let mut menu = popup(false).min_w(px(160.));
            for (value, label) in TEXT_SIZES {
                let checked = text_size.as_deref() == Some(value);
                menu = menu.child(
                    item(format!("text-size-{value}").into(), None, label, false)
                        .justify_between()
                        .when(checked, |row| {
                            row.child(icon("check", px(14.), theme.foreground))
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.act(json!({"type": "setTextSize", "value": value}), cx);
                        })),
                );
            }
            menu
        });
        let more = (open == Some(RailMenu::More)).then(|| {
            popup(true)
                .min_w(px(200.))
                .child(
                    item("menu-close".into(), Some("x"), "Close device panel", false)
                        .on_click(cx.listener(|this, _, _, cx| this.close_device(false, cx))),
                )
                .child(div().my_1().h(px(1.)).bg(theme.border))
                .child(
                    item("menu-power".into(), Some("power"), "Power off device", true)
                        .on_click(cx.listener(|this, _, _, cx| this.close_device(true, cx))),
                )
        });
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
                    !controls_disabled && appearance.is_some(),
                )
                .when(!controls_disabled && appearance.is_some(), |b| {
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
                        RailMenu::TextSize,
                        !controls_disabled && text_size.is_some(),
                    ))
                    .children(sizes),
            )
            .child(
                rail_button("rail-screenshot", "camera", streaming && !self.capturing)
                    .on_click(cx.listener(|this, _, _, cx| this.screenshot(cx))),
            )
            .child(
                div()
                    .relative()
                    .child(menu_trigger("rail-more", "ellipsis", RailMenu::More, true))
                    .children(more),
            );
        // The 3D / Flat toggle and, in 3D, "Restore 3D view" (`resetView`: back to portrait).
        let phone = self.phone_view.as_deref() == Some(device.id.as_str());
        let pressed = theme.accent;
        let device_id = device.id.clone();
        pill =
            pill.child(divider())
                .child(
                    rail_button("rail-3d", "box", streaming)
                        .when(phone, |b| b.bg(pressed))
                        .when(streaming, |b| {
                            b.on_click(cx.listener(move |this, _, _, cx| {
                                this.phone_view = Some(device_id.clone());
                                cx.notify();
                            }))
                        }),
                )
                .child(
                    rail_button("rail-flat", "smartphone", streaming)
                        .when(!phone, |b| b.bg(pressed))
                        .when(streaming, |b| {
                            b.on_click(cx.listener(|this, _, _, cx| {
                                this.phone_view = None;
                                cx.notify();
                            }))
                        }),
                )
                .when(phone, |pill| {
                    let landscape = stream.and_then(|s| s.screen).is_some_and(|(w, h)| w > h);
                    pill.child(rail_button("rail-restore-3d", "maximize", true).on_click(
                        cx.listener(move |this, _, _, cx| {
                            if landscape {
                                this.act(
                                    json!({"type": "setOrientation", "value": "portrait"}),
                                    cx,
                                );
                            }
                        }),
                    ))
                });
        div()
            .absolute()
            .top_0()
            .bottom_0()
            .right_0()
            .w(px(56.))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .pr(px(8.))
            .child(pill)
            .into_any_element()
    }

    fn device_view(&self, device: &Device, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let host = self
            .state
            .as_ref()
            .and_then(|s| s.hosts.iter().find(|h| h.id == device.host_id))
            .map_or("Device host".to_owned(), |h| h.label.clone());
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
                "Connecting video…",
                false,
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
        let phone = self.phone_view.as_deref() == Some(device.id.as_str());
        let shape = screen_size.map(|(w, h)| {
            device_frame::shape(
                &device.platform,
                &device.name,
                w.min(h) as f32 / w.max(h).max(1) as f32,
            )
        });
        // Flat (`fitDeviceFrame`): the screen fills the height beside the rail's 56px inset. 3D:
        // the phone fills the whole area under the rail, as `DevicePhoneViewport` does. Absolute,
        // so the frame's own size never stretches the panel.
        let screen = div()
            .absolute()
            .top_0()
            .bottom_0()
            .left_0()
            .right(px(if phone { 0. } else { 56. }))
            // Painted directly: one sprite upload per new frame, nothing else. Frames arrive at
            // the drawn size in device pixels and are placed on whole pixels, so they paint 1:1.
            .child(
                canvas(
                    move |b, window, _| {
                        let scale = window.scale_factor();
                        let frame = match (phone, screen_size, shape) {
                            (true, Some((w, h)), Some(shape)) => {
                                device_frame::layout(b, w as f32 / h.max(1) as f32, shape)
                            }
                            _ => None,
                        };
                        let drawn = match &frame {
                            Some(frame) => {
                                let s = frame.screen.size;
                                let px_size = (
                                    (f32::from(s.width) * scale).round().max(1.) as u32,
                                    (f32::from(s.height) * scale).round().max(1.) as u32,
                                );
                                Some((frame.screen, px_size))
                            }
                            None => screen_size.and_then(|s| screen_rect(b, s, scale)),
                        };
                        if let Some((_, (w, h))) = drawn {
                            target.set(w, h);
                        }
                        (drawn, frame)
                    },
                    move |_, (drawn, frame), window, _| {
                        if let Some(frame) = &frame {
                            device_frame::paint_body(window, frame);
                        }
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
                        let radius = frame.as_ref().map_or(px(0.), |f| f.screen_radius);
                        let _ = window.paint_image(
                            place,
                            place,
                            gpui_kit::Corners::all(radius),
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
                    if let Some((x, y)) = this.normalized(event.position, cx) {
                        this.pointer_down = true;
                        this.touch(Phase::Begin, x, y, cx);
                    }
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                if this.pointer_down
                    && event.pressed_button == Some(MouseButton::Left)
                    && let Some((x, y)) = this.normalized(event.position, cx)
                {
                    this.touch(Phase::Move, x, y, cx);
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, _, cx| {
                    if std::mem::take(&mut this.pointer_down) {
                        let (x, y) = this.normalized(event.position, cx).unwrap_or((0.5, 0.5));
                        this.touch(Phase::End, x, y, cx);
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, _, cx| {
                    if std::mem::take(&mut this.pointer_down) {
                        let (x, y) = this.normalized(event.position, cx).unwrap_or((0.5, 0.5));
                        this.touch(Phase::End, x, y, cx);
                    }
                }),
            );
        let pill = |text: String| {
            div()
                .absolute()
                .left_0()
                .right_0()
                .bottom_0()
                .flex()
                .justify_center()
                .p(px(8.))
                .child(
                    div()
                        .rounded(RADIUS)
                        .bg(theme.background.opacity(0.85))
                        .px(px(8.))
                        .py_1()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(text),
                )
        };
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
            .child(screen)
            .when(status == Status::Streaming && !input_connected, |d| {
                d.child(pill(match &input_detail {
                    Some(detail) => format!("Input disconnected ({detail}), reconnecting…"),
                    None => "Input disconnected, reconnecting…".into(),
                }))
            })
            .when(status != Status::Streaming, |d| {
                let (message, error) = match &status {
                    Status::Failed(message) => (message.to_string(), true),
                    _ => ("Connecting video…".to_owned(), false),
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
                            theme,
                        )),
                )
            });
        div()
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .bg(theme.background)
            .children(self.workspace_error.clone().map(|error| {
                div()
                    .px(px(12.))
                    .py(px(8.))
                    .text_xs()
                    .text_color(theme.error_foreground)
                    .child(error)
            }))
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(host_area)
                    .child(self.rail(device, theme, cx)),
            )
            .into_any_element()
    }

    fn launcher(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let hover = theme.accent.opacity(0.6);
        div()
            .flex()
            .flex_1()
            .min_h_0()
            .items_center()
            .justify_center()
            .px(px(24.))
            .pb(TOPBAR_HEIGHT)
            .child(
                div()
                    .w_full()
                    .max_w(px(320.))
                    .py(px(24.))
                    .child(
                        div()
                            .mb(px(12.))
                            .text_center()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child("Open a surface"),
                    )
                    .child(
                        div()
                            .id("surface-device")
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .h(px(32.))
                            .px(px(10.))
                            .rounded(RADIUS)
                            .text_sm()
                            .text_color(theme.foreground)
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover))
                            .child(icon("smartphone", px(16.), theme.foreground))
                            .child(div().flex_1().child("Device"))
                            .on_click(cx.listener(|this, _, _, cx| this.open_surface(cx))),
                    ),
            )
            .into_any_element()
    }
}

impl Render for DevicePanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let active = self.active_device(cx);
        let tab_title: SharedString = active
            .as_ref()
            .map_or("Device".into(), |d| d.name.clone().into());
        let header = div()
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .h(TOPBAR_HEIGHT)
            .px(px(8.))
            .border_b_1()
            .border_color(theme.border)
            .when(self.surface, |h| {
                h.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .h(px(28.))
                        .px(px(8.))
                        .rounded(RADIUS)
                        .bg(theme.accent)
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(icon("smartphone", px(12.), theme.foreground))
                        .child(tab_title)
                        .child(
                            icon_button(
                                "close-surface",
                                "x",
                                theme.muted_foreground,
                                false,
                                &theme,
                            )
                            .size(px(16.))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.surface = false;
                                this.set_active(None, cx);
                                this.sync(cx);
                            })),
                        ),
                )
            });
        let mut root = div()
            .flex()
            .flex_col()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(header);
        if !self.surface {
            return root.child(self.launcher(&theme, cx));
        }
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
                    .px(px(12.))
                    .py(px(8.))
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!(
                        "Starting {}… This can take a minute.",
                        booting.join(", ")
                    )),
            );
        }
        if let Some(error) = self.error.clone() {
            root = root.child(self.notice_bar(error, &theme, cx));
        }
        let body = if thread.is_none() {
            loading_view(
                "Devices",
                "",
                false,
                "Devices are only available from a thread.",
                true,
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
                .map_or("Device host".to_owned(), |h| h.label.clone());
            let progress = self.state.as_ref().and_then(|s| {
                s.booting_devices
                    .iter()
                    .find(|d| d.id == pending.id)
                    .and_then(|d| d.progress.clone())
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
                    "Opening device…"
                } else {
                    "Starting device…"
                }),
                false,
                &theme,
            )
            .into_any_element()
        } else if let Some(state) = &self.state {
            self.device_list(state, &theme, cx)
        } else {
            let (message, error) = match &self.load_error {
                Some(error) => (error.to_string(), true),
                None => ("Finding devices…".to_owned(), false),
            };
            loading_view("Devices", "", false, &message, error, &theme).into_any_element()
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
