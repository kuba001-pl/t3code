//! The VT state of one terminal: `alacritty_terminal`'s grid and parser, fed the PTY output the
//! server streams. Replies the emulator generates (cursor reports, device attributes) are queued
//! for the caller to write back with `reply: true`, as the web's `terminal.write` does.

use std::sync::{Arc, Mutex, PoisonError};

use alacritty_terminal::Term;
use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::{Config, TermMode};
use alacritty_terminal::vte::ansi::Processor;

/// Lines of scrollback the emulator keeps.
const SCROLLBACK_LINES: usize = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridSize {
    pub cols: usize,
    pub rows: usize,
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

#[derive(Clone, Default)]
pub struct Listener {
    replies: Arc<Mutex<Vec<String>>>,
}

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        if let Event::PtyWrite(text) = event {
            self.replies
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(text);
        }
    }
}

pub struct Emulator {
    pub term: Term<Listener>,
    parser: Processor,
    listener: Listener,
    size: GridSize,
    /// Bumped by every change the view must repaint for.
    pub version: u64,
}

impl Emulator {
    pub fn new(size: GridSize) -> Self {
        let listener = Listener::default();
        Self {
            term: Term::new(config(), &size, listener.clone()),
            parser: Processor::new(),
            listener,
            size,
            version: 0,
        }
    }

    pub fn size(&self) -> GridSize {
        self.size
    }

    /// Feeds PTY output.
    pub fn advance(&mut self, data: &str) {
        if data.is_empty() {
            return;
        }
        self.parser.advance(&mut self.term, data.as_bytes());
        self.version += 1;
    }

    /// Clears everything and replays `history` (a snapshot).
    pub fn reset_and_write(&mut self, history: &str) {
        self.term = Term::new(config(), &self.size, self.listener.clone());
        self.parser = Processor::new();
        self.listener
            .replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.advance(history);
        // A replayed history's queries were answered by the viewer that saw them live.
        self.take_replies();
        self.version += 1;
    }

