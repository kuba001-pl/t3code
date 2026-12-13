//! `WorkspaceEntries` (`apps/server/src/workspace/WorkspaceEntries.ts`): folder browsing for the
//! project picker, folder listings with ignore labels, and ignored-file listings.

use std::cmp::Ordering;
use std::os::unix::fs::MetadataExt;
use std::time::Duration;

use serde_json::{Value, json};

use super::paths::{self, RootError};
use super::wire::{io_defect, tagged_defect};
use crate::vcs::process::{self, Run};

/// A folder's entries, whether it was reached through a link, and the nested repositories on
/// the way to it.
type Listed = (Vec<(String, &'static str)>, bool, Vec<String>);

const IGNORED_FILES_LIMIT: usize = 200;
const IGNORE_CHECK_CHUNK_SIZE: usize = 1000;
const SYMLINK_TARGET_STAT_TIMEOUT: Duration = Duration::from_secs(1);

/// ASCII punctuation in ICU root collation order (it differs from code point order).
const ICU_PUNCTUATION: &str = " _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";

/// A primary collation key: punctuation by ICU rank, then digits, then letters case-folded.
fn collation_key(text: &str, numeric: bool) -> Vec<(u8, String)> {
    let mut parts = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() {
            if !numeric {
                parts.push((2, c.to_string()));
                continue;
            }
            let mut digits = c.to_string();
            while let Some(d) = chars.peek().copied().filter(char::is_ascii_digit) {
                digits.push(d);
                chars.next();
            }
            let trimmed = digits.trim_start_matches('0');
            parts.push((2, format!("{trimmed:0>40}")));
        } else if c.is_alphanumeric() {
            parts.push((3, c.to_lowercase().collect()));
        } else if let Some(rank) = ICU_PUNCTUATION.find(c) {
            parts.push((0, format!("{rank:03}")));
        } else {
            parts.push((1, c.to_string()));
        }
    }
    parts
}

/// `String.prototype.localeCompare(other, undefined, { numeric: true })` for file names: ICU root
/// collation, approximated as case-insensitive with digit runs compared by value, then lowercase
/// before uppercase.
pub fn locale_compare_numeric(left: &str, right: &str) -> Ordering {
    locale_compare_by(left, right, true)
}

/// `String.prototype.localeCompare(other)`: the same approximation, digits compared one by one.
pub fn locale_compare(left: &str, right: &str) -> Ordering {
    locale_compare_by(left, right, false)
}

fn locale_compare_by(left: &str, right: &str, numeric: bool) -> Ordering {
    collation_key(left, numeric)
        .cmp(&collation_key(right, numeric))
        .then_with(|| {
            // Tertiary: lowercase sorts before uppercase.
            let flip = |s: &str| {
                s.chars()
                    .map(|c| {
                        if c.is_uppercase() {
                            c.to_lowercase().next().unwrap_or(c)
                        } else {
                            c.to_uppercase().next().unwrap_or(c)
                        }
                    })
                    .collect::<String>()
            };
            flip(left).cmp(&flip(right))
        })
}

/// A browse failure (`WorkspaceEntriesBrowseError`).
pub enum BrowseError {
    WindowsPath {
        cwd: Option<String>,
        partial: String,
    },
    ProjectRequired {
        partial: String,
    },
    ReadDirectory {
        cwd: Option<String>,
        partial: String,
        parent: String,
        cause: std::io::Error,
    },
}

impl BrowseError {
    pub fn to_wire(&self, partial_path: &str, cwd: Option<&str>) -> Value {
        let mut error = serde_json::Map::new();
        error.insert("_tag".into(), json!("FilesystemBrowseError"));
        error.insert("partialPath".into(), json!(partial_path));
        if let Some(cwd) = cwd {
            error.insert("cwd".into(), json!(cwd));
        }
        let from = |cwd: &Option<String>| {
            cwd.as_ref()
                .map(|c| format!(" from '{c}'"))
                .unwrap_or_default()
        };
        let cause = match self {
            Self::WindowsPath { cwd, partial } => {
                error.insert("failure".into(), json!("windows_path_unsupported"));
                error.insert("platform".into(), json!("linux"));
                tagged_defect(
                    "WorkspaceEntriesWindowsPathUnsupportedError",
                    format!(
                        "Windows-style workspace path '{partial}' is not supported on 'linux'{}.",
                        from(cwd)
                    ),
                    None,
                )
            }
            Self::ProjectRequired { partial } => {
                error.insert("failure".into(), json!("current_project_required"));
                tagged_defect(
                    "WorkspaceEntriesCurrentProjectRequiredError",
                    format!(
                        "A current project is required to browse relative workspace path '{partial}'."
                    ),
                    None,
                )
            }
            Self::ReadDirectory {
                cwd,
                partial,
                parent,
                cause,
            } => {
                error.insert("failure".into(), json!("read_directory_failed"));
                error.insert("parentPath".into(), json!(parent));
                if cause.raw_os_error() == Some(2) {
                    error.insert("pathMissing".into(), json!(true));
                }
                tagged_defect(
                    "WorkspaceEntriesReadDirectoryError",
                    format!(
                        "Failed to read workspace directory '{parent}' while browsing '{partial}'{}.",
                        from(cwd)
                    ),
                    Some(io_defect(cause, "scandir", parent)),
                )
            }
        };
        let cwd_text = cwd.map(|c| format!(" from '{c}'")).unwrap_or_default();
        error.insert(
            "message".into(),
            json!(format!(
                "Failed to browse filesystem path '{partial_path}'{cwd_text}."
            )),
        );
        error.insert("cause".into(), cause);
        Value::Object(error)
    }
}

/// `filesystem.browse`.
pub async fn browse(partial: &str, cwd: Option<&str>) -> Result<Value, BrowseError> {
    if paths::is_windows_absolute_path(partial) {
        return Err(BrowseError::WindowsPath {
            cwd: cwd.map(str::to_owned),
            partial: partial.to_owned(),
        });
    }
    let resolved = if !paths::is_explicit_relative_path(partial) {
        paths::resolve(&[&paths::expand_home(partial)])
    } else {
        let Some(cwd) = cwd else {
            return Err(BrowseError::ProjectRequired {
                partial: partial.to_owned(),
            });
        };
        paths::resolve(&[&paths::expand_home(cwd), partial])
    };
    let ends_with_separator = partial.ends_with('/') || partial.ends_with('\\') || partial == "~";
    let parent = if ends_with_separator {
        resolved.clone()
    } else {
        paths::dirname(&resolved)
    };
    let prefix = if ends_with_separator {
        String::new()
    } else {
        paths::basename(&resolved)
    };
    let dirents = match std::fs::read_dir(&parent) {
        Ok(iter) => iter.filter_map(Result::ok).collect::<Vec<_>>(),
        Err(error) if matches!(error.raw_os_error(), Some(1 | 13)) => Vec::new(),
        Err(cause) => {
            return Err(BrowseError::ReadDirectory {
                cwd: cwd.map(str::to_owned),
                partial: partial.to_owned(),
                parent,
                cause,
            });
        }
    };
    let show_hidden = ends_with_separator || prefix.starts_with('.');
    let lower_prefix = prefix.to_lowercase();
    let mut entries = Vec::new();
    let mut symlinks = Vec::new();
    for dirent in dirents {
        let name = dirent.file_name().to_string_lossy().into_owned();
        if !name.to_lowercase().starts_with(&lower_prefix)
            || (!show_hidden && name.starts_with('.'))
            || name.trim_end() != name
        {
            continue;
        }
        let full = paths::join(&[&parent, &name]);
        let Ok(kind) = dirent.file_type() else {
            continue;
        };
        if kind.is_dir() {
            entries.push((name, full));
        } else if kind.is_symlink() {
            symlinks.push((name, full));
        }
    }
    for (name, full) in symlinks {
        let target = full.clone();
        let is_dir = tokio::time::timeout(
            SYMLINK_TARGET_STAT_TIMEOUT,
            tokio::task::spawn_blocking(move || {
                std::fs::metadata(&target).is_ok_and(|m| m.is_dir())
            }),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(false);
        if is_dir {
            entries.push((name, full));
        }
    }
    entries.sort_by(|a, b| locale_compare_numeric(&a.0, &b.0));
    Ok(json!({
        "parentPath": parent,
        "entries": entries.into_iter().map(|(name, full)| json!({"name": name, "fullPath": full})).collect::<Vec<_>>(),
    }))
}

/// A listing failure (`WorkspaceEntriesError` as `ProjectListEntriesError` fields).
pub enum ListError {
    Root(RootError),
    ReadDirectory {
        cwd: String,
        partial: String,
        parent: String,
        cause: Value,
    },
    Index {
        failure: &'static str,
        cwd: String,
        detail: Option<String>,
        timeout: Option<String>,
        defect: Value,
    },
}

impl ListError {
    /// `projectEntriesFailureContext` plus the defect.
    pub fn context(&self) -> (Vec<(&'static str, Value)>, Value) {
        match self {
            Self::Root(root) => (root.failure_context(), root.defect()),
            Self::ReadDirectory {
                cwd,
                partial,
                parent,
                cause,
            } => {
                let message = format!(
                    "Failed to read workspace directory '{parent}' while browsing '{partial}' from '{cwd}'."
                );
                (
                    vec![
                        ("failure", json!("directory_list_failed")),
                        ("normalizedCwd", json!(cwd)),
                        ("detail", json!(message)),
                    ],
                    tagged_defect(
                        "WorkspaceEntriesReadDirectoryError",
                        message,
                        Some(cause.clone()),
                    ),
                )
            }
            Self::Index {
                failure,
                cwd,
                detail,
                timeout,
                defect,
            } => {
                let mut context = vec![("failure", json!(failure)), ("normalizedCwd", json!(cwd))];
                if let Some(timeout) = timeout {
                    context.push(("timeout", json!(timeout)));
                }
                if let Some(detail) = detail {
                    context.push(("detail", json!(detail)));
                }
                (context, defect.clone())
            }
        }
    }
}

fn realpath(path: &str) -> std::io::Result<String> {
    std::fs::canonicalize(path).map(|p| p.to_string_lossy().into_owned())
}

fn is_same_or_inside(parent: &str, child: &str) -> bool {
    let rel = paths::relative(parent, child);
    rel != ".." && !rel.starts_with("../") && !paths::is_absolute(&rel)
}

async fn check_ignore(cwd: &str, stdin: String) -> Option<process::Output> {
    process::run(Run {
        stdin: Some(stdin),
        ..Run::git(
            "WorkspaceEntries.list",
            cwd,
            &[
                "-c",
                "core.fsmonitor=false",
                "check-ignore",
                "-z",
                "--stdin",
            ],
        )
        .allow_non_zero()
        .timeout(10_000)
        .max_output(16 * 1024 * 1024)
    })
    .await
    .ok()
}

/// `projects.listEntries` with a `directoryPath`.
pub async fn list_directory(
    normalized_cwd: &str,
    directory_path: &str,
) -> Result<Value, ListError> {
    let to_error = |cause: Value| ListError::ReadDirectory {
        cwd: normalized_cwd.to_owned(),
        partial: directory_path.to_owned(),
        parent: paths::resolve(&[normalized_cwd, directory_path]),
        cause,
    };
    let (absolute, relative) = if directory_path.is_empty() {
        (normalized_cwd.to_owned(), String::new())
    } else {
        paths::resolve_within_root(normalized_cwd, directory_path)
            .map_err(|outside| to_error(outside.defect()))?
    };
    let cwd = normalized_cwd.to_owned();
    let rel = relative.clone();
    let listed = tokio::task::spawn_blocking(move || -> Result<Listed, Value> {
        let root = realpath(&cwd).map_err(|e| io_defect(&e, "realpath", &cwd))?;
        let is_listable = |resolved: &str| {
            if is_same_or_inside(&root, resolved) {
                !paths::relative(&root, resolved)
                    .split('/')
                    .any(|s| s == ".git")
            } else {
                !paths::is_network_path(resolved) && !resolved.split('/').any(|s| s == ".git")
            }
        };
        let directory = realpath(&absolute).map_err(|e| io_defect(&e, "realpath", &absolute))?;
        let relative_dir = paths::relative(&root, &directory);
        if !is_listable(&directory) || rel.split('/').any(|s| s == ".git") {
            return Err(super::wire::error_defect(
                "Directory must not be a network share or inside .git.",
            ));
        }
        let mut children: Vec<std::fs::DirEntry> = std::fs::read_dir(&directory)
            .map_err(|e| io_defect(&e, "scandir", &directory))?
            .filter_map(Result::ok)
            .collect();
        children.sort_by_key(std::fs::DirEntry::file_name);
        let mut visited: Option<Vec<String>> = None;
        let mut entries = Vec::new();
        for child in &children {
            let name = child.file_name().to_string_lossy().into_owned();
            if name == ".git" {
                continue;
            }
            let Ok(kind) = child.file_type() else {
                continue;
            };
            let kind = if kind.is_dir() {
                Some("directory")
            } else if kind.is_file() {
                Some("file")
            } else if kind.is_symlink() {
                (|| {
                    let resolved = realpath(&paths::join(&[&directory, &name])).ok()?;
                    if !is_listable(&resolved) {
                        return None;
                    }
                    let stat = std::fs::metadata(&resolved).ok()?;
                    if stat.is_file() {
                        return Some("file");
                    }
                    if !stat.is_dir() {
                        return None;
                    }
                    let folders = visited.get_or_insert_with(|| {
                        let mut folders = vec![root.clone()];
                        let mut current = cwd.clone();
                        for segment in rel.split('/').filter(|s| !s.is_empty()) {
                            current = paths::join(&[&current, segment]);
                            if let Ok(real) = realpath(&current) {
                                folders.push(real);
                            }
                        }
                        folders
                    });
                    (!folders
                        .iter()
                        .any(|folder| is_same_or_inside(&resolved, folder)))
                    .then_some("directory")
                })()
            } else {
                None
            };
            if let Some(kind) = kind {
                let path = if rel.is_empty() {
                    name
                } else {
                    format!("{rel}/{name}")
                };
                entries.push((path, kind));
            }
        }
        let mut nested = Vec::new();
        let segments: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
        for index in 1..=segments.len() {
            let candidate = segments[..index].join("/");
            if std::fs::symlink_metadata(paths::join(&[&cwd, &candidate, ".git"])).is_ok() {
                nested.push(candidate);
            }
        }
        let through_symlink = relative_dir != rel;
        Ok((entries, through_symlink, nested))
    })
    .await
    .expect("listing task panicked")
    .map_err(to_error)?;
    let (entries, through_symlink, nested_git_roots) = listed;

    let mut git_root = String::new();
    let mut git_prefix = String::new();
    let stdin_for = |paths_list: &[&str], prefix: &str| {
        format!(
            "{}\0",
            paths_list
                .iter()
                .map(|p| format!("./{}", &p[prefix.len()..]))
                .collect::<Vec<_>>()
                .join("\0")
        )
    };
    for nested in &nested_git_roots {
        let probe = format!("{nested}/.git");
        let cwd = paths::join(&[normalized_cwd, &git_root]);
        let result = check_ignore(&cwd, stdin_for(&[probe.as_str()], &git_prefix)).await;
        if result.map(|r| r.exit_code) != Some(128) {
            continue;
        }
        git_root = nested.clone();
        git_prefix = format!("{git_root}/");
    }
    let git_cwd = paths::join(&[normalized_cwd, &git_root]);
    let is_glob = |p: &str| p.contains(['*', '?', '[', '\\']);
    let directory_git_path = relative
        .get(git_prefix.len()..)
        .unwrap_or_default()
        .to_owned();
    if entries.len() > IGNORE_CHECK_CHUNK_SIZE
        && !directory_git_path.is_empty()
        && !through_symlink
        && !is_glob(&directory_git_path)
        && check_ignore(&git_cwd, stdin_for(&[relative.as_str()], &git_prefix))
            .await
            .map(|r| r.exit_code)
            == Some(0)
    {
        return Ok(json!({
            "entries": entries.iter().map(|(p, k)| json!({"path": p, "kind": k, "ignored": true})).collect::<Vec<_>>(),
            "truncated": false,
        }));
    }
    let mut ignored = std::collections::HashSet::new();
    let plain: Vec<&str> = entries
        .iter()
        .map(|(p, _)| p.as_str())
        .filter(|p| !is_glob(p))
        .collect();
    for chunk in plain.chunks(IGNORE_CHECK_CHUNK_SIZE) {
        let Some(result) = check_ignore(&git_cwd, stdin_for(chunk, &git_prefix)).await else {
            break;
        };
        if result.exit_code != 0 && result.exit_code != 1 {
            break;
        }
        for path in result.stdout.split('\0') {
            ignored.insert(format!(
                "{git_prefix}{}",
                path.strip_prefix("./").unwrap_or(path)
            ));
        }
    }
    let mut glob_batches: Vec<Vec<String>> = Vec::new();
    let mut batch_length = usize::MAX;
    for (path, _) in &entries {
        if !is_glob(path) {
            continue;
        }
        let git_path = path[git_prefix.len()..].to_owned();
        if batch_length.saturating_add(git_path.len()) > 16_000 {
            glob_batches.push(Vec::new());
            batch_length = 0;
        }
        batch_length += git_path.len() + 1;
        if let Some(batch) = glob_batches.last_mut() {
            batch.push(git_path);
        }
    }
    if !glob_batches.is_empty() {
        let prefix = process::run(
            Run::git(
                "WorkspaceEntries.list",
                &git_cwd,
                &["rev-parse", "--show-prefix"],
            )
            .allow_non_zero()
            .timeout(10_000),
        )
        .await
        .ok()
        .filter(|r| r.exit_code == 0)
        .map(|r| r.stdout.strip_suffix('\n').unwrap_or(&r.stdout).to_owned());
        if let Some(status_prefix) = prefix {
            for batch in glob_batches {
                let mut args: Vec<String> = [
                    "--no-optional-locks",
                    "--literal-pathspecs",
                    "-c",
                    "core.fsmonitor=false",
                    "status",
                    "--porcelain=v1",
                    "-z",
                    "--no-renames",
                    "--ignored=matching",
                    "--untracked-files=normal",
                    "--",
                ]
                .iter()
                .map(|s| (*s).to_owned())
                .collect();
                args.extend(batch.iter().cloned());
                let result = process::run(Run {
                    args,
                    ..Run::git("WorkspaceEntries.list", &git_cwd, &[])
                        .allow_non_zero()
                        .timeout(10_000)
                        .max_output(16 * 1024 * 1024)
                })
                .await;
                let Ok(result) = result else { continue };
                if result.exit_code != 0 || result.stdout_truncated {
                    continue;
                }
                let marker = format!("!! {status_prefix}");
                let ignored_paths: std::collections::HashSet<String> = result
                    .stdout
                    .split('\0')
                    .filter(|r| r.starts_with(&marker))
                    .map(|r| r[3 + status_prefix.len()..].to_owned())
                    .collect();
                let folders: Vec<&String> =
                    ignored_paths.iter().filter(|p| p.ends_with('/')).collect();
                for git_path in batch {
                    if ignored_paths.contains(&git_path)
                        || folders
                            .iter()
                            .any(|f| format!("{git_path}/").starts_with(f.as_str()))
                    {
                        ignored.insert(format!("{git_prefix}{git_path}"));
                    }
                }
            }
        }
    }
    Ok(json!({
        "entries": entries.iter().map(|(p, k)| {
            if ignored.contains(p) { json!({"path": p, "kind": k, "ignored": true}) } else { json!({"path": p, "kind": k}) }
        }).collect::<Vec<_>>(),
        "truncated": false,
    }))
}

/// `findNestedWorktreeFiles`: the index skips gitignored folders where worktrees often live
/// (`.worktrees/x`), so a path relative to such a worktree is found when it names a file exactly.
pub async fn with_nested_worktree_files(
    cwd: &str,
    query: &str,
    result: Value,
    limit: usize,
) -> Value {
    let relative = query.trim().replace('\\', "/");
    let mut relative = relative.as_str();
    while let Some(rest) = relative.strip_prefix("./") {
        relative = rest;
    }
    let indexed = result["entries"].as_array().cloned().unwrap_or_default();
    if !relative.contains('/')
        || relative.ends_with('/')
        || paths::is_absolute(relative)
        || paths::is_windows_absolute_path(relative)
        || relative.split('/').any(|s| s == "..")
        || indexed.iter().any(|e| {
            e["kind"] == "file"
                && e["path"]
                    .as_str()
                    .is_some_and(|p| p == relative || p.ends_with(&format!("/{relative}")))
        })
    {
        return result;
    }
    let list = |extra: &'static [&'static str]| async move {
        let mut args = vec!["worktree", "list", "--porcelain"];
        args.extend(extra);
        process::run(
            Run::git("WorkspaceEntries.listWorktrees", cwd, &args)
                .allow_non_zero()
                .timeout(5_000),
        )
        .await
        .ok()
        .filter(|r| r.exit_code == 0)
        .map(|r| r.stdout)
    };
    let listed = match list(&["-z"]).await {
        Some(listed) => listed,
        None => match list(&[]).await {
            Some(lines) => lines.replace('\n', "\0"),
            None => return result,
        },
    };
    let real_cwd = realpath(cwd).unwrap_or_else(|_| cwd.to_owned());
    let mut found = Vec::new();
    for record in listed.split("\0\0") {
        let fields: Vec<&str> = record.split('\0').collect();
        let Some(root) = fields.iter().find_map(|f| f.strip_prefix("worktree ")) else {
            continue;
        };
        if fields.iter().any(|f| f.starts_with("prunable")) {
            continue;
        }
        let rel = paths::relative(&real_cwd, root);
        if rel.is_empty() || rel == ".." || rel.starts_with("../") || paths::is_absolute(&rel) {
            continue;
        }
        let candidate = format!("{rel}/{relative}");
        if std::fs::metadata(paths::join(&[&real_cwd, &candidate])).is_ok_and(|m| m.is_file()) {
            found.push(json!({"path": candidate, "kind": "file"}));
        }
    }
    if found.is_empty() {
        return result;
    }
    let total = found.len() + indexed.len();
    let entries: Vec<Value> = found.into_iter().chain(indexed).take(limit).collect();
    json!({
        "entries": entries,
        "truncated": result["truncated"].as_bool() == Some(true) || total > limit,
    })
}

/// `projects.listIgnoredFiles`.
pub async fn list_ignored_files(normalized_cwd: &str, query: Option<&str>) -> Value {
    let empty = json!({"files": [], "truncated": false});
    let Ok(result) = process::run(
        Run::git(
            "WorkspaceEntries.listIgnoredFiles",
            normalized_cwd,
            &[
                "-c",
                "core.fsmonitor=false",
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-standard",
                "--directory",
                "--no-empty-directory",
                "-z",
            ],
        )
        .allow_non_zero()
        .timeout(10_000)
        .max_output(usize::MAX),
    )
    .await
    else {
        return empty;
    };
    if result.exit_code != 0 {
        return empty;
    }
    let query = query.unwrap_or_default().to_lowercase();
    let mut kept: Vec<&str> = result
        .stdout
        .split('\0')
        .filter(|e| !e.is_empty() && !e.ends_with('/') && e.to_lowercase().contains(&query))
        .collect();
    kept.sort_unstable();
    let truncated = kept.len() > IGNORED_FILES_LIMIT;
    kept.truncate(IGNORED_FILES_LIMIT);
    let files: Vec<Value> = kept
        .into_iter()
        .filter_map(|path| {
            let stat = std::fs::symlink_metadata(paths::join(&[normalized_cwd, path])).ok()?;
            stat.is_file()
                .then(|| json!({"path": path, "byteLength": stat.size()}))
        })
        .collect();
    json!({"files": files, "truncated": truncated})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_locale_order() {
        let mut names = vec!["b", "a10", "A2", ".git", "a2", "Zed", "assets"];
        names.sort_by(|a, b| locale_compare_numeric(a, b));
        assert_eq!(names, vec![".git", "a2", "A2", "a10", "assets", "b", "Zed"]);
    }

    #[test]
    fn plain_locale_order_matches_node() {
        // Expected order from Node's `localeCompare` (ICU root).
        let expected = vec![
            "_x",
            "1a",
            "a b",
            "a_b",
            "a-b",
            "a.b",
            "a/",
            "a~",
            "a0",
            "a1",
            "A1",
            "a9b",
            "ab",
            "aB",
            "big-1.txt",
            "big-10.txt",
            "big-100.txt",
            "big-2.txt",
            "src",
            "Src",
            "src_x",
            "src-x",
            "src.ts",
            "src/a/b",
            "src/app",
            "z",
            "Z",
        ];
        let mut names = expected.clone();
        names.reverse();
        names.sort_by(|a, b| locale_compare(a, b));
        assert_eq!(names, expected);
    }
}
