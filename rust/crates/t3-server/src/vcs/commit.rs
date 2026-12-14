//! `GitVcsDriver.commit` and `prepareCommitContext` (`apps/server/src/vcs/GitVcsDriverCore.ts`):
//! staging into the real index behind a snapshot a failed commit restores, the conflict-marker
//! check, merges that resolve to HEAD's tree, hook progress from Git's trace2 events, and the
//! index sync after a commit of selected paths.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use super::driver::{self, GitCommandError, Opts, REVIEW_METADATA_MAX_OUTPUT_BYTES, js_len};
use super::process::Output;

/// `PREPARED_COMMIT_PATCH_MAX_OUTPUT_BYTES`.
const PREPARED_COMMIT_PATCH_MAX_OUTPUT_BYTES: usize = 49_000;
const SPLIT_INDEX_CONFIG: [&str; 4] = [
    "-c",
    "core.splitIndex=false",
    "-c",
    "splitIndex.sharedIndexExpire=never",
];
const DIFF: [&str; 5] = [
    "-c",
    "diff.relative=false",
    "diff",
    "--no-ext-diff",
    "--no-textconv",
];

type Env = Vec<(String, String)>;

/// `commitPathspecs`: repository-relative literal pathspecs, on stdin when Git reads them there.
#[derive(Clone)]
pub struct Selection {
    pub args: Vec<String>,
    pub stdin: Option<String>,
    pub file_paths: Vec<String>,
    pub from_stdin: bool,
}

fn commit_pathspecs(file_paths: &[String], from_stdin: bool) -> Selection {
    let pathspecs: Vec<String> = file_paths
        .iter()
        .map(|file| format!(":(top,literal){file}"))
        .collect();
    if from_stdin {
        Selection {
            args: vec![
                "--pathspec-from-file=-".into(),
                "--pathspec-file-nul".into(),
            ],
            stdin: Some(format!("{}\0", pathspecs.join("\0"))),
            file_paths: file_paths.to_vec(),
            from_stdin,
        }
    } else {
        let mut args = vec!["--".to_owned()];
        args.extend(pathspecs);
        Selection {
            args,
            stdin: None,
            file_paths: file_paths.to_vec(),
            from_stdin,
        }
    }
}

/// `gitPathParents`: each parent folder of a repository path, nearest first.
fn path_parents(file: &str) -> Vec<&str> {
    file.match_indices('/')
        .map(|(index, _)| index)
        .filter(|index| *index > 0)
        .rev()
        .map(|index| &file[..index])
        .collect()
}

/// `splitNullSeparatedPaths`: a truncated output's last, partial record is dropped.
fn split_nul_paths(stdout: &str, truncated: bool) -> Vec<String> {
    let mut parts: Vec<&str> = stdout.split('\0').collect();
    if truncated && parts.last().is_some_and(|last| !last.is_empty()) {
        parts.pop();
    }
    parts
        .into_iter()
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect()
}

/// `indexEntriesByPath`: `ls-files --stage -z` records grouped by path, each NUL-terminated.
fn index_entries_by_path(stdout: &str) -> HashMap<String, String> {
    let mut entries: HashMap<String, String> = HashMap::new();
    for record in stdout.split('\0') {
        let Some(tab) = record.find('\t') else {
            continue;
        };
        let file = record[tab + 1..].to_owned();
        let entry = entries.entry(file).or_default();
        entry.push_str(record);
        entry.push('\0');
    }
    entries
}

fn opts(env: &[(String, String)], stdin: Option<&String>) -> Opts {
    Opts {
        env: env.to_vec(),
        stdin: stdin.cloned(),
        ..Opts::default()
    }
}

async fn run_git(
    operation: &str,
    cwd: &str,
    args: &[&str],
    options: Opts,
) -> Result<Output, GitCommandError> {
    driver::exec(operation, cwd, args, options).await
}

fn strs(args: &[String]) -> Vec<&str> {
    args.iter().map(String::as_str).collect()
}

/// `git add` takes `--pathspec-from-file` from Git 2.25.
async fn supports_pathspec_from_file(cwd: &str) -> bool {
    static VERSION: OnceLock<String> = OnceLock::new();
    if VERSION.get().is_none() {
        let Ok(result) =
            driver::exec("GitVcsDriver.version", cwd, &["version"], Opts::default()).await
        else {
            return false;
        };
        let _ = VERSION.set(result.stdout);
    }
    let version = VERSION.get().map(String::as_str).unwrap_or_default();
    let Some(rest) = version.strip_prefix("git version ") else {
        return false;
    };
    let mut parts = rest.split('.');
    let major: u64 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let minor: u64 = parts
        .next()
        .map(|v| {
            v.chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
        })
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    major > 2 || (major == 2 && minor >= 25)
}

fn realpath_or(cwd: &str) -> PathBuf {
    std::fs::canonicalize(cwd).unwrap_or_else(|_| PathBuf::from(cwd))
}

fn commit_error(cwd: &str, detail: impl Into<String>) -> GitCommandError {
    GitCommandError::new("GitVcsDriver.commit", "git commit", cwd, detail)
}

fn platform_cause(error: &std::io::Error) -> Value {
    json!({"name": "PlatformError", "message": error.to_string()})
}

async fn empty_tree_hash(cwd: &str) -> Result<String, GitCommandError> {
    driver::stdout(
        "GitVcsDriver.review.emptyTree",
        cwd,
        &["hash-object", "-t", "tree", "/dev/null"],
        false,
    )
    .await
    .map(|out| out.trim().to_owned())
}

