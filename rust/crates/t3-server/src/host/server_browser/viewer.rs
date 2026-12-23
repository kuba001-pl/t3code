//! Someone watching a tab: the picture stream they get and what they do to the page.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use indexmap::IndexMap;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;

use super::actions::stop_unresponsive_script;
use super::control::{Chain, Turn, start};
use super::failure::{Failure, Result};
use super::tab::{DialogResponse, NAVIGATION_TIMEOUT, Tab};
use super::text::cut_text;
use super::{capture, lock, scripts};
use crate::browser::{Lifecycle, Session, Size};
use crate::time::now_ms;

const OUTPUT_LIMIT: usize = 64;
/// Steady pacing keeps bursts from starving the page.
const ACK_INTERVAL: Duration = Duration::from_millis(33);
const SETTLE: Duration = Duration::from_millis(200);
const MOTION_FRAMES: usize = 4;
const MOTION_WINDOW: Duration = Duration::from_millis(300);
const MOTION_QUALITY: u32 = 50;
const STILL_TIMEOUT: Duration = Duration::from_secs(2);
const OPTION_LIMIT: u64 = 10_000;
const LABEL_LIMIT: u64 = 150;
/// What a stalled viewer cannot miss: these make room for themselves.
const STATE: [&str; 5] = [
    "control",
    "viewport",
    "fileChooser",
    "selectMenu",
    "selectMenuClosed",
];

pub enum Output {
    Message(Value),
    Frame(Frame),
    Gone,
    Reconnect,
}

impl Output {
    fn kind(&self) -> &str {
        match self {
            Self::Message(message) => message["type"].as_str().unwrap_or_default(),
            Self::Frame(_) => "frame",
            Self::Gone => "gone",
            Self::Reconnect => "reconnect",
        }
    }
}

pub struct Frame {
    pub data: Arc<Vec<u8>>,
    /// Let go once the viewer has the frame, or with a frame nobody gets.
    pub hold: Option<Hold>,
}

/// Chromium casts no further frames while too many are held.
pub struct Hold {
    viewer: Weak<Viewer>,
    session: Session,
    frame: Value,
}

impl Drop for Hold {
    fn drop(&mut self) {
        let turn = self.viewer.upgrade().map(|viewer| {
            let mut state = lock(&viewer.state);
            let at = state.next_ack.max(Instant::now());
            state.next_ack = at + ACK_INTERVAL;
            at
        });
        let (viewer, session, frame) = (
            self.viewer.clone(),
            self.session.clone(),
            self.frame.take(),
        );
        tokio::spawn(async move {
            if let Some(turn) = turn {
                tokio::time::sleep_until(turn.into()).await;
            }
            if let Some(viewer) = viewer.upgrade() {
                lock(&viewer.state).in_flight -= 1;
            }
            let _ = session
                .send("Page.screencastFrameAck", json!({"sessionId": frame}))
                .await;
        });
    }
}

struct SelectMenu {
    id: String,
    object: String,
}

struct State {
    keys: IndexMap<String, (String, String)>,
    buttons: IndexMap<String, (Value, Value)>,
    /// The guarded select under a held left press; its release offers the menu.
    select_press: Option<String>,
    /// The select this viewer was last offered; only that offer can be answered.
    select_menu: Option<SelectMenu>,
    requested: Option<(u64, Size)>,
    scrolled: Option<Instant>,
    closed: bool,
    paused: bool,
    scale: f64,
    max: Size,
    in_flight: usize,
    next_ack: Instant,
    /// Chromium may drop the last frame of a burst; a still makes up for it.
    may_have_dropped: bool,
    motion: bool,
    recent: VecDeque<Instant>,
    last_frame: Option<Arc<Vec<u8>>>,
    /// Counts pauses and resumes.
    stream: u64,
    /// Counts live frames.
    live: u64,
    /// The settle timer that counts, if one runs.
    settle: Option<u64>,
    timers: u64,
}

pub struct Viewer {
    pub id: String,
    pub can_operate: bool,
    tab: Arc<Tab>,
    session: Session,
    quality: u32,
    state: Mutex<State>,
    queue: Mutex<VecDeque<Output>>,
    ready: Notify,
    casting: Chain,
}

pub struct Watch {
    pub can_operate: bool,
    pub max: Size,
    pub quality: u32,
    pub paused: bool,
}

#[derive(PartialEq, Eq)]
enum Pushed {
    Duplicate,
    Queued,
    Dropped,
}

fn is_number(value: &Value) -> bool {
    value.is_number()
}

fn number(message: &Value, key: &str) -> f64 {
    message[key].as_f64().unwrap_or_default()
}

