//! Terminal history (`BoundedTerminalHistory` and `sanitizeTerminalHistoryChunk` in
//! `apps/server/src/terminal/Manager.ts`): query sequences are left out so a replay does not
//! make the client answer them again, and history keeps the last 5000 lines / 8 MiB, never
//! starting inside a control sequence (`terminalSequenceStateAfter` in `contracts/terminal.ts`).

use std::collections::VecDeque;
use std::sync::OnceLock;

pub const HISTORY_LINE_LIMIT: usize = 5_000;
pub const HISTORY_BYTE_LIMIT: usize = 8 * 1024 * 1024;
/// `MAX_HISTORY_CHUNK_LENGTH`, in UTF-16 units: long output is appended and trimmed in pieces.
const MAX_CHUNK_UNITS: usize = 16 * 1024;

// libghostty-vt's parser states, merged where the same input takes them back to ground.
const SEQUENCE_GROUND: u8 = 0;
const SEQUENCE_ESCAPE: u8 = 1;
const SEQUENCE_ESCAPE_INTERMEDIATE: u8 = 2;
const SEQUENCE_CSI: u8 = 3;
const SEQUENCE_DCS: u8 = 4;
const SEQUENCE_SOS_PM_APC: u8 = 5;
const SEQUENCE_OSC: u8 = 6;

/// `nextTerminalSequenceState` for one code point (the TS walks UTF-16 units and holds a high
/// surrogate until its pair arrives, which comes to the same).
fn next_sequence_state(state: u8, c: char) -> u8 {
    let unit = u32::from(c);
    if unit == 0x1b {
        return SEQUENCE_ESCAPE;
    }
    if state == SEQUENCE_GROUND || unit == 0x18 || unit == 0x1a {
        return SEQUENCE_GROUND;
    }
    let mut mode = state;
    if unit < 0x80 {
        return match mode {
            SEQUENCE_ESCAPE => {
                if unit < 0x20 || unit == 0x7f {
                    mode
                } else if unit < 0x30 {
                    SEQUENCE_ESCAPE_INTERMEDIATE
                } else if unit == 0x5b {
                    SEQUENCE_CSI
                } else if unit == 0x5d {
                    SEQUENCE_OSC
                } else if unit == 0x50 {
                    SEQUENCE_DCS
                } else if matches!(unit, 0x58 | 0x5e | 0x5f) {
                    SEQUENCE_SOS_PM_APC
                } else {
                    SEQUENCE_GROUND
                }
            }
            SEQUENCE_ESCAPE_INTERMEDIATE if unit >= 0x30 && unit != 0x7f => SEQUENCE_GROUND,
            SEQUENCE_CSI if unit >= 0x40 && unit != 0x7f => SEQUENCE_GROUND,
            SEQUENCE_OSC if unit == 0x07 => SEQUENCE_GROUND,
            _ => mode,
        };
    }
    if mode == SEQUENCE_OSC {
        return mode;
    }
    // Outside ground and OSC the parser reads UTF-8 bytes one at a time, so a continuation byte
    // in 0x80-0x9F acts as a C1 control: most end the sequence, five start another.
    let top = if unit > 0xffff {
        12
    } else if unit > 0x7ff {
        6
    } else {
        0
    };
    for shift in (0..=top).rev().step_by(6) {
        let byte = 0x80 | ((unit >> shift) & 0x3f);
        if byte >= 0xa0 {
            continue;
        }
        match byte {
            0x9d => return SEQUENCE_OSC,
            0x90 => mode = SEQUENCE_DCS,
            0x9b => mode = SEQUENCE_CSI,
            0x98 | 0x9e | 0x9f => mode = SEQUENCE_SOS_PM_APC,
            _ => return SEQUENCE_GROUND,
        }
    }
    mode
}

/// `terminalSequenceStateAfter`: the parser state after `text`, entered in `state`.
fn sequence_state_after(state: u8, text: &str) -> u8 {
    // ESC enters the escape state from every state, so only what follows the last one matters.
    let (mut state, rest) = match text.rfind('\u{1b}') {
        Some(escape) => (SEQUENCE_ESCAPE, &text[escape + 1..]),
        None => (state, text),
    };
    for c in rest.chars() {
        if state == SEQUENCE_GROUND {
            break;
        }
        state = next_sequence_state(state, c);
    }
    state
}

/// `terminalSequenceEnd`: the byte offset in `text` where a parser entered in `state` is first
/// back in ground state.
fn sequence_end(mut state: u8, text: &str) -> usize {
    for (index, c) in text.char_indices() {
        if state == SEQUENCE_GROUND {
            return index;
        }
        state = next_sequence_state(state, c);
    }
    text.len()
}

