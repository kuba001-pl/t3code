//! Walking a document tree into text parts (`text`, `paragraphs`, `table`) and the tree
//! rewrites the worker makes as elements close, with JavaScript's string semantics where the
//! output depends on them.

use std::collections::HashMap;

use super::tree::{Attrs, Child, HIDDEN, Tree, hidden, xml_schema_true};
use super::{MAX_OUTPUT, Part, Sink, Stop};

/// JavaScript's `\s` and `String.prototype.trim` set.
pub fn is_js_space(c: char) -> bool {
    matches!(
        c,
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

pub fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_space)
}

pub fn js_trim_start(text: &str) -> &str {
    text.trim_start_matches(is_js_space)
}

pub fn js_trim_end(text: &str) -> &str {
    text.trim_end_matches(is_js_space)
}

/// `replaceAll(/\s+/g, " ")`.
pub fn collapse_js_space(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_space = false;
    for c in text.chars() {
        if is_js_space(c) {
            if !in_space {
                out.push(' ');
            }
            in_space = true;
        } else {
            out.push(c);
            in_space = false;
        }
    }
    out
}

pub fn u16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// The longest prefix of at most `units` UTF-16 units that does not split a character.
pub fn u16_prefix(text: &str, units: usize) -> &str {
    let mut used = 0;
    for (index, c) in text.char_indices() {
        used += c.len_utf16();
        if used > units {
            return &text[..index];
        }
    }
    text
}

/// JavaScript `Number(text)` for the strings documents hold.
pub fn js_number(text: &str) -> f64 {
    let trimmed = js_trim(text);
    if trimmed.is_empty() {
        return 0.0;
    }
    let lower = trimmed.to_ascii_lowercase();
    for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        if let Some(digits) = lower.strip_prefix(prefix) {
            return if !digits.is_empty() && digits.chars().all(|c| c.is_digit(radix)) {
                digits.chars().fold(0.0, |n, c| {
                    n * f64::from(radix) + f64::from(c.to_digit(radix).unwrap_or(0))
                })
            } else {
                f64::NAN
            };
        }
    }
    match trimmed {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    let valid = trimmed
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '+' | '-' | '.' | 'e' | 'E'));
    if !valid || lower.contains("inf") || lower.contains("nan") {
        return f64::NAN;
    }
    trimmed.parse::<f64>().unwrap_or(f64::NAN)
}

/// JavaScript `parseInt(text, 10)`.
pub fn js_parse_int(text: &str) -> f64 {
    let trimmed = js_trim_start(text);
    let (negative, rest) = match trimmed.as_bytes().first() {
        Some(b'-') => (true, &trimmed[1..]),
        Some(b'+') => (false, &trimmed[1..]),
        _ => (false, trimmed),
    };
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return f64::NAN;
    }
    let value: f64 = digits.parse().unwrap_or(f64::INFINITY);
    if negative { -value } else { value }
}

/// `Number(value.match(/^\s*[+-]?\d+\s*$/u)?.[0])`.
pub fn js_integer(text: &str) -> Option<i64> {
    let trimmed = js_trim(text);
    let digits = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let value = js_number(trimmed);
    value
        .is_finite()
        .then(|| value.clamp(i64::MIN as f64, i64::MAX as f64) as i64)
}

/// `children(node)`: the element children.
pub fn children(tree: &Tree, id: usize) -> Vec<usize> {
    tree.nodes[id]
        .children
        .iter()
        .filter_map(|child| match child {
            Child::Node(id) => Some(*id),
            Child::Text(_) => None,
        })
        .collect()
}

pub fn child_named(tree: &Tree, id: Option<usize>, name: &str) -> Option<usize> {
    id.and_then(|id| {
        children(tree, id)
            .into_iter()
            .find(|child| tree.nodes[*child].name == name)
    })
}

pub fn word_style_child(tree: &Tree, id: Option<usize>, name: &str) -> Option<usize> {
    id.and_then(|id| {
        children(tree, id).into_iter().find(|child| {
            tree.nodes[*child].name == name && tree.nodes[*child].word_style_attrs.is_some()
        })
    })
}

/// `all(node, name, skip)`: matching descendants, not descending into a match or a skipped one.
pub fn all(tree: &Tree, id: usize, names: &[&str], skip: &[&str]) -> Vec<usize> {
    let mut out = Vec::new();
    fn walk(tree: &Tree, id: usize, names: &[&str], skip: &[&str], out: &mut Vec<usize>) {
        for child in children(tree, id) {
            let name = tree.nodes[child].name.as_str();
            if names.contains(&name) {
                out.push(child);
            } else if !skip.contains(&name) {
                walk(tree, child, names, skip, out);
            }
        }
    }
    walk(tree, id, names, skip, &mut out);
    out
}

