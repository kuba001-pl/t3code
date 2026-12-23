//! Rich text (`openRtf`): the text of each page with its bold, italic, underlined, struck and
//! raised parts, its table rows as lines, and its footnotes at the end of the page.

use std::collections::HashMap;

use encoding_rs::{Encoding, MACINTOSH, WINDOWS_1252, X_MAC_CYRILLIC};

use crate::document;
use crate::protocol::{DocumentPage, Failure};

const MAX_PAGES: usize = 500;
const MAX_TEXT: usize = 8 * 1024 * 1024;
const MAX_DEPTH: usize = 100;
/// Where a page's one long paragraph may be cut into pieces.
const LINES: usize = 40;

/// Characters written as control symbols (`\~`) and control words (`\emspace`).
const CHARACTERS: [(&str, char); 20] = [
    ("~", '\u{a0}'),
    ("_", '\u{2011}'),
    ("-", '\u{ad}'),
    ("tab", '\t'),
    ("endash", '–'),
    ("emdash", '\u{2014}'),
    ("bullet", '•'),
    ("lquote", '‘'),
    ("rquote", '’'),
    ("ldblquote", '“'),
    ("rdblquote", '”'),
    ("enspace", '\u{2002}'),
    ("emspace", '\u{2003}'),
    ("qmspace", '\u{2005}'),
    ("zwbo", '\u{200b}'),
    ("zwnbo", '\u{2060}'),
    ("zwnj", '\u{200c}'),
    ("zwj", '\u{200d}'),
    ("ltrmark", '\u{200e}'),
    ("rtlmark", '\u{200f}'),
];

/// Groups that hold no text of the page.
const SKIPPED: [&str; 20] = [
    "colortbl",
    "stylesheet",
    "info",
    "pict",
    "object",
    "fldinst",
    "sp",
    "shprslt",
    "nonesttables",
    "header",
    "headerl",
    "headerr",
    "headerf",
    "footer",
    "footerl",
    "footerr",
    "footerf",
    "filetbl",
    "datastore",
    "themedata",
];

const UNDERLINES: [&str; 18] = [
    "ul",
    "uld",
    "uldash",
    "uldashd",
    "uldashdd",
    "uldb",
    "ulhair",
    "ulhwave",
    "ulldash",
    "ulth",
    "ulthd",
    "ulthdash",
    "ulthdashd",
    "ulthdashdd",
    "ulthldash",
    "ululdbwave",
    "ulw",
    "ulwave",
];

fn code_page(number: i64) -> Option<&'static Encoding> {
    let label = match number {
        0 => "windows-1252",
        866 => "ibm866",
        65001 => "utf-8",
        932 => "shift_jis",
        936 => "gbk",
        949 => "euc-kr",
        950 => "big5",
        874 => "windows-874",
        10000 => "macintosh",
        10007 => "x-mac-cyrillic",
        54936 => "gb18030",
        number => return Encoding::for_label(format!("windows-{number}").as_bytes()),
    };
    Encoding::for_label(label.as_bytes())
}

fn character_set(number: i64) -> Option<&'static Encoding> {
    let label = match number {
        0 => "windows-1252",
        77 => "macintosh",
        89 => "x-mac-cyrillic",
        128 => "shift_jis",
        129 => "euc-kr",
        134 => "gbk",
        136 => "big5",
        161 => "windows-1253",
        162 => "windows-1254",
        163 => "windows-1258",
        177 => "windows-1255",
        178 => "windows-1256",
        186 => "windows-1257",
        204 => "windows-1251",
        222 => "windows-874",
        238 => "windows-1250",
        255 => "ibm866",
        _ => return None,
    };
    Encoding::for_label(label.as_bytes())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Raised {
    Above,
    Below,
}

/// What a group sets, given back when it closes.
#[derive(Clone)]
struct State {
    skip: bool,
    row_properties: bool,
    deleted: bool,
    hidden: bool,
    in_table: bool,
    page_before: bool,
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    raised: Option<Raised>,
    /// How many characters after a `\u` stand for it in older readers.
    fallback: usize,
    font: i64,
    font_table: bool,
    font_file: bool,
    encoding: &'static Encoding,
}

struct Note {
    depth: usize,
    /// The page's text up to the note.
    page: String,
}