/// The number as the viewer wrote it, so whole ones stay whole.
fn raw_number(message: &Value, key: &str, fallback: u32) -> Value {
    if is_number(&message[key]) {
        message[key].clone()
    } else {
        json!(fallback)
    }
}

fn modifiers_of(message: &Value) -> u64 {
    let value = number(message, "modifiers");
    if value.fract() == 0.0 && (0.0..16.0).contains(&value) {
        value as u64
    } else {
        0
    }
}

/// Headless Chromium needs commands for the Cmd editing keys, and for Ctrl copy and cut.
fn editing_command(key: &str, modifiers: u64) -> Option<&'static str> {
    let modifier = modifiers & 0b0111;
    if modifier != 2 && modifier != 4 {
        return None;
    }
    Some(match key.to_lowercase().as_str() {
        "c" => "copy",
        "x" => "cut",
        "a" if modifier == 4 => "selectAll",
        "z" if modifier == 4 && modifiers & 8 != 0 => "redo",
        "z" if modifier == 4 => "undo",
        _ => return None,
    })
}

fn sign(value: f64) -> i8 {
    if value > 0.0 {
        1
    } else if value < 0.0 {
        -1
    } else {
        0
    }
}

impl Viewer {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        lock(&self.state)
    }

    pub fn is_paused(&self) -> bool {
        self.state().paused
    }

    pub fn requested_size(&self) -> Option<(u64, Size)> {
        self.state().requested
    }

    pub async fn attach(tab: &Arc<Tab>, watch: Watch) -> Result<Arc<Self>> {
        let launch = |error| Failure::Launch(Box::new(Failure::Browser(error)));
        let session = tab.page.new_session().await.map_err(launch)?;
        let viewer = Arc::new(Self {
            id: uuid::Uuid::new_v4().to_string(),
            can_operate: watch.can_operate,
            tab: tab.clone(),
            session: session.clone(),
            quality: watch.quality,
            state: Mutex::new(State {
                keys: IndexMap::new(),
                buttons: IndexMap::new(),
                select_press: None,
                select_menu: None,
                requested: None,
                scrolled: None,
                closed: false,
                paused: watch.paused,
                scale: 1.0,
                max: watch.max,
                in_flight: 0,
                next_ack: Instant::now(),
                may_have_dropped: false,
                motion: false,
                recent: VecDeque::new(),
                last_frame: None,
                stream: 0,
                live: 0,
                settle: None,
                timers: 0,
            }),
            queue: Mutex::default(),
            ready: Notify::new(),
            casting: Chain::default(),
        });
        let gone = {
            let mut state = tab.state();
            state.viewers.push(viewer.clone());
            state.closing
        };
        if gone {
            viewer.end(false);
        }
        tab.joined.send_modify(|joined| *joined += 1);
        if viewer.can_operate
            && tab.control.agent_id().is_none()
            && tab.control.controller().is_none()
        {
            let _ = tab.control.take(&viewer.id).await;
        }
        tab.broadcast_control();
        tab.push_chooser();
        let own = Arc::downgrade(&viewer);
        session.listen(move |method, params| {
            if method == "Page.screencastFrame"
                && let Some(viewer) = own.upgrade()
            {
                viewer.framed(params);
            }
        });
        tab.broadcast_viewport();
        if !watch.paused {
            viewer.cast_from_a_still(1.0).await;
        }
        Ok(viewer)
    }

    pub async fn detach(self: &Arc<Self>) {
        {
            let mut state = self.state();
            state.closed = true;
            state.settle = None;
        }
        if self.tab.control.is_controlled_by(&self.id) {
            let viewer = self.clone();
            let _ = self
                .tab
                .control
                .release(&self.id, async move { viewer.let_go().await })
                .await;
        }
        self.tab
            .state()
            .viewers
            .retain(|viewer| viewer.id != self.id);
        self.tab.broadcast_control();
        lock(&self.queue).clear();
        let _ = self.session.send("Page.stopScreencast", json!({})).await;
        self.session.detach().await;
    }

    /// The next thing to send, in order.
    pub async fn next(&self) -> Output {
        loop {
            let ready = self.ready.notified();
            if let Some(output) = lock(&self.queue).pop_front() {
                return output;
            }
            ready.await;
        }
    }

    fn offer(&self, output: Output) -> std::result::Result<(), Output> {
        let mut queue = lock(&self.queue);
        if queue.len() >= OUTPUT_LIMIT {
            return Err(output);
        }
        queue.push_back(output);
        drop(queue);
        self.ready.notify_one();
        Ok(())
    }

    pub fn tell(self: &Arc<Self>, message: Value) {
        self.push(Output::Message(message));
    }

    pub fn end(self: &Arc<Self>, reconnect: bool) {
        self.push(if reconnect {
            Output::Reconnect
        } else {
            Output::Gone
        });
    }

    fn push(self: &Arc<Self>, output: Output) {
        let Err(next) = self.offer(output) else {
            return;
        };
        let ends = matches!(next, Output::Gone | Output::Reconnect);
        if !ends && !STATE.contains(&next.kind()) {
            return;
        }
        let dropped: Vec<Output> = {
            let mut queue = lock(&self.queue);
            let mut items: Vec<Output> = queue.drain(..).collect();
            items.push(next);
            // Without its latest size and control the viewer cannot map input at all.
            let mut take_last = |kind: &str| {
                let last = items.iter().rposition(|item| item.kind() == kind)?;
                Some(items.remove(last))
            };
            let state: Vec<Output> = [take_last("control"), take_last("viewport")]
                .into_iter()
                .flatten()
                .collect();
            let (frames, rest): (Vec<Output>, Vec<Output>) = items
                .into_iter()
                .filter(|item| !matches!(item.kind(), "control" | "viewport"))
                .partition(|item| matches!(item, Output::Frame(_)));
            // Everything else happens once; if it no longer fits, the oldest goes first.
            let over = (rest.len() + state.len()).saturating_sub(OUTPUT_LIMIT);
            queue.extend(rest.into_iter().skip(over));
            queue.extend(state);
            frames
        };
        self.ready.notify_one();
        if !dropped.is_empty() {
            let settle = {
                let mut state = self.state();
                state.last_frame = None;
                state.may_have_dropped = true;
                state.settle.is_none()
            };
            if settle {
                self.schedule_settle();
            }
        }
    }

    fn push_frame(self: &Arc<Self>, data: Arc<Vec<u8>>, hold: Option<Hold>) -> Pushed {
        if self.is_duplicate(&data) {
            return Pushed::Duplicate;
        }
        let queued = self.offer(Output::Frame(Frame {
            data: data.clone(),
            hold,
        }));
        if queued.is_err() {
            return Pushed::Dropped;
        }
        self.state().last_frame = Some(data);
        Pushed::Queued
    }

    fn is_duplicate(&self, data: &Arc<Vec<u8>>) -> bool {
        let last = self.state().last_frame.clone();
        last.is_some_and(|last| last == *data)
    }

    fn casts_nothing(&self) -> bool {
        let capturing = self.tab.state().capturing > 0;
        let state = self.state();
        capturing || state.paused || state.closed
    }

    fn start_cast(self: &Arc<Self>, scale: f64) -> Turn {
        self.state().scale = scale;
        let viewer = self.clone();
        self.casting.push(async move {
            if viewer.casts_nothing() {
                return;
            }
            let _ = viewer.session.send("Page.stopScreencast", json!({})).await;
            if viewer.casts_nothing() {
                return;
            }
            let (scale, max) = {
                let state = viewer.state();
                (state.scale, capture::scaled(state.max, state.scale))
            };
            let quality = if scale < 1.0 {
                viewer.quality.min(MOTION_QUALITY)
            } else {
                viewer.quality
            };
            let _ = viewer
                .session
                .send(
                    "Page.startScreencast",
                    json!({
                        "format": "jpeg",
                        "quality": quality,
                        "maxWidth": max.width,
                        "maxHeight": max.height,
                    }),
                )
                .await;
        })
    }

    pub fn pause(self: &Arc<Self>) -> Turn {
        let session = self.session.clone();
        self.casting
            .push(async move { drop(session.send("Page.stopScreencast", json!({})).await) })
    }

    pub fn resume(self: &Arc<Self>) -> Turn {
        let scale = self.state().scale;
        self.start_cast(scale)
    }

    /// An idle page does not repaint for a new screencast, so the viewer starts from a still
    /// unless a live frame beats it.
    async fn cast_from_a_still(self: &Arc<Self>, scale: f64) {
        let before = {
            let state = self.state();
            (state.stream, state.live)
        };
        self.start_cast(scale).await;
        let still = {
            let state = self.state();
            !state.closed && !state.paused && (state.stream, state.live) == before
        };
        if still {
            self.push_still(false);
        }
    }

    fn schedule_settle(self: &Arc<Self>) {
        let timer = {
            let mut state = self.state();
            if state.closed || state.paused {
                return;
            }
            state.timers += 1;
            state.settle = Some(state.timers);
            state.timers
        };
        let viewer = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::time::sleep(SETTLE).await;
            if let Some(viewer) = viewer.upgrade() {
                viewer.settled(timer);
            }
        });
    }

    fn settled(self: &Arc<Self>, timer: u64) {
        let moved = {
            let mut state = self.state();
            if state.settle != Some(timer) {
                return;
            }
            state.settle = None;
            if state.closed || state.paused || (!state.motion && !state.may_have_dropped) {
                return;
            }
            state.may_have_dropped = false;
            let moved = std::mem::take(&mut state.motion);
            if moved {
                state.recent.clear();
            }
            moved
        };
        if moved {
            drop(self.start_cast(1.0));
        }
        self.push_still(true);
    }

    fn push_still(self: &Arc<Self>, crisp: bool) {
        let viewer = self.clone();
        tokio::spawn(async move { viewer.still(crisp).await });
    }

    async fn still(self: &Arc<Self>, crisp: bool) {
        let (stream, asked) = {
            let state = self.state();
            (state.stream, state.live)
        };
        let viewer = self.clone();
        let captured = self
            .tab
            .with_capture(async move {
                let (live, max) = {
                    let state = viewer.state();
                    if state.closed
                        || state.paused
                        || state.stream != stream
                        || (!crisp && state.live != asked)
                    {
                        return Ok(None);
                    }
                    (state.live, state.max)
                };
                // A dialog holds the page's scripts, which shrinking needs.
                let still = if viewer.tab.has_dialog() {
                    capture::jpeg(&viewer.session, viewer.quality, STILL_TIMEOUT).await
                } else {
                    capture::jpeg_within(&viewer.session, viewer.quality, max, STILL_TIMEOUT).await
                };
                Ok(Some((live, still?)))
            })
            .await;
        let Ok(Some((live, data))) = captured else {
            return;
        };
        let again = {
            let mut state = self.state();
            if state.closed || state.paused || state.stream != stream {
                return;
            }
            if state.live == live {
                None
            } else if crisp && state.settle.is_some() {
                state.may_have_dropped = true;
                Some(false)
            } else {
                Some(crisp)
            }
        };
        if let Some(again) = again {
            if again {
                self.push_still(true);
            }
            return;
        }
        let Ok(data) = STANDARD.decode(data) else {
            return;
        };
        if self.push_frame(Arc::new(data), None) == Pushed::Dropped && !crisp {
            self.state().may_have_dropped = true;
            self.schedule_settle();
        }
    }

    fn framed(self: &Arc<Self>, params: &Value) {
        let frame = params["sessionId"].clone();
        {
            let mut state = self.state();
            if state.closed || state.paused {
                drop(state);
                drop(
                    self.session
                        .post("Page.screencastFrameAck", json!({"sessionId": frame})),
                );
                return;
            }
            // Set before duplicates are dropped: Chromium may drop the frame behind one.
            if state.in_flight > 0 {
                state.may_have_dropped = true;
            }
            state.in_flight += 1;
            state.live += 1;
        }
        let hold = Hold {
            viewer: Arc::downgrade(self),
            session: self.session.clone(),
            frame,
        };
        let data = STANDARD
            .decode(params["data"].as_str().unwrap_or_default())
            .unwrap_or_default();
        let data = Arc::new(data);
        if self.is_duplicate(&data) {
            drop(hold);
            let settle = {
                let state = self.state();
                !state.motion || state.settle.is_none()
            };
            if settle {
                self.schedule_settle();
            }
            return;
        }
        let scale = {
            let mut state = self.state();
            let now = Instant::now();
            state.recent.push_back(now);
            while state
                .recent
                .front()
                .is_some_and(|at| now.duration_since(*at) > MOTION_WINDOW)
            {
                state.recent.pop_front();
            }
            if !state.motion && state.recent.len() >= MOTION_FRAMES {
                state.motion = true;
                Some(0.5)
            } else if state.motion
                && state.recent.len() <= 2
                && state
                    .scrolled
                    .is_none_or(|at| now.duration_since(at) > SETTLE)
            {
                state.motion = false;
                // This frame is still the small one, so a settled page needs a crisp still.
                state.may_have_dropped = true;
                state.recent.clear();
                Some(1.0)
            } else {
                None
            }
        };
        if let Some(scale) = scale {
            drop(self.start_cast(scale));
        }
        if self.push_frame(data, Some(hold)) == Pushed::Dropped {
            self.state().may_have_dropped = true;
        }
        self.schedule_settle();
    }

    pub async fn set_paused(self: &Arc<Self>, paused: bool) {
        {
            let mut state = self.state();
            if state.closed || state.paused == paused {
                return;
            }
            state.paused = paused;
            state.stream += 1;
            state.last_frame = None;
            if paused {
                state.settle = None;
                state.motion = false;
                state.may_have_dropped = false;
                state.recent.clear();
                state.scale = 1.0;
            }
        }
        if !paused {
            self.cast_from_a_still(1.0).await;
            return;
        }
        let stopping = self.pause();
        if self.tab.control.is_controlled_by(&self.id) {
            let viewer = self.clone();
            let releasing = self.tab.control.human(&self.id, async move {
                viewer.let_go().await;
                Ok(())
            });
            let _ = tokio::join!(stopping, releasing);
        } else {
            stopping.await;
        }
    }

    pub async fn set_frame_cap(self: &Arc<Self>, max: Size) {
        let scale = {
            let mut state = self.state();
            if state.closed || state.max == max {
                return;
            }
            state.max = max;
            if state.paused {
                return;
            }
            state.scale
        };
        self.cast_from_a_still(scale).await;
    }

    /// Lifts every key and button the viewer still holds.
    async fn let_go(self: &Arc<Self>) {
        let (keys, buttons, press) = {
            let mut state = self.state();
            state.requested = None;
            (
                std::mem::take(&mut state.keys),
                std::mem::take(&mut state.buttons),
                state.select_press.take(),
            )
        };
        for (key, code) in keys.into_values() {
            let lifted = json!({"type": "keyUp", "key": key, "code": code});
            let _ = self.session.send("Input.dispatchKeyEvent", lifted).await;
        }
        for (button, (x, y)) in buttons {
            let lifted = json!({
                "type": "mouseReleased",
                "button": button,
                "x": x,
                "y": y,
                "buttons": 0,
                "clickCount": 1,
            });
            let _ = self.session.send("Input.dispatchMouseEvent", lifted).await;
        }
        if let Some(press) = press {
            self.release_select(&press);
        }
        self.withdraw_select_menu();
    }

    fn release_select(&self, object: &str) {
        {
            let state = self.state();
            let offered = state
                .select_menu
                .as_ref()
                .is_some_and(|menu| menu.object == object);
            if offered || state.select_press.as_deref() == Some(object) {
                return;
            }
        }
        drop(
            self.session
                .post("Runtime.releaseObject", json!({"objectId": object})),
        );
    }

    pub fn withdraw_select_menu(self: &Arc<Self>) {
        let offer = self.state().select_menu.take();
        if let Some(offer) = offer {
            self.tell(json!({"type": "selectMenuClosed", "id": offer.id}));
            self.release_select(&offer.object);
        }
    }

    async fn guard_select(&self, x: &Value, y: &Value) -> Option<String> {
        let expression = format!("({})({x}, {y}, {OPTION_LIMIT})", scripts::GUARD_SELECT);
        let answer = self
            .session
            .send("Runtime.evaluate", json!({"expression": expression}))
            .await
            .ok()?;
        answer["result"]["objectId"].as_str().map(str::to_owned)
    }

    /// Offered after the release, so options a page adds or replaces while pressed count.
    async fn offer_select_menu(self: &Arc<Self>, object: &str) {
        let described = self
            .session
            .send(
                "Runtime.callFunctionOn",
                json!({
                    "objectId": object,
                    "functionDeclaration": scripts::OFFER_SELECT,
                    "arguments": [{"value": LABEL_LIMIT}, {"value": OPTION_LIMIT}],
                    "returnByValue": true,
                }),
            )
            .await;
        let Ok(Value::Object(mut answer)) = described else {
            return;
        };
        let Some(Value::Object(menu)) = answer
            .get_mut("result")
            .and_then(|result| result.get_mut("value"))
            .map(Value::take)
        else {
            return;
        };
        let id = uuid::Uuid::new_v4().to_string();
        let previous = self.state().select_menu.replace(SelectMenu {
            id: id.clone(),
            object: object.to_owned(),
        });
        if let Some(previous) = previous {
            self.release_select(&previous.object);
        }
        let mut message = Map::new();
        message.insert("type".into(), json!("selectMenu"));
        message.insert("id".into(), json!(id));
        message.extend(menu);
        self.tell(Value::Object(message));
    }

    async fn mouse(self: &Arc<Self>, message: &Value) -> Result<()> {
        let left = message["button"] == "left";
        let action = message["action"].as_str().unwrap_or_default();
        let (x, y) = (raw_number(message, "x", 0), raw_number(message, "y", 0));
        let mut guarded = None;
        if left && action == "down" {
            let stale = self.state().select_press.take();
            if let Some(stale) = stale {
                self.release_select(&stale);
            }
            // The list of a select is drawn outside the page, where no screencast sees it, so the
            // press must not open it.
            if !self.tab.has_dialog() {
                guarded = self.guard_select(&x, &y).await;
                self.state().select_press.clone_from(&guarded);
            }
        }
        let kind = match action {
            "down" => "mousePressed",
            "up" => "mouseReleased",
            _ => "mouseMoved",
        };
        let button = message["button"]
            .as_str()
            .filter(|button| matches!(*button, "left" | "middle" | "right"))
            .unwrap_or("none");
        let clicks = u32::from(kind != "mouseMoved");
        let sent = self
            .session
            .send(
                "Input.dispatchMouseEvent",
                json!({
                    "type": kind,
                    "x": x,
                    "y": y,
                    "button": button,
                    "buttons": raw_number(message, "buttons", 0),
                    "clickCount": raw_number(message, "clickCount", clicks),
                    "modifiers": modifiers_of(message),
                }),
            )
            .await;
        if let Some(guarded) = guarded {
            let _ = self
                .session
                .send(
                    "Runtime.callFunctionOn",
                    json!({
                        "objectId": guarded,
                        "functionDeclaration": "function () { this.stop(); }",
                    }),
                )
                .await;
        }
        sent?;
        if button != "none" {
            let mut state = self.state();
            if action == "down" {
                state.buttons.insert(button.to_owned(), (x, y));
            } else if action == "up" {
                state.buttons.shift_remove(button);
            }
        }
        if left && action == "up" {
            let press = self.state().select_press.take();
            if let Some(press) = press {
                self.offer_select_menu(&press).await;
                self.release_select(&press);
            }
        }
        Ok(())
    }

    /// Sends a key; for a copy or cut, also gives the reading of what it took.
    async fn key(self: &Arc<Self>, message: &Value) -> Result<Option<Turn>> {
        let text = |key: &str| message[key].as_str().unwrap_or_default().to_owned();
        let (key, code) = (text("key"), text("code"));
        let modifiers = modifiers_of(message);
        let held = if code.is_empty() {
            key.clone()
        } else {
            code.clone()
        };
        if message["action"] == "up" {
            self.session
                .send(
                    "Input.dispatchKeyEvent",
                    json!({"type": "keyUp", "key": key, "code": code, "modifiers": modifiers}),
                )
                .await?;
            self.state().keys.shift_remove(&held);
            return Ok(None);
        }
        let command = editing_command(&key, modifiers);
        let copying = matches!(command, Some("copy" | "cut"));
        // Copies get spans of time that do not overlap, so each belongs to one key.
        if copying {
            loop {
                let last = self.tab.state().copy_keyed_until;
                let now = now_ms() as u64;
                if now > last {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(last + 1 - now)).await;
            }
        }
        let since = now_ms() as u64;
        let typed = message["text"].as_str().filter(|text| !text.is_empty());
        let code_of_key = match key.chars().next() {
            Some(only) if key.encode_utf16().count() == 1 => only
                .to_uppercase()
                .next()
                .map_or(0, u32::from),
            _ => 0,
        };
        let mut event = json!({
            "type": if typed.is_some() { "keyDown" } else { "rawKeyDown" },
            "key": key,
            "code": code,
            "modifiers": modifiers,
        });
        if let Some(typed) = typed {
            event["text"] = json!(typed);
            event["unmodifiedText"] = json!(typed);
        }
        if let Some(command) = command {
            event["commands"] = json!([command]);
        }
        event["windowsVirtualKeyCode"] = raw_number(message, "keyCode", code_of_key);
        self.session.send("Input.dispatchKeyEvent", event).await?;
        self.state().keys.insert(held, (key, code));
        if !copying {
            return Ok(None);
        }
        let until = now_ms() as u64;
        self.tab.state().copy_keyed_until = until;
        // A busy frame answers late, which must not hold later input.
        let (tab, viewer) = (self.tab.clone(), self.clone());
        Ok(Some(self.tab.copies.push(async move {
            if let Some(text) = tab.copied_text(since, until).await {
                viewer.tell(json!({"type": "clipboard", "text": text}));
            }
        })))
    }

    async fn resize(&self, message: &Value) -> Result<()> {
        static ORDER: AtomicU64 = AtomicU64::new(0);
        let side = |key: &str, limit: f64| number(message, key).round().min(limit);
        let (width, height) = (side("width", 3840.0), side("height", 2160.0));
        if width < 100.0 || height < 100.0 {
            return Ok(());
        }
        let size = Size {
            width: width as u32,
            height: height as u32,
        };
        let order = ORDER.fetch_add(1, Ordering::Relaxed) + 1;
        self.state().requested = Some((order, size));
        if self.tab.state().setting["_tag"] != "fill" || self.tab.page.viewport() == Some(size) {
            return Ok(());
        }
        self.tab.page.set_viewport(size).await?;
        self.tab.apply_zoom().await?;
        self.tab.broadcast_viewport();
        Ok(())
    }

    /// A navigation that stalls must not hold a corrected address or other input, so only the
    /// limited wait for a page script that never yields comes first.
    async fn navigate(
        self: &Arc<Self>,
        work: impl Future<Output = crate::browser::Result<()>> + Send + 'static,
    ) {
        self.tab.state().pending_initial_url = None;
        if !self.tab.has_dialog() {
            stop_unresponsive_script(&self.session, None).await;
        }
        let tab = self.tab.clone();
        self.tab.control.track_until_handoff(start(
            async move {
                let _ = tab
                    .settle_on_auth(async move { Ok(work.await?) })
                    .await;
            },
            (),
        ));
    }

    async fn reload(self: &Arc<Self>, message: &Value) -> Result<()> {
        let page = self.tab.page.clone();
        let crashed = {
            let mut state = self.tab.state();
            state.pending_initial_url = None;
            state.crash.as_ref().map(|crash| {
                state
                    .crashed_url
                    .clone()
                    .unwrap_or_else(|| crash["url"].as_str().unwrap_or_default().to_owned())
            })
        };
        if let Some(url) = crashed {
            self.tab.control.track_until_handoff(start(
                async move {
                    let _ = page.goto(&url, Lifecycle::Commit, NAVIGATION_TIMEOUT).await;
                },
                (),
            ));
            return Ok(());
        }
        if message["ignoreCache"] == true {
            if !self.tab.has_dialog() {
                stop_unresponsive_script(&self.session, None).await;
            }
            self.session
                .send("Page.reload", json!({"ignoreCache": true}))
                .await?;
            return Ok(());
        }
        self.navigate(async move { page.reload(Lifecycle::Commit, NAVIGATION_TIMEOUT).await })
            .await;
        Ok(())
    }

    async fn choose_option(&self, message: &Value) {
        let offer = {
            let mut state = self.state();
            if !message["index"].is_number() {
                return;
            }
            state
                .select_menu
                .take_if(|offer| message["id"] == *offer.id)
        };
        let Some(offer) = offer else { return };
        let _ = self
            .session
            .send(
                "Runtime.callFunctionOn",
                json!({
                    "objectId": offer.object,
                    "functionDeclaration": scripts::CHOOSE_OPTION,
                    "arguments": [{"value": message["index"]}],
                    "userGesture": true,
                }),
            )
            .await;
        self.release_select(&offer.object);
    }

    async fn dispatch(self: &Arc<Self>, message: Value) -> Result<Option<Turn>> {
        let page = self.tab.page.clone();
        match message["type"].as_str().unwrap_or_default() {
            "mouse" => self.mouse(&message).await?,
            "wheel" => {
                self.state().scrolled = Some(Instant::now());
                // The options lie where the select was, and a scroll moves it.
                self.withdraw_select_menu();
                self.session
                    .send(
                        "Input.dispatchMouseEvent",
                        json!({
                            "type": "mouseWheel",
                            "x": raw_number(&message, "x", 0),
                            "y": raw_number(&message, "y", 0),
                            "deltaX": raw_number(&message, "deltaX", 0),
                            "deltaY": raw_number(&message, "deltaY", 0),
                            "modifiers": modifiers_of(&message),
                        }),
                    )
                    .await?;
            }
            "key" => return self.key(&message).await,
            "text" => {
                if let Some(text) = message["text"].as_str().filter(|text| !text.is_empty()) {
                    self.session
                        .send(
                            "Input.insertText",
                            json!({"text": cut_text(text, 10_000)}),
                        )
                        .await?;
                }
            }
            "resize" => self.resize(&message).await?,
            "viewport" => {
                let setting = crate::host::preview::viewport(&message["setting"])
                    .map_err(Failure::Other)?;
                let mut input = self.tab.named();
                input["viewport"] = setting.clone();
                let resized = self.tab.server.previews.resize(&input);
                resized.map_err(|error| Failure::Other(error.message()))?;
                self.tab.apply_setting(setting).await?;
            }
            "navigate" => {
                if let Some(typed) = message["url"].as_str() {
                    let url = crate::host::preview::normalize(typed)
                        .map_err(|error| Failure::Other(error.message()))?;
                    self.navigate(async move {
                        page.goto(&url, Lifecycle::Commit, NAVIGATION_TIMEOUT)
                            .await
                            .map(drop)
                    })
                    .await;
                }
            }
            "history" => {
                let back = number(&message, "delta") < 0.0;
                self.navigate(async move {
                    let moved = if back {
                        page.go_back(Lifecycle::Commit, NAVIGATION_TIMEOUT).await
                    } else {
                        page.go_forward(Lifecycle::Commit, NAVIGATION_TIMEOUT).await
                    };
                    moved.map(drop)
                })
                .await;
            }
            "stopLoading" => {
                let generation = {
                    let mut state = self.tab.state();
                    state.stopped_generation = Some(state.generation);
                    state.generation
                };
                self.session.send("Page.stopLoading", json!({})).await?;
                // Stopping a document that has begun fires neither a load nor a failure.
                self.tab.settle_stopped(generation);
            }
            "reload" => self.reload(&message).await?,
            "selectMenu" => self.choose_option(&message).await,
            "probe" => {
                let (x, y) = (raw_number(&message, "x", 0), raw_number(&message, "y", 0));
                let answer = self
                    .session
                    .send(
                        "Runtime.evaluate",
                        json!({
                            "expression": format!("({})({x}, {y})", scripts::EDITABLE_AT_POINT),
                            "returnByValue": true,
                        }),
                    )
                    .await?;
                self.tell(json!({
                    "type": "probe",
                    "x": x,
                    "y": y,
                    "editable": answer["result"]["value"] == true,
                }));
            }
            _ => {}
        }
        Ok(None)
    }

    /// One thing the viewer did. Actions wait for their turn; replies to dialogs do not.
    pub async fn input(self: &Arc<Self>, message: Value) {
        if self.can_operate && message.is_object() && self.act(message).await.is_err() {
            self.tab.broadcast_control();
        }
    }

    async fn act(self: &Arc<Self>, message: Value) -> Result<()> {
        let control = &self.tab.control;
        let kind = message["type"].as_str().unwrap_or_default();
        let modifiers = modifiers_of(&message);
        let latest = match kind {
            "takeControl" => {
                let taking = control.take(&self.id);
                self.tab.broadcast_control();
                taking.await?;
                self.tab.push_chooser();
                return Ok(());
            }
            "releaseControl" => {
                let viewer = self.clone();
                let releasing = control.release(&self.id, async move { viewer.let_go().await });
                self.tab.broadcast_control();
                return releasing.await;
            }
            "dialog" if control.is_controlled_by(&self.id) && message["accept"].is_boolean() => {
                let text = |key: &str| message[key].as_str().map(str::to_owned);
                return self
                    .tab
                    .resolve_dialog(DialogResponse {
                        accept: message["accept"] == true,
                        prompt: text("promptText"),
                        auth_challenge: text("authChallengeId"),
                        username: text("username"),
                        password: text("password"),
                    })
                    .await;
            }
            "mouse"
                if message["action"] == "move"
                    && message["button"] == "none"
                    && message["buttons"].as_f64() == Some(0.0) =>
            {
                Some(format!("hover:{modifiers}"))
            }
            // A reversal stays apart, so scrolling stopped at an edge behaves as if unmerged.
            "wheel" => Some(format!(
                "wheel:{}:{}:{modifiers}:{}:{}",
                number(&message, "x"),
                number(&message, "y"),
                sign(number(&message, "deltaX")),
                sign(number(&message, "deltaY")),
            )),
            _ => None,
        };
        let viewer = self.clone();
        let Some(key) = latest else {
            let reading = control
                .human(&self.id, async move { viewer.dispatch(message).await })
                .await?;
            if let Some(reading) = reading {
                reading.await;
            }
            return Ok(());
        };
        let scrolls = kind == "wheel";
        control
            .human_latest(
                &self.id,
                key,
                message,
                move |waiting, mut next| {
                    if scrolls {
                        for by in ["deltaX", "deltaY"] {
                            next[by] = json!(number(waiting, by) + number(&next, by));
                        }
                    }
                    next
                },
                move |message| async move { viewer.dispatch(message).await.map(drop) },
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::editing_command;

    #[test]
    fn editing_keys_become_commands_only_with_the_right_modifier() {
        assert_eq!(editing_command("c", 2), Some("copy"));
        assert_eq!(editing_command("X", 4), Some("cut"));
        assert_eq!(editing_command("Z", 4 | 8), Some("redo"));
        assert_eq!(editing_command("a", 2), None);
        assert_eq!(editing_command("c", 3), None);
    }
}
