//! The mouse and keyboard of a page: which keys and buttons are held, and what the browser is
//! told about each change.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use serde_json::{Value, json};

use super::connection::lock;
use super::dom::Point;
use super::error::{Error, Kind, Result};
use super::frames::World;
use super::page::Page;

const KEYBOARD: &str = include_str!("../../assets/browser/keyboard.json");

const KEYPAD: i64 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Left,
    Middle,
    Right,
}

impl Button {
    fn name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Middle => "middle",
            Self::Right => "right",
        }
    }

    fn mask(self) -> u8 {
        match self {
            Self::Left => 1,
            Self::Right => 2,
            Self::Middle => 4,
        }
    }
}

const MODIFIERS: [(&str, u8); 4] = [("Alt", 1), ("Control", 2), ("Meta", 4), ("Shift", 8)];
const SHIFT: u8 = 8;

fn modifier(key: &str) -> Option<u8> {
    MODIFIERS
        .iter()
        .find_map(|(name, mask)| (*name == key).then_some(*mask))
}

#[derive(Debug, Clone)]
struct Key {
    key: String,
    code: String,
    text: String,
    key_code: i64,
    location: i64,
    shifted: Option<Box<Key>>,
}

struct Keyboard {
    keys: HashMap<String, Key>,
    mac_commands: Value,
}

fn aliases(code: &str) -> &'static [&'static str] {
    match code {
        "ShiftLeft" => &["Shift"],
        "ControlLeft" => &["Control"],
        "AltLeft" => &["Alt"],
        "MetaLeft" => &["Meta"],
        "Enter" => &["\n", "\r"],
        _ => &[],
    }
}

fn is_character(text: &str) -> bool {
    text.encode_utf16().count() == 1
}

fn keyboard() -> &'static Keyboard {
    static KEYS: OnceLock<Keyboard> = OnceLock::new();
    KEYS.get_or_init(|| {
        let mut source: Value = serde_json::from_str(KEYBOARD).unwrap_or_default();
        let mut keys = HashMap::new();
        for (code, definition) in source["layout"].as_object().into_iter().flatten() {
            let text = |name: &str| definition[name].as_str().unwrap_or_default().to_owned();
            let number = |name: &str| definition[name].as_i64().filter(|value| *value != 0);
            let key = text("key");
            let plain = Key {
                text: if is_character(&key) {
                    key.clone()
                } else {
                    text("text")
                },
                key,
                code: code.clone(),
                key_code: number("keyCodeWithoutLocation")
                    .or(number("keyCode"))
                    .unwrap_or_default(),
                location: number("location").unwrap_or_default(),
                shifted: None,
            };
            let shifted = definition["shiftKey"].as_str().map(|key| Key {
                key: key.to_owned(),
                text: key.to_owned(),
                key_code: number("shiftKeyCode").unwrap_or(plain.key_code),
                ..plain.clone()
            });
            keys.insert(
                code.clone(),
                Key {
                    shifted: shifted.clone().map(Box::new),
                    ..plain.clone()
                },
            );
            for alias in aliases(code) {
                keys.insert((*alias).to_owned(), plain.clone());
            }
            if plain.location != 0 {
                continue;
            }
            if is_character(&plain.key) {
                keys.insert(plain.key.clone(), plain);
            }
            if let Some(shifted) = shifted {
                keys.insert(shifted.key.clone(), shifted);
            }
        }
        Keyboard {
            keys,
            mac_commands: source["macEditingCommands"].take(),
        }
    })
}

