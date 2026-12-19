//! Folds raw command output into a bounded terminal screen (port of
//! `packages/shared/src/terminalOutput.ts` and `commandOutput.ts`). Text is held as UTF-16 code
//! units so every length, cut and budget matches the JS module exactly.

use std::sync::{Arc, LazyLock};

use serde_json::Value;

use crate::terminal_output_width::{
    EMOJI_MODIFIER, EMOJI_MODIFIER_BASE, REGIONAL_INDICATOR, VARIATION_SELECTOR, WIDE, ZERO_WIDTH,
    contains,
};

/// Default command tail, in UTF-16 code units.
pub const TERMINAL_OUTPUT_TAIL_CHARS: usize = 64 * 1024;

const LIVE_LINES: usize = 64;
const MAX_PENDING_ESCAPE: usize = 64;
const MAX_LINE_RUNS: usize = 2_048;
const ESC: u16 = 0x1b;
const NEWLINE: u16 = b'\n' as u16;
const OPEN_BRACKET: u16 = b'[' as u16;
const LOWER_M: u16 = b'm' as u16;

/// Canonical SGR parameters; empty means default style.
type Pen = Arc<str>;

static EMPTY_PEN: LazyLock<Pen> = LazyLock::new(|| Arc::from(""));

#[derive(Clone, Debug)]
struct Run {
    pen: Pen,
    text: Vec<u16>,
}

#[derive(Clone, Debug, Default)]
struct Line {
    runs: Vec<Run>,
    /// UTF-16 units.
    len: usize,
    /// Terminal columns.
    width: usize,
}

impl Line {
    fn new(runs: Vec<Run>) -> Self {
        let len = runs.iter().map(|run| run.text.len()).sum();
        let width = runs.iter().map(|run| text_width(&run.text)).sum();
        Self { runs, len, width }
    }

    fn push_measured(&mut self, pen: &Pen, text: &[u16], width: usize) {
        self.len += text.len();
        self.width += width;
        push_run(&mut self.runs, pen, text);
    }
}

#[derive(Clone, Debug)]
struct Saved {
    row: usize,
    col: usize,
    pen: Option<Pen>,
}

/// A cheaply sliced, shared run of UTF-16 units (scrollback head).
#[derive(Clone, Debug)]
struct SharedText {
    buf: Arc<[u16]>,
    start: usize,
}

impl Default for SharedText {
    fn default() -> Self {
        Vec::new().into()
    }
}

impl From<Vec<u16>> for SharedText {
    fn from(text: Vec<u16>) -> Self {
        Self {
            buf: text.into(),
            start: 0,
        }
    }
}

impl SharedText {
    fn as_slice(&self) -> &[u16] {
        &self.buf[self.start..]
    }

    fn slice_from(&self, at: usize) -> Self {
        Self {
            buf: self.buf.clone(),
            start: self.start + at,
        }
    }
}

#[derive(Clone, Debug)]
struct Screen {
    /// Scrolled-out lines, each ending in newline, as head + tail. Only the tail grows.
    head: SharedText,
    tail: Arc<Vec<u16>>,
    /// Never empty.
    lines: Vec<Arc<Line>>,
    row: usize,
    col: usize,
    pen: Pen,
    saved: Option<Saved>,
}

impl Default for Screen {
    fn default() -> Self {
        Self {
            head: SharedText::default(),
            tail: Arc::default(),
            lines: vec![Arc::default()],
            row: 0,
            col: 0,
            pen: EMPTY_PEN.clone(),
            saved: None,
        }
    }
}

/// Server/client folds must agree: only the last `LIVE_LINES` are cursor-addressable, with no
/// wrapping. `Default` is the empty screen.
#[derive(Clone, Debug, Default)]
pub struct TerminalOutputScreenState {
    truncated: bool,
    /// An unfinished escape sequence or high surrogate awaiting the next chunk.
    pending: Vec<u16>,
    screen: Screen,
}

impl TerminalOutputScreenState {
    pub fn truncated(&self) -> bool {
        self.truncated
    }

    /// In-place `append_terminal_output_screen`; avoids copying scrollback shared with a clone.
    pub fn push(&mut self, chunk: &str, max_chars: usize) {
        let mut input = std::mem::take(&mut self.pending);
        input.extend(chunk.encode_utf16());
        if input.is_empty() {
            return;
        }
        let mut terminal = Terminal::new(std::mem::take(&mut self.screen), max_chars);
        let pending = terminal.feed(&input);
        let mut truncated = self.truncated;
        let mut window_chars: usize = terminal.lines.iter().map(|line| line.len).sum();
        while window_chars > max_chars && terminal.row > 0 {
            window_chars -= terminal.scroll_out();
        }
        // Lines below a cursor that moved up can't scroll out; they keep only their ends.
        if window_chars > max_chars {
            let mut budget = max_chars as isize;
            for row in 0..=terminal.row {
                budget -= terminal.lines[row].len as isize;
            }
            for row in terminal.row + 1..terminal.lines.len() {
                let length = terminal.lines[row].len;
                let keep = budget.min(length as isize).max(0) as usize;
                if keep < length {
                    truncated = true;
                    let mut line = Line::clone(&terminal.lines[row]);
                    let removed = trim_line_start(&mut line, length - keep);
                    terminal.lines[row] = Arc::new(line);
                    if let Some(saved) = terminal.saved.as_mut()
                        && saved.row == row
                    {
                        saved.col = saved.col.saturating_sub(removed);
                    }
                }
                budget -= terminal.lines[row].len as isize;
            }
        }
        if terminal.dropped {
            truncated = true;
        }
        if cut_settled(&mut terminal.head, &mut terminal.tail, max_chars) {
            truncated = true;
        }
        if !truncated {
            let mut total = terminal.head.as_slice().len() + terminal.tail.len();
            if terminal.lines.len() > 1 {
                total += terminal.lines.len() - 1;
            }
            for line in &terminal.lines {
                total += serialized_line_length(&line.runs);
                if total > max_chars {
                    truncated = true;
                    break;
                }
            }
        }
        self.truncated = truncated;
        self.pending = pending;
        self.screen = Screen {
            head: terminal.head,
            tail: terminal.tail,
            lines: terminal.lines,
            row: terminal.row,
            col: terminal.col,
            pen: terminal.pen,
            saved: terminal.saved,
        };
    }
}

fn code_point_at(text: &[u16], index: usize) -> (u32, usize) {
    let unit = text[index];
    if (0xD800..=0xDBFF).contains(&unit)
        && let Some(&low) = text.get(index + 1)
        && (0xDC00..=0xDFFF).contains(&low)
    {
        let code_point = 0x10000 + ((u32::from(unit) - 0xD800) << 10) + (u32::from(low) - 0xDC00);
        return (code_point, 2);
    }
    (u32::from(unit), 1)
}

/// Code points as JS `for...of` yields them (lone surrogates individually): `(code point, units)`.
fn code_points(text: &[u16]) -> impl Iterator<Item = (u32, usize)> + '_ {
    let mut index = 0;
    std::iter::from_fn(move || {
        (index < text.len()).then(|| {
            let (code_point, units) = code_point_at(text, index);
            index += units;
            (code_point, units)
        })
    })
}

fn is_ascii(text: &[u16]) -> bool {
    text.iter().all(|&unit| unit < 0x80)
}

fn index_of(text: &[u16], unit: u16, from: usize) -> Option<usize> {
    text.get(from..)?
        .iter()
        .position(|&candidate| candidate == unit)
        .map(|position| position + from)
}

fn js_slice(text: &[u16], start: usize, end: usize) -> &[u16] {
    let end = end.min(text.len());
    if start >= end { &[] } else { &text[start..end] }
}

fn spaces(count: usize) -> impl Iterator<Item = u16> {
    std::iter::repeat_n(b' ' as u16, count)
}

