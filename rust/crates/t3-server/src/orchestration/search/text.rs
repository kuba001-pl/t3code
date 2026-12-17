//! A message's text as search reads it (`messageSearchIndex.ts` `decodeSearchText`, with
//! `assistantCitationsToPlainText` and `markdownLinkDestinationScanner`), the webhook token it
//! withholds, and the result snippet (`ThreadSearch.ts` `buildSearchSnippet`).

use std::sync::LazyLock;

use unicode_segmentation::UnicodeSegmentation;

use super::js::{self, U16, at, code_point_at, is_mark, is_space, u16s};

// ---- Assistant citations -----------------------------------------------------------------

const CITATION_HREF_PREFIX: &str = "t3-citation://v1/";
const MAX_TEXT_LENGTH: usize = 8_000;
const MAX_COMMENT_LENGTH: usize = 8_000;
const MAX_ID_LENGTH: usize = 4_096;
const CONTEXT_LENGTH: usize = 32;
const MAX_CITATION_HREF_LENGTH: usize =
    9 * (MAX_TEXT_LENGTH + MAX_COMMENT_LENGTH + 3 * MAX_ID_LENGTH + 2 * CONTEXT_LENGTH) + 1_000;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

struct Citation {
    text: String,
    comment: Option<String>,
}

/// `decodeURIComponent`, `None` where it throws.
fn decode_uri_component(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = String::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'%' {
            let rest = &value[index..];
            let c = rest.chars().next()?;
            out.push(c);
            index += c.len_utf8();
            continue;
        }
        let mut run = Vec::new();
        while index < bytes.len() && bytes[index] == b'%' {
            let hex = value.get(index + 1..index + 3)?;
            run.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        }
        out.push_str(std::str::from_utf8(&run).ok()?);
    }
    Some(out)
}

fn trimmed_id(value: &str) -> bool {
    let trimmed = js::trim(&u16s(value)).len();
    trimmed > 0 && trimmed <= MAX_ID_LENGTH
}

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

/// `parseAssistantCitationHref`.
fn parse_citation_href(href: &str) -> Option<Citation> {
    if !href.starts_with(CITATION_HREF_PREFIX) || utf16_len(href) > MAX_CITATION_HREF_LENGTH {
        return None;
    }
    let url = url::Url::parse(href).ok()?;
    let path = &href[CITATION_HREF_PREFIX.len()..];
    let parts: Vec<&str> = path
        .split('?')
        .next()
        .unwrap_or_default()
        .split('/')
        .collect();
    if url.scheme() != "t3-citation"
        || url.host_str() != Some("v1")
        || parts.len() != 3
        || !url.username().is_empty()
        || url.password().is_some_and(|p| !p.is_empty())
        || url.port().is_some()
        || url.fragment().is_some_and(|f| !f.is_empty())
    {
        return None;
    }
    let pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    let get = |key: &str| {
        pairs
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.clone())
    };
    let count = |key: &str| pairs.iter().filter(|(name, _)| name == key).count();
    let comment = get("comment");
    let required = ["text", "start", "end", "prefix", "suffix"];
    if pairs.len() != required.len() + usize::from(comment.is_some())
        || required.iter().any(|key| count(key) != 1)
    {
        return None;
    }
    let number = |key: &str| {
        let value = get(key).unwrap_or_default();
        let digits =
            !value.is_empty() && value.len() <= 16 && value.bytes().all(|b| b.is_ascii_digit());
        digits
            .then(|| value.parse::<u64>().ok())
            .flatten()
            .filter(|number| *number <= MAX_SAFE_INTEGER)
    };
    number("start")?;
    number("end")?;
    let ids = [
        decode_uri_component(parts[0])?,
        decode_uri_component(parts[1])?,
        decode_uri_component(parts[2])?,
    ];
    if !ids.iter().all(|id| trimmed_id(id)) {
        return None;
    }
    let text = get("text")?;
    let prefix = get("prefix")?;
    let suffix = get("suffix")?;
    let text_length = utf16_len(&text);
    if text_length == 0
        || text_length > MAX_TEXT_LENGTH
        || utf16_len(&prefix) > CONTEXT_LENGTH
        || utf16_len(&suffix) > CONTEXT_LENGTH
        || comment
            .as_deref()
            .is_some_and(|comment| utf16_len(comment) > MAX_COMMENT_LENGTH)
    {
        return None;
    }
    Some(Citation { text, comment })
}

