//! Where an Antigravity edit lands (`AntigravityEditLocation.ts`): it reports bare old and new
//! snippets, and a chunk's line comes from its only match in the file as it was before the edit.

use std::fmt::Write as _;
use std::rc::Rc;

use serde_json::{Map, Value, json};

const PRE_EDIT_FILE_LIMIT: u64 = 1024 * 1024;
/// One budget covers every chunk of a call.
const EDIT_DIFF_BUDGET: usize = 1_000;
const EDIT_TEXT_BUDGET: usize = 256 * 1024;
const SNIPPET_LABEL: &str = " snippet, line unknown";
const CONTEXT: usize = 4;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Preview {
    Patch(String),
    /// No chunk could be placed; its hunks are labeled as snippets.
    Snippet(String),
    /// Too large or too uncertain to preview; the turn's checkpoint diff still shows it.
    Omitted,
}

/// Reads a small file for snippet matching; edits to large or unreadable files stay unlocated.
pub(super) fn read_pre_edit_file(path: &str) -> Option<String> {
    let info = std::fs::metadata(path).ok()?;
    if !info.is_file() || info.len() > PRE_EDIT_FILE_LIMIT {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The runtime accepts edit arguments in either casing; a present PascalCase value wins.
fn field<'a>(record: &'a Value, pascal: &str, snake: &str) -> &'a Value {
    if record[pascal].is_null() {
        &record[snake]
    } else {
        &record[pascal]
    }
}

struct Chunk<'a> {
    target: &'a str,
    replacement: &'a str,
    start: Option<usize>,
    end: Option<usize>,
}

/// The runtime reads a missing, 0 or invalid line as unspecified.
fn line_of(value: &Value) -> Option<usize> {
    value
        .as_f64()
        .filter(|line| *line >= 1.0 && line.fract() == 0.0)
        .map(|line| line as usize)
}

fn chunk(value: &Value) -> Option<Chunk<'_>> {
    Some(Chunk {
        target: field(value, "TargetContent", "target_content").as_str()?,
        replacement: field(value, "ReplacementContent", "replacement_content").as_str()?,
        start: line_of(field(value, "StartLine", "start_line")),
        end: line_of(field(value, "EndLine", "end_line")),
    })
}

/// `antigravityEditPatch`. `read` is given only while the edit is pending, when the file still
/// holds the old text.
pub(super) fn patch(
    path: &str,
    data: &Map<String, Value>,
    read: Option<fn(&str) -> Option<String>>,
) -> Option<Preview> {
    let input = data.get("rawInput")?;
    let listed = field(input, "ReplacementChunks", "replacement_chunks")
        .as_array()
        .filter(|chunks| !chunks.is_empty())
        .and_then(|chunks| chunks.iter().map(chunk).collect::<Option<Vec<_>>>());
    let mut chunks = match listed {
        Some(chunks) => chunks,
        None => vec![chunk(input)?],
    };
    if let [only] = chunks.as_mut_slice() {
        only.start = only.start.or_else(|| {
            let locations = data.get("locations")?.as_array()?;
            line_of(&locations.first()?["line"])
        });
    }
    let size: usize = chunks
        .iter()
        .map(|chunk| js_len(chunk.target) + js_len(chunk.replacement))
        .sum();
    if size > EDIT_TEXT_BUDGET {
        return Some(Preview::Omitted);
    }
    let file = read
        .and_then(|read| read(path))
        .map(|text| text.replace("\r\n", "\n"));
    let mut budget = EDIT_DIFF_BUDGET;
    let mut placed: Vec<(usize, Vec<Hunk>)> = Vec::new();
    let mut snippets: Vec<Hunk> = Vec::new();
    for chunk in &chunks {
        // Whether a changed final line break, or a cleared line, splits, joins or removes lines
        // depends on what follows the match. Only a whole-line delete is certain.
        let target_ends_line = chunk.target.ends_with('\n');
        let uncertain = if chunk.replacement.is_empty() {
            !target_ends_line
        } else {
            target_ends_line != chunk.replacement.ends_with('\n')
        };
        if uncertain {
            return Some(Preview::Omitted);
        }
        // A change to the line ending alone leaves no LF hunk to show.
        let Some(hunks) = snippet_hunks(chunk.target, chunk.replacement, budget)
            .filter(|hunks| !hunks.is_empty() || chunk.target == chunk.replacement)
        else {
            return Some(Preview::Omitted);
        };
        let changed = hunks
            .iter()
            .flat_map(|hunk| &hunk.lines)
            .filter(|line| line.starts_with(['+', '-']))
            .count();
        let Some(left) = budget.checked_sub(changed) else {
            return Some(Preview::Omitted);
        };
        budget = left;
        let target = chunk.target.replace("\r\n", "\n");
        let start = file.as_deref().and_then(|file| {
            unique_start_line(
                file,
                &target,
                chunk.start.unwrap_or(1),
                chunk.end.unwrap_or(usize::MAX),
            )
        });
        match start {
            Some(start) => placed.push((start, hunks)),
            None => snippets.extend(hunks),
        }
    }
    // A placed hunk beside an unplaced one would still number the unplaced one from line 1.
    if !placed.is_empty() && !snippets.is_empty() {
        return Some(Preview::Omitted);
    }
    placed.sort_by_key(|(start, _)| *start);
    let mut shift = 0isize;
    let mut located = Vec::new();
    for (start, hunks) in placed {
        let before = shift;
        for mut hunk in hunks {
            shift += hunk.new_lines as isize - hunk.old_lines as isize;
            hunk.old_start += start - 1;
            hunk.new_start = (hunk.new_start + start - 1).saturating_add_signed(before);
            located.push(hunk);
        }
    }
    if !located.is_empty() {
        return Some(Preview::Patch(formatted(path, &located, "")));
    }
    (!snippets.is_empty()).then(|| Preview::Snippet(formatted(path, &snippets, SNIPPET_LABEL)))
}