pub fn first(tree: &Tree, id: usize, names: &[&str], skip: &[&str]) -> Option<usize> {
    all(tree, id, names, skip).into_iter().next()
}

/// `wordVanish`: an `on/off` property.
pub fn word_vanish(attrs: Option<&Attrs>) -> Option<bool> {
    let attrs = attrs?;
    match attrs.get("val").map(js_trim).unwrap_or("true") {
        "true" | "1" | "on" => Some(true),
        "false" | "0" | "off" => Some(false),
        _ => None,
    }
}

/// `repeatCount`: table repeats are positive integers; a space count is non-negative.
pub fn repeat_count(value: Option<&str>, min: u64) -> Result<u64, String> {
    let Some(value) = value else {
        return Ok(1);
    };
    let trimmed = value.trim_matches(|c| matches!(c, ' ' | '\t' | '\r' | '\n'));
    let digits = trimmed.strip_prefix('+').unwrap_or(trimmed);
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return Err("Invalid repeat count".into());
    }
    let count = digits.parse::<u64>().unwrap_or(u64::MAX);
    if count < min {
        return Err("Invalid repeat count".into());
    }
    Ok(count)
}

pub fn img_style_hidden(style: &str) -> bool {
    static PATTERN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?i)(?:^|;)[\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]*(?:display[\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]*:[\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]*none|visibility[\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]*:[\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]*(?:hidden|collapse))[\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]*(?:!important[\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]*)?(?:;|$)",
        )
        .expect("img style pattern")
    });
    PATTERN.is_match(style)
}

/// ODF 1.3 Part 3 §6.1.2: paragraph whitespace collapses; only `<text:s>`, `<text:tab>` and
/// `<text:line-break>` keep literal spaces.
pub fn collapse_odf_whitespace(tree: &mut Tree, paragraph: usize) {
    struct State {
        after_space: bool,
        tail: Option<(usize, usize, String)>,
    }
    fn visit(tree: &mut Tree, id: usize, state: &mut State) {
        for index in 0..tree.nodes[id].children.len() {
            match tree.nodes[id].children[index].clone() {
                Child::Node(child) => {
                    let node = &tree.nodes[child];
                    if hidden(&node.name) {
                        continue;
                    }
                    if node.space_count.is_none()
                        && node.image_description.is_none()
                        && !matches!(node.name.as_str(), "tab" | "line-break" | "p" | "h")
                    {
                        visit(tree, child, state);
                    } else {
                        state.after_space = false;
                        state.tail = None;
                    }
                }
                Child::Text(text) => {
                    let mut value = String::with_capacity(text.len());
                    let mut in_space = false;
                    for c in text.chars() {
                        if matches!(c, ' ' | '\t' | '\r' | '\n') {
                            if !in_space {
                                value.push(' ');
                            }
                            in_space = true;
                        } else {
                            value.push(c);
                            in_space = false;
                        }
                    }
                    if state.after_space && value.starts_with(' ') {
                        value.remove(0);
                    }
                    if !value.is_empty() {
                        state.after_space = value.ends_with(' ');
                        state.tail = Some((id, index, value.clone()));
                    }
                    tree.nodes[id].children[index] = Child::Text(value);
                }
            }
        }
    }
    let mut state = State {
        after_space: true,
        tail: None,
    };
    visit(tree, paragraph, &mut state);
    if let Some((node, index, mut value)) = state.tail
        && state.after_space
    {
        value.pop();
        tree.nodes[node].children[index] = Child::Text(value);
    }
}

/// EPUB ruby: a reading without `<rp>` fallbacks gets brackets so it does not run into its base.
pub fn separate_ruby_readings(tree: &mut Tree, ruby: usize) {
    let parts: Vec<Child> = tree.nodes[ruby]
        .children
        .iter()
        .filter(|part| match part {
            Child::Text(text) => !js_trim(text).is_empty(),
            Child::Node(id) => {
                let node = &tree.nodes[*id];
                !hidden(&node.name) && (node.name != "rp" || node.has_text)
            }
        })
        .cloned()
        .collect();
    let is_fallback = |part: Option<&Child>| matches!(part, Some(Child::Node(id)) if tree.nodes[*id].name == "rp");
    let mut bracket = Vec::new();
    for (index, part) in parts.iter().enumerate() {
        let Child::Node(id) = part else {
            continue;
        };
        let node = &tree.nodes[*id];
        if !matches!(node.name.as_str(), "rt" | "rtc") || !node.has_text {
            continue;
        }
        let rtc = node.name == "rtc";
        if rtc && node.children.iter().any(|child| is_fallback(Some(child))) {
            continue;
        }
        let before = index > 0 && is_fallback(parts.get(index - 1));
        let after = is_fallback(parts.get(index + 1));
        if if rtc {
            before && after
        } else {
            before || after
        } {
            continue;
        }
        bracket.push(*id);
    }
    for id in bracket {
        tree.nodes[id].children.insert(0, Child::Text("(".into()));
        tree.nodes[id].children.push(Child::Text(")".into()));
    }
}

