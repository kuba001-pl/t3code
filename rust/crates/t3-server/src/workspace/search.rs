//! Workspace search (`apps/server/src/workspace/WorkspaceSearchIndex.ts`): path search over the
//! same fff engine T3 uses (one index per workspace root, kept warm by fff's watcher and dropped
//! after 15 idle minutes), with git's ignore rules applied on top, and content search through
//! `git grep` (T3's content path while fff's content index warms up).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use fff_search::file_picker::FilePicker;
use fff_search::{
    DirSearchConfig, FilePickerOptions, FileSearchConfig, FuzzySearchOptions, MixedItemRef,
    MixedSearchConfig, PaginationArgs, QueryParser, SharedFilePicker, SharedFrecency,
};
use serde_json::{Value, json};

use crate::vcs::process::{self, Run};

const WORKSPACE_INDEX_MAX_ENTRIES: usize = 25_000;
const WORKSPACE_INDEX_PAGE_SIZE: usize = WORKSPACE_INDEX_MAX_ENTRIES + 2;
const WORKSPACE_INDEX_SCAN_TIMEOUT: Duration = Duration::from_secs(15);
const WORKSPACE_INDEX_IDLE_TTL: Duration = Duration::from_secs(15 * 60);
const IGNORED_PATHS_TTL: Duration = Duration::from_secs(2);
const CONTENT_SEARCH_MAX_MATCHES_PER_FILE: usize = 100;
const GIT_GREP_MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const CONTENT_LINE_MAX_LENGTH: usize = 512;
const PROJECT_FAVICON_EXTENSIONS: [&str; 9] = [
    "avif", "gif", "icns", "ico", "jpg", "jpeg", "png", "svg", "webp",
];

/// A search failure (`WorkspaceSearchIndex*` errors).
#[derive(Debug, Clone)]
pub enum SearchError {
    CreateFailed { cwd: String, reason: String },
    ScanTimedOut { cwd: String },
    SearchFailed { cwd: String, reason: String },
}