/// `stageCommitChanges`: stages everything, or the selected paths, into the real index (no
/// `env`) or a scratch one. All-files staging refuses unmerged paths that still hold markers.
async fn stage_commit_changes(
    cwd: &str,
    file_paths: Option<&[String]>,
    env: Option<&Env>,
) -> Result<Option<Selection>, GitCommandError> {
    let no_env = Env::new();
    let env_ref = env.unwrap_or(&no_env);
    let config: Vec<&str> = if env.is_some() {
        SPLIT_INDEX_CONFIG.to_vec()
    } else {
        Vec::new()
    };
    if let Some(file_paths) = file_paths.filter(|paths| !paths.is_empty()) {
        let from_stdin = supports_pathspec_from_file(cwd).await;
        let selection = commit_pathspecs(file_paths, from_stdin);
        if env.is_some() {
            let head = driver::exec(
                "GitVcsDriver.prepareCommitContext.head",
                cwd,
                &["rev-parse", "--verify", "--quiet", "HEAD"],
                Opts::lenient(),
            )
            .await?;
            let mut args = config.clone();
            args.push("read-tree");
            args.push(if head.exit_code == 0 {
                "HEAD"
            } else {
                "--empty"
            });
            run_git(
                "GitVcsDriver.prepareCommitContext.readTree",
                cwd,
                &args,
                opts(env_ref, None),
            )
            .await?;
        } else {
            reject_partial_commit_in_progress(cwd).await?;
            let mut args = vec!["reset", "--quiet"];
            args.extend(strs(&selection.args));
            run_git(
                "GitVcsDriver.commit.reset",
                cwd,
                &args,
                opts(&[], selection.stdin.as_ref()),
            )
            .await?;
        }
        let mut args = config.clone();
        args.extend(["add", "-A"]);
        args.extend(strs(&selection.args));
        run_git(
            "GitVcsDriver.commit.addSelected",
            cwd,
            &args,
            opts(env_ref, selection.stdin.as_ref()),
        )
        .await?;
        return Ok(Some(selection));
    }
    let unmerged = driver::exec(
        "GitVcsDriver.commit.unmergedPaths",
        cwd,
        &[
            "-c",
            "diff.relative=false",
            "diff",
            "--name-only",
            "--diff-filter=U",
            "-z",
        ],
        opts(env_ref, None),
    )
    .await?;
    let unmerged = split_nul_paths(&unmerged.stdout, false);
    if !unmerged.is_empty() {
        check_conflict_markers(cwd, &unmerged, env_ref).await?;
    }
    let mut args = config.clone();
    args.extend(["add", "-A"]);
    run_git(
        "GitVcsDriver.commit.addAll",
        cwd,
        &args,
        opts(env_ref, None),
    )
    .await?;
    Ok(None)
}

/// Like `git commit --only`, a partial commit is refused while a merge, cherry-pick or revert is
/// in progress, before reset can discard its state.
async fn reject_partial_commit_in_progress(cwd: &str) -> Result<(), GitCommandError> {
    const HEADS: [(&str, &str); 4] = [
        ("MERGE_HEAD", "merge"),
        ("CHERRY_PICK_HEAD", "cherry-pick"),
        ("REVERT_HEAD", "revert"),
        ("sequencer", "cherry-pick or revert"),
    ];
    let mut args = vec!["rev-parse"];
    for (head, _) in HEADS {
        args.extend(["--git-path", head]);
    }
    let paths = driver::stdout("GitVcsDriver.commit.mergeHead", cwd, &args, false).await?;
    let paths: Vec<&str> = paths.trim().split('\n').collect();
    let physical = realpath_or(cwd);
    for (index, (head, operation)) in HEADS.iter().enumerate() {
        let path = physical.join(paths.get(index).copied().unwrap_or_default());
        let mut exists = path.exists();
        // Reftable keeps CHERRY_PICK_HEAD and REVERT_HEAD as refs with no file under .git.
        if !exists && matches!(*head, "CHERRY_PICK_HEAD" | "REVERT_HEAD") {
            let resolved = driver::exec(
                "GitVcsDriver.commit.operationRef",
                cwd,
                &[
                    "-c",
                    "core.warnAmbiguousRefs=false",
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "--symbolic-full-name",
                    head,
                ],
                Opts::lenient(),
            )
            .await
            .map_err(|cause| GitCommandError {
                cause: Some(cause.to_wire()),
                ..commit_error(
                    cwd,
                    "Could not check whether a merge, cherry-pick or revert is in progress.",
                )
            })?;
            exists = resolved.stdout.trim() == *head;
        }
        if exists {
            return Err(commit_error(
                cwd,
                format!(
                    "Cannot commit selected files during a {operation}. Commit all files to finish the {operation}."
                ),
            ));
        }
    }
    Ok(())
}

/// `add -A` marks unmerged paths resolved, so it is refused while one still has both a `<` and a
/// `>` conflict marker that `git diff --check` reports.
async fn check_conflict_markers(
    cwd: &str,
    unmerged: &[String],
    env: &Env,
) -> Result<(), GitCommandError> {
    let pathspecs: Vec<String> = unmerged
        .iter()
        .map(|file| format!(":(top,literal){file}"))
        .collect();
    let mut args = vec![
        "-c",
        "diff.relative=false",
        "diff",
        "--check",
        "--no-color",
        "--",
    ];
    args.extend(strs(&pathspecs));
    let check = driver::exec(
        "GitVcsDriver.commit.conflictMarkers",
        cwd,
        &args,
        Opts {
            env: env.clone(),
            allow_non_zero_exit: true,
            max_output_bytes: Some(REVIEW_METADATA_MAX_OUTPUT_BYTES),
            append_truncation_marker: true,
            ..Opts::default()
        },
    )
    .await?;
    let reports: Vec<&str> = check.stdout.split('\n').collect();
    let marker = regex::Regex::new(r"^(\d+): leftover conflict marker$").expect("valid");
    let mut conflicted = Vec::new();
    let mut empty_tree: Option<String> = None;
    for file in unmerged {
        let prefix = format!("{file}:");
        let marker_lines: BTreeSet<usize> = reports
            .iter()
            .filter_map(|line| line.strip_prefix(&prefix))
            .filter_map(|rest| marker.captures(rest))
            .filter_map(|caps| caps[1].parse::<usize>().ok())
            .map(|line| line.saturating_sub(1))
            .collect();
        if marker_lines.is_empty() {
            continue;
        }
        if empty_tree.is_none() {
            empty_tree = Some(empty_tree_hash(cwd).await?);
        }
        let tree = empty_tree.clone().unwrap_or_default();
        let pathspec = format!(":(top,literal){file}");
        let diff = driver::exec(
            "GitVcsDriver.commit.conflictMarkers",
            cwd,
            &[
                "-c",
                "diff.relative=false",
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--text",
                &tree,
                "--",
                &pathspec,
            ],
            Opts {
                env: env.clone(),
                max_output_bytes: Some(usize::MAX / 2),
                ..Opts::default()
            },
        )
        .await
        .map_err(|cause| GitCommandError {
            cause: Some(cause.to_wire()),
            ..commit_error(cwd, format!("Could not check {file} for conflict markers."))
        })?;
        let diff_lines: Vec<&str> = diff.stdout.split('\n').collect();
        let start = diff_lines
            .iter()
            .position(|line| line.starts_with("@@"))
            .map_or(0, |index| index + 1);
        let lines: Vec<&str> = diff_lines[start..]
            .iter()
            .filter_map(|line| line.strip_prefix('+'))
            .collect();
        let reported = |marker: char| {
            lines
                .iter()
                .enumerate()
                .any(|(index, line)| marker_lines.contains(&index) && line.starts_with(marker))
        };
        if reported('<') && reported('>') {
            conflicted.push(file.clone());
        }
    }
    if conflicted.is_empty() {
        return Ok(());
    }
    Err(commit_error(
        cwd,
        format!(
            "Cannot commit with unresolved merge conflicts in {}. Resolve them, then commit.",
            conflicted.join(", ")
        ),
    ))
}