fn word_skipped_columns(tree: &Tree, row: usize) -> f64 {
    let before = child_named(tree, child_named(tree, Some(row), "trPr"), "gridBefore")
        .and_then(|id| tree.nodes[id].attrs.get("val").map(str::to_owned));
    match before {
        Some(before) if !before.is_empty() => {
            let parsed = js_parse_int(&before);
            if parsed.is_nan() || parsed == 0.0 {
                0.0
            } else {
                parsed.max(0.0)
            }
        }
        _ => 0.0,
    }
}

fn word_column_span(tree: &Tree, properties: Option<usize>) -> f64 {
    let span = child_named(tree, properties, "gridSpan")
        .and_then(|id| tree.nodes[id].attrs.get("val").map(str::to_owned));
    match span {
        Some(span) if !span.is_empty() => {
            let parsed = js_parse_int(&span);
            if parsed.is_nan() || parsed == 0.0 {
                1.0
            } else {
                parsed.max(1.0)
            }
        }
        _ => 1.0,
    }
}

/// Word keeps the cells a vertical or horizontal merge covers; mark them so their (repeated)
/// contents are not read twice.
pub fn mark_word_merge_continuations(tree: &mut Tree, table: usize) {
    let mut previous: Vec<(f64, f64)> = Vec::new();
    let mut current: Vec<(f64, f64)> = Vec::new();
    let get =
        |map: &Vec<(f64, f64)>, key: f64| map.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
    let set = |map: &mut Vec<(f64, f64)>, key: f64, value: f64| match map
        .iter_mut()
        .find(|(k, _)| *k == key)
    {
        Some(entry) => entry.1 = value,
        None => map.push((key, value)),
    };
    for row in all(tree, table, &["tr"], &[]) {
        let mut column = word_skipped_columns(tree, row);
        let mut horizontal_merge = false;
        for cell in all(tree, row, &["tc"], &[]) {
            let properties = child_named(tree, Some(cell), "tcPr");
            let span = word_column_span(tree, properties);
            if let Some(merge) = child_named(tree, properties, "vMerge") {
                let value = tree.nodes[merge]
                    .attrs
                    .get("val")
                    .map_or_else(|| "continue".to_owned(), |v| js_trim(v).to_owned());
                if value == "continue" && get(&previous, column) == Some(span) {
                    tree.nodes[cell].word_merge_covered = true;
                }
                if value == "restart" || tree.nodes[cell].word_merge_covered {
                    set(&mut current, column, span);
                }
            }
            let value = tree.nodes[cell].word_horizontal_merge.clone();
            if value.as_deref() == Some("continue") && horizontal_merge {
                tree.nodes[cell].word_merge_covered = true;
            } else {
                horizontal_merge = value.as_deref() == Some("restart");
            }
            column += span;
        }
        previous.clear();
        std::mem::swap(&mut previous, &mut current);
    }
}

fn has_inline_tab(tree: &Tree, id: usize, names: &[&str]) -> bool {
    let node = &tree.nodes[id];
    !hidden(&node.name)
        && (names.contains(&node.name.as_str())
            || children(tree, id)
                .into_iter()
                .any(|child| has_inline_tab(tree, child, names)))
}

/// Markup-compatibility fallbacks repeat their `mc:Choice` content; keep one only when no
/// Choice carries text.
pub fn retain_compatibility_fallback(tree: &mut Tree, parent: usize, fallback: usize) -> bool {
    if tree.nodes[parent].has_text_choice {
        tree.nodes[parent].children.pop();
        return false;
    }
    if tree.nodes[fallback].has_text || has_inline_tab(tree, fallback, &["tab", "ptab"]) {
        let kids = std::mem::take(&mut tree.nodes[parent].children);
        let kept = kids
            .into_iter()
            .filter(|child| match child {
                Child::Text(_) => true,
                Child::Node(id) => {
                    tree.nodes[*id].name != "Choice" || !has_inline_tab(tree, *id, &["ptab"])
                }
            })
            .collect();
        tree.nodes[parent].children = kept;
    }
    true
}