impl SearchError {
    pub fn context(&self) -> (Vec<(&'static str, Value)>, Value) {
        match self {
            Self::CreateFailed { cwd, reason } => (
                vec![
                    ("failure", json!("search_index_create_failed")),
                    ("normalizedCwd", json!(cwd)),
                    ("detail", json!(reason)),
                ],
                json!({"name": "WorkspaceSearchIndexCreateFailed", "message": format!("Failed to create the workspace search index for '{cwd}': {reason}")}),
            ),
            Self::ScanTimedOut { cwd } => (
                vec![
                    ("failure", json!("search_index_scan_timed_out")),
                    ("normalizedCwd", json!(cwd)),
                    ("timeout", json!("15 seconds")),
                ],
                json!({"name": "WorkspaceSearchIndexScanTimedOut", "message": format!("Timed out after 15 seconds scanning '{cwd}'.")}),
            ),
            Self::SearchFailed { cwd, reason } => (
                vec![
                    ("failure", json!("search_index_search_failed")),
                    ("normalizedCwd", json!(cwd)),
                    ("detail", json!(reason)),
                ],
                json!({"name": "WorkspaceSearchIndexSearchFailed", "message": format!("Workspace search failed in '{cwd}': {reason}")}),
            ),
        }
    }
}

struct Index {
    picker: SharedFilePicker,
    last_used: Instant,
    ignored: Option<(Instant, Arc<HashSet<String>>)>,
}

fn indexes() -> &'static Mutex<HashMap<String, Index>> {
    static INDEXES: OnceLock<Mutex<HashMap<String, Index>>> = OnceLock::new();
    INDEXES.get_or_init(|| {
        tokio::spawn(async {
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
                let mut map = indexes()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                map.retain(|_, index| index.last_used.elapsed() < WORKSPACE_INDEX_IDLE_TTL);
            }
        });
        Mutex::default()
    })
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The warm index for `cwd`, created (and its first scan awaited) on first use.
async fn picker_for(cwd: &str) -> Result<SharedFilePicker, SearchError> {
    if let Some(index) = lock(indexes()).get_mut(cwd) {
        index.last_used = Instant::now();
        return Ok(index.picker.clone());
    }
    let shared = SharedFilePicker::default();
    let created = {
        let shared = shared.clone();
        let cwd = cwd.to_owned();
        tokio::task::spawn_blocking(move || {
            FilePicker::new_with_shared_state(
                shared.clone(),
                SharedFrecency::default(),
                FilePickerOptions {
                    base_path: cwd,
                    enable_mmap_cache: false,
                    enable_content_indexing: false,
                    watch: true,
                    ..FilePickerOptions::default()
                },
            )
            .map_err(|e| e.to_string())?;
            Ok::<bool, String>(shared.wait_for_scan(WORKSPACE_INDEX_SCAN_TIMEOUT))
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r)
    };
    match created {
        Err(reason) => Err(SearchError::CreateFailed {
            cwd: cwd.to_owned(),
            reason,
        }),
        Ok(false) => Err(SearchError::ScanTimedOut {
            cwd: cwd.to_owned(),
        }),
        Ok(true) => {
            lock(indexes()).insert(
                cwd.to_owned(),
                Index {
                    picker: shared.clone(),
                    last_used: Instant::now(),
                    ignored: None,
                },
            );
            Ok(shared)
        }
    }
}

/// Git's ignored paths (`.git/info/exclude`, the global excludes file), which fff does not apply.
async fn ignored_paths(cwd: &str) -> Arc<HashSet<String>> {
    if let Some(index) = lock(indexes()).get(cwd)
        && let Some((at, paths)) = &index.ignored
        && at.elapsed() < IGNORED_PATHS_TTL
    {
        return paths.clone();
    }
    let result = process::run(
        Run::git(
            "WorkspaceSearchIndex.listGitIgnoredPaths",
            cwd,
            &[
                "-c",
                "core.fsmonitor=false",
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-standard",
                "--directory",
                "-z",
            ],
        )
        .allow_non_zero()
        .timeout(10_000)
        .max_output(16 * 1024 * 1024),
    )
    .await;
    let paths: HashSet<String> = match result {
        Ok(r) if r.exit_code == 0 && !r.stdout_truncated => r
            .stdout
            .split('\0')
            .filter(|e| !e.is_empty())
            .map(|e| e.trim_end_matches('/').to_owned())
            .collect(),
        _ => HashSet::new(),
    };
    let paths = Arc::new(paths);
    if let Some(index) = lock(indexes()).get_mut(cwd) {
        index.ignored = Some((Instant::now(), paths.clone()));
    }
    paths
}

fn is_ignored(ignored: &HashSet<String>, path: &str) -> bool {
    let path = path.trim_end_matches('/');
    if path.split('/').any(|s| s == ".git") {
        return true;
    }
    let mut candidate = Some(path);
    while let Some(current) = candidate {
        if ignored.contains(current) {
            return true;
        }
        candidate = current.rfind('/').map(|i| &current[..i]);
    }
    false
}

fn is_favicon_path(path: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, ext)| PROJECT_FAVICON_EXTENSIONS.contains(&ext.to_lowercase().as_str()))
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Files,
    Directories,
    Mixed,
}

/// One search page: `(path, is_directory)` items after ignore filtering, and the total.
fn run_page(
    picker: &SharedFilePicker,
    query: &str,
    kind: Kind,
    size: usize,
) -> Result<(Vec<(String, bool)>, usize), String> {
    let guard = picker.read().map_err(|e| e.to_string())?;
    let picker = guard.as_ref().ok_or("The file finder is not ready.")?;
    let options = || FuzzySearchOptions {
        max_threads: 0,
        current_file: None,
        project_path: None,
        combo_boost_score_multiplier: 0,
        min_combo_count: 0,
        pagination: PaginationArgs {
            offset: 0,
            limit: size,
        },
    };
    Ok(match kind {
        Kind::Files => {
            let parsed = QueryParser::new(FileSearchConfig).parse(query);
            let result = picker.fuzzy_search(&parsed, None, options());
            (
                result
                    .items
                    .iter()
                    .map(|f| (f.relative_path(picker), false))
                    .collect(),
                result.total_matched,
            )
        }
        Kind::Directories => {
            let parsed = QueryParser::new(DirSearchConfig).parse(query);
            let result = picker.fuzzy_search_directories(&parsed, options());
            (
                result
                    .items
                    .iter()
                    .map(|d| (d.relative_path(picker), true))
                    .collect(),
                result.total_matched,
            )
        }
        Kind::Mixed => {
            let parsed = QueryParser::new(MixedSearchConfig).parse(query);
            let result = picker.fuzzy_search_mixed(&parsed, None, options());
            (
                result
                    .items
                    .iter()
                    .map(|item| match item {
                        MixedItemRef::File(f) => (f.relative_path(picker), false),
                        MixedItemRef::Dir(d) => (d.relative_path(picker), true),
                    })
                    .collect(),
                result.total_matched,
            )
        }
    })
}