/// Copies an index and keeps its mtime, so Git's racy-clean check still distrusts that second.
fn copy_index_file(from: &Path, to: &Path) -> std::io::Result<()> {
    let mtime = std::fs::metadata(from)?.modified().ok();
    std::fs::copy(from, to)?;
    let seconds = mtime
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_secs());
    let time = std::time::UNIX_EPOCH + Duration::from_secs(seconds);
    let file = std::fs::File::options().write(true).open(to)?;
    file.set_times(
        std::fs::FileTimes::new()
            .set_accessed(time)
            .set_modified(time),
    )
}

fn private_object_env(private: &Path, repository: &Path, count_objects: &str) -> Env {
    let quoted = |entry: &str| {
        if entry.starts_with('"') {
            entry.to_owned()
        } else {
            format!("\"{}\"", entry.replace('\\', "\\\\").replace('"', "\\\""))
        }
    };
    let mut alternates = vec![quoted(&repository.display().to_string())];
    alternates.extend(
        count_objects
            .split('\n')
            .filter_map(|line| line.strip_prefix("alternate: "))
            .map(quoted),
    );
    vec![
        ("GIT_OBJECT_DIRECTORY".into(), private.display().to_string()),
        (
            "GIT_ALTERNATE_OBJECT_DIRECTORIES".into(),
            alternates.join(":"),
        ),
    ]
}

fn prepare_error(cwd: &str, error: &std::io::Error) -> GitCommandError {
    GitCommandError {
        cause: Some(platform_cause(error)),
        ..GitCommandError::new(
            "GitVcsDriver.prepareCommitContext",
            "git",
            cwd,
            "Failed to prepare the temporary commit index.",
        )
    }
}

/// `prepareCommitContext`: what a commit would hold, staged into a scratch index whose new blobs
/// go to a private object folder. `None` when nothing would be committed.
pub async fn prepare_commit_context(
    cwd: &str,
    file_paths: Option<&[String]>,
    include_patch: bool,
) -> Result<Option<(String, String)>, GitCommandError> {
    let paths = driver::stdout(
        "GitVcsDriver.prepareCommitContext.gitPaths",
        cwd,
        &["rev-parse", "--git-path", "index", "--git-path", "objects"],
        false,
    )
    .await?;
    let mut lines = paths.split('\n');
    let index_value = lines.next().unwrap_or_default().trim().to_owned();
    let objects_value = lines.next().unwrap_or_default().trim().to_owned();
    let physical = std::fs::canonicalize(cwd).map_err(|e| prepare_error(cwd, &e))?;
    let index_path = physical.join(&index_value);
    let directory = tempfile::Builder::new()
        .prefix("t3code-commit-index-")
        .tempdir()
        .map_err(|e| prepare_error(cwd, &e))?;
    let temp_index = directory.path().join("index");
    let count_objects = driver::stdout(
        "GitVcsDriver.prepareCommitContext.alternates",
        cwd,
        &["count-objects", "-v"],
        false,
    )
    .await?;
    let temp_objects = directory.path().join("objects");
    std::fs::create_dir(&temp_objects).map_err(|e| prepare_error(cwd, &e))?;
    let mut env: Env = vec![("GIT_INDEX_FILE".into(), temp_index.display().to_string())];
    env.extend(private_object_env(
        &temp_objects,
        &physical.join(&objects_value),
        &count_objects,
    ));
    if index_path.exists() {
        copy_index_file(&index_path, &temp_index).map_err(|e| prepare_error(cwd, &e))?;
        let mut args = SPLIT_INDEX_CONFIG.to_vec();
        args.extend(["update-index", "--no-split-index"]);
        run_git(
            "GitVcsDriver.prepareCommitContext.expandSplitIndex",
            cwd,
            &args,
            opts(&env, None),
        )
        .await?;
    } else {
        let mut args = SPLIT_INDEX_CONFIG.to_vec();
        args.extend(["read-tree", "--empty"]);
        run_git(
            "GitVcsDriver.prepareCommitContext.emptyIndex",
            cwd,
            &args,
            opts(&env, None),
        )
        .await?;
    }
    stage_commit_changes(cwd, file_paths, Some(&env)).await?;
    let summary = driver::exec(
        "GitVcsDriver.prepareCommitContext.stagedSummary",
        cwd,
        &[
            "-c",
            "diff.relative=false",
            "diff",
            "--cached",
            "--name-status",
        ],
        Opts {
            env: env.clone(),
            max_output_bytes: Some(REVIEW_METADATA_MAX_OUTPUT_BYTES),
            ..Opts::default()
        },
    )
    .await?;
    let staged_summary = with_marker(&summary).trim().to_owned();
    if staged_summary.is_empty() {
        // Like git commit, a merge resolved to HEAD's tree still records its merge commit.
        let merge_head = driver::stdout(
            "GitVcsDriver.prepareCommitContext.mergeHead",
            cwd,
            &["rev-parse", "--git-path", "MERGE_HEAD"],
            false,
        )
        .await?;
        if !physical.join(merge_head.trim()).exists() {
            return Ok(None);
        }
    }
    if !include_patch {
        return Ok(Some((staged_summary, String::new())));
    }
    let patch = driver::exec(
        "GitVcsDriver.prepareCommitContext.stagedPatch",
        cwd,
        &[
            "-c",
            "diff.relative=false",
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--cached",
            "--patch",
            "--minimal",
        ],
        Opts {
            env,
            max_output_bytes: Some(PREPARED_COMMIT_PATCH_MAX_OUTPUT_BYTES),
            append_truncation_marker: true,
            ..Opts::default()
        },
    )
    .await?;
    Ok(Some((
        staged_summary,
        super::binary_format::collapse_binary_format_patches(&with_marker(&patch)),
    )))
}

