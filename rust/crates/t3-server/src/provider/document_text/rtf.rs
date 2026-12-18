//! RTF text (`rtf` / `rtfParts`): destinations skipped, fonts' code pages decoding their bytes,
//! `\u` with its fallback count, footnotes inline and table cells as tabs.

use std::collections::HashMap;

use encoding_rs::Encoding;

use super::{MAX_OUTPUT, Part, Sink, Stop};

const MAX_RTF_DEPTH: usize = 128;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Decoder {
    Label(&'static Encoding),
    MacCyrillic,
}

impl Decoder {
    fn decode(self, bytes: &[u8]) -> String {
        match self {
            Self::Label(encoding) => encoding.decode_without_bom_handling(bytes).0.into_owned(),
            // Microsoft CP10007 differs from the WHATWG decoder in three characters.
            Self::MacCyrillic => encoding_rs::X_MAC_CYRILLIC
                .decode_without_bom_handling(bytes)
                .0
                .replace('Ґ', "¢")
                .replace('ґ', "∂")
                .replace('€', "¤"),
        }
    }
}

fn label(name: &str) -> Decoder {
    if name == "x-mac-cyrillic" {
        return Decoder::MacCyrillic;
    }
    Decoder::Label(Encoding::for_label(name.as_bytes()).unwrap_or(encoding_rs::WINDOWS_1252))
}

fn font_code_page(value: f64) -> Option<&'static str> {
    Some(match value as i64 {
        _ if value.fract() != 0.0 || value.is_nan() => return None,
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
    })
}

fn code_page_decoder(value: f64) -> Option<Decoder> {
    if value.is_nan() || value.fract() != 0.0 {
        return None;
    }
    let name = match value as i64 {
        0 => "windows-1252".to_owned(),
        866 => "ibm866".to_owned(),
        874 => "windows-874".to_owned(),
        932 => "shift_jis".to_owned(),
        936 => "gbk".to_owned(),
        949 => "euc-kr".to_owned(),
        950 => "big5".to_owned(),
        10000 => "macintosh".to_owned(),
        10007 => "x-mac-cyrillic".to_owned(),
        54936 => "gb18030".to_owned(),
        65001 => "utf-8".to_owned(),
        n @ 1250..=1258 => format!("windows-{n}"),
        _ => return None,
    };
    Some(label(&name))
}

/// Font map keys compare like JavaScript Map keys (SameValueZero).
fn key(value: f64) -> u64 {
    if value.is_nan() {
        u64::MAX
    } else if value == 0.0 {
        0
    } else {
        value.to_bits()
    }
}

#[derive(Clone)]
struct State {
    skip: bool,
    deleted: bool,
    hidden_text: bool,
    in_table: bool,
    uc: f64,
    font: f64,
    font_table: bool,
    font_file: bool,
    decoder: Decoder,
}

fn is_letter(byte: u8) -> bool {
    byte.is_ascii_alphabetic()
}

/// `rtfGroupEnd`: the index after the brace that closes a group, skipping escaped braces and
/// `\bin` data.
fn group_end(source: &[u8], start: usize, outer_depth: usize) -> Option<usize> {
    let mut depth = outer_depth + 1;
    let mut i = start;
    while depth <= MAX_RTF_DEPTH && i < source.len() {
        match source[i] {
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                i += 1;
                depth -= 1;
                if depth == outer_depth {
                    return Some(i);
                }
            }
            b'\\' => {
                let next = source.get(i + 1).copied();
                if matches!(next, Some(b'\\' | b'{' | b'}')) {
                    i += 2;
                    continue;
                }
                let bin = source
                    .get(i + 1..i + 4)
                    .is_some_and(|word| word.eq_ignore_ascii_case(b"bin"))
                    && !source.get(i + 4).copied().is_some_and(is_letter);
                if !bin {
                    i += 1;
                    continue;
                }
                let mut j = i + 4;
                let number_start = j;
                if source.get(j) == Some(&b'-') && source.get(j + 1).is_some_and(u8::is_ascii_digit)
                {
                    j += 1;
                }
                while source.get(j).is_some_and(u8::is_ascii_digit) {
                    j += 1;
                }
                let number = std::str::from_utf8(&source[number_start..j]).unwrap_or("");
                if source.get(j) == Some(&b' ') {
                    j += 1;
                }
                let size: i64 = if number.is_empty() || number == "-" {
                    return None;
                } else {
                    match number.parse::<i64>() {
                        Ok(size) if (0..=(1i64 << 53) - 1).contains(&size) => size,
                        _ => return None,
                    }
                };
                i = j + usize::try_from(size)
                    .unwrap_or(usize::MAX - j)
                    .min(usize::MAX - j);
            }
            _ => i += 1,
        }
    }
    None
}

