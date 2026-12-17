//! Unified patches as the diff panel shows them: `git diff` output parsed into files, hunks and
//! lines (`@pierre/diffs`' `parsePatchFiles`), and the rows Pierre's code view lays them out in.

use std::ops::Range;

/// `FileDiffMetadata.type`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Added,
    Deleted,
    Modified,
    /// `rename-pure` (no hunks) or `rename-changed`.
    Renamed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Context,
    Addition,
    Deletion,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub kind: Kind,
    pub text: String,
    pub old: Option<u32>,
    pub new: Option<u32>,
    /// The changed words of a deletion or addition paired with one (`lineDiffType: word-alt`).
    pub emphasis: Vec<Range<usize>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    pub old_start: u32,
    pub old_count: u32,
    pub new_start: u32,
    pub new_count: u32,
    pub lines: Vec<Line>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDiff {
    pub path: String,
    pub prev_path: Option<String>,
    pub change: Change,
    pub hunks: Vec<Hunk>,
    pub additions: usize,
    pub deletions: usize,
    pub binary: bool,
}

impl FileDiff {
    /// The longest line, in characters (horizontal scrolling without wrap).
    pub fn widest_line(&self) -> usize {
        self.hunks
            .iter()
            .flat_map(|hunk| &hunk.lines)
            .map(|line| line.text.chars().count())
            .max()
            .unwrap_or(0)
    }

    /// The largest line number shown, for the number column's width.
    pub fn max_line_number(&self) -> u32 {
        self.hunks
            .iter()
            .map(|hunk| (hunk.old_start + hunk.old_count).max(hunk.new_start + hunk.new_count))
            .max()
            .unwrap_or(1)
    }

    /// One side's source text over all hunks (joined, one document) and each line's byte range
    /// in it, for highlighting: Pierre highlights the old and new versions it can rebuild.
    pub fn side_text(&self, new_side: bool) -> (String, Vec<Vec<Option<Range<usize>>>>) {
        let mut text = String::new();
        let mut ranges = Vec::with_capacity(self.hunks.len());
        for hunk in &self.hunks {
            let mut hunk_ranges = Vec::with_capacity(hunk.lines.len());
            for line in &hunk.lines {
                let on_side = match line.kind {
                    Kind::Context => true,
                    Kind::Addition => new_side,
                    Kind::Deletion => !new_side,
                };
                if on_side {
                    let start = text.len();
                    text.push_str(&line.text);
                    hunk_ranges.push(Some(start..text.len()));
                    text.push('\n');
                } else {
                    hunk_ranges.push(None);
                }
            }
            ranges.push(hunk_ranges);
        }
        (text, ranges)
    }
}

/// Strips git's `a/` / `b/` prefixes and the quoting of unusual names.
fn clean_path(raw: &str) -> Option<String> {
    let raw = raw.trim_end_matches('\t').trim();
    if raw == "/dev/null" {
        return None;
    }
    let unquoted = if raw.starts_with('"') && raw.ends_with('"') && raw.len() >= 2 {
        unescape(&raw[1..raw.len() - 1])
    } else {
        raw.to_owned()
    };
    Some(
        unquoted
            .strip_prefix("a/")
            .or_else(|| unquoted.strip_prefix("b/"))
            .unwrap_or(&unquoted)
            .to_owned(),
    )
}

