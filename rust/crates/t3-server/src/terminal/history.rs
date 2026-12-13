//! Terminal history (`BoundedTerminalHistory` and `sanitizeTerminalHistoryChunk` in
//! `apps/server/src/terminal/Manager.ts`): query sequences are left out so a replay does not
//! make the client answer them again, and history keeps the last 5000 lines / 8 MiB.

use std::sync::OnceLock;

pub const HISTORY_LINE_LIMIT: usize = 5_000;
pub const HISTORY_BYTE_LIMIT: usize = 8 * 1024 * 1024;

/// Bounded history text.
#[derive(Default)]
pub struct History {
    text: String,
    line_breaks: usize,
}

impl History {
    pub fn new(initial: &str) -> Self {
        let mut history = Self::default();
        history.append(initial);
        history
    }

    pub fn value(&self) -> &str {
        &self.text
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.line_breaks = 0;
    }

    pub fn append(&mut self, data: &str) {
        if data.is_empty() {
            return;
        }
        self.line_breaks += data.bytes().filter(|b| *b == b'\n').count();
        self.text.push_str(data);
        self.trim();
    }

    fn trim(&mut self) {
        let trailing_newline = self.text.ends_with('\n');
        let lines = self.line_breaks + usize::from(!trailing_newline);
        if lines > HISTORY_LINE_LIMIT {
            let mut drop = lines - HISTORY_LINE_LIMIT;
            let mut cut = 0;
            for (index, byte) in self.text.bytes().enumerate() {
                if byte == b'\n' {
                    drop -= 1;
                    if drop == 0 {
                        cut = index + 1;
                        break;
                    }
                }
            }
            self.line_breaks -= self.text[..cut].bytes().filter(|b| *b == b'\n').count();
            self.text.drain(..cut);
        }
        if self.text.len() > HISTORY_BYTE_LIMIT {
            let mut cut = self.text.len() - HISTORY_BYTE_LIMIT;
            while !self.text.is_char_boundary(cut) {
                cut += 1;
            }
            self.line_breaks -= self.text[..cut].bytes().filter(|b| *b == b'\n').count();
            self.text.drain(..cut);
        }
    }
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
    let long = |c: &str| {
        regex::Regex::new(r"(?i)^\d+;rgb:[\da-f]{4}/[\da-f]{4}/[\da-f]{4}$")
            .expect("valid")
            .is_match(c)
    };
    if query.is_match(content) && !(short.is_match(content) && !long(content)) {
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
}