/// `searchVisible`: grows the page until ignored entries cannot crowd visible ones out.
async fn search_visible(
    cwd: &str,
    picker: &SharedFilePicker,
    query: &str,
    kind: Kind,
    page: usize,
) -> Result<(Vec<(String, bool)>, usize, usize), SearchError> {
    let ignored = ignored_paths(cwd).await;
    let mut size = page;
    loop {
        let (picker, query_owned) = (picker.clone(), query.to_owned());
        let (items, total) =
            tokio::task::spawn_blocking(move || run_page(&picker, &query_owned, kind, size))
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r)
                .map_err(|reason| SearchError::SearchFailed {
                    cwd: cwd.to_owned(),
                    reason,
                })?;
        let fetched = items.len();
        let visible: Vec<(String, bool)> = items
            .into_iter()
            .filter(|(p, _)| !is_ignored(&ignored, p))
            .collect();
        if (ignored.is_empty() && visible.len() == fetched)
            || visible.len() >= page
            || fetched >= total
            || size >= WORKSPACE_INDEX_PAGE_SIZE
        {
            let hidden = fetched - visible.len();
            return Ok((visible, total.saturating_sub(hidden), fetched));
        }
        size = (size * 4).min(WORKSPACE_INDEX_PAGE_SIZE);
    }
}

fn entry(path: &str, directory: bool) -> Option<Value> {
    let path = path.trim_end_matches('/');
    (!path.is_empty())
        .then(|| json!({"path": path, "kind": if directory { "directory" } else { "file" }}))
}

/// `scoreSubsequenceMatch` (`packages/shared/src/searchRanking.ts`): lower is closer.
fn score_subsequence(value: &str, query: &str) -> Option<i64> {
    if query.is_empty() {
        return Some(0);
    }
    let value: Vec<char> = value.chars().collect();
    let query: Vec<char> = query.chars().collect();
    let (mut qi, mut first, mut previous, mut gaps) = (0usize, -1i64, -1i64, 0i64);
    for (vi, c) in value.iter().enumerate() {
        if *c != query[qi] {
            continue;
        }
        let vi = vi as i64;
        if first == -1 {
            first = vi;
        }
        if previous != -1 {
            gaps += vi - previous - 1;
        }
        previous = vi;
        qi += 1;
        if qi == query.len() {
            let span = previous - first + 1 - query.len() as i64;
            let length = (value.len() as i64 - query.len() as i64).min(64);
            return Some(first * 2 + gaps * 3 + span + length);
        }
    }
    None
}

/// `parseGlobQuery`, for the bare `*.ext` and fuzzy words a symlink is ranked by.
fn link_score(path: &str, query: &str) -> Option<i64> {
    let mut extensions = Vec::new();
    let mut fuzzy = Vec::new();
    for word in query.split_whitespace() {
        if let Some(ext) = word
            .strip_prefix("*.")
            .filter(|e| !e.contains(['*', '?', '{', '}', '/']))
        {
            extensions.push(format!(".{}", ext.to_lowercase()));
        } else if !word.contains(['*', '?']) && !(word.starts_with('!') && word.len() > 3) {
            fuzzy.push(word);
        }
    }
    let lower = path.to_lowercase();
    if !extensions.is_empty() && !extensions.iter().any(|e| lower.ends_with(e.as_str())) {
        return None;
    }
    score_subsequence(&lower, &fuzzy.join(" "))
}

