//! What a review guide is written from and what is kept of it (`buildReviewGuidePrompt`,
//! `pullRequestReviewGuideInput.ts`, `pullRequestReviewGuideNormalize.ts`).

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use crate::orchestration::title_prompt::{js_trim, limit_section};

/// The output schema of `buildReviewGuidePrompt`.
pub(super) const SCHEMA: &str = include_str!("schema.json");
const INSTRUCTIONS: &str = include_str!("prompt.txt");
const SETTLED_REMARK_CHARS: usize = 200;
const MAX_EXCERPT_LINES: i64 = 25;
const ATTENTION_KINDS: [&str; 5] = ["tradeoff", "contract", "product", "risk", "accessibility"];

/// A layer of the stack the change belongs to; `head` is null when its commit is not here.
pub(super) struct Layer {
    pub number: u64,
    pub title: Option<String>,
    pub state: String,
    pub head: Option<String>,
}

/// `buildReviewGuidePrompt` over `reviewGuideInputFromPullRequest`.
pub(super) fn prompt(
    detail: &Value,
    activity: &Value,
    base: &str,
    layers: &[Layer],
    preferences: &str,
) -> String {
    let number = detail["number"].as_u64().unwrap_or_default();
    let text = |key: &str| detail[key].as_str().unwrap_or_default();
    let or = |text: &str, fallback: &str| {
        let text = js_trim(text);
        limit_section(if text.is_empty() { fallback } else { text }, 8_000)
    };
    let mut lines = vec![
        INSTRUCTIONS
            .trim_end()
            .replace("{number}", &number.to_string())
            .replace("{base}", base)
            .replace("{baseBranch}", text("baseBranch")),
        String::new(),
        format!("<pr_title>{}</pr_title>", text("title")),
        String::new(),
        "Author's description:".into(),
        "<pr_description>".into(),
        or(text("body"), "(none)"),
        "</pr_description>".into(),
        String::new(),
        "Already settled in review:".into(),
        "<settled_review>".into(),
        or(&settled_review(activity), "(nothing)"),
        "</settled_review>".into(),
    ];
    if layers.len() >= 2 {
        lines.extend([
            String::new(),
            "This change is one layer of a stack, listed bottom first:".into(),
        ]);
        lines.extend(layers.iter().enumerate().map(|(index, layer)| {
            let is_this = layer.number == number;
            let role = if is_this { " (this change)" } else { "" };
            let place = match &layer.head {
                _ if is_this => String::new(),
                Some(head) => format!(", head {head}"),
                None => ", head not available".into(),
            };
            let state = match layer.state.as_str() {
                "open" => String::new(),
                state => format!(", {state}"),
            };
            let title = layer
                .title
                .as_deref()
                .map(js_trim)
                .filter(|t| !t.is_empty());
            let title = title.unwrap_or("(untitled)");
            format!(
                "{}. #{}{role}: {title}{state}{place}",
                index + 1,
                layer.number
            )
        }));
        lines.extend([
            String::new(),
            "The stack is reviewed one layer at a time and this guide covers only this layer. The other layers are context: where this layer uses something a lower layer introduced, or adds something nothing uses until a higher layer, a note or summary may say so in a phrase, naming the layer as #number (\"added in #12\", \"wired into the UI in #15\"). Read another layer only to check such a seam, with git diff <this head> <that head> or git show <that head>:<path>. Never excerpt another layer's code, never list its files, and never judge it.".into(),
        ]);
    }
    let preferences = js_trim(preferences);
    if !preferences.is_empty() {
        lines.extend([
            String::new(),
            "The maintainer's preferences for guides:".into(),
            limit_section(preferences, 4_000),
            String::new(),
            "Follow these for tone, emphasis, ordering, and what to dwell on or skip. They do not change the JSON format, the coverage rule, or the rules on line numbers and excerpt ranges.".into(),
        ]);
    }
    lines.join("\n")
}

/// `settledReviewSummary`: the opening remark of every resolved or outdated review thread.
fn settled_review(activity: &Value) -> String {
    let threads = activity["reviewThreads"].as_array().into_iter().flatten();
    let remarks = threads.filter_map(|thread| {
        let is_resolved = thread["isResolved"] == true;
        if !is_resolved && thread["isOutdated"] != true {
            return None;
        }
        let opener = thread["comments"].get(0)?;
        let state = if is_resolved { "resolved" } else { "outdated" };
        Some(format!(
            "- {} ({state}, {}): {}",
            thread["path"].as_str().unwrap_or_default(),
            opener["author"]["login"].as_str().unwrap_or("ghost"),
            one_line(opener["body"].as_str().unwrap_or_default())
        ))
    });
    remarks.collect::<Vec<_>>().join("\n")
}