struct Chunk {
    data: String,
    line_breaks: usize,
}

fn line_breaks(text: &str) -> usize {
    text.bytes().filter(|b| *b == b'\n').count()
}

/// Where the last persisted write left the history file (`TerminalHistoryPersistenceCursor`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cursor {
    generation: u64,
    offset: u64,
    file_bytes: usize,
}

/// `persistenceUpdate`: what to write, appended to the file or replacing it.
pub struct Persistence {
    pub data: String,
    pub append: bool,
    pub cursor: Cursor,
}

/// Bounded history text, kept as chunks so trimming the front never moves the rest.
#[derive(Default)]
pub struct History {
    chunks: VecDeque<Chunk>,
    bytes: usize,
    line_breaks: usize,
    /// The parser state at the first retained character, where a replay starts.
    sequence_state: u8,
    generation: u64,
    /// Bytes appended since the last clear.
    appended: u64,
}

impl History {
    pub fn new(initial: &str) -> Self {
        let mut history = Self::default();
        history.append(initial);
        history
    }

    pub fn value(&self) -> String {
        let mut text = String::with_capacity(self.bytes);
        for chunk in &self.chunks {
            text.push_str(&chunk.data);
        }
        text
    }

    pub fn clear(&mut self) {
        self.generation += 1;
        self.appended = 0;
        self.chunks.clear();
        self.bytes = 0;
        self.line_breaks = 0;
        self.sequence_state = SEQUENCE_GROUND;
    }

    pub fn append(&mut self, data: &str) {
        if data.is_empty() {
            return;
        }
        self.appended += data.len() as u64;
        let mut rest = data;
        while !rest.is_empty() {
            let mut units = 0;
            let mut end = rest.len();
            for (index, c) in rest.char_indices() {
                if units + c.len_utf16() > MAX_CHUNK_UNITS {
                    end = index;
                    break;
                }
                units += c.len_utf16();
            }
            let (piece, tail) = rest.split_at(end);
            self.append_chunk(piece);
            self.trim();
            rest = tail;
        }
    }

    fn append_chunk(&mut self, data: &str) {
        let breaks = line_breaks(data);
        match self.chunks.back_mut() {
            Some(last) if last.data.len() + data.len() <= MAX_CHUNK_UNITS => {
                last.data.push_str(data);
                last.line_breaks += breaks;
            }
            _ => self.chunks.push_back(Chunk {
                data: data.to_owned(),
                line_breaks: breaks,
            }),
        }
        self.bytes += data.len();
        self.line_breaks += breaks;
    }

    /// Drops the first `cut` bytes of the first chunk (all of it when `cut` is its length).
    fn trim_front(&mut self, cut: usize) {
        let Some(first) = self.chunks.front_mut() else {
            return;
        };
        let dropped = &first.data[..cut];
        let breaks = line_breaks(dropped);
        self.sequence_state = sequence_state_after(self.sequence_state, dropped);
        self.bytes -= cut;
        self.line_breaks -= breaks;
        if cut == first.data.len() {
            self.chunks.pop_front();
        } else {
            first.data.drain(..cut);
            first.line_breaks -= breaks;
        }
    }

    fn trim(&mut self) {
        let trailing_newline = self
            .chunks
            .back()
            .is_some_and(|chunk| chunk.data.ends_with('\n'));
        let lines = self.line_breaks + usize::from(!trailing_newline);
        let mut drop = lines.saturating_sub(HISTORY_LINE_LIMIT);
        while drop > 0 {
            let first = &self.chunks[0];
            if first.line_breaks < drop {
                drop -= first.line_breaks;
                let all = first.data.len();
                self.trim_front(all);
                continue;
            }
            let cut = first
                .data
                .match_indices('\n')
                .nth(drop - 1)
                .map_or(first.data.len(), |(index, _)| index + 1);
            self.trim_front(cut);
            drop = 0;
        }
        while self.bytes > HISTORY_BYTE_LIMIT {
            let over = self.bytes - HISTORY_BYTE_LIMIT;
            let first = &self.chunks[0];
            let mut cut = over.min(first.data.len());
            while !first.data.is_char_boundary(cut) {
                cut += 1;
            }
            self.trim_front(cut);
        }
        // A cut inside a control sequence would replay the rest of it as text.
        while self.sequence_state != SEQUENCE_GROUND && !self.chunks.is_empty() {
            let cut = sequence_end(self.sequence_state, &self.chunks[0].data);
            self.trim_front(cut);
        }
    }

