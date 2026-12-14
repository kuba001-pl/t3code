//! One terminal viewport (`ThreadTerminalDrawer.tsx` viewport + `terminal/ghostty/surface.ts`):
//! paints the grid, turns keys, mouse and wheel into PTY input, and owns selection and copy.

use std::cell::Cell;
use std::rc::Rc;

use alacritty_terminal::index::{Point, Side};
use alacritty_terminal::selection::SelectionType;
use alacritty_terminal::term::TermMode;
use gpui_kit::{
    App, Bounds, ClipboardItem, Context, DispatchPhase, EventEmitter, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, Pixels, Render, ScrollEvent, Styled, Task, Window, canvas, div,
};
use tokio::sync::mpsc;

use super::connection::{AttachTarget, Connection, Handle, TerminalKey, Wake, lock};
use super::emulator::{GridSize, encode_key};
use super::paint::{self, Metrics, PADDING, TerminalColors};
use crate::ui::theme;

/// The pane's shell ended; the drawer closes its tab.
pub struct PaneEnded;
/// The pane was clicked or focused; the drawer makes it the active terminal.
pub struct PaneActivated;

/// Where the grid was last drawn, for mapping the pointer to cells.
#[derive(Clone, Copy)]
struct Layout {
    bounds: Bounds<Pixels>,
    metrics: Metrics,
    origin_y: Pixels,
}

pub struct TerminalPane {
    pub key: TerminalKey,
    connection: Connection,
    focus: FocusHandle,
    layout: Rc<Cell<Option<Layout>>>,
    /// The left button is down and dragging a selection.
    selecting: Rc<Cell<bool>>,
    /// Sub-row wheel travel carried to the next event.
    scroll_remainder: f32,
    pub status: Option<String>,
    _wake: Task<()>,
}

impl EventEmitter<PaneEnded> for TerminalPane {}
impl EventEmitter<PaneActivated> for TerminalPane {}

impl Focusable for TerminalPane {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl TerminalPane {
    pub fn new(
        client: t3_client::Client,
        key: TerminalKey,
        cwd: String,
        worktree_path: Option<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (wake_tx, mut wake_rx) = mpsc::unbounded_channel();
        // The first attach uses a nominal grid; the first paint resizes to the real fit.
        let connection = Connection::attach(
            client,
            key.clone(),
            AttachTarget {
                cwd,
                worktree_path,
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
            connection,
            focus: cx.focus_handle(),
            layout: Rc::new(Cell::new(None)),
            selecting: Rc::new(Cell::new(false)),
            scroll_remainder: 0.,
            status: None,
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
        if !self.running() {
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

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let m = keystroke.modifiers;
        if m.platform || m.function {
            return;
        }
        let key = keystroke.key.as_str();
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
            let _ = window;
        }
    }

    /// The viewport cell under `position`, clamped to the grid, and which half of it.
    fn cell_at(&self, position: gpui_kit::Point<Pixels>) -> Option<(Point, Side)> {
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
        Some((emulator.point_at(col, row), side))
    }

    fn mouse_reporting(&self) -> bool {
        lock(&self.handle().emulator)
            .mode()
            .intersects(TermMode::MOUSE_MODE)
    }

    /// An SGR (or legacy) mouse report for button `code` at the cell under `position`.
    fn mouse_report(&self, code: u8, pressed: bool, position: gpui_kit::Point<Pixels>) {
        let Some((point, _)) = self.cell_at(position) else {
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
        self.focus(window, cx);
        cx.emit(PaneActivated);
        match event.button {
            MouseButton::Left => {
                if self.mouse_reporting() && !event.modifiers.shift {
                    self.mouse_report(0, true, event.position);
                    return;
                }
                let Some((point, side)) = self.cell_at(event.position) else {
                    return;
                };
                let kind = match event.click_count {
                    2 => SelectionType::Semantic,
                    n if n >= 3 => SelectionType::Lines,
                    _ => SelectionType::Simple,
                };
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
            _ => {}
        }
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
fn register_drag(
    selecting: Rc<Cell<bool>>,
    entity: gpui_kit::Entity<TerminalPane>,
    window: &mut Window,
) {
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
                if let Some((point, side)) = this.cell_at(event.position) {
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
                    entity.update(cx, |this, _| {
                        if this.mouse_reporting() && !event.modifiers.shift {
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
        let colors = TerminalColors::new(theme(cx));
        let background = colors.background;
        let handle = self.handle().clone();
        let layout = self.layout.clone();
        let focused = self.focus.is_focused(window);
        let entity = cx.entity();
        let selecting = self.selecting.clone();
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
            .cursor(gpui_kit::CursorStyle::IBeam)
            .on_key_down(cx.listener(Self::on_key))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::on_mouse_down))
            .on_scroll(cx.listener(Self::on_scroll))
            .child(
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
                        paint::paint(&emulator, bounds, metrics, &colors, focused, window, cx);
                        paint::paint_scrollbar(&emulator, bounds, theme(cx), window);
                        drop(emulator);
                        crate::frames::TERMINAL.record(started);
                        register_drag(selecting, entity, window);
                    },
                )
                .size_full(),
            )
    }
}