/// Symlinks fff leaves out (`listSymlinkEntries`): links in indexed folders whose target stays in
/// the workspace and that git does not ignore, as `(path, is_directory)`.
async fn symlink_entries(
    cwd: &str,
    picker: &SharedFilePicker,
) -> (Vec<(String, bool)>, HashSet<String>) {
    let ignored = ignored_paths(cwd).await;
    let picker = picker.clone();
    let root = cwd.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut directories = vec![String::new()];
        if let Ok((dirs, _)) = run_page(&picker, "", Kind::Directories, WORKSPACE_INDEX_PAGE_SIZE) {
            directories.extend(
                dirs.into_iter()
                    .map(|(p, _)| p.trim_end_matches('/').to_owned())
                    .filter(|p| !p.is_empty()),
            );
        }
        let real_root = std::fs::canonicalize(&root)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or(root.clone());
        let mut links = Vec::new();
        let mut link_paths = HashSet::new();
        for directory in directories {
            let absolute = if directory.is_empty() {
                root.clone()
            } else {
                format!("{root}/{directory}")
            };
            let Ok(entries) = std::fs::read_dir(&absolute) else {
                continue;
            };
            for entry in entries.filter_map(Result::ok) {
                if !entry.file_type().is_ok_and(|t| t.is_symlink()) {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                let path = if directory.is_empty() {
                    name
                } else {
                    format!("{directory}/{name}")
                };
                link_paths.insert(path.clone());
                if is_ignored(&ignored, &path) {
                    continue;
                }
                let Ok(target) = std::fs::canonicalize(entry.path()) else {
                    continue;
                };
                if !crate::workspace::paths::is_within_root(&target.to_string_lossy(), &real_root) {
                    continue;
                }
                match std::fs::metadata(&target) {
                    Ok(meta) if meta.is_file() => links.push((path, false)),
                    Ok(meta) if meta.is_dir() => links.push((path, true)),
                    _ => {}
                }
            }
        }
        (links, link_paths)
    })
    .await
    .unwrap_or_default()
}

/// `mergeSymlinkMatches`: each link goes before the first indexed entry that matches less closely.
fn merge_links(
    indexed: Vec<(String, bool)>,
    link_paths: &HashSet<String>,
    links: &[(String, bool)],
    query: &str,
    limit: usize,
    truncated: bool,
) -> Value {
    if link_paths.is_empty() {
        let entries: Vec<Value> = indexed
            .iter()
            .filter_map(|(p, d)| entry(p, *d))
            .take(limit)
            .collect();
        return json!({"entries": entries, "truncated": truncated});
    }
    let by_path: HashMap<&str, bool> = links.iter().map(|(p, d)| (p.as_str(), *d)).collect();
    let score = |path: &str| link_score(path, query).unwrap_or(i64::MAX);
    let indexed_paths: HashSet<&str> = indexed
        .iter()
        .map(|(p, _)| p.trim_end_matches('/'))
        .collect();
    let mut pending: Vec<(&str, bool, i64)> = links
        .iter()
        .filter_map(|(p, d)| {
            let s = link_score(p, query)?;
            (!indexed_paths.contains(p.as_str())).then_some((p.as_str(), *d, s))
        })
        .collect();
    pending.sort_by_key(|(_, _, s)| *s);
    let mut out: Vec<(String, bool)> = Vec::new();
    let mut next = 0;
    for (path, directory) in &indexed {
        let path = path.trim_end_matches('/');
        let kind = if link_paths.contains(path) {
            match by_path.get(path) {
                Some(d) => *d,
                None => continue,
            }
        } else {
            *directory
        };
        let entry_score = score(path);
        while next < pending.len() && pending[next].2 < entry_score {
            out.push((pending[next].0.to_owned(), pending[next].1));
            next += 1;
        }
        out.push((path.to_owned(), kind));
    }
    for item in &pending[next..] {
        out.push((item.0.to_owned(), item.1));
    }
    let total = out.len();
    let entries: Vec<Value> = out
        .iter()
        .filter_map(|(p, d)| entry(p, *d))
        .take(limit)
        .collect();
    json!({"entries": entries, "truncated": truncated || total > limit})
}