/// `[\r\n]*` then `text` at `at`.
fn after_newlines(source: &[u8], mut at: usize) -> usize {
    while matches!(source.get(at), Some(b'\r' | b'\n')) {
        at += 1;
    }
    at
}

/// A control word ends without a letter or a number following.
fn word_ends(source: &[u8], at: usize) -> bool {
    match source.get(at) {
        Some(c) if c.is_ascii_alphabetic() || c.is_ascii_digit() => false,
        Some(b'-') => !source.get(at + 1).is_some_and(u8::is_ascii_digit),
        _ => true,
    }
}

/// `\upr`'s `{ansi}{\*\ud{unicode}}` pair: where the Unicode body starts and its group ends.
fn unicode_destination(
    source: &[u8],
    start: usize,
    outer_depth: usize,
    verified_through: usize,
) -> Option<(usize, usize)> {
    let at = after_newlines(source, start);
    if source.get(at) != Some(&b'{') {
        return None;
    }
    let ansi_end = group_end(source, at + 1, outer_depth)?;
    let mut at = after_newlines(source, ansi_end);
    if source.get(at) != Some(&b'{') {
        return None;
    }
    at = after_newlines(source, at + 1);
    if source.get(at..at + 2) != Some(b"\\*") {
        return None;
    }
    at = after_newlines(source, at + 2);
    if source.get(at..at + 3) != Some(b"\\ud") || !word_ends(source, at + 3) {
        return None;
    }
    at += 3;
    if source.get(at) == Some(&b' ') {
        at += 1;
    }
    let body = at;
    let end = if body < verified_through {
        verified_through
    } else {
        group_end(source, body, outer_depth)?
    };
    Some((body, end))
}

/// `[\r\n]*(?:\\\*[\r\n]*)?\\footnote(?![a-zA-Z]|-?\d) ?` at `at`: where it ends.
fn footnote_start(source: &[u8], at: usize) -> Option<usize> {
    let mut at = after_newlines(source, at);
    if source.get(at..at + 2) == Some(b"\\*") {
        at = after_newlines(source, at + 2);
    }
    if source.get(at..at + 9) != Some(b"\\footnote") || !word_ends(source, at + 9) {
        return None;
    }
    at += 9;
    if source.get(at) == Some(&b' ') {
        at += 1;
    }
    Some(at)
}

/// `\*[\r\n]*\\shpinst(?![a-z])` (case-insensitive) at `at`.
fn shape_instructions(source: &[u8], at: usize) -> bool {
    if source.get(at) != Some(&b'*') {
        return false;
    }
    let at = after_newlines(source, at + 1);
    source
        .get(at..at + 8)
        .is_some_and(|word| word.eq_ignore_ascii_case(b"\\shpinst"))
        && !source.get(at + 8).copied().is_some_and(is_letter)
}

const SYMBOLS: &[(&str, &str)] = &[
    ("endash", "–"),
    ("emdash", "—"),
    ("enspace", "\u{2002}"),
    ("emspace", "\u{2003}"),
    ("qmspace", "\u{2005}"),
    ("lquote", "‘"),
    ("rquote", "’"),
    ("ldblquote", "“"),
    ("rdblquote", "”"),
    ("bullet", "•"),
    ("zwbo", "\u{200b}"),
    ("zwnbo", "\u{2060}"),
    ("zwj", "\u{200d}"),
    ("zwnj", "\u{200c}"),
    ("ltrmark", "\u{200e}"),
    ("rtlmark", "\u{200f}"),
    ("~", "\u{a0}"),
    ("_", "\u{2011}"),
    ("-", ""),
];