fn character_width(code_point: u32) -> usize {
    if contains(ZERO_WIDTH, code_point) {
        0
    } else if contains(WIDE, code_point) {
        2
    } else {
        1
    }
}

fn text_width(text: &[u16]) -> usize {
    if is_ascii(text) {
        return text.len();
    }
    code_points(text)
        .map(|(code_point, _)| character_width(code_point))
        .sum()
}

/// Walks code points backwards from `end`, skipping SGR sequences.
struct PreviousCharacters<'a> {
    text: &'a [u16],
    end: usize,
}

impl Iterator for PreviousCharacters<'_> {
    type Item = u32;

    fn next(&mut self) -> Option<u32> {
        let text = self.text;
        while self.end > 0 {
            if text[self.end - 1] == LOWER_M {
                let mut start = self.end - 1;
                while start > 0 && matches!(text[start - 1], 0x30..=0x3B) {
                    start -= 1;
                }
                if start >= 2 && text[start - 2] == ESC && text[start - 1] == OPEN_BRACKET {
                    self.end = start - 2;
                    continue;
                }
            }
            let pair = if self.end >= 2 {
                code_point_at(text, self.end - 2).0
            } else {
                0
            };
            if pair > 0xFFFF {
                self.end -= 2;
                return Some(pair);
            }
            self.end -= 1;
            return Some(u32::from(text[self.end]));
        }
        None
    }
}

fn previous_characters(text: &[u16], end: usize) -> PreviousCharacters<'_> {
    PreviousCharacters { text, end }
}

fn previous_run_characters(runs: &[Run], index: usize, end: usize) -> impl Iterator<Item = u32> {
    (0..=index).rev().flat_map(move |previous| {
        let text = &runs[previous].text;
        previous_characters(text, if previous == index { end } else { text.len() })
    })
}

fn is_detached_tail_start<I: Iterator<Item = u32>>(
    code_point: u32,
    preceding: impl Fn() -> I,
) -> bool {
    if contains(ZERO_WIDTH, code_point) || (0xDC00..=0xDFFF).contains(&code_point) {
        return true;
    }
    if contains(EMOJI_MODIFIER, code_point) {
        for character in preceding() {
            if !contains(VARIATION_SELECTOR, character) {
                return contains(EMOJI_MODIFIER_BASE, character);
            }
        }
        return false;
    }
    if contains(REGIONAL_INDICATOR, code_point) {
        let mut odd = false;
        for character in preceding() {
            if !contains(REGIONAL_INDICATOR, character) {
                break;
            }
            odd = !odd;
        }
        return odd;
    }
    false
}

fn push_run(runs: &mut Vec<Run>, pen: &Pen, text: &[u16]) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = runs.last_mut()
        && last.pen == *pen
    {
        last.text.extend_from_slice(text);
    } else {
        runs.push(Run {
            pen: pen.clone(),
            text: text.to_vec(),
        });
    }
}

fn slice_line(runs: &[Run], start: usize, end: usize, include_leading_marks: bool) -> Vec<Run> {
    let (start, end) = (start as i64, end as i64);
    let mut out = Vec::new();
    let mut col: i64 = 0;
    let mut base: i64 = 0;
    let mut base_end: i64 = 0;
    for run in runs {
        if is_ascii(&run.text) {
            let length = run.text.len() as i64;
            let run_end = col + length;
            if run_end > start && col < end {
                let from = (start - col).max(0) as usize;
                let to = length.min(end - col) as usize;
                push_run(&mut out, &run.pen, js_slice(&run.text, from, to));
            }
            base = run_end - 1;
            base_end = run_end;
            col = run_end;
            continue;
        }
        let mut text = Vec::new();
        let mut index = 0;
        for (code_point, units) in code_points(&run.text) {
            let character = &run.text[index..index + units];
            index += units;
            let width = character_width(code_point) as i64;
            if width > 0 {
                base = col;
                base_end = col + width;
            }
            if width == 0 {
                let keep = if base_end == 0 {
                    include_leading_marks
                } else {
                    base >= start && base < end && base_end <= end
                };
                if keep {
                    text.extend_from_slice(character);
                }
            } else if col < end && col + width > start {
                // Overwriting either half of a wide glyph clears that glyph's other cell.
                if col >= start && col + width <= end {
                    text.extend_from_slice(character);
                } else {
                    text.extend(spaces((end.min(col + width) - start.max(col)) as usize));
                }
            }
            col += width;
        }
        push_run(&mut out, &run.pen, &text);
    }
    out
}

/// Drops at least `count` leading units, then any detached marks; returns the removed columns.
fn trim_line_start(line: &mut Line, count: usize) -> usize {
    let mut removed_width = 0;
    let mut removed_units = 0;
    let mut dropped = 0;
    let mut remaining = count;
    while dropped < line.runs.len() {
        let text = &line.runs[dropped].text;
        let mut cut = remaining.min(text.len());
        // A retained tail must start at a complete character, with no detached marks.
        while cut < text.len() {
            let (code_point, units) = code_point_at(text, cut);
            if !is_detached_tail_start(code_point, || {
                previous_run_characters(&line.runs, dropped, cut)
            }) {
                break;
            }
            cut += units;
        }
        let length = text.len();
        removed_width += text_width(&text[..cut]);
        removed_units += cut;
        remaining = remaining.saturating_sub(cut);
        if cut < length {
            line.runs[dropped].text.drain(..cut);
            break;
        }
        dropped += 1;
    }
    line.runs.drain(..dropped);
    line.len -= removed_units;
    line.width -= removed_width;
    removed_width
}

fn write_line(line: &Line, col: usize, text: &[u16], pen: &Pen) -> Line {
    let length = line.width;
    let width = text_width(text);
    if col == length {
        let mut next = line.clone();
        next.push_measured(pen, text, width);
        return next;
    }
    let mut runs = Vec::new();
    for run in slice_line(&line.runs, 0, col.min(length), true) {
        push_run(&mut runs, &run.pen, &run.text);
    }
    if col > length {
        push_run(
            &mut runs,
            &EMPTY_PEN,
            &spaces(col - length).collect::<Vec<_>>(),
        );
    }
    push_run(&mut runs, pen, text);
    for run in slice_line(&line.runs, col + width, length, false) {
        push_run(&mut runs, &run.pen, &run.text);
    }
    Line::new(runs)
}

/// Erase in line: 0 cursor to end, 1 start to cursor, 2 whole line.
fn erase_line(line: &Line, col: usize, mode: f64) -> Line {
    let length = line.width;
    if mode == 0.0 {
        return Line::new(slice_line(&line.runs, 0, col, col > 0));
    }
    if mode == 1.0 {
        let mut runs = Vec::new();
        let blank: Vec<u16> = spaces((col + 1).min(length)).collect();
        push_run(&mut runs, &EMPTY_PEN, &blank);
        for run in slice_line(&line.runs, col + 1, length, false) {
            push_run(&mut runs, &run.pen, &run.text);
        }
        return Line::new(runs);
    }
    if mode == 2.0 {
        Line::default()
    } else {
        line.clone()
    }
}

fn push_sgr(out: &mut Vec<u16>, pen: &str) {
    out.extend("\u{1b}[0".encode_utf16());
    if !pen.is_empty() {
        out.push(b';' as u16);
        out.extend(pen.encode_utf16());
    }
    out.push(LOWER_M);
}

fn sgr_length(pen: &str) -> usize {
    if pen.is_empty() { 4 } else { 5 + pen.len() }
}

fn serialize_line_into(out: &mut Vec<u16>, runs: &[Run]) {
    let mut current: &str = "";
    for run in runs {
        if *run.pen != *current {
            push_sgr(out, &run.pen);
            current = &run.pen;
        }
        out.extend_from_slice(&run.text);
    }
    if !current.is_empty() {
        push_sgr(out, "");
    }
}