/// `normalizeSearchQuery` with `PATH_QUERY_PREFIX_PATTERN` (`^(?:[@/]|\.{1,2}(?=\/|$))+`).
pub fn normalize_query(input: &str) -> String {
    let mut rest = input.trim();
    loop {
        if let Some(next) = rest.strip_prefix('@').or_else(|| rest.strip_prefix('/')) {
            rest = next;
        } else if rest == ".." || rest.starts_with("../") {
            rest = &rest[2..];
        } else if rest == "." || rest.starts_with("./") {
            rest = &rest[1..];
        } else {
            break;
        }
    }
    rest.to_lowercase()
}

/// `WorkspaceSearchIndex.search` (+ `findNestedWorktreeFiles` is applied by the caller).
pub async fn search(
    cwd: &str,
    query: &str,
    limit: usize,
    kind: Option<&str>,
    image_only: bool,
) -> Result<Value, SearchError> {
    let picker = picker_for(cwd).await?;
    let query = query.replace('[', "");
    let mut result = search_names(cwd, &picker, &query, limit, kind, image_only).await?;
    if result["entries"].as_array().is_some_and(Vec::is_empty) && query.contains('{') {
        result = search_names(
            cwd,
            &picker,
            &query.replace('{', ""),
            limit,
            kind,
            image_only,
        )
        .await?;
    }
    Ok(result)
}

async fn search_names(
    cwd: &str,
    picker: &SharedFilePicker,
    query: &str,
    limit: usize,
    kind: Option<&str>,
    image_only: bool,
) -> Result<Value, SearchError> {
    let (all_links, link_paths) = symlink_entries(cwd, picker).await;
    let links: Vec<(String, bool)> = all_links
        .into_iter()
        .filter(|(p, d)| {
            if image_only {
                !*d && is_favicon_path(p)
            } else {
                match kind {
                    Some("file") => !*d,
                    Some("directory") => *d,
                    _ => true,
                }
            }
        })
        .collect();
    let index_limit = (limit + link_paths.len()).saturating_sub(links.len());
    let page = index_limit + 1;
    if kind == Some("file") || image_only {
        let fff_query = if image_only {
            format!("{query} **/*.{{{}}}", PROJECT_FAVICON_EXTENSIONS.join(","))
        } else {
            query.to_owned()
        };
        let (items, total, _) = search_visible(cwd, picker, &fff_query, Kind::Files, page).await?;
        let kept: Vec<(String, bool)> = items
            .iter()
            .filter(|(p, _)| !image_only || is_favicon_path(p))
            .filter(|(p, _)| !p.trim_end_matches('/').is_empty())
            .cloned()
            .collect();
        let truncated = kept.len() > index_limit || total > items.len();
        let kept: Vec<(String, bool)> = kept.into_iter().take(index_limit).collect();
        return Ok(merge_links(
            kept,
            &link_paths,
            &links,
            query,
            limit,
            truncated,
        ));
    }
    let search_kind = if kind == Some("directory") {
        Kind::Directories
    } else {
        Kind::Mixed
    };
    let (items, total, _) = search_visible(cwd, picker, query, search_kind, page).await?;
    let root = usize::from(items.iter().any(|(p, d)| *d && p.is_empty()));
    let kept: Vec<(String, bool)> = items
        .iter()
        .filter(|(p, _)| !p.trim_end_matches('/').is_empty())
        .take(index_limit)
        .cloned()
        .collect();
    Ok(merge_links(
        kept,
        &link_paths,
        &links,
        query,
        limit,
        total.saturating_sub(root) > index_limit,
    ))
}

