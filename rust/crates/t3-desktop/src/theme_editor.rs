//! The theme editor (`ThemeEditorPanel.tsx`, `ThemeColorPicker.tsx`): a floating panel that
//! edits a draft theme while the app shows it, two colours at a time or every role.
//!
//! The web's Inspect reads the DOM to find which role paints an element. GPUI keeps no such
//! record, so Inspect is shown disabled and a picked colour has no use count.

use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext, Bounds, Context, CursorStyle, Entity, EventEmitter, Focusable,
    FontWeight, Hsla, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, canvas, deferred, div,
    linear_color_stop, linear_gradient, px,
};
use serde_json::Value;

use crate::i18n::t;
use crate::prefs::dp;
use crate::prefs::mono_font;
use crate::settings::widgets::{fade, field, focus_ring, ghost_button, shadow_xs, switch};
use crate::settings::{hex_to_hsv, hsv_to_hex};
use crate::theme::{Appearance, Theme, radius, radius_xl};
use crate::theme_palette::{self as palette, Colors};
use crate::ui::{ButtonKind, Tipped, icon_button, popup, theme};

const MARGIN: f32 = 8.;
const MIN_WIDTH: f32 = 280.;
const MIN_HEIGHT: f32 = 220.;
const SIMPLE: [(&str, &str); 2] = [("canvas", "Background"), ("accent", "Accent")];

struct Family {
    label: &'static str,
    role: &'static str,
    /// The other roles' names, which the filter also matches.
    also: &'static str,
}

const fn family(label: &'static str, role: &'static str, also: &'static str) -> Family {
    Family { label, role, also }
}

/// `THEME_EDITOR_ROLE_GROUPS`.
const GROUPS: [(&str, &[Family]); 5] = [
    (
        "Foundation",
        &[
            family("Background", "canvas", "chrome toolbar background"),
            family("Surface", "surface", ""),
            family("Raised surface", "surfaceRaised", "surface raised"),
            family("Overlay", "surfaceOverlay", "surface overlay"),
            family("Text", "text", "toolbar text toolbar control text"),
            family(
                "Muted text",
                "mutedForeground",
                "text muted muted foreground placeholder secondary label icon muted sidebar muted foreground",
            ),
            family("Border", "border", "toolbar border sidebar border"),
            family("Input", "input", ""),
        ],
    ),
    (
        "Brand & content",
        &[
            family(
                "Subtle surface",
                "secondary",
                "secondary secondary foreground muted toolbar control",
            ),
            family(
                "Highlight surface",
                "accentSurface",
                "accent surface accent surface foreground toolbar control hover",
            ),
            family(
                "Accent",
                "accent",
                "accent color accent foreground focus update update text update background terminal cursor",
            ),
            family(
                "Action",
                "messageAction",
                "message action message action foreground message action hover",
            ),
            family("Message surface", "messageSurface", "message foreground"),
            family(
                "Code surface",
                "codeBackground",
                "code background code foreground",
            ),
        ],
    ),
    (
        "Search",
        &[
            family(
                "Search matches",
                "searchMatchBackground",
                "search match background search match foreground",
            ),
            family(
                "Current match",
                "searchMatchActiveBackground",
                "search match active background search match active foreground",
            ),
        ],
    ),
    (
        "Context",
        &[
            family(
                "Sidebar background",
                "sidebar",
                "sidebar sidebar foreground",
            ),
            family(
                "Sidebar controls",
                "sidebarControlSurface",
                "sidebar control surface",
            ),
            family(
                "Sidebar selection",
                "sidebarRowSelected",
                "sidebar row hover sidebar row active sidebar row selected",
            ),
            family(
                "Terminal background",
                "terminalBackground",
                "terminal foreground terminal selection terminal scrollbar terminal scrollbar hover",
            ),
        ],
    ),
    (
        "Status",
        &[
            family("Error", "error", "error text error background"),
            family("Warning", "warning", "warning text warning background"),
        ],
    ),
];

/// What the editor opens on (`ThemeEditorSessionInput`).
#[derive(Clone, Default)]
pub struct Session {
    pub editing: Option<String>,
    pub seed: Option<String>,
    pub name: Option<String>,
}

pub enum ThemeEditorEvent {
    Close,
    /// The theme was saved; `created` or merged themes become the active one.
    Saved {
        id: String,
        activate: bool,
    },
}

struct Picker {
    role: &'static str,
    hsv: (f32, f32, f32),
    hex: Entity<InputState>,
    rgb: Entity<InputState>,
    before: Snapshot,
}

#[derive(Clone)]
struct Snapshot {
    colors: [Colors; 2],
    dirty: [bool; 2],
    regenerate: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Drag {
    /// The pointer's offset in the panel's header.
    Move(f32, f32),
    /// The pointer and the panel's size when a resize began.
    Resize(Point<Pixels>, f32, f32),
    Plane,
    Hue,
}

pub struct ThemeEditor {
    editing: Option<Value>,
    source: Option<Value>,
    name: Entity<InputState>,
    filter: Entity<InputState>,
    css: Entity<TextareaState>,
    fields: HashMap<&'static str, Entity<InputState>>,
    appearance: Appearance,
    advanced: bool,
    draft: Snapshot,
    css_open: bool,
    error: Option<String>,
    minimized: bool,
    selected: Option<&'static str>,
    picker: Option<Picker>,
    merge_key: Option<String>,
    position: Option<(f32, f32)>,
    size: Option<(f32, f32)>,
    drag: Option<Drag>,
    bounds: Rc<std::cell::Cell<Bounds<Pixels>>>,
    plane: Rc<std::cell::Cell<Bounds<Pixels>>>,
    hue: Rc<std::cell::Cell<Bounds<Pixels>>>,
    scroll: ScrollHandle,
    /// The palette on screen, so the preview is applied once per change.
    shown: Option<(Appearance, Colors)>,
    subscriptions: Vec<Subscription>,
}

impl EventEmitter<ThemeEditorEvent> for ThemeEditor {}

const fn slot(appearance: Appearance) -> usize {
    match appearance {
        Appearance::Light => 0,
        Appearance::Dark => 1,
    }
}

fn other(appearance: Appearance) -> Appearance {
    match appearance {
        Appearance::Light => Appearance::Dark,
        Appearance::Dark => Appearance::Light,
    }
}

fn paint(value: &str) -> Hsla {
    let hex = palette::to_hex(value).unwrap_or_else(|| "#000000".into());
    let rgba = u32::from_str_radix(&format!("{hex:f<9}")[1..], 16).unwrap_or(0xff);
    gpui_kit::rgba(rgba).into()
}

/// What a colour field shows: hex for the palette's own `oklch()`, else the typed text.
fn shown_value(value: &str) -> String {
    if value.trim().to_ascii_lowercase().starts_with("oklch(") {
        palette::to_hex(value).unwrap_or_else(|| value.to_owned())
    } else {
        value.to_owned()
    }
}

fn rgb_text(hex: &str) -> String {
    let value = u32::from_str_radix(hex.get(1..7).unwrap_or("0"), 16).unwrap_or(0);
    format!("{}, {}, {}", value >> 16, (value >> 8) & 255, value & 255)
}

/// `themeRgbToHex`.
fn rgb_to_hex(text: &str) -> Option<String> {
    let text = text.trim();
    let text = text.strip_prefix("rgb(").unwrap_or(text);
    let text = text.strip_suffix(')').unwrap_or(text);
    let channels: Vec<u8> = text
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|part| !part.is_empty())
        .map(|part| part.parse().ok())
        .collect::<Option<_>>()?;
    match channels[..] {
        [r, g, b] => Some(format!("#{r:02x}{g:02x}{b:02x}")),
        _ => None,
    }
}