struct Reader<'a> {
    source: &'a [u8],
    at: usize,
    state: State,
    stack: Vec<State>,
    /// A font's `\cpg`, else its `\fcharset`, encodes the bytes written in it.
    fonts: HashMap<i64, &'static Encoding>,
    default_font: i64,
    html: String,
    run: String,
    bytes: Vec<u8>,
    pages: Vec<DocumentPage>,
    written: usize,
    notes: Vec<String>,
    note_count: usize,
    note: Option<Note>,
    /// Characters still to skip after a `\u`.
    skip: usize,
    started: bool,
    row_end: Option<usize>,
}

pub fn pages(source: &[u8]) -> Result<Vec<DocumentPage>, Failure> {
    if !source.starts_with(b"{\\rtf") {
        return Err(Failure::RtfInvalid);
    }
    let mut reader = Reader {
        source,
        at: 0,
        state: State {
            skip: false,
            row_properties: false,
            deleted: false,
            hidden: false,
            in_table: false,
            page_before: false,
            bold: false,
            italic: false,
            underline: false,
            strike: false,
            raised: None,
            fallback: 1,
            font: 0,
            font_table: false,
            font_file: false,
            encoding: WINDOWS_1252,
        },
        stack: Vec::new(),
        fonts: HashMap::new(),
        default_font: 0,
        html: String::new(),
        run: String::new(),
        bytes: Vec::new(),
        pages: Vec::new(),
        written: 0,
        notes: Vec::new(),
        note_count: 0,
        note: None,
        skip: 0,
        started: false,
        row_end: None,
    };
    reader.read()?;
    Ok(reader.pages)
}