fn serialize_lines_into(out: &mut Vec<u16>, lines: &[Arc<Line>]) {
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            out.push(NEWLINE);
        }
        serialize_line_into(out, &line.runs);
    }
}

fn serialized_line_length(runs: &[Run]) -> usize {
    let mut length = 0;
    let mut current: &str = "";
    for run in runs {
        if *run.pen != *current {
            length += sgr_length(&run.pen);
            current = &run.pen;
        }
        length += run.text.len();
    }
    if !current.is_empty() {
        length += sgr_length("");
    }
    length
}

#[derive(Default)]
struct Attributes {
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    inverse: bool,
    fg: String,
    bg: String,
}

/// `Number(text)` for the digit-only strings CSI parameters are validated to.
fn js_number(text: &str) -> f64 {
    if text.is_empty() {
        0.0
    } else {
        text.parse().unwrap_or(f64::NAN)
    }
}

fn js_number_string(value: f64) -> String {
    if value.is_nan() {
        "NaN".to_owned()
    } else {
        format!("{}", value as i64)
    }
}

fn js_to_int32(value: f64) -> i32 {
    if !value.is_finite() {
        return 0;
    }
    let wrapped = value.trunc().rem_euclid(4_294_967_296.0);
    (if wrapped >= 2_147_483_648.0 {
        wrapped - 4_294_967_296.0
    } else {
        wrapped
    }) as i32
}

fn parse_pen(pen: &str) -> Attributes {
    let mut attributes = Attributes::default();
    if !pen.is_empty() {
        let params: Vec<f64> = pen.split(';').map(js_number).collect();
        apply_sgr(&mut attributes, &params);
    }
    attributes
}

fn format_pen(attributes: &Attributes) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for (on, code) in [
        (attributes.bold, "1"),
        (attributes.dim, "2"),
        (attributes.italic, "3"),
        (attributes.underline, "4"),
        (attributes.inverse, "7"),
        (attributes.strike, "9"),
    ] {
        if on {
            parts.push(code);
        }
    }
    if !attributes.fg.is_empty() {
        parts.push(&attributes.fg);
    }
    if !attributes.bg.is_empty() {
        parts.push(&attributes.bg);
    }
    parts.join(";")
}

/// Reads 5;n or 2;r;g;b colors; returns the code and next index.
fn extended_color(code: f64, params: &[f64], index: usize) -> (Option<String>, usize) {
    let code = js_number_string(code);
    match params.get(index + 1) {
        Some(&mode) if mode == 5.0 => match params.get(index + 2) {
            Some(&value) if !(value > 255.0) => (
                Some(format!("{code};5;{}", js_number_string(value))),
                index + 3,
            ),
            _ => (None, index + 3),
        },
        Some(&mode) if mode == 2.0 => {
            let channels = (
                params.get(index + 2),
                params.get(index + 3),
                params.get(index + 4),
            );
            let (Some(&r), Some(&g), Some(&b)) = channels else {
                return (None, index + 5);
            };
            let [r, g, b] = [r, g, b].map(|channel| js_to_int32(channel) & 255);
            (Some(format!("{code};2;{r};{g};{b}")), index + 5)
        }
        _ => (None, index + 2),
    }
}

fn apply_sgr(attributes: &mut Attributes, params: &[f64]) {
    let params = if params.is_empty() {
        &[0.0][..]
    } else {
        params
    };
    let mut index = 0;
    while index < params.len() {
        let code = params[index];
        if code == 0.0 || code.is_nan() {
            *attributes = Attributes::default();
        } else if code == 1.0 {
            attributes.bold = true;
        } else if code == 2.0 {
            attributes.dim = true;
        } else if code == 3.0 {
            attributes.italic = true;
        } else if code == 4.0 {
            attributes.underline = true;
        } else if code == 7.0 {
            attributes.inverse = true;
        } else if code == 9.0 {
            attributes.strike = true;
        } else if code == 22.0 {
            attributes.bold = false;
            attributes.dim = false;
        } else if code == 23.0 {
            attributes.italic = false;
        } else if code == 24.0 {
            attributes.underline = false;
        } else if code == 27.0 {
            attributes.inverse = false;
        } else if code == 29.0 {
            attributes.strike = false;
        } else if (30.0..=37.0).contains(&code) || (90.0..=97.0).contains(&code) {
            attributes.fg = js_number_string(code);
        } else if (40.0..=47.0).contains(&code) || (100.0..=107.0).contains(&code) {
            attributes.bg = js_number_string(code);
        } else if code == 39.0 {
            attributes.fg.clear();
        } else if code == 49.0 {
            attributes.bg.clear();
        } else if code == 38.0 || code == 48.0 || code == 58.0 {
            // 58 (underline colour) is consumed but not kept: nothing renders it.
            let (color, next) = extended_color(code, params, index);
            if let Some(color) = color {
                if code == 38.0 {
                    attributes.fg = color;
                } else if code == 48.0 {
                    attributes.bg = color;
                }
            }
            index = next;
            continue;
        }
        index += 1;
    }
}

fn is_color_introducer(code: f64) -> bool {
    code == 38.0 || code == 48.0 || code == 58.0
}

// Colon color sub-parameters carry an optional color-space id absent from the semicolon form.
fn csi_params(params: &str) -> Vec<f64> {
    enum Expect {
        Code,
        Mode,
        Values(u8),
    }
    let mut numbers = Vec::new();
    // After a semicolon-form 38/48/58 the next part is its mode, then that many colour values.
    let mut expect = Expect::Code;
    for part in params.split(';') {
        let mut sub: Vec<f64> = part.split(':').map(js_number).collect();
        let head = sub[0];
        match expect {
            Expect::Values(count) => {
                numbers.push(head);
                expect = if count > 1 {
                    Expect::Values(count - 1)
                } else {
                    Expect::Code
                };
                continue;
            }
            Expect::Mode => {
                expect = Expect::Code;
                if sub.len() == 1 {
                    numbers.push(head);
                    if head == 5.0 {
                        expect = Expect::Values(1);
                    } else if head == 2.0 {
                        expect = Expect::Values(3);
                    }
                    continue;
                }
                // xterm also takes the mode's fields after colons (`38;2:255:0:0`).
                if head == 2.0 && sub.len() >= 5 {
                    sub.remove(1);
                }
                let take = if head == 5.0 {
                    2
                } else if head == 2.0 {
                    4
                } else {
                    1
                };
                numbers.extend_from_slice(&sub[..take.min(sub.len())]);
                continue;
            }
            Expect::Code => {}
        }
        if sub.len() == 1 {
            numbers.push(head);
            if is_color_introducer(head) {
                expect = Expect::Mode;
            }
            continue;
        }
        if !is_color_introducer(head) {
            // Other sub-parameters pick a style variant (`4:3`); `4:0` turns underline off.
            numbers.push(if head == 4.0 && sub[1] == 0.0 {
                24.0
            } else {
                head
            });
            continue;
        }
        if sub[1] == 2.0 && sub.len() >= 6 {
            sub.remove(2);
        }
        // The group is one parameter; indexed colour has no colour-space id.
        let take = if sub[1] == 5.0 {
            3
        } else if sub[1] == 2.0 {
            5
        } else {
            2
        };
        numbers.extend_from_slice(&sub[..take.min(sub.len())]);
    }
    numbers
}

fn is_string_introducer(unit: Option<&u16>) -> bool {
    matches!(unit, Some(&unit) if matches!(u8::try_from(unit), Ok(b']' | b'P' | b'X' | b'_' | b'^')))
}

