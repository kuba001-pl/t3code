//! What happens to a page before a browser sees it (`htmlRender/HtmlRender.ts`,
//! `packages/shared/src/htmlRender.ts`): no size may follow the frame's height, T3's theme and
//! bridge go into its head, and local images are inlined. Pages reach 25 MiB, so every scan here
//! moves forward only.

use std::collections::HashMap;
use std::path::Path;
use std::sync::LazyLock;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::StreamExt as _;
use regex::Regex;
use tokio::io::AsyncReadExt as _;

use super::{Error, MAX_PAGE_BYTES};
use crate::host::assets::favicon::{decode_html_attribute, safe_decode_uri_component};
use crate::workspace::paths::is_network_path;

const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_REFERENCE_UNITS: usize = 2048;

const IMAGE_MIME_TYPES: [(&str, &str); 9] = [
    ("png", "image/png"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("gif", "image/gif"),
    ("webp", "image/webp"),
    ("avif", "image/avif"),
    ("svg", "image/svg+xml"),
    ("bmp", "image/bmp"),
    ("ico", "image/x-icon"),
];

fn pattern(source: &str) -> Regex {
    regex::RegexBuilder::new(source)
        .size_limit(64 << 20)
        .build()
        .expect("valid pattern")
}

fn starts_with(text: &str, at: usize, token: &str) -> bool {
    text.as_bytes()
        .get(at..at + token.len())
        .is_some_and(|found| found.eq_ignore_ascii_case(token.as_bytes()))
}

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn is_space(byte: u8) -> bool {
    byte.is_ascii_whitespace() || byte == 0x0b
}

/// Whether a tag name ends at this byte.
fn ends_name(byte: Option<&u8>) -> bool {
    byte.is_some_and(|byte| is_space(*byte) || matches!(byte, b'/' | b'>'))
}

fn find(text: &str, from: usize, token: &str) -> Option<usize> {
    text.get(from..)?.find(token).map(|at| at + from)
}

/// The end of a comment opened at `at`, or of the text when it never closes.
fn comment_end(text: &str, at: usize) -> usize {
    let body = at + 4;
    if text[body..].starts_with('>') {
        return body + 1;
    }
    if text[body..].starts_with("->") {
        return body + 2;
    }
    let mut from = body;
    while let Some(dashes) = find(text, from, "--") {
        if text[dashes + 2..].starts_with('>') {
            return dashes + 3;
        }
        if text[dashes + 2..].starts_with("!>") {
            return dashes + 4;
        }
        from = dashes + 1;
    }
    text.len()
}

/// A length measured in the frame's height at `at`. `vb` and `vmax` follow it too; `vmin` stays,
/// as the frame's width caps it.
fn viewport_length(text: &str, at: usize) -> Option<&str> {
    let bytes = text.as_bytes();
    let digits = |mut end: usize| {
        while bytes.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
        end
    };
    let mut end = at;
    if matches!(bytes.get(end), Some(b'+' | b'-')) {
        end += 1;
    }
    let whole = digits(end);
    let part = (bytes.get(whole) == Some(&b'.')).then(|| digits(whole + 1));
    end = match part {
        Some(part) if part > whole + 1 => part,
        _ if whole > end => whole,
        _ => return None,
    };
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let signed = end + 1 + usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
        let exponent = digits(signed);
        if exponent > signed {
            end = exponent;
        }
    }
    if bytes
        .get(end)
        .is_some_and(|byte| matches!(byte.to_ascii_lowercase(), b's' | b'l' | b'd'))
    {
        end += 1;
    }
    let unit = ["vh", "vb", "vmax"]
        .into_iter()
        .find(|unit| starts_with(text, end, unit))?;
    end += unit.len();
    let ends = bytes
        .get(end)
        .is_none_or(|byte| !is_word(*byte) && *byte != b'-');
    ends.then(|| &text[at..end])
}

fn begins_length(byte: u8) -> bool {
    byte.is_ascii_digit() || matches!(byte, b'+' | b'-' | b'.')
}