/// `assistantCitationsToPlainText`: `[Assistant quote](t3-citation://v1/…)` reads as its quote.
fn assistant_citations_to_plain_text(prompt: &[u16]) -> U16 {
    let opener = u16s(&format!("[Assistant quote]({CITATION_HREF_PREFIX}"));
    let skip = u16s("[Assistant quote](").len();
    let limit = MAX_CITATION_HREF_LENGTH - CITATION_HREF_PREFIX.len();
    let mut out = U16::with_capacity(prompt.len());
    let mut cursor = 0;
    let mut search = 0;
    while let Some(start) = js::index_of(prompt, &opener, search) {
        let href_start = start + skip;
        let run_start = href_start + CITATION_HREF_PREFIX.len();
        let mut run_end = run_start;
        while run_end < prompt.len()
            && prompt[run_end] != u16::from(b')')
            && !is_space(Some(u32::from(prompt[run_end])))
        {
            run_end += 1;
        }
        let run = run_end - run_start;
        if run == 0 || run > limit || prompt.get(run_end) != Some(&u16::from(b')')) {
            search = start + 1;
            continue;
        }
        let end = run_end + 1;
        let href = js::string(&prompt[href_start..run_end]);
        if let Some(citation) = parse_citation_href(&href) {
            out.extend_from_slice(&prompt[cursor..start]);
            let replacement = match citation.comment {
                None => citation.text,
                Some(comment) => format!("{}\nComment: {comment}", citation.text),
            };
            out.extend(u16s(&replacement));
            cursor = end;
        }
        search = end;
    }
    out.extend_from_slice(&prompt[cursor..]);
    out
}

// ---- Markdown link destinations ----------------------------------------------------------

#[derive(Clone, Copy)]
enum Delimiter {
    /// `/[^ \t\r\n\f\v]|\n[ \t\r]*\n/g`
    Whitespace,
    /// `/\\[\\<>]|[<>\r\n]/g`
    Angle,
    /// `/\\[\\"]|"|\n[ \t\r]*\n/g` and the `'` form.
    Quote(u16),
    /// `/\\[\\()]|[()]|\n[ \t\r]*\n/g`
    Parenthesis,
}

fn blank_line_at(text: &[u16], index: usize) -> bool {
    if text.get(index) != Some(&0x0a) {
        return false;
    }
    let mut at_index = index + 1;
    while matches!(text.get(at_index), Some(0x20 | 0x09 | 0x0d)) {
        at_index += 1;
    }
    text.get(at_index) == Some(&0x0a)
}

/// The delimiter match at `index`: `Some(len)`.
fn delimiter_at(text: &[u16], index: usize, delimiter: Delimiter) -> Option<usize> {
    let unit = text[index];
    match delimiter {
        Delimiter::Whitespace => {
            if !matches!(unit, 0x20 | 0x09 | 0x0d | 0x0a | 0x0c | 0x0b) {
                Some(1)
            } else if blank_line_at(text, index) {
                Some(2)
            } else {
                None
            }
        }
        Delimiter::Angle => {
            if unit == u16::from(b'\\') && matches!(text.get(index + 1), Some(0x5c | 0x3c | 0x3e)) {
                Some(2)
            } else if matches!(unit, 0x3c | 0x3e | 0x0d | 0x0a) {
                Some(1)
            } else {
                None
            }
        }
        Delimiter::Quote(quote) => {
            if unit == u16::from(b'\\')
                && text
                    .get(index + 1)
                    .is_some_and(|next| *next == 0x5c || *next == quote)
            {
                Some(2)
            } else if unit == quote {
                Some(1)
            } else if blank_line_at(text, index) {
                Some(2)
            } else {
                None
            }
        }
        Delimiter::Parenthesis => {
            if unit == u16::from(b'\\') && matches!(text.get(index + 1), Some(0x5c | 0x28 | 0x29)) {
                Some(2)
            } else if matches!(unit, 0x28 | 0x29) {
                Some(1)
            } else if blank_line_at(text, index) {
                Some(2)
            } else {
                None
            }
        }
    }
}