/// Length of a complete escape sequence whose introducer follows `index`, or -1 if unfinished.
fn escape_length(input: &[u16], index: isize, next: Option<u16>) -> isize {
    let len = input.len() as isize;
    let at = |cursor: isize| input[cursor as usize];
    let Some(next) = next else {
        return -1;
    };
    // A second ESC restarts the sequence.
    if next == ESC {
        return 1;
    }
    if next == OPEN_BRACKET {
        let mut cursor = index + 2;
        while cursor < len {
            let code = at(cursor);
            // Like xterm.js, a new ESC cancels an unfinished CSI so the next sequence parses intact.
            if code == ESC {
                return cursor - index;
            }
            if code == 0x18 || code == 0x1a || (0x40..=0x7e).contains(&code) {
                return cursor - index + 1;
            }
            // Like xterm.js, a non-ASCII code point aborts the CSI and is consumed, whole.
            if code >= 0x80 {
                if (0xD800..=0xDBFF).contains(&code) {
                    if cursor + 1 >= len {
                        return -1;
                    }
                    if (0xDC00..=0xDFFF).contains(&at(cursor + 1)) {
                        return cursor - index + 2;
                    }
                }
                return cursor - index + 1;
            }
            cursor += 1;
        }
        return -1;
    }
    if is_string_introducer(Some(&next)) {
        // ST (and BEL for OSC) ends string sequences; newlines too, so stray introducers can't hide output.
        let mut cursor = index + 2;
        while cursor < len {
            let unit = at(cursor);
            if next == u16::from(b']') && unit == 0x07 {
                return cursor - index + 1;
            }
            if matches!(unit, 0x18 | 0x1a | 0x9c) {
                return cursor - index + 1;
            }
            if unit == NEWLINE {
                return cursor - index;
            }
            // Like xterm.js, an ESC that does not start ST ends the string and begins the next sequence.
            if unit == ESC {
                if cursor + 1 >= len {
                    return -1;
                }
                return if at(cursor + 1) == u16::from(b'\\') {
                    cursor - index + 2
                } else {
                    cursor - index
                };
            }
            cursor += 1;
        }
        return -1;
    }
    // ECMA-35: intermediate bytes (0x20-0x2F) precede one final byte; NUL padding is skipped.
    let mut cursor = index + 1;
    while cursor < len {
        let code = at(cursor);
        if code != 0x00 && !(0x20..=0x2f).contains(&code) {
            break;
        }
        cursor += 1;
    }
    if cursor >= len {
        return -1;
    }
    // After intermediates, a control or ESC is not a final byte; end before it so it still runs.
    let last = at(cursor);
    if cursor > index + 1 && !(0x30..=0x7e).contains(&last) {
        return cursor - index;
    }
    if (0xD800..=0xDBFF).contains(&last) {
        if cursor + 1 >= len {
            return -1;
        }
        if (0xDC00..=0xDFFF).contains(&at(cursor + 1)) {
            return cursor - index + 2;
        }
    }
    cursor - index + 1
}

enum TailCut {
    Keep,
    /// Keep `parts[part][at..]` and every later part.
    From {
        part: usize,
        at: usize,
    },
    Text(Vec<u16>),
}

/// The active style at `index` of `text` and where a cut there may safely start.
fn style_at(text: &[u16], index: usize) -> (usize, &[u16]) {
    let search_end = index.saturating_sub(1).min(text.len().saturating_sub(1));
    let line_start = text
        .get(..=search_end)
        .and_then(|head| head.iter().rposition(|&unit| unit == NEWLINE))
        .map_or(0, |position| position + 1);
    let mut prefix: &[u16] = &[];
    let mut cursor = line_start;
    while cursor < index {
        let Some(found) = (cursor..text.len().saturating_sub(1))
            .find(|&at| text[at] == ESC && text[at + 1] == OPEN_BRACKET)
        else {
            break;
        };
        if found >= index {
            break;
        }
        let Some(end) = index_of(text, LOWER_M, found) else {
            break;
        };
        if end >= index {
            return (end + 1, &text[found..=end]);
        }
        prefix = &text[found..=end];
        cursor = end + 1;
    }
    (index, if is_reset(prefix) { &[] } else { prefix })
}

fn is_reset(sequence: &[u16]) -> bool {
    sequence == [ESC, OPEN_BRACKET, b'0' as u16, LOWER_M]
}

/// Keeps the last `max_chars`, preferring to start on a fresh line. Only called over budget.
fn terminal_output_tail(text: &[u16], max_chars: usize) -> Vec<u16> {
    if text.len() <= max_chars {
        return text.to_vec();
    }
    let start = text.len() - max_chars;
    if text[start - 1] == NEWLINE {
        return text[start..].to_vec();
    }
    // Drop the partial first line unless that would discard most of the tail.
    if let Some(newline) = index_of(text, NEWLINE, start)
        && ((newline - start) as f64) < max_chars as f64 / 4.0
    {
        return text[newline + 1..].to_vec();
    }
    // Cutting inside a line: never split an escape, keep the colour in force, and skip detached
    // marks and modifiers, and lone low surrogates.
    let (mut start, mut prefix) = style_at(text, start);
    while start < text.len() {
        if text[start] == ESC && text.get(start + 1) == Some(&OPEN_BRACKET) {
            let Some(end) = index_of(text, LOWER_M, start + 2) else {
                break;
            };
            let sequence = &text[start..=end];
            prefix = if is_reset(sequence) { &[] } else { sequence };
            start = end + 1;
            continue;
        }
        let (code_point, units) = code_point_at(text, start);
        if !is_detached_tail_start(code_point, || previous_characters(text, start)) {
            break;
        }
        start += units;
    }
    if start < text.len() {
        [prefix, &text[start..]].concat()
    } else {
        Vec::new()
    }
}

/// `terminal_output_tail` of the parts' concatenation, cutting inside one part when it can.
fn terminal_output_tail_parts(parts: &[&[u16]], max_chars: usize) -> TailCut {
    let total: usize = parts.iter().map(|part| part.len()).sum();
    if total <= max_chars {
        return TailCut::Keep;
    }
    let start = total - max_chars;
    let mut previous_ended_with_newline = false;
    let mut offset = 0;
    for (index, part) in parts.iter().enumerate() {
        if offset + part.len() > start {
            let local_start = start as isize - offset as isize;
            if local_start >= 0 {
                let local_start = local_start as usize;
                let fresh = if local_start == 0 {
                    previous_ended_with_newline
                } else {
                    part[local_start - 1] == NEWLINE
                };
                if fresh {
                    return TailCut::From {
                        part: index,
                        at: local_start,
                    };
                }
            }
            if let Some(newline) = index_of(part, NEWLINE, local_start.max(0) as usize) {
                if (offset + newline - start) as f64 >= max_chars as f64 / 4.0 {
                    break;
                }
                return TailCut::From {
                    part: index,
                    at: newline + 1,
                };
            }
        }
        if !part.is_empty() {
            previous_ended_with_newline = part.last() == Some(&NEWLINE);
        }
        offset += part.len();
    }
    TailCut::Text(terminal_output_tail(&parts.concat(), max_chars))
}

/// Cuts scrollback to `max_chars`; returns whether anything was dropped.
fn cut_settled(head: &mut SharedText, tail: &mut Arc<Vec<u16>>, max_chars: usize) -> bool {
    match terminal_output_tail_parts(&[head.as_slice(), tail.as_slice()], max_chars) {
        TailCut::Keep => false,
        TailCut::From { part: 0, at } => {
            *head = head.slice_from(at);
            true
        }
        TailCut::From { at, .. } => {
            *head = tail[at..].to_vec().into();
            *tail = Arc::default();
            true
        }
        TailCut::Text(text) => {
            *head = text.into();
            *tail = Arc::default();
            true
        }
    }
}