    /// `persistenceUpdate`: only the output since `previous` while the file still holds the
    /// rest (and stays under twice the byte limit), else the whole history.
    pub fn persistence_update(&self, previous: Option<Cursor>) -> Persistence {
        let offset = self.appended;
        let tail = previous
            .filter(|previous| previous.generation == self.generation)
            .and_then(|previous| {
                let mut remaining = usize::try_from(offset.checked_sub(previous.offset)?).ok()?;
                let mut parts = Vec::new();
                for chunk in self.chunks.iter().rev() {
                    if remaining == 0 {
                        break;
                    }
                    let start = chunk.data.len().saturating_sub(remaining);
                    let part = chunk.data.get(start..)?;
                    remaining -= part.len();
                    parts.push(part);
                }
                (remaining == 0).then(|| parts.into_iter().rev().collect::<String>())
            });
        let kept_bytes = match (&tail, previous) {
            (Some(data), Some(previous))
                if previous.file_bytes + data.len() <= HISTORY_BYTE_LIMIT * 2 =>
            {
                Some(previous.file_bytes)
            }
            _ => None,
        };
        let data = match tail {
            Some(data) if kept_bytes.is_some() => data,
            _ => self.value(),
        };
        Persistence {
            cursor: Cursor {
                generation: self.generation,
                offset,
                file_bytes: kept_bytes.unwrap_or(0) + data.len(),
            },
            append: kept_bytes.is_some(),
            data,
        }
    }
}

/// `readHistoryTail`: the history file's last 8 MiB, starting at a character and outside any
/// control sequence the bytes before it left open.
pub fn read_tail(bytes: &[u8]) -> String {
    let offset = bytes.len().saturating_sub(HISTORY_BYTE_LIMIT);
    let mut start = offset;
    while offset > 0 && start < bytes.len() && bytes[start] & 0xc0 == 0x80 {
        start += 1;
    }
    let state = sequence_state_after(SEQUENCE_GROUND, &String::from_utf8_lossy(&bytes[..start]));
    let text = String::from_utf8_lossy(&bytes[start..]);
    text[sequence_end(state, &text)..].to_owned()
}

fn strip_csi(body: &str, final_byte: char) -> bool {
    static PATTERNS: OnceLock<[regex::Regex; 4]> = OnceLock::new();
    let [digits, da, decrqm, xtversion] = PATTERNS.get_or_init(|| {
        [
            regex::Regex::new(r"^[0-9;?]*$").expect("valid"),
            regex::Regex::new(r"^[>=0-9;?]*$").expect("valid"),
            regex::Regex::new(r"^[0-9;?]*\$$").expect("valid"),
            regex::Regex::new(r"^>[0-9;]*$").expect("valid"),
        ]
    });
    match final_byte {
        'n' => true,
        'R' => digits.is_match(body),
        'c' => da.is_match(body),
        'p' | 'y' => decrqm.is_match(body),
        'q' => xtversion.is_match(body),
        'u' => body.starts_with('?'),
        _ => false,
    }
}

fn strip_dcs(content: &str) -> bool {
    static PATTERN: OnceLock<regex::Regex> = OnceLock::new();
    PATTERN
        .get_or_init(|| regex::Regex::new(r"^[01]?[$+][qr]").expect("valid"))
        .is_match(content)
}

fn strip_osc(content: &str) -> bool {
    static QUERY: OnceLock<regex::Regex> = OnceLock::new();
    static SHORT_RGB: OnceLock<regex::Regex> = OnceLock::new();
    let query = QUERY.get_or_init(|| regex::Regex::new(r"^(10|11|12);(?:\?|rgb:)").expect("valid"));
    let short = SHORT_RGB.get_or_init(|| {
        regex::Regex::new(r"(?i)^\d+;rgb:[\da-f]{1,4}/[\da-f]{1,4}/[\da-f]{1,4}$").expect("valid")
    });
    static LONG_RGB: OnceLock<regex::Regex> = OnceLock::new();
    let long = LONG_RGB.get_or_init(|| {
        regex::Regex::new(r"(?i)^\d+;rgb:[\da-f]{4}/[\da-f]{4}/[\da-f]{4}$").expect("valid")
    });
    if query.is_match(content) && !(short.is_match(content) && !long.is_match(content)) {
        return true;
    }
    // OSC 4 whose every colour is `?` only reports the palette.
    let cleaned: String = content.chars().filter(|c| *c >= ' ').collect();
    if !cleaned.starts_with('4') || !cleaned.contains('?') {
        return false;
    }
    let fields: Vec<&str> = cleaned.split(';').filter(|f| !f.is_empty()).collect();
    fields.first() == Some(&"4")
        && fields.len() > 2
        && fields[1..]
            .iter()
            .enumerate()
            .all(|(at, f)| at % 2 == 0 || *f == "?")
}

