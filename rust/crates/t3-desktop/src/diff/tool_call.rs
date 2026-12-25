//! What one file edit of an agent changed (`toolCallDiff`), from what its provider recorded: a
//! complete patch, bare hunks, a new file's contents, or the text before and after.

use serde_json::Value;
use similar::{ChangeTag, TextDiff};

use super::patch::{self, FileDiff, Kind, Line};
use crate::i18n::t;

const CUT: &str = "\n… output truncated for transport";
/// `MAX_EDIT_LENGTH`'s stand-in: a larger difference is shown as the two texts.
const LONGEST: std::time::Duration = std::time::Duration::from_millis(500);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Operation {
    Add,
    Delete,
    Change,
}

/// An edit as the Diff panel shows it.
#[derive(Default)]
pub struct Edit {
    pub files: Vec<FileDiff>,
    /// Without a diff: the recorded text and what it is.
    pub content: Vec<(&'static str, String)>,
    pub truncated: bool,
    /// Files the edit changed, of which the patch may leave some out.
    pub recorded: usize,
}

fn recorded(item: &Value, name: &str) -> (Option<String>, bool) {
    match item[name].as_str() {
        Some(text) => match text.strip_suffix(CUT) {
            Some(text) => (Some(text.to_owned()), true),
            None => (Some(text.to_owned()), false),
        },
        None => (None, false),
    }
}

/// `patch` with a `diff --git` line before every file, which is what the parser reads.
fn with_headers(patch: &str) -> String {
    if patch.starts_with("diff --git ") {
        return patch.to_owned();
    }
    let lines: Vec<&str> = patch.split('\n').collect();
    let mut out = String::with_capacity(patch.len() + 64);
    // Lines a hunk still has on its old and new side: a removed `-- x` looks like a header.
    let (mut old, mut new) = (0u32, 0u32);
    for (at, line) in lines.iter().enumerate() {
        if old > 0 || new > 0 {
            match line.as_bytes().first() {
                Some(b'+') => new = new.saturating_sub(1),
                Some(b'-') => old = old.saturating_sub(1),
                Some(b'\\') => {}
                _ => (old, new) = (old.saturating_sub(1), new.saturating_sub(1)),
            }
        } else if let Some((_, removed, _, added)) = patch::hunk_header(line) {
            (old, new) = (removed, added);
        } else if let Some(before) = line.strip_prefix("--- ")
            && let Some(after) = lines.get(at + 1).and_then(|next| next.strip_prefix("+++ "))
        {
            let name = |raw: &str| patch::clean_path(raw.split('\t').next().unwrap_or(raw));
            let (before, after) = (name(before), name(after));
            let (from, to) = (
                before.as_ref().or(after.as_ref()),
                after.as_ref().or(before.as_ref()),
            );
            let quoted = |side: &str, name: Option<&String>| {
                Value::from(format!("{side}/{}", name.map_or("", String::as_str))).to_string()
            };
            out.push_str(&format!(
                "diff --git {} {}\n",
                quoted("a", from),
                quoted("b", to)
            ));
        }
        out.push_str(line);
        if at + 1 < lines.len() {
            out.push('\n');
        }
    }
    out
}

/// One file's hunks (or whole contents) under a header naming it.
fn named(hunks: &str, from: &str, to: &str, operation: Operation) -> String {
    let quoted = |side: &str, name: &str| Value::from(format!("{side}/{name}")).to_string();
    let (a, b) = (quoted("a", from), quoted("b", to));
    let nothing = || "/dev/null".to_owned();
    let before = if operation == Operation::Add {
        nothing()
    } else {
        a.clone()
    };
    let after = if operation == Operation::Delete {
        nothing()
    } else {
        b.clone()
    };
    format!("diff --git {a} {b}\n--- {before}\n+++ {after}\n{hunks}")
}

/// A whole file as one added or removed hunk.
fn whole(contents: &str, operation: Operation) -> String {
    let ends = contents.ends_with('\n');
    let lines: Vec<&str> = contents
        .strip_suffix('\n')
        .unwrap_or(contents)
        .split('\n')
        .collect();
    let (sign, range) = if operation == Operation::Add {
        ('+', format!("-0,0 +1,{}", lines.len()))
    } else {
        ('-', format!("-1,{} +0,0", lines.len()))
    };
    let mut hunk = format!("@@ {range} @@\n");
    for line in lines {
        hunk.push(sign);
        hunk.push_str(line);
        hunk.push('\n');
    }
    if !ends {
        hunk.push_str("\\ No newline at end of file\n");
    }
    hunk
}

/// Whether a parsed patch of an added or deleted file is one, and not contents that look like it.
fn describes(files: &[FileDiff], changes: &[Value]) -> bool {
    let named = |file: &FileDiff| {
        let path = file.path.replace('\\', "/");
        changes.iter().any(|change| {
            let recorded = change["path"]
                .as_str()
                .unwrap_or_default()
                .replace('\\', "/");
            let one_sided = match change["operation"].as_str() {
                Some("add") => file.deletions == 0,
                Some("delete") => file.additions == 0,
                _ => true,
            };
            one_sided && (recorded == path || recorded.ends_with(&format!("/{path}")))
        })
    };
    !files.is_empty()
        && files
            .iter()
            .all(|file| (!file.hunks.is_empty() || changes.len() > 1) && named(file))
}

/// `toolCallPatch`.
fn files_of(patch: &str, item: &Value) -> Vec<FileDiff> {
    let none = Vec::new();
    let changes = item["changes"].as_array().unwrap_or(&none);
    let change = changes.first();
    let of = |name: &str| change.and_then(|change| change[name].as_str());
    let has_several =
        changes.len() > 1 && (patch.starts_with("Index: ") || patch.starts_with("diff --git "));
    let operation = match of("operation") {
        Some("add") if !has_several => Operation::Add,
        Some("delete") if !has_several => Operation::Delete,
        _ => Operation::Change,
    };
    let file = item["fileName"].as_str().unwrap_or_default();
    let (from, to) = (of("oldPath").unwrap_or(file), of("path").unwrap_or(file));
    let is_patch = patch.starts_with("diff --git ") || patch.starts_with("--- ");
    if operation == Operation::Change {
        if patch.trim_start().starts_with("@@ ") {
            return patch::parse(&named(patch.trim_start(), from, to, operation));
        }
        return patch::parse(&with_headers(patch));
    }
    if is_patch {
        let files = patch::parse(&with_headers(patch));
        if describes(&files, changes) {
            return files;
        }
    }
    patch::parse(&named(&whole(patch, operation), from, to, operation))
}

/// Claude records absolute paths; files under the workspace are named relative to it, as other
/// diffs do.
fn relative(path: &str, root: &str) -> String {
    let root = root.trim_end_matches(['/', '\\']);
    let bare = root.trim_start_matches('/');
    if bare.is_empty() {
        return path.to_owned();
    }
    path.strip_prefix(root)
        // `a//home/x` loses a slash with its side.
        .or_else(|| path.strip_prefix(bare))
        .and_then(|rest| rest.strip_prefix(['/', '\\']))
        .unwrap_or(path)
        .to_owned()
}

/// `hideWhitespaceChanges`: what `git diff -w` leaves of each hunk that has both sides.
fn hide_whitespace(file: &mut FileDiff) {
    for hunk in &mut file.hunks {
        let count = |kind| hunk.lines.iter().filter(|line| line.kind == kind).count();
        if count(Kind::Addition) == 0 || count(Kind::Deletion) == 0 {
            continue;
        }
        let side = |other: Kind| -> Vec<&Line> {
            hunk.lines
                .iter()
                .filter(|line| line.kind != other)
                .collect()
        };
        let (old, new) = (side(Kind::Addition), side(Kind::Deletion));
        let bare = |lines: &[&Line]| -> Vec<String> {
            lines
                .iter()
                .map(|line| line.text.replace([' ', '\t', '\r', '\n'], ""))
                .collect()
        };
        let (bare_old, bare_new) = (bare(&old), bare(&new));
        let (words_old, words_new): (Vec<&str>, Vec<&str>) = (
            bare_old.iter().map(String::as_str).collect(),
            bare_new.iter().map(String::as_str).collect(),
        );
        let diff = TextDiff::configure()
            .timeout(LONGEST)
            .diff_slices(&words_old, &words_new);
        let lines: Vec<Line> = diff
            .iter_all_changes()
            .filter_map(|change| {
                let line = |kind, from: &Line| Line {
                    kind,
                    text: from.text.clone(),
                    old: change.old_index().and_then(|at| old[at].old),
                    new: change.new_index().and_then(|at| new[at].new),
                    emphasis: Vec::new(),
                };
                Some(match change.tag() {
                    ChangeTag::Equal => line(Kind::Context, new.get(change.new_index()?)?),
                    ChangeTag::Delete => line(Kind::Deletion, old.get(change.old_index()?)?),
                    ChangeTag::Insert => line(Kind::Addition, new.get(change.new_index()?)?),
                })
            })
            .collect();
        hunk.lines = lines;
        patch::emphasize(hunk);
    }
    file.count();
}

/// Reads the edit out of its turn item. Slow for a large one: not for the UI's thread.
pub fn read(item: &Value, root: &str, ignores_whitespace: bool) -> Edit {
    let (diff, diff_cut) = recorded(item, "diffStr");
    let changes = item["changes"].as_array().map_or(0, Vec::len);
    let operation = item["changes"][0]["operation"].as_str();
    let is_empty = diff.as_deref() == Some("");
    let (before, before_cut) = recorded(item, "oldStr");
    let (after, after_cut) = recorded(item, "newStr");
    let empty = |wanted: &str| (operation == Some(wanted) && is_empty).then(String::new);
    let (before, after) = (
        before.or_else(|| empty("delete")),
        after.or_else(|| empty("add")),
    );
    let truncated = diff_cut || before_cut || after_cut;
    let has_patch = diff.as_ref().is_some_and(|diff| !diff.trim().is_empty());

    let mut files = Vec::new();
    if let (false, false, true, Some(before), Some(after)) = (
        has_patch,
        truncated,
        item["status"] == "completed" && changes <= 1,
        &before,
        &after,
    ) && before != after
    {
        let name = |name: &str| {
            item["changes"][0][name]
                .as_str()
                .or(item["fileName"].as_str())
                .unwrap_or_default()
        };
        let diff = TextDiff::configure()
            .timeout(LONGEST)
            .diff_lines(before.as_str(), after.as_str());
        let hunks = diff.unified_diff().context_radius(3).to_string();
        files = patch::parse(&named(
            &hunks,
            name("oldPath"),
            name("path"),
            Operation::Change,
        ));
    } else if let Some(diff) = diff.filter(|_| has_patch) {
        // A cut inside a later file's header leaves a section without a hunk.
        let last = diff.rfind("\ndiff --git ").max(diff.rfind("\nIndex: "));
        let diff = match last {
            Some(at) if diff_cut && changes > 1 && !diff[at..].contains("\n@@") => &diff[..=at],
            _ => &diff,
        };
        files = files_of(diff, item);
    }
    for file in &mut files {
        file.path = relative(&file.path, root);
        file.prev_path = file.prev_path.take().map(|path| relative(&path, root));
        if ignores_whitespace {
            hide_whitespace(file);
        }
    }
    let content = if has_patch || !files.is_empty() {
        Vec::new()
    } else {
        [
            (t("Recorded content before"), before),
            (t("Recorded content after"), after),
        ]
        .into_iter()
        .filter_map(|(label, text)| Some((label, text?)))
        .collect()
    };
    Edit {
        files,
        content,
        truncated,
        recorded: changes,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn paths(edit: &Edit) -> Vec<(&str, usize, usize)> {
        edit.files
            .iter()
            .map(|file| (file.path.as_str(), file.additions, file.deletions))
            .collect()
    }

    #[test]
    fn every_recorded_shape_of_an_edit_becomes_a_diff() {
        let read = |item: Value| read(&item, "/home/me/app", false);
        let bare = read(json!({
            "fileName": "/home/me/app/src/a.rs",
            "diffStr": "@@ -1,2 +1,2 @@\n one\n-two\n+2",
        }));
        assert_eq!(paths(&bare), [("src/a.rs", 1, 1)]);

        let unified = read(json!({
            "fileName": "a.sql",
            "diffStr": "--- a/a.sql\n+++ b/a.sql\n@@ -1,2 +1,1 @@\n--- a comment\n one\n",
        }));
        assert_eq!(paths(&unified), [("a.sql", 0, 1)]);

        let added = read(json!({
            "fileName": "new.md",
            "diffStr": "--- not a patch\n+++ either\n",
            "changes": [{ "operation": "add", "path": "new.md" }],
        }));
        assert_eq!(paths(&added), [("new.md", 2, 0)]);

        let texts = read(json!({
            "fileName": "a.txt", "status": "completed", "oldStr": "a\nb\n", "newStr": "a\nc\n",
        }));
        assert_eq!(paths(&texts), [("a.txt", 1, 1)]);

        let running = read(json!({
            "fileName": "a.txt", "status": "running", "oldStr": "a", "newStr": "b",
        }));
        assert!(running.files.is_empty());
        assert_eq!(running.content.len(), 2);
    }

    #[test]
    fn hidden_whitespace_leaves_the_real_change() {
        let edit = read(
            &json!({
                "fileName": "a.rs",
                "diffStr": "@@ -1,2 +1,2 @@\n-one\n-two\n+  one\n+  2\n",
            }),
            "",
            true,
        );
        assert_eq!(paths(&edit), [("a.rs", 1, 1)]);
        assert_eq!(edit.files[0].hunks[0].lines[0].kind, Kind::Context);
    }
}