/// git's C-style quoting (`\t`, `\"`, `\\`, octal UTF-8 bytes).
fn unescape(quoted: &str) -> String {
    let mut bytes = Vec::with_capacity(quoted.len());
    let mut chars = quoted.bytes().peekable();
    while let Some(byte) = chars.next() {
        if byte != b'\\' {
            bytes.push(byte);
            continue;
        }
        match chars.next() {
            Some(b'n') => bytes.push(b'\n'),
            Some(b't') => bytes.push(b'\t'),
            Some(digit @ b'0'..=b'7') => {
                let mut value = u32::from(digit - b'0');
                for _ in 0..2 {
                    match chars.peek() {
                        Some(next @ b'0'..=b'7') => {
                            value = value * 8 + u32::from(next - b'0');
                            chars.next();
                        }
                        _ => break,
                    }
                }
                bytes.push(value as u8);
            }
            Some(other) => bytes.push(other),
            None => bytes.push(b'\\'),
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// `@@ -a,b +c,d @@`.
fn hunk_header(line: &str) -> Option<(u32, u32, u32, u32)> {
    let rest = line.strip_prefix("@@ -")?;
    let (ranges, _) = rest.split_once(" @@")?;
    let (old, new) = ranges.split_once(" +")?;
    let range = |text: &str| -> Option<(u32, u32)> {
        match text.split_once(',') {
            Some((start, count)) => Some((start.parse().ok()?, count.parse().ok()?)),
            None => Some((text.parse().ok()?, 1)),
        }
    };
    let (old_start, old_count) = range(old)?;
    let (new_start, new_count) = range(new)?;
    Some((old_start, old_count, new_start, new_count))
}

/// Parses `git diff` output. Unrecognised lines between files are skipped.
pub fn parse(patch: &str) -> Vec<FileDiff> {
    let mut files: Vec<FileDiff> = Vec::new();
    let mut current: Option<FileDiff> = None;
    let mut old_path: Option<String> = None;
    let mut new_path: Option<String>;
    let mut old_line = 0u32;
    let mut new_line = 0u32;
    let mut in_hunk = false;

    let finish = |file: Option<FileDiff>, files: &mut Vec<FileDiff>| {
        if let Some(mut file) = file {
            for hunk in &mut file.hunks {
                emphasize(hunk);
            }
            file.additions = file
                .hunks
                .iter()
                .flat_map(|hunk| &hunk.lines)
                .filter(|line| line.kind == Kind::Addition)
                .count();
            file.deletions = file
                .hunks
                .iter()
                .flat_map(|hunk| &hunk.lines)
                .filter(|line| line.kind == Kind::Deletion)
                .count();
            files.push(file);
        }
    };

    for raw in patch.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(rest) = line.strip_prefix("diff --git ") {
            finish(current.take(), &mut files);
            in_hunk = false;
            // `a/x b/y`: the names are confirmed by the `---`/`+++` or rename lines below.
            let (a, b) = split_git_names(rest);
            old_path = a;
            new_path = b;
            current = Some(FileDiff {
                path: new_path
                    .clone()
                    .or_else(|| old_path.clone())
                    .unwrap_or_default(),
                prev_path: None,
                change: Change::Modified,
                hunks: Vec::new(),
                additions: 0,
                deletions: 0,
                binary: false,
            });
            continue;
        }
        let Some(file) = current.as_mut() else {
            continue;
        };
        if in_hunk {
            let hunk = file.hunks.last_mut().expect("hunk");
            match line.as_bytes().first() {
                Some(b' ') => {
                    hunk.lines.push(Line {
                        kind: Kind::Context,
                        text: line[1..].to_owned(),
                        old: Some(old_line),
                        new: Some(new_line),
                        emphasis: Vec::new(),
                    });
                    old_line += 1;
                    new_line += 1;
                    continue;
                }
                Some(b'+') => {
                    hunk.lines.push(Line {
                        kind: Kind::Addition,
                        text: line[1..].to_owned(),
                        old: None,
                        new: Some(new_line),
                        emphasis: Vec::new(),
                    });
                    new_line += 1;
                    continue;
                }
                Some(b'-') => {
                    hunk.lines.push(Line {
                        kind: Kind::Deletion,
                        text: line[1..].to_owned(),
                        old: Some(old_line),
                        new: None,
                        emphasis: Vec::new(),
                    });
                    old_line += 1;
                    continue;
                }
                Some(b'\\') => continue,
                None if old_line < hunk.old_start + hunk.old_count
                    || new_line < hunk.new_start + hunk.new_count =>
                {
                    // An empty context line whose leading space was stripped.
                    hunk.lines.push(Line {
                        kind: Kind::Context,
                        text: String::new(),
                        old: Some(old_line),
                        new: Some(new_line),
                        emphasis: Vec::new(),
                    });
                    old_line += 1;
                    new_line += 1;
                    continue;
                }
                _ => in_hunk = false,
            }
        }
        if let Some((old_start, old_count, new_start, new_count)) = hunk_header(line) {
            file.hunks.push(Hunk {
                old_start,
                old_count,
                new_start,
                new_count,
                lines: Vec::new(),
            });
            old_line = old_start.max(1);
            new_line = new_start.max(1);
            if old_count == 0 {
                old_line = old_start + 1;
            }
            if new_count == 0 {
                new_line = new_start + 1;
            }
            in_hunk = true;
        } else if line.starts_with("new file mode") {
            file.change = Change::Added;
        } else if line.starts_with("deleted file mode") {
            file.change = Change::Deleted;
        } else if let Some(from) = line.strip_prefix("rename from ") {
            file.change = Change::Renamed;
            file.prev_path = clean_path(&format!("a/{from}"));
        } else if let Some(to) = line.strip_prefix("rename to ") {
            file.change = Change::Renamed;
            if let Some(to) = clean_path(&format!("b/{to}")) {
                file.path = to;
            }
        } else if let Some(name) = line.strip_prefix("--- ") {
            old_path = clean_path(name);
        } else if let Some(name) = line.strip_prefix("+++ ") {
            new_path = clean_path(name);
            match (&old_path, &new_path) {
                (None, Some(new)) => {
                    file.change = Change::Added;
                    file.path = new.clone();
                }
                (Some(old), None) => {
                    file.change = Change::Deleted;
                    file.path = old.clone();
                }
                (Some(_), Some(new)) => file.path = new.clone(),
                (None, None) => {}
            }
        } else if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
            file.binary = true;
        }
    }
    finish(current.take(), &mut files);
    files
}

/// `diff --git a/x b/y` names (unquoted, or both quoted).
fn split_git_names(rest: &str) -> (Option<String>, Option<String>) {
    if rest.starts_with('"') {
        let mut parts = rest.splitn(2, "\" ");
        let a = parts.next().map(|a| format!("{a}\""));
        let b = parts.next().map(str::to_owned);
        return (
            a.as_deref().and_then(clean_path),
            b.as_deref().and_then(clean_path),
        );
    }
    // Unquoted names may contain spaces: split where the `b/` half mirrors the `a/` half.
    let bytes = rest.len();
    for (index, _) in rest.match_indices(" b/") {
        let a = &rest[..index];
        let b = &rest[index + 1..];
        if a.len() == b.len() || index * 2 + 1 == bytes {
            return (clean_path(a), clean_path(b));
        }
    }
    match rest.split_once(" b/") {
        Some((a, b)) => (clean_path(a), clean_path(&format!("b/{b}"))),
        None => (None, None),
    }
}

/// One row of the code view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Row {
    Header {
        file: usize,
    },
    /// Before hunk `hunk` (`hunks.len()` = after the last); `hidden: None` is "More unchanged
    /// context may be available".
    Separator {
        file: usize,
        hunk: usize,
        hidden: Option<u32>,
    },
    /// Unified: one patch line.
    Line {
        file: usize,
        hunk: usize,
        line: usize,
    },
    /// Split: a deletion or context line on the left, an addition or context on the right.
    Pair {
        file: usize,
        hunk: usize,
        left: Option<usize>,
        right: Option<usize>,
    },
    /// Pierre's 8px gap under an expanded file.
    Gap {
        file: usize,
    },
    /// An unchanged line revealed from the file's contents (`context-expanded`).
    Context {
        file: usize,
        old: u32,
        new: u32,
    },
}