fn js_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The line of the snippet's only match starting within `from..=to`, if it spans whole lines.
fn unique_start_line(text: &str, snippet: &str, from: usize, to: usize) -> Option<usize> {
    if snippet.is_empty() {
        return None;
    }
    let mut found: Option<(usize, bool)> = None;
    let (mut line, mut line_start, mut search) = (1, 0, 0);
    while let Some(index) = text[search..].find(snippet).map(|at| at + search) {
        while let Some(next) = text[line_start..index].find('\n') {
            line += 1;
            line_start += next + 1;
        }
        if line > to {
            break;
        }
        // The next search starts one character on.
        search = index + text[index..].chars().next().map_or(1, char::len_utf8);
        if line < from {
            continue;
        }
        if found.is_some() {
            return None;
        }
        let end = index + snippet.len();
        let whole = index == line_start
            && (end == text.len() || snippet.ends_with('\n') || text[end..].starts_with('\n'));
        found = Some((line, whole));
    }
    found.filter(|(_, whole)| *whole).map(|(line, _)| line)
}

#[derive(Debug)]
struct Hunk {
    old_start: usize,
    old_lines: usize,
    new_start: usize,
    new_lines: usize,
    lines: Vec<String>,
}

fn snippet_hunks(old: &str, new: &str, max_edits: usize) -> Option<Vec<Hunk>> {
    let before = old.replace("\r\n", "\n");
    let after = new.replace("\r\n", "\n");
    // A target without its newline keeps the line's own newline, on both sides.
    let eol = if before.ends_with('\n') { "" } else { "\n" };
    let (before, after) = (before + eol, after + eol);
    let old: Vec<&str> = before.split_inclusive('\n').collect();
    let new: Vec<&str> = after.split_inclusive('\n').collect();
    Some(hunks_of(&diff_lines(&old, &new, max_edits)?, &old, &new))
}