/// `markdownRunEndFinder`.
struct RunEndFinder {
    delimiter: Delimiter,
    run: Option<(usize, usize)>,
}

impl RunEndFinder {
    fn new(delimiter: Delimiter) -> Self {
        Self {
            delimiter,
            run: None,
        }
    }

    fn find(&mut self, text: &[u16], start: usize) -> usize {
        if let Some((run_start, run_end)) = self.run
            && start >= run_start
            && start <= run_end
        {
            return run_end;
        }
        let mut index = start;
        let end = loop {
            if index >= text.len() {
                break text.len();
            }
            match delimiter_at(text, index, self.delimiter) {
                Some(2) if text[index] == u16::from(b'\\') => index += 2,
                Some(_) => break index,
                None => index += 1,
            }
        };
        self.run = Some((start, end));
        end
    }
}

/// `markdownLinkTailScanner`.
struct TailScanner {
    whitespace: RunEndFinder,
    double_quote: RunEndFinder,
    single_quote: RunEndFinder,
    parenthesis: RunEndFinder,
    title_whitespace: RunEndFinder,
}

impl TailScanner {
    fn new() -> Self {
        Self {
            whitespace: RunEndFinder::new(Delimiter::Whitespace),
            double_quote: RunEndFinder::new(Delimiter::Quote(u16::from(b'"'))),
            single_quote: RunEndFinder::new(Delimiter::Quote(u16::from(b'\''))),
            parenthesis: RunEndFinder::new(Delimiter::Parenthesis),
            title_whitespace: RunEndFinder::new(Delimiter::Whitespace),
        }
    }

    fn scan(&mut self, text: &[u16], start: usize) -> Option<usize> {
        let end = self.whitespace.find(text, start);
        let quote = text.get(end).copied();
        if quote == Some(u16::from(b')')) {
            return Some(end + 1);
        }
        let quote = quote.filter(|quote| matches!(quote, 0x22 | 0x27 | 0x28))?;
        if end == start {
            return None;
        }
        let finder = match quote {
            0x22 => &mut self.double_quote,
            0x27 => &mut self.single_quote,
            _ => &mut self.parenthesis,
        };
        let quote_end = finder.find(text, end + 1);
        let closer = if quote == 0x28 { 0x29 } else { quote };
        if text.get(quote_end) != Some(&closer) {
            return None;
        }
        let close = self.title_whitespace.find(text, quote_end + 1);
        (text.get(close) == Some(&u16::from(b')'))).then_some(close + 1)
    }
}

const MAX_BARE_DESTINATION_PAREN_DEPTH: usize = 32;

/// `bareMarkdownLinkDestinationEnd`.
fn bare_destination_end(text: &[u16], start: usize) -> Option<usize> {
    let is_delimiter = |unit: u16| matches!(unit, 0x01..=0x20 | 0x7f | 0x28 | 0x29 | 0x5c);
    let mut depth = 0;
    let mut index = start;
    loop {
        while index < text.len() && !is_delimiter(text[index]) {
            index += 1;
        }
        let unit = text.get(index).copied();
        match unit {
            Some(0x5c) => {
                if matches!(text.get(index + 1), Some(0x28 | 0x29 | 0x5c)) {
                    index += 2;
                } else {
                    index += 1;
                }
            }
            Some(0x28) => {
                if depth == MAX_BARE_DESTINATION_PAREN_DEPTH {
                    return None;
                }
                depth += 1;
                index += 1;
            }
            Some(0x29) if depth > 0 => {
                depth -= 1;
                index += 1;
            }
            _ => return (depth == 0).then_some(index),
        }
    }
}