    pub fn take_replies(&mut self) -> Vec<String> {
        std::mem::take(
            &mut *self
                .listener
                .replies
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    pub fn resize(&mut self, size: GridSize) {
        if size == self.size || size.cols == 0 || size.rows == 0 {
            return;
        }
        self.size = size;
        self.term.resize(size);
        self.version += 1;
    }

    pub fn mode(&self) -> TermMode {
        *self.term.mode()
    }

    pub fn display_offset(&self) -> usize {
        self.term.grid().display_offset()
    }

    /// Lines of history above the screen.
    pub fn history_len(&self) -> usize {
        self.term.grid().history_size()
    }

    pub fn scroll(&mut self, lines: i32) {
        if lines != 0 {
            self.term.scroll_display(Scroll::Delta(lines));
            self.version += 1;
        }
    }

    pub fn scroll_to_bottom(&mut self) {
        if self.display_offset() != 0 {
            self.term.scroll_display(Scroll::Bottom);
            self.version += 1;
        }
    }

    pub fn scroll_to_top(&mut self) {
        self.term.scroll_display(Scroll::Top);
        self.version += 1;
    }

    pub fn scroll_page(&mut self, up: bool) {
        self.term
            .scroll_display(if up { Scroll::PageUp } else { Scroll::PageDown });
        self.version += 1;
    }

    /// The grid point under viewport cell (`col`, `row`).
    pub fn point_at(&self, col: usize, row: usize) -> Point {
        let line = row as i32 - self.display_offset() as i32;
        Point::new(
            Line(line),
            Column(col.min(self.size.cols.saturating_sub(1))),
        )
    }

    pub fn start_selection(&mut self, kind: SelectionType, point: Point, side: Side) {
        self.term.selection = Some(Selection::new(kind, point, side));
        self.version += 1;
    }

    pub fn update_selection(&mut self, point: Point, side: Side) {
        if let Some(selection) = self.term.selection.as_mut() {
            selection.update(point, side);
            self.version += 1;
        }
    }

    pub fn clear_selection(&mut self) {
        if self.term.selection.take().is_some() {
            self.version += 1;
        }
    }

    pub fn select_all(&mut self) {
        let top = Point::new(Line(-(self.history_len() as i32)), Column(0));
        let bottom = Point::new(
            Line(self.size.rows as i32 - 1),
            Column(self.size.cols.saturating_sub(1)),
        );
        let mut selection = Selection::new(SelectionType::Simple, top, Side::Left);
        selection.update(bottom, Side::Right);
        self.term.selection = Some(selection);
        self.version += 1;
    }

    pub fn selection_text(&self) -> Option<String> {
        self.term
            .selection_to_string()
            .filter(|text| !text.is_empty())
    }

    pub fn has_selection(&self) -> bool {
        self.term
            .selection
            .as_ref()
            .is_some_and(|selection| !selection.is_empty())
    }
}

fn config() -> Config {
    Config {
        scrolling_history: SCROLLBACK_LINES,
        ..Config::default()
    }
}

/// Encodes a key press the way an xterm-compatible terminal does, honoring the application
/// cursor-key mode. `None` when the key produces nothing for the PTY.
pub fn encode_key(
    key: &str,
    key_char: Option<&str>,
    ctrl: bool,
    alt: bool,
    shift: bool,
    app_cursor: bool,
) -> Option<String> {
    let modifier = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(ctrl);
    let csi = |final_byte: char, app: bool| -> String {
        if modifier > 1 {
            format!("\x1b[1;{modifier}{final_byte}")
        } else if app {
            format!("\x1bO{final_byte}")
        } else {
            format!("\x1b[{final_byte}")
        }
    };
    let tilde = |code: u8| -> String {
        if modifier > 1 {
            format!("\x1b[{code};{modifier}~")
        } else {
            format!("\x1b[{code}~")
        }
    };
    let esc = |text: &str| -> String {
        if alt {
            format!("\x1b{text}")
        } else {
            text.to_owned()
        }
    };
    let named = match key {
        "enter" => Some(esc("\r")),
        "backspace" => Some(esc(if ctrl { "\x08" } else { "\x7f" })),
        "tab" if shift => Some("\x1b[Z".to_owned()),
        "tab" => Some(esc("\t")),
        "escape" => Some(esc("\x1b")),
        "up" => Some(csi('A', app_cursor)),
        "down" => Some(csi('B', app_cursor)),
        "right" => Some(csi('C', app_cursor)),
        "left" => Some(csi('D', app_cursor)),
        "home" => Some(csi('H', app_cursor)),
        "end" => Some(csi('F', app_cursor)),
        "insert" => Some(tilde(2)),
        "delete" => Some(tilde(3)),
        "pageup" => Some(tilde(5)),
        "pagedown" => Some(tilde(6)),
        "f1" => Some(csi('P', true)),
        "f2" => Some(csi('Q', true)),
        "f3" => Some(csi('R', true)),
        "f4" => Some(csi('S', true)),
        "f5" => Some(tilde(15)),
        "f6" => Some(tilde(17)),
        "f7" => Some(tilde(18)),
        "f8" => Some(tilde(19)),
        "f9" => Some(tilde(20)),
        "f10" => Some(tilde(21)),
        "f11" => Some(tilde(23)),
        "f12" => Some(tilde(24)),
        _ => None,
    };
    if named.is_some() {
        return named;
    }
    if ctrl {
        let base = if key == "space" { " " } else { key };
        let mut chars = base.chars();
        if let (Some(ch), None) = (chars.next(), chars.next()) {
            let code = match ch.to_ascii_lowercase() {
                c @ 'a'..='z' => Some(c as u8 - b'a' + 1),
                ' ' | '@' | '2' => Some(0),
                '[' | '3' => Some(0x1b),
                '\\' | '4' => Some(0x1c),
                ']' | '5' => Some(0x1d),
                '^' | '6' => Some(0x1e),
                '_' | '-' | '7' => Some(0x1f),
                '?' | '8' => Some(0x7f),
                _ => None,
            };
            if let Some(code) = code {
                return Some(esc(&char::from(code).to_string()));
            }
        }
    }
    let text = key_char.filter(|text| !text.is_empty())?;
    Some(esc(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_encode_like_xterm() {
        assert_eq!(
            encode_key("c", Some("c"), true, false, false, false).as_deref(),
            Some("\x03")
        );
        assert_eq!(
            encode_key("up", None, false, false, false, false).as_deref(),
            Some("\x1b[A")
        );
        assert_eq!(
            encode_key("up", None, false, false, false, true).as_deref(),
            Some("\x1bOA")
        );
        assert_eq!(
            encode_key("left", None, true, false, false, false).as_deref(),
            Some("\x1b[1;5D")
        );
        assert_eq!(
            encode_key("b", Some("b"), false, true, false, false).as_deref(),
            Some("\x1bb")
        );
        assert_eq!(
            encode_key("delete", None, false, false, true, false).as_deref(),
            Some("\x1b[3;2~")
        );
        assert_eq!(
            encode_key("a", Some("A"), false, false, true, false).as_deref(),
            Some("A")
        );
        assert_eq!(encode_key("shift", None, false, false, true, false), None);
    }

    #[test]
    fn device_queries_are_answered() {
        let mut emulator = Emulator::new(GridSize { cols: 20, rows: 5 });
        emulator.advance("hi\x1b[6n");
        assert_eq!(emulator.take_replies(), vec!["\x1b[1;3R".to_owned()]);
        emulator.reset_and_write("x\x1b[6n");
        assert!(emulator.take_replies().is_empty());
    }

    #[test]
    fn scrollback_and_selection() {
        let mut emulator = Emulator::new(GridSize { cols: 10, rows: 3 });
        for n in 1..=20 {
            emulator.advance(&format!("{n}\r\n"));
        }
        assert!(emulator.history_len() > 0);
        emulator.scroll(5);
        assert_eq!(emulator.display_offset(), 5);
        let start = emulator.point_at(0, 0);
        emulator.start_selection(SelectionType::Lines, start, Side::Left);
        assert!(emulator.selection_text().is_some());
        emulator.scroll_to_bottom();
        assert_eq!(emulator.display_offset(), 0);
    }
}