/// `omitWordFieldCodes`: Word shows only a field's result.
pub fn omit_word_field_codes(tree: &mut Tree, story: usize) {
    let mut boundaries: Vec<&str> = HIDDEN.to_vec();
    boundaries.push("txbxContent");
    for text_box in all(tree, story, &["txbxContent"], &boundaries) {
        omit_word_field_codes(tree, text_box);
    }
    let mut starts = Vec::new();
    let mut paired = std::collections::HashSet::new();
    for marker in all(tree, story, &["fldChar"], &boundaries) {
        match tree.nodes[marker].attrs.get("fldCharType") {
            Some("begin") => starts.push(marker),
            Some("end") => {
                if let Some(start) = starts.pop() {
                    paired.insert(start);
                }
            }
            _ => {}
        }
    }
    if paired.is_empty() {
        return;
    }
    let mut code: Vec<bool> = Vec::new();
    fn keep(
        tree: &mut Tree,
        child: &Child,
        code: &mut Vec<bool>,
        paired: &std::collections::HashSet<usize>,
        boundaries: &[&str],
    ) -> bool {
        let visible = !code.last().copied().unwrap_or(false);
        let Child::Node(id) = child else {
            return visible;
        };
        let id = *id;
        let name = tree.nodes[id].name.clone();
        if boundaries.contains(&name.as_str()) {
            return visible || name == "pPr";
        }
        if name == "fldChar" {
            if paired.contains(&id) {
                code.push(true);
            } else {
                match tree.nodes[id].attrs.get("fldCharType") {
                    Some("separate") => {
                        let value = code.len().checked_sub(2).is_some_and(|i| code[i]);
                        if let Some(last) = code.last_mut() {
                            *last = value;
                        }
                    }
                    Some("end") => {
                        code.pop();
                    }
                    _ => {}
                }
            }
            return false;
        }
        let kids = std::mem::take(&mut tree.nodes[id].children);
        let mut kept = Vec::with_capacity(kids.len());
        for kid in kids {
            if keep(tree, &kid, code, paired, boundaries) {
                kept.push(kid);
            }
        }
        tree.nodes[id].children = kept;
        visible
            || tree.nodes[id].children.iter().any(|c| match c {
                Child::Text(_) => true,
                Child::Node(n) => tree.nodes[*n].name != "pPr",
            })
    }
    let kids = std::mem::take(&mut tree.nodes[story].children);
    let mut kept = Vec::with_capacity(kids.len());
    for kid in kids {
        if keep(tree, &kid, &mut code, &paired, &boundaries) {
            kept.push(kid);
        }
    }
    tree.nodes[story].children = kept;
}

/// `text(node)`: inline text.
pub fn text(tree: &Tree, id: usize, out: &mut dyn Sink) -> Result<(), Stop> {
    let node = &tree.nodes[id];
    if hidden(&node.name) {
        return Ok(());
    }
    if let Some(description) = &node.image_description {
        return out.put(Part::ImageDescription(description.clone()));
    }
    if node.name == "txbxContent" || node.odf_floating {
        return paragraphs(tree, id, out);
    }
    if node.odf_inline_paragraphs {
        let mut seen_paragraph = false;
        for child in &node.children {
            match child {
                Child::Text(text) => out.put(Part::Text(text.clone()))?,
                Child::Node(child) => {
                    if matches!(tree.nodes[*child].name.as_str(), "p" | "h") {
                        if seen_paragraph {
                            out.put(Part::Text("\n".into()))?;
                        }
                        seen_paragraph = true;
                    }
                    text(tree, *child, out)?;
                }
            }
        }
        return Ok(());
    }
    match node.name.as_str() {
        "tab" | "ptab" | "cell" => return out.put(Part::Text("\t".into())),
        "br" | "line-break" | "cr" => return out.put(Part::Text("\n".into())),
        "noBreakHyphen" => return out.put(Part::Text("\u{2011}".into())),
        _ => {}
    }
    if let Some(count) = node.space_count {
        let shown = usize::try_from(count.min(MAX_OUTPUT as u64)).unwrap_or(MAX_OUTPUT);
        out.put(Part::Text(" ".repeat(shown)))?;
        if count > MAX_OUTPUT as u64 {
            return Err(Stop::Truncation("Space repeat limit"));
        }
        return Ok(());
    }
    for child in &node.children {
        match child {
            Child::Text(value) => out.put(Part::Text(value.clone()))?,
            Child::Node(child) => text(tree, *child, out)?,
        }
    }
    Ok(())
}

/// The string parts of `text(node)`.
pub fn plain_text(tree: &Tree, id: usize) -> Result<String, Stop> {
    let mut parts: Vec<Part> = Vec::new();
    text(tree, id, &mut parts)?;
    Ok(parts
        .into_iter()
        .filter_map(|part| match part {
            Part::Text(text) => Some(text),
            _ => None,
        })
        .collect())
}

fn has_xhtml_heading_text(tree: &Tree, id: usize) -> Result<bool, Stop> {
    static VISIBLE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"[^\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}\p{Cc}\p{Default_Ignorable_Code_Point}]",
        )
        .expect("visible pattern")
    });
    let mut parts: Vec<Part> = Vec::new();
    text(tree, id, &mut parts)?;
    Ok(parts.iter().any(|part| match part {
        Part::Text(text) | Part::ImageDescription(text) => VISIBLE.is_match(text),
        _ => false,
    }))
}