/// `runGitStdoutWithOptions`: a truncated output keeps the marker the process layer added.
fn with_marker(output: &Output) -> String {
    output.stdout.clone()
}

/// `snapshotCommitIndex`: the index as it was before staging, restored when the commit fails.
/// Entries others staged while the pre-commit hook ran are kept.
struct Snapshot {
    cwd: String,
    root: String,
    index_path: PathBuf,
    backup: PathBuf,
    head: String,
    staged: Option<HashMap<String, String>>,
    _directory: tempfile::TempDir,
}

fn snapshot_error(cwd: &str, error: &std::io::Error) -> GitCommandError {
    GitCommandError {
        cause: Some(platform_cause(error)),
        ..GitCommandError::new(
            "GitVcsDriver.commit.snapshotIndex",
            "git commit",
            cwd,
            "Could not save the Git index before staging the commit.",
        )
    }
}

const SNAPSHOT_OPERATION: &str = "GitVcsDriver.commit.snapshotIndex";

async fn read_head(cwd: &str) -> String {
    driver::exec(
        SNAPSHOT_OPERATION,
        cwd,
        &["rev-parse", "--verify", "--quiet", "HEAD"],
        Opts::lenient(),
    )
    .await
    .map(|r| r.stdout.trim().to_owned())
    .unwrap_or_default()
}

async fn list_index_entries(root: &str) -> Result<HashMap<String, String>, GitCommandError> {
    let result = driver::exec(
        SNAPSHOT_OPERATION,
        root,
        &["ls-files", "--stage", "-z"],
        Opts {
            max_output_bytes: Some(usize::MAX / 2),
            ..Opts::default()
        },
    )
    .await?;
    Ok(index_entries_by_path(&result.stdout))
}

impl Snapshot {
    async fn take(cwd: &str) -> Result<Self, GitCommandError> {
        let location = driver::stdout(
            SNAPSHOT_OPERATION,
            cwd,
            &["rev-parse", "--git-path", "index"],
            false,
        )
        .await?;
        let physical = std::fs::canonicalize(cwd).map_err(|e| snapshot_error(cwd, &e))?;
        let link = physical.join(location.strip_suffix('\n').unwrap_or(&location));
        let has_index = link.exists();
        let index_path = if has_index {
            std::fs::canonicalize(&link).map_err(|e| snapshot_error(cwd, &e))?
        } else {
            let parent = link.parent().unwrap_or(Path::new("/"));
            std::fs::canonicalize(parent)
                .map_err(|e| snapshot_error(cwd, &e))?
                .join(link.file_name().unwrap_or_default())
        };
        let directory = tempfile::Builder::new()
            .prefix("t3code-commit-index-")
            .tempdir_in(index_path.parent().unwrap_or(Path::new("/")))
            .map_err(|e| snapshot_error(cwd, &e))?;
        let backup = directory.path().join("index");
        let backup_env: Env = vec![("GIT_INDEX_FILE".into(), backup.display().to_string())];
        if has_index {
            copy_index_file(&index_path, &backup).map_err(|e| snapshot_error(cwd, &e))?;
        } else {
            run_git(
                SNAPSHOT_OPERATION,
                cwd,
                &["read-tree", "--empty"],
                opts(&backup_env, None),
            )
            .await?;
        }
        run_git(
            SNAPSHOT_OPERATION,
            cwd,
            &[
                "-c",
                "core.splitIndex=false",
                "update-index",
                "--no-split-index",
            ],
            opts(&backup_env, None),
        )
        .await?;
        let head = read_head(cwd).await;
        let root = driver::stdout(
            SNAPSHOT_OPERATION,
            cwd,
            &["rev-parse", "--show-toplevel"],
            false,
        )
        .await?;
        Ok(Self {
            cwd: cwd.to_owned(),
            root: root.strip_suffix('\n').unwrap_or(&root).to_owned(),
            index_path,
            backup,
            head,
            staged: None,
            _directory: directory,
        })
    }

    async fn record_staged(&mut self) -> Result<(), GitCommandError> {
        self.staged = Some(list_index_entries(&self.root).await?);
        Ok(())
    }

    /// Puts the saved index back under Git's own lock; failures are only logged.
    async fn restore(&self) {
        let lock = PathBuf::from(format!("{}.lock", self.index_path.display()));
        if std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock)
            .is_err()
        {
            return;
        }
        let outcome = self.restore_locked().await;
        let _ = std::fs::remove_file(&lock);
        if let Err(error) = outcome {
            eprintln!(
                "could not restore the index after a failed commit in {}: {error}",
                self.cwd
            );
        }
    }

    async fn restore_locked(&self) -> Result<(), String> {
        // The index belongs to whatever is checked out now; a stale snapshot would undo a switch.
        if read_head(&self.cwd).await != self.head {
            return Ok(());
        }
        if let Some(staged) = &self.staged {
            let current = list_index_entries(&self.root)
                .await
                .map_err(|e| e.message())?;
            let files: BTreeSet<&String> = staged.keys().chain(current.keys()).collect();
            let mut records = String::new();
            for file in files {
                let entries = current.get(file);
                let staged_entries = staged.get(file);
                if entries == staged_entries {
                    continue;
                }
                // Mode 0 removes the path; any full-length object id is accepted with it.
                let source = entries.or(staged_entries).map(String::as_str).unwrap_or("");
                let object_id = source.split(' ').nth(1).unwrap_or_default();
                records.push_str(&format!("0 {object_id}\t{file}\0"));
                records.push_str(entries.map(String::as_str).unwrap_or(""));
            }
            if !records.is_empty() {
                let env: Env = vec![("GIT_INDEX_FILE".into(), self.backup.display().to_string())];
                run_git(
                    SNAPSHOT_OPERATION,
                    &self.root,
                    &[
                        "-c",
                        "core.splitIndex=false",
                        "update-index",
                        "-z",
                        "--index-info",
                    ],
                    opts(&env, Some(&records)),
                )
                .await
                .map_err(|e| e.message())?;
            }
        }
        std::fs::rename(&self.backup, &self.index_path).map_err(|e| e.to_string())
    }
}

/// Progress from a running commit: output lines and its hooks starting and finishing.
pub enum CommitEvent {
    HookStarted(String),
    HookFinished {
        name: String,
        exit_code: Option<i64>,
        duration_ms: Option<u64>,
    },
    Output {
        stream: &'static str,
        text: String,
    },
}