struct Terminal {
    head: SharedText,
    tail: Arc<Vec<u16>>,
    lines: Vec<Arc<Line>>,
    row: usize,
    col: usize,
    pen: Pen,
    saved: Option<Saved>,
    /// Output was discarded on purpose (scrollback cleared or window over budget).
    dropped: bool,
    max_chars: usize,
}

impl Terminal {
    fn new(screen: Screen, max_chars: usize) -> Self {
        Self {
            head: screen.head,
            tail: screen.tail,
            lines: screen.lines,
            row: screen.row,
            col: screen.col,
            pen: screen.pen,
            saved: screen.saved,
            dropped: false,
            max_chars,
        }
    }

    fn write(&mut self, text: &[u16]) {
        let width = text_width(text);
        let line = Arc::make_mut(&mut self.lines[self.row]);
        if self.col == line.width {
            line.push_measured(&self.pen, text, width);
        } else {
            *line = write_line(line, self.col, text, &self.pen);
        }
        self.col += width;
        if line.runs.len() > MAX_LINE_RUNS {
            // Flatten old runs so later trimming stays cheap.
            let keep = line.runs.len() - MAX_LINE_RUNS / 8;
            let plain: Vec<u16> = line.runs[..keep]
                .iter()
                .flat_map(|run| run.text.iter().copied())
                .collect();
            let mut runs = Vec::with_capacity(line.runs.len() - keep + 1);
            runs.push(Run {
                pen: EMPTY_PEN.clone(),
                text: plain,
            });
            runs.extend(line.runs.drain(keep..));
            line.runs = runs;
        }
        // The output budget is UTF-16 units; cursor positions are terminal columns.
        let current = line.len;
        if current > self.max_chars {
            let removed = trim_line_start(line, current - self.max_chars);
            self.dropped = true;
            self.col = self.col.saturating_sub(removed);
            if let Some(saved) = self.saved.as_mut()
                && saved.row == self.row
            {
                saved.col = saved.col.saturating_sub(removed);
            }
        }
    }

    fn newline(&mut self) {
        self.row += 1;
        self.col = 0;
        if self.row == self.lines.len() {
            self.lines.push(Arc::default());
        }
        while self.lines.len() > LIVE_LINES {
            self.scroll_out();
        }
    }

    fn scroll_out(&mut self) -> usize {
        let line = self.lines.remove(0);
        self.settle(&line);
        self.row = self.row.saturating_sub(1);
        if let Some(saved) = self.saved.as_mut() {
            saved.row = saved.row.saturating_sub(1);
        }
        line.len
    }

    fn settle(&mut self, line: &Line) {
        let tail = Arc::make_mut(&mut self.tail);
        serialize_line_into(tail, &line.runs);
        tail.push(NEWLINE);
        if self.head.as_slice().len() + self.tail.len() > 2 * self.max_chars {
            cut_settled(&mut self.head, &mut self.tail, self.max_chars);
            self.dropped = true;
        }
    }

    fn move_to(&mut self, row: f64, col: f64) {
        self.row = row.min((self.lines.len() - 1) as f64).max(0.0) as usize;
        // A huge column (ESC[999999999C) would otherwise pad a line past any string limit.
        self.col = col.min((2 * TERMINAL_OUTPUT_TAIL_CHARS) as f64).max(0.0) as usize;
    }

    fn csi(&mut self, params: &[u16], final_byte: u16) {
        if !params
            .iter()
            .all(|&unit| matches!(unit, 0x30..=0x3A | 0x3B))
        {
            return;
        }
        let params = String::from_utf16_lossy(params);
        let Ok(final_byte) = u8::try_from(final_byte) else {
            return;
        };
        if final_byte != b'm' && params.contains(':') {
            return;
        }
        let numbers = if params.is_empty() {
            Vec::new()
        } else {
            csi_params(&params)
        };
        if final_byte == b'm' {
            let mut attributes = parse_pen(&self.pen);
            apply_sgr(&mut attributes, &numbers);
            self.pen = Arc::from(format_pen(&attributes));
            return;
        }
        let or_one = |value: Option<&f64>| match value {
            Some(&value) if value != 0.0 && !value.is_nan() => value,
            _ => 1.0,
        };
        let count = or_one(numbers.first()).max(1.0);
        let (row, col) = (self.row as f64, self.col as f64);
        match final_byte {
            b'A' => self.move_to(row - count, col),
            b'B' => self.move_to(row + count, col),
            b'C' => self.move_to(row, col + count),
            b'D' => self.move_to(row, col - count),
            b'E' => self.move_to(row + count, 0.0),
            b'F' => self.move_to(row - count, 0.0),
            b'G' => self.move_to(row, count - 1.0),
            // Rows count from the top of the window: there is no fixed screen height.
            b'H' | b'f' => self.move_to(count - 1.0, or_one(numbers.get(1)).max(1.0) - 1.0),
            b'K' => {
                let mode = numbers.first().copied().unwrap_or(0.0);
                self.lines[self.row] = Arc::new(erase_line(&self.lines[self.row], self.col, mode));
            }
            b'J' => {
                let mode = numbers.first().copied().unwrap_or(0.0);
                if mode == 0.0 {
                    self.lines[self.row] =
                        Arc::new(erase_line(&self.lines[self.row], self.col, 0.0));
                    self.lines.truncate(self.row + 1);
                } else if mode == 1.0 {
                    for row in 0..self.row {
                        self.lines[row] = Arc::default();
                    }
                    self.lines[self.row] =
                        Arc::new(erase_line(&self.lines[self.row], self.col, 1.0));
                } else if mode == 3.0 {
                    if !self.head.as_slice().is_empty() || !self.tail.is_empty() {
                        self.dropped = true;
                    }
                    self.head = SharedText::default();
                    self.tail = Arc::default();
                } else if mode == 2.0 {
                    self.lines = vec![Arc::default()];
                    self.row = 0;
                    self.col = 0;
                }
            }
            b's' => {
                self.saved = Some(Saved {
                    row: self.row,
                    col: self.col,
                    pen: None,
                });
            }
            b'u' => {
                if let Some(saved) = &self.saved {
                    let (row, col) = (saved.row as f64, saved.col as f64);
                    self.move_to(row, col);
                }
            }
            _ => {}
        }
    }

    fn escape(&mut self, sequence: &[u16]) {
        let second = sequence.get(1).and_then(|&unit| u8::try_from(unit).ok());
        if second == Some(b'[') {
            let final_byte = sequence[sequence.len() - 1];
            self.csi(js_slice(sequence, 2, sequence.len() - 1), final_byte);
        } else if sequence.len() == 2 {
            match second {
                Some(b'7') => {
                    self.saved = Some(Saved {
                        row: self.row,
                        col: self.col,
                        pen: Some(self.pen.clone()),
                    });
                }
                Some(b'8') => {
                    if let Some(saved) = self.saved.clone() {
                        self.move_to(saved.row as f64, saved.col as f64);
                        if let Some(pen) = saved.pen {
                            self.pen = pen;
                        }
                    }
                }
                Some(b'M') => self.move_to(self.row as f64 - 1.0, self.col as f64),
                _ => {}
            }
        }
    }

    fn control(&mut self, code: Option<u16>) -> bool {
        match code {
            Some(0x0a..=0x0c) => self.newline(),
            Some(0x0d) => self.col = 0,
            Some(0x08) => self.col = self.col.saturating_sub(1),
            // BEL and NUL padding have no screen effect.
            Some(code) => return code == 0x07 || code == 0x00,
            None => return false,
        }
        true
    }

    fn flush(&mut self, input: &[u16], printable: usize, end: usize) {
        if end > printable {
            self.write(&input[printable..end]);
        }
    }