impl Row {
    pub fn file(&self) -> usize {
        match *self {
            Row::Header { file }
            | Row::Separator { file, .. }
            | Row::Line { file, .. }
            | Row::Pair { file, .. }
            | Row::Gap { file }
            | Row::Context { file, .. } => file,
        }
    }
}

/// The rows of `files` (each file's header; its body unless `collapsed(file)`), without revealed
/// context: the panel builds its rows with [`hunk_rows`].
#[cfg(test)]
pub fn rows(files: &[&FileDiff], split: bool, collapsed: impl Fn(usize) -> bool) -> Vec<Row> {
    let mut rows = Vec::new();
    for (index, file) in files.iter().enumerate() {
        rows.push(Row::Header { file: index });
        if collapsed(index) || file.hunks.is_empty() {
            continue;
        }
        // An added or deleted file has one side: Pierre shows it as one column in split too.
        let split = split && matches!(file.change, Change::Modified | Change::Renamed);
        let one_sided = matches!(file.change, Change::Added | Change::Deleted);
        let mut previous_end: Option<u32> = None;
        for (hunk_ix, hunk) in file.hunks.iter().enumerate() {
            let hidden = match previous_end {
                None => hunk.old_start.saturating_sub(1),
                Some(end) => hunk.old_start.saturating_sub(end),
            };
            if hidden > 0 && !one_sided {
                rows.push(Row::Separator {
                    file: index,
                    hunk: hunk_ix,
                    hidden: Some(hidden),
                });
            }
            previous_end = Some(hunk.old_start + hunk.old_count);
            if split {
                push_pairs(&mut rows, index, hunk_ix, hunk);
            } else {
                rows.extend((0..hunk.lines.len()).map(|line| Row::Line {
                    file: index,
                    hunk: hunk_ix,
                    line,
                }));
            }
        }
        if !one_sided {
            rows.push(Row::Separator {
                file: index,
                hunk: file.hunks.len(),
                hidden: None,
            });
        }
        rows.push(Row::Gap { file: index });
    }
    rows
}