fn short_hex(text: &str) -> bool {
    let text = text.trim();
    (4..=5).contains(&text.len())
        && text.starts_with('#')
        && text[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

fn same_name(theme: &Value, name: &str) -> bool {
    theme["label"]
        .as_str()
        .is_some_and(|label| label.trim().to_lowercase() == name.trim().to_lowercase())
}

fn label_of(theme: &Value) -> &str {
    theme["label"].as_str().unwrap_or_default()
}

impl ThemeEditor {
    pub fn new(session: Session, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let editing = session.editing.and_then(|id| palette::definition(&id, cx));
        let seed = session.seed.and_then(|id| palette::definition(&id, cx));
        let source = editing.clone().or(seed);
        let initial = theme(cx).appearance;
        let mut colors = [
            palette::standard(Appearance::Light),
            palette::standard(Appearance::Dark),
        ];
        let mut appearance = initial;
        if let Some(source) = &source {
            let modes = palette::modes(source);
            for mode in &modes {
                if let Some(palette) = palette::colors_for(source, *mode) {
                    colors[slot(*mode)] = palette;
                }
            }
            if !modes.contains(&initial) {
                appearance = other(initial);
            }
        }
        // Unmanaged themes open in advanced mode, keeping imported or hand-tuned colours.
        let unmanaged = source
            .as_ref()
            .is_some_and(|source| source["managed"] != true);
        let label = editing
            .as_ref()
            .map(|theme| label_of(theme).to_owned())
            .or(session.name)
            .unwrap_or_default();
        let placeholder = if editing.is_some() {
            t("Theme name")
        } else {
            t("e.g. Rosewood")
        };
        let name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(placeholder)
                .default_value(label)
        });
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder(t("Filter colors")));
        let css_text = source
            .as_ref()
            .and_then(|source| source["css"].as_str())
            .unwrap_or_default()
            .to_owned();
        let css_open = !css_text.is_empty();
        let css = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(9)
                .soft_wrap(false)
                .default_value(css_text)
        });
        let focus = name.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        let subscriptions = vec![
            cx.subscribe(&name, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.error = None;
                    this.follow_merge(cx);
                    cx.notify();
                }
            }),
            cx.subscribe(&filter, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.observe(&css, |_, _, cx| cx.notify()),
        ];
        let mut this = Self {
            editing,
            source,
            name,
            filter,
            css,
            fields: HashMap::new(),
            appearance,
            advanced: unmanaged,
            draft: Snapshot {
                colors,
                dirty: [false; 2],
                regenerate: unmanaged,
            },
            css_open,
            error: None,
            minimized: false,
            selected: None,
            picker: None,
            merge_key: None,
            position: None,
            size: None,
            drag: None,
            bounds: Rc::default(),
            plane: Rc::default(),
            hue: Rc::default(),
            scroll: ScrollHandle::new(),
            shown: None,
            subscriptions,
        };
        this.preview(cx);
        this
    }

    fn colors(&self) -> &Colors {
        &self.draft.colors[slot(self.appearance)]
    }

    fn typed_name(&self, cx: &App) -> String {
        self.name.read(cx).value().to_string()
    }

    /// The saved theme this draft's name points at, which it then adds a palette to.
    fn merge_target(&self, cx: &mut App) -> Option<Value> {
        let name = self.typed_name(cx);
        if name.trim().is_empty() {
            return None;
        }
        let id = palette::id_from_name(&name);
        let own = self.editing.as_ref().map(|theme| theme["id"].clone());
        palette::custom(cx).into_iter().find(|theme| {
            Some(&theme["id"]) != own.as_ref() && (theme["id"] == id || same_name(theme, &name))
        })
    }

    /// A new theme named like a one-sided one switches to the side that is missing.
    fn follow_merge(&mut self, cx: &mut Context<Self>) {
        let target = self
            .editing
            .is_none()
            .then(|| self.merge_target(cx))
            .flatten();
        let key = target
            .as_ref()
            .map(|theme| theme["id"].as_str().unwrap_or_default().to_owned());
        if key == self.merge_key {
            return;
        }
        self.merge_key = key;
        if let Some(target) = target
            && palette::modes(&target) == [self.appearance]
        {
            self.appearance = other(self.appearance);
            self.preview(cx);
        }
    }

    /// Why an appearance cannot be edited (`appearanceLockReason`).
    fn lock_reason(&self, appearance: Appearance, target: Option<&Value>) -> Option<String> {
        if let Some(editing) = &self.editing {
            return (!palette::modes(editing).contains(&appearance)).then(|| {
                let label = label_of(editing);
                if appearance == Appearance::Dark {
                    tr!("“{label}” has no dark palette. Create a theme with the same name to add one.", label)
                } else {
                    tr!("“{label}” has no light palette. Create a theme with the same name to add one.", label)
                }
            });
        }
        target
            .filter(|target| palette::modes(target).contains(&appearance))
            .map(|target| {
                let label = label_of(target);
                if appearance == Appearance::Dark {
                    tr!("“{label}” already has a dark palette.", label)
                } else {
                    tr!("“{label}” already has a light palette.", label)
                }
            })
    }

    /// `applyThemeColorPreview`: the app wears the draft while the editor is open.
    fn preview(&mut self, cx: &mut Context<Self>) {
        let next = (self.appearance, self.colors().clone());
        if self.shown.as_ref() == Some(&next) {
            return;
        }
        let shown = Theme::from_roles(&next.1, next.0)
            .settled(crate::prefs::contrast(), crate::prefs::glass());
        let syntax = self
            .editing
            .as_ref()
            .or(self.source.as_ref())
            .and_then(|theme| theme["syntax"].get(palette::mode_key(next.0)))
            .cloned();
        shown.apply_to_components(syntax.as_ref(), cx);
        cx.set_global(shown);
        cx.refresh_windows();
        self.shown = Some(next);
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        cx.emit(ThemeEditorEvent::Close);
    }

    fn update_color(&mut self, role: &'static str, value: &str, cx: &mut Context<Self>) {
        let at = slot(self.appearance);
        let current = &self.draft.colors[at];
        let next = if self.advanced {
            self.draft.regenerate = true;
            palette::update_family(self.appearance, current, role, value)
        } else {
            let mut next = current.clone();
            next.insert(role.into(), Value::String(value.to_owned()));
            if palette::is_color(value) {
                self.draft.dirty[at] = true;
            }
            guided(self.appearance, &next).unwrap_or(next)
        };
        self.draft.colors[at] = next;
        self.preview(cx);
        cx.notify();
    }

    /// Leaving advanced mode rebuilds a hand-tuned palette from its two colours.
    fn set_advanced(&mut self, advanced: bool, cx: &mut Context<Self>) {
        self.advanced = advanced;
        self.picker = None;
        if !advanced {
            if !SIMPLE.iter().any(|(role, _)| Some(*role) == self.selected) {
                self.selected = None;
            }
            if std::mem::take(&mut self.draft.regenerate) {
                let both = self
                    .editing
                    .as_ref()
                    .is_some_and(|theme| palette::modes(theme).len() > 1);
                for mode in [Appearance::Light, Appearance::Dark] {
                    if both || mode == self.appearance {
                        let at = slot(mode);
                        self.draft.dirty[at] = true;
                        self.draft.colors[at] = managed(mode, &self.draft.colors[at]);
                    }
                }
            }
        }
        self.preview(cx);
        cx.notify();
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        self.error = self.try_save(cx).err();
        cx.notify();
    }

    fn try_save(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        let name = self.typed_name(cx);
        if name.trim().is_empty() {
            return Err(t("Name your theme first.").into());
        }
        let target = self.merge_target(cx);
        let css = self.css.read(cx).value().to_string();
        let target_css = target.as_ref().and_then(|theme| theme["css"].as_str());
        if let (Some(target), Some(theirs)) = (&target, target_css)
            && !css.trim().is_empty()
            && theirs != css
        {
            return Err(tr!(
                "“{label}” has different custom CSS. Use the same CSS or pick another name.",
                label = label_of(target)
            ));
        }
        // A merge keeps the target's CSS when this draft has none.
        let css = if css.trim().is_empty() {
            target_css.unwrap_or_default().to_owned()
        } else {
            css
        };
        let palette_for = |mode: Appearance| {
            let at = slot(mode);
            let colors = &self.draft.colors[at];
            if !self.advanced && self.draft.dirty[at] {
                guided(mode, colors).unwrap_or_else(|| colors.clone())
            } else {
                colors.clone()
            }
        };
        let source_syntax = |mode: Appearance| {
            self.source
                .as_ref()
                .map(|theme| theme["syntax"][palette::mode_key(mode)].clone())
                .filter(|syntax| !syntax.is_null())
        };
        let edited = match &self.editing {
            Some(editing) => palette::modes(editing),
            None => vec![self.appearance],
        };
        let mut syntax = target
            .as_ref()
            .and_then(|theme| theme["syntax"].as_object().cloned())
            .unwrap_or_default();
        for mode in &edited {
            if let Some(from) = source_syntax(*mode) {
                syntax.insert(palette::mode_key(*mode).into(), from);
            }
        }
        let drawn: Vec<_> = edited
            .iter()
            .map(|mode| (*mode, palette_for(*mode)))
            .collect();
        let base_of = |theme: &Value| {
            if theme["appearance"] == "dark" {
                Appearance::Dark
            } else {
                Appearance::Light
            }
        };
        let (saved, activate) = if let Some(target) = &target {
            let taken = palette::modes(target);
            if let Some(mode) = edited.iter().find(|mode| taken.contains(mode)) {
                return Err(if self.editing.is_some() {
                    let label = label_of(target);
                    if *mode == Appearance::Dark {
                        tr!(
                            "“{label}” already has a dark palette. Pick another name.",
                            label
                        )
                    } else {
                        tr!(
                            "“{label}” already has a light palette. Pick another name.",
                            label
                        )
                    }
                } else {
                    tr!(
                        "“{label}” already has light and dark palettes. Pick another name.",
                        label = label_of(target)
                    )
                });
            }
            let mut palettes: Vec<_> = taken
                .iter()
                .filter_map(|mode| Some((*mode, palette::colors_for(target, *mode)?)))
                .collect();
            palettes.extend(drawn);
            let theme = palette::build(palette::Draft {
                id: target["id"].as_str().map(str::to_owned),
                label: label_of(target).to_owned(),
                base: base_of(target),
                palettes,
                managed: target["managed"] == true && !self.advanced,
                css,
                syntax: Value::Object(syntax),
                collection: target["collection"].clone(),
            })?;
            let retired = self
                .editing
                .as_ref()
                .and_then(|theme| theme["id"].as_str().map(str::to_owned));
            palette::replace(theme.clone(), retired.as_deref(), cx)?;
            (theme, true)
        } else {
            let theme = palette::build(palette::Draft {
                id: self
                    .editing
                    .as_ref()
                    .and_then(|theme| theme["id"].as_str().map(str::to_owned)),
                label: name,
                base: self.editing.as_ref().map_or(self.appearance, base_of),
                palettes: drawn,
                managed: !self.advanced,
                css,
                syntax: Value::Object(syntax),
                collection: self
                    .editing
                    .as_ref()
                    .map_or(Value::Null, |theme| theme["collection"].clone()),
            })?;
            if self.editing.is_some() {
                palette::replace(theme.clone(), None, cx)?;
            } else {
                palette::install(theme.clone(), cx)?;
            }
            (theme, self.editing.is_none())
        };
        cx.emit(ThemeEditorEvent::Saved {
            id: saved["id"].as_str().unwrap_or_default().to_owned(),
            activate,
        });
        Ok(())
    }

    fn open_picker(&mut self, role: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        if self.picker.take().is_some_and(|open| open.role == role) {
            cx.notify();
            return;
        }
        self.selected = Some(role);
        let hex = opaque(palette::color(self.colors(), role));
        let (hex_text, rgb) = (hex.clone(), rgb_text(&hex));
        let hex_input = cx.new(|cx| InputState::new(window, cx).default_value(hex_text));
        let rgb_input = cx.new(|cx| InputState::new(window, cx).default_value(rgb));
        for (input, is_hex) in [(&hex_input, true), (&rgb_input, false)] {
            self.subscriptions.push(cx.subscribe_in(
                input,
                window,
                move |this, input, event: &InputEvent, window, cx| {
                    if !matches!(event, InputEvent::Change) {
                        return;
                    }
                    let text = input.read(cx).value().to_string();
                    let color = if is_hex {
                        (text.len() == 7 && palette::is_color(&text)).then(|| text.to_lowercase())
                    } else {
                        rgb_to_hex(&text)
                    };
                    if let Some(color) = color {
                        this.pick(hex_to_hsv(&color), Some(is_hex), window, cx);
                    }
                },
            ));
        }
        self.picker = Some(Picker {
            role,
            hsv: hex_to_hsv(&hex),
            hex: hex_input,
            rgb: rgb_input,
            before: self.draft.clone(),
        });
        cx.notify();
    }

    /// A colour chosen in the picker; `typed` is the field it was typed in, left as typed.
    fn pick(
        &mut self,
        hsv: (f32, f32, f32),
        typed: Option<bool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(picker) = self.picker.as_mut() else {
            return;
        };
        picker.hsv = hsv;
        let role = picker.role;
        let hex = hsv_to_hex(hsv.0, hsv.1, hsv.2);
        if typed != Some(true) {
            picker
                .hex
                .update(cx, |input, cx| input.set_value(hex.clone(), window, cx));
        }
        if typed != Some(false) {
            picker
                .rgb
                .update(cx, |input, cx| input.set_value(rgb_text(&hex), window, cx));
        }
        let alpha = palette::to_hex(palette::color(self.colors(), role))
            .and_then(|hex| hex.get(7..).map(str::to_owned))
            .unwrap_or_default();
        self.update_color(role, &format!("{hex}{alpha}"), cx);
    }

    /// Escape in the picker puts the whole palette back.
    fn cancel_picker(&mut self, cx: &mut Context<Self>) {
        if let Some(picker) = self.picker.take() {
            self.draft = picker.before;
            self.preview(cx);
            cx.notify();
        }
    }

    fn follow_drag(&mut self, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(drag) = self.drag else { return };
        let viewport = window.viewport_size();
        let (vw, vh) = (f32::from(viewport.width), f32::from(viewport.height));
        let part = |bounds: Bounds<Pixels>| {
            let x = f32::from(at.x - bounds.origin.x) / f32::from(bounds.size.width).max(1.);
            let y = f32::from(at.y - bounds.origin.y) / f32::from(bounds.size.height).max(1.);
            (x.clamp(0., 1.), y.clamp(0., 1.))
        };
        match drag {
            Drag::Move(dx, dy) => {
                self.position = Some((f32::from(at.x) - dx, f32::from(at.y) - dy));
                cx.notify();
            }
            Drag::Resize(from, width, height) => {
                let origin = self.bounds.get().origin;
                let grow = |start: f32, by: Pixels, min: f32, room: f32| {
                    (start + f32::from(by)).max(min).min(room.max(min))
                };
                let left = f32::from(origin.x);
                let top = f32::from(origin.y);
                self.size = Some((
                    grow(width, at.x - from.x, MIN_WIDTH, vw - MARGIN - left),
                    grow(height, at.y - from.y, MIN_HEIGHT, vh - MARGIN - top),
                ));
                cx.notify();
            }
            Drag::Plane => {
                let (x, y) = part(self.plane.get());
                if let Some(hue) = self.picker.as_ref().map(|picker| picker.hsv.0) {
                    self.pick((hue, x, 1. - y), None, window, cx);
                }
            }
            Drag::Hue => {
                let (x, _) = part(self.hue.get());
                if let Some((_, s, v)) = self.picker.as_ref().map(|picker| picker.hsv) {
                    self.pick((x * 360., s, v), None, window, cx);
                }
            }
        }
    }

    /// The role's hex field, following the palette while it is not being typed in.
    fn hex_field(
        &mut self,
        role: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        let value = shown_value(palette::color(self.colors(), role));
        let input = match self.fields.get(role) {
            Some(input) => input.clone(),
            None => {
                let shown = value.clone();
                let input = cx.new(|cx| InputState::new(window, cx).default_value(shown));
                self.subscriptions.push(cx.subscribe(
                    &input,
                    move |this, input, event: &InputEvent, cx| {
                        let text = input.read(cx).value().to_string();
                        match event {
                            InputEvent::Focus => {
                                this.selected = Some(role);
                                cx.notify();
                            }
                            // Shorthand is usually a longer hex mid-deletion: taken on blur.
                            InputEvent::Change if !short_hex(&text) => {
                                this.update_color(role, &text, cx);
                            }
                            InputEvent::Blur if short_hex(&text) => {
                                this.update_color(role, &text, cx);
                            }
                            InputEvent::Blur => cx.notify(),
                            _ => {}
                        }
                    },
                ));
                self.fields.insert(role, input.clone());
                input
            }
        };
        if !input.read(cx).focus_handle(cx).is_focused(window)
            && input.read(cx).value().as_ref() != value
        {
            input.update(cx, |input, cx| input.set_value(value, window, cx));
        }
        input
    }

    /// `ThemeColorField`.
    fn color_field(
        &mut self,
        role: &'static str,
        label: &'static str,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let input = self.hex_field(role, window, cx);
        let focused = input.read(cx).focus_handle(cx).is_focused(window);
        let invalid = !palette::is_color(&input.read(cx).value());
        let selected = self.selected == Some(role);
        let value = palette::color(self.colors(), role).to_owned();
        let ink = theme.foreground;
        let open = self.picker.as_ref().is_some_and(|p| p.role == role);
        let picker = open.then(|| self.picker_panel(label, theme, cx));
        div()
            .flex()
            .min_h(dp(44.))
            .min_w_0()
            .items_center()
            .gap_2()
            .rounded(radius())
            .px_2()
            .py(dp(6.))
            .when(selected, |row| {
                row.bg(theme.accent.opacity(0.6))
                    .shadow(vec![gpui_kit::BoxShadow {
                        color: theme.ring,
                        offset: gpui_kit::point(px(0.), px(0.)),
                        blur_radius: px(0.),
                        spread_radius: px(1.),
                        inset: true,
                    }])
            })
            .child(
                div()
                    .id(SharedString::from(format!("theme-role-{role}")))
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .cursor_pointer()
                    .hover(move |style| style.text_color(ink))
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected = (this.selected != Some(role)).then_some(role);
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .relative()
                    .flex_none()
                    .child(
                        div()
                            .id(SharedString::from(format!("theme-swatch-{role}")))
                            .size(dp(24.))
                            .rounded_full()
                            .border_1()
                            .border_color(theme.foreground.opacity(0.3))
                            .bg(paint(&value))
                            .cursor_pointer()
                            .tip(tr!("Choose {label} color", label))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_picker(role, window, cx);
                            })),
                    )
                    .children(picker),
            )
            .child(
                field(theme, Some(112.))
                    .font_family(mono_font())
                    .text_xs()
                    .px(dp(9.))
                    .when(focused, |field| focus_ring(field, theme))
                    .when(invalid, |field| {
                        field.border_color(theme.destructive.opacity(0.64))
                    })
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&input)
                                .appearance(false)
                                .px_0()
                                .h(dp(26.))
                                .text_xs(),
                        ),
                    ),
            )
            .into_any_element()
    }

    /// `ThemeColorPickerPanel`, under its swatch.
    fn picker_panel(
        &self,
        label: &'static str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(picker) = &self.picker else {
            return div().into_any_element();
        };
        let (hue, saturation, value) = picker.hsv;
        let current = paint(&hsv_to_hex(hue, saturation, value));
        let hue_color = paint(&hsv_to_hex(hue, 1., 1.));
        let measure = |slot: &Rc<std::cell::Cell<Bounds<Pixels>>>| {
            let slot = slot.clone();
            canvas(move |bounds, _, _| slot.set(bounds), |_, (), _, _| {})
                .absolute()
                .size_full()
        };
        let thumb = |size: f32| {
            div()
                .absolute()
                .size(px(size))
                .rounded_full()
                .border_2()
                .border_color(gpui_kit::white())
                .shadow(vec![gpui_kit::BoxShadow {
                    color: gpui_kit::black().opacity(0.4),
                    offset: gpui_kit::point(px(0.), px(0.)),
                    blur_radius: px(0.),
                    spread_radius: px(1.),
                    inset: false,
                }])
        };
        let plane = div()
            .relative()
            .h(dp(144.))
            .rounded(radius())
            .bg(hue_color)
            .cursor_crosshair()
            .child(measure(&self.plane))
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(radius())
                    .bg(linear_gradient(
                        90.,
                        linear_color_stop(gpui_kit::white(), 0.),
                        linear_color_stop(gpui_kit::white().opacity(0.), 1.),
                    )),
            )
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(radius())
                    .bg(linear_gradient(
                        0.,
                        linear_color_stop(gpui_kit::black(), 0.),
                        linear_color_stop(gpui_kit::black().opacity(0.), 1.),
                    )),
            )
            .child(
                thumb(12.)
                    .left(gpui_kit::relative(saturation))
                    .top(gpui_kit::relative(1. - value))
                    .ml(dp(-6.))
                    .mt(dp(-6.)),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.drag = Some(Drag::Plane);
                    this.follow_drag(event.position, window, cx);
                }),
            );
        let stops: [u32; 7] = [
            0xff_00_00, 0xff_ff_00, 0x00_ff_00, 0x00_ff_ff, 0x00_00_ff, 0xff_00_ff, 0xff_00_00,
        ];
        let slider = div()
            .relative()
            .flex()
            .items_center()
            .h(dp(24.))
            .cursor_pointer()
            .child(measure(&self.hue))
            .child(
                div()
                    .flex()
                    .w_full()
                    .h(dp(10.))
                    .rounded_full()
                    .overflow_hidden()
                    .children(stops.windows(2).enumerate().map(|(index, pair)| {
                        div()
                            .flex_1()
                            .h_full()
                            .when(index == 0, Styled::rounded_l_full)
                            .when(index == 5, Styled::rounded_r_full)
                            .bg(linear_gradient(
                                90.,
                                linear_color_stop(gpui_kit::rgb(pair[0]), 0.),
                                linear_color_stop(gpui_kit::rgb(pair[1]), 1.),
                            ))
                    })),
            )
            .child(
                thumb(16.)
                    .left(gpui_kit::relative(hue / 360.))
                    .ml(dp(-8.))
                    .bg(hue_color),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.drag = Some(Drag::Hue);
                    this.follow_drag(event.position, window, cx);
                }),
            );
        let text_field = |name: &'static str, input: &Entity<InputState>, dot: bool| {
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(
                    div()
                        .px_1()
                        .text_size(dp(10.))
                        .line_height(dp(15.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.muted_foreground)
                        .child(name),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .h(dp(34.))
                        .px_2()
                        .rounded(radius())
                        .border_1()
                        .border_color(theme.input)
                        .bg(theme.background)
                        .when(dot, |field| {
                            field.child(div().flex_none().size(dp(14.)).rounded_full().bg(current))
                        })
                        .child(
                            div().flex_1().min_w_0().font_family(mono_font()).child(
                                Input::new(input)
                                    .appearance(false)
                                    .px_0()
                                    .h(dp(32.))
                                    .text_xs(),
                            ),
                        ),
                )
        };
        let panel = popup(theme)
            .w(dp(288.))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                // A drag that began inside may end outside.
                if this.drag.is_none() {
                    this.picker = None;
                    cx.notify();
                }
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(fade(theme.border, 0.7))
                    .px_4()
                    .py_3()
                    .child(
                        div()
                            .min_w_0()
                            .child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .line_height(dp(16.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(label),
                            )
                            .child(
                                div()
                                    .text_size(dp(11.))
                                    .line_height(dp(16.5))
                                    .text_color(theme.muted_foreground)
                                    .child(t("Choose a color")),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .size(dp(28.))
                            .rounded_full()
                            .shadow(shadow_xs(theme))
                            .bg(current),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_3()
                    .child(plane)
                    .child(slider)
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(text_field("HEX", &picker.hex, true))
                            .child(text_field("RGB", &picker.rgb, false)),
                    ),
            );
        deferred(
            div().absolute().top(dp(34.)).right_0().size_0().child(
                gpui_kit::anchored()
                    .anchor(gpui_kit::Anchor::TopRight)
                    .snap_to_window_with_margin(dp(8.))
                    .child(panel),
            ),
        )
        .with_priority(4)
        .into_any_element()
    }

    fn color_fields(
        &mut self,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if !self.advanced {
            let rows: Vec<_> = SIMPLE
                .into_iter()
                .map(|(role, label)| self.color_field(role, t(label), theme, window, cx))
                .collect();
            return div()
                .flex()
                .flex_col()
                .gap_1()
                .children(rows)
                .into_any_element();
        }
        let query = self.filter.read(cx).value().trim().to_lowercase();
        let mut sections = Vec::new();
        for (title, families) in GROUPS {
            let rows: Vec<_> = families
                .iter()
                .filter(|family| {
                    query.is_empty()
                        || format!("{} {}", t(family.label).to_lowercase(), family.also)
                            .contains(&query)
                })
                .map(|family| self.color_field(family.role, t(family.label), theme, window, cx))
                .collect();
            if !rows.is_empty() {
                sections.push(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .child(t(title)),
                        )
                        .child(div().flex().flex_col().gap_1().children(rows)),
                );
            }
        }
        let empty = sections.is_empty();
        div()
            .flex()
            .flex_col()
            .gap_5()
            .children(sections)
            .when(empty, |list| {
                list.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(t("No matches.")),
                )
            })
            .into_any_element()
    }

    /// The "Custom CSS" section. The native app keeps and exports a theme's CSS for the web.
    fn css_section(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let open = self.css_open;
        let state = self.css.read(cx);
        let at = state.cursor_position();
        let empty = state.value().is_empty();
        div()
            .flex()
            .flex_col()
            .items_start()
            .gap_2()
            .child(
                ghost_button(
                    "theme-css",
                    Some(if open { "chevron-down" } else { "chevron-right" }),
                    Some(t("Custom CSS").into()),
                    24.,
                    theme,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.css_open = !this.css_open;
                    cx.notify();
                })),
            )
            .when(open, |section| {
                section
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Saved with this theme and included when you export it. This app does not apply it: only T3 Code in a browser and the Electron app do."),
                    )
                    .child(
                        div()
                            .w_full()
                            .overflow_hidden()
                            .rounded(radius())
                            .border_1()
                            .border_color(theme.input)
                            .bg(theme.code_background)
                            .font_family(mono_font())
                            .child(
                                div().text_xs().line_height(dp(20.)).child(
                                    Textarea::new(&self.css)
                                        .appearance(false)
                                        .h(dp(208.))
                                        .p(dp(4.))
                                        .text_xs(),
                                ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .justify_between()
                                    .border_t_1()
                                    .border_color(theme.input)
                                    .px_3()
                                    .py_1()
                                    .text_xs()
                                    .child("CSS")
                                    .child(tr!("Ln {}, Col {}", _ = at.line + 1, _ = at.character + 1)),
                            ),
                    )
                    .child(
                        div().flex().w_full().justify_end().child(
                            ghost_button(
                                "theme-css-clear",
                                None,
                                Some(t("Clear CSS").into()),
                                24.,
                                theme,
                            )
                            .when(empty, |clear| clear.opacity(0.64))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.css
                                    .update(cx, |css, cx| css.set_value("", window, cx));
                                cx.notify();
                            })),
                        ),
                    )
            })
            .into_any_element()
    }

    fn header(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let status = self.selected.map_or(t("Select a color below"), |role| {
            GROUPS
                .iter()
                .flat_map(|(_, families)| families.iter())
                .find(|family| family.role == role)
                .map_or("", |family| family.label)
        });
        div()
            .id("theme-editor-header")
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .border_b_1()
            .border_color(fade(theme.border, 0.7))
            .px_3()
            .py_2()
            .cursor(if matches!(self.drag, Some(Drag::Move(..))) {
                CursorStyle::ClosedHand
            } else {
                CursorStyle::OpenHand
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    let origin = this.bounds.get().origin;
                    this.drag = Some(Drag::Move(
                        f32::from(event.position.x - origin.x),
                        f32::from(event.position.y - origin.y),
                    ));
                    cx.notify();
                }),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_baseline()
                    .gap_2()
                    .child(
                        div()
                            .flex_none()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child(if self.editing.is_some() {
                                t("Edit theme")
                            } else {
                                t("Create theme")
                            }),
                    )
                    .when(!self.minimized, |line| {
                        line.child(
                            div()
                                .truncate()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(status),
                        )
                    }),
            )
            .child(
                ghost_button(
                    "theme-inspect",
                    Some("mouse-pointer-2"),
                    Some(t("Inspect").into()),
                    24.,
                    theme,
                )
                .opacity(0.64)
                .cursor_default()
                .tip("Inspect is not available in the native app"),
            )
            .child(
                ghost_button(
                    "theme-minimize",
                    Some(if self.minimized {
                        "chevron-up"
                    } else {
                        "chevron-down"
                    }),
                    None,
                    24.,
                    theme,
                )
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, _, cx| {
                    this.minimized = !this.minimized;
                    this.picker = None;
                    cx.notify();
                })),
            )
            .child(
                ghost_button("theme-close", Some("x"), None, 24., theme)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
            )
            .into_any_element()
    }

    fn body(
        &mut self,
        target: Option<&Value>,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let name_focused = self.name.read(cx).focus_handle(cx).is_focused(window);
        // `grid-cols-[minmax(0,1fr)_minmax(0,2fr)]`.
        let row = |label: AnyElement, control: AnyElement| {
            div()
                .flex()
                .items_center()
                .gap_3()
                .child(div().flex_1().flex_basis(px(0.)).min_w_0().child(label))
                .child(
                    div()
                        .flex_basis(px(0.))
                        .flex_grow(2.)
                        .min_w_0()
                        .child(control),
                )
        };
        let title =
            |text: &'static str| div().text_sm().font_weight(FontWeight::MEDIUM).child(text);
        let appearance_button = |mode: Appearance, label: &'static str, cx: &mut Context<Self>| {
            let on = self.appearance == mode;
            let lock = self.lock_reason(mode, target);
            let locked = lock.is_some();
            div()
                .id(label)
                .flex()
                .items_center()
                .h(dp(24.))
                .px(dp(10.))
                .rounded(dp(6.))
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .text_color(if on {
                    theme.foreground
                } else {
                    theme.muted_foreground
                })
                .when(on, |toggle| {
                    toggle
                        .bg(crate::diff::header::segmented_active(theme))
                        .shadow(shadow_xs(theme))
                })
                .when(locked, |toggle| toggle.opacity(0.64))
                .child(label)
                .when_some(lock, Tipped::tip)
                .when(!locked, |toggle| {
                    toggle
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.appearance = mode;
                            this.picker = None;
                            this.preview(cx);
                            cx.notify();
                        }))
                })
        };
        let segments = div().flex().child(
            div()
                .flex()
                .gap(dp(2.))
                .p(dp(2.))
                .rounded(radius())
                .bg(theme.input.opacity(0.4))
                .child(appearance_button(Appearance::Light, t("Light"), cx))
                .child(appearance_button(Appearance::Dark, t("Dark"), cx)),
        );
        let advanced = self.advanced;
        let colors_header = row(
            div()
                .child(title(t("Colors")))
                .when(!advanced, |block| {
                    block.child(
                        div()
                            .text_xs()
                            .line_height(dp(16.))
                            .text_color(theme.muted_foreground)
                            .child(t("Two colors, rest derived")),
                    )
                })
                .into_any_element(),
            div()
                .flex()
                .items_center()
                .gap_3()
                .when(advanced, |line| {
                    line.child(
                        field(theme, None).flex_1().min_w_0().child(
                            div().flex_1().min_w_0().child(
                                Input::new(&self.filter)
                                    .appearance(false)
                                    .px_0()
                                    .h(dp(26.))
                                    .text_sm(),
                            ),
                        ),
                    )
                })
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap_2()
                        .ml_auto()
                        .child(title(t("Advanced")))
                        .child(switch("theme-advanced", advanced, false, theme).on_click(
                            cx.listener(move |this, _, _, cx| this.set_advanced(!advanced, cx)),
                        )),
                )
                .into_any_element(),
        )
        .items_start();
        let fields = self.color_fields(theme, window, cx);
        let css = self.css_section(theme, cx);
        div()
            .id("theme-editor-body")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .py_3()
                    .pl_3()
                    .pr(dp(6.))
                    .child(row(
                        title(t("Theme name")).into_any_element(),
                        field(theme, None)
                            .when(name_focused, |field| focus_ring(field, theme))
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(&self.name)
                                        .appearance(false)
                                        .px_0()
                                        .h(dp(26.))
                                        .text_sm(),
                                ),
                            )
                            .into_any_element(),
                    ))
                    .children(
                        self.error.clone().map(|error| {
                            div().text_sm().text_color(theme.destructive).child(error)
                        }),
                    )
                    .child(row(
                        title(t("Appearance")).into_any_element(),
                        segments.into_any_element(),
                    ))
                    .child(colors_header)
                    .child(fields)
                    .child(css),
            )
            .into_any_element()
    }

    fn footer(&self, target: Option<&Value>, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let named = !self.typed_name(cx).trim().is_empty();
        let (glyph, label) = match (&self.editing, target) {
            (Some(_), Some(target)) => {
                (None, tr!("Merge into “{label}”", label = label_of(target)))
            }
            (Some(_), None) => (None, t("Save changes").to_owned()),
            (None, Some(_)) => (
                Some("plus"),
                if self.appearance == Appearance::Dark {
                    t("Add dark palette")
                } else {
                    t("Add light palette")
                }
                .to_owned(),
            ),
            (None, None) => (Some("paintbrush"), t("Create theme").to_owned()),
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .justify_end()
            .gap_2()
            .border_t_1()
            .border_color(fade(theme.border, 0.7))
            .px_3()
            .py_2()
            .child(
                ghost_button("theme-cancel", None, Some(t("Cancel").into()), 28., theme)
                    .text_sm()
                    .px(dp(10.))
                    .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
            )
            .child(
                icon_button("theme-save", glyph, label, ButtonKind::Primary, theme)
                    .when(!named, |save| save.opacity(0.64).cursor_default())
                    .when(named, |save| {
                        save.on_click(cx.listener(|this, _, _, cx| this.save(cx)))
                    }),
            )
            .into_any_element()
    }

    #[cfg(automation)]
    pub fn automate(&mut self, rest: &str, window: &mut Window, cx: &mut Context<Self>) {
        let (verb, arg) = rest.split_once(' ').unwrap_or((rest, ""));
        let role = |name: &str| {
            GROUPS
                .iter()
                .flat_map(|(_, families)| families.iter())
                .find(|family| family.role == name)
                .map(|family| family.role)
        };
        match verb {
            "name" => {
                self.name
                    .update(cx, |input, cx| input.set_value(arg.to_owned(), window, cx));
                self.follow_merge(cx);
            }
            "color" => {
                if let Some((name, value)) = arg.split_once(' ')
                    && let Some(role) = role(name)
                {
                    self.update_color(role, value, cx);
                }
            }
            "advanced" => self.set_advanced(arg != "off", cx),
            "pick" => {
                if let Some(role) = role(arg) {
                    self.open_picker(role, window, cx);
                }
            }
            "css" => self.css_open = !self.css_open,
            "save" => self.save(cx),
            "close" => self.close(cx),
            _ => {}
        }
        cx.notify();
    }
}

