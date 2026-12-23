//! One terminal viewport (`ThreadTerminalDrawer.tsx` viewport + `terminal/ghostty/surface.ts`):
//! paints the grid, turns keys, mouse and wheel into PTY input, and owns selection and copy, the
//! find bar (`FindBar`), links in the output and the right-click menu.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use alacritty_terminal::index::{Point, Side};
use alacritty_terminal::selection::SelectionType;
use alacritty_terminal::term::TermMode;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext, Bounds, ClipboardItem, Context, DispatchPhase, Entity, EventEmitter,
    FocusHandle, Focusable, InteractiveElement, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Render, ScrollEvent,
    StatefulInteractiveElement, Styled, Subscription, Task, Window, canvas, deferred, div, px,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::connection::{AttachTarget, Connection, Handle, TerminalKey, Wake, lock};
use super::emulator::{GridSize, encode_key};
use super::links::{self, Kind};
use super::paint::{self, Metrics, PADDING, TerminalColors};
use super::text::{self, Match};
use crate::context_menu::{self, Item, KeyOutcome, MenuState};
use crate::i18n::t;
use crate::ui::{icon, theme};

/// The pane's shell ended; the drawer closes its tab.
pub struct PaneEnded;
/// The pane was clicked or focused; the drawer makes it the active terminal.
pub struct PaneActivated;
/// "Add to chat" on a selection (`TerminalContextSelection` without the label).
pub struct AddSelection {
    pub line_start: usize,
    pub line_end: usize,
    pub text: String,
}
/// A path link was clicked: the drawer opens it in the preferred editor.
pub struct OpenPath(pub String);

/// `TERMINAL_LINK_DRAG_THRESHOLD_PX`: a press that moves further starts a selection instead.
const LINK_DRAG_THRESHOLD: f32 = 4.;

/// Where the grid was last drawn, for mapping the pointer to cells.
#[derive(Clone, Copy)]
struct Layout {
    bounds: Bounds<Pixels>,
    metrics: Metrics,
    origin_y: Pixels,
}

/// The link under the pointer that can be opened.
#[derive(Clone, Debug, PartialEq)]
struct HoverLink {
    kind: Kind,
    /// The URL, or the path resolved against the terminal's folder (with its position).
    target: String,
    start: Point,
    end: Point,
}

struct Find {
    input: Entity<InputState>,
    matches: Vec<Match>,
    active: Option<usize>,
    _events: Subscription,
}

pub struct TerminalPane {
    pub key: TerminalKey,
    client: t3_client::Client,
    cwd: String,
    connection: Connection,
    focus: FocusHandle,
    layout: Rc<Cell<Option<Layout>>>,
    /// The left button is down and dragging a selection.
    selecting: Rc<Cell<bool>>,
    /// Sub-row wheel travel carried to the next event.
    scroll_remainder: f32,
    pub status: Option<String>,
    /// This app may only watch the terminal.
    pub read_only: bool,
    find: Option<Find>,
    menu: Option<MenuState>,
    hover: Option<HoverLink>,
    /// A press on a link: where it started, until it is released (opens) or dragged (selects).
    link_press: Option<(HoverLink, gpui_kit::Point<Pixels>, Point, Side)>,
    /// Whether each path exists on the server (`filesystem.getMetadata`); absent while asked.
    known_paths: HashMap<String, bool>,
    /// The pointer over the grid, to find the hovered link again after output or an answer.
    pointer: Option<gpui_kit::Point<Pixels>>,
    _wake: Task<()>,
}

impl EventEmitter<PaneEnded> for TerminalPane {}
impl EventEmitter<PaneActivated> for TerminalPane {}
impl EventEmitter<AddSelection> for TerminalPane {}
impl EventEmitter<OpenPath> for TerminalPane {}