/// One hunk's line rows: one per line, or side by side in split.
pub fn hunk_rows(file: usize, hunk_ix: usize, hunk: &Hunk, split: bool) -> Vec<Row> {
    let mut rows = Vec::new();
    if split {
        push_pairs(&mut rows, file, hunk_ix, hunk);
    } else {
        rows.extend((0..hunk.lines.len()).map(|line| Row::Line {
            file,
            hunk: hunk_ix,
            line,
        }));
    }
    rows
}

/// The pieces a word diff compares: words, runs of spaces, and single other characters.
fn tokens(text: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some((start, c)) = chars.next() {
        let word = c.is_alphanumeric() || c == '_';
        let space = c.is_whitespace();
        let mut end = start + c.len_utf8();
        if word || space {
            while let Some(&(index, next)) = chars.peek() {
                let same = if word {
                    next.is_alphanumeric() || next == '_'
                } else {
                    next.is_whitespace()
                };
                if !same {
                    break;
                }
                end = index + next.len_utf8();
                chars.next();
            }
        }
        out.push(start..end);
    }
    out
}

/// The changed tokens of `old` and `new` (an LCS over tokens), merged into runs; a run of
/// changes separated only by whitespace joins (`word-alt`).
/// The changed runs of each side.
type WordDiff = (Vec<Range<usize>>, Vec<Range<usize>>);