struct Destination {
    href_start: usize,
    href_end: usize,
    end: usize,
}

/// `markdownLinkDestinationScanner`.
struct DestinationScanner {
    whitespace: RunEndFinder,
    angle: RunEndFinder,
    angle_tail: TailScanner,
    bare_tail: TailScanner,
}

impl DestinationScanner {
    fn new() -> Self {
        Self {
            whitespace: RunEndFinder::new(Delimiter::Whitespace),
            angle: RunEndFinder::new(Delimiter::Angle),
            angle_tail: TailScanner::new(),
            bare_tail: TailScanner::new(),
        }
    }

    fn scan(&mut self, text: &[u16], start: usize) -> Option<Destination> {
        if text.get(start) != Some(&u16::from(b'(')) {
            return None;
        }
        let href_start = self.whitespace.find(text, start + 1);
        if text.get(href_start) == Some(&u16::from(b'<')) {
            let href_end = self.angle.find(text, href_start + 1);
            if href_end > href_start + 1
                && text.get(href_end) == Some(&u16::from(b'>'))
                && let Some(end) = self.angle_tail.scan(text, href_end + 1)
            {
                return Some(Destination {
                    href_start: href_start + 1,
                    href_end,
                    end,
                });
            }
        }
        let href_end = bare_destination_end(text, href_start)?;
        let end = self.bare_tail.scan(text, href_end)?;
        Some(Destination {
            href_start,
            href_end,
            end,
        })
    }
}

// ---- decodeSearchText ---------------------------------------------------------------------

/// `decodeLinkLabel`: escapes and `&#91;`/`&#93;` as the characters they stand for.
fn decode_link_label(label: &[u16]) -> U16 {
    let is_punct =
        |unit: u16| matches!(unit, 0x21..=0x2f | 0x3a..=0x40 | 0x5b..=0x60 | 0x7b..=0x7e);
    let mut out = U16::with_capacity(label.len());
    let mut index = 0;
    while index < label.len() {
        if label[index] == u16::from(b'\\')
            && let Some(&next) = label.get(index + 1)
            && is_punct(next)
        {
            out.push(next);
            index += 2;
            continue;
        }
        if label[index..].starts_with(&u16s("&#91;")) {
            out.push(u16::from(b'['));
            index += 5;
            continue;
        }
        if label[index..].starts_with(&u16s("&#93;")) {
            out.push(u16::from(b']'));
            index += 5;
            continue;
        }
        out.push(label[index]);
        index += 1;
    }
    out
}

fn index_line_backticks(
    text: &[u16],
    start: usize,
    limit: usize,
) -> std::collections::HashMap<usize, Vec<usize>> {
    let mut runs: std::collections::HashMap<usize, Vec<usize>> = std::collections::HashMap::new();
    let mut j = start;
    while j < limit {
        let Some(found) = js::index_of(text, &[u16::from(b'`')], j).filter(|f| *f < limit) else {
            break;
        };
        let mut end = found + 1;
        while end < limit && text[end] == u16::from(b'`') {
            end += 1;
        }
        runs.entry(end - found).or_default().push(found);
        j = end;
    }
    runs
}

struct Frame {
    image: bool,
    token_index: usize,
    active: bool,
}