/// Removes query sequences from `data`, holding an unfinished sequence in `pending` until the
/// next chunk completes it.
pub fn sanitize_chunk(pending: &mut String, data: &str) -> String {
    if pending.is_empty() && !data.contains('\u{1b}') {
        return data.to_owned();
    }
    let mut input = std::mem::take(pending);
    input.push_str(data);
    let mut out = String::with_capacity(input.len());
    let bytes: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != '\u{1b}' {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        let Some(&kind) = bytes.get(i + 1) else {
            pending.push('\u{1b}');
            break;
        };
        match kind {
            '[' => {
                let mut j = i + 2;
                while j < bytes.len() && !(('\u{40}'..='\u{7e}').contains(&bytes[j])) {
                    if bytes[j] == '\u{18}' || bytes[j] == '\u{1a}' {
                        break;
                    }
                    j += 1;
                }
                if j >= bytes.len() {
                    pending.extend(&bytes[i..]);
                    break;
                }
                let body: String = bytes[i + 2..j].iter().collect();
                if !strip_csi(&body, bytes[j]) {
                    out.extend(&bytes[i..=j]);
                }
                i = j + 1;
            }
            ']' | 'P' => {
                // Ends at BEL (OSC only) or ST.
                let mut j = i + 2;
                let mut end = None;
                while j < bytes.len() {
                    if kind == ']' && bytes[j] == '\u{07}' {
                        end = Some((j, j + 1));
                        break;
                    }
                    if bytes[j] == '\u{1b}' && bytes.get(j + 1) == Some(&'\\') {
                        end = Some((j, j + 2));
                        break;
                    }
                    if bytes[j] == '\u{1b}' && j + 1 == bytes.len() {
                        break;
                    }
                    j += 1;
                }
                let Some((content_end, next)) = end else {
                    if bytes.len() - i > 512 * 1024 {
                        out.extend(&bytes[i..]);
                    } else {
                        pending.extend(&bytes[i..]);
                    }
                    break;
                };
                let content: String = bytes[i + 2..content_end].iter().collect();
                let strip = if kind == ']' {
                    strip_osc(&content)
                } else {
                    strip_dcs(&content)
                };
                if !strip {
                    out.extend(&bytes[i..next]);
                }
                i = next;
            }
            _ => {
                out.push('\u{1b}');
                i += 1;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_queries_and_keeps_output() {
        let mut pending = String::new();
        assert_eq!(
            sanitize_chunk(&mut pending, "a\u{1b}[6nb\u{1b}[31mc"),
            "ab\u{1b}[31mc"
        );
        assert_eq!(sanitize_chunk(&mut pending, "x\u{1b}]11;?\u{07}y"), "xy");
        assert_eq!(sanitize_chunk(&mut pending, "p\u{1b}[3"), "p");
        assert_eq!(sanitize_chunk(&mut pending, "2mq"), "\u{1b}[32mq");
        assert_eq!(
            sanitize_chunk(&mut pending, "\u{1b}]2;title\u{07}"),
            "\u{1b}]2;title\u{07}"
        );
    }

    #[test]
    fn bounds_lines() {
        let mut history = History::default();
        for n in 0..6000 {
            history.append(&format!("{n}\n"));
        }
        assert!(history.value().starts_with("1000\n"));
    }

    /// A trim that lands inside a control sequence drops the rest of it, so a replay never
    /// prints its tail as text; the file tail does the same.
    #[test]
    fn never_starts_inside_a_control_sequence() {
        let mut history = History::default();
        history.append(&format!(
            "\u{1b}P1\n2\n\u{1b}\\done\n{}",
            "x\n".repeat(4_999)
        ));
        assert!(history.value().starts_with("done\nx\n"));
        let file = format!("\u{1b}]0;{}\u{07}rest", "t".repeat(HISTORY_BYTE_LIMIT));
        assert_eq!(read_tail(file.as_bytes()), "rest");
    }

    #[test]
    fn persists_only_new_output_until_cleared() {
        let mut history = History::new("a");
        let first = history.persistence_update(None);
        assert_eq!((first.data.as_str(), first.append), ("a", false));
        history.append("b");
        let second = history.persistence_update(Some(first.cursor));
        assert_eq!((second.data.as_str(), second.append), ("b", true));
        history.clear();
        let third = history.persistence_update(Some(second.cursor));
        assert_eq!((third.data.as_str(), third.append), ("", false));
    }
}