fn word_diff(old: &str, new: &str) -> Option<WordDiff> {
    const MAX: usize = 400;
    let a = tokens(old);
    let b = tokens(new);
    if a.len() > MAX || b.len() > MAX || a.is_empty() || b.is_empty() {
        return None;
    }
    let mut table = vec![vec![0u16; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            table[i][j] = if old[a[i].clone()] == new[b[j].clone()] {
                table[i + 1][j + 1] + 1
            } else {
                table[i + 1][j].max(table[i][j + 1])
            };
        }
    }
    if table[0][0] == 0 {
        return None;
    }
    let (mut keep_a, mut keep_b) = (vec![false; a.len()], vec![false; b.len()]);
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if old[a[i].clone()] == new[b[j].clone()] {
            keep_a[i] = true;
            keep_b[j] = true;
            i += 1;
            j += 1;
        } else if table[i + 1][j] >= table[i][j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    let runs = |text: &str, tokens: &[Range<usize>], keep: &[bool]| {
        let mut out: Vec<Range<usize>> = Vec::new();
        for (index, range) in tokens.iter().enumerate() {
            if keep[index] {
                continue;
            }
            match out.last_mut() {
                Some(last) if last.end == range.start => last.end = range.end,
                Some(last)
                    if text[last.end..range.start].trim().is_empty()
                        && tokens
                            .iter()
                            .enumerate()
                            .filter(|(k, r)| {
                                r.start >= last.end && r.end <= range.start && keep[*k]
                            })
                            .all(|(_, r)| text[r.clone()].trim().is_empty()) =>
                {
                    last.end = range.end;
                }
                _ => out.push(range.clone()),
            }
        }
        out
    };
    Some((runs(old, &a, &keep_a), runs(new, &b, &keep_b)))
}

/// Marks the changed words of each deletion paired with an addition in a change block.
fn emphasize(hunk: &mut Hunk) {
    let lines = &mut hunk.lines;
    let mut ix = 0;
    while ix < lines.len() {
        if lines[ix].kind == Kind::Context {
            ix += 1;
            continue;
        }
        let start = ix;
        while ix < lines.len() && lines[ix].kind == Kind::Deletion {
            ix += 1;
        }
        let add_start = ix;
        while ix < lines.len() && lines[ix].kind == Kind::Addition {
            ix += 1;
        }
        let pairs = (add_start - start).min(ix - add_start);
        for offset in 0..pairs {
            let (d, a) = (start + offset, add_start + offset);
            if let Some((old, new)) = word_diff(&lines[d].text, &lines[a].text) {
                lines[d].emphasis = old;
                lines[a].emphasis = new;
            }
        }
    }
}

/// Split rows: context on both sides; a run of deletions then additions side by side.
fn push_pairs(rows: &mut Vec<Row>, file: usize, hunk_ix: usize, hunk: &Hunk) {
    let mut ix = 0;
    let lines = &hunk.lines;
    while ix < lines.len() {
        if lines[ix].kind == Kind::Context {
            rows.push(Row::Pair {
                file,
                hunk: hunk_ix,
                left: Some(ix),
                right: Some(ix),
            });
            ix += 1;
            continue;
        }
        let start = ix;
        while ix < lines.len() && lines[ix].kind == Kind::Deletion {
            ix += 1;
        }
        let deletions: Vec<usize> = (start..ix).collect();
        let add_start = ix;
        while ix < lines.len() && lines[ix].kind == Kind::Addition {
            ix += 1;
        }
        let additions: Vec<usize> = (add_start..ix).collect();
        for row in 0..deletions.len().max(additions.len()) {
            rows.push(Row::Pair {
                file,
                hunk: hunk_ix,
                left: deletions.get(row).copied(),
                right: additions.get(row).copied(),
            });
        }
    }
}

/// `CHECKPOINT_DIFF_TRUNCATED_MARKER` ends a checkpoint diff cut at the size limit.
pub const TRUNCATED_MARKER: &str = "\n\n[truncated]";

/// `isTestChangedFile` (`packages/shared/src/changedFileKind.ts`): tests and their mocks.
pub fn is_test_file(path: &str) -> bool {
    use std::sync::LazyLock;

    use regex::Regex;
    static GENERATED_NAME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(^zz_generated\.|\.generated\.|\.gen\.|\.(g|freezed)\.dart$|\.pb\.(gw\.)?go$|\.(pb|grpc)\.swift$|\.pb(grpc|enum|json|server)?\.dart$|_pb2(_grpc)?\.pyi?$|_pb\.(js|ts|d\.ts)$|\.pb\.(cc|h)$|\.min\.(js|css)$|\.([cm]?js|jsx|d\.[cm]?ts|css)\.map$)").expect("regex")
    });
    static MOCK_NAME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(\.snap$|\.(mocks?|fixtures?|stubs?|fakes?)\.[^.]+$)").expect("regex")
    });
    static MOCK_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^([Mm]ocks?|[Ff]ixtures?|[Ss]tubs?|[Ff]akes?)([-_.A-Z]|$)").expect("regex")
    });
    static TEST_NAME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(\.(test|spec|e2e|eval|stories)\.[^.]+$|\.(test|spec)-d\.[cm]?[jt]sx?$|\.cy\.[cm]?[jt]sx?$|_(tests?|spec)\.[^.]+$|^test_.+\.py$|^tests\.py$|^conftest\.py$|^(vitest|jest)\.setup\.[^.]+$)").expect("regex")
    });
    static CLASS_TEST_NAME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(Tests?|Spec)\.(java|kt|kts|scala|groovy|cs|php|swift|m)$").expect("regex")
    });
    const GENERATED_FILES: [&str; 23] = [
        ".terraform.lock.hcl",
        "bun.lock",
        "bun.lockb",
        "cargo.lock",
        "composer.lock",
        "deno.lock",
        "flake.lock",
        "gemfile.lock",
        "go.sum",
        "gradle.lockfile",
        "mix.lock",
        "npm-shrinkwrap.json",
        "package-lock.json",
        "package.resolved",
        "packages.lock.json",
        "pdm.lock",
        "pipfile.lock",
        "pnpm-lock.yaml",
        "podfile.lock",
        "poetry.lock",
        "pubspec.lock",
        "uv.lock",
        "yarn.lock",
    ];
    const GENERATED_DIRS: [&str; 3] = ["__generated__", "_generated", "generated"];
    const MOCK_DIRS: [&str; 10] = [
        "__fixtures__",
        "__mocks__",
        "__snapshots__",
        "fakes",
        "fixture",
        "fixtures",
        "mock",
        "mocks",
        "stubs",
        "testdata",
    ];
    const TEST_DIRS: [&str; 9] = [
        "__tests__",
        "__test__",
        "cypress",
        "e2e",
        "evals",
        "spec",
        "specs",
        "test",
        "tests",
    ];
    let mut segments: Vec<&str> = path.split('/').collect();
    let name = segments.pop().unwrap_or_default();
    let dirs: Vec<String> = segments.iter().map(|dir| dir.to_lowercase()).collect();
    let in_dir = |set: &[&str]| dirs.iter().any(|dir| set.contains(&dir.as_str()));
    if GENERATED_FILES.contains(&name.to_lowercase().as_str())
        || GENERATED_NAME.is_match(name)
        || in_dir(&GENERATED_DIRS)
    {
        return false;
    }
    MOCK_NAME.is_match(name)
        || MOCK_PREFIX.is_match(name)
        || in_dir(&MOCK_DIRS)
        || TEST_NAME.is_match(name)
        || CLASS_TEST_NAME.is_match(name)
        || in_dir(&TEST_DIRS)
}