impl Focusable for TerminalPane {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl TerminalPane {
    pub fn new(
        client: t3_client::Client,
        key: TerminalKey,
        launch: super::drawer::Launch,
        cx: &mut Context<Self>,
    ) -> Self {
        let (wake_tx, mut wake_rx) = mpsc::unbounded_channel();
        let cwd = launch.cwd.clone();
        // The first attach uses a nominal grid; the first paint resizes to the real fit.
        let connection = Connection::attach(
            client.clone(),
            key.clone(),
            AttachTarget {
                cwd: cwd.clone(),
                env: launch.env(),
                worktree_path: launch.worktree,
                size: GridSize { cols: 80, rows: 24 },
            },
            wake_tx,
        );
        let wake = cx.spawn(async move |this, cx| {
            while let Some(first) = wake_rx.recv().await {
                let mut events = vec![first];
                while let Ok(next) = wake_rx.try_recv() {
                    events.push(next);
                }
                let alive = this.update(cx, |this, cx| {
                    for event in events {
                        match event {
                            Wake::Repaint => {
                                this.connection.handle.clear_dirty();
                                // Output can move the text a hovered link was found in.
                                this.refresh_hover(cx);
                                cx.notify();
                            }
                            Wake::Status(status) => this.status = Some(status),
                            Wake::Ended => cx.emit(PaneEnded),
                        }
                    }
                });
                if alive.is_err() {
                    return;
                }
            }
        });
        Self {
            key,
            client,
            cwd,
            connection,
            focus: cx.focus_handle(),
            layout: Rc::new(Cell::new(None)),
            selecting: Rc::new(Cell::new(false)),
            scroll_remainder: 0.,
            status: None,
            read_only: false,
            find: None,
            menu: None,
            hover: None,
            link_press: None,
            known_paths: HashMap::new(),
            pointer: None,
            _wake: wake,
        }
    }

    fn handle(&self) -> &Handle {
        &self.connection.handle
    }

    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        window.focus(&self.focus, cx);
    }

    fn running(&self) -> bool {
        self.status
            .as_deref()
            .is_none_or(|status| status == "running")
    }

    pub fn send(&self, data: String) {
        if self.read_only || !self.running() {
            return;
        }
        let mut emulator = lock(&self.handle().emulator);
        emulator.scroll_to_bottom();
        drop(emulator);
        self.handle().write(data);
    }

    fn copy(&self, cx: &mut Context<Self>) -> bool {
        let text = lock(&self.handle().emulator).selection_text();
        match text {
            Some(text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                true
            }
            None => false,
        }
    }

    fn paste_text(&self, text: &str) {
        let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
        let bracketed = lock(&self.handle().emulator)
            .mode()
            .contains(TermMode::BRACKETED_PASTE);
        if bracketed {
            self.send(format!(
                "\x1b[200~{}\x1b[201~",
                normalized.replace("\x1b[201~", "")
            ));
        } else {
            self.send(normalized);
        }
    }