fn one_line(text: &str) -> String {
    static COMMENT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?s)<!--.*?-->").expect("a valid built-in pattern"));
    let is_space = |c: char| js_trim(c.encode_utf8(&mut [0; 4])).is_empty();
    let text = COMMENT.replace_all(text, "");
    let words = text.split(is_space).filter(|word| !word.is_empty());
    let flat = words.collect::<Vec<_>>().join(" ");
    let units: Vec<u16> = flat.encode_utf16().collect();
    if units.len() <= SETTLED_REMARK_CHARS {
        return flat;
    }
    let splits_pair = (0xD800..0xDC00).contains(&units[SETTLED_REMARK_CHARS - 1])
        && (0xDC00..0xE000).contains(&units[SETTLED_REMARK_CHARS]);
    let end = SETTLED_REMARK_CHARS - usize::from(splits_pair);
    format!("{}…", String::from_utf16_lossy(&units[..end]))
}

/// The reply has the output schema's shape.
pub(super) fn accepts(reply: &Value) -> bool {
    let strings = |value: &Value, keys: &[&str]| keys.iter().all(|key| value[key].is_string());
    let all = |value: &Value, check: &dyn Fn(&Value) -> bool| {
        value
            .as_array()
            .is_some_and(|items| items.iter().all(check))
    };
    let number = |value: &Value| integer(value).is_some();
    all(&reply["stops"], &|stop| {
        let attention = &stop["attention"];
        strings(stop, &["title", "summary"])
            && (stop.get("attention") == Some(&Value::Null)
                || (attention["kind"].as_str()).is_some_and(|kind| ATTENTION_KINDS.contains(&kind))
                    && attention["note"].is_string())
            && all(&stop["excerpts"], &|excerpt| {
                strings(excerpt, &["path", "caption"])
                    && matches!(excerpt["side"].as_str(), Some("new" | "old"))
                    && number(&excerpt["start"])
                    && number(&excerpt["end"])
            })
            && all(&stop["files"], &|file| strings(file, &["path", "note"]))
            && all(&stop["notes"], &|note| {
                strings(note, &["path", "title", "body"]) && number(&note["line"])
            })
            && all(&stop["questions"], &Value::is_string)
    })
}

/// `Schema.Int`: also a whole number written with a fraction.
fn integer(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| {
        let number = value.as_f64()?;
        (number.fract() == 0.0 && number.abs() <= 9_007_199_254_740_991.0).then_some(number as i64)
    })
}

#[derive(Clone, Copy)]
struct Range {
    start: i64,
    end: i64,
}

#[derive(Default)]
struct Hunks {
    new: Vec<Range>,
    old: Vec<Range>,
}

/// `ReviewGuideChange`: the changed files and, per file, the lines its hunks cover.
pub(super) struct Change {
    files: Vec<String>,
    hunks: HashMap<String, Hunks>,
}

/// `headerPath`: git quotes a name holding a tab, quote or backslash, and ends an unquoted name
/// holding a space with a tab.
fn header_path(line: &str, prefix: &str) -> Option<String> {
    let rest = &line[4..];
    let token = rest.split('\t').next().unwrap_or_default();
    let path = if token.starts_with('"') {
        unquote(token)
    } else {
        token.to_owned()
    };
    path.strip_prefix(prefix).map(str::to_owned)
}