/// The first such length in CSS. Comments, strings and unquoted `url()` bodies are skipped whole;
/// after an escape, a quote or `/*` is plain text.
fn find_in_css(css: &str) -> Option<&str> {
    let bytes = css.as_bytes();
    let mut at = 0;
    while let Some(byte) = bytes.get(at) {
        match byte {
            b'\\' => {
                at += 1 + css[at + 1..].chars().next().map_or(0, char::len_utf8);
                while bytes.get(at).is_some_and(|b| is_word(*b) || *b == b'-') {
                    at += 1;
                }
            }
            b'u' | b'U'
                if starts_with(css, at, "url(")
                    && !css[at + 4..].trim_start().starts_with(['"', '\'']) =>
            {
                at = find(css, at + 4, ")").map_or(bytes.len(), |end| end + 1);
            }
            b'/' if css[at..].starts_with("/*") => {
                at = find(css, at + 2, "*/").map_or(bytes.len(), |end| end + 2);
            }
            b'"' | b'\'' => {
                let quote = *byte;
                at += 1;
                while let Some(byte) = bytes.get(at) {
                    match byte {
                        b'\\' if css[at + 1..].starts_with("\r\n") => at += 3,
                        b'\\' => at += 1 + css[at + 1..].chars().next().map_or(0, char::len_utf8),
                        b'\r' | b'\n' | b'\x0c' => break,
                        _ => {
                            at += 1;
                            if *byte == quote {
                                break;
                            }
                        }
                    }
                }
            }
            _ => {
                if begins_length(*byte)
                    && !(at > 0
                        && (is_word(bytes[at - 1])
                            || matches!(bytes[at - 1], b'.' | b'+' | b'\\' | b'-')))
                    && let Some(found) = viewport_length(css, at)
                {
                    return Some(found);
                }
                at += 1;
            }
        }
    }
    None
}

/// Scripts hold their own quotes, so what they write is not read as CSS strings. Base64 runs that
/// happen to contain "1vh" and names such as `.h-100vmax` do not count.
fn find_in_script_text(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    (0..bytes.len())
        .filter(|at| {
            begins_length(bytes[*at])
                && !(*at > 0
                    && (is_word(bytes[*at - 1])
                        || matches!(bytes[*at - 1], b'.' | b'+' | b'/' | b'\\' | b'-')))
        })
        .find_map(|at| viewport_length(text, at))
}

fn find_in_style_attributes(tag: &str) -> Option<String> {
    // Other attributes' quoted values are skipped, such as a title that mentions style=.
    static STYLE: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r#"(?i)\sstyle\s*=\s*(?:"([^"]*)(?:"|$)|'([^']*)(?:'|$)|([^\s>]+))|=\s*(?:"[^"]*(?:"|$)|'[^']*(?:'|$)|[^\s>]*)"#,
        )
    });
    STYLE.captures_iter(tag).find_map(|found| {
        let css = (1..=3).find_map(|group| found.get(group))?;
        find_in_css(&decode_html_attribute(css.as_str(), true)).map(str::to_owned)
    })
}

/// A script is not markup, so any style block or attribute it spells out counts.
fn find_in_script(script: &str) -> Option<&str> {
    static STYLE: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r#"(?i)<!--[\s\S]*?(?:-->|$)|<style(?:[\s/][^>]*(?:>|$)|>)([\s\S]*?)(?:</style\s*>|$)|\sstyle\s*=\s*(?:"([^"]*)(?:"|$)|'([^']*)(?:'|$)|([^\s>]+))"#,
        )
    });
    STYLE.captures_iter(script).find_map(|found| {
        let css = (1..=4).find_map(|group| found.get(group))?;
        find_in_script_text(css.as_str())
    })
}