fn heading_level(tree: &Tree, child: usize) -> Result<f64, Stop> {
    let node = &tree.nodes[child];
    if node.name == "h" {
        let level = js_number(node.attrs.get("outline-level").unwrap_or("x"));
        let level = if node.attrs.get("outline-level").is_none() {
            f64::NAN
        } else {
            level
        };
        return Ok(if level.is_nan() || level == 0.0 {
            1.0
        } else {
            level
        });
    }
    if is_xhtml_heading(&node.name) {
        return Ok(js_number(&node.name[1..2]));
    }
    if let Some(level) = node.word_outline_heading_level {
        return Ok(level as f64);
    }
    let style = first(tree, child, &["pStyle"], &["pPrChange", "txbxContent"]);
    if let Some(style) = style {
        if let Some(level) = tree.nodes[style].word_outline_heading_level {
            return Ok(level as f64);
        }
        if let Some(value) = tree.nodes[style].attrs.get("val")
            && value.len() == 8
            && value[..7].eq_ignore_ascii_case("heading")
            && let Some(digit) = value[7..].chars().next().and_then(|c| c.to_digit(10))
            && (1..=6).contains(&digit)
        {
            return Ok(f64::from(digit));
        }
    }
    Ok(0.0)
}

fn is_xhtml_heading(name: &str) -> bool {
    name.len() == 2 && name.starts_with('h') && matches!(name.as_bytes()[1], b'1'..=b'6')
}

/// `paragraphs(node)`: block structure, with line breaks between paragraphs.
pub fn paragraphs(tree: &Tree, id: usize, out: &mut dyn Sink) -> Result<(), Stop> {
    let node = &tree.nodes[id];
    if hidden(&node.name) {
        return Ok(());
    }
    if node.image_description.is_some() {
        return text(tree, id, out);
    }
    for child in &node.children {
        let child = match child {
            Child::Text(value) => {
                out.put(Part::Text(value.clone()))?;
                continue;
            }
            Child::Node(child) => *child,
        };
        let c = &tree.nodes[child];
        let name = c.name.as_str();
        if matches!(name, "br" | "line-break" | "cr") {
            out.put(Part::Text("\n".into()))?;
        } else if name == "hr" {
            out.put(Part::ThematicBreak)?;
        } else if matches!(name, "tbl" | "table") {
            table(tree, child, out)?;
        } else if name == "pre" && c.has_text {
            out.put(Part::LineStart)?;
            text(tree, child, out)?;
            out.put(Part::LineStart)?;
        } else if matches!(name, "p" | "h") || is_xhtml_heading(name) {
            out.put(Part::ThematicBreak)?;
            let xhtml_heading = is_xhtml_heading(name);
            let level = heading_level(tree, child)?;
            if level != 0.0
                && !level.is_nan()
                && (!xhtml_heading || has_xhtml_heading_text(tree, child)?)
            {
                let count = level.min(6.0);
                if count < 0.0 {
                    return Err(Stop::Fail("Invalid count value".into()));
                }
                out.put(Part::Text(format!("{} ", "#".repeat(count as usize))))?;
            }
            text(tree, child, out)?;
            out.put(Part::Text("\n".into()))?;
        } else if c.has_text
            && (c.epub_block
                || matches!(
                    name,
                    "blockquote"
                        | "figure"
                        | "figcaption"
                        | "aside"
                        | "address"
                        | "header"
                        | "footer"
                        | "article"
                ))
        {
            out.put(Part::LineStart)?;
            paragraphs(tree, child, out)?;
            out.put(Part::LineStart)?;
        } else {
            if matches!(name, "ol" | "ul" | "dl") {
                if !c.has_text {
                    continue;
                }
                out.put(Part::LineStart)?;
            }
            let block = matches!(name, "li" | "div" | "section" | "dt" | "dd");
            if block {
                out.put(Part::ThematicBreak)?;
            }
            paragraphs(tree, child, out)?;
            if block {
                out.put(Part::Text("\n".into()))?;
            }
        }
    }
    Ok(())
}

pub fn odf_value(tree: &Tree, cell: usize) -> String {
    let attrs = &tree.nodes[cell].attrs;
    let attr = |name: &str| {
        attrs
            .get(&format!("office:{name}"))
            .or_else(|| attrs.get(name))
            .unwrap_or("")
            .to_owned()
    };
    let kind = attrs
        .get("office:value-type")
        .or_else(|| attrs.get("value-type"));
    match kind {
        Some("void") => String::new(),
        Some("string") => attr("string-value"),
        Some("boolean") => attr("boolean-value"),
        Some("date") => attr("date-value"),
        Some("time") => attr("time-value"),
        Some("currency") => {
            if js_trim(&attr("value")).is_empty() {
                String::new()
            } else {
                js_trim(&format!("{} {}", attr("value"), attr("currency"))).to_owned()
            }
        }
        Some("percentage") => {
            if js_trim(&attr("value")).is_empty() {
                String::new()
            } else {
                format!("{} [ODF value-type=percentage]", attr("value"))
            }
        }
        _ => attr("value"),
    }
}