    /// Applies `input`; returns the unfinished escape left at its end.
    fn feed(&mut self, input: &[u16]) -> Vec<u16> {
        let len = input.len();
        let mut printable = 0;
        let mut index = 0;
        while index < len {
            let code = input[index];
            if code == 0x09 || (code >= 0x20 && code != 0x7f && !(0x80..=0x9f).contains(&code)) {
                index += 1;
                continue;
            }
            self.flush(input, printable, index);
            printable = index + 1;
            // C1 DCS, SOS, CSI, OSC, PM and APC, each equal to ESC followed by its code minus 0x40.
            let c1 = matches!(code, 0x90 | 0x98 | 0x9b | 0x9d | 0x9e | 0x9f).then(|| code - 0x40);
            if code != ESC && c1.is_none() {
                self.control(Some(code));
                index += 1;
                continue;
            }
            let mut start = if c1.is_none() { index + 1 } else { index };
            while c1.is_none() && self.control(input.get(start).copied()) {
                start += 1;
            }
            let length = escape_length(
                input,
                start as isize - 1,
                c1.or_else(|| input.get(start).copied()),
            );
            let end = (length != -1).then(|| (start as isize - 1 + length) as usize);
            let rest_start = if c1.is_none() { start } else { start + 1 };
            let mut sequence = vec![ESC];
            sequence.extend(c1);
            sequence.extend_from_slice(js_slice(input, rest_start, end.unwrap_or(len)));
            if sequence.get(1) == Some(&OPEN_BRACKET) {
                // Apply controls now and leave them out of the CSI, including any pending fragment.
                sequence.retain(|&unit| {
                    if matches!(unit, 0x00 | 0x07 | 0x08 | 0x0a..=0x0d) {
                        self.control(Some(unit));
                        false
                    } else {
                        true
                    }
                });
            } else if !is_string_introducer(sequence.get(1)) {
                // Drop NUL padding before the pending limit so split padding cannot expose the final byte.
                sequence.retain(|&unit| unit != 0);
            }
            let Some(end) = end else {
                if sequence.len() <= MAX_PENDING_ESCAPE {
                    return sequence;
                }
                // Keep the introducer and possible ST prefix so long payloads stay hidden until termination.
                if is_string_introducer(sequence.get(1)) {
                    let mut kept = sequence[..2].to_vec();
                    if sequence.last() == Some(&ESC) {
                        kept.push(ESC);
                    }
                    return kept;
                }
                return Vec::new();
            };
            self.escape(&sequence);
            index = end;
            printable = end;
        }
        if let Some(&last) = input.last()
            && (0xD800..=0xDBFF).contains(&last)
        {
            self.flush(input, printable, len - 1);
            return vec![last];
        }
        self.flush(input, printable, len);
        Vec::new()
    }
}

/// Feeds `chunk` into a copy of `state`, keeping at most `max_chars` UTF-16 units of output.
pub fn append_terminal_output_screen(
    state: &TerminalOutputScreenState,
    chunk: &str,
    max_chars: usize,
) -> TerminalOutputScreenState {
    let mut next = state.clone();
    next.push(chunk, max_chars);
    next
}

fn utf16_to_string(text: &[u16]) -> String {
    // Folding never splits a surrogate pair of valid input, so this is lossless in practice.
    String::from_utf16_lossy(text)
}

/// The visible output (scrollback tail plus live window) and whether anything was cut.
pub fn format_terminal_output(
    state: &TerminalOutputScreenState,
    max_chars: usize,
) -> (String, bool) {
    let screen = &state.screen;
    let mut window = Vec::new();
    serialize_lines_into(&mut window, &screen.lines);
    let head = screen.head.as_slice();
    let parts: Vec<&[u16]> = if screen.tail.is_empty() {
        vec![head, &window]
    } else {
        vec![head, &screen.tail, &window]
    };
    let cut = terminal_output_tail_parts(&parts, max_chars);
    let text = match &cut {
        TailCut::Keep => parts.concat(),
        TailCut::From { part, at } => {
            let mut text = parts[*part][*at..].to_vec();
            for rest in &parts[part + 1..] {
                text.extend_from_slice(rest);
            }
            text
        }
        TailCut::Text(text) => text.clone(),
    };
    (
        utf16_to_string(&text),
        state.truncated || !matches!(cut, TailCut::Keep),
    )
}

/// Rebuilds state from empty, including cursor/style/pending escapes, so later raw chunks fold
/// identically.
pub fn terminal_output_resume_text(state: &TerminalOutputScreenState) -> String {
    let screen = &state.screen;
    let last_row = screen.lines.len() - 1;
    // A full live window can hide retained scrollback from the display tail until the next redraw.
    let mut replay = [screen.head.as_slice(), &screen.tail].concat();
    if !replay.is_empty() && last_row < LIVE_LINES - 1 {
        // Scroll the history out with blank rows, then clear them before replaying the live window.
        replay.extend(std::iter::repeat_n(NEWLINE, LIVE_LINES - 1));
        replay.extend("\u{1b}[2J".encode_utf16());
    }
    serialize_lines_into(&mut replay, &screen.lines);
    let up = |row: usize| last_row as isize - row as isize;
    let go_to = |row: usize, col: usize| {
        let up = up(row);
        let vertical = if up > 0 {
            format!("\u{1b}[{up}A")
        } else {
            String::new()
        };
        format!("{vertical}\u{1b}[{}G", col + 1)
    };
    let mut suffix = String::new();
    let mut pen = "";
    if let Some(saved) = &screen.saved {
        let save = if saved.pen.is_none() {
            "\u{1b}[s"
        } else {
            "\u{1b}7"
        };
        if let Some(saved_pen) = saved.pen.as_deref()
            && !saved_pen.is_empty()
        {
            suffix.push_str(&utf16_to_string(&sgr_units(saved_pen)));
            pen = saved_pen;
        }
        if saved.row > last_row {
            let extra = saved.row - last_row;
            suffix.push_str(&"\n".repeat(extra));
            suffix.push_str(&format!(
                "\u{1b}[{}G{save}\u{1b}[{extra}A\u{1b}[{}G\u{1b}[J",
                saved.col + 1,
                screen.lines[last_row].width + 2
            ));
        } else {
            suffix.push_str(&go_to(saved.row, saved.col));
            suffix.push_str(save);
            if up(saved.row) > 0 {
                suffix.push_str(&format!("\u{1b}[{}B", up(saved.row)));
            }
        }
    }
    if screen.saved.is_some()
        || screen.row < last_row
        || screen.col != screen.lines[screen.row].width
    {
        suffix.push_str(&go_to(screen.row, screen.col));
    }
    if *screen.pen != *pen {
        suffix.push_str(&utf16_to_string(&sgr_units(&screen.pen)));
    }
    let mut out = utf16_to_string(&replay);
    out.push_str(&suffix);
    out.push_str(&utf16_to_string(&state.pending));
    out
}

fn sgr_units(pen: &str) -> Vec<u16> {
    let mut out = Vec::new();
    push_sgr(&mut out, pen);
    out
}

/// Folds `text` from an empty screen: `(text, truncated)`.
pub fn normalize_terminal_output(text: &str, max_chars: usize) -> (String, bool) {
    if text.is_empty() {
        return (String::new(), false);
    }
    let state =
        append_terminal_output_screen(&TerminalOutputScreenState::default(), text, max_chars);
    format_terminal_output(&state, max_chars)
}

// Only nightlies 20261003.2610 to 20261004.2644 stored raw Claude Bash envelopes; rows carry no
// build stamp, so start time is the only discriminator. 2026-10-08T00:00:00Z in epoch millis.
const CLAUDE_RAW_BASH_RESULT_CUTOFF_MS: i64 = 1_791_417_600_000;