/// `decodeSearchText`: (plain, stored).
fn decode_search_text(text: &[u16]) -> (U16, Option<U16>) {
    let base = assistant_citations_to_plain_text(text);
    if !base.contains(&u16::from(b'[')) {
        let stored = (base != text).then(|| base.clone());
        return (base, stored);
    }
    let mut tokens: Vec<(U16, bool)> = Vec::new();
    let mut frames: Vec<Frame> = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    let mut active_links: Vec<usize> = Vec::new();
    let mut backtick_cursors: std::collections::HashMap<usize, usize> =
        std::collections::HashMap::new();
    let mut line_backticks: Option<std::collections::HashMap<usize, Vec<usize>>> = None;
    let mut scanner: Option<DestinationScanner> = None;
    let mut next_lf: isize = -2;
    let mut next_cr: isize = -2;
    let mut decoded_link = false;
    let mut slice_start = 0;
    let len = base.len();

    let current_line_end = |from: usize, next_lf: &mut isize, next_cr: &mut isize| -> usize {
        let find = |needle: u16| js::index_of(&base, &[needle], from).map_or(-1, |i| i as isize);
        if *next_lf == -2 || (*next_lf != -1 && *next_lf < from as isize) {
            *next_lf = find(0x0a);
        }
        if *next_cr == -2 || (*next_cr != -1 && *next_cr < from as isize) {
            *next_cr = find(0x0d);
        }
        if *next_lf == -1 {
            return if *next_cr == -1 {
                len
            } else {
                *next_cr as usize
            };
        }
        if *next_cr == -1 || *next_lf < *next_cr {
            *next_lf as usize
        } else {
            *next_cr as usize
        }
    };

    let mut i = 0;
    while i < len {
        let ch = base[i];
        if ch == u16::from(b'\\') && i + 1 < len && base[i + 1] != 0x0a && base[i + 1] != 0x0d {
            i += 2;
            continue;
        }
        if ch == 0x0a || ch == 0x0d {
            stack.clear();
            active_links.clear();
            line_backticks = None;
            backtick_cursors.clear();
            i += 1;
            continue;
        }
        if ch == u16::from(b'`') {
            let mut open_end = i + 1;
            while open_end < len && base[open_end] == u16::from(b'`') {
                open_end += 1;
            }
            let ticks = open_end - i;
            if line_backticks.is_none() {
                let limit = current_line_end(open_end, &mut next_lf, &mut next_cr);
                line_backticks = Some(index_line_backticks(&base, open_end, limit));
            }
            let mut close_start = None;
            if let Some(positions) = line_backticks.as_ref().and_then(|runs| runs.get(&ticks)) {
                let mut cursor = backtick_cursors.get(&ticks).copied().unwrap_or(0);
                while cursor < positions.len() && positions[cursor] < open_end {
                    cursor += 1;
                }
                if cursor < positions.len() {
                    close_start = Some(positions[cursor]);
                    cursor += 1;
                }
                backtick_cursors.insert(ticks, cursor);
            }
            if let Some(close_start) = close_start {
                let close_end = close_start + ticks;
                if i > slice_start {
                    tokens.push((base[slice_start..i].to_vec(), true));
                }
                tokens.push((base[i..close_end].to_vec(), false));
                i = close_end;
                slice_start = i;
                continue;
            }
            i = open_end;
            continue;
        }
        if ch == u16::from(b'[')
            || (ch == u16::from(b'!') && base.get(i + 1) == Some(&u16::from(b'[')))
        {
            let image = ch != u16::from(b'[');
            if i > slice_start {
                tokens.push((base[slice_start..i].to_vec(), true));
            }
            frames.push(Frame {
                image,
                token_index: tokens.len(),
                active: true,
            });
            let id = frames.len() - 1;
            stack.push(id);
            if !image {
                active_links.push(id);
            }
            let open = if image { u16s("![") } else { u16s("[") };
            i += open.len();
            tokens.push((open, true));
            slice_start = i;
            continue;
        }
        if ch == u16::from(b']') && !stack.is_empty() {
            if i > slice_start {
                tokens.push((base[slice_start..i].to_vec(), true));
            }
            let id = stack.pop().unwrap_or_default();
            if !frames[id].image && frames[id].active {
                active_links.pop();
            }
            let destination = if frames[id].active && base.get(i + 1) == Some(&u16::from(b'(')) {
                scanner
                    .get_or_insert_with(DestinationScanner::new)
                    .scan(&base, i + 1)
            } else {
                None
            };
            if let Some(destination) = destination
                && destination.end <= current_line_end(i + 1, &mut next_lf, &mut next_cr)
                && (base.get(destination.href_start) != Some(&u16::from(b'<'))
                    || base[destination.href_start..destination.href_end] == u16s("<>")[..])
            {
                let mut resolved = U16::new();
                for (token, raw) in &tokens[frames[id].token_index + 1..] {
                    if *raw {
                        let decoded = decode_link_label(token);
                        if decoded != *token {
                            decoded_link = true;
                        }
                        resolved.extend(decoded);
                    } else {
                        resolved.extend_from_slice(token);
                    }
                }
                tokens.truncate(frames[id].token_index);
                tokens.push((resolved, false));
                if !frames[id].image {
                    for ancestor in active_links.drain(..) {
                        frames[ancestor].active = false;
                    }
                }
                i = destination.end;
                slice_start = i;
                continue;
            }
            tokens.push((u16s("]"), true));
            i += 1;
            slice_start = i;
            continue;
        }
        i += 1;
    }
    if len > slice_start {
        tokens.push((base[slice_start..len].to_vec(), true));
    }
    let plain: U16 = tokens.into_iter().flat_map(|(token, _)| token).collect();
    let stored = (base != text || decoded_link).then(|| plain.clone());
    (plain, stored)
}