fn drawing_merge_covered(tree: &Tree, cell: usize) -> bool {
    let node = &tree.nodes[cell];
    node.name == "tc"
        && [node.attrs.get("hMerge"), node.attrs.get("vMerge")]
            .into_iter()
            .any(|flag| xml_schema_true(flag.unwrap_or("")))
}

fn covered(tree: &Tree, cell: usize) -> bool {
    let node = &tree.nodes[cell];
    node.name == "covered-table-cell"
        || node.word_merge_covered
        || drawing_merge_covered(tree, cell)
}

pub fn has_cell_text(tree: &Tree, cell: usize) -> bool {
    if covered(tree, cell) {
        return false;
    }
    let node = &tree.nodes[cell];
    if node.image_description.is_some()
        || !js_trim(&odf_value(tree, cell)).is_empty()
        || node.name == "noBreakHyphen"
    {
        return true;
    }
    if hidden(&node.name) || node.space_count.is_some() {
        return false;
    }
    node.children.iter().any(|child| match child {
        Child::Text(text) => !js_trim(text).is_empty(),
        Child::Node(child) => has_cell_text(tree, *child),
    })
}

fn epub_span(value: Option<&str>) -> u64 {
    let Some(value) = value else {
        return 1;
    };
    let rest = value.trim_start_matches(['\t', '\n', '\x0C', '\r', ' ']);
    let rest = rest.strip_prefix('+').unwrap_or(rest);
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return 1;
    }
    digits.parse::<u64>().unwrap_or(u64::MAX)
}

fn epub_table(tree: &Tree, id: usize, out: &mut dyn Sink) -> Result<(), Stop> {
    let mut occupied_until = vec![0u64; 512];
    let mut row_index: u64 = 0;
    let mut row_count = 0;
    let mut parts: Vec<usize> = Vec::new();
    let mut footers: Vec<usize> = Vec::new();
    for part in children(tree, id) {
        if tree.nodes[part].name == "tfoot" {
            footers.push(part);
        } else {
            parts.push(part);
        }
    }
    parts.extend(footers);
    for part in parts {
        let name = tree.nodes[part].name.as_str();
        let row_group = matches!(name, "thead" | "tbody" | "tfoot");
        if !row_group && name != "tr" {
            continue;
        }
        if row_group {
            occupied_until.fill(0);
        }
        let rows = if row_group {
            children(tree, part)
        } else {
            vec![part]
        };
        for row in rows {
            if tree.nodes[row].name != "tr" {
                continue;
            }
            row_index += 1;
            let cells: Vec<(usize, u64)> = children(tree, row)
                .into_iter()
                .filter(|cell| matches!(tree.nodes[*cell].name.as_str(), "td" | "th"))
                .map(|cell| (cell, epub_span(tree.nodes[cell].attrs.get("rowspan"))))
                .collect();
            let last_text = cells
                .iter()
                .rposition(|(cell, _)| has_cell_text(tree, *cell));
            if last_text.is_some() {
                row_count += 1;
                if row_count > 10_000 {
                    return Err(Stop::Truncation("Row limit"));
                }
                if row_count == 1 {
                    out.put(Part::LineStart)?;
                }
            }
            let last_span = cells.iter().rposition(|(_, span)| *span != 1);
            let last_cell = match (last_text, last_span) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            let mut column: usize = 0;
            let mut last_column: usize = 0;
            if let Some(last_cell) = last_cell {
                for (index, (cell, row_span)) in cells.iter().enumerate().take(last_cell + 1) {
                    while occupied_until.get(column).copied().unwrap_or(0) > row_index {
                        column += 1;
                    }
                    let width =
                        epub_span(tree.nodes[*cell].attrs.get("colspan")).clamp(1, 1000) as usize;
                    let end_column = column + width;
                    let in_bounds = column < occupied_until.len();
                    if !in_bounds && has_cell_text(tree, *cell) {
                        return Err(Stop::Truncation("Column limit"));
                    }
                    if *row_span != 1 {
                        let end_row = if *row_span == 0 {
                            0xffff_ffff
                        } else {
                            (row_index + (*row_span).min(65_534)).min(0xffff_ffff)
                        };
                        let tracked_end = end_column.min(occupied_until.len());
                        for slot in occupied_until.iter_mut().take(tracked_end).skip(column) {
                            *slot = (*slot).max(end_row);
                        }
                    }
                    if in_bounds && last_text.is_some_and(|last| index <= last) {
                        if column > last_column {
                            out.put(Part::Text("\t".repeat(column - last_column)))?;
                        }
                        out.put(Part::CellStart)?;
                        paragraphs(tree, *cell, out)?;
                        out.put(Part::Fallback(odf_value(tree, *cell)))?;
                        out.put(Part::CellEnd)?;
                        last_column = column;
                    }
                    column = end_column;
                }
            }
            if last_text.is_some() {
                out.put(Part::Text("\n".into()))?;
            }
        }
        if row_group {
            occupied_until.fill(0);
        }
    }
    Ok(())
}