pub struct CommitOptions<'a> {
    pub timeout_ms: u64,
    pub expected_branch: Option<&'a str>,
    /// `stage`: stage first (all files, or these paths); `unverified` checks a scratch index first.
    pub stage: Option<Stage<'a>>,
    pub progress: Option<&'a mpsc::UnboundedSender<CommitEvent>>,
}

pub struct Stage<'a> {
    pub file_paths: Option<&'a [String]>,
    pub unverified: bool,
}

pub enum CommitOutcome {
    Created {
        commit_sha: String,
        index_sync_failed: bool,
    },
    /// `GitNothingToCommitError`.
    NothingToCommit,
}

async fn require_expected_branch(cwd: &str, expected: Option<&str>) -> Result<(), GitCommandError> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let current = driver::current_branch(cwd).await?;
    if current.as_deref() == Some(expected) {
        return Ok(());
    }
    Err(GitCommandError {
        argument_count: Some(1),
        ..GitCommandError::new(
            "GitVcsDriver.commit",
            "git",
            cwd,
            format!("{expected} is no longer checked out at {cwd}. Nothing was committed."),
        )
    })
}

/// `GitVcsDriver.commit`.
pub async fn commit(
    cwd: &str,
    subject: &str,
    body: &str,
    options: CommitOptions<'_>,
) -> Result<CommitOutcome, GitCommandError> {
    require_expected_branch(cwd, options.expected_branch).await?;
    let mut diff_cached: Vec<&str> = DIFF.to_vec();
    diff_cached.push("--cached");
    if let Some(stage) = &options.stage
        && stage.unverified
    {
        let mut args = diff_cached.clone();
        args.push("--quiet");
        let index_matches_head = driver::exec(
            "GitVcsDriver.commit.indexChanges",
            cwd,
            &args,
            Opts::lenient(),
        )
        .await?
        .exit_code
            == 0;
        // Staging an empty result would overwrite what is already staged, so check a scratch index.
        if !index_matches_head
            && prepare_commit_context(cwd, stage.file_paths, false)
                .await?
                .is_none()
        {
            return Ok(CommitOutcome::NothingToCommit);
        }
    }
    let mut snapshot = match &options.stage {
        Some(_) => Some(Snapshot::take(cwd).await?),
        None => None,
    };
    let staged = stage_and_commit(cwd, subject, body, &options, &mut snapshot, &diff_cached).await;
    let (selection, stdout) = match staged {
        Ok(Some(done)) => done,
        Ok(None) => {
            if let Some(snapshot) = &snapshot {
                snapshot.restore().await;
            }
            return Ok(CommitOutcome::NothingToCommit);
        }
        Err(error) => {
            if let Some(snapshot) = &snapshot {
                snapshot.restore().await;
            }
            return Err(error);
        }
    };
    drop(snapshot);
    // Git prints the commit it created even when a post-commit hook has already moved HEAD.
    let summary = regex::Regex::new(r"(?m)^\[[^\r\n]*? ([0-9a-f]{40}(?:[0-9a-f]{24})?)\](?: |$)")
        .expect("valid");
    let matches: Vec<String> = summary
        .captures_iter(&stdout)
        .map(|caps| caps[1].to_owned())
        .collect();
    let created = selection
        .as_ref()
        .filter(|_| matches.len() == 1)
        .and_then(|_| matches.first().cloned());
    let head_args: Vec<&str> = match &created {
        Some(sha) => vec!["rev-list", "--parents", "-1", sha, "--"],
        None => vec!["rev-parse", "--verify", "HEAD"],
    };
    let head = driver::stdout("GitVcsDriver.commit.revParseHead", cwd, &head_args, false).await?;
    let mut parts = head.trim().split(' ');
    let commit_sha = parts.next().unwrap_or_default().to_owned();
    let parent = parts.next().map(str::to_owned);
    let index_sync_failed = match &selection {
        None => false,
        Some(selection) => {
            match sync_selected_index(cwd, selection, created.as_deref(), &commit_sha, parent).await
            {
                Ok(failed) => failed,
                Err(error) => {
                    eprintln!(
                        "committed, but could not sync the selected paths in the index: {}",
                        error.message()
                    );
                    true
                }
            }
        }
    };
    Ok(CommitOutcome::Created {
        commit_sha,
        index_sync_failed,
    })
}

/// Stages, checks there is something to commit, and commits. `None` is nothing to commit.
async fn stage_and_commit(
    cwd: &str,
    subject: &str,
    body: &str,
    options: &CommitOptions<'_>,
    snapshot: &mut Option<Snapshot>,
    diff_cached: &[&str],
) -> Result<Option<(Option<Selection>, String)>, GitCommandError> {
    let selection = match &options.stage {
        Some(stage) => stage_commit_changes(cwd, stage.file_paths, None).await?,
        None => None,
    };
    if let Some(snapshot) = snapshot.as_mut() {
        snapshot.record_staged().await?;
    }
    let has_staged_changes = match &selection {
        Some(selection) => {
            let mut args = vec![
                "commit",
                "--dry-run",
                "--short",
                "--untracked-files=no",
                "--only",
            ];
            args.extend(strs(&selection.args));
            match driver::exec(
                "GitVcsDriver.commit.stagedChanges",
                cwd,
                &args,
                Opts {
                    stdin: selection.stdin.clone(),
                    append_truncation_marker: true,
                    ..Opts::default()
                },
            )
            .await
            {
                Ok(_) => true,
                Err(error) if error.exit_code == Some(1) => false,
                Err(error) => return Err(error),
            }
        }
        None => {
            let mut args = diff_cached.to_vec();
            args.push("--quiet");
            driver::exec(
                "GitVcsDriver.commit.stagedChanges",
                cwd,
                &args,
                Opts::lenient(),
            )
            .await?
            .exit_code
                != 0
        }
    };
    if !has_staged_changes {
        // Like git commit, a merge resolved to HEAD's tree still records its merge commit.
        let merge_head = driver::stdout(
            "GitVcsDriver.commit.mergeHead",
            cwd,
            &["rev-parse", "--git-path", "MERGE_HEAD"],
            false,
        )
        .await?;
        if !realpath_or(cwd).join(merge_head.trim()).exists() {
            return Ok(None);
        }
    }
    // Staging can take a while, and another client may switch the checkout meanwhile.
    require_expected_branch(cwd, options.expected_branch).await?;
    let mut args: Vec<String> = Vec::new();
    if selection.is_some() {
        args.extend(["-c".into(), "core.abbrev=no".into()]);
    }
    args.extend(["commit".into(), "-m".into(), subject.to_owned()]);
    let trimmed_body = trim_leading_blank_lines(body).trim_end_matches(js_space);
    if !trimmed_body.is_empty() {
        args.extend(["-m".into(), trimmed_body.to_owned()]);
    }
    if let Some(selection) = &selection {
        args.push("--only".into());
        args.extend(selection.args.iter().cloned());
    }
    let stdout = exec_with_progress(
        "GitVcsDriver.commit.commit",
        cwd,
        &args,
        selection.as_ref().and_then(|s| s.stdin.clone()),
        options.timeout_ms,
        options.progress,
    )
    .await?;
    Ok(Some((selection, stdout)))
}

