//! Jupyter notebooks (`notebook()`): each cell's source and readable outputs, stream outputs
//! with terminal redraws collapsed as JupyterLab shows them (`@t3tools/shared/notebookOutput`
//! and the parts of `terminalOutput` it uses).

use std::collections::HashMap;
use std::sync::LazyLock;

use serde_json::Value;

use super::{Part, Sink, Stop};

/// Node's `util.stripVTControlCharacters` (ansi-regex 6.1).
pub fn strip_vt(text: &str) -> String {
    static ANSI: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?:\x1B\][\s\S]*?(?:\x07|\x1B\x5C|\x{9C}))|[\x1B\x{9B}][\[\]()#;?]*(?:[0-9]{1,4}(?:[;:][0-9]{0,4})*)?[0-9A-PR-TZcf-nq-uy=><~]",
        )
        .expect("ansi pattern")
    });
    if !text.contains(['\u{1b}', '\u{9b}']) {
        return text.to_owned();
    }
    ANSI.replace_all(text, "").into_owned()
}

fn is_zero_width(c: char) -> bool {
    static ZERO: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^[\p{Mark}\p{Default_Ignorable_Code_Point}]$").expect("zero width")
    });
    let mut buffer = [0u8; 4];
    ZERO.is_match(c.encode_utf8(&mut buffer))
}