fn opaque(value: &str) -> String {
    palette::to_hex(value).map_or_else(|| "#000000".into(), |hex| hex[..7].to_owned())
}

/// The guided palette when both of its colours are ones.
fn guided(appearance: Appearance, colors: &Colors) -> Option<Colors> {
    let (canvas, accent) = (
        palette::color(colors, "canvas"),
        palette::color(colors, "accent"),
    );
    (palette::is_color(canvas) && palette::is_color(accent))
        .then(|| palette::vivid(appearance, canvas, accent))
}

/// `getManagedEditorColors`: the guided palette, from the stock colour where one is no colour.
fn managed(appearance: Appearance, colors: &Colors) -> Colors {
    let standard = palette::standard(appearance);
    let pick = |role: &str| {
        let value = palette::color(colors, role);
        if palette::is_color(value) {
            value.to_owned()
        } else {
            palette::color(&standard, role).to_owned()
        }
    };
    palette::vivid(appearance, &pick("canvas"), &pick("accent"))
}

impl Render for ThemeEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let viewport = window.viewport_size();
        let (vw, vh) = (f32::from(viewport.width), f32::from(viewport.height));
        let size = self.size.map(|(w, h)| {
            (
                w.min(vw - MARGIN * 2.).max(MIN_WIDTH),
                h.min(vh - MARGIN * 2.).max(MIN_HEIGHT),
            )
        });
        let width = size.map_or(416_f32.min(vw - 32.), |size| size.0);
        // Only the header must stay in view vertically, so the panel can be parked low.
        let position = self.position.map(|(x, y)| {
            (
                x.clamp(MARGIN, (vw - width - MARGIN).max(MARGIN)),
                y.clamp(MARGIN, (vh - 48.).max(MARGIN)),
            )
        });
        let target = self.merge_target(cx);
        let minimized = self.minimized;
        let content = (!minimized).then(|| {
            [
                self.body(target.as_ref(), &theme, window, cx),
                self.footer(target.as_ref(), &theme, cx),
            ]
        });
        let measured = self.bounds.clone();
        let dragging = self.drag.is_some();
        let entity = cx.entity().downgrade();
        let border = if theme.is_dark() {
            gpui_kit::white().opacity(0.08)
        } else {
            theme.foreground.opacity(0.1)
        };
        div()
            .id("theme-editor")
            .absolute()
            .map(|panel| match position {
                Some((x, y)) => panel.left(px(x)).top(px(y)),
                None => panel.right_4().bottom_4(),
            })
            .w(px(width))
            .when(!minimized, |panel| match size {
                Some((_, height)) => panel.h(px(height)),
                None => panel.max_h(px(672_f32.min(vh - 96.))),
            })
            .flex()
            .flex_col()
            .rounded(radius_xl())
            .border_1()
            .border_color(border)
            // `dialog-glass`.
            .bg(theme.background)
            .shadow(vec![crate::ui::css_shadow(
                gpui_kit::black().opacity(0.65),
                24.,
                64.,
                -24.,
            )])
            .text_color(theme.foreground)
            .occlude()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key != "escape" {
                    return;
                }
                cx.stop_propagation();
                if this.picker.is_some() {
                    this.cancel_picker(cx);
                } else if this.filter.read(cx).focus_handle(cx).is_focused(window)
                    && !this.filter.read(cx).value().is_empty()
                {
                    this.filter
                        .update(cx, |filter, cx| filter.set_value("", window, cx));
                    cx.notify();
                } else {
                    this.close(cx);
                }
            }))
            .child(
                canvas(
                    move |bounds, _, _| measured.set(bounds),
                    move |_, (), window, _| {
                        if !dragging {
                            return;
                        }
                        let moved = entity.clone();
                        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                            if phase.capture() {
                                let _ = moved.update(cx, |this, cx| {
                                    if event.pressed_button == Some(MouseButton::Left) {
                                        this.follow_drag(event.position, window, cx);
                                    } else {
                                        this.drag = None;
                                        cx.notify();
                                    }
                                });
                            }
                        });
                        window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                            if phase.capture() {
                                let _ = entity.update(cx, |this, cx| {
                                    this.drag = None;
                                    cx.notify();
                                });
                            }
                        });
                    },
                )
                .absolute()
                .size_full(),
            )
            .child(self.header(&theme, cx))
            .children(content.into_iter().flatten())
            .when(!minimized, |panel| {
                panel.child(
                    div()
                        .absolute()
                        .bottom_0()
                        .right_0()
                        .size(dp(20.))
                        .cursor(CursorStyle::ResizeUpLeftDownRight)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, event: &MouseDownEvent, _, cx| {
                                let bounds = this.bounds.get();
                                this.position =
                                    Some((bounds.origin.x.into(), bounds.origin.y.into()));
                                this.drag = Some(Drag::Resize(
                                    event.position,
                                    bounds.size.width.into(),
                                    bounds.size.height.into(),
                                ));
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        )
                        .child(
                            canvas(|_, _, _| {}, {
                                let ink = theme.muted_foreground.opacity(0.7);
                                move |bounds, (), window, _| {
                                    // `M7 1 1 7M7 4.5 4.5 7` in a 10px box, 4px from the corner.
                                    let at = |x: f32, y: f32| {
                                        bounds.origin
                                            + gpui_kit::point(dp(6. + x * 1.25), dp(6. + y * 1.25))
                                    };
                                    for (from, to) in [((7., 1.), (1., 7.)), ((7., 4.5), (4.5, 7.))]
                                    {
                                        let mut line = gpui_kit::PathBuilder::stroke(px(1.5));
                                        line.move_to(at(from.0, from.1));
                                        line.line_to(at(to.0, to.1));
                                        if let Ok(line) = line.build() {
                                            window.paint_path(line, ink);
                                        }
                                    }
                                }
                            })
                            .size_full(),
                        ),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_rgb_is_three_whole_channels() {
        assert_eq!(rgb_to_hex("124, 58, 237").as_deref(), Some("#7c3aed"));
        assert_eq!(rgb_to_hex("rgb(1 2 3)").as_deref(), Some("#010203"));
        assert_eq!(rgb_to_hex("1, 2"), None);
        assert_eq!(rgb_to_hex("1, 2, 300"), None);
    }
}