/// `readableSearchText`: what `search_text` stores, `None` when it is the message text.
pub fn readable_search_text(text: &str) -> Option<String> {
    decode_search_text(&u16s(text))
        .1
        .map(|units| js::string(&units))
}

/// `plainSearchText`.
pub fn plain_search_text(text: &str) -> U16 {
    decode_search_text(&u16s(text)).0
}

// ---- Webhook tokens ------------------------------------------------------------------------

static WEBHOOK_URL_TOKEN: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r#"(/(?:v1/hooks/[0-9a-f]{16}|api/hooks)/[^/\t\n\x0B\x0C\r \x{a0}\x{1680}\x{2000}-\x{200a}\x{2028}\x{2029}\x{202f}\x{205f}\x{3000}\x{feff}"'\\]+/)[A-Za-z0-9_-]+"#,
    )
    .expect("webhook token")
});

/// `withoutWebhookUrlToken`.
pub fn without_webhook_url_token(text: &str) -> String {
    WEBHOOK_URL_TOKEN
        .replace_all(text, "${1}[withheld]")
        .into_owned()
}

// ---- Snippets ------------------------------------------------------------------------------

const SNIPPET_LENGTH: usize = 240;
const SNIPPET_LEAD: usize = 24;

fn is_low_surrogate(unit: Option<u32>) -> bool {
    unit.is_some_and(|unit| (0xdc00..=0xdfff).contains(&unit))
}

/// `ATTACHED`: marks, joiners, presentation selectors and skin tones.
fn attached(text: &[u16], start: usize) -> bool {
    let end = (start + 2).min(text.len());
    code_point_at(&text[..end], start)
        .is_some_and(|cp| is_mark(cp) || (0x1f3fb..=0x1f3ff).contains(&cp) || cp == 0x200d)
}

fn is_simple_grapheme(unit: Option<u32>) -> bool {
    unit.is_some_and(|code| {
        code < 0x80 || (0x30a0..=0x30ff).contains(&code) || (0x4e00..=0x9fff).contains(&code)
    })
}

fn has_simple_graphemes_around(text: &[u16], index: usize) -> bool {
    is_simple_grapheme(at(text, index as isize - 1)) && is_simple_grapheme(at(text, index as isize))
}

/// `Intl.Segmenter` grapheme `containing(index)`: (start, length) in units.
fn grapheme_containing(text: &[u16], index: usize) -> Option<(usize, usize)> {
    if index >= text.len() {
        return None;
    }
    let string = js::string(text);
    let mut offset = 0;
    for grapheme in string.graphemes(true) {
        let length = grapheme.encode_utf16().count();
        if index < offset + length {
            return Some((offset, length));
        }
        offset += length;
    }
    None
}