/// What a key does to text on macOS, which Chromium only does when told.
fn mac_commands(code: &str, held: u8) -> Vec<String> {
    let mut shortcut = String::new();
    for name in ["Shift", "Control", "Alt", "Meta"] {
        if modifier(name).is_some_and(|mask| held & mask != 0) {
            shortcut.push_str(name);
            shortcut.push('+');
        }
    }
    shortcut.push_str(code);
    let commands = match &keyboard().mac_commands[&shortcut] {
        Value::String(command) => vec![command.as_str()],
        Value::Array(commands) => commands.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    commands
        .into_iter()
        .filter(|command| !command.starts_with("insert"))
        .map(|command| command.trim_end_matches(':').to_owned())
        .collect()
}

/// The parts of `Control+Shift+K`; a `+` with nothing before it is the key itself.
fn chord(keys: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut building = String::new();
    for character in keys.chars() {
        if character == '+' && !building.is_empty() {
            parts.push(std::mem::take(&mut building));
        } else {
            building.push(character);
        }
    }
    parts.push(building);
    parts
}

fn resolved(key: &str) -> &str {
    match key {
        "ControlOrMeta" if cfg!(target_os = "macos") => "Meta",
        "ControlOrMeta" => "Control",
        other => other,
    }
}

const WATCH_DRAG: &str = "(() => {
  let didStartDrag = Promise.resolve(false);
  let dragEvent = null;
  const dragListener = (event) => dragEvent = event;
  const mouseListener = () => {
    didStartDrag = new Promise((callback) => {
      window.addEventListener(\"dragstart\", dragListener, { once: true, capture: true });
      setTimeout(() => callback(dragEvent ? !dragEvent.defaultPrevented : false), 0);
    });
  };
  window.addEventListener(\"mousemove\", mouseListener, { once: true, capture: true });
  window.__cleanupDrag = async () => {
    const val = await didStartDrag;
    window.removeEventListener(\"mousemove\", mouseListener, { capture: true });
    window.removeEventListener(\"dragstart\", dragListener, { capture: true });
    delete window.__cleanupDrag;
    return val;
  };
})()";
const END_DRAG_WATCH: &str = "window.__cleanupDrag?.()";

#[derive(Default)]
pub(super) struct Input {
    modifiers: u8,
    held: HashSet<String>,
    x: f64,
    y: f64,
    last: Option<Button>,
    buttons: u8,
    /// What is being dragged, once a move started a drag.
    drag: Option<Value>,
}

impl Input {
    fn key(&self, name: &str) -> Result<Key> {
        let name = resolved(name);
        let mut key = keyboard()
            .keys
            .get(name)
            .cloned()
            .ok_or_else(|| Error::new(Kind::Dom, format!("Unknown key: \"{name}\"")))?;
        if self.modifiers & SHIFT != 0
            && let Some(shifted) = key.shifted.take()
        {
            key = *shifted;
        }
        if self.modifiers & !SHIFT != 0 {
            key.text.clear();
        }
        Ok(key)
    }

    async fn key_down(&mut self, page: &Arc<Page>, name: &str) -> Result<()> {
        let key = self.key(name)?;
        let repeats = !self.held.insert(key.code.clone());
        self.modifiers |= modifier(&key.key).unwrap_or(0);
        if key.code == "Escape" && self.drag.take().is_some() {
            page.session
                .send(
                    "Input.dispatchDragEvent",
                    json!({
                        "type": "dragCancel",
                        "x": self.x,
                        "y": self.y,
                        "data": {"items": [], "dragOperationsMask": 65535},
                    }),
                )
                .await?;
            return Ok(());
        }
        let commands = if cfg!(target_os = "macos") {
            mac_commands(&key.code, self.modifiers)
        } else {
            Vec::new()
        };
        page.session
            .send(
                "Input.dispatchKeyEvent",
                json!({
                    "type": if key.text.is_empty() { "rawKeyDown" } else { "keyDown" },
                    "modifiers": self.modifiers,
                    "windowsVirtualKeyCode": key.key_code,
                    "code": key.code,
                    "commands": commands,
                    "key": key.key,
                    "text": key.text,
                    "unmodifiedText": key.text,
                    "autoRepeat": repeats,
                    "location": key.location,
                    "isKeypad": key.location == KEYPAD,
                }),
            )
            .await?;
        Ok(())
    }

    async fn key_up(&mut self, page: &Arc<Page>, name: &str) -> Result<()> {
        let key = self.key(name)?;
        self.modifiers &= !modifier(&key.key).unwrap_or(0);
        self.held.remove(&key.code);
        page.session
            .send(
                "Input.dispatchKeyEvent",
                json!({
                    "type": "keyUp",
                    "modifiers": self.modifiers,
                    "key": key.key,
                    "windowsVirtualKeyCode": key.key_code,
                    "code": key.code,
                    "location": key.location,
                    "isKeypad": key.location == KEYPAD,
                }),
            )
            .await?;
        Ok(())
    }

    /// Presses a key, with the modifiers written before it.
    pub async fn press(&mut self, page: &Arc<Page>, keys: &str) -> Result<()> {
        let keys = chord(keys);
        for key in &keys {
            self.key_down(page, key).await?;
        }
        for key in keys.iter().rev() {
            self.key_up(page, key).await?;
        }
        Ok(())
    }

    pub async fn insert_text(&mut self, page: &Arc<Page>, text: &str) -> Result<()> {
        page.session
            .send("Input.insertText", json!({"text": text}))
            .await?;
        Ok(())
    }

    /// Types what the keyboard has keys for and inserts the rest.
    pub async fn type_text(&mut self, page: &Arc<Page>, text: &str) -> Result<()> {
        for character in text.chars() {
            let character = character.to_string();
            if keyboard().keys.contains_key(&character) {
                self.press(page, &character).await?;
            } else {
                self.insert_text(page, &character).await?;
            }
        }
        Ok(())
    }

    fn mouse(&self, kind: &str, point: Point, button: Option<Button>) -> Value {
        let mut event = json!({
            "type": kind,
            "button": button.map_or("none", Button::name),
            "buttons": self.buttons,
            "x": point.x,
            "y": point.y,
            "modifiers": self.modifiers,
        });
        if kind != "mouseReleased" {
            event["force"] = json!(if self.buttons == 0 { 0.0 } else { 0.5 });
        }
        event
    }

    fn drag_event(&self, kind: &str, point: Point, data: &Value) -> Value {
        json!({
            "type": kind,
            "x": point.x,
            "y": point.y,
            "data": data,
            "modifiers": self.modifiers,
        })
    }

    pub async fn move_to(&mut self, page: &Arc<Page>, point: Point, steps: u32) -> Result<()> {
        let from = Point {
            x: self.x,
            y: self.y,
        };
        (self.x, self.y) = (point.x, point.y);
        for step in 1..=steps {
            let part = f64::from(step) / f64::from(steps);
            let between = Point {
                x: from.x + (point.x - from.x) * part,
                y: from.y + (point.y - from.y) * part,
            };
            self.move_once(page, between).await?;
        }
        Ok(())
    }

    async fn move_once(&mut self, page: &Arc<Page>, point: Point) -> Result<()> {
        if let Some(drag) = &self.drag {
            let event = self.drag_event("dragOver", point, drag);
            page.session.send("Input.dispatchDragEvent", event).await?;
            return Ok(());
        }
        let moved = self.mouse("mouseMoved", point, self.last);
        if self.last != Some(Button::Left) {
            page.session.send("Input.dispatchMouseEvent", moved).await?;
            return Ok(());
        }
        page.evaluate_everywhere(WATCH_DRAG).await;
        lock(&page.state).intercepted_drag = None;
        page.session
            .send("Input.setInterceptDrags", json!({"enabled": true}))
            .await?;
        let done = page.session.send("Input.dispatchMouseEvent", moved).await;
        let starts = match &done {
            Ok(_) => page
                .evaluate_everywhere(END_DRAG_WATCH)
                .await
                .iter()
                .any(|started| *started == true),
            Err(_) => false,
        };
        page.session
            .send("Input.setInterceptDrags", json!({"enabled": false}))
            .await?;
        done?;
        if starts {
            let data = page
                .wait(|state| {
                    if state.closed {
                        return Some(Err(Error::closed()));
                    }
                    state.intercepted_drag.take().map(Ok)
                })
                .await?;
            let event = self.drag_event("dragEnter", point, &data);
            self.drag = Some(data);
            page.session.send("Input.dispatchDragEvent", event).await?;
        }
        Ok(())
    }

    pub async fn down(&mut self, page: &Arc<Page>, button: Button, count: u32) -> Result<()> {
        match self.press_button(page, button, count) {
            Some(sent) => sent.await.map(drop),
            None => Ok(()),
        }
    }

    pub async fn up(&mut self, page: &Arc<Page>, button: Button, count: u32) -> Result<()> {
        self.release_button(page, button, count).await.map(drop)
    }

    fn press_button(
        &mut self,
        page: &Arc<Page>,
        button: Button,
        count: u32,
    ) -> Option<impl Future<Output = Result<Value>> + use<>> {
        self.last = Some(button);
        self.buttons |= button.mask();
        if self.drag.is_some() {
            return None;
        }
        let at = Point {
            x: self.x,
            y: self.y,
        };
        let mut event = self.mouse("mousePressed", at, Some(button));
        event["clickCount"] = json!(count);
        Some(page.session.post("Input.dispatchMouseEvent", event))
    }

    fn release_button(
        &mut self,
        page: &Arc<Page>,
        button: Button,
        count: u32,
    ) -> impl Future<Output = Result<Value>> + use<> {
        self.last = None;
        self.buttons &= !button.mask();
        let at = Point {
            x: self.x,
            y: self.y,
        };
        let (method, event) = if let Some(drag) = self.drag.take() {
            (
                "Input.dispatchDragEvent",
                self.drag_event("drop", at, &drag),
            )
        } else {
            let mut event = self.mouse("mouseReleased", at, Some(button));
            event["clickCount"] = json!(count);
            ("Input.dispatchMouseEvent", event)
        };
        page.session.post(method, event)
    }

    /// Sends the whole click at once: an answer may only come after the page is done with it.
    pub async fn click(
        &mut self,
        page: &Arc<Page>,
        point: Point,
        button: Button,
        count: u32,
    ) -> Result<()> {
        (self.x, self.y) = (point.x, point.y);
        let moved = page.session.post(
            "Input.dispatchMouseEvent",
            self.mouse("mouseMoved", point, self.last),
        );
        let mut pressed = Vec::new();
        for nth in 1..=count {
            let down = self.press_button(page, button, nth);
            pressed.push((down, self.release_button(page, button, nth)));
        }
        moved.await?;
        for (down, up) in pressed {
            if let Some(down) = down {
                down.await?;
            }
            up.await?;
        }
        Ok(())
    }
}

impl Page {
    /// Runs an expression in every frame that can answer now.
    async fn evaluate_everywhere(&self, expression: &str) -> Vec<Value> {
        let frames: Vec<String> = {
            let state = lock(&self.state);
            state
                .tree
                .frames
                .values()
                .filter(|frame| frame.utility.is_some())
                .map(|frame| frame.id.clone())
                .collect()
        };
        let answers: Vec<_> = frames
            .iter()
            .map(|frame| {
                self.unless_stalled(
                    frame,
                    self.evaluate_frame(frame, World::Utility, expression),
                )
            })
            .collect();
        futures_util::future::join_all(answers)
            .await
            .into_iter()
            .map(|answer| answer.unwrap_or(json!(false)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_carry_the_text_that_the_held_modifiers_leave() {
        let mut input = Input::default();
        let seen = |input: &Input, name: &str| {
            let key = input.key(name).unwrap();
            (key.key, key.code, key.text, key.key_code)
        };
        let entry = |key: &str, code: &str, text: &str, number: i64| {
            (key.to_owned(), code.to_owned(), text.to_owned(), number)
        };
        assert_eq!(seen(&input, "KeyA"), entry("a", "KeyA", "a", 65));
        assert_eq!(seen(&input, "A"), entry("A", "KeyA", "A", 65));
        assert_eq!(seen(&input, "\n"), entry("Enter", "Enter", "\r", 13));
        input.modifiers = SHIFT;
        assert_eq!(seen(&input, "KeyA"), entry("A", "KeyA", "A", 65));
        assert_eq!(seen(&input, "a"), entry("a", "KeyA", "a", 65));
        input.modifiers = 2;
        assert_eq!(
            seen(&input, "ControlOrMeta").0,
            if cfg!(target_os = "macos") {
                "Meta"
            } else {
                "Control"
            }
        );
        assert_eq!(seen(&input, "A"), entry("A", "KeyA", "", 65));
        assert_eq!(chord("Control++"), ["Control", "+"]);
        assert_eq!(chord("+"), ["+"]);
        assert_eq!(
            input.key("nope").unwrap_err().message,
            "Unknown key: \"nope\""
        );
    }
}