/// `unquoteGitPatchPath`: octal escapes stand for bytes.
fn unquote(token: &str) -> String {
    let body = token
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(token)
        .as_bytes();
    let mut bytes = Vec::with_capacity(body.len());
    let mut at = 0;
    while at < body.len() {
        if body[at] != b'\\' {
            bytes.push(body[at]);
            at += 1;
            continue;
        }
        let Some(&escaped) = body.get(at + 1) else {
            bytes.push(b'\\');
            break;
        };
        let octal = body
            .get(at + 1..at + 4)
            .filter(|digits| digits.iter().all(|digit| (b'0'..=b'7').contains(digit)));
        if let Some(digits) = octal {
            let value = digits
                .iter()
                .fold(0u32, |value, digit| value * 8 + u32::from(digit - b'0'));
            bytes.push((value & 0xff) as u8);
            at += 4;
            continue;
        }
        bytes.push(match escaped {
            b'a' => 0x07,
            b'b' => 0x08,
            b'f' => 0x0c,
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'v' => 0x0b,
            other => other,
        });
        at += 2;
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// `parseReviewGuideChange` over `git diff --name-only -z` and `git diff --unified=0`.
pub(super) fn parse_change(names: &str, patch: &str) -> Change {
    static HEADER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^@@ -([0-9]+)(?:,([0-9]+))? \+([0-9]+)(?:,([0-9]+))? @@")
            .expect("a valid built-in pattern")
    });
    let mut hunks: HashMap<String, Hunks> = HashMap::new();
    let mut old_path = None;
    let mut current: Option<String> = None;
    // Inside a file's hunks a `--- ` or `+++ ` line is a removed or added source line.
    let mut in_hunks = false;
    for line in patch.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.starts_with("diff --git ") {
            old_path = None;
            current = None;
            in_hunks = false;
        } else if !in_hunks && line.starts_with("--- ") {
            old_path = header_path(line, "a/");
        } else if !in_hunks && line.starts_with("+++ ") {
            if let Some(path) = header_path(line, "b/").or_else(|| old_path.clone()) {
                hunks.entry(path.clone()).or_default();
                current = Some(path);
            }
        } else if let Some(path) = &current
            && let Some(header) = HEADER.captures(line)
        {
            in_hunks = true;
            let range = |start: usize, count: usize| {
                let number = |group: usize| header.get(group)?.as_str().parse::<i64>().ok();
                let (start, lines) = (number(start)?, number(count).unwrap_or(1));
                (lines > 0).then(|| Range {
                    start,
                    end: start + lines - 1,
                })
            };
            let file = hunks.entry(path.clone()).or_default();
            file.old.extend(range(1, 2));
            file.new.extend(range(3, 4));
        }
    }
    let files = names.split('\0').filter(|path| !path.is_empty());
    Change {
        files: files.map(str::to_owned).collect(),
        hunks,
    }
}

#[derive(Clone, PartialEq)]
struct Excerpt {
    path: String,
    side: String,
    start: i64,
    end: i64,
    caption: String,
}

/// `clampExcerpt`: the parts of an excerpt that lie in the change's hunks.
fn clamp(excerpt: &Value, change: &Change) -> Vec<Excerpt> {
    let text = |key: &str| excerpt[key].as_str().unwrap_or_default().to_owned();
    let line = |key: &str| integer(&excerpt[key]).unwrap_or_default();
    let start = line("start").min(line("end"));
    let end = line("start").max(line("end"));
    let (path, side) = (text("path"), text("side"));
    let hunks = change.hunks.get(&path).map(|hunks| match side.as_str() {
        "old" => &hunks.old,
        _ => &hunks.new,
    });
    let within = hunks
        .into_iter()
        .flatten()
        .filter(|hunk| hunk.start <= end && start <= hunk.end);
    within
        .enumerate()
        .map(|(index, hunk)| Excerpt {
            path: path.clone(),
            side: side.clone(),
            start: start.max(hunk.start),
            end: end.min(hunk.end),
            caption: if index == 0 {
                text("caption")
            } else {
                String::new()
            },
        })
        .collect()
}

/// `mergeExcerpts`: excerpts that touch become one, at most [`MAX_EXCERPT_LINES`] long.
fn merge(excerpts: Vec<Excerpt>) -> Vec<Excerpt> {
    let mut merged: Vec<Excerpt> = Vec::new();
    for excerpt in excerpts {
        let touches = |other: &Excerpt| {
            other.path == excerpt.path
                && other.side == excerpt.side
                && other.start <= excerpt.end + 1
                && excerpt.start <= other.end + 1
        };
        let Some(first) = merged.iter().position(touches) else {
            merged.push(excerpt);
            continue;
        };
        // An excerpt can bridge several earlier ones; they all fold into the first.
        let mut combined = merged[first].clone();
        combined.start = combined.start.min(excerpt.start);
        combined.end = combined.end.max(excerpt.end);
        for other in merged.iter().skip(first + 1).filter(|other| touches(other)) {
            combined.start = combined.start.min(other.start);
            combined.end = combined.end.max(other.end);
            if combined.caption.is_empty() {
                combined.caption.clone_from(&other.caption);
            }
        }
        if combined.caption.is_empty() {
            combined.caption.clone_from(&excerpt.caption);
        }
        let mut index = 0;
        merged.retain(|other| {
            index += 1;
            index - 1 <= first || !touches(other)
        });
        merged[first] = combined;
    }
    for excerpt in &mut merged {
        excerpt.end = excerpt.end.min(excerpt.start + MAX_EXCERPT_LINES - 1);
    }
    merged
}

