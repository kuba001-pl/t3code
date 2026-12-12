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
use crate::device_stream::{self, DeviceStream, Phase, Status};
use crate::session::{Selection, Session};
use crate::theme::{RADIUS, RADIUS_XL, TOPBAR_HEIGHT, Theme};
use crate::ui::{ButtonKind, button, icon, theme};

/// Seconds the rail's record button captures.
pub const RECORD_SECONDS: u32 = 3;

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
    /// This server's driver for it; absent from the TS server.
    #[serde(default)]
    pub backend: Option<String>,
    #[serde(default)]
    pub thread_id: Option<String>,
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
}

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
    notice: Option<SharedString>,
    stopping: HashSet<String>,
    capturing: bool,
    recording: bool,
    menu_open: bool,
    pointer_down: bool,
    focus: FocusHandle,
    view_bounds: Rc<Cell<Bounds<Pixels>>>,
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
fn error_message(error: &CallError) -> SharedString {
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
            "Device host {} is unavailable: {}",
            field("hostId"),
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
            notice: None,
            stopping: HashSet::new(),
            capturing: false,
            recording: false,
            menu_open: false,
            pointer_down: false,
            focus: cx.focus_handle(),
            view_bounds: Rc::new(Cell::new(Bounds::default())),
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
            self.stream = None;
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
    /// device that was shown before. A notice about the old device goes with it.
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
            self.notice = None;
            self.error = None;
        }
        self.stream = None;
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
        self.stream = Some((id, stream));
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
                        this.menu_open = false;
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
        self.menu_open = false;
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

    fn save_media(&mut self, record: bool, cx: &mut Context<Self>) {
        let Some(device) = self.active_device(cx) else {
            return;
        };
        let Some((base, token)) = self.session.read(cx).media().cloned() else {
            return;
        };
        if record {
            if self.recording {
                return;
            }
            self.recording = true;
        } else {
            if self.capturing {
                return;
            }
            self.capturing = true;
        }
        self.error = None;
        cx.notify();
        let (path, ext) = if record {
            (
                format!(
                    "t3/api/record?device={}&seconds={RECORD_SECONDS}",
                    query(&device.id)
                ),
                "mp4",
            )
        } else {
            (
                format!(
                    "serve-{}/api/screenshot?device={}",
                    if device.platform == "ios" {
                        "sim"
                    } else {
                        "emu"
                    },
                    query(&device.id)
                ),
                "png",
            )
        };
        let url = base.join(&format!("{}/{path}", device_stream::HUB));
        let name: String = device
            .name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let call = bridge::spawn(async move {
            let url = url.map_err(|e| e.to_string())?;
            let response = reqwest::Client::new()
                .post(url)
                .bearer_auth(token)
                .send()
                .await
                .map_err(|e| e.to_string())?;
            if !response.status().is_success() {
                let body: Value = response.json().await.unwrap_or_default();
                return Err(body
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("The device request failed.")
                    .to_owned());
            }
            let bytes = response.bytes().await.map_err(|e| e.to_string())?;
            let dir = std::env::var_os("HOME")
                .map(|home| std::path::PathBuf::from(home).join("Downloads"))
                .ok_or("no home folder to save into")?;
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let millis = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis());
            let path = dir.join(format!("{name}-{millis}.{ext}"));
            std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
            Ok(path)
        });
        let captured = device.id.clone();
        self.tasks.push(cx.spawn(async move |this, cx| {
            let result = call.await;
            let _ = this.update(cx, |this, cx| {
                if record {
                    this.recording = false;
                } else {
                    this.capturing = false;
                }
                // A capture that finishes after another device is shown is not about that one.
                let shown = this.active_device(cx).map(|d| d.id);
                if shown.as_deref() != Some(captured.as_str()) {
                    if let Some(Ok(path)) = &result {
                        eprintln!("device: saved {} (from {captured})", path.display());
                    }
                    cx.notify();
                    return;
                }
                match result {
                    Some(Ok(path)) => {
                        eprintln!("device: saved {}", path.display());
                        this.notice = Some(format!("Saved {}", path.display()).into());
                    }
                    Some(Err(error)) => {
                        this.error = Some(if record {
                            format!("Recording failed: {error}").into()
                        } else {
                            "Screenshot capture failed. Try again.".into()
                        });
                    }
                    None => {}
                }
                cx.notify();
            });
        }));
    }

    pub fn screenshot(&mut self, cx: &mut Context<Self>) {
        self.save_media(false, cx);
    }

    pub fn record(&mut self, cx: &mut Context<Self>) {
        self.save_media(true, cx);
    }

    /// Maps a window position into the shown frame, as normalized 0..1 coordinates.
    fn normalized(&self, position: gpui_kit::Point<Pixels>, cx: &App) -> Option<(f32, f32)> {
        let image = self.stream()?.read(cx).image.as_ref()?;
        let size = image.size(0);
        let fitted = fit(
            self.view_bounds.get(),
            size.width.0 as f32,
            size.height.0 as f32,
        )?;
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

/// The largest rectangle with the image's aspect ratio, centered in `bounds`.
fn fit(bounds: Bounds<Pixels>, width: f32, height: f32) -> Option<Bounds<Pixels>> {
    let (bw, bh) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
    if width <= 0. || height <= 0. || bw <= 0. || bh <= 0. {
        return None;
    }
    let scale = (bw / width).min(bh / height);
    let (w, h) = (width * scale, height * scale);
    Some(Bounds::new(
        gpui_kit::point(
            bounds.origin.x + px((bw - w) / 2.),
            bounds.origin.y + px((bh - h) / 2.),
        ),
        gpui_kit::size(px(w), px(h)),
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

fn group_title(platform: &str, physical: bool) -> &'static str {
    match (platform, physical) {
        ("ios", true) => "iOS Devices",
        ("ios", false) => "iOS Simulators",
        (_, true) => "Android Devices",
        _ => "Android Emulators",
    }
}

fn platform_name(platform: &str) -> &'static str {
    if platform == "ios" { "iOS" } else { "Android" }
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
    fn notice_bar(
        &self,
        id: &'static str,
        text: SharedString,
        destructive: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let color = if destructive {
            theme.error_foreground
        } else {
            theme.muted_foreground
        };
        div()
            .flex()
            .items_start()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .when(destructive, |d| d.bg(theme.destructive.opacity(0.05)))
            .px(px(12.))
            .py(px(8.))
            .text_xs()
            .text_color(color)
            .child(div().mt(px(2.)).child(icon("circle-alert", px(14.), color)))
            .child(div().flex_1().min_w_0().child(text))
            .child(
                icon_button(id, "x", color, false, theme)
                    .size(px(24.))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if destructive {
                            this.error = None;
                        } else {
                            this.notice = None;
                        }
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
        for (platform, devices) in &groups {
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
                let mut meta = vec![host_label(&device.host_id)];
                if !device.version.is_empty() {
                    meta.push(device.version.clone());
                }
                if device.physical {
                    meta.push("Physical".into());
                }
                if let Some(backend) = &device.backend {
                    meta.push(backend.clone());
                }
                meta.push(if device.booted { "Running" } else { "Stopped" }.into());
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
                                    .child(meta.join(" · ")),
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
        // `DeviceHostAvailability.tsx`, with each reason spelled out (the web shows it on hover).
        for host in &state.hosts {
            let mut row = div().flex().flex_wrap().gap_x(px(16.)).gap_y_1().text_xs();
            let mut reasons = div().flex().flex_col().gap_1().text_xs();
            for platform in &host.platforms {
                let name = platform_name(&platform.platform);
                row = row.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(icon(
                            if platform.available { "check" } else { "x" },
                            px(12.),
                            theme.muted_foreground,
                        ))
                        .child(format!(
                            "{name} {}",
                            if platform.available {
                                "available"
                            } else {
                                "unavailable"
                            }
                        )),
                );
                if let Some(reason) = &platform.reason {
                    reasons = reasons.child(format!("{name}: {reason}"));
                }
            }
            column = column.child(div().flex().flex_col().gap_2().child(row).child(reasons));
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

    fn rail(&self, device: &Device, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let stream = self.stream().map(|s| s.read(cx));
        let input = stream.is_some_and(|s| s.input_connected);
        let streaming = stream.is_some_and(|s| s.status == Status::Streaming);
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
            pill = pill
                .child(
                    rail_button("rail-back", "chevron-left", input)
                        .on_click(cx.listener(|this, _, _, cx| this.press("back", cx))),
                )
                .child(
                    rail_button("rail-recents", "square", input)
                        .on_click(cx.listener(|this, _, _, cx| this.press("app_switcher", cx))),
                );
        }
        pill = pill
            .child(divider())
            .child(
                rail_button(
                    "rail-screenshot",
                    if self.capturing {
                        "circle-dashed"
                    } else {
                        "camera"
                    },
                    streaming && !self.capturing,
                )
                .on_click(cx.listener(|this, _, _, cx| this.screenshot(cx))),
            )
            .child(
                rail_button(
                    "rail-record",
                    if self.recording {
                        "circle-dot"
                    } else {
                        "video"
                    },
                    streaming && !self.recording,
                )
                .when(self.recording, |b| b.bg(theme.accent))
                .on_click(cx.listener(|this, _, _, cx| this.record(cx))),
            )
            .child(
                rail_button("rail-more", "ellipsis", true)
                    .when(self.menu_open, |b| b.bg(theme.accent))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.menu_open = !this.menu_open;
                        cx.notify();
                    })),
            );
        let menu = self.menu_open.then(|| {
            let item = |id: &'static str, glyph: &str, label: &str, destructive: bool| {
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
                    .child(icon(glyph, px(16.), color))
                    .child(label.to_owned())
            };
            div()
                .absolute()
                .right(px(64.))
                .bottom(px(12.))
                .flex()
                .flex_col()
                .p_1()
                .min_w(px(200.))
                .rounded(RADIUS)
                .border_1()
                .border_color(theme.border)
                .bg(theme.popover)
                .shadow_md()
                .child(
                    item("menu-close", "x", "Close device panel", false)
                        .on_click(cx.listener(|this, _, _, cx| this.close_device(false, cx))),
                )
                .child(div().my_1().h(px(1.)).bg(theme.border))
                .child(
                    item("menu-power", "power", "Power off device", true)
                        .on_click(cx.listener(|this, _, _, cx| this.close_device(true, cx))),
                )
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
            .children(menu)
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
        // Absolute, so the frame's own size never stretches the panel; the image fits inside.
        let screen = div()
            .absolute()
            .top(px(12.))
            .bottom(px(12.))
            .left(px(12.))
            .right(px(56.))
            // Painted directly, fitted to the box: one sprite upload per new frame, nothing else.
            .child(
                canvas(
                    move |b, _, _| bounds.set(b),
                    move |b, (), window, _| {
                        if let Some(image) = image {
                            let size = image.size(0);
                            if let Some(fitted) = fit(b, size.width.0 as f32, size.height.0 as f32)
                            {
                                let _ = window.paint_image(
                                    b,
                                    fitted,
                                    gpui_kit::Corners::default(),
                                    image,
                                    0,
                                    false,
                                );
                            }
                        }
                    },
                )
                .size_full(),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    window.focus(&this.focus, cx);
                    this.menu_open = false;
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
            .relative()
            .flex()
            .size_full()
            .min_h_0()
            .bg(theme.background)
            .child(host_area)
            .child(self.rail(device, theme, cx))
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
            root = root.child(self.notice_bar("dismiss-error", error, true, &theme, cx));
        }
        if let Some(notice) = self.notice.clone() {
            root = root.child(self.notice_bar("dismiss-notice", notice, false, &theme, cx));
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
            loading_view(
                &pending.name,
                &if pending.version.is_empty() {
                    host
                } else {
                    format!("{host} · {}", pending.version)
                },
                false,
                if pending.booted {
                    "Opening device…"
                } else {
                    "Starting device…"
                },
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
        assert_eq!(state.devices[0].backend.as_deref(), Some("android"));
        assert_eq!(
            state.hosts[0].platforms[0].reason.as_deref(),
            Some("no input")
        );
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