fn symbol(name: &str) -> Option<&'static str> {
    SYMBOLS.iter().find(|(n, _)| *n == name).map(|(_, v)| *v)
}

const SKIPPED: &[&str] = &[
    "fonttbl",
    "colortbl",
    "stylesheet",
    "info",
    "pict",
    "object",
    "fldinst",
    "sp",
    "shprslt",
    "header",
    "headerf",
    "headerl",
    "headerr",
    "footer",
    "footerf",
    "footerl",
    "footerr",
];

/// UTF-16 units from `\u`, so a surrogate pair split over two controls joins as in JavaScript.
struct Units<'a> {
    out: &'a mut dyn Sink,
    high: Option<u16>,
}

impl Units<'_> {
    fn flush_high(&mut self) -> Result<(), Stop> {
        if self.high.take().is_some() {
            self.out.put(Part::Text("\u{fffd}".into()))?;
        }
        Ok(())
    }

    fn text(&mut self, text: String) -> Result<(), Stop> {
        self.flush_high()?;
        self.out.put(Part::Text(text))
    }

    fn part(&mut self, part: Part) -> Result<(), Stop> {
        self.flush_high()?;
        self.out.put(part)
    }

    fn unit(&mut self, unit: u16) -> Result<(), Stop> {
        if (0xD800..0xDC00).contains(&unit) {
            self.flush_high()?;
            self.high = Some(unit);
            return Ok(());
        }
        if (0xDC00..0xE000).contains(&unit) {
            return match self.high.take() {
                Some(high) => self
                    .out
                    .put(Part::Text(String::from_utf16_lossy(&[high, unit]))),
                None => self.out.put(Part::Text("\u{fffd}".into())),
            };
        }
        self.flush_high()?;
        self.out.put(Part::Text(String::from_utf16_lossy(&[unit])))
    }
}

/// `rtf(source)`: the parts, with a space between text a `\nestcell` separates.
pub fn rtf(source: &[u8], out: &mut dyn Sink) -> Result<(), Stop> {
    struct Spacer<'a> {
        out: &'a mut dyn Sink,
        last: Option<char>,
        after_nested_cell: bool,
    }
    impl Sink for Spacer<'_> {
        fn put(&mut self, part: Part) -> Result<(), Stop> {
            match part {
                Part::RtfNestedCellEnd => {
                    self.after_nested_cell = true;
                    Ok(())
                }
                Part::Text(text) => {
                    let visible: String = text.chars().filter(|c| *c != '\0').collect();
                    if let Some(first) = visible.chars().next() {
                        let non_space = |c: char| !super::text::is_js_space(c) || c == '\u{feff}';
                        if self.after_nested_cell
                            && self.last.is_some_and(non_space)
                            && non_space(first)
                        {
                            self.out.put(Part::Text(" ".into()))?;
                        }
                        self.after_nested_cell = false;
                        self.last = visible.chars().last();
                    }
                    self.out.put(Part::Text(text))
                }
                other => self.out.put(other),
            }
        }
    }
    let mut spacer = Spacer {
        out,
        last: None,
        after_nested_cell: false,
    };
    let mut units = Units {
        out: &mut spacer,
        high: None,
    };
    let result = rtf_parts(source, &mut units);
    let flushed = units.flush_high();
    result.and(flushed)
}