/// `Intl.Collator(undefined, { numeric: true, sensitivity: "base" })` ordering of file paths.
pub fn natural_cmp(left: &str, right: &str) -> std::cmp::Ordering {
    let mut a = left.chars().peekable();
    let mut b = right.chars().peekable();
    loop {
        match (a.peek().copied(), b.peek().copied()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let mut left_digits = String::new();
                while let Some(c) = a.peek().copied().filter(char::is_ascii_digit) {
                    left_digits.push(c);
                    a.next();
                }
                let mut right_digits = String::new();
                while let Some(c) = b.peek().copied().filter(char::is_ascii_digit) {
                    right_digits.push(c);
                    b.next();
                }
                let left_value = left_digits.trim_start_matches('0');
                let right_value = right_digits.trim_start_matches('0');
                let ordering = left_value
                    .len()
                    .cmp(&right_value.len())
                    .then_with(|| left_value.cmp(right_value));
                if ordering != std::cmp::Ordering::Equal {
                    return ordering;
                }
            }
            (Some(x), Some(y)) => {
                let ordering = collation_key(x).cmp(&collation_key(y));
                if ordering != std::cmp::Ordering::Equal {
                    return ordering;
                }
                a.next();
                b.next();
            }
        }
    }
}

/// ICU's root collation puts punctuation before digits before letters, case-insensitively.
fn collation_key(c: char) -> (u8, char) {
    let lower = c.to_lowercase().next().unwrap_or(c);
    let class = if lower.is_alphabetic() {
        2
    } else if lower.is_ascii_digit() {
        1
    } else {
        0
    };
    (class, lower)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATCH: &str = "diff --git a/src/index.ts b/src/index.ts
index 1111111..2222222 100644
--- a/src/index.ts
+++ b/src/index.ts
@@ -9,4 +9,4 @@ export interface User {

 export function greet(user: User): string {
   const name = formatName(user.name);
-  return `Hello, ${name}!`;
+  return `Hi, ${name}!`;
@@ -20,2 +20,3 @@
 }
+
 export const VERSION = \"1.0.0\";
diff --git a/docs/notes.md b/docs/notes.md
new file mode 100644
index 0000000..3333333
--- /dev/null
+++ b/docs/notes.md
@@ -0,0 +1,2 @@
+new notes
+More detail.
diff --git a/old name.txt b/new name.txt
similarity index 100%
rename from old name.txt
rename to new name.txt
diff --git a/img.png b/img.png
deleted file mode 100644
Binary files a/img.png and /dev/null differ
";

    #[test]
    fn parses_files_hunks_and_numbers() {
        let files = parse(PATCH);
        assert_eq!(files.len(), 4);
        let index = &files[0];
        assert_eq!(index.path, "src/index.ts");
        assert_eq!(index.change, Change::Modified);
        assert_eq!((index.additions, index.deletions), (2, 1));
        assert_eq!(index.hunks.len(), 2);
        let first = &index.hunks[0].lines;
        assert_eq!(first[0].text, "");
        assert_eq!(first[3].kind, Kind::Deletion);
        assert_eq!(first[3].old, Some(12));
        assert_eq!(first[4].new, Some(12));
        assert_eq!(files[1].change, Change::Added);
        assert_eq!(files[1].hunks[0].lines[1].new, Some(2));
        assert_eq!(files[2].change, Change::Renamed);
        assert_eq!(files[2].path, "new name.txt");
        assert_eq!(files[2].prev_path.as_deref(), Some("old name.txt"));
        assert_eq!(files[3].change, Change::Deleted);
        assert!(files[3].binary);
    }

    #[test]
    fn unified_rows_have_pierre_separators() {
        let files = parse(PATCH);
        let refs: Vec<&FileDiff> = files.iter().collect();
        let rows = rows(&refs, false, |_| false);
        assert_eq!(rows[0], Row::Header { file: 0 });
        assert_eq!(
            rows[1],
            Row::Separator {
                file: 0,
                hunk: 0,
                hidden: Some(8)
            }
        );
        // 13 = 9 + 4: the second hunk starts after 7 unmodified lines.
        assert!(rows.contains(&Row::Separator {
            file: 0,
            hunk: 1,
            hidden: Some(7)
        }));
        assert!(rows.contains(&Row::Separator {
            file: 0,
            hunk: 2,
            hidden: None
        }));
        // The added file: no separators.
        let added: Vec<_> = rows.iter().filter(|row| row.file() == 1).collect();
        assert!(matches!(added[0], Row::Header { .. }));
        assert!(matches!(added[1], Row::Line { .. }));
        let collapsed = super::rows(&refs, false, |_| true);
        assert_eq!(collapsed.len(), 4);
    }

    #[test]
    fn split_rows_pair_deletions_with_additions() {
        let files = parse(PATCH);
        let refs: Vec<&FileDiff> = files.iter().take(1).collect();
        let rows = rows(&refs, true, |_| false);
        assert!(rows.contains(&Row::Pair {
            file: 0,
            hunk: 0,
            left: Some(3),
            right: Some(4)
        }));
        assert!(rows.contains(&Row::Pair {
            file: 0,
            hunk: 1,
            left: None,
            right: Some(1)
        }));
    }

    #[test]
    fn side_text_rebuilds_each_version() {
        let files = parse(PATCH);
        let (new, ranges) = files[0].side_text(true);
        assert!(new.contains("Hi, "));
        assert!(!new.contains("Hello"));
        assert!(ranges[0][3].is_none());
        let range = ranges[0][4].clone().unwrap();
        assert_eq!(&new[range], "  return `Hi, ${name}!`;");
    }

    #[test]
    fn changed_words_are_emphasized() {
        let files = parse(PATCH);
        let lines = &files[0].hunks[0].lines;
        let deletion = &lines[3];
        let addition = &lines[4];
        assert_eq!(&deletion.text[deletion.emphasis[0].clone()], "Hello");
        assert_eq!(&addition.text[addition.emphasis[0].clone()], "Hi");
        assert_eq!(deletion.emphasis.len(), 1);
    }

    #[test]
    fn natural_order_and_test_files() {
        let mut paths = vec![
            "src/b10.ts",
            "src/B2.ts",
            "README.md",
            "src/a.ts",
            "docs/x.md",
        ];
        paths.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(
            paths,
            vec![
                "docs/x.md",
                "README.md",
                "src/a.ts",
                "src/B2.ts",
                "src/b10.ts"
            ]
        );
        assert!(is_test_file("tests/math.test.ts"));
        assert!(is_test_file("src/foo.spec.tsx"));
        assert!(!is_test_file("src/index.ts"));
    }
}