/// `formatPatch` with file headers only; `label` follows each hunk's range.
fn formatted(path: &str, hunks: &[Hunk], label: &str) -> String {
    let mut out = format!("--- {path}\n+++ {path}\n");
    for hunk in hunks {
        // Unified diffs name the line before an empty side.
        let start = |start: usize, lines: usize| if lines == 0 { start - 1 } else { start };
        let _ = writeln!(
            out,
            "@@ -{},{} +{},{} @@{label}",
            start(hunk.old_start, hunk.old_lines),
            hunk.old_lines,
            start(hunk.new_start, hunk.new_lines),
            hunk.new_lines
        );
        for line in &hunk.lines {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Change {
    Same,
    Added,
    Removed,
}

struct Component {
    change: Change,
    count: usize,
    previous: Option<Rc<Component>>,
}

#[derive(Clone)]
struct Path {
    /// The next old line to read.
    old: usize,
    last: Option<Rc<Component>>,
}

impl Path {
    fn step(&self, change: Change) -> Self {
        let last = match &self.last {
            Some(last) if last.change == change => Component {
                change,
                count: last.count + 1,
                previous: last.previous.clone(),
            },
            last => Component {
                change,
                count: 1,
                previous: last.clone(),
            },
        };
        Self {
            old: self.old + usize::from(change == Change::Removed),
            last: Some(Rc::new(last)),
        }
    }

    /// Reads on over equal lines; the next new line to read.
    fn extend(&mut self, old: &[&str], new: &[&str], diagonal: isize) -> usize {
        let mut at = self.old.saturating_add_signed(-diagonal);
        let start = self.old;
        while at < new.len() && self.old < old.len() && old[self.old] == new[at] {
            at += 1;
            self.old += 1;
        }
        if self.old > start {
            self.last = Some(Rc::new(Component {
                change: Change::Same,
                count: self.old - start,
                previous: self.last.take(),
            }));
        }
        at
    }

    fn components(&self) -> Vec<(Change, usize)> {
        let mut found = Vec::new();
        let mut next = self.last.as_ref();
        while let Some(component) = next {
            found.push((component.change, component.count));
            next = component.previous.as_ref();
        }
        found.reverse();
        found
    }
}

/// jsdiff's search, so that a diff with several shortest answers picks the one Node shows.
/// `None` once it takes more than `max_edits`.
fn diff_lines(old: &[&str], new: &[&str], max_edits: usize) -> Option<Vec<(Change, usize)>> {
    let mut best: HashMapPaths = HashMapPaths::new();
    let mut first = Path { old: 0, last: None };
    let at = first.extend(old, new, 0);
    if first.old >= old.len() && at >= new.len() {
        return Some(first.components());
    }
    best.insert(0, first);
    let (mut lowest, mut highest) = (isize::MIN, isize::MAX);
    for edits in 1..=max_edits.min(old.len() + new.len()) as isize {
        let mut diagonal = lowest.max(-edits);
        while diagonal <= highest.min(edits) {
            let removed = best.remove(&(diagonal - 1));
            let added = best.get(&(diagonal + 1));
            let can_add = added.is_some_and(|path| {
                let at = path.old as isize - 1 - diagonal;
                0 <= at && at < new.len() as isize
            });
            let removed = removed.filter(|path| path.old < old.len());
            let mut path = match (removed, added.filter(|_| can_add)) {
                (Some(removed), Some(added)) if removed.old < added.old => {
                    added.step(Change::Added)
                }
                (Some(removed), _) => removed.step(Change::Removed),
                (None, Some(added)) => added.step(Change::Added),
                (None, None) => {
                    best.remove(&diagonal);
                    diagonal += 2;
                    continue;
                }
            };
            let at = path.extend(old, new, diagonal);
            if path.old >= old.len() && at >= new.len() {
                return Some(path.components());
            }
            if path.old >= old.len() {
                highest = highest.min(diagonal - 1);
            }
            if at >= new.len() {
                lowest = lowest.max(diagonal + 1);
            }
            best.insert(diagonal, path);
            diagonal += 2;
        }
    }
    None
}

type HashMapPaths = std::collections::HashMap<isize, Path>;

/// `structuredPatch`'s hunks. Every line here ends in its newline.
fn hunks_of(diff: &[(Change, usize)], old: &[&str], new: &[&str]) -> Vec<Hunk> {
    let mut hunks = Vec::new();
    let mut open: Option<(usize, usize, Vec<String>)> = None;
    let (mut old_line, mut new_line) = (1, 1);
    let shown = |mark: char, line: &str| format!("{mark}{}", line.trim_end_matches('\n'));
    for (index, (change, count)) in diff.iter().enumerate() {
        let lines = match change {
            Change::Added | Change::Same => &new[new_line - 1..new_line - 1 + count],
            Change::Removed => &old[old_line - 1..old_line - 1 + count],
        };
        if *change != Change::Same {
            let (_, _, range) = open.get_or_insert_with(|| {
                let before = match index.checked_sub(1).map(|at| diff[at]) {
                    Some((Change::Same, count)) => count.min(CONTEXT),
                    _ => 0,
                };
                let context = new[new_line - 1 - before..new_line - 1]
                    .iter()
                    .map(|line| shown(' ', line))
                    .collect();
                (old_line - before, new_line - before, context)
            });
            let mark = if *change == Change::Added { '+' } else { '-' };
            range.extend(lines.iter().map(|line| shown(mark, line)));
            if *change == Change::Added {
                new_line += count;
            } else {
                old_line += count;
            }
            continue;
        }
        if let Some((old_start, new_start, mut range)) = open.take() {
            let joins = *count <= CONTEXT * 2 && index + 1 < diff.len();
            let after = if joins { *count } else { (*count).min(CONTEXT) };
            range.extend(lines[..after].iter().map(|line| shown(' ', line)));
            if joins {
                open = Some((old_start, new_start, range));
            } else {
                hunks.push(Hunk {
                    old_start,
                    old_lines: old_line - old_start + after,
                    new_start,
                    new_lines: new_line - new_start + after,
                    lines: range,
                });
            }
        }
        old_line += count;
        new_line += count;
    }
    if let Some((old_start, new_start, lines)) = open {
        hunks.push(Hunk {
            old_start,
            old_lines: old_line - old_start,
            new_start,
            new_lines: new_line - new_start,
            lines,
        });
    }
    hunks
}

/// `withAntigravityEditPatches`: gives each diff of an edit the patch its row and card show.
pub(super) fn with_patches(
    content: Vec<Value>,
    data: &Map<String, Value>,
    pending: bool,
) -> Vec<Value> {
    content
        .into_iter()
        .map(|mut entry| {
            if entry["type"] != "diff" || !entry["path"].is_string() {
                return entry;
            }
            let omitted = json!({"format": "omitted"});
            // Keep the first patch: once the edit runs, the file no longer holds the old text. A
            // later update's shared text budget can cut or drop it, and a cut patch would misplace
            // the hunk.
            if let Some(patch) = entry.get("patch") {
                let cut = patch.is_object()
                    && patch["format"] != "omitted"
                    && patch["text"]
                        .as_str()
                        .is_none_or(|text| text.starts_with(super::protocol::TRUNCATED));
                if cut {
                    entry["patch"] = omitted;
                }
                return entry;
            }
            // Bounding keeps only the tail of long text, so a cut snippet cannot be located.
            let cut = [
                data.get("rawInput").unwrap_or(&Value::Null),
                &entry["oldText"],
                &entry["newText"],
            ]
            .into_iter()
            .any(has_truncated_text);
            if cut {
                entry["patch"] = omitted;
                return entry;
            }
            let path = entry["path"].as_str().unwrap_or_default().to_owned();
            let read = pending.then_some(read_pre_edit_file as fn(&str) -> Option<String>);
            // A truncated patch would no longer parse, and bare snippets would render at line 1.
            let fits = |text: &str| js_len(text) <= super::protocol::TEXT_LIMIT;
            entry["patch"] = match patch(&path, data, read) {
                None => return entry,
                Some(Preview::Patch(text)) if fits(&text) => json!({"text": text}),
                Some(Preview::Snippet(text)) if fits(&text) => {
                    json!({"format": "snippet", "text": text})
                }
                Some(_) => omitted,
            };
            entry
        })
        .collect()
}

fn has_truncated_text(value: &Value) -> bool {
    match value {
        Value::String(text) => text.starts_with(super::protocol::TRUNCATED),
        Value::Array(items) => items.iter().any(has_truncated_text),
        Value::Object(fields) => fields.values().any(has_truncated_text),
        _ => false,
    }
}