fn js_space(c: char) -> bool {
    (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
}

/// `/^(?:[ \t]*\n)+/`.
fn trim_leading_blank_lines(body: &str) -> &str {
    let mut rest = body;
    while let Some(after) = rest.trim_start_matches([' ', '\t']).strip_prefix('\n') {
        rest = after;
    }
    rest
}

/// `syncSelectedIndex`: after `commit --only`, the real index takes the committed paths back from
/// HEAD. Paths a hook added to the commit are synced too unless the index already differed there.
/// Returns whether a comparison was truncated (`indexSyncFailed`).
async fn sync_selected_index(
    cwd: &str,
    selection: &Selection,
    created: Option<&str>,
    commit_sha: &str,
    parent: Option<String>,
) -> Result<bool, GitCommandError> {
    if created.is_none() {
        reset_index(cwd, selection, None).await?;
        return Ok(false);
    }
    let base = match parent {
        Some(parent) => parent,
        None => empty_tree_hash(cwd).await?,
    };
    let names = [
        "--name-only",
        "--no-renames",
        "--ignore-submodules=none",
        "-z",
    ];
    let output = || Opts {
        max_output_bytes: Some(REVIEW_METADATA_MAX_OUTPUT_BYTES),
        append_truncation_marker: true,
        ..Opts::default()
    };
    let mut args = DIFF.to_vec();
    args.extend(names);
    args.extend([base.as_str(), commit_sha, "--"]);
    let committed =
        driver::exec("GitVcsDriver.commit.committedPaths", cwd, &args, output()).await?;
    let selected: BTreeSet<&str> = selection.file_paths.iter().map(String::as_str).collect();
    let is_selected = |file: &str| {
        selected.contains(file) || path_parents(file).iter().any(|p| selected.contains(p))
    };
    let extra: Vec<String> = split_nul_paths(&strip_marker(&committed), committed.stdout_truncated)
        .into_iter()
        .filter(|file| !is_selected(file))
        .collect();
    if extra.is_empty() {
        reset_index(cwd, selection, None).await?;
        return Ok(committed.stdout_truncated);
    }
    let comparison_truncated = with_locked_index(cwd, |env| {
        let base = base.clone();
        let extra = extra.clone();
        let selection = selection.clone();
        let selected: BTreeSet<String> = selection.file_paths.iter().cloned().collect();
        async move {
            let is_selected = |file: &str| {
                selected.contains(file) || path_parents(file).iter().any(|p| selected.contains(*p))
            };
            let current = driver::stdout(
                "GitVcsDriver.commit.checkHead",
                cwd,
                &["rev-parse", "--verify", "HEAD"],
                false,
            )
            .await?;
            let current = current.trim().to_owned();
            let mut advanced_paths = Vec::new();
            if current != commit_sha {
                let ancestry = driver::exec(
                    "GitVcsDriver.commit.checkAncestry",
                    cwd,
                    &["merge-base", "--is-ancestor", commit_sha, &current],
                    Opts::lenient(),
                )
                .await?;
                if ancestry.exit_code != 0 {
                    reset_index(cwd, &selection, Some(&env)).await?;
                    return Ok(false);
                }
                let mut args = DIFF.to_vec();
                args.extend(names);
                args.extend([commit_sha, current.as_str(), "--"]);
                let advanced =
                    driver::exec("GitVcsDriver.commit.advancedPaths", cwd, &args, output()).await?;
                if advanced.stdout_truncated {
                    reset_index(cwd, &selection, Some(&env)).await?;
                    return Ok(true);
                }
                advanced_paths = split_nul_paths(&advanced.stdout, false);
            }
            let mut args = DIFF.to_vec();
            args.push("--cached");
            args.extend(names);
            args.extend([base.as_str(), "--"]);
            let staged = driver::exec(
                "GitVcsDriver.commit.stagedPaths",
                cwd,
                &args,
                Opts {
                    env: env.clone(),
                    ..output()
                },
            )
            .await?;
            if staged.stdout_truncated {
                reset_index(cwd, &selection, Some(&env)).await?;
                return Ok(true);
            }
            let mut excluded: BTreeSet<String> = split_nul_paths(&staged.stdout, false)
                .into_iter()
                .filter(|file| !is_selected(file))
                .collect();
            excluded.extend(advanced_paths);
            let excluded_directories: BTreeSet<String> = excluded
                .iter()
                .flat_map(|file| {
                    path_parents(file)
                        .into_iter()
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                })
                .collect();
            // A hook can replace a directory with a file, or vice versa.
            let safe: Vec<String> = extra
                .iter()
                .filter(|file| {
                    !excluded.contains(*file)
                        && !excluded_directories.contains(*file)
                        && !path_parents(file).iter().any(|p| excluded.contains(*p))
                })
                .cloned()
                .collect();
            let mut paths = selection.file_paths.clone();
            paths.extend(safe);
            let pathspecs = commit_pathspecs(&paths, selection.from_stdin);
            reset_index(cwd, &pathspecs, Some(&env)).await?;
            Ok(false)
        }
    })
    .await?;
    Ok(committed.stdout_truncated || comparison_truncated)
}

fn strip_marker(output: &Output) -> String {
    output
        .stdout
        .strip_suffix("\n\n[truncated]")
        .unwrap_or(&output.stdout)
        .to_owned()
}

async fn reset_index(
    cwd: &str,
    paths: &Selection,
    env: Option<&Env>,
) -> Result<(), GitCommandError> {
    let mut args: Vec<&str> = Vec::new();
    if env.is_some() {
        // The real index still references its shared base until the scratch one is published.
        args.extend(["-c", "splitIndex.sharedIndexExpire=never"]);
    }
    args.extend(["reset", "--quiet", "HEAD"]);
    args.extend(strs(&paths.args));
    run_git(
        "GitVcsDriver.commit.syncSelectedIndex",
        cwd,
        &args,
        opts(env.map_or(&[][..], Vec::as_slice), paths.stdin.as_ref()),
    )
    .await?;
    Ok(())
}

/// `withLockedCommitIndex`: holds Git's index lock while a scratch copy is updated and installed.
async fn with_locked_index<F, Fut>(cwd: &str, update: F) -> Result<bool, GitCommandError>
where
    F: FnOnce(Env) -> Fut,
    Fut: Future<Output = Result<bool, GitCommandError>>,
{
    let operation = "GitVcsDriver.commit.syncSelectedIndex";
    let location =
        driver::stdout(operation, cwd, &["rev-parse", "--git-path", "index"], false).await?;
    let failed = |error: &std::io::Error| GitCommandError {
        cause: Some(platform_cause(error)),
        ..GitCommandError::new(
            operation,
            "git reset",
            cwd,
            "Could not lock or update the Git index after the partial commit.",
        )
    };
    let physical = std::fs::canonicalize(cwd).map_err(|e| failed(&e))?;
    let index_path =
        std::fs::canonicalize(physical.join(location.strip_suffix('\n').unwrap_or(&location)))
            .map_err(|e| failed(&e))?;
    let lock = PathBuf::from(format!("{}.lock", index_path.display()));
    let directory = tempfile::Builder::new()
        .prefix("t3code-commit-index-")
        .tempdir_in(index_path.parent().unwrap_or(Path::new("/")))
        .map_err(|e| failed(&e))?;
    let copy = directory.path().join("index");
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock)
        .map_err(|e| failed(&e))?;
    let outcome = async {
        copy_index_file(&index_path, &copy).map_err(|e| failed(&e))?;
        let truncated = update(vec![("GIT_INDEX_FILE".into(), copy.display().to_string())]).await?;
        std::fs::rename(&copy, &index_path).map_err(|e| failed(&e))?;
        Ok(truncated)
    }
    .await;
    let _ = std::fs::remove_file(&lock);
    outcome
}