fn character_width(c: char) -> usize {
    if is_zero_width(c) {
        return 0;
    }
    let code = c as u32;
    let wide = super::widths::WIDE
        .binary_search_by(|(start, end)| {
            if *end < code {
                std::cmp::Ordering::Less
            } else if *start > code {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok();
    if wide { 2 } else { 1 }
}

fn text_width(text: &str) -> usize {
    if text.is_ascii() {
        return super::text::u16_len(text);
    }
    text.chars().map(character_width).sum()
}

/// `sliceLine([{pen: "", text}], start, end, false)[0]?.text`.
fn slice_text(text: &str, start: usize, end: usize) -> String {
    if text.is_ascii() {
        let units: Vec<char> = text.chars().collect();
        let from = start.min(units.len());
        let to = end.min(units.len()).max(from);
        return units[from..to].iter().collect();
    }
    let mut out = String::new();
    let mut col = 0;
    let mut base = 0;
    let mut base_end = 0;
    for c in text.chars() {
        let width = character_width(c);
        if width > 0 {
            base = col;
            base_end = col + width;
        }
        if width == 0 {
            let keep = if base_end == 0 {
                false
            } else {
                base >= start && base < end && base_end <= end
            };
            if keep {
                out.push(c);
            }
        } else if col < end && col + width > start {
            if col >= start && col + width <= end {
                out.push(c);
            } else {
                out.push_str(&" ".repeat(end.min(col + width) - start.max(col)));
            }
        }
        col += width;
    }
    out
}

fn leading_marks(text: &str) -> &str {
    let end = text
        .char_indices()
        .find(|(_, c)| !is_zero_width(*c))
        .map_or(text.len(), |(index, _)| index);
    &text[..end]
}

fn last_frame(line: &str) -> String {
    let mut frames: Vec<&str> = line.split('\r').collect();
    let mut row = frames.pop().unwrap_or("").to_owned();
    if frames.is_empty() {
        return row;
    }
    if line.contains('\t') {
        return replay_saved_line(line, false).unwrap_or(row);
    }
    let mut width = text_width(&row);
    let mut marks = String::new();
    for frame in frames.iter().rev() {
        marks = format!("{}{marks}", leading_marks(frame));
        let frame_width = text_width(frame);
        if frame_width <= width {
            continue;
        }
        row.push_str(&slice_text(frame, width, frame_width));
        width = frame_width;
    }
    marks + &row
}

fn collapse_redraws(text: &str) -> String {
    let has_lone_cr = text
        .char_indices()
        .any(|(index, c)| c == '\r' && !text[index + 1..].starts_with('\n'));
    if !has_lone_cr {
        return text.to_owned();
    }
    text.replace("\r\n", "\n")
        .split('\n')
        .map(last_frame)
        .collect::<Vec<_>>()
        .join("\n")
}

fn line_edit(text: &str) -> bool {
    static LINE_EDIT: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?:\x1b\x00*\[|\x{9b})[0-9;\x00]*[CDGK]|\x08").expect("line edit")
    });
    LINE_EDIT.is_match(text)
}

/// `notebookStreamText` with `stripVTControlCharacters`.
fn stream_text(text: &str) -> String {
    if !line_edit(text) {
        return collapse_redraws(&strip_vt(text));
    }
    // Replay horizontal edits line by line; line breaks stay.
    let mut out = String::new();
    let mut rest = text;
    loop {
        let (line, separator, next) = match rest.find('\n') {
            Some(index) if index > 0 && rest.as_bytes()[index - 1] == b'\r' => {
                (&rest[..index - 1], "\r\n", &rest[index + 1..])
            }
            Some(index) => (&rest[..index], "\n", &rest[index + 1..]),
            None => (rest, "", ""),
        };
        if line_edit(line) {
            out.push_str(&replay_saved_line(line, true).unwrap_or_else(|| strip_vt(line)));
        } else {
            out.push_str(&strip_vt(line));
        }
        out.push_str(separator);
        if separator.is_empty() {
            break;
        }
        rest = next;
    }
    collapse_redraws(&out)
}

const STRING_SEQUENCE_INTRODUCERS: &[char] = &[']', 'P', 'X', '_', '^'];

/// `escapeLength`: a complete escape sequence's length after `index`, or `None` if unfinished.
#[allow(clippy::needless_range_loop)] // Lengths are cursor offsets, as in the TS source.
fn escape_length(input: &[char], index: usize) -> Option<usize> {
    let next = *input.get(index + 1)?;
    if next == '\u{1b}' {
        return Some(1);
    }
    if next == '[' {
        for cursor in index + 2..input.len() {
            let code = input[cursor] as u32;
            if code == 0x1b {
                return Some(cursor - index);
            }
            if code == 0x18 || code == 0x1a || (0x40..=0x7e).contains(&code) || code >= 0x80 {
                return Some(cursor - index + 1);
            }
        }
        return None;
    }
    if STRING_SEQUENCE_INTRODUCERS.contains(&next) {
        for cursor in index + 2..input.len() {
            let c = input[cursor];
            if next == ']' && c == '\u{7}' {
                return Some(cursor - index + 1);
            }
            if matches!(c, '\u{18}' | '\u{1a}' | '\u{9c}') {
                return Some(cursor - index + 1);
            }
            if c == '\n' {
                return Some(cursor - index);
            }
            if c == '\u{1b}' {
                let after = *input.get(cursor + 1)?;
                return Some(if after == '\\' {
                    cursor - index + 2
                } else {
                    cursor - index
                });
            }
        }
        return None;
    }
    let mut cursor = index + 1;
    while cursor < input.len() {
        let code = input[cursor] as u32;
        if code != 0 && !(0x20..=0x2f).contains(&code) {
            break;
        }
        cursor += 1;
    }
    if cursor >= input.len() {
        return None;
    }
    let last = input[cursor] as u32;
    if cursor > index + 1 && !(0x30..=0x7e).contains(&last) {
        return Some(cursor - index);
    }
    Some(cursor - index + 1)
}

/// `SAVED_CSI` at `index`: (end, params, has intermediates, command).
fn saved_csi(line: &[char], index: usize) -> Option<(usize, String, bool, char)> {
    let mut at = index;
    match line[at] {
        '\u{1b}' => {
            at += 1;
            while line.get(at) == Some(&'\0') {
                at += 1;
            }
            if line.get(at) != Some(&'[') {
                return None;
            }
            at += 1;
        }
        '\u{9b}' => at += 1,
        _ => return None,
    }
    let params_start = at;
    while line
        .get(at)
        .is_some_and(|c| ('0'..='?').contains(c) || *c == '\0')
    {
        at += 1;
    }
    let params: String = line[params_start..at]
        .iter()
        .filter(|c| **c != '\0')
        .collect();
    let mut intermediates = false;
    if line.get(at).is_some_and(|c| (' '..='/').contains(c)) {
        intermediates = true;
        at += 1;
        while line
            .get(at)
            .is_some_and(|c| (' '..='/').contains(c) || *c == '\0')
        {
            at += 1;
        }
    }
    let command = *line.get(at)?;
    if !('@'..='~').contains(&command) {
        return None;
    }
    Some((at + 1, params, intermediates, command))
}

/// `replaySavedLine`: horizontal edits (`edits`) or redraws replayed in columns.
fn replay_saved_line(text: &str, replay_edits: bool) -> Option<String> {
    const TAB: usize = 8;
    let line: Vec<char> = text.chars().collect();
    let column_limit = super::text::u16_len(text) + (text.split('\t').count() - 1) * (TAB - 1);
    let mut columns: Vec<u32> = Vec::new();
    let mut prefixes: HashMap<usize, String> = HashMap::new();
    let mut suffixes: HashMap<usize, String> = HashMap::new();
    let mut base: Option<usize> = None;
    let mut wrote_prefix = false;
    let mut length = 0usize;
    let mut col = 0usize;
    let mut saved_col: Option<usize> = None;
    let mut cleared_prefix = 0usize;
    let mut dirty_start = usize::MAX;
    let mut dirty_end = 0usize;
    let mut plain_parts: Option<Vec<String>> = replay_edits.then(Vec::new);
    let mut plain_start = 0usize;
    let mut erase_budget = (4 * column_limit) as i64;

    let get = |columns: &Vec<u32>, at: usize| columns.get(at).copied().unwrap_or(0);
    macro_rules! skip_control {
        ($start:expr, $end:expr) => {{
            let (start, end) = ($start, $end);
            if start > plain_start
                && let Some(parts) = plain_parts.as_mut()
            {
                parts.push(line[plain_start..start].iter().collect());
            }
            plain_start = end;
        }};
    }
    macro_rules! move_to {
        ($next:expr) => {{
            base = None;
            wrote_prefix = false;
            col = $next;
        }};
    }
    macro_rules! clear_boundary {
        ($at:expr) => {{
            let at: usize = $at;
            if get(&columns, at) == 1 {
                suffixes.remove(&(at - 1));
                columns[at - 1] = 0;
                columns[at] = 0;
            }
        }};
    }
    macro_rules! clear_range {
        ($start:expr, $end:expr) => {{
            let (start, end): (usize, usize) = ($start, $end);
            if start >= end {
                true
            } else {
                erase_budget -= (end - start) as i64;
                if erase_budget < 0 {
                    false
                } else {
                    for slot in columns.iter_mut().take(end).skip(start) {
                        *slot = 0;
                    }
                    for at in start..end {
                        prefixes.remove(&at);
                        suffixes.remove(&at);
                    }
                    true
                }
            }
        }};
    }
    let mut index = 0;
    while index < line.len() {
        let point = line[index] as u32;
        if point == 0x1b || (0x80..=0x9f).contains(&point) {
            let start = index;
            if let Some((end, params, intermediates, command)) = saved_csi(&line, index) {
                index = end;
                skip_control!(start, index);
                if !replay_edits {
                    continue;
                }
                if intermediates || !params.chars().all(|c| c.is_ascii_digit() || c == ';') {
                    continue;
                }
                let mut split = params.splitn(3, ';');
                let number = |part: Option<&str>| -> Option<f64> {
                    part.map(|p| {
                        if p.is_empty() {
                            0.0
                        } else {
                            p.parse::<f64>().unwrap_or(f64::NAN)
                        }
                    })
                };
                let first_param = number(split.next());
                let second = number(split.next());
                let distance = match first_param {
                    Some(n) if n != 0.0 && !n.is_nan() => n,
                    _ => 1.0,
                };
                if command == 'K' && matches!(first_param, Some(0.0 | 1.0 | 2.0)) {
                    let mode = first_param.unwrap_or(0.0) as u8;
                    plain_parts = None;
                    if mode != 0 {
                        base = None;
                    }
                    wrote_prefix = false;
                    if mode == 2 {
                        erase_budget -= length as i64;
                        if erase_budget < 0 {
                            return None;
                        }
                        for slot in columns.iter_mut().take(length) {
                            *slot = 0;
                        }
                        length = 0;
                        cleared_prefix = 0;
                        dirty_start = usize::MAX;
                        dirty_end = 0;
                        prefixes.clear();
                        suffixes.clear();
                    } else {
                        let boundary = length.min(if mode == 0 { col } else { col + 1 });
                        if mode == 0 {
                            prefixes.remove(&length);
                            clear_boundary!(boundary);
                            if !clear_range!(boundary, length) {
                                return None;
                            }
                            length = boundary;
                            cleared_prefix = cleared_prefix.min(boundary);
                            dirty_end = dirty_end.min(boundary);
                        } else {
                            clear_boundary!(boundary);
                            if !clear_range!(dirty_start, dirty_end.min(boundary)) {
                                return None;
                            }
                            if !clear_range!(cleared_prefix, boundary) {
                                return None;
                            }
                            cleared_prefix = cleared_prefix.max(boundary);
                            dirty_start = dirty_start.max(boundary);
                        }
                        if dirty_start >= dirty_end {
                            dirty_start = usize::MAX;
                            dirty_end = 0;
                        }
                    }
                } else if command == 's' {
                    saved_col = Some(col);
                } else if command == 'u' && saved_col.is_some() {
                    move_to!(saved_col.unwrap_or(0));
                } else if command == 'E' || command == 'F' {
                    move_to!(0);
                } else if "CDGHf".contains(command) {
                    if "CDG".contains(command) {
                        plain_parts = None;
                    }
                    let next = match command {
                        'C' => col as f64 + distance,
                        'D' => col as f64 - distance,
                        'G' => distance - 1.0,
                        _ => match second {
                            Some(n) if n != 0.0 && !n.is_nan() => n - 1.0,
                            _ => 0.0,
                        },
                    };
                    let limit = length.max(col).max(column_limit) as f64;
                    move_to!(next.min(limit).max(0.0) as usize);
                }
                continue;
            }
            let esc = point == 0x1b;
            let mut introducer_index = index + 1;
            while esc && line.get(introducer_index) == Some(&'\0') {
                introducer_index += 1;
            }
            let introducer = line.get(introducer_index).copied();
            let osc = point == 0x9d || (esc && introducer == Some(']'));
            if osc
                || matches!(point, 0x90 | 0x98 | 0x9e | 0x9f)
                || (esc && introducer.is_some_and(|c| STRING_SEQUENCE_INTRODUCERS.contains(&c)))
            {
                let from = if esc { introducer_index + 1 } else { index + 1 };
                let mut found = None;
                let mut cursor = from;
                while cursor < line.len() {
                    let c = line[cursor];
                    if c == '\u{1b}' {
                        let mut after = cursor + 1;
                        while line.get(after) == Some(&'\0') {
                            after += 1;
                        }
                        if line.get(after) == Some(&'\\') {
                            found = Some((cursor, after + 1, false));
                        } else {
                            found = Some((cursor, cursor + 1, true));
                        }
                        break;
                    }
                    if matches!(c, '\u{9c}' | '\u{18}' | '\u{1a}') || (osc && c == '\u{7}') {
                        found = Some((cursor, cursor + 1, false));
                        break;
                    }
                    cursor += 1;
                }
                index = match found {
                    Some((at, _, true)) => at,
                    Some((_, end, false)) => end,
                    None => line.len(),
                };
            } else if esc {
                if replay_edits && introducer == Some('7') {
                    saved_col = Some(col);
                } else if replay_edits && introducer == Some('8') && saved_col.is_some() {
                    move_to!(saved_col.unwrap_or(0));
                }
                let escape_start = introducer_index - 1;
                index = match escape_length(&line, escape_start) {
                    None => line.len(),
                    Some(size) => escape_start + size,
                };
            } else {
                index += 1;
            }
            skip_control!(start, index);
            continue;
        }
        index += 1;
        if point == 0x09 {
            move_to!(col + TAB - (col % TAB));
            continue;
        }
        if point < 0x20 {
            base = None;
            wrote_prefix = false;
            if point == 0x0d {
                col = 0;
            } else if point == 0x08 {
                plain_parts = None;
                col = col.saturating_sub(1);
            }
            continue;
        }
        if point == 0x7f {
            continue;
        }
        let c = line[index - 1];
        let width = character_width(c);
        if col < cleared_prefix {
            dirty_start = dirty_start.min(col);
            dirty_end = dirty_end.max(cleared_prefix.min(col + width.max(1)));
        }
        if width == 0 {
            match base {
                None => {
                    prefixes.entry(col).or_default().push(c);
                    wrote_prefix = true;
                    length = length.max(col);
                }
                Some(at) => suffixes.entry(at).or_default().push(c),
            }
            continue;
        }
        let end = col + width;
        if end >= columns.len() {
            let grown = end.max(columns.len() * 2).max(32) + 1;
            columns.resize(grown, 0);
        }
        clear_boundary!(col);
        if get(&columns, end) == 1 {
            columns[end] = 0;
        }
        if !wrote_prefix {
            prefixes.remove(&col);
        }
        suffixes.remove(&col);
        columns[col] = point + 2;
        if width == 2 {
            columns[col + 1] = 1;
            prefixes.remove(&(col + 1));
            suffixes.remove(&(col + 1));
        }
        base = Some(col);
        wrote_prefix = false;
        col = end;
        length = length.max(end);
    }
    if let Some(mut parts) = plain_parts {
        parts.push(line[plain_start..].iter().collect());
        return Some(parts.concat());
    }
    let mut out = String::new();
    for at in 0..length {
        let cell = get(&columns, at);
        if let Some(prefix) = prefixes.get(&at) {
            out.push_str(prefix);
        }
        match cell {
            0 => out.push(' '),
            1 => {}
            code => out.push(char::from_u32(code - 2).unwrap_or('\u{fffd}')),
        }
        if let Some(suffix) = suffixes.get(&at) {
            out.push_str(suffix);
        }
    }
    if let Some(prefix) = prefixes.get(&length) {
        out.push_str(prefix);
    }
    Some(out)
}

fn lines(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(text)) => vec![text.clone()],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    }
}

