//! `assistantStreaming.ts`: what streamed assistant text the run writes. `paragraph` (the
//! default `responseStreamingMode`) delivers a streaming message at Markdown boundaries, at most
//! every 400 ms, and a held snapshot whole once its message idled for 800 ms; `turn` writes only
//! finished messages. Running assistant-message nodes are never written, in either mode.
//!
//! Offsets are byte offsets: every boundary sits after an ASCII newline or at a line start.

use serde_json::Value;

use crate::orchestration::sink::Event;
use crate::orchestration::str_field;

const IDLE_FLUSH_MS: f64 = 800.0;
const MIN_DELIVERY_GAP_MS: f64 = 400.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Turn,
    Paragraph,
}

impl Mode {
    /// `resolveProjectSettings(settings, projectId).settings.responseStreamingMode`.
    pub fn from_settings(settings: &serde_json::Map<String, Value>, project_id: &str) -> Self {
        let project = settings
            .get("projectSettingsOverrides")
            .and_then(|overrides| overrides.get(project_id))
            .and_then(|overrides| overrides.get("responseStreamingMode"));
        let mode = project
            .or_else(|| settings.get("responseStreamingMode"))
            .and_then(Value::as_str);
        if mode == Some("turn") {
            Self::Turn
        } else {
            Self::Paragraph
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Fence {
    marker: String,
    indent: usize,
    /// A fence opened on a list item line ends with the item, at a line indented less than this.
    min_indent: usize,
}

#[derive(Debug, Clone, Default)]
struct Scan {
    text: String,
    /// Start of the partial line; every line before it has been scanned.
    line_start: usize,
    open_fence: Option<Fence>,
    boundary: Option<usize>,
    title_awaiting_content: bool,
}

fn trim_line_end(text: &str, start: usize, mut end: usize) -> &str {
    let bytes = text.as_bytes();
    while end > start && matches!(bytes[end - 1], b' ' | b'\t' | b'\r') {
        end -= 1;
    }
    &text[start..end]
}

/// Skips spaces and tabs from `i`, counting columns with CommonMark's 4-column tab stops.
fn skip_indent(line: &[u8], mut i: usize, mut col: usize) -> (usize, usize) {
    while i < line.len() {
        match line[i] {
            b' ' => col += 1,
            b'\t' => col += 4 - (col % 4),
            _ => break,
        }
        i += 1;
    }
    (i, col)
}

fn leading_indent(line: &str) -> usize {
    skip_indent(line.as_bytes(), 0, 0).1
}

/// `/[-*+]|\d{1,9}[.)]/y` at `i`: the marker's length.
fn list_marker(line: &[u8], i: usize) -> Option<usize> {
    match line.get(i)? {
        b'-' | b'*' | b'+' => Some(1),
        _ => {
            let digits = line[i..].iter().take_while(|b| b.is_ascii_digit()).count();
            (1..=9).contains(&digits).then_some(())?;
            matches!(line.get(i + digits)?, b'.' | b')').then_some(digits + 1)
        }
    }
}

/// `/[ \t]*(?:[-*+]|\d{1,9}[.)])[ \t]/` from `i`: the offset after the marker and its space.
fn list_item_start(line: &[u8], i: usize) -> Option<usize> {
    let start = i + line[i..]
        .iter()
        .take_while(|b| matches!(b, b' ' | b'\t'))
        .count();
    let after = start + list_marker(line, start)?;
    matches!(line.get(after)?, b' ' | b'\t').then_some(after + 1)
}

/// `MARKDOWN_FENCE_PATTERN`: `^([ \t]*)(`{3,}(?![^`\r\n]*`)|~{3,})` as (prefix, marker).
fn markdown_fence(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    let indent = bytes
        .iter()
        .take_while(|b| matches!(b, b' ' | b'\t'))
        .count();
    let fence_char = *bytes.get(indent)?;
    if fence_char != b'`' && fence_char != b'~' {
        return None;
    }
    let run = bytes[indent..]
        .iter()
        .take_while(|b| **b == fence_char)
        .count();
    if run < 3 {
        return None;
    }
    if fence_char == b'`' {
        // A backtick fence's info string cannot contain a backtick.
        let info = bytes[indent + run..]
            .iter()
            .take_while(|b| !matches!(b, b'\r' | b'\n'));
        if info.clone().any(|b| *b == b'`') {
            return None;
        }
    }
    Some((&line[..indent], &line[indent..indent + run]))
}

/// A fence opened after list markers ("- ```", "1. - ~~~"); the indent is its content column.
fn list_item_fence(line: &str) -> Option<(String, usize)> {
    let bytes = line.as_bytes();
    let (mut i, mut col) = skip_indent(bytes, 0, 0);
    let mut matched = false;
    while let Some(length) = list_marker(bytes, i) {
        let after_marker = col + length;
        (i, col) = skip_indent(bytes, i + length, after_marker);
        if col == after_marker || col - after_marker > 4 {
            return None;
        }
        matched = true;
    }
    if !matched {
        return None;
    }
    markdown_fence(&line[i..]).map(|(_, marker)| (marker.to_owned(), col))
}

fn is_blank(line: &str) -> bool {
    line.bytes().all(|b| matches!(b, b' ' | b'\t'))
}

/// `^#{1,6}(?:[ \t]|$)` from `i`.
fn atx_heading(bytes: &[u8], i: usize) -> bool {
    let hashes = bytes[i..].iter().take_while(|b| **b == b'#').count();
    (1..=6).contains(&hashes)
        && bytes
            .get(i + hashes)
            .is_none_or(|b| matches!(b, b' ' | b'\t'))
}

/// `SECTION_TITLE_PATTERN`: a heading, or a line that is one `**bold**` run (optionally `:`).
fn section_title(line: &str) -> bool {
    let bytes = line.as_bytes();
    let spaces = bytes.iter().take_while(|b| **b == b' ').count();
    if spaces > 3 {
        return false;
    }
    if atx_heading(bytes, spaces) {
        return true;
    }
    let Some(rest) = line[spaces..].strip_prefix("**") else {
        return false;
    };
    let content = rest.strip_suffix("**:").or_else(|| rest.strip_suffix("**"));
    content.is_some_and(|content| {
        !content.is_empty() && !content.contains("**") && !content.ends_with('*')
    })
}

fn find_from(text: &str, from: usize, needle: u8) -> Option<usize> {
    text.as_bytes()[from..]
        .iter()
        .position(|b| *b == needle)
        .map(|offset| from + offset)
}

/// Scans the terminated lines of `text`, resuming after `previous` when `text` extends it.
fn advance_scan(previous: &Scan, text: &str) -> Scan {
    if text == previous.text {
        return previous.clone();
    }
    let resumed = text.starts_with(previous.text.as_str());
    let base = if resumed {
        previous.clone()
    } else {
        Scan::default()
    };
    let Scan {
        mut open_fence,
        mut boundary,
        mut line_start,
        mut title_awaiting_content,
        ..
    } = base;
    let bytes = text.as_bytes();
    let mut search_from = if resumed { previous.text.len() } else { 0 };
    if resumed
        && search_from > 0
        && bytes[search_from - 1] == b'\r'
        && bytes.get(search_from) == Some(&b'\n')
    {
        if boundary == Some(line_start) {
            boundary = Some(line_start + 1);
        }
        search_from += 1;
        line_start = search_from;
    }
    let mut next_lf = find_from(text, search_from, b'\n');
    let mut next_cr = find_from(text, search_from, b'\r');
    loop {
        let mut newline = match (next_lf, next_cr) {
            (None, None) => break,
            (Some(lf), None) => lf,
            (None, Some(cr)) => cr,
            (Some(lf), Some(cr)) => lf.min(cr),
        };
        let line = trim_line_end(text, line_start, newline);
        if bytes[newline] == b'\r' && bytes.get(newline + 1) == Some(&b'\n') {
            newline += 1;
        }
        if open_fence
            .as_ref()
            .is_some_and(|fence| fence.min_indent > 0)
            && !line.is_empty()
            && leading_indent(line) < open_fence.as_ref().map_or(0, |fence| fence.min_indent)
        {
            open_fence = None;
        }
        if open_fence.is_none()
            && line_start > 0
            && !title_awaiting_content
            && list_item_start(line.as_bytes(), 0).is_some()
        {
            boundary = Some(line_start);
        }
        let fence = markdown_fence(line);
        let list_fence = if open_fence.is_none() && fence.is_none() {
            list_item_fence(line)
        } else {
            None
        };
        if let Some((prefix, marker)) = fence {
            let indent = leading_indent(prefix);
            match &open_fence {
                None => {
                    open_fence = Some(Fence {
                        marker: marker.to_owned(),
                        indent,
                        min_indent: 0,
                    });
                    title_awaiting_content = false;
                }
                Some(open)
                    if marker.as_bytes()[0] == open.marker.as_bytes()[0]
                        && marker.len() >= open.marker.len()
                        && indent <= open.indent + 3
                        && line.len() == prefix.len() + marker.len() =>
                {
                    // CommonMark: a closing fence carries no info string.
                    open_fence = None;
                    boundary = Some(newline + 1);
                }
                Some(_) => {}
            }
        } else if let Some((marker, indent)) = list_fence {
            open_fence = Some(Fence {
                marker,
                indent,
                min_indent: indent,
            });
            title_awaiting_content = false;
        } else if open_fence.is_none() && is_blank(line) && line_start > 0 {
            if !title_awaiting_content {
                boundary = Some(newline + 1);
            }
        } else if open_fence.is_none() {
            if line_start > 0 && !title_awaiting_content && atx_heading(line.as_bytes(), 0) {
                boundary = Some(line_start);
            }
            title_awaiting_content = section_title(line);
        }
        line_start = newline + 1;
        search_from = line_start;
        if next_lf.is_some_and(|lf| lf < search_from) {
            next_lf = find_from(text, search_from, b'\n');
        }
        if next_cr.is_some_and(|cr| cr < search_from) {
            next_cr = find_from(text, search_from, b'\r');
        }
    }
    Scan {
        text: text.to_owned(),
        line_start,
        open_fence,
        boundary,
        title_awaiting_content,
    }
}

/// `PARTIAL_LIST_ITEM_START_PATTERN` at `i`: a list item start followed by content.
fn partial_list_item_start(text: &[u8], i: usize) -> bool {
    let Some(after) = list_item_start(text, i) else {
        return false;
    };
    text[after..]
        .iter()
        .find(|b| !matches!(b, b' ' | b'\t' | b'\r'))
        .is_some()
}

// The partial line may still change, so its list item start is checked here, not kept in the scan.
fn ready_boundary(scan: &Scan) -> Option<usize> {
    if scan.open_fence.is_none()
        && scan.line_start > 0
        && !scan.title_awaiting_content
        && partial_list_item_start(scan.text.as_bytes(), scan.line_start)
    {
        return Some(scan.line_start);
    }
    scan.boundary
}

struct Track {
    text: String,
    at: f64,
    /// Latest snapshot whose text has not all been delivered yet.
    held: Option<Event>,
    due_at: f64,
    scan: Scan,
}

/// A streamed message's `(id, text, streaming)`.
fn streamed_message(event: &Event) -> Option<(&str, &str, bool)> {
    let payload = &event.payload;
    let streamed = match event.kind {
        "message.updated" => str_field(payload, "role") == Some("assistant"),
        "turn-item.updated" => matches!(
            str_field(payload, "type"),
            Some("assistant_message" | "reasoning")
        ),
        _ => false,
    };
    streamed.then(|| {
        (
            str_field(payload, "id").unwrap_or_default(),
            str_field(payload, "text").unwrap_or_default(),
            payload["streaming"] == true,
        )
    })
}

fn with_text(mut event: Event, text: &str) -> Event {
    event.payload["text"] = Value::String(text.to_owned());
    event
}

/// One run's filter (`makeAssistantStreamingFilter`). Times are milliseconds on any clock.
pub struct Filter {
    mode: Mode,
    /// In insertion order, as `takeIdleFlushes` walks them.
    tracks: Vec<(String, Track)>,
    next_due_at: Option<f64>,
}

enum Plan {
    Deliver(Event),
    Drop,
    Forget(Event, String),
    Track(Option<Event>, String, Box<Track>),
}

impl Filter {
    pub fn new(mode: Mode) -> Self {
        Self {
            mode,
            tracks: Vec::new(),
            next_due_at: None,
        }
    }

    fn get(&self, key: &str) -> Option<&Track> {
        self.tracks
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, track)| track)
    }

    fn set(&mut self, key: String, track: Track) {
        if track.held.is_some() && self.next_due_at.is_none_or(|due| track.due_at < due) {
            self.next_due_at = Some(track.due_at);
        }
        match self.tracks.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = track,
            None => self.tracks.push((key, track)),
        }
    }