/// `WorkspaceSearchIndex.list`: every indexed entry with its ancestor folders, sorted.
pub async fn list(cwd: &str) -> Result<Value, SearchError> {
    let picker = picker_for(cwd).await?;
    let (items, total, _) =
        search_visible(cwd, &picker, "", Kind::Mixed, WORKSPACE_INDEX_PAGE_SIZE).await?;
    let root = usize::from(items.iter().any(|(p, d)| *d && p.is_empty()));
    let mut by_path: HashMap<String, bool> = HashMap::new();
    let mut mapped = 0;
    for (path, directory) in &items {
        let path = path.trim_end_matches('/');
        if path.is_empty() {
            continue;
        }
        if mapped >= WORKSPACE_INDEX_MAX_ENTRIES {
            break;
        }
        mapped += 1;
        by_path.insert(path.to_owned(), *directory);
        let mut parent = path.rfind('/').map(|i| &path[..i]);
        while let Some(p) = parent {
            by_path.entry(p.to_owned()).or_insert(true);
            parent = p.rfind('/').map(|i| &p[..i]);
        }
    }
    let (links, link_paths) = symlink_entries(cwd, &picker).await;
    by_path.retain(|path, _| !link_paths.contains(path));
    for (path, directory) in links {
        by_path.insert(path.clone(), directory);
        let mut parent = path.rfind('/').map(|i| path[..i].to_owned());
        while let Some(p) = parent {
            parent = p.rfind('/').map(|i| p[..i].to_owned());
            by_path.entry(p).or_insert(true);
        }
    }
    let mut sorted: Vec<(String, bool)> = by_path.into_iter().collect();
    sorted.sort_by(|a, b| super::entries::locale_compare_numeric(&a.0, &b.0));
    let truncated = total.saturating_sub(root) > WORKSPACE_INDEX_MAX_ENTRIES
        || sorted.len() > WORKSPACE_INDEX_MAX_ENTRIES;
    sorted.truncate(WORKSPACE_INDEX_MAX_ENTRIES);
    Ok(json!({
        "entries": sorted.iter().filter_map(|(p, d)| entry(p, *d)).collect::<Vec<_>>(),
        "truncated": truncated,
    }))
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || unicode_mark(c)
}

fn unicode_mark(c: char) -> bool {
    matches!(c as u32, 0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F)
}

/// UTF-16 index of each char start, for JS string offsets.
fn utf16_offsets(line: &str) -> Vec<(usize, usize, char)> {
    let mut out = Vec::new();
    let mut unit = 0;
    for (byte, c) in line.char_indices() {
        out.push((byte, unit, c));
        unit += c.len_utf16();
    }
    out
}

fn is_whole_word(line: &str, start: usize, end: usize) -> bool {
    if end <= start {
        return false;
    }
    let chars = utf16_offsets(line);
    let at = |unit: usize| {
        chars
            .iter()
            .find(|(_, u, _)| *u == unit)
            .map(|(_, _, c)| *c)
    };
    let before = |unit: usize| {
        chars
            .iter()
            .rev()
            .find(|(_, u, _)| *u < unit)
            .map(|(_, _, c)| *c)
    };
    let left = start == 0
        || !before(start).is_some_and(is_word_char)
        || !at(start).is_some_and(is_word_char);
    let total: usize = line.encode_utf16().count();
    let right = end >= total
        || !at(end).is_some_and(is_word_char)
        || !before(end).is_some_and(is_word_char);
    left && right
}

fn parse_records(stdout: &str, fields: usize, truncated: bool) -> Vec<Vec<String>> {
    let mut records = Vec::new();
    let mut rest = stdout;
    while !rest.is_empty() {
        let mut record = Vec::new();
        let mut complete = true;
        for _ in 0..fields - 1 {
            match rest.find('\0') {
                Some(i) => {
                    record.push(rest[..i].to_owned());
                    rest = &rest[i + 1..];
                }
                None => {
                    complete = false;
                    break;
                }
            }
        }
        if !complete {
            break;
        }
        match rest.find('\n') {
            Some(i) => {
                record.push(rest[..i].to_owned());
                rest = &rest[i + 1..];
                records.push(record);
            }
            None => {
                if !truncated {
                    record.push(rest.to_owned());
                    records.push(record);
                }
                break;
            }
        }
    }
    records
}

async fn git_grep(
    cwd: &str,
    pattern: &str,
    regex: bool,
    ignore_case: bool,
    whole_word: bool,
    only_matching: bool,
) -> Option<process::Output> {
    let max = (CONTENT_SEARCH_MAX_MATCHES_PER_FILE + 1).to_string();
    let mut args: Vec<&str> = vec![
        "-c",
        "core.quotePath=false",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "grep.column=false",
        "-c",
        "grep.fullName=false",
        "-c",
        "grep.threads=4",
        "-c",
        "submodule.recurse=false",
        "grep",
        "--untracked",
        "--exclude-standard",
        "--no-color",
        "-I",
        "-n",
        "-z",
        "-m",
        &max,
    ];
    if only_matching {
        args.extend(["-o", "--column"]);
    }
    if ignore_case {
        args.push("-i");
    }
    if whole_word {
        args.push("-w");
    }
    args.extend([if regex { "-P" } else { "-F" }, "-e", pattern]);
    process::run(
        Run::git("WorkspaceSearchIndex.gitGrep", cwd, &args)
            .allow_non_zero()
            .timeout(30_000)
            .max_output(GIT_GREP_MAX_OUTPUT_BYTES),
    )
    .await
    .ok()
}