pub fn reject_viewport_height(html: &str) -> Result<(), Error> {
    // A start tag's attributes, where a quoted value may hold `>`, as in `media="(width > 9px)"`.
    const TAG: &str = r#"(?:=[\t\n\f\r ]*(?:"[^"]*(?:"|$)|'[^']*(?:'|$)|[^\s>]*)|[^>])*"#;
    static SOURCES: LazyLock<Regex> = LazyLock::new(|| {
        pattern(&format!(
            r"(?i)<!--(?:-?>|[\s\S]*?(?:--!?>|$))|<script(?:([\s/]{TAG})(?:>|$)|>)(?P<script>[\s\S]*?)(?:</script\s*>|$)|<style(?:[\s/]{TAG}(?:>|$)|>)(?P<sheet>[\s\S]*?)(?:</style\s*>|$)|<[a-z](?P<tag>{TAG})"
        ))
    });
    let found = SOURCES.captures_iter(html).find_map(|source| {
        if let Some(script) = source.name("script") {
            let tag = source.get(1).map_or("", |tag| tag.as_str());
            return find_in_style_attributes(tag)
                .or_else(|| find_in_script(script.as_str()).map(str::to_owned));
        }
        if let Some(tag) = source.name("tag") {
            return find_in_style_attributes(tag.as_str());
        }
        find_in_css(source.name("sheet")?.as_str()).map(str::to_owned)
    });
    found.map_or(Ok(()), |found| Err(Error::ViewportHeight(found)))
}

/// Elements whose content is text, never markup.
const TEXT_ELEMENTS: [&str; 9] = [
    "script", "style", "textarea", "title", "xmp", "iframe", "noembed", "noframes", "noscript",
];

/// Overwrites with spaces, keeping every offset.
fn blank(bytes: &mut [u8], keep_lines: bool) {
    for byte in bytes {
        if !(keep_lines && matches!(byte, b'\r' | b'\n')) {
            *byte = b' ';
        }
    }
}