/// Hook starts and exits read from a `GIT_TRACE2_EVENT` file as the command runs.
struct Trace2 {
    path: PathBuf,
    processed: usize,
    remainder: String,
    started: HashMap<String, (String, Instant)>,
}

impl Trace2 {
    fn child_key(record: &Value) -> Option<String> {
        let child = &record["child_id"];
        if child.is_number() || child.is_string() {
            let id = match child {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            return Some(match record["sid"].as_str() {
                Some(sid) => format!("{sid}\n{id}"),
                None => id,
            });
        }
        record["hook_name"]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
    }

    fn handle(&mut self, line: &str, events: &mut Vec<CommitEvent>) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            return;
        };
        if !record.is_object() {
            return;
        }
        let Some(key) = Self::child_key(&record) else {
            return;
        };
        let from_event = record["hook_name"]
            .as_str()
            .map(str::trim)
            .unwrap_or_default();
        let name = if from_event.is_empty() {
            self.started
                .get(&key)
                .map(|(name, _)| name.clone())
                .unwrap_or_default()
        } else {
            from_event.to_owned()
        };
        if name.is_empty() {
            return;
        }
        match record["event"].as_str() {
            Some("child_start") => {
                if record["child_class"] != "hook" {
                    return;
                }
                self.started.insert(key, (name.clone(), Instant::now()));
                events.push(CommitEvent::HookStarted(name));
            }
            Some("child_exit") => {
                if let Some((name, started)) = self.started.remove(&key) {
                    let exit_code = record["code"].as_i64();
                    events.push(CommitEvent::HookFinished {
                        name,
                        exit_code,
                        duration_ms: Some(started.elapsed().as_millis() as u64),
                    });
                }
            }
            _ => {}
        }
    }

    fn read(&mut self, events: &mut Vec<CommitEvent>, flush: bool) {
        let Ok(contents) = std::fs::read_to_string(&self.path) else {
            return;
        };
        if contents.len() > self.processed {
            let appended = &contents[self.processed..];
            self.processed = contents.len();
            let combined = format!("{}{appended}", self.remainder);
            let mut lines: Vec<&str> = combined.split('\n').collect();
            let rest = lines.pop().unwrap_or_default().to_owned();
            for line in lines {
                self.handle(line.strip_suffix('\r').unwrap_or(line), events);
            }
            self.remainder = rest;
        }
        if flush {
            let last = std::mem::take(&mut self.remainder);
            self.handle(&last, events);
        }
    }
}

/// Splits a stream's text at `\r\n`, `\r` or `\n`, keeping an unfinished last line.
fn complete_lines(buffer: &mut String, flush: bool) -> Vec<String> {
    let mut lines = Vec::new();
    while let Some(index) = buffer.find(['\r', '\n']) {
        let line = buffer[..index].to_owned();
        let skip = if buffer[index..].starts_with("\r\n") {
            2
        } else {
            1
        };
        // A lone `\r` at the end may be the first half of `\r\n`.
        if !flush && skip == 1 && buffer[index..].len() == 1 && buffer.ends_with('\r') {
            break;
        }
        buffer.drain(..index + skip);
        if !line.is_empty() {
            lines.push(line);
        }
    }
    if flush && !buffer.is_empty() {
        lines.push(std::mem::take(buffer));
    }
    lines
}