    fn plan(&self, event: Event, now: f64) -> Plan {
        if event.kind == "node.updated"
            && str_field(&event.payload, "kind") == Some("assistant_message")
            && str_field(&event.payload, "status") == Some("running")
        {
            return Plan::Drop;
        }
        let Some((id, text, streaming)) = streamed_message(&event) else {
            return Plan::Deliver(event);
        };
        let key = format!("{}:{id}", event.kind);
        if !streaming {
            return Plan::Forget(event, key);
        }
        if self.mode == Mode::Turn {
            return Plan::Drop;
        }
        let text = text.to_owned();
        let previous = self.get(&key);
        let delivered = previous.map(|track| track.text.clone()).unwrap_or_default();
        let hold = |scan: Scan, event: Event| {
            let held = (text != delivered).then_some(event);
            Plan::Track(
                None,
                key.clone(),
                Box::new(Track {
                    text: delivered.clone(),
                    at: previous.map_or(f64::NEG_INFINITY, |track| track.at),
                    held,
                    due_at: now + IDLE_FLUSH_MS,
                    scan,
                }),
            )
        };
        let previous_scan = previous.map(|track| track.scan.clone()).unwrap_or_default();
        if previous.is_some_and(|track| now - track.at < MIN_DELIVERY_GAP_MS) {
            return hold(previous_scan, event);
        }
        let scan = advance_scan(&previous_scan, &text);
        let ready = ready_boundary(&scan).map_or("", |boundary| &text[..boundary]);
        // An idle delivery may already show more than the next boundary; never shrink it. A
        // provider rewrite or truncation is not a prefix and replaces it.
        if delivered.starts_with(ready) {
            return hold(scan, event);
        }
        let ready = ready.to_owned();
        let held = (ready != text).then(|| event.clone());
        Plan::Track(
            Some(with_text(event, &ready)),
            key,
            Box::new(Track {
                text: ready,
                at: now,
                held,
                due_at: now + IDLE_FLUSH_MS,
                scan,
            }),
        )
    }