/// The page with everything blanked that is not markup, so none of it can receive the bootstrap.
fn markup_only(html: &str) -> String {
    let bytes = html.as_bytes();
    let mut scan = bytes.to_vec();
    let mut at = 0;
    while let Some(open) = find(html, at, "<") {
        let ends_word = |end: usize| bytes.get(end).is_none_or(|byte| !is_word(*byte));
        let name = TEXT_ELEMENTS
            .into_iter()
            .find(|name| starts_with(html, open + 1, name) && ends_word(open + 1 + name.len()));
        let end = if html[open..].starts_with("<!--") {
            comment_end(html, open)
        } else if let Some(name) = name {
            let mut from = open + 1 + name.len();
            loop {
                let Some(close) = find(html, from, "</") else {
                    break html.len();
                };
                let mut end = close + 2 + name.len();
                if starts_with(html, close + 2, name) {
                    while bytes.get(end).is_some_and(|byte| is_space(*byte)) {
                        end += 1;
                    }
                    if bytes.get(end) == Some(&b'>') {
                        break end + 1;
                    }
                }
                from = close + 2;
            }
        } else if starts_with(html, open + 1, "plaintext") && ends_word(open + 10) {
            html.len()
        } else {
            at = open + 1;
            continue;
        };
        blank(&mut scan[open..end], false);
        at = end;
    }
    static TEMPLATE: LazyLock<Regex> =
        LazyLock::new(|| pattern(r#"(?i)<(/?)template(?:\s(?:[^"'<>]|"[^"]*"|'[^']*')*)?/?>"#));
    let text = String::from_utf8(scan).unwrap_or_default();
    let (mut depth, mut start, mut blanked) = (0, 0, Vec::new());
    for found in TEMPLATE.captures_iter(&text) {
        let whole = found.get(0).expect("the match");
        if found[1].is_empty() {
            if depth == 0 {
                start = whole.start();
            }
            depth += 1;
        } else if depth > 0 {
            depth -= 1;
            if depth == 0 {
                blanked.push(start..whole.end());
            }
        }
    }
    if depth > 0 {
        blanked.push(start..text.len());
    }
    let mut scan = text.into_bytes();
    for range in blanked {
        blank(&mut scan[range], false);
    }
    String::from_utf8(scan).unwrap_or_default()
}

fn has_viewport_meta(markup: &str) -> bool {
    static META: LazyLock<Regex> =
        LazyLock::new(|| pattern(r#"(?i)<meta([\s/](?:[^"'<>]|"[^"]*"|'[^']*')*)>"#));
    static ATTRIBUTE: LazyLock<Regex> =
        LazyLock::new(|| pattern(r#"([^\s"'/<=>]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+)))?"#));
    META.captures_iter(markup).any(|meta| {
        ATTRIBUTE
            .captures_iter(meta.get(1).map_or("", |attributes| attributes.as_str()))
            .find(|attribute| attribute[1].eq_ignore_ascii_case("name"))
            .and_then(|attribute| (2..=4).find_map(|group| attribute.get(group)))
            .is_some_and(|value| value.as_str().eq_ignore_ascii_case("viewport"))
    })
}

/// Puts T3's theme and its bridge to the frame into the page's head.
pub fn inject_bootstrap(html: &str) -> String {
    /// The style and script every page gets, as `htmlRender.ts` builds them.
    const BOOTSTRAP: &str = include_str!("../../assets/html-render/bootstrap.html");
    static CHARSET: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)<meta\s[^<>]*charset"));
    static HEAD: LazyLock<Regex> =
        LazyLock::new(|| pattern(r#"(?i)<head(?:\s(?:[^"'<>]|"[^"]*"|'[^']*')*)?>"#));
    static HTML: LazyLock<Regex> =
        LazyLock::new(|| pattern(r#"(?i)<html(?:\s(?:[^"'<>]|"[^"]*"|'[^']*')*)?>"#));
    static DOCTYPE: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?i)^\s*<!doctype[^>]*>"));

    let scan = markup_only(html);
    let start = scan
        .char_indices()
        .nth(4096)
        .map_or(&*scan, |(end, _)| &scan[..end]);
    let charset = if CHARSET.is_match(start) {
        ""
    } else {
        "<meta charset=\"utf-8\">"
    };
    let viewport = if has_viewport_meta(&scan) {
        ""
    } else {
        "<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">"
    };
    let markup = [charset, viewport, BOOTSTRAP.trim_end_matches('\n')].concat();
    if let Some(head) = HEAD.find(&scan) {
        let (before, after) = html.split_at(head.end());
        return [before, &markup, after].concat();
    }
    let place = HTML.find(&scan).or_else(|| DOCTYPE.find(html));
    let (before, after) = place.map_or(("<!doctype html>", html), |found| {
        html.split_at(found.end())
    });
    [before, "<head>", &markup, "</head>", after].concat()
}

struct Reference {
    start: usize,
    end: usize,
    path: String,
}

/// The end of a tag whose attributes start at `at`. A `<` outside a value means it is no tag.
fn tag_end(html: &str, mut at: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    loop {
        match bytes.get(at) {
            None => return Some(at),
            Some(b'>') => return Some(at + 1),
            Some(b'<') => return None,
            Some(b'"') => at = find(html, at + 1, "\"").map_or(bytes.len(), |end| end + 1),
            Some(b'\'') => at = find(html, at + 1, "'").map_or(bytes.len(), |end| end + 1),
            Some(_) => at += 1,
        }
    }
}

struct Markup {
    start: usize,
    end: usize,
    /// Where the start tag ends, if there is one.
    tag: Option<usize>,
    /// Script, style and the like: a path in there is not an attribute's.
    text: bool,
}

fn markup_at(html: &str, open: usize) -> Option<Markup> {
    let bytes = html.as_bytes();
    let next = *bytes.get(open + 1)?;
    let whole = |end| Markup {
        start: open,
        end,
        tag: None,
        text: false,
    };
    if html[open..].starts_with("<!--") {
        return Some(whole(comment_end(html, open)));
    }
    let name = TEXT_ELEMENTS.into_iter().find(|name| {
        starts_with(html, open + 1, name) && ends_name(bytes.get(open + 1 + name.len()))
    });
    if let Some(name) = name
        && let Some(tag) = tag_end(html, open + 1 + name.len())
    {
        let mut from = tag;
        let end = loop {
            let Some(close) = find(html, from, "</") else {
                break html.len();
            };
            let after = close + 2 + name.len();
            if starts_with(html, close + 2, name)
                && ends_name(bytes.get(after))
                && let Some(end) = tag_end(html, after)
            {
                break end;
            }
            from = close + 2;
        };
        return Some(Markup {
            start: open,
            end,
            tag: Some(tag),
            text: true,
        });
    }
    if starts_with(html, open + 1, "plaintext") && ends_name(bytes.get(open + 10)) {
        return Some(whole(html.len()));
    }
    if !next.is_ascii_alphabetic() && !matches!(next, b'!' | b'/') {
        return None;
    }
    let end = tag_end(html, open + 2)?;
    Some(Markup {
        start: open,
        end,
        tag: next.is_ascii_alphabetic().then_some(end),
        text: false,
    })
}

/// Blanks the attributes that are only ever read as text, such as `title`.
fn blank_text_attributes(tag: &mut [u8]) {
    static ATTRIBUTE: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
        regex::bytes::Regex::new(
            r#"([^\s"'<>/=]+)(?:\s*=\s*("[^"]*(?:"|$)|'[^']*(?:'|$)|[^\s>]*))?"#,
        )
        .expect("valid pattern")
    });
    const TEXT: [&[u8]; 5] = [
        b"title",
        b"alt",
        b"placeholder",
        b"aria-label",
        b"aria-description",
    ];
    let values: Vec<_> = ATTRIBUTE
        .captures_iter(tag)
        .filter(|found| TEXT.iter().any(|name| found[1].eq_ignore_ascii_case(name)))
        .filter_map(|found| found.get(2).map(|value| value.range()))
        .collect();
    for value in values {
        blank(&mut tag[value], true);
    }
}

/// Where an image path that starts `text` ends, when `text` holds just that path and, for an SVG,
/// a fragment.
fn image_path(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let root = if bytes.first() == Some(&b'/') && bytes.get(1) != Some(&b'/') {
        1
    } else if bytes.first().is_some_and(u8::is_ascii_alphabetic)
        && bytes.get(1) == Some(&b':')
        && matches!(bytes.get(2), Some(b'/' | b'\\'))
    {
        3
    } else {
        return None;
    };
    let units = |text: &str| text.encode_utf16().count();
    let mut from = root;
    while let Some(dot) = find(text, from, ".") {
        if units(&text[root..dot]) > MAX_REFERENCE_UNITS {
            return None;
        }
        for (extension, _) in IMAGE_MIME_TYPES {
            let end = dot + 1 + extension.len();
            if starts_with(text, dot + 1, extension)
                && (end == text.len()
                    || (extension == "svg"
                        && bytes[end] == b'#'
                        && units(&text[end + 1..]) <= MAX_REFERENCE_UNITS))
            {
                return Some(end);
            }
        }
        from = dot + 1;
    }
    None
}

/// The local images a page names. A path in text or in an attribute like `title` is text a
/// reader sees, never an image.
fn local_images(html: &str) -> Vec<Reference> {
    let mut contexts = Vec::new();
    let mut shown = html.as_bytes().to_vec();
    let mut at = 0;
    while let Some(open) = find(html, at, "<") {
        let Some(markup) = markup_at(html, open) else {
            at = open + 1;
            continue;
        };
        at = markup.end;
        if html[open..].starts_with("<!--") {
            blank(&mut shown[open..markup.end], true);
        } else if let Some(tag) = markup.tag {
            blank_text_attributes(&mut shown[open..tag]);
        }
        contexts.push(markup);
    }
    let shown = String::from_utf8(shown).unwrap_or_default();
    let bytes = shown.as_bytes();
    // Longer runs than two full limits hold no path.
    let bounded = |from: usize, ends: &dyn Fn(u8) -> bool| {
        let limit = (from + 6 * (MAX_REFERENCE_UNITS + 8)).min(bytes.len());
        bytes[from..limit]
            .iter()
            .position(|byte| ends(*byte))
            .map(|length| from + length)
    };
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(byte) = bytes.get(at) {
        let next = match byte {
            b'"' | b'\'' | b'`' => {
                let end = bounded(at + 1, &|end| end == *byte || matches!(end, b'\r' | b'\n'));
                end.filter(|end| bytes[*end] == *byte)
                    .and_then(|end| Some((at + 1, image_path(&shown[at + 1..end])?, end + 1)))
            }
            b'u' | b'U' if starts_with(&shown, at, "url(") => {
                let rest = &shown[at + 4..];
                let start = at + 4 + rest.len() - rest.trim_start().len();
                let end = bounded(start, &|end| {
                    is_space(end) || matches!(end, b'"' | b'\'' | b'`' | b'(' | b')')
                });
                end.and_then(|end| {
                    let rest = &shown[end..];
                    let close = end + rest.len() - rest.trim_start().len();
                    (bytes.get(close) == Some(&b')')).then_some(())?;
                    Some((start, image_path(&shown[start..end])?, close + 1))
                })
            }
            _ => None,
        };
        let Some((start, length, after)) = next else {
            at += 1;
            continue;
        };
        found.push((start, start + length));
        at = after;
    }
    let mut contexts = contexts.into_iter().peekable();
    found
        .into_iter()
        .filter_map(|(start, end)| {
            while contexts.next_if(|context| context.end <= start).is_some() {}
            let context = contexts.peek().filter(|context| context.start <= start)?;
            let raw = &html[start..end];
            let path = if !context.text && context.tag.is_some() && end <= context.end {
                decode_html_attribute(raw, true)
            } else {
                raw.to_owned()
            };
            let becomes_network = path != raw && is_network_path(&path);
            (!becomes_network).then_some(Reference { start, end, path })
        })
        .collect()
}

/// The files a reference may mean: the path as written, then with its percent escapes decoded.
fn candidates(reference: &str) -> Vec<String> {
    let windows = reference.as_bytes().get(1) == Some(&b':');
    // Inside a JS string a Windows path's backslashes are escaped.
    let literal = if windows {
        reference.replace("\\\\", "\\")
    } else {
        reference.to_owned()
    };
    let decoded = safe_decode_uri_component(&literal);
    if decoded != literal && !decoded.contains('\0') && !is_network_path(&decoded) {
        vec![literal, decoded]
    } else {
        vec![literal]
    }
}

fn data_uri_prefix(path: &str) -> String {
    let extension = path.rsplit('.').next().unwrap_or(path).to_ascii_lowercase();
    let mime = IMAGE_MIME_TYPES
        .iter()
        .find(|(known, _)| *known == extension)
        .map_or("application/octet-stream", |(_, mime)| mime);
    format!("data:{mime};base64,")
}

/// Judged by its bytes, so a renamed file or a symlink cannot put a secret into a page.
fn is_image(bytes: &[u8]) -> bool {
    let at = |from: usize, text: &[u8]| bytes.get(from..from + text.len()) == Some(text);
    let picture = at(0, b"\x89PNG")
        || at(0, b"\xff\xd8\xff")
        || at(0, b"GIF8")
        || at(0, b"\0\0\x01\0")
        || (at(0, b"BM") && at(6, b"\0\0\0\0"))
        || (at(0, b"RIFF") && at(8, b"WEBP"))
        || (at(4, b"ftyp")
            && [&b"avif"[..], b"avis", b"mif1"]
                .iter()
                .any(|kind| at(8, kind)));
    picture || has_svg_root(&String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]))
}

fn has_svg_root(text: &str) -> bool {
    let after = |from: usize, token: &str| find(text, from, token).map(|at| at + token.len());
    let mut next = Some(0);
    while let Some(from) = next {
        let rest = text[from..].trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
        let at = text.len() - rest.len();
        next = if rest.starts_with("<?") {
            after(at + 2, "?>")
        } else if rest.starts_with("<!--") {
            after(at + 4, "-->")
        } else if starts_with(text, at, "<!doctype") {
            after_doctype(text, at + 9)
        } else {
            // XML names are case-sensitive, and only these characters can end one here.
            return rest
                .strip_prefix("<svg")
                .is_some_and(|rest| rest.starts_with([' ', '\t', '\r', '\n', '/', '>']));
        };
    }
    false
}

fn after_doctype(text: &str, mut at: usize) -> Option<usize> {
    let after = |from: usize, token: &str| find(text, from, token).map(|at| at + token.len());
    let mut in_subset = false;
    while let Some(next) = text[at..].chars().next() {
        at = match next {
            '"' => after(at + 1, "\"")?,
            '\'' => after(at + 1, "'")?,
            _ if in_subset && text[at..].starts_with("<!--") => after(at + 4, "-->")?,
            _ if in_subset && text[at..].starts_with("<?") => after(at + 2, "?>")?,
            '>' if !in_subset => return Some(at + 1),
            _ => {
                in_subset = match next {
                    '[' => true,
                    ']' => false,
                    _ => in_subset,
                };
                at + next.len_utf8()
            }
        };
    }
    None
}

pub struct Inlined {
    pub html: String,
    pub missing: Vec<String>,
}

struct Image {
    path: String,
    file: Option<(String, u64)>,
}

const fn encoded(bytes: u64) -> u64 {
    bytes.div_ceil(3) * 4
}

/// Replaces the local images a page names with their contents, when the caller may have files
/// read for it.
pub async fn inline_local_images(html: &str, local_images_allowed: bool) -> Result<Inlined, Error> {
    let references = local_images(html);
    let mut paths: Vec<String> = Vec::new();
    for reference in &references {
        if !paths.contains(&reference.path) {
            paths.push(reference.path.clone());
        }
    }
    if !local_images_allowed && !paths.is_empty() {
        return Err(Error::LocalImagesDenied(paths));
    }
    let located = paths.into_iter().map(|path| async move {
        for candidate in candidates(&path) {
            if let Ok(info) = tokio::fs::metadata(Path::new(&candidate)).await
                && info.is_file()
            {
                let file = Some((candidate, info.len()));
                return Image { path, file };
            }
        }
        Image { path, file: None }
    });
    let images: Vec<Image> = futures_util::stream::iter(located.collect::<Vec<_>>())
        .buffered(8)
        .collect()
        .await;
    for image in &images {
        if let Some((_, size)) = &image.file
            && *size > MAX_IMAGE_BYTES
        {
            return Err(Error::ImageTooLarge(image.path.clone(), *size));
        }
    }
    let sizes: HashMap<&str, u64> = images
        .iter()
        .filter_map(|image| Some((image.path.as_str(), image.file.as_ref()?.1)))
        .collect();
    let mut total = html.len() as u64;
    for reference in &references {
        if let Some(size) = sizes.get(reference.path.as_str()) {
            let named = (reference.end - reference.start) as u64;
            total = total + data_uri_prefix(&reference.path).len() as u64 + encoded(*size) - named;
        }
    }
    if total > MAX_PAGE_BYTES {
        return Err(Error::PageTooLarge(total));
    }
    // Files can grow after they were measured, so every read has a limit too.
    let mut read = 0;
    let mut contents: HashMap<&str, String> = HashMap::new();
    for image in &images {
        let Some((file, _)) = &image.file else {
            continue;
        };
        let mut bytes = Vec::new();
        let opened = tokio::fs::File::open(Path::new(file)).await;
        let Ok(opened) = opened else { continue };
        let mut opened = opened.take(MAX_IMAGE_BYTES + 1);
        if opened.read_to_end(&mut bytes).await.is_err() || !is_image(&bytes) {
            continue;
        }
        let size = bytes.len() as u64;
        if size > MAX_IMAGE_BYTES {
            return Err(Error::ImageTooLarge(image.path.clone(), size));
        }
        read += encoded(size);
        if read > MAX_PAGE_BYTES {
            return Err(Error::PageTooLarge(read));
        }
        let mut uri = data_uri_prefix(&image.path);
        STANDARD.encode_string(&bytes, &mut uri);
        contents.insert(&image.path, uri);
    }
    let mut inlined = String::with_capacity(usize::try_from(total).unwrap_or_default());
    let mut cursor = 0;
    for reference in &references {
        if let Some(uri) = contents.get(reference.path.as_str()) {
            inlined.push_str(&html[cursor..reference.start]);
            inlined.push_str(uri);
            cursor = reference.end;
        }
    }
    inlined.push_str(&html[cursor..]);
    if inlined.len() as u64 > MAX_PAGE_BYTES {
        return Err(Error::PageTooLarge(inlined.len() as u64));
    }
    let missing = images
        .iter()
        .filter(|image| !contents.contains_key(image.path.as_str()))
        .map(|image| image.path.clone())
        .collect();
    Ok(Inlined {
        html: inlined,
        missing,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn height(html: &str) -> Option<String> {
        match reject_viewport_height(html) {
            Err(Error::ViewportHeight(found)) => Some(found),
            _ => None,
        }
    }

    #[test]
    fn a_size_that_follows_the_frame_is_found_only_where_it_counts() {
        for (html, found) in [
            ("<style>a{height:100vh}</style>", "100vh"),
            ("<style>a{height:calc(50dvh - 2px)}</style>", "50dvh"),
            (
                "<style>a{font:14px/3vh x}/**/b{top:-.5e1vmax}</style>",
                "3vh",
            ),
            ("<div style='height:&#49;00vh'>", "100vh"),
            ("<div style=height:9svb>", "9svb"),
            (r"<style>.h\+100vh{height:2vh}</style>", "2vh"),
            ("<script>x='<div style=\"height:7vh\">'</script>", "7vh"),
            ("<script style='height:1vh'>1</script>", "1vh"),
        ] {
            assert_eq!(height(html).as_deref(), Some(found), "{html}");
        }
        for html in [
            "<style>a{width:100vw;height:10vmin}/* 100vh */</style>",
            "<style>a::before{content:\"100vh\"}b{background:url(100vh.png)}</style>",
            "<style>.h-100vh{color:red}</style>",
            "<!-- <style>a{height:1vh}</style> --><p title='style=\"height:1vh\"'>100vh</p>",
            "<script>const text = '100vh'</script>",
            "<img src='data:x;base64,a/1vh+'>",
        ] {
            assert_eq!(height(html), None, "{html}");
        }
    }

    #[test]
    fn the_bootstrap_goes_into_the_real_head() {
        let page = inject_bootstrap("<!-- <head> --><html><head lang=\"a>b\"><title>x</title>");
        let at = page.find("<style id=\"t3-theme\">").unwrap();
        assert!(page[..at].starts_with(
            "<!-- <head> --><html><head lang=\"a>b\"><meta charset=\"utf-8\"><meta name=\"viewport\""
        ));
        let own =
            inject_bootstrap("<head><meta name=viewport content=x><meta charset=x></head><p>");
        assert!(own.starts_with("<head><style id=\"t3-theme\">"));
        let bare = inject_bootstrap("<template><head></template><p>");
        assert!(bare.starts_with("<!doctype html><head><meta"));
        assert!(bare.ends_with("</script></head><template><head></template><p>"));
    }

    #[test]
    fn only_paths_that_load_as_images_count() {
        let named = |html: &str| -> Vec<String> {
            local_images(html)
                .into_iter()
                .map(|image| image.path)
                .collect()
        };
        assert_eq!(
            named(
                "<img src=\"/a b/x.png\" alt=\"/no.png\"><style>i{background:url( /y.JPG )}</style><img src='/s.svg#part'>"
            ),
            ["/a b/x.png", "/y.JPG", "/s.svg"]
        );
        assert_eq!(named("<img src='/a&amp;b.png'>"), ["/a&b.png"]);
        assert_eq!(named("<script>x = `/t.webp`</script>"), ["/t.webp"]);
        assert!(named("<p>\"/x.png\"</p><!-- <img src='/x.png'> -->").is_empty());
        assert!(named("<img src='//host/x.png'><img src='&#47;&#47;h/x.png'>").is_empty());
        assert!(named("<img src='/x.png?y'><img src='x.png'>").is_empty());
    }

    #[test]
    fn a_file_is_an_image_by_its_bytes() {
        assert!(is_image(b"\x89PNG\r\n"));
        assert!(is_image(
            b"<?xml version='1'?><!DOCTYPE svg [ <!ENTITY a '>'> ]>\n<svg xmlns='x'/>"
        ));
        assert!(!is_image(b"<SVG>"));
        assert!(!is_image(b"SECRET=1"));
    }
}