pub fn table(tree: &Tree, id: usize, out: &mut dyn Sink) -> Result<(), Stop> {
    for caption in children(tree, id) {
        if tree.nodes[caption].name != "caption" {
            continue;
        }
        out.put(Part::LineStart)?;
        paragraphs(tree, caption, out)?;
        out.put(Part::LineStart)?;
    }
    if tree.nodes[id].epub_table {
        return epub_table(tree, id, out);
    }
    let mut row_count = 0;
    for row in all(tree, id, &["tr", "table-row"], &["caption"]) {
        let mut cells = all(
            tree,
            row,
            &["tc", "table-cell", "covered-table-cell", "td", "th"],
            &[],
        );
        while cells.last().is_some_and(|cell| !has_cell_text(tree, *cell)) {
            cells.pop();
        }
        if cells.is_empty() {
            continue;
        }
        let repeat = repeat_count(tree.nodes[row].attrs.get("number-rows-repeated"), 1)
            .map_err(Stop::Fail)?;
        let skipped = if tree.nodes[row].name == "tr" {
            word_skipped_columns(tree, row)
        } else {
            0.0
        };
        let mut index = 0;
        while index < repeat {
            index += 1;
            row_count += 1;
            if row_count > 10_000 {
                return Err(Stop::Truncation("Row limit"));
            }
            let mut column = skipped;
            let mut gap = skipped;
            for cell in &cells {
                let count = repeat_count(tree.nodes[*cell].attrs.get("number-columns-repeated"), 1)
                    .map_err(Stop::Fail)?;
                let span = if tree.nodes[*cell].name == "tc" {
                    word_column_span(tree, child_named(tree, Some(*cell), "tcPr"))
                } else {
                    1.0
                };
                let mut i = 0;
                while i < count {
                    i += 1;
                    column += span;
                    if column > 512.0 {
                        return Err(Stop::Truncation("Column limit"));
                    }
                    if gap != 0.0 {
                        out.put(Part::ColumnGap(gap as usize))?;
                    }
                    gap = span;
                    if covered(tree, *cell) {
                        continue;
                    }
                    out.put(Part::CellStart)?;
                    paragraphs(tree, *cell, out)?;
                    out.put(Part::Fallback(odf_value(tree, *cell)))?;
                    out.put(Part::CellEnd)?;
                }
            }
            out.put(Part::Text("\n".into()))?;
        }
    }
    Ok(())
}

/// `inCell(parts)`.
pub fn inline_cell(out: &mut dyn Sink, values: Vec<String>) -> Result<(), Stop> {
    out.put(Part::CellStart)?;
    for value in values {
        out.put(Part::Text(value))?;
    }
    out.put(Part::CellEnd)
}

/// `worksheetColumnChildren`: column groups and columns, through chosen compatibility branches.
pub fn worksheet_column_children(tree: &Tree, parent: Option<usize>, name: &str) -> Vec<usize> {
    let mut out = Vec::new();
    let Some(parent) = parent else {
        return out;
    };
    for child in children(tree, parent) {
        let node = &tree.nodes[child];
        if node.name == name
            && matches!(
                node.xlsx_namespace,
                super::tree::XlsxNs::Null | super::tree::XlsxNs::Spreadsheet
            )
        {
            out.push(child);
        } else if let Some(Some(branch)) = node.xlsx_column_alternate_content {
            out.extend(worksheet_column_children(tree, Some(branch), name));
        }
    }
    out
}

/// `wordNoteParagraphs`: a note's paragraphs, skipping merged-over cells.
pub fn word_note_paragraphs(tree: &Tree, id: usize, out: &mut Vec<usize>) {
    for child in children(tree, id) {
        if tree.nodes[child].word_merge_covered {
            continue;
        }
        if tree.nodes[child].name == "p" {
            out.push(child);
        } else {
            word_note_paragraphs(tree, child, out);
        }
    }
}