/// `sliceWithoutMarks`.
fn slice_without_marks(text: &[u16], start: usize, end: usize) -> U16 {
    let from = [
        js::last_index_of(text, &u16s("\n\n"), start),
        js::last_index_of(text, &u16s("\n\r\n"), start),
    ]
    .into_iter()
    .flatten()
    .max()
    .unwrap_or(0);
    let search_from = end.saturating_sub(1);
    let breaks = [
        js::index_of(text, &u16s("\n\n"), search_from),
        js::index_of(text, &u16s("\n\r\n"), search_from),
    ];
    let to = end.max(breaks.into_iter().flatten().fold(text.len(), usize::min));
    let context = &text[from..to.min(text.len())];
    // `/`+|\*\*|\n[^\S\n]*\n/g`
    let mut marks: Vec<(usize, U16)> = Vec::new();
    let mut index = 0;
    while index < context.len() {
        let unit = context[index];
        if unit == u16::from(b'`') {
            let mut end_run = index + 1;
            while end_run < context.len() && context[end_run] == u16::from(b'`') {
                end_run += 1;
            }
            marks.push((index, context[index..end_run].to_vec()));
            index = end_run;
        } else if unit == u16::from(b'*') && context.get(index + 1) == Some(&u16::from(b'*')) {
            marks.push((index, u16s("**")));
            index += 2;
        } else if unit == 0x0a {
            let mut after = index + 1;
            while after < context.len()
                && context[after] != 0x0a
                && is_space(Some(u32::from(context[after])))
            {
                after += 1;
            }
            if context.get(after) == Some(&0x0a) {
                marks.push((index, context[index..=after].to_vec()));
                index = after + 1;
            } else {
                index += 1;
            }
        } else {
            index += 1;
        }
    }
    let starts_with = |mark: &U16, unit: u8| mark.first() == Some(&u16::from(unit));
    let mut code_closers: std::collections::HashMap<usize, usize> =
        std::collections::HashMap::new();
    let mut later_runs: std::collections::HashMap<U16, usize> = std::collections::HashMap::new();
    for index in (0..marks.len()).rev() {
        let mark = &marks[index].1;
        if starts_with(mark, b'\n') {
            later_runs.clear();
        } else if starts_with(mark, b'`') {
            if let Some(closer) = later_runs.get(mark) {
                code_closers.insert(index, *closer);
            }
            later_runs.insert(mark.clone(), index);
        }
    }
    let not_space = |unit: Option<&u16>| !is_space(Some(u32::from(*unit.unwrap_or(&0x20))));
    let mut hidden: Vec<usize> = Vec::new();
    let mut opener: Option<usize> = None;
    let mut index = 0;
    while index < marks.len() {
        let (at_index, mark) = (&marks[index].0, &marks[index].1);
        if starts_with(mark, b'\n') {
            opener = None;
        } else if starts_with(mark, b'`') {
            hidden.push(index);
            if let Some(closer) = code_closers.get(&index) {
                hidden.push(*closer);
                index = *closer;
            }
        } else if let Some(open) = opener
            && at_index
                .checked_sub(1)
                .is_some_and(|previous| not_space(context.get(previous)))
        {
            hidden.push(open);
            hidden.push(index);
            opener = None;
        } else if not_space(context.get(at_index + 2)) {
            opener = Some(index);
        }
        index += 1;
    }
    hidden.sort_unstable();
    hidden.dedup();
    let last = end - from;
    let mut cursor = start - from;
    let mut shown = U16::new();
    for index in hidden {
        let (at_index, mark) = (&marks[index].0, &marks[index].1);
        if *at_index >= last {
            break;
        }
        if at_index + mark.len() <= cursor {
            continue;
        }
        shown.extend_from_slice(&context[cursor..cursor.max(*at_index)]);
        cursor = at_index + mark.len();
    }
    shown.extend_from_slice(&context[cursor.min(last)..last]);
    shown
}