    /// The event to write for `event` at `now`, if any.
    pub fn filter(&mut self, event: Event, now: f64) -> Option<Event> {
        match self.plan(event, now) {
            Plan::Deliver(event) => Some(event),
            Plan::Drop => None,
            Plan::Forget(event, key) => {
                self.tracks.retain(|(k, _)| *k != key);
                Some(event)
            }
            Plan::Track(delivered, key, track) => {
                self.set(key, *track);
                delivered
            }
        }
    }

    pub fn next_idle_flush_at(&self) -> Option<f64> {
        self.next_due_at
    }

    /// The held snapshots due by `now`, counted as delivered.
    pub fn take_idle_flushes(&mut self, now: f64) -> Vec<Event> {
        let mut due = Vec::new();
        self.next_due_at = None;
        for (_, track) in &mut self.tracks {
            let Some(event) = track.held.take() else {
                continue;
            };
            if track.due_at > now {
                if self.next_due_at.is_none_or(|next| track.due_at < next) {
                    self.next_due_at = Some(track.due_at);
                }
                track.held = Some(event);
                continue;
            }
            if let Some((_, text, _)) = streamed_message(&event) {
                track.text = text.to_owned();
            }
            track.at = now;
            track.due_at = now;
            due.push(event);
        }
        due
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn message(text: &str, streaming: bool) -> Event {
        Event::new(
            "t",
            "message.updated",
            "2026-01-01T00:00:00.000Z",
            json!({"id": "m", "role": "assistant", "text": text, "streaming": streaming}),
        )
    }

    fn text_of(event: Option<Event>) -> Option<String> {
        event.map(|event| {
            str_field(&event.payload, "text")
                .unwrap_or_default()
                .to_owned()
        })
    }

    enum Step {
        /// A snapshot at `at` ms, and the text it delivers at once.
        Text(&'static str, f64, &'static str, Option<&'static str>),
        Final(f64, &'static str),
        /// Held snapshots due by this time, delivered whole.
        Idle(f64, &'static [&'static str]),
        DueAt(Option<f64>),
    }

    fn snapshot(id: &str, text: &str, streaming: bool) -> Event {
        Event::new(
            "t",
            "message.updated",
            "2026-01-01T00:00:00.000Z",
            json!({"id": id, "role": "assistant", "text": text, "streaming": streaming}),
        )
    }

    /// `assistantStreaming.test.ts`, case for case.
    #[test]
    fn paragraph_streaming_matches_the_ts_cases() {
        use Step::{DueAt, Final, Idle, Text};
        let cases: Vec<(&str, Mode, Vec<Step>)> = vec![
            (
                "an unfinished code fence",
                Mode::Paragraph,
                vec![
                    Text("m", 0.0, "A\n\n```ts\nx()", Some("A\n\n")),
                    DueAt(Some(800.0)),
                    Idle(799.0, &[]),
                    Idle(800.0, &["A\n\n```ts\nx()"]),
                    DueAt(None),
                    Text(
                        "m",
                        1300.0,
                        "A\n\n```ts\nx()\n```\n\nB",
                        Some("A\n\n```ts\nx()\n```\n\n"),
                    ),
                ],
            ),
            (
                "a list's partial last item",
                Mode::Paragraph,
                vec![
                    Text("m", 0.0, "Steps:\n\n- one\n- tw", Some("Steps:\n\n- one\n")),
                    Idle(800.0, &["Steps:\n\n- one\n- tw"]),
                    Text(
                        "m",
                        1300.0,
                        "Steps:\n\n- one\n- two\n- th",
                        Some("Steps:\n\n- one\n- two\n"),
                    ),
                ],
            ),
            (
                "an incomplete table row",
                Mode::Paragraph,
                vec![
                    Text(
                        "m",
                        0.0,
                        "Intro.\n\n| a | b |\n|---|---|\n| 1 |",
                        Some("Intro.\n\n"),
                    ),
                    Idle(800.0, &["Intro.\n\n| a | b |\n|---|---|\n| 1 |"]),
                    Text(
                        "m",
                        1300.0,
                        "Intro.\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\nAfter",
                        Some("Intro.\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n"),
                    ),
                ],
            ),
            (
                "more of the same paragraph after an idle delivery",
                Mode::Paragraph,
                vec![
                    Text("m", 0.0, "A\n\nB", Some("A\n\n")),
                    Idle(800.0, &["A\n\nB"]),
                    Text("m", 900.0, "A\n\nB more", None),
                    Idle(1699.0, &[]),
                    Idle(1700.0, &["A\n\nB more"]),
                    Idle(5000.0, &[]),
                    Text("m", 5100.0, "A\n\nB more and", None),
                    Text(
                        "m",
                        5200.0,
                        "A\n\nB more and.\n\nC",
                        Some("A\n\nB more and.\n\n"),
                    ),
                    Final(5300.0, "A\n\nB more and.\n\nC."),
                    Idle(10000.0, &[]),
                ],
            ),
            (
                "completion at the idle deadline",
                Mode::Paragraph,
                vec![
                    Text("m", 0.0, "A\n\nB", Some("A\n\n")),
                    Final(800.0, "A\n\nB."),
                    Idle(800.0, &[]),
                ],
            ),
            (
                "completion right after an idle delivery",
                Mode::Paragraph,
                vec![
                    Text("m", 0.0, "A\n\nB", Some("A\n\n")),
                    Idle(800.0, &["A\n\nB"]),
                    Final(800.0, "A\n\nB."),
                    Idle(5000.0, &[]),
                ],
            ),
            (
                "several fast paragraphs inside the throttle",
                Mode::Paragraph,
                vec![
                    Text("m", 0.0, "A\n\nB", Some("A\n\n")),
                    Text("m", 100.0, "A\n\nB\n\nC", None),
                    Text("m", 200.0, "A\n\nB\n\nC\n\nD", None),
                    Text("m", 300.0, "A\n\nB\n\nC\n\nD\n\nE", None),
                    Idle(1099.0, &[]),
                    Idle(1100.0, &["A\n\nB\n\nC\n\nD\n\nE"]),
                ],
            ),
            (
                "two messages due at different times",
                Mode::Paragraph,
                vec![
                    Text("a", 0.0, "A\n\nx", Some("A\n\n")),
                    Text("b", 300.0, "B\n\ny", Some("B\n\n")),
                    DueAt(Some(800.0)),
                    Idle(800.0, &["A\n\nx"]),
                    DueAt(Some(1100.0)),
                    Idle(1100.0, &["B\n\ny"]),
                ],
            ),
            (
                "empty text",
                Mode::Paragraph,
                vec![Text("m", 0.0, "", None), DueAt(None)],
            ),
            (
                "whitespace-only text",
                Mode::Paragraph,
                vec![
                    Text("m", 0.0, " \n", None),
                    Idle(800.0, &[" \n"]),
                    Idle(5000.0, &[]),
                ],
            ),
            (
                "provider rewrites and truncation",
                Mode::Paragraph,
                vec![
                    Text(
                        "m",
                        0.0,
                        "Original long paragraph.\n\n",
                        Some("Original long paragraph.\n\n"),
                    ),
                    Text("m", 1000.0, "New.\n\n", Some("New.\n\n")),
                    Text("m", 1100.0, "Old.\n\n", None),
                    Idle(1900.0, &["Old.\n\n"]),
                    Text("m", 2500.0, "Old", None),
                    Idle(3300.0, &["Old"]),
                    Text("m", 4000.0, "", None),
                    Idle(4800.0, &[""]),
                ],
            ),
            (
                "a rewrite that drops an open code fence",
                Mode::Paragraph,
                vec![
                    Text("m", 0.0, "Intro\n\n```ts\nx()\n", Some("Intro\n\n")),
                    Text("m", 400.0, "Retry\n\n- a\n- b", Some("Retry\n\n- a\n")),
                ],
            ),
            (
                "carriage-return line endings",
                Mode::Paragraph,
                vec![
                    Text("m", 0.0, "Intro\r\rBody", Some("Intro\r\r")),
                    DueAt(Some(800.0)),
                    Idle(800.0, &["Intro\r\rBody"]),
                    Text(
                        "m",
                        1200.0,
                        "Intro\r\rBody\r\rNext",
                        Some("Intro\r\rBody\r\r"),
                    ),
                ],
            ),
            (
                "CRLF split across snapshots",
                Mode::Paragraph,
                vec![
                    Text("m", 0.0, "Intro\r", None),
                    Text("m", 400.0, "Intro\r\nBody", None),
                    Text(
                        "m",
                        800.0,
                        "Intro\r\nBody\r\n\r",
                        Some("Intro\r\nBody\r\n\r"),
                    ),
                    Text(
                        "m",
                        1200.0,
                        "Intro\r\nBody\r\n\r\nNext",
                        Some("Intro\r\nBody\r\n\r\n"),
                    ),
                    Idle(2000.0, &["Intro\r\nBody\r\n\r\nNext"]),
                ],
            ),
            (
                "turn mode",
                Mode::Turn,
                vec![Text("m", 0.0, "A\n\nB", None), DueAt(None)],
            ),
        ];
        for (name, mode, steps) in cases {
            let mut filter = Filter::new(mode);
            for (index, step) in steps.into_iter().enumerate() {
                match step {
                    DueAt(due) => assert_eq!(filter.next_idle_flush_at(), due, "{name} #{index}"),
                    Idle(now, shows) => {
                        let shown: Vec<String> = filter
                            .take_idle_flushes(now)
                            .into_iter()
                            .map(|event| text_of(Some(event)).unwrap_or_default())
                            .collect();
                        assert_eq!(shown, shows.to_vec(), "{name} #{index}");
                    }
                    Final(at, text) => assert_eq!(
                        text_of(filter.filter(snapshot("m", text, false), at)).as_deref(),
                        Some(text),
                        "{name} #{index}"
                    ),
                    Text(id, at, text, shows) => assert_eq!(
                        text_of(filter.filter(snapshot(id, text, true), at)).as_deref(),
                        shows,
                        "{name} #{index}"
                    ),
                }
            }
        }
    }

    #[test]
    fn paragraphs_deliver_at_blank_lines() {
        let mut filter = Filter::new(Mode::Paragraph);
        assert_eq!(text_of(filter.filter(message("Hello", true), 0.0)), None);
        assert_eq!(
            text_of(filter.filter(message("Hello\n\nWorld", true), 1000.0)),
            Some("Hello\n\n".into())
        );
        // Within 400 ms of a delivery the snapshot is held.
        assert_eq!(
            text_of(filter.filter(message("Hello\n\nWorld\n\nAgain", true), 1100.0)),
            None
        );
        // The cached deadline may be early; taking recomputes it.
        assert_eq!(filter.next_idle_flush_at(), Some(800.0));
        assert!(filter.take_idle_flushes(800.0).is_empty());
        // An idle message delivers its held snapshot whole.
        assert_eq!(filter.next_idle_flush_at(), Some(1900.0));
        let flushed = filter.take_idle_flushes(1900.0);
        assert_eq!(
            text_of(flushed.into_iter().next()),
            Some("Hello\n\nWorld\n\nAgain".into())
        );
        assert_eq!(
            text_of(filter.filter(message("done", false), 2000.0)),
            Some("done".into())
        );
    }

    #[test]
    fn lists_headings_and_fences_bound_paragraphs() {
        let ready = |text: &str| {
            let scan = advance_scan(&Scan::default(), text);
            ready_boundary(&scan).map(|boundary| text[..boundary].to_owned())
        };
        assert_eq!(ready("one\ntwo\nthree"), None);
        assert_eq!(ready("Intro:\n- a"), Some("Intro:\n".into()));
        assert_eq!(ready("Intro:\n- "), None);
        assert_eq!(ready("text\n# Head\nmore"), Some("text\n".into()));
        assert_eq!(ready("**Title**\n\nbody"), None);
        assert_eq!(ready("a\n```\ncode\n\nmore"), None);
        assert_eq!(
            ready("a\n```\ncode\n```\nb"),
            Some("a\n```\ncode\n```\n".into())
        );
        assert_eq!(ready("a\r\n\r\nb"), Some("a\r\n\r\n".into()));
    }

    #[test]
    fn turn_mode_writes_finished_messages_and_running_nodes_never() {
        let mut filter = Filter::new(Mode::Turn);
        assert!(filter.filter(message("a\n\nb", true), 0.0).is_none());
        assert!(filter.filter(message("a\n\nb", false), 1.0).is_some());
        let node = Event::new(
            "t",
            "node.updated",
            "2026-01-01T00:00:00.000Z",
            json!({"id": "n", "kind": "assistant_message", "status": "running"}),
        );
        assert!(Filter::new(Mode::Paragraph).filter(node, 0.0).is_none());
    }

    #[test]
    fn the_mode_follows_project_overrides() {
        let settings = json!({"responseStreamingMode": "turn",
            "projectSettingsOverrides": {"p": {"responseStreamingMode": "paragraph"}}});
        let settings = settings.as_object().unwrap();
        assert_eq!(Mode::from_settings(settings, "p"), Mode::Paragraph);
        assert_eq!(Mode::from_settings(settings, "q"), Mode::Turn);
        assert_eq!(
            Mode::from_settings(&serde_json::Map::new(), "p"),
            Mode::Paragraph
        );
    }
}