/// `decodeXstring`: `_xHHHH_` is one UTF-16 unit; `_x005F_xHHHH_` keeps the literal.
pub fn decode_xstring(value: &str) -> String {
    if !value.contains("_x") {
        return value.to_owned();
    }
    let units: Vec<u16> = value.encode_utf16().collect();
    let hex4 = |slice: &[u16]| -> Option<u16> {
        if slice.len() != 4 {
            return None;
        }
        let text = String::from_utf16(slice).ok()?;
        if !text.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        u16::from_str_radix(&text, 16).ok()
    };
    let at = |i: usize, c: char| units.get(i).copied() == Some(c as u16);
    let mut out: Vec<u16> = Vec::with_capacity(units.len());
    let mut i = 0;
    while i < units.len() {
        // `_x005F_` + `xHHHH_`
        if at(i, '_')
            && at(i + 1, 'x')
            && units.get(i + 2..i + 5) == Some(&[b'0' as u16, b'0' as u16, b'5' as u16][..])
            && (at(i + 5, 'F') || at(i + 5, 'f'))
            && at(i + 6, '_')
            && at(i + 7, 'x')
            && units.get(i + 8..i + 12).and_then(hex4).is_some()
            && at(i + 12, '_')
        {
            out.push(b'_' as u16);
            out.extend_from_slice(&units[i + 7..i + 13]);
            i += 13;
            continue;
        }
        if at(i, '_')
            && at(i + 1, 'x')
            && let Some(unit) = units.get(i + 2..i + 6).and_then(hex4)
            && at(i + 6, '_')
        {
            out.push(unit);
            i += 7;
            continue;
        }
        out.push(units[i]);
        i += 1;
    }
    String::from_utf16_lossy(&out)
}

/// `normalizeNumberFormatId`.
pub fn normalize_number_format_id(value: Option<&str>) -> Option<String> {
    let value = value?;
    let trimmed = value.trim_matches(|c| matches!(c, '\t' | '\n' | '\r' | ' '));
    let digits = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return Some(value.to_owned());
    }
    let negative = trimmed.starts_with('-');
    let number = digits.trim_start_matches('0');
    if number.is_empty() {
        return Some("0".into());
    }
    if negative || number.len() > 10 {
        return Some(value.to_owned());
    }
    match number.parse::<u64>() {
        Ok(id) if id <= 0xffff_ffff => Some(id.to_string()),
        _ => Some(value.to_owned()),
    }
}

pub fn xstring_text(tree: &Tree, id: usize, out: &mut Vec<String>) {
    let node = &tree.nodes[id];
    if hidden(&node.name) {
        return;
    }
    if node.name != "t" && node.name != "v" {
        for child in children(tree, id) {
            xstring_text(tree, child, out);
        }
        return;
    }
    out.push(decode_xstring(&tree.own_text(id)));
}

pub fn has_xstring_text(tree: &Tree, id: usize) -> bool {
    let mut values = Vec::new();
    xstring_text(tree, id, &mut values);
    values.iter().any(|value| !js_trim(value).is_empty())
}

#[derive(Clone, Debug)]
pub enum Outline {
    Level(i64),
    Based(String),
    Unknown,
}

/// `wordStyleOutlineLevel`: a style's outline level through its `basedOn` chain, cached.
pub fn word_style_outline_level(outlines: &mut HashMap<String, Outline>, id: &str) -> Option<i64> {
    let mut outline = outlines.get(id).cloned().unwrap_or(Outline::Unknown);
    let mut key = id.to_owned();
    match &outline {
        Outline::Level(level) => return Some(*level),
        Outline::Unknown => return None,
        Outline::Based(_) => {}
    }
    let mut visited: Vec<String> = Vec::new();
    while let Outline::Based(next) = outline.clone() {
        if visited.contains(&key) {
            break;
        }
        visited.push(key.clone());
        key = next;
        outline = outlines.get(&key).cloned().unwrap_or(Outline::Unknown);
    }
    let level = match outline {
        Outline::Level(level) => Some(level),
        _ => None,
    };
    for style in visited {
        outlines.insert(style, level.map_or(Outline::Unknown, Outline::Level));
    }
    level
}

/// A notes page without its slide image, number, date, header and footer placeholders.
pub fn remove_notes_page_placeholders(tree: &mut Tree, id: usize) {
    const PLACEHOLDERS: &[&str] = &["sldImg", "sldNum", "dt", "hdr", "ftr"];
    let kids = std::mem::take(&mut tree.nodes[id].children);
    let kept: Vec<Child> = kids
        .into_iter()
        .filter(|child| match child {
            Child::Text(_) => true,
            Child::Node(child) => {
                !(tree.nodes[*child].name == "sp"
                    && first(tree, *child, &["ph"], &[])
                        .and_then(|ph| tree.nodes[ph].attrs.get("type"))
                        .is_some_and(|kind| PLACEHOLDERS.contains(&kind)))
            }
        })
        .collect();
    for child in &kept {
        if let Child::Node(child) = child {
            remove_notes_page_placeholders(tree, *child);
        }
    }
    tree.nodes[id].children = kept;
}