/// `executeGit` for the commit itself: output lines and hook events reach `progress` as they
/// happen; a non-zero exit fails with a classified `GitCommandError`.
async fn exec_with_progress(
    operation: &str,
    cwd: &str,
    args: &[String],
    stdin: Option<String>,
    timeout_ms: u64,
    progress: Option<&mpsc::UnboundedSender<CommitEvent>>,
) -> Result<String, GitCommandError> {
    let context = |detail: &str| GitCommandError {
        argument_count: Some(args.len()),
        ..GitCommandError::new(operation, "git", cwd, detail)
    };
    let trace_file = match progress {
        Some(_) => Some(
            tempfile::Builder::new()
                .prefix(&format!("t3code-git-trace2-{}-", std::process::id()))
                .suffix(".json")
                .tempfile()
                .map_err(|error| GitCommandError {
                    cause: Some(platform_cause(&error)),
                    ..context("Failed to create Git trace monitor.")
                })?,
        ),
        None => None,
    };
    let mut command = tokio::process::Command::new("git");
    command
        .args(args)
        .current_dir(cwd)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut env: Env = Vec::new();
    if let Some(file) = &trace_file {
        env.push(("GIT_TRACE2_EVENT".into(), file.path().display().to_string()));
    }
    super::process::apply_git_env(&mut command, &env, true);
    let mut child = command.spawn().map_err(|error| GitCommandError {
        cause: Some(platform_cause(&error)),
        ..context("Failed to spawn Git process.")
    })?;
    if let (Some(mut pipe), Some(text)) = (child.stdin.take(), stdin) {
        tokio::spawn(async move {
            let _ = pipe.write_all(text.as_bytes()).await;
            let _ = pipe.shutdown().await;
        });
    }
    let mut stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    let mut trace = trace_file.as_ref().map(|file| Trace2 {
        path: file.path().to_path_buf(),
        processed: 0,
        remainder: String::new(),
        started: HashMap::new(),
    });
    let max = REVIEW_METADATA_MAX_OUTPUT_BYTES;
    let work = async {
        let mut out_bytes: Vec<u8> = Vec::new();
        let mut err_bytes: Vec<u8> = Vec::new();
        let mut out_lines = String::new();
        let mut err_lines = String::new();
        let mut out_decoder = Utf8Stream::default();
        let mut err_decoder = Utf8Stream::default();
        let (mut out_done, mut err_done) = (false, false);
        let mut out_buffer = vec![0u8; 16 * 1024];
        let mut err_buffer = vec![0u8; 16 * 1024];
        let emit = |events: Vec<CommitEvent>| {
            if let Some(progress) = progress {
                for event in events {
                    let _ = progress.send(event);
                }
            }
        };
        while !(out_done && err_done) {
            let (stream, read) = tokio::select! {
                read = stdout.read(&mut out_buffer), if !out_done => ("stdout", read),
                read = stderr.read(&mut err_buffer), if !err_done => ("stderr", read),
            };
            let read = read.map_err(|error| GitCommandError {
                cause: Some(platform_cause(&error)),
                ..context("Failed to read Git process output.")
            })?;
            let (bytes, buffer, lines, decoder, done) = if stream == "stdout" {
                (
                    &mut out_bytes,
                    &out_buffer,
                    &mut out_lines,
                    &mut out_decoder,
                    &mut out_done,
                )
            } else {
                (
                    &mut err_bytes,
                    &err_buffer,
                    &mut err_lines,
                    &mut err_decoder,
                    &mut err_done,
                )
            };
            if read == 0 {
                *done = true;
                lines.push_str(&decoder.finish());
                continue;
            }
            if bytes.len() + read > max {
                return Err(GitCommandError {
                    output_length: Some(bytes.len() + read),
                    ..context(&format!(
                        "Git output exceeded {max} bytes and was truncated."
                    ))
                });
            }
            bytes.extend_from_slice(&buffer[..read]);
            lines.push_str(&decoder.push(&buffer[..read]));
            let complete = complete_lines(lines, false);
            if progress.is_some() && !complete.is_empty() {
                let mut events = Vec::new();
                if let Some(trace) = trace.as_mut() {
                    trace.read(&mut events, false);
                }
                events.extend(
                    complete
                        .into_iter()
                        .map(|text| CommitEvent::Output { stream, text }),
                );
                emit(events);
            }
        }
        let status = child.wait().await.map_err(|error| GitCommandError {
            cause: Some(platform_cause(&error)),
            ..context("Failed to read Git process exit code.")
        })?;
        let mut events = Vec::new();
        if let Some(trace) = trace.as_mut() {
            trace.read(&mut events, false);
        }
        for (stream, lines) in [("stdout", &mut out_lines), ("stderr", &mut err_lines)] {
            events.extend(
                complete_lines(lines, true)
                    .into_iter()
                    .map(|text| CommitEvent::Output { stream, text }),
            );
        }
        if let Some(trace) = trace.as_mut() {
            trace.read(&mut events, true);
        }
        emit(events);
        Ok::<_, GitCommandError>((
            status.code(),
            String::from_utf8_lossy(&out_bytes).into_owned(),
            String::from_utf8_lossy(&err_bytes).into_owned(),
        ))
    };
    let (code, stdout, stderr) = tokio::time::timeout(Duration::from_millis(timeout_ms), work)
        .await
        .map_err(|_| context("Git command timed out."))??;
    if code == Some(0) {
        return Ok(stdout);
    }
    let reason = driver::classify_git_failure(&stderr);
    Err(GitCommandError {
        exit_code: code,
        stdout_length: Some(js_len(&stdout)),
        stderr_length: Some(js_len(&stderr)),
        reason,
        ..context(driver::failure_detail(reason))
    })
}

/// A streaming UTF-8 decoder: a character split across reads waits for its next bytes.
#[derive(Default)]
struct Utf8Stream {
    pending: Vec<u8>,
}

impl Utf8Stream {
    fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let valid = match std::str::from_utf8(&self.pending) {
            Ok(_) => self.pending.len(),
            Err(error) if error.error_len().is_none() => error.valid_up_to(),
            Err(_) => self.pending.len(),
        };
        let text = String::from_utf8_lossy(&self.pending[..valid]).into_owned();
        self.pending.drain(..valid);
        text
    }

    fn finish(&mut self) -> String {
        let text = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_lines_like_git_progress() {
        let mut buffer = "a\r\nb\rc\nd".to_owned();
        assert_eq!(complete_lines(&mut buffer, false), vec!["a", "b", "c"]);
        assert_eq!(buffer, "d");
        assert_eq!(complete_lines(&mut buffer, true), vec!["d"]);
    }

    #[test]
    fn parents_run_nearest_first() {
        assert_eq!(path_parents("a/b/c.txt"), vec!["a/b", "a"]);
        assert!(path_parents("c.txt").is_empty());
    }

    #[test]
    fn groups_index_entries_by_path() {
        let entries =
            index_entries_by_path("100644 aa 1\tx\x00100644 bb 2\tx\x00100644 cc 0\ty\x00");
        assert_eq!(entries["x"], "100644 aa 1\tx\x00100644 bb 2\tx\x00");
        assert_eq!(entries["y"], "100644 cc 0\ty\0");
    }
}