fn stores_raw_claude_bash_result(item: &Value) -> bool {
    if item
        .pointer("/nativeItemRef/driver")
        .and_then(Value::as_str)
        != Some("claudeAgent")
    {
        return false;
    }
    let at = item
        .get("startedAt")
        .filter(|value| !value.is_null())
        .or_else(|| item.get("updatedAt"));
    at.and_then(Value::as_str)
        .and_then(crate::time::parse_iso)
        .is_some_and(|ms| ms < CLAUDE_RAW_BASH_RESULT_CUTOFF_MS)
}

/// JS `String.prototype.trim` whitespace (WhiteSpace and LineTerminator).
fn is_js_whitespace(character: char) -> bool {
    matches!(
        character,
        '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// The output a `command_execution` turn item shows: the stored bytes, except early Claude rows'
/// raw Bash envelopes.
pub fn command_item_output(item: &Value) -> Option<String> {
    let output = item.get("output")?.as_str()?;
    if !stores_raw_claude_bash_result(item)
        || !output
            .trim_start_matches(is_js_whitespace)
            .starts_with("{\"stdout\"")
    {
        return Some(output.to_owned());
    }
    let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(output) else {
        return Some(output.to_owned());
    };
    let (Some(stdout), Some(stderr), Some(_)) = (
        parsed.get("stdout").and_then(Value::as_str),
        parsed.get("stderr").and_then(Value::as_str),
        parsed.get("interrupted").and_then(Value::as_bool),
    ) else {
        return Some(output.to_owned());
    };
    let out = if stdout.trim_matches(is_js_whitespace).is_empty() {
        ""
    } else {
        stdout
    };
    let err = if stderr.trim_matches(is_js_whitespace).is_empty() {
        ""
    } else {
        stderr
    };
    Some(
        if !out.is_empty() && !err.is_empty() && !out.ends_with('\n') {
            format!("{out}\n{err}")
        } else {
            format!("{out}{err}")
        },
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// `appendTerminalOutput`: the formatted truncation is carried into the next append.
    #[derive(Clone, Default)]
    struct Output {
        state: TerminalOutputScreenState,
        text: String,
    }

    fn append(output: &Output, chunk: &str, max_chars: usize) -> Output {
        if output.state.pending.is_empty() && chunk.is_empty() {
            return output.clone();
        }
        let mut state = append_terminal_output_screen(&output.state, chunk, max_chars);
        let (text, truncated) = format_terminal_output(&state, max_chars);
        state.truncated = truncated;
        Output { state, text }
    }

    fn feed_max(chunks: &[&str], max_chars: usize) -> Output {
        chunks.iter().fold(Output::default(), |output, chunk| {
            append(&output, chunk, max_chars)
        })
    }

    fn feed(chunks: &[&str]) -> Output {
        feed_max(chunks, TERMINAL_OUTPUT_TAIL_CHARS)
    }

    fn plain_text(text: &str) -> String {
        let mut out = String::new();
        let mut rest = text;
        while let Some(at) = rest.find("\u{1b}[") {
            out.push_str(&rest[..at]);
            let after = &rest[at + 2..];
            let end = after.find('m').expect("sgr end");
            rest = &after[end + 1..];
        }
        out.push_str(rest);
        out
    }

    fn utf16_len(text: &str) -> usize {
        text.encode_utf16().count()
    }

    fn split_at_unit(text: &str, cut: usize) -> (String, String) {
        let units: Vec<u16> = text.encode_utf16().collect();
        (
            String::from_utf16(&units[..cut]).expect("cut on a boundary"),
            String::from_utf16(&units[cut..]).expect("cut on a boundary"),
        )
    }

    #[test]
    fn uses_terminal_columns_for_a_saved_redraw() {
        assert_eq!(plain_text(&feed(&["12345\r进度"]).text), "进度5");
    }

    #[test]
    fn keeps_only_the_latest_frame_of_a_carriage_return_progress_bar() {
        assert_eq!(
            feed(&["[1/3]", "\r[2/3]", "\r[3/3] done\nnext"]).text,
            "[3/3] done\nnext"
        );
    }

    #[test]
    fn redraws_several_lines_in_place_when_the_cursor_moves_up() {
        let frames = [
            "layer a: 10%\nlayer b: 10%\n",
            "\u{1b}[2A\u{1b}[2Klayer a: 60%\n\u{1b}[2Klayer b: 40%\n",
            "\u{1b}[2A\u{1b}[2Klayer a: done\n\u{1b}[2Klayer b: done\n",
        ];
        assert_eq!(feed(&frames).text, "layer a: done\nlayer b: done\n");
    }

    #[test]
    fn treats_crlf_as_one_newline_even_when_split_across_chunks() {
        let output = feed(&["one\r", "\ntwo\r\n"]);
        assert_eq!(output.text, "one\ntwo\n");
        assert!(output.state.pending.is_empty());
    }

    #[test]
    fn moves_to_the_next_line_on_vertical_tab_and_form_feed_also_inside_a_csi() {
        assert_eq!(feed(&["one\u{0b}two\u{0c}three"]).text, "one\ntwo\nthree");
        assert_eq!(
            feed(&["a\u{1b}[3\u{0c}1mb"]).text,
            "a\n\u{1b}[0;31mb\u{1b}[0m"
        );
    }

    #[test]
    fn holds_an_escape_sequence_split_across_chunks_until_it_finishes() {
        assert_eq!(feed(&["red: \u{1b}[3"]).text, "red: ");
        assert_eq!(
            feed(&["red: \u{1b}[3", "1mR\u{1b}[0m"]).text,
            "red: \u{1b}[0;31mR\u{1b}[0m"
        );
        assert_eq!(
            feed(&["\u{1b}[38:2::12:", "34:56mR"]).text,
            "\u{1b}[0;38;2;12;34;56mR\u{1b}[0m"
        );
    }

    #[test]
    fn keeps_a_bounded_tail_that_starts_on_a_fresh_line() {
        let lines = (0..2_000)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let output = feed_max(&[&lines], 1_000);
        assert!(output.state.truncated());
        assert!(utf16_len(&output.text) <= 1_000);
        assert!(output.text.starts_with("line "));
        assert!(output.text.ends_with("line 1999"));
        // A newline a quarter of the budget past the cut is too far to start on.
        assert_eq!(feed_max(&["abcdefgh\nij\nklmnop"], 8).text, "klmnop");
        assert_eq!(feed_max(&["abcdefgh\nijk\nlmnop"], 8).text, "jk\nlmnop");
    }

    #[test]
    fn stays_bounded_across_many_appends_of_huge_output() {
        let mut output = Output::default();
        let lines = "y\n".repeat(200);
        for _ in 0..5_000 {
            output = append(&output, &lines, 4_096);
        }
        assert!(utf16_len(&output.text) <= 4_096);
        assert!(output.state.truncated());
        let dots = ".".repeat(100);
        for _ in 0..1_000 {
            output = append(&output, &dots, 4_096);
        }
        let plain = plain_text(&output.text);
        assert!(utf16_len(&plain) <= 4_096);
        assert!(plain.ends_with('.'));
    }

    #[test]
    fn hides_a_long_string_sequence_payload_however_it_is_split() {
        let payload = "t".repeat(100);
        assert_eq!(feed(&[&format!("a\u{1b}]0;{payload}\u{07}b")]).text, "ab");
        assert_eq!(feed(&["a\u{1b}]0;", &payload, "\u{07}b"]).text, "ab");
        let short = format!("a\u{1b}]0;{}", "t".repeat(80));
        assert_eq!(feed(&[&short, "\u{1b}", "\\b"]).text, "ab");
    }

    #[test]
    fn drops_an_escape_sequence_that_never_terminates_and_resumes_after_it() {
        let junk = "x".repeat(200);
        assert_eq!(feed(&["ok\u{1b}]", &junk, "\nafter"]).text, "ok\nafter");
        assert_eq!(
            feed(&["ok\u{1b}]0;title\u{1b}", "\u{1b}[31mred"]).text,
            "ok\u{1b}[0;31mred\u{1b}[0m"
        );
        for input in ["a\u{1b}[1;\u{1b}[32mb\u{1b}[0m", "a\u{1b}[\u{1b}[32mb"] {
            let expected = "a\u{1b}[0;32mb\u{1b}[0m";
            assert_eq!(
                normalize_terminal_output(input, TERMINAL_OUTPUT_TAIL_CHARS).0,
                expected
            );
            for cut in 1..utf16_len(input) {
                let (first, second) = split_at_unit(input, cut);
                assert_eq!(feed(&[&first, &second]).text, expected, "cut {cut}");
            }
        }
    }

    #[test]
    fn drops_escape_sequences_with_intermediate_bytes_without_printing_their_final_byte() {
        for sequence in ["#8", "#6", "%G", " F", "-A", ".A", "(%5", "(B"] {
            let input = format!("a\u{1b}{sequence}b");
            assert_eq!(feed(&[&input]).text, "ab");
            for cut in 1..utf16_len(&input) {
                let (first, second) = split_at_unit(&input, cut);
                assert_eq!(feed(&[&first, &second]).text, "ab", "{input:?} cut {cut}");
            }
        }
        let red = feed(&["a\u{1b}[31mb"]).text;
        for (interrupted, expected) in [
            ("a\u{1b}#\u{1b}[31mb", red.as_str()),
            ("a\u{1b}#\n8b", "a\n8b"),
        ] {
            for cut in 0..utf16_len(interrupted) {
                let (first, second) = split_at_unit(interrupted, cut);
                assert_eq!(feed(&[&first, &second]).text, expected, "cut {cut}");
            }
        }
    }

    #[test]
    fn gives_the_same_result_however_the_output_is_split_into_chunks() {
        let input = concat!(
            "abcdef\rX\u{1b}[31mred\u{1b}[0m\nnext line\r\u{1b}[2Kdone\n",
            "\u{1b}[1;31mbold red\u{1b}[mplain\u{1b}[38:2::12:34:56mrgb\u{1b}[0m\n",
            "\u{1b}[1;31mbold red again\u{1b}[mplain again\u{1b}[38:2::12:34:56mrgb again\u{1b}[0m",
        );
        for max_chars in [3, 1_024] {
            let whole = feed_max(&[input], max_chars).text;
            for cut in 1..utf16_len(input) {
                let (first, second) = split_at_unit(input, cut);
                assert_eq!(
                    feed_max(&[&first, &second], max_chars).text,
                    whole,
                    "max {max_chars} cut {cut}"
                );
            }
        }
        assert_eq!(
            feed_max(&["abcdef", "\rX"], 3).text,
            feed_max(&["abcdef\rX"], 3).text
        );
        assert_eq!(feed(&["a\r\u{301}", "a"]).text, "\u{301}a");
    }

    #[test]
    fn resume_text_lets_a_viewer_apply_later_chunks_exactly_as_the_source_does() {
        let chunks = [
            "a: 1%\nb: 1%\n",
            "\u{1b}[2A\u{1b}[2K\u{1b}[33ma: 5",
            "0%\u{1b}[0",
            "m\n\u{1b}[2Kb: 50%\n",
        ];
        let source = feed(&chunks[..3]);
        let resumed = append(
            &Output::default(),
            &terminal_output_resume_text(&source.state),
            TERMINAL_OUTPUT_TAIL_CHARS,
        );
        let viewer = append(&resumed, chunks[3], TERMINAL_OUTPUT_TAIL_CHARS);
        assert_eq!(viewer.text, feed(&chunks).text);
        assert_eq!(plain_text(&viewer.text), "a: 50%\nb: 50%\n");
    }

    #[test]
    fn resume_text_stays_on_the_right_line_when_early_output_was_trimmed_away() {
        let lines = (0..40)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let source = feed_max(&[&lines, "\u{1b}[1A\rLINE"], 120);
        let resumed = append(
            &Output::default(),
            &terminal_output_resume_text(&source.state),
            120,
        );
        let viewer = append(&resumed, " edited", 120);
        assert_eq!(viewer.text, append(&source, " edited", 120).text);
    }

    #[test]
    fn tracks_truncation_eagerly_across_color_escapes_and_later_clears() {
        let chunks = ["\u{1b}[31m12345\u{1b}[0m", "\u{1b}[2J\u{1b}[Hok"];
        let eager = feed_max(&chunks, 10);
        let lazy = chunks
            .iter()
            .fold(TerminalOutputScreenState::default(), |state, chunk| {
                append_terminal_output_screen(&state, chunk, 10)
            });
        assert!(lazy.truncated());
        assert_eq!(
            format_terminal_output(&lazy, 10),
            (eager.text.clone(), eager.state.truncated())
        );
        assert_eq!(
            terminal_output_resume_text(&lazy),
            terminal_output_resume_text(&eager.state)
        );
    }

    #[test]
    fn normalizes_empty_text() {
        assert_eq!(normalize_terminal_output("", 10), (String::new(), false));
    }

    #[test]
    fn command_item_output_unwraps_early_claude_bash_envelopes() {
        let envelope = r#"{"stdout":"out","stderr":"err","interrupted":false}"#;
        let item = |driver: &str, started_at: &str| {
            json!({
                "type": "command_execution",
                "output": envelope,
                "nativeItemRef": { "driver": driver },
                "startedAt": started_at,
                "updatedAt": "2026-12-01T00:00:00.000Z",
            })
        };
        assert_eq!(
            command_item_output(&item("claudeAgent", "2026-10-04T00:00:00.000Z")).as_deref(),
            Some("out\nerr")
        );
        assert_eq!(
            command_item_output(&item("claudeAgent", "2026-10-08T00:00:00.000Z")).as_deref(),
            Some(envelope)
        );
        assert_eq!(
            command_item_output(&item("codex", "2026-10-04T00:00:00.000Z")).as_deref(),
            Some(envelope)
        );
        let blank_stdout = json!({
            "output": " {\"stdout\":\"  \",\"stderr\":\"e\",\"interrupted\":true}",
            "nativeItemRef": { "driver": "claudeAgent" },
            "updatedAt": "2026-10-04T00:00:00.000Z",
        });
        assert_eq!(command_item_output(&blank_stdout).as_deref(), Some("e"));
        assert_eq!(command_item_output(&json!({})), None);
    }
    #[test]
    #[ignore]
    fn zz_fuzz_against_node() {
        let path = std::env::var("TOUT_CASES").unwrap();
        let cases: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let mut failures = 0;
        for (n, case) in cases.iter().enumerate() {
            let max = case["max"].as_u64().unwrap() as usize;
            let chunks: Vec<&str> = case["chunks"].as_array().unwrap().iter().map(|c| c.as_str().unwrap()).collect();
            let eager = feed_max(&chunks, max);
            let lazy = chunks.iter().fold(TerminalOutputScreenState::default(), |s, c| append_terminal_output_screen(&s, c, max));
            let (stext, struncated) = format_terminal_output(&lazy, max);
            let got = (eager.text.as_str(), eager.state.truncated(), terminal_output_resume_text(&eager.state), stext.as_str(), struncated, terminal_output_resume_text(&lazy));
            let want = (case["text"].as_str().unwrap(), case["truncated"].as_bool().unwrap(), case["resume"].as_str().unwrap().to_owned(), case["stext"].as_str().unwrap(), case["struncated"].as_bool().unwrap(), case["sresume"].as_str().unwrap().to_owned());
            if got != want {
                failures += 1;
                if failures <= 3 {
                    eprintln!("case {n} max {max} chunks {chunks:?}\n got {got:?}\nwant {want:?}");
                }
            }
        }
        assert_eq!(failures, 0, "of {}", cases.len());
    }
}