impl Reader<'_> {
    fn read(&mut self) -> Result<(), Failure> {
        while let Some(byte) = self.source.get(self.at).copied() {
            self.at += 1;
            match byte {
                b'{' => {
                    self.flush()?;
                    self.skip = 0;
                    self.enter()?;
                    let header = follows(&self.source[self.at..], &["*", "nesttableprops"]);
                    self.state.row_properties = !self.state.skip && header.is_some();
                }
                b'}' => self.leave()?,
                b'\\' => self.control()?,
                b'\r' | b'\n' => {}
                byte => self.byte(byte)?,
            }
        }
        if !self.stack.is_empty() {
            return Err(Failure::RtfDamaged);
        }
        self.flush()?;
        if !self.html.is_empty() || !self.notes.is_empty() || self.pages.is_empty() {
            self.finish_page()?;
        }
        Ok(())
    }

    fn enter(&mut self) -> Result<(), Failure> {
        if self.stack.len() > MAX_DEPTH {
            return Err(Failure::RtfTooDeep);
        }
        self.stack.push(self.state.clone());
        Ok(())
    }

    fn leave(&mut self) -> Result<(), Failure> {
        self.flush()?;
        self.skip = 0;
        if self
            .note
            .as_ref()
            .is_some_and(|note| note.depth == self.stack.len())
            && let Some(note) = self.note.take()
        {
            let html = std::mem::replace(&mut self.html, note.page);
            self.written += html.len();
            self.notes.push(format!("<p>{html}</p>"));
        }
        self.state = self.stack.pop().ok_or(Failure::RtfDamaged)?;
        Ok(())
    }

    fn is_hidden(&self) -> bool {
        self.state.skip || self.state.deleted || self.state.hidden
    }

    fn finish_page(&mut self) -> Result<(), Failure> {
        if self.pages.len() >= MAX_PAGES {
            return Err(Failure::RtfTooManyPages);
        }
        let html = std::mem::take(&mut self.html);
        self.written += html.len();
        let mut blocks = Vec::new();
        let mut rest = html.as_str();
        while !rest.is_empty() {
            let cut = rest.match_indices("<br>").nth(LINES - 1);
            let (piece, after) = match cut {
                Some((at, _)) => (&rest[..at], &rest[at + 4..]),
                None => (rest, ""),
            };
            // The break the cut took away no longer keeps an empty line above it open.
            let piece = if cut.is_some() && piece.ends_with("<br>") {
                format!("{piece}\u{a0}")
            } else {
                piece.to_owned()
            };
            blocks.push(format!("<p>{piece}</p>"));
            rest = after;
        }
        let mut page = DocumentPage {
            title: None,
            pieces: blocks,
        };
        if !self.notes.is_empty() {
            let mut notes = vec!["<hr>".to_owned()];
            notes.append(&mut self.notes);
            page.pieces.extend(document::page(None, notes).pieces);
        }
        self.pages.push(page);
        self.row_end = None;
        Ok(())
    }

    /// `\pagebb` lasts until `\pard`, so a paragraph that still has it when its first text comes
    /// starts a page.
    fn start_paragraph(&mut self) -> Result<(), Failure> {
        if self.started || self.note.is_some() {
            return Ok(());
        }
        self.started = true;
        if !self.html.is_empty() && self.state.page_before {
            self.finish_page()?;
        }
        Ok(())
    }

    fn end_paragraph(&mut self) {
        if self.note.is_none() {
            self.started = false;
        }
    }

    /// A table cell's lines share its column, so the row stays on one line.
    fn break_line(&mut self) {
        let line = if self.state.in_table { " " } else { "<br>" };
        self.html.push_str(line);
    }

    fn decode(&mut self) {
        if self.bytes.is_empty() {
            return;
        }
        let font = self.fonts.get(&self.state.font).copied();
        let encoding = font.unwrap_or(self.state.encoding);
        let (text, _) = encoding.decode_without_bom_handling(&self.bytes);
        if encoding == X_MAC_CYRILLIC {
            // Code page 10007 differs from the encoding of that name in three places.
            let text = text.replace('Ґ', "¢").replace('ґ', "∂").replace('€', "¤");
            document::escape(&text, &mut self.run);
        } else {
            document::escape(&text, &mut self.run);
        }
        self.bytes.clear();
    }

    fn bounded(&self) -> Result<(), Failure> {
        if self.written + self.html.len() + self.run.len() > MAX_TEXT {
            return Err(Failure::RtfTooMuchContent);
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Failure> {
        self.decode();
        self.bounded()?;
        if self.run.is_empty() {
            return Ok(());
        }
        let run = keep_spaces(&std::mem::take(&mut self.run), &self.html);
        let raised = self.state.raised;
        let tags = [
            ("sup", raised == Some(Raised::Above)),
            ("sub", raised == Some(Raised::Below)),
            ("s", self.state.strike),
            ("u", self.state.underline),
            ("em", self.state.italic),
            ("strong", self.state.bold),
        ];
        let tags = tags.iter().filter(|(_, on)| *on).map(|(tag, _)| tag);
        for tag in tags.clone() {
            self.html.push_str(&format!("<{tag}>"));
        }
        self.html.push_str(&run);
        for tag in tags.rev() {
            self.html.push_str(&format!("</{tag}>"));
        }
        Ok(())
    }

    fn emit(&mut self, char: char, hidden: bool) -> Result<(), Failure> {
        if self.skip > 0 {
            self.skip -= 1;
            return Ok(());
        }
        if hidden {
            return Ok(());
        }
        self.start_paragraph()?;
        self.decode();
        document::escape(char.encode_utf8(&mut [0; 4]), &mut self.run);
        self.bounded()
    }

    fn byte(&mut self, byte: u8) -> Result<(), Failure> {
        if self.skip > 0 {
            self.skip -= 1;
        } else if !self.is_hidden() {
            self.start_paragraph()?;
            self.bytes.push(byte);
        }
        Ok(())
    }

    /// What follows a backslash.
    fn control(&mut self) -> Result<(), Failure> {
        let rest = &self.source[self.at..];
        let Some(next) = rest.first().copied() else {
            return Ok(());
        };
        if next == b'\'' {
            let hex = rest.get(1..3).and_then(|hex| std::str::from_utf8(hex).ok());
            let hex = hex.filter(|hex| hex.bytes().all(|byte| byte.is_ascii_hexdigit()));
            let byte = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok());
            self.at += 3;
            return self.byte(byte.ok_or(Failure::RtfByteEscape)?);
        }
        let letters = rest.iter().take_while(|b| b.is_ascii_alphabetic()).count();
        let word = std::str::from_utf8(&rest[..letters]).unwrap_or_default();
        let signed = usize::from(rest.get(letters) == Some(&b'-'));
        let digits = rest[letters + signed..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        let number = (digits > 0).then(|| &rest[letters..letters + signed + digits]);
        // A character written as two `\u` words stays in one run.
        if self.skip == 0 && !(matches!(word, "u" | "uc") && number.is_some()) {
            self.flush()?;
        }
        if letters == 0 {
            self.at += 1;
            return self.symbol(next);
        }
        let mut length = letters + if number.is_some() { signed + digits } else { 0 };
        length += usize::from(rest.get(length) == Some(&b' '));
        self.at += length;
        let number = number.and_then(|number| std::str::from_utf8(number).ok());
        let number = number.map_or(1, |number| number.parse::<i64>().unwrap_or(i64::MAX));
        if word == "bin" {
            let skipped = usize::try_from(number).ok();
            let end = skipped.and_then(|skipped| self.at.checked_add(skipped));
            let end = end.filter(|end| *end <= self.source.len());
            self.at = end.ok_or(Failure::RtfBinaryData)?;
        }
        if self.skip > 0 {
            self.skip -= 1;
            return Ok(());
        }
        if self.format(word, number)? {
            return Ok(());
        }
        self.structure(word, number)
    }

    fn symbol(&mut self, symbol: u8) -> Result<(), Failure> {
        match symbol {
            b'\\' | b'{' | b'}' => self.emit(symbol.into(), self.is_hidden()),
            b'*' => {
                // A text box and a footnote keep their text in an optional group.
                let rest = &self.source[self.at..];
                let kept = follows(rest, &["shpinst"]).or(follows(rest, &["footnote"]));
                self.state.skip |= kept.is_none();
                Ok(())
            }
            // A backslash before a line break is `\par`; TextEdit ends paragraphs this way.
            b'\n' | b'\r' => {
                if self.skip > 0 {
                    self.skip -= 1;
                } else if !self.is_hidden() {
                    self.start_paragraph()?;
                    self.break_line();
                    self.end_paragraph();
                }
                Ok(())
            }
            _ => self.named(std::str::from_utf8(&[symbol]).unwrap_or_default()),
        }
    }

    fn named(&mut self, name: &str) -> Result<(), Failure> {
        match CHARACTERS.iter().find(|(known, _)| *known == name) {
            Some((_, char)) => self.emit(*char, self.is_hidden()),
            None => Ok(()),
        }
    }

    /// Words that change how the text after them looks or reads; `false` for the others.
    fn format(&mut self, word: &str, number: i64) -> Result<bool, Failure> {
        let on = number != 0;
        let state = &mut self.state;
        match word {
            "fonttbl" => (state.font_table, state.skip) = (true, true),
            "deff" => {
                self.default_font = number;
                state.font = number;
            }
            "f" => state.font = number,
            "fcharset" if state.font_table => match character_set(number) {
                Some(encoding) => {
                    self.fonts.insert(state.font, encoding);
                }
                None if number == 1 => {
                    self.fonts.remove(&state.font);
                }
                None => {}
            },
            "fontfile" => state.font_file = true,
            "cpg" if state.font_table && !state.font_file => {
                if let Some(encoding) = code_page(number) {
                    self.fonts.insert(state.font, encoding);
                }
            }
            "mac" => state.encoding = MACINTOSH,
            "ansicpg" => state.encoding = code_page(number).ok_or(Failure::RtfCodePage)?,
            "b" => state.bold = on,
            "i" => state.italic = on,
            "ulnone" => state.underline = false,
            word if UNDERLINES.contains(&word) => state.underline = on,
            "strike" | "striked" => state.strike = on,
            "super" => state.raised = Some(Raised::Above),
            "sub" => state.raised = Some(Raised::Below),
            "nosupersub" => state.raised = None,
            // Raised or lowered by half points, as LibreOffice writes x² and H₂O.
            "up" => state.raised = on.then_some(Raised::Above),
            "dn" => state.raised = on.then_some(Raised::Below),
            "deleted" => state.deleted = on,
            "v" => state.hidden = on,
            "intbl" => state.in_table = true,
            "pard" => (state.in_table, state.page_before) = (false, false),
            "plain" => {
                state.deleted = false;
                state.hidden = false;
                state.bold = false;
                state.italic = false;
                state.underline = false;
                state.strike = false;
                state.raised = None;
                state.font = self.default_font;
            }
            "uc" => state.fallback = usize::try_from(number).unwrap_or(0),
            word if SKIPPED.contains(&word) => state.skip = true,
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn structure(&mut self, word: &str, number: i64) -> Result<(), Failure> {
        let hidden = self.is_hidden();
        match word {
            "upr" => {
                // An ANSI group and the same text in Unicode: only the second is read.
                if let Some(body) = self.unicode_body() {
                    self.enter()?;
                    self.at = body;
                }
            }
            "u" => {
                self.skip = 0;
                let code = if number < 0 { number + 65_536 } else { number };
                if code == 0x2028 {
                    if !hidden {
                        self.flush()?;
                        self.start_paragraph()?;
                        self.break_line();
                    }
                } else {
                    self.unit(code, hidden)?;
                }
                self.skip = self.state.fallback;
            }
            "footnote" if hidden || self.note.is_some() => self.state.skip = true,
            "footnote" => {
                self.note = Some(Note {
                    depth: self.stack.len(),
                    page: std::mem::take(&mut self.html),
                });
                self.state.in_table = false;
            }
            "chftn" if !hidden => {
                self.start_paragraph()?;
                self.note_count += usize::from(self.note.is_none());
                self.html
                    .push_str(&format!("<sup>{}</sup>", self.note_count));
            }
            "page" if !hidden && self.note.is_none() => self.finish_page()?,
            "pagebb" if self.note.is_none() => self.state.page_before = number != 0,
            "cell" | "nestcell" => self.emit('\t', self.state.skip)?,
            "nestrow" if !self.state.skip || self.state.row_properties => {
                self.html.push_str("<br>");
                self.row_end = Some(self.html.len());
            }
            "row" if !self.state.skip => {
                // A cell with only a nested table ends after that table's last line.
                let line = self.row_end.take().and_then(|end| self.html.get(end..));
                let blank = |line: &str| line.chars().all(|char| char == TAB || char == '\t');
                if line.is_some_and(blank) {
                    let length = self.html.len() - line.map_or(0, str::len);
                    self.html.truncate(length);
                } else {
                    self.html.push_str("<br>");
                }
                self.end_paragraph();
            }
            "par" | "line" if !hidden => {
                self.start_paragraph()?;
                self.break_line();
                if word == "par" {
                    self.end_paragraph();
                }
            }
            // Writers usually end the paragraph before these; a second break would add a line.
            "sect" | "column" | "page" if !hidden => {
                if !self.html.is_empty() && !self.html.ends_with("<br>") {
                    self.html.push_str("<br>");
                }
                self.end_paragraph();
            }
            _ => self.named(word)?,
        }
        Ok(())
    }

    /// A UTF-16 unit. The second half of a character follows in the next `\u` word.
    fn unit(&mut self, code: i64, hidden: bool) -> Result<(), Failure> {
        let code = u32::try_from(code).unwrap_or(0xfffd);
        if let Some(char) = char::from_u32(code) {
            return self.emit(char, hidden);
        }
        if (0xd800..0xdc00).contains(&code) {
            let rest = &self.source[self.at..];
            if let Some(low) = low_half(rest, self.state.fallback) {
                let whole = 0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00);
                return self.emit(char::from_u32(whole).unwrap_or('\u{fffd}'), hidden);
            }
            return self.emit('\u{fffd}', hidden);
        }
        // The low half was read with the high one.
        Ok(())
    }

    /// Where the text of the `{\*\ud …}` group after an `\upr` starts.
    fn unicode_body(&self) -> Option<usize> {
        let mut depth = 0;
        let mut at = self.at;
        loop {
            match self.source.get(at)? {
                b'{' => depth += 1,
                b'\\' => {
                    let rest = &self.source[at + 1..];
                    at += 1;
                    if let Some(after) = rest.strip_prefix(b"bin") {
                        let digits = after.iter().take_while(|b| b.is_ascii_digit()).count();
                        let count = std::str::from_utf8(&after[..digits]).ok()?;
                        at += 3 + digits + count.parse::<usize>().unwrap_or(0);
                    }
                }
                b'}' => {
                    depth -= 1;
                    if depth <= 0 {
                        break;
                    }
                }
                _ if depth == 0 => return None,
                _ => {}
            }
            at += 1;
        }
        let rest = &self.source[at + 1..];
        let blank = rest
            .iter()
            .take_while(|b| matches!(b, b'\r' | b'\n'))
            .count();
        let group = rest[blank..].strip_prefix(b"{")?;
        let header = follows(group, &["*", "ud"])?;
        Some(at + 1 + blank + 1 + header)
    }
}

/// Two em spaces are about as wide as a tab of eight columns.
const TAB: char = '\u{2003}';

/// Spaces as `white-space: pre-wrap` keeps them, for a reader that joins them.
fn keep_spaces(run: &str, before: &str) -> String {
    let mut out = String::with_capacity(run.len());
    let mut space = matches!(last_char(before), None | Some(' ' | '\u{a0}'));
    for char in run.chars() {
        match char {
            '\t' => out.extend([TAB, TAB]),
            ' ' if space => out.push('\u{a0}'),
            char => out.push(char),
        }
        space = char == ' ';
    }
    out
}

/// The character in front, on the same line.
fn last_char(mut html: &str) -> Option<char> {
    while html.ends_with('>') {
        let at = html.rfind('<')?;
        if &html[at..] == "<br>" {
            return None;
        }
        html = &html[..at];
    }
    html.chars().next_back()
}

/// How long the control words (and `*`) at the start of a group are, if they are these.
fn follows(source: &[u8], words: &[&str]) -> Option<usize> {
    let mut at = 0;
    for word in words {
        while matches!(source.get(at), Some(b'\r' | b'\n')) {
            at += 1;
        }
        let rest = source.get(at..)?.strip_prefix(b"\\")?;
        let rest = rest.strip_prefix(word.as_bytes())?;
        if *word != "*" && rest.first().is_some_and(u8::is_ascii_alphanumeric) {
            return None;
        }
        at += 1 + word.len();
    }
    Some(at + usize::from(source.get(at) == Some(&b' ')))
}

/// The second half of a character that takes two `\u` words, past the first one's fallback.
fn low_half(source: &[u8], fallback: usize) -> Option<u32> {
    let mut rest = source;
    for _ in 0..fallback {
        rest = match rest {
            [b'\\', b'\'', _, _, after @ ..] => after,
            [b'\\', b'u', ..] => break,
            [_, after @ ..] => after,
            [] => return None,
        };
    }
    let rest = rest.strip_prefix(b"\\u")?;
    let length = rest
        .iter()
        .take_while(|b| b.is_ascii_digit() || **b == b'-')
        .count();
    let number = std::str::from_utf8(&rest[..length]).ok()?;
    let number = number.parse::<i32>().ok()?;
    let code = u32::try_from(if number < 0 { number + 65_536 } else { number }).ok()?;
    (0xdc00..0xe000).contains(&code).then_some(code)
}

#[cfg(test)]
mod tests {
    use super::pages;
    use crate::protocol::Failure;

    fn text(source: &str) -> Vec<String> {
        let pages = pages(source.as_bytes()).expect("a page");
        pages.iter().map(|page| page.pieces.concat()).collect()
    }

    #[test]
    fn text_keeps_its_marks_characters_and_pages() {
        let source = r"{\rtf1\ansi\ansicpg1250{\fonttbl{\f0 Arial;}{\f1\fcharset204 Times;}}
{\*\generator Word;}\f0 A\b b\b0  \'bf \u322?x \u-10179?\u-8704? {\f1\'e4}\par two\page end}";
        assert_eq!(
            text(source),
            ["<p>A<strong>b</strong> ż łx 😀 д<br>two</p>", "<p>end</p>"]
        );
    }

    #[test]
    fn a_footnote_follows_its_page_and_tables_are_lines() {
        let source = r"{\rtf1 x{\super\chftn}{\footnote{\super\chftn} note}\par
\trowd\intbl a\cell b\cell\row}";
        let tab = "\u{2003}\u{2003}";
        assert_eq!(
            text(source),
            [format!(
                "<p>x<sup>1</sup><br>a{tab}b{tab}<br></p><hr><p><sup>1</sup> note</p>"
            )]
        );
    }

    #[test]
    fn broken_files_are_refused() {
        assert_eq!(pages(b"hello"), Err(Failure::RtfInvalid));
        assert_eq!(pages(b"{\\rtf1 {a}"), Err(Failure::RtfDamaged));
        assert_eq!(pages(b"{\\rtf1 \\'zz}"), Err(Failure::RtfByteEscape));
        assert_eq!(pages(b"{\\rtf1 \\bin99 a}"), Err(Failure::RtfBinaryData));
        assert_eq!(
            pages("{\\rtf1".repeat(200).as_bytes()),
            Err(Failure::RtfTooDeep)
        );
    }
}