fn js_index_of(haystack: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    if needle.is_empty() {
        return Some(from.min(haystack.len()));
    }
    (from..=haystack.len().saturating_sub(needle.len()))
        .find(|&i| haystack[i..].starts_with(needle))
}

/// `projects.searchContents` (`searchContentsWithGit`).
pub async fn search_contents(cwd: &str, input: &Value) -> Result<Value, SearchError> {
    let query = input["query"].as_str().unwrap_or_default();
    let limit = input["limit"].as_u64().unwrap_or(50) as usize;
    let case_sensitive = input["caseSensitive"].as_bool() == Some(true);
    let whole_word = input["wholeWord"].as_bool() == Some(true);
    let use_regex = input["useRegex"].as_bool() == Some(true);
    let bare_word = !query.is_empty() && query.chars().all(is_word_char);
    let git_whole_word = whole_word && !use_regex && bare_word;
    let mut regex_mode = use_regex;
    let mut fallback_error = None;
    let failed = |reason: &str| SearchError::SearchFailed {
        cwd: cwd.to_owned(),
        reason: reason.to_owned(),
    };
    // fff compiles the pattern with Rust's regex crate (`(?i)` prepended when case-insensitive)
    // and searches an invalid one as a literal, reporting the compile error.
    if regex_mode {
        let compiled = if case_sensitive {
            query.to_owned()
        } else {
            format!("(?i){query}")
        };
        if let Err(error) = regex::Regex::new(&compiled) {
            fallback_error = Some(error.to_string());
            regex_mode = false;
        }
    }
    let mut result = git_grep(
        cwd,
        query,
        regex_mode,
        !case_sensitive,
        git_whole_word,
        false,
    )
    .await
    .ok_or_else(|| failed("git grep could not run."))?;
    if regex_mode && result.exit_code == 128 {
        fallback_error = Some(
            result
                .stderr
                .trim()
                .lines()
                .next()
                .unwrap_or("Invalid regex")
                .to_owned(),
        );
        regex_mode = false;
        result = git_grep(cwd, query, false, !case_sensitive, git_whole_word, false)
            .await
            .ok_or_else(|| failed("git grep could not run."))?;
    }
    if result.exit_code > 1 {
        return Err(failed("git grep failed."));
    }
    let mut regex_matches: HashMap<String, (usize, Vec<String>)> = HashMap::new();
    if regex_mode {
        let ranges = git_grep(cwd, query, true, !case_sensitive, git_whole_word, true)
            .await
            .ok_or_else(|| failed("git grep could not run."))?;
        if ranges.exit_code == 0 {
            for record in parse_records(&ranges.stdout, 4, ranges.stdout_truncated) {
                let key = format!("{}\0{}", record[0], record[1]);
                let column: usize = record[2].parse().unwrap_or(1);
                regex_matches
                    .entry(key)
                    .or_insert((column, Vec::new()))
                    .1
                    .push(record[3].clone());
            }
        }
    }
    let literal_units: Vec<u16> = if case_sensitive {
        query.encode_utf16().collect()
    } else {
        query.to_lowercase().encode_utf16().collect()
    };
    let mut matches = Vec::new();
    let mut per_file: HashMap<String, usize> = HashMap::new();
    let mut file_capped = false;
    // fff walks files grouped by folder, a folder's own files before its subfolders'.
    let mut records = parse_records(&result.stdout, 3, result.stdout_truncated);
    records.sort_by(|a, b| {
        let split = |p: &str| {
            p.rsplit_once('/')
                .map_or((String::new(), p.to_owned()), |(d, f)| {
                    (d.to_owned(), f.to_owned())
                })
        };
        split(&a[0]).cmp(&split(&b[0]))
    });
    for record in records {
        let (path, line_number, raw) = (&record[0], &record[1], &record[2]);
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let units: Vec<u16> = line.encode_utf16().collect();
        let mut cut = CONTENT_LINE_MAX_LENGTH.min(units.len());
        if cut < units.len() && (0xD800..=0xDBFF).contains(&units[cut - 1]) {
            cut -= 1;
        }
        let line_content = String::from_utf16_lossy(&units[..cut]);
        let ranges: Vec<(usize, usize)> = if regex_mode {
            let key = format!("{path}\0{line_number}");
            match regex_matches.get(&key) {
                None => Vec::new(),
                Some((column, texts)) => {
                    let line_bytes = raw.as_bytes();
                    let first =
                        String::from_utf8_lossy(&line_bytes[..(column - 1).min(line_bytes.len())])
                            .encode_utf16()
                            .count();
                    let raw_units: Vec<u16> = raw.encode_utf16().collect();
                    let mut found: Vec<(usize, usize)> = Vec::new();
                    for text in texts {
                        let t: Vec<u16> = text.encode_utf16().collect();
                        let from = found.last().map_or(first, |r| r.1);
                        match js_index_of(&raw_units, &t, from) {
                            Some(start) => found.push((start, start + t.len())),
                            None => break,
                        }
                    }
                    found
                        .into_iter()
                        .filter(|(s, _)| *s < units.len())
                        .map(|(s, e)| (s, e.min(units.len())))
                        .collect()
                }
            }
        } else {
            let source: Vec<u16> = if whole_word {
                units.clone()
            } else {
                units[..cut].to_vec()
            };
            let hay: Vec<u16> = if case_sensitive {
                source
            } else {
                String::from_utf16_lossy(&source)
                    .to_lowercase()
                    .encode_utf16()
                    .collect()
            };
            let mut found = Vec::new();
            let mut from = 0;
            while !literal_units.is_empty() {
                match js_index_of(&hay, &literal_units, from) {
                    Some(start) => {
                        found.push((start, start + literal_units.len()));
                        from = start + literal_units.len();
                    }
                    None => break,
                }
            }
            found
        };
        let ranges: Vec<(usize, usize)> = ranges
            .into_iter()
            .filter(|(s, e)| !whole_word || is_whole_word(line, *s, *e))
            .collect();
        if whole_word && ranges.is_empty() {
            continue;
        }
        let count = per_file.entry(path.clone()).or_default();
        if *count >= CONTENT_SEARCH_MAX_MATCHES_PER_FILE {
            file_capped = true;
            continue;
        }
        *count += 1;
        matches.push(json!({
            "path": path,
            "lineNumber": line_number.parse::<u64>().unwrap_or(1),
            "lineContent": line_content,
            "matchRanges": ranges.iter().filter(|(_, e)| *e <= cut).map(|(s, e)| json!({"start": s, "end": e})).collect::<Vec<_>>(),
        }));
        if matches.len() > limit {
            break;
        }
    }
    let truncated = matches.len() > limit || file_capped || result.stdout_truncated;
    matches.truncate(limit);
    let mut out = json!({"matches": matches, "truncated": truncated});
    if let Some(error) = fallback_error {
        out["regexFallbackError"] = json!(error);
    }
    Ok(out)
}

/// Drops the index for `cwd` after a file was created, as `WorkspaceEntries.refresh` rescans.
pub fn refresh(cwd: &str) {
    if let Some(index) = lock(indexes()).get_mut(cwd) {
        index.ignored = None;
        if let Ok(mut guard) = index.picker.write()
            && let Some(picker) = guard.as_mut()
        {
            let _ = picker.collect_files();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_queries_like_ts() {
        assert_eq!(normalize_query("  @Src/App "), "src/app");
        assert_eq!(normalize_query("./src"), "src");
        assert_eq!(normalize_query("../x"), "x");
        assert_eq!(normalize_query(""), "");
    }

    #[test]
    fn whole_words() {
        assert!(is_whole_word("say hello world", 4, 9));
        assert!(!is_whole_word("sayhello", 3, 8));
    }

    #[test]
    fn git_grep_records() {
        let records = parse_records("a.txt\x003\0hello\nb.txt\x001\0x\n", 3, false);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0], vec!["a.txt", "3", "hello"]);
    }
}