fn rtf_parts(source: &[u8], out: &mut Units<'_>) -> Result<(), Stop> {
    if !source.starts_with(b"{\\rtf") {
        return Err(Stop::Fail("Invalid RTF document".into()));
    }
    let ansi = label("windows-1252");
    let mut state = State {
        skip: false,
        deleted: false,
        hidden_text: false,
        in_table: false,
        uc: 1.0,
        font: 0.0,
        font_table: false,
        font_file: false,
        decoder: ansi,
    };
    let mut stack: Vec<State> = Vec::new();
    let mut fonts: HashMap<u64, Decoder> = HashMap::new();
    let mut default_font = 0.0;
    let capacity = source.len().min(MAX_OUTPUT * 4 + 4);
    let mut encoded: Vec<u8> = Vec::new();
    let mut fallback: f64 = 0.0;
    let mut verified_through = 0usize;
    let mut footnote_depth: Option<usize> = None;
    let hidden = |state: &State| state.skip || state.deleted || state.hidden_text;
    macro_rules! flush {
        () => {
            if !encoded.is_empty() {
                let decoder = fonts
                    .get(&key(state.font))
                    .copied()
                    .unwrap_or(state.decoder);
                let text = decoder.decode(&encoded);
                encoded.clear();
                out.text(text)?;
            }
        };
    }
    macro_rules! emit_byte {
        ($byte:expr) => {{
            let byte: u8 = $byte;
            if (encoded.is_empty() && byte < 128) || (!encoded.is_empty() && byte < 0x30) {
                flush!();
                out.text(char::from(byte).to_string())?;
            } else {
                if encoded.len() == capacity {
                    flush!();
                }
                encoded.push(byte);
            }
        }};
    }
    macro_rules! open_group {
        () => {{
            stack.push(state.clone());
            if stack.len() > MAX_RTF_DEPTH {
                return Err(Stop::Truncation("RTF depth limit"));
            }
        }};
    }
    let mut i = 0usize;
    while i < source.len() {
        let c = source[i];
        if c == b'{' || c == b'}' {
            flush!();
            fallback = 0.0;
        }
        if c == b'{' {
            open_group!();
            if let Some(end) = footnote_start(source, i + 1) {
                i = end - 1;
                if hidden(&state) || footnote_depth.is_some() {
                    state.skip = true;
                } else {
                    footnote_depth = Some(stack.len());
                    out.part(Part::RtfNoteStart)?;
                }
            }
        } else if c == b'}' {
            if footnote_depth == Some(stack.len()) {
                footnote_depth = None;
                out.part(Part::RtfNoteEnd)?;
            }
            if let Some(previous) = stack.pop() {
                state = previous;
            }
        } else if c == b'\\' {
            let rest = &source[(i + 1).min(source.len())..(i + 80).min(source.len())];
            let hex = rest.first() == Some(&b'\'')
                && rest.len() >= 3
                && rest[1].is_ascii_hexdigit()
                && rest[2].is_ascii_hexdigit();
            let letters = rest.iter().take_while(|b| b.is_ascii_alphabetic()).count();
            if hex {
                if fallback != 0.0 {
                    fallback -= 1.0;
                } else if !hidden(&state) {
                    let byte =
                        u8::from_str_radix(std::str::from_utf8(&rest[1..3]).unwrap_or("0"), 16)
                            .unwrap_or(0);
                    emit_byte!(byte);
                }
                i += 3;
            } else if letters > 0 {
                let control = std::str::from_utf8(&rest[..letters])
                    .unwrap_or("")
                    .to_owned();
                let mut length = letters;
                let mut digits_start = length;
                if rest.get(length) == Some(&b'-')
                    && rest.get(length + 1).is_some_and(u8::is_ascii_digit)
                {
                    length += 1;
                }
                let has_number = rest.get(length).is_some_and(u8::is_ascii_digit);
                if !has_number {
                    length = letters;
                    digits_start = letters;
                }
                while rest.get(length).is_some_and(u8::is_ascii_digit) {
                    length += 1;
                }
                let number = std::str::from_utf8(&rest[digits_start..length]).unwrap_or("");
                let value: f64 = if number.is_empty() {
                    f64::NAN
                } else {
                    number.parse().unwrap_or(f64::NAN)
                };
                if rest.get(length) == Some(&b' ') {
                    length += 1;
                }
                i += length;
                let safe = |v: f64| {
                    v.is_finite() && v.fract() == 0.0 && v.abs() <= 9_007_199_254_740_991.0
                };
                if control == "bin" {
                    if !safe(value) || value < 0.0 {
                        return Err(Stop::Fail("Invalid RTF binary length".into()));
                    }
                    i = i.saturating_add(value as usize);
                }
                if fallback != 0.0 {
                    fallback -= 1.0;
                    i += 1;
                    continue;
                }
                flush!();
                if control == "upr" {
                    if let Some((body, end)) =
                        unicode_destination(source, i + 1, stack.len(), verified_through)
                    {
                        open_group!();
                        verified_through = end;
                        i = body;
                        continue;
                    }
                    i += 1;
                    continue;
                }
                if SKIPPED.contains(&control.as_str()) {
                    state.skip = true;
                }
                match control.as_str() {
                    "fonttbl" => state.font_table = true,
                    "fontfile" => state.font_file = true,
                    "deff" => {
                        state.font = value;
                        default_font = value;
                    }
                    "f" => {
                        state.font = value;
                        if state.font_table {
                            fonts.remove(&key(value));
                        }
                    }
                    "fcharset" if state.font_table => {
                        if value == 1.0 {
                            fonts.remove(&key(state.font));
                        } else if let Some(page) = font_code_page(value) {
                            fonts.insert(key(state.font), label(page));
                        }
                    }
                    "cpg" if state.font_table && !state.font_file => {
                        if let Some(decoder) = code_page_decoder(value) {
                            fonts.insert(key(state.font), decoder);
                        }
                    }
                    _ => {}
                }
                if control == "intbl" {
                    state.in_table = true;
                } else if control == "pard" {
                    state.in_table = false;
                }
                if control == "deleted" {
                    state.deleted = value != 0.0;
                } else if control == "v" {
                    state.hidden_text = value != 0.0;
                } else if control == "plain" {
                    state.deleted = false;
                    state.hidden_text = false;
                    state.font = default_font;
                }
                if control == "mac" {
                    state.decoder = label("macintosh");
                } else if control == "ansicpg" {
                    let Some(decoder) = code_page_decoder(value) else {
                        return Err(Stop::Fail("Unsupported RTF code page".into()));
                    };
                    state.decoder = decoder;
                } else if control == "uc" {
                    if !safe(value) || value < 0.0 {
                        return Err(Stop::Fail("Invalid RTF fallback count".into()));
                    }
                    state.uc = value;
                } else if control == "u" {
                    if !hidden(&state) {
                        let code = if value.is_nan() {
                            0.0
                        } else if value < 0.0 {
                            value + 65536.0
                        } else {
                            value
                        };
                        let unit = (code.trunc().rem_euclid(65536.0)) as u16;
                        out.unit(unit)?;
                    }
                    fallback = state.uc;
                } else if !hidden(&state)
                    && matches!(
                        control.as_str(),
                        "par" | "line" | "sect" | "page" | "column"
                    )
                {
                    let text = if state.in_table && matches!(control.as_str(), "par" | "line") {
                        " "
                    } else {
                        "\n"
                    };
                    out.text(text.into())?;
                } else if !hidden(&state) && control == "tab" {
                    out.text("\t".into())?;
                } else if !state.skip && control == "row" {
                    out.text("\n".into())?;
                } else if !state.skip && control == "cell" {
                    out.text("\t".into())?;
                } else if !state.skip && control == "nestcell" {
                    out.part(Part::RtfNestedCellEnd)?;
                } else if !hidden(&state)
                    && let Some(symbol) = symbol(&control)
                {
                    out.text(symbol.into())?;
                }
            } else {
                i += 1;
                let first = rest.first().copied();
                if fallback != 0.0 {
                    fallback -= 1.0;
                } else if !hidden(&state) && matches!(first, Some(b'\\' | b'{' | b'}')) {
                    emit_byte!(first.unwrap_or(b'\\'));
                } else {
                    flush!();
                    if first == Some(b'*') && !shape_instructions(source, i) {
                        state.skip = true;
                    } else if !hidden(&state) && matches!(first, Some(b'\n' | b'\r')) {
                        out.text(if state.in_table { " " } else { "\n" }.into())?;
                    } else if !hidden(&state)
                        && let Some(symbol) = first.and_then(|b| symbol(&char::from(b).to_string()))
                    {
                        out.text(symbol.into())?;
                    }
                }
            }
        } else if c != b'\n' && c != b'\r' {
            if fallback != 0.0 {
                fallback -= 1.0;
            } else if !hidden(&state) {
                emit_byte!(c);
            }
        }
        i += 1;
    }
    flush!();
    Ok(())
}