    fn paste(&self, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.paste_text(&text);
        }
    }

    fn find_focused(&self, window: &Window, cx: &App) -> bool {
        self.find
            .as_ref()
            .is_some_and(|find| find.input.read(cx).focus_handle(cx).is_focused(window))
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let m = keystroke.modifiers;
        if let Some(menu) = self.menu.as_mut() {
            match menu.key(keystroke.key.as_str()) {
                KeyOutcome::Ignored => {}
                KeyOutcome::Moved => {
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                KeyOutcome::Pick(id) => {
                    cx.stop_propagation();
                    self.run_menu(&id, window, cx);
                    return;
                }
                KeyOutcome::Dismiss => {
                    cx.stop_propagation();
                    self.menu = None;
                    cx.notify();
                    return;
                }
            }
        }
        // Keys typed into the find bar are the bar's.
        if self.find_focused(window, cx) {
            if keystroke.key == "escape" {
                cx.stop_propagation();
                self.close_find(window, cx);
            }
            return;
        }
        if m.platform || m.function {
            return;
        }
        let key = keystroke.key.as_str();
        // `isTerminalFindShortcut`: Ctrl+Shift+F (⌘F on macOS).
        if m.control && m.shift && !m.alt && key == "f" {
            cx.stop_propagation();
            self.open_find(window, cx);
            return;
        }
        let handled = match (m.control, m.shift, m.alt, key) {
            (true, true, false, "c") | (true, false, false, "insert") => {
                self.copy(cx);
                true
            }
            // Ctrl+C copies a selection (and clears it, so the next press interrupts).
            (true, false, false, "c") if lock(&self.handle().emulator).has_selection() => {
                self.copy(cx);
                lock(&self.handle().emulator).clear_selection();
                cx.notify();
                true
            }
            (true, true, false, "v") | (false, true, false, "insert") => {
                self.paste(cx);
                true
            }
            (true, true, false, "a") => {
                lock(&self.handle().emulator).select_all();
                cx.notify();
                true
            }
            (false, true, false, "pageup" | "pagedown") => {
                lock(&self.handle().emulator).scroll_page(key == "pageup");
                cx.notify();
                true
            }
            (true, true, false, "home") => {
                lock(&self.handle().emulator).scroll_to_top();
                cx.notify();
                true
            }
            (true, true, false, "end") => {
                lock(&self.handle().emulator).scroll_to_bottom();
                cx.notify();
                true
            }
            // Prompt word motions on the main screen (`ThreadTerminalDrawer.tsx`).
            (false, false, true, "left" | "right")
                if !lock(&self.handle().emulator)
                    .mode()
                    .contains(TermMode::ALT_SCREEN) =>
            {
                self.send(if key == "left" { "\x1bb" } else { "\x1bf" }.into());
                true
            }
            _ => {
                let app_cursor = lock(&self.handle().emulator)
                    .mode()
                    .contains(TermMode::APP_CURSOR);
                match encode_key(
                    key,
                    keystroke.key_char.as_deref(),
                    m.control,
                    m.alt,
                    m.shift,
                    app_cursor,
                ) {
                    Some(data) => {
                        self.send(data);
                        true
                    }
                    None => false,
                }
            }
        };
        if handled {
            cx.stop_propagation();
        }
    }

    // ---- Find -------------------------------------------------------------------------------

    /// Opens the find bar, or refocuses it (`openFind`).
    pub fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.is_none() {
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(t("Find in terminal"))
                    .context_menu(false)
            });
            let events = cx.subscribe_in(
                &input,
                window,
                |this, input, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => {
                        let query = input.read(cx).value().to_string();
                        this.change_find(&query, cx);
                    }
                    InputEvent::PressEnter { shift, .. } => {
                        let _ = window;
                        this.step_find(!*shift, cx);
                    }
                    _ => {}
                },
            );
            self.find = Some(Find {
                input,
                matches: Vec::new(),
                active: None,
                _events: events,
            });
        }
        if let Some(find) = &self.find {
            find.input.update(cx, |input, cx| input.focus(window, cx));
        }
        cx.notify();
    }

    /// `changeFindQuery`: the newest match first, nearest the prompt.
    fn change_find(&mut self, query: &str, cx: &mut Context<Self>) {
        let mut emulator = lock(&self.connection.handle.emulator);
        let matches = emulator.find(query);
        let active = matches.len().checked_sub(1);
        let had_active = self.find.as_ref().is_some_and(|find| find.active.is_some());
        match active {
            Some(index) => emulator.reveal(matches[index]),
            None if had_active => emulator.clear_selection(),
            None => {}
        }
        drop(emulator);
        if let Some(find) = self.find.as_mut() {
            find.matches = matches;
            find.active = active;
        }
        cx.notify();
    }

    /// `stepFind`: searches again (output may have moved matches) and moves from the current one.
    fn step_find(&mut self, forward: bool, cx: &mut Context<Self>) {
        let Some(find) = self.find.as_ref() else {
            return;
        };
        let query = find.input.read(cx).value().to_string();
        if query.is_empty() {
            return;
        }
        let current = find
            .active
            .and_then(|index| find.matches.get(index).copied());
        let mut emulator = lock(&self.connection.handle.emulator);
        let matches = emulator.find(&query);
        let at = current.and_then(|current| {
            matches.iter().position(|m| {
                m.line > current.line || (m.line == current.line && m.start >= current.start)
            })
        });
        let after = at.unwrap_or(matches.len()) as isize;
        let exact = at.is_some_and(|at| {
            current.is_some_and(|c| matches[at].line == c.line && matches[at].start == c.start)
        });
        let next = if forward {
            if exact { after + 1 } else { after }
        } else {
            after - 1
        };
        let active =
            (!matches.is_empty()).then(|| next.rem_euclid(matches.len() as isize) as usize);
        if let Some(index) = active {
            emulator.reveal(matches[index]);
        }
        drop(emulator);
        if let Some(find) = self.find.as_mut() {
            find.matches = matches;
            find.active = active;
        }
        cx.notify();
    }

    /// `closeFind`: a selected match would turn the next Ctrl+C into a copy.
    fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(find) = self.find.take()
            && find.active.is_some()
        {
            lock(&self.connection.handle.emulator).clear_selection();
        }
        self.focus(window, cx);
        cx.notify();
    }

    fn find_bar(&self, window: &Window, cx: &mut Context<Self>) -> Option<gpui_kit::AnyElement> {
        let find = self.find.as_ref()?;
        let theme = theme(cx).clone();
        let query = find.input.read(cx).value();
        let total = find.matches.len();
        let count = if query.is_empty() {
            String::new()
        } else {
            text::count_label(find.active, total)
        };
        let no_results = !query.is_empty() && total == 0;
        let nav_disabled = total == 0;
        let hover = theme.accent;
        // The focused input lifts the border to 18% of the contrast colour.
        let focused = find.input.read(cx).focus_handle(cx).is_focused(window);
        let contrast = if theme.is_dark() {
            gpui_kit::white()
        } else {
            gpui_kit::black()
        };
        let button = |id: &'static str, glyph: &'static str, disabled: bool| {
            div()
                .id(id)
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(px(24.))
                .rounded_full()
                .child(icon(glyph, px(16.), theme.muted_foreground))
                .when(disabled, |button| button.opacity(0.64))
                .when(!disabled, |button| {
                    button.cursor_pointer().hover(move |style| style.bg(hover))
                })
        };
        let width = self.layout.get().map_or(px(352.), |layout| {
            px(352.).min(layout.bounds.size.width - px(24.))
        });
        Some(
            deferred(
                div().absolute().top(px(8.)).right(px(8.)).w(width).child(
                    crate::ui::popup(&theme)
                        .id("terminal-find")
                        // `dropdown-glass` over the terminal: the surface at 18% + 82% × 80%.
                        // Its backdrop blur hides the text under it, so the mix is drawn flat.
                        .bg(theme.background.blend(theme.popover.opacity(0.836)))
                        .when(focused, |bar| bar.border_color(contrast.opacity(0.18)))
                        .rounded(px(16.))
                        .flex()
                        .items_center()
                        .h(px(36.))
                        .w_full()
                        .text_sm()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .pl(px(15.))
                                .pr(px(8.))
                                .child(Input::new(&find.input).appearance(false).px_0().h(px(26.))),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .gap(px(2.))
                                .pr_1()
                                .child(
                                    div()
                                        .min_w(px(40.))
                                        .text_center()
                                        .text_xs()
                                        .text_color(if no_results {
                                            theme.error_foreground
                                        } else {
                                            theme.muted_foreground
                                        })
                                        .child(count),
                                )
                                .child(button("find-previous", "chevron-up", nav_disabled).when(
                                    !nav_disabled,
                                    |b| {
                                        b.on_click(cx.listener(|this, _, _, cx| {
                                            this.step_find(false, cx);
                                        }))
                                    },
                                ))
                                .child(button("find-next", "chevron-down", nav_disabled).when(
                                    !nav_disabled,
                                    |b| {
                                        b.on_click(cx.listener(|this, _, _, cx| {
                                            this.step_find(true, cx);
                                        }))
                                    },
                                ))
                                .child(button("find-close", "x", false).on_click(cx.listener(
                                    |this, _, window, cx| {
                                        this.close_find(window, cx);
                                    },
                                ))),
                        ),
                ),
            )
            .with_priority(1)
            .into_any_element(),
        )
    }

    // ---- Context menu -----------------------------------------------------------------------

    /// `terminalContextMenuItems`.
    fn open_menu(&mut self, position: gpui_kit::Point<Pixels>, cx: &mut Context<Self>) {
        let selected = lock(&self.handle().emulator).has_selection();
        self.menu = Some(MenuState::new(
            vec![
                Item::new("add-to-chat", t("Add to chat")).disabled(!selected),
                Item::new("copy", t("Copy")).disabled(!selected),
                Item::new(
                    "paste",
                    crate::i18n::meaning(0xe210_444d_674a_40d1, "Paste"),
                )
                .disabled(!self.running()),
                Item::new(
                    "select-all",
                    crate::i18n::meaning(0xc84c_b9c7_47bf_311d, "Select all"),
                ),
                Item::new("scroll-to-bottom", t("Jump to latest")),
            ],
            position,
        ));
        cx.notify();
    }

    fn run_menu(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        match id {
            "add-to-chat" => {
                let mut emulator = lock(&self.handle().emulator);
                let lines = emulator.selection_lines();
                let text = emulator.selection_text();
                emulator.clear_selection();
                drop(emulator);
                if let (Some((line_start, line_end)), Some(text)) = (lines, text) {
                    cx.emit(AddSelection {
                        line_start,
                        line_end,
                        text,
                    });
                }
                return cx.notify();
            }
            "copy" => {
                self.copy(cx);
            }
            "paste" => self.paste(cx),
            "select-all" => lock(&self.handle().emulator).select_all(),
            "scroll-to-bottom" => lock(&self.handle().emulator).scroll_to_bottom(),
            _ => {}
        }
        self.focus(window, cx);
        cx.notify();
    }

    // ---- Pointer ----------------------------------------------------------------------------

    /// The viewport cell under `position`, clamped to the grid, and which half of it.
    fn cell_at(&self, position: gpui_kit::Point<Pixels>) -> Option<(Point, Side, usize, usize)> {
        let layout = self.layout.get()?;
        let emulator = lock(&self.handle().emulator);
        let size = emulator.size();
        let x = f32::from(position.x - layout.bounds.origin.x - PADDING);
        let y = f32::from(position.y - layout.bounds.origin.y - layout.origin_y);
        let cell_w = f32::from(layout.metrics.cell_width);
        let cell_h = f32::from(layout.metrics.cell_height);
        let col_f = (x / cell_w).max(0.);
        let col = (col_f as usize).min(size.cols.saturating_sub(1));
        let row = ((y / cell_h).max(0.) as usize).min(size.rows.saturating_sub(1));
        let side = if col_f.fract() < 0.5 {
            Side::Left
        } else {
            Side::Right
        };
        Some((emulator.point_at(col, row), side, col, row))
    }

    fn mouse_reporting(&self) -> bool {
        lock(&self.handle().emulator)
            .mode()
            .intersects(TermMode::MOUSE_MODE)
    }

    /// The openable link under `position`: URLs always, paths once the server confirms them.
    fn link_at(
        &mut self,
        position: gpui_kit::Point<Pixels>,
        cx: &mut Context<Self>,
    ) -> Option<HoverLink> {
        let layout = self.layout.get()?;
        let inside = position.x >= layout.bounds.origin.x + PADDING
            && position.y >= layout.bounds.origin.y + layout.origin_y;
        if !inside {
            return None;
        }
        let (point, _, _, row) = self.cell_at(position)?;
        let line = lock(&self.handle().emulator).logical_line(row);
        let index = line.cells.iter().position(|cell| *cell == point)?;
        let link = links::at(&line.text, index)?;
        let start = line.cells[link.range.start];
        let end = line.cells[link.range.end - 1];
        let target = match link.kind {
            Kind::Url => link.text.clone(),
            Kind::Path => {
                let target = links::resolve(&link.text, &self.cwd, None);
                let (path, _) = links::split_position(&target);
                match self.known_paths.get(path) {
                    Some(true) => target,
                    Some(false) => return None,
                    None => {
                        self.check_path(path.to_owned(), cx);
                        return None;
                    }
                }
            }
        };
        Some(HoverLink {
            kind: link.kind,
            target,
            start,
            end,
        })
    }

    /// Asks the server whether `path` exists; the hover refreshes when it answers.
    fn check_path(&mut self, path: String, cx: &mut Context<Self>) {
        // Missing until the server answers, so hovering again meanwhile asks nothing new.
        self.known_paths.insert(path.clone(), false);
        let client = self.client.clone();
        let asked = path.clone();
        let request = crate::bridge::spawn(async move {
            client
                .call::<Value>("filesystem.getMetadata", json!({"paths": [asked]}))
                .await
        });
        cx.spawn(async move |this, cx| {
            let exists = matches!(
                request.await,
                Some(Ok(value)) if value["entries"][0].is_object()
            );
            let _ = this.update(cx, |this, cx| {
                this.known_paths.insert(path, exists);
                if exists {
                    this.refresh_hover(cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// `refreshHoveredLink`: the link under the last pointer position, if it still holds one.
    fn refresh_hover(&mut self, cx: &mut Context<Self>) {
        if self.hover.is_none() && self.pointer.is_none() {
            return;
        }
        let hover = match self.pointer {
            Some(pointer) if !self.selecting.get() && !self.mouse_reporting() => {
                self.link_at(pointer, cx)
            }
            _ => None,
        };
        self.hover = hover;
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pointer = Some(event.position);
        if let Some((link, origin, point, side)) = self.link_press.clone() {
            let moved = (f32::from(event.position.x - origin.x))
                .hypot(f32::from(event.position.y - origin.y));
            if moved > LINK_DRAG_THRESHOLD {
                // A drag from a link selects, starting where it was pressed.
                let _ = link;
                self.link_press = None;
                self.hover = None;
                let mut emulator = lock(&self.handle().emulator);
                emulator.clear_selection();
                emulator.start_selection(SelectionType::Simple, point, side);
                drop(emulator);
                self.selecting.set(true);
                cx.notify();
            }
            return;
        }
        if self.selecting.get() || event.pressed_button.is_some() {
            return;
        }
        let hover = if self.mouse_reporting() && !event.modifiers.shift {
            None
        } else {
            self.link_at(event.position, cx)
        };
        if hover != self.hover {
            self.hover = hover;
            cx.notify();
        }
        let _ = window;
    }

    /// An SGR (or legacy) mouse report for button `code` at the cell under `position`.
    fn mouse_report(&self, code: u8, pressed: bool, position: gpui_kit::Point<Pixels>) {
        let Some((point, _, _, _)) = self.cell_at(position) else {
            return;
        };
        let emulator = lock(&self.handle().emulator);
        let row = (point.line.0 + emulator.display_offset() as i32).max(0) as usize + 1;
        let col = point.column.0 + 1;
        let sgr = emulator.mode().contains(TermMode::SGR_MOUSE);
        drop(emulator);
        let data = if sgr {
            format!(
                "\x1b[<{code};{col};{row}{}",
                if pressed { 'M' } else { 'm' }
            )
        } else {
            let button = if pressed { code } else { 3 };
            let encode = |v: usize| char::from((32 + v).min(255) as u8);
            format!(
                "\x1b[M{}{}{}",
                encode(usize::from(button)),
                encode(col),
                encode(row)
            )
        };
        self.handle().write(data);
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.menu.take().is_some() {
            cx.notify();
        }
        self.focus(window, cx);
        cx.emit(PaneActivated);
        match event.button {
            MouseButton::Left => {
                if self.mouse_reporting() && !event.modifiers.shift {
                    self.mouse_report(0, true, event.position);
                    return;
                }
                let Some((point, side, _, _)) = self.cell_at(event.position) else {
                    return;
                };
                if event.click_count == 1 && !event.modifiers.shift {
                    let link = self.link_at(event.position, cx);
                    if let Some(link) = link {
                        self.link_press = Some((link, event.position, point, side));
                        return;
                    }
                }
                let kind = match event.click_count {
                    2 => SelectionType::Semantic,
                    n if n >= 3 => SelectionType::Lines,
                    _ => SelectionType::Simple,
                };
                self.hover = None;
                let mut emulator = lock(&self.handle().emulator);
                if kind == SelectionType::Simple {
                    emulator.clear_selection();
                }
                emulator.start_selection(kind, point, side);
                drop(emulator);
                self.selecting.set(true);
                cx.notify();
            }
            // Middle click pastes the primary selection (Linux).
            MouseButton::Middle => {
                if let Some(text) = cx.read_from_primary().and_then(|item| item.text()) {
                    self.paste_text(&text);
                }
            }
            MouseButton::Right => {
                cx.stop_propagation();
                self.open_menu(event.position, cx);
            }
            _ => {}
        }
    }

    /// Opens what a released link press points at (`handleLinkActivate`).
    fn activate(&mut self, link: HoverLink, cx: &mut Context<Self>) {
        self.hover = None;
        match link.kind {
            Kind::Url => cx.open_url(&link.target),
            Kind::Path => cx.emit(OpenPath(link.target)),
        }
        cx.notify();
    }

    fn on_scroll(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(layout) = self.layout.get() else {
            return;
        };
        let cell_h = layout.metrics.cell_height;
        let delta = event.delta.pixel_delta(cell_h);
        self.scroll_remainder += f32::from(delta.y) / f32::from(cell_h);
        let lines = self.scroll_remainder.trunc() as i32;
        if lines == 0 {
            return;
        }
        self.scroll_remainder -= lines as f32;
        self.hover = None;
        let mode = lock(&self.handle().emulator).mode();
        if mode.intersects(TermMode::MOUSE_MODE) && !event.modifiers.shift {
            let code = if lines > 0 { 64 } else { 65 };
            for _ in 0..lines.unsigned_abs() {
                self.mouse_report(code, true, event.position);
            }
        } else if mode.contains(TermMode::ALT_SCREEN) && mode.contains(TermMode::ALTERNATE_SCROLL) {
            let key = if lines > 0 { "up" } else { "down" };
            let app = mode.contains(TermMode::APP_CURSOR);
            if let Some(data) = encode_key(key, None, false, false, false, app) {
                self.handle()
                    .write(data.repeat(lines.unsigned_abs() as usize));
            }
        } else {
            lock(&self.handle().emulator).scroll(lines);
            cx.notify();
        }
    }
}

/// Window-wide drag and release while selecting, so a drag can leave the pane.
fn register_drag(selecting: Rc<Cell<bool>>, entity: Entity<TerminalPane>, window: &mut Window) {
    {
        let moving = entity.clone();
        let selecting = selecting.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
            if phase != DispatchPhase::Bubble || !selecting.get() {
                return;
            }
            if event.pressed_button != Some(MouseButton::Left) {
                selecting.set(false);
                return;
            }
            moving.update(cx, |this, cx| {
                let Some(layout) = this.layout.get() else {
                    return;
                };
                // Past the top or bottom edge, the view scrolls with the drag.
                let top = layout.bounds.origin.y;
                let bottom = top + layout.bounds.size.height;
                let mut emulator = lock(&this.handle().emulator);
                if event.position.y < top {
                    emulator.scroll(1);
                } else if event.position.y > bottom {
                    emulator.scroll(-1);
                }
                drop(emulator);
                if let Some((point, side, _, _)) = this.cell_at(event.position) {
                    lock(&this.handle().emulator).update_selection(point, side);
                }
                cx.notify();
            });
        });
    }
    {
        window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
            if phase != DispatchPhase::Bubble {
                return;
            }
            if event.button == MouseButton::Left {
                if selecting.replace(false) {
                    entity.update(cx, |this, cx| {
                        // A click without a drag leaves no selection behind.
                        let text = lock(&this.handle().emulator).selection_text();
                        match text {
                            Some(text) => cx.write_to_primary(ClipboardItem::new_string(text)),
                            None => lock(&this.handle().emulator).clear_selection(),
                        }
                        cx.notify();
                    });
                } else {
                    entity.update(cx, |this, cx| {
                        if let Some((link, ..)) = this.link_press.take() {
                            this.activate(link, cx);
                        } else if this.mouse_reporting() && !event.modifiers.shift {
                            this.mouse_report(0, false, event.position);
                        }
                    });
                }
            }
        });
    }
}

impl Render for TerminalPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme_ref = theme(cx).clone();
        let colors = TerminalColors::new(&theme_ref);
        let background = colors.background;
        let handle = self.handle().clone();
        let layout = self.layout.clone();
        let focused = self.focus.is_focused(window);
        let entity = cx.entity();
        let selecting = self.selecting.clone();
        let link = self.hover.as_ref().map(|link| (link.start, link.end));
        let cursor = if self.hover.is_some() {
            gpui_kit::CursorStyle::PointingHand
        } else {
            gpui_kit::CursorStyle::IBeam
        };
        let menu = self.menu.as_ref().map(|menu| {
            let pick = entity.clone();
            let hover = entity.clone();
            let dismiss = entity.clone();
            context_menu::render(
                menu,
                &theme_ref,
                move |id, window, cx| pick.update(cx, |this, cx| this.run_menu(id, window, cx)),
                move |target, _, cx| {
                    hover.update(cx, |this, cx| {
                        if let Some(menu) = this.menu.as_mut()
                            && menu.hover(target)
                        {
                            cx.notify();
                        }
                    });
                },
                move |_, cx| {
                    dismiss.update(cx, |this, cx| {
                        this.menu = None;
                        cx.notify();
                    });
                },
            )
        });
        let find = self.find_bar(window, cx);
        div()
            .id(gpui_kit::ElementId::Name(
                format!("terminal-{}", self.key.terminal_id).into(),
            ))
            .key_context("Terminal")
            .track_focus(&self.focus)
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(background)
            .on_key_down(cx.listener(Self::on_key))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if !*hovered {
                    this.pointer = None;
                    if this.hover.take().is_some() {
                        cx.notify();
                    }
                }
            }))
            .on_scroll(cx.listener(Self::on_scroll))
            .child(
                div().id("terminal-grid").size_full().cursor(cursor).child(
                    canvas(
                        move |bounds, window, _| {
                            let metrics = paint::metrics(window);
                            let (cols, rows) = paint::fit(bounds, metrics);
                            handle.resize(GridSize { cols, rows });
                            (handle, metrics)
                        },
                        move |bounds, (handle, metrics), window, cx| {
                            let started = crate::frames::start();
                            let emulator = lock(&handle.emulator);
                            let anchor = emulator.history_len() > 0;
                            let origin_y =
                                paint::origin_y(bounds, emulator.size().rows, metrics, anchor);
                            layout.set(Some(Layout {
                                bounds,
                                metrics,
                                origin_y,
                            }));
                            paint::paint(
                                &emulator, bounds, metrics, &colors, focused, link, window, cx,
                            );
                            paint::paint_scrollbar(&emulator, bounds, theme(cx), window);
                            drop(emulator);
                            crate::frames::TERMINAL.record(started);
                            register_drag(selecting, entity, window);
                        },
                    )
                    .size_full(),
                ),
            )
            .children(find)
            .children(menu)
    }
}