/// `normalizeReviewGuide`: the guide's stops, held to what the change really touches, with every
/// changed file in one of them. `None` when a kept text cannot be stored (`TrimmedNonEmptyString`).
pub(super) fn normalize(guide: &Value, change: &Change) -> Option<Vec<Value>> {
    let changed: HashSet<&str> = change.files.iter().map(String::as_str).collect();
    let items = |value: &Value| value.as_array().cloned().unwrap_or_default();
    let is_filled = |value: &Value| !js_trim(value.as_str().unwrap_or_default()).is_empty();
    let is_changed = |item: &Value| changed.contains(item["path"].as_str().unwrap_or_default());
    let mut stops = Vec::new();
    for stop in items(&guide["stops"]) {
        if !is_filled(&stop["title"]) {
            continue;
        }
        let excerpts = items(&stop["excerpts"]);
        let clamped = excerpts.iter().filter(|excerpt| is_changed(excerpt));
        let excerpts = merge(clamped.flat_map(|excerpt| clamp(excerpt, change)).collect());
        let files: Vec<Value> = items(&stop["files"])
            .into_iter()
            .filter(is_changed)
            .collect();
        let mut notes = items(&stop["notes"]);
        notes.retain(|note| {
            let line = integer(&note["line"]).unwrap_or_default();
            is_filled(&note["title"])
                && excerpts.iter().any(|excerpt| {
                    note["path"] == excerpt.path.as_str()
                        && excerpt.start <= line
                        && line <= excerpt.end
                })
        });
        let mut questions = items(&stop["questions"]);
        questions.retain(is_filled);
        let has_attention = is_filled(&stop["attention"]["note"]);
        let is_trimmed = |value: &Value| value.as_str().is_some_and(|text| js_trim(text) == text);
        let kept_as_is = is_trimmed(&stop["title"])
            && (!has_attention || is_trimmed(&stop["attention"]["note"]))
            && notes.iter().all(|note| is_trimmed(&note["title"]))
            && questions.iter().all(is_trimmed);
        if !kept_as_is {
            return None;
        }
        stops.push((stop, excerpts, files, notes, questions, has_attention));
    }
    let mut placed: HashSet<String> = stops
        .iter()
        .flat_map(|(_, excerpts, ..)| excerpts.iter().map(|excerpt| excerpt.path.clone()))
        .collect();
    let mut kept = Vec::new();
    for (stop, excerpts, files, notes, questions, has_attention) in stops {
        let files: Vec<Value> = files
            .into_iter()
            .filter(|file| !placed.contains(file["path"].as_str().unwrap_or_default()))
            .collect();
        placed.extend(
            files
                .iter()
                .filter_map(|file| file["path"].as_str().map(str::to_owned)),
        );
        let files = files.iter().map(|file| match &file["note"] {
            note if is_filled(note) => json!({"path": file["path"], "note": note}),
            _ => json!({"path": file["path"]}),
        });
        let attention = &stop["attention"];
        kept.push(json!({
            "title": stop["title"],
            "summary": stop["summary"],
            "attention": has_attention
                .then(|| json!({"kind": attention["kind"], "note": attention["note"]})),
            "excerpts": excerpts.iter().map(|excerpt| json!({
                "path": excerpt.path,
                "side": excerpt.side,
                "start": excerpt.start,
                "end": excerpt.end,
                "caption": excerpt.caption,
            })).collect::<Vec<_>>(),
            "files": files.collect::<Vec<_>>(),
            "notes": notes.iter().map(|note| json!({
                "path": note["path"],
                "line": integer(&note["line"]),
                "title": note["title"],
                "body": note["body"],
            })).collect::<Vec<_>>(),
            "questions": questions,
        }));
    }
    let unplaced = change.files.iter().filter(|path| !placed.contains(*path));
    let unplaced: Vec<Value> = unplaced.map(|path| json!({"path": path})).collect();
    if !unplaced.is_empty() {
        kept.push(json!({
            "title": "Other files",
            "summary": "Changed files the tour does not otherwise cover.",
            "attention": null,
            "excerpts": [],
            "files": unplaced,
            "notes": [],
            "questions": [],
        }));
    }
    Some(kept)
}