fn output_text(value: Option<&Value>, stream: bool) -> String {
    let text = lines(value).concat();
    if stream {
        stream_text(&text)
    } else {
        strip_vt(&text)
    }
}

fn readable(text: &str) -> bool {
    text.chars()
        .any(|c| !super::text::is_js_space(c) && c != '\0')
}

fn stream_of(output: &Value) -> Option<(&str, &Value)> {
    let object = output.as_object()?;
    if object.get("output_type").and_then(Value::as_str) != Some("stream")
        || object.contains_key("data")
    {
        return None;
    }
    let name = object.get("name").and_then(Value::as_str)?;
    if name != "stdout" && name != "stderr" {
        return None;
    }
    let text = object.get("text")?;
    if !text.is_string() && !text.is_array() {
        return None;
    }
    Some((name, text))
}

fn cell_outputs(outputs: &[Value]) -> Vec<String> {
    let mut parts = Vec::new();
    let mut needs_line_break = false;
    let mut line = |parts: &mut Vec<String>, text: String, keep_empty: bool| {
        if keep_empty || text.chars().any(|c| c != '\0') {
            if needs_line_break {
                parts.push("\n".to_owned());
            }
            needs_line_break = !text.trim_end_matches('\0').ends_with('\n');
        }
        parts.push(text);
    };
    let mut stream_name: Option<&str> = None;
    let mut chunks: Vec<String> = Vec::new();
    let mut groups: Vec<Result<String, &Value>> = Vec::new();
    for output in outputs {
        let stream = stream_of(output);
        if stream_name.is_some() && stream_name != stream.map(|(name, _)| name) {
            groups.push(Ok(chunks.concat()));
            chunks.clear();
        }
        stream_name = stream.map(|(name, _)| name);
        match stream {
            Some((_, text)) => chunks.push(lines(Some(text)).concat()),
            None => groups.push(Err(output)),
        }
    }
    if stream_name.is_some() {
        groups.push(Ok(chunks.concat()));
    }
    for group in groups {
        let output = match group {
            Ok(text) => {
                line(&mut parts, stream_text(&text), false);
                continue;
            }
            Err(output) => output,
        };
        let Some(object) = output.as_object() else {
            continue;
        };
        if object.contains_key("text") {
            let stream = object.get("output_type").and_then(Value::as_str) == Some("stream");
            line(&mut parts, output_text(object.get("text"), stream), false);
        } else if let Some(data) = object.get("data").and_then(Value::as_object)
            && (data.contains_key("text/plain") || data.contains_key("text/markdown"))
        {
            let plain = output_text(data.get("text/plain"), false);
            let text = if data.contains_key("text/markdown") && !readable(&plain) {
                output_text(data.get("text/markdown"), false)
            } else {
                plain
            };
            line(&mut parts, text, false);
        } else if object.get("output_type").and_then(Value::as_str) == Some("error") {
            let name = output_text(object.get("ename"), false);
            let value = output_text(object.get("evalue"), false);
            let text = if object.contains_key("evalue") && readable(&format!("{name}{value}")) {
                format!("{name}: {value}")
            } else {
                format!("{name}{value}")
            };
            line(&mut parts, text, false);
            if object.contains_key("traceback") {
                for frame in lines(object.get("traceback")) {
                    line(&mut parts, strip_vt(&frame), true);
                }
            }
        }
    }
    parts
}

pub fn notebook(source: &str, out: &mut dyn Sink) -> Result<(), Stop> {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let book: Value =
        serde_json::from_str(source).map_err(|_| Stop::Fail("Invalid notebook".into()))?;
    let Some(cells) = book
        .get("cells")
        .and_then(Value::as_array)
        .filter(|_| book.is_object())
    else {
        return Err(Stop::Fail("Invalid notebook".into()));
    };
    for (index, cell) in cells.iter().enumerate() {
        if index >= 10_000 {
            return Err(Stop::Truncation("Notebook cell limit"));
        }
        let Some(object) = cell.as_object() else {
            continue;
        };
        let kind = object
            .get("cell_type")
            .and_then(Value::as_str)
            .filter(|kind| matches!(*kind, "code" | "markdown" | "raw"))
            .unwrap_or("markdown");
        let outputs = object
            .get("outputs")
            .and_then(Value::as_array)
            .map(|outputs| cell_outputs(outputs))
            .unwrap_or_default();
        out.put(Part::NotebookCell {
            heading: format!("## Cell {} ({kind})", index + 1),
            source: lines(object.get("source")),
            outputs,
        })?;
    }
    Ok(())
}