/// `buildSearchSnippet`.
pub fn build_search_snippet(text: &[u16], match_start: usize) -> String {
    let mut start = match_start.saturating_sub(SNIPPET_LEAD);
    let word_start = text[start..match_start]
        .iter()
        .position(|unit| is_space(Some(u32::from(*unit))));
    if start > 0
        && let Some(word_start) = word_start
    {
        start += word_start + 1;
    }
    while start < match_start
        && (is_low_surrogate(at(text, start as isize)) || attached(text, start))
    {
        start += 1;
    }
    if start > 0 && start < text.len() && !has_simple_graphemes_around(text, start) {
        let mut segment_start = start;
        while segment_start > 0 && !has_simple_graphemes_around(text, segment_start) {
            segment_start -= 1;
        }
        let segment_end = text.len().min(start + SNIPPET_LENGTH * 2);
        if let Some((index, length)) =
            grapheme_containing(&text[segment_start..segment_end], start - segment_start)
            && index < start - segment_start
        {
            let grapheme_start = segment_start + index;
            let after_grapheme = grapheme_start + length;
            if after_grapheme <= match_start {
                start = after_grapheme;
            } else if match_start - grapheme_start <= SNIPPET_LEAD {
                start = grapheme_start;
            }
        }
    }
    let mut raw_end = text.len().min(start + SNIPPET_LENGTH * 2);
    if raw_end < text.len() {
        if text[raw_end - 1] == 0x0d && text[raw_end] == 0x0a {
            raw_end += 1;
        } else if !has_simple_graphemes_around(text, raw_end) {
            let window_end = text.len().min(raw_end + SNIPPET_LENGTH);
            if let Some((index, length)) =
                grapheme_containing(&text[start..window_end], raw_end - start - 1)
            {
                raw_end = start + index + length;
            }
        }
    }
    let collapsed = js::collapse_spaces(&slice_without_marks(text, start, raw_end));
    let shown = js::trim(&collapsed);
    let mut end = shown.len().min(SNIPPET_LENGTH - 2);
    if end < shown.len() && !has_simple_graphemes_around(shown, end) {
        end = grapheme_containing(shown, end).map_or(end, |(index, _)| index);
    }
    let cut = end < shown.len() || raw_end < text.len();
    format!(
        "{}{}{}",
        if start > 0 { "…" } else { "" },
        js::string(&shown[..end]),
        if cut { "…" } else { "" }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_read_as_their_labels() {
        assert_eq!(readable_search_text("plain text"), None);
        assert_eq!(
            readable_search_text(r"see [\_\_init\_\_.py](src/__init__.py) here").as_deref(),
            Some("see __init__.py here")
        );
        assert_eq!(
            js::string(&plain_search_text("a [label](http://x.y) b")),
            "a label b"
        );
        assert_eq!(readable_search_text("a [label](http://x.y) b"), None);
        assert_eq!(
            js::string(&plain_search_text("`[x](y)` [z](w)")),
            "`[x](y)` z"
        );
    }

    #[test]
    fn citations_read_as_their_quotes() {
        let href =
            "t3-citation://v1/env/thread/msg?text=hello+world&start=0&end=11&prefix=&suffix=";
        let text = format!("look [Assistant quote]({href}) ok");
        assert_eq!(
            readable_search_text(&text).as_deref(),
            Some("look hello world ok")
        );
    }

    #[test]
    fn snippets_start_near_the_match() {
        let text = u16s(&format!("{} needle here", "word ".repeat(20)));
        let offset = js::index_of(&text, &u16s("needle"), 0).unwrap();
        let snippet = build_search_snippet(&text, offset);
        assert_eq!(snippet, "…word word word word needle here");
        assert_eq!(
            build_search_snippet(&u16s("use **bold** and `code`"), 0),
            "use bold and code"
        );
    }

    #[test]
    fn webhook_tokens_are_withheld() {
        assert_eq!(
            without_webhook_url_token("https://h/api/hooks/abc/SECRET1 x"),
            "https://h/api/hooks/abc/[withheld] x"
        );
    }
}
