//! Git checkpoint snapshots (`GitVcsDriver.checkpoints` in `apps/server/src/vcs/GitVcsDriver.ts`):
//! a capture stages the folder into a scratch index seeded from the user's, writes its tree and
//! commits it under a hidden ref (`refs/t3/orchestration-v2/checkpoints/...`), with HEAD as the
//! first parent. Restores, diffs and authored-path lists read those refs back.
//!
//! Not ported: the per-scope kept capture index (`checkpointCaptureIndex.ts`), a cache that spares
//! rehashing untracked files between captures; each capture here starts from the user's index,
//! which is the path Node takes whenever that cache is unusable. Objects are written to the shared
//! store directly instead of a private directory that is linked in afterwards.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use serde_json::json;

use super::process::{self, Output, Run, VcsError};

pub const REFS_PREFIX: &str = "refs/t3/orchestration-v2/checkpoints";
pub const DIFF_MAX_OUTPUT_BYTES: usize = 10_000_000;
pub const CAPTURE_OPERATION: &str = "GitVcsDriver.checkpoints.captureCheckpoint";
const WORKSPACE_FILES_MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
const FLAGGED_INDEX_ENTRIES_MAX_BYTES: usize = 1024 * 1024;
const RECOVERY_MAX_CANDIDATES: usize = 64;
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(5);
const HEAD_MOVES_SCAN_LIMIT: usize = 512;
const HEAD_MARK_TRAILER: &str = "T3-Head-Moved-At";
const PATCH_PREFIX_ARGS: [&str; 2] = ["--src-prefix=a/", "--dst-prefix=b/"];

const IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "T3 Code"),
    ("GIT_AUTHOR_EMAIL", "t3code@users.noreply.github.com"),
    ("GIT_COMMITTER_NAME", "T3 Code"),
    ("GIT_COMMITTER_EMAIL", "t3code@users.noreply.github.com"),
];

/// Git defaults can leave empty refs after a crash; flush objects and refs before publication.
const DURABLE_WRITE: [&str; 4] = [
    "-c",
    "core.fsync=objects,reference",
    "-c",
    "core.fsyncMethod=fsync",
];

/// Scratch split-index writes can expire sharedindex files the real index still uses; ignorestat
/// would mark staged entries assume-unchanged.
const INDEX_CONFIG: [&str; 10] = [
    "-c",
    "core.fsmonitor=false",
    "-c",
    "sparse.expectFilesOutsideOfPatterns=false",
    "-c",
    "core.splitIndex=false",
    "-c",
    "splitIndex.sharedIndexExpire=never",
    "-c",
    "core.ignorestat=false",
];

/// A capture's range from the checkpoint before it (`VcsCheckpointRange`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Range {
    pub from: String,
    pub to: String,
    pub from_captured_at: String,
    pub start_head: String,
    pub end_head: String,
    pub unchanged: bool,
}

/// A checkpoint failure: a Git process error, or `VcsUnsupportedOperationError`.
#[derive(Debug, Clone)]
pub enum Error {
    Vcs(VcsError),
    Unsupported(String),
}

impl Error {
    pub fn tag(&self) -> &str {
        match self {
            Self::Vcs(error) => error.tag(),
            Self::Unsupported(_) => "VcsUnsupportedOperationError",
        }
    }

    pub fn is_timeout(&self) -> bool {
        self.tag() == "VcsProcessTimeoutError"
    }

    pub fn detail(&self) -> String {
        match self {
            Self::Vcs(error) => error.detail(),
            Self::Unsupported(detail) => detail.clone(),
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Vcs(error) => f.write_str(&error.message),
            Self::Unsupported(detail) => write!(f, "VcsUnsupportedOperationError: {detail}"),
        }
    }
}

impl From<VcsError> for Error {
    fn from(error: VcsError) -> Self {
        Self::Vcs(error)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// `VcsProcessExitError` raised by the driver itself (not by a process exit).
fn exit_error(operation: &str, command: &str, cwd: &str, exit_code: i32, detail: &str) -> Error {
    Error::Vcs(VcsError {
        fields: json!({
            "_tag": "VcsProcessExitError",
            "operation": operation,
            "command": command,
            "cwd": cwd,
            "exitCode": exit_code,
            "detail": detail,
        }),
        message: format!(
            "VCS process failed in {operation}: {command} ({cwd}) exited with {exit_code} - {detail}"
        ),
    })
}

/// One `GitVcsDriver.execute` call.
#[derive(Default)]
struct Git {
    args: Vec<String>,
    env: Vec<(String, String)>,
    stdin: Option<String>,
    allow: bool,
    max: Option<usize>,
    truncate: bool,
    timeout_ms: Option<u64>,
}

impl Git {
    fn new<S: AsRef<str>>(args: impl IntoIterator<Item = S>) -> Self {
        Self {
            args: args.into_iter().map(|a| a.as_ref().to_owned()).collect(),
            ..Self::default()
        }
    }
    fn env<K: AsRef<str>, V: AsRef<str>>(mut self, env: impl IntoIterator<Item = (K, V)>) -> Self {
        self.env.extend(
            env.into_iter()
                .map(|(k, v)| (k.as_ref().to_owned(), v.as_ref().to_owned())),
        );
        self
    }
    fn stdin(mut self, stdin: String) -> Self {
        self.stdin = Some(stdin);
        self
    }
    fn allow(mut self) -> Self {
        self.allow = true;
        self
    }
    fn max(mut self, bytes: usize) -> Self {
        self.max = Some(bytes);
        self
    }
    /// `outputMode: "truncate"`: output past the cap is dropped without failing.
    fn truncate(mut self) -> Self {
        self.truncate = true;
        self
    }
    fn timeout(mut self, ms: u64) -> Self {
        self.timeout_ms = Some(ms);
        self
    }

    async fn run(self, operation: &str, cwd: &str) -> Result<Output> {
        let retries = if operation == CAPTURE_OPERATION { 2 } else { 0 };
        let mut attempt = 0;
        loop {
            let input = Run {
                unset_env: &[],
                operation,
                command: "git",
                args: self.args.clone(),
                cwd,
                stdin: self.stdin.clone(),
                env: self.env.clone(),
                allow_non_zero_exit: self.allow,
                timeout_ms: self.timeout_ms,
                max_output_bytes: self.max,
                append_truncation_marker: false,
                not_found_detail: None,
                // `gitCommand` goes through `VcsProcess`, which asks Git for English.
                host_language: false,
                stop_at_limit: false,
                lines: None,
                stdout_lines: None,
                classify: None,
            };
            match process::run(input).await {
                Ok(output) => {
                    // `outputMode: "error"` (the default) fails output past the cap.
                    if !self.truncate && output.stdout_truncated {
                        return Err(exit_error(
                            operation,
                            "git",
                            cwd,
                            output.exit_code,
                            &format!(
                                "Git output exceeded {} bytes and was truncated.",
                                self.max.unwrap_or(1_000_000)
                            ),
                        ));
                    }
                    return Ok(output);
                }
                Err(error)
                    if attempt < retries
                        && error.tag() == "VcsProcessExitError"
                        && error.fields["retryable"] == true =>
                {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(75)).await;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
}

fn args_with<'a>(prefix: &[&'a str], rest: &[&'a str]) -> Vec<&'a str> {
    prefix.iter().chain(rest).copied().collect()
}

/// A NUL-separated path list, without the empty last record.
fn split_nul(stdout: &str) -> Vec<String> {
    stdout
        .split('\0')
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect()
}

fn has_stderr_line(stderr: &str, prefixes: &[&str]) -> bool {
    stderr
        .lines()
        .any(|line| prefixes.iter().any(|prefix| line.starts_with(prefix)))
}

/// Git's boolean rules (`gitBool`): a valueless key is true, an empty value false, and an
/// integer true unless zero.
pub fn git_bool(value: Option<&str>) -> bool {
    let Some(value) = value else { return true };
    let lower = value.to_ascii_lowercase();
    if matches!(lower.as_str(), "true" | "yes" | "on") {
        return true;
    }
    static INTEGER: OnceLock<regex::Regex> = OnceLock::new();
    let pattern = INTEGER.get_or_init(|| {
        regex::Regex::new(r"(?i)^\s*[+-]?(?:0x([\da-f]+)|([1-9]\d*|0[0-7]*))[kmg]?$")
            .expect("valid")
    });
    pattern.captures(value).is_some_and(|captures| {
        let digits = captures
            .get(1)
            .or_else(|| captures.get(2))
            .map_or("", |m| m.as_str());
        digits.chars().any(|c| c.is_ascii_hexdigit() && c != '0')
    })
}

/// `lastConfigValue`: the value Git uses for `key` in `git config --null --get-regexp` output.
/// `Some(None)` marks a key written without a value.
pub fn last_config_value<'a>(stdout: &'a str, key: &str) -> Option<Option<&'a str>> {
    let mut value = None;
    for record in stdout.split('\0') {
        let (name, rest) = match record.find('\n') {
            Some(index) => (&record[..index], Some(&record[index + 1..])),
            None => (record, None),
        };
        if name == key {
            value = Some(rest);
        }
    }
    value
}

fn config_enabled(stdout: &str, key: &str) -> bool {
    last_config_value(stdout, key).is_some_and(git_bool)
}

/// `quoteGitPatchPath` is unneeded here; exclusions are literal pathspecs.
fn excluded_pathspecs(exclude: &[String]) -> Vec<String> {
    exclude
        .iter()
        .map(|path| format!(":(exclude,literal){path}"))
        .collect()
}

/// `HEAD_MARK_TRAILER_PATTERN`.
fn head_mark_trailer(message: &str) -> Option<(String, String)> {
    static PATTERN: OnceLock<regex::Regex> = OnceLock::new();
    let pattern = PATTERN.get_or_init(|| {
        regex::Regex::new(&format!(r"(?m)^{HEAD_MARK_TRAILER}: (\d+) (\d+)$")).expect("valid")
    });
    pattern
        .captures(message)
        .map(|c| (c[1].to_owned(), c[2].to_owned()))
}

// ---------------------------------------------------------------------------------------------
// Repository probes

/// Whether `cwd` is inside a Git work tree (`CheckpointStore.isGitRepository`). Only Git's own
/// "not a repository" answer, or a missing folder, reads as no; anything else fails.
pub async fn is_git_repository(cwd: &str) -> Result<bool> {
    let output = Git::new([
        "rev-parse",
        "--is-inside-work-tree",
        "--show-toplevel",
        "--git-common-dir",
    ])
    .env([("LC_ALL", "C")])
    .allow()
    .timeout(5_000)
    .max(16_384)
    .run("GitVcsDriver.detectRepository", cwd)
    .await;
    let output = match output {
        Ok(output) => output,
        // A missing executable reads as no repository.
        Err(Error::Vcs(error)) if error.tag() == "VcsProcessSpawnError" => {
            if !Path::new(cwd).exists() {
                return Ok(false);
            }
            return Err(Error::Vcs(error));
        }
        Err(error) => return Err(error),
    };
    if output.exit_code == 0 {
        return Ok(output.stdout.lines().next().map(str::trim) == Some("true"));
    }
    if output.stdout.starts_with("false")
        || has_stderr_line(
            &output.stderr,
            &[
                "fatal: not a git repository",
                "fatal: cannot use bare repository",
            ],
        )
        || !Path::new(cwd).exists()
    {
        return Ok(false);
    }
    Err(exit_error(
        "GitVcsDriver.detectRepository",
        "git rev-parse",
        cwd,
        output.exit_code,
        non_empty(output.stderr.trim(), "git rev-parse failed"),
    ))
}

fn non_empty<'a>(text: &'a str, fallback: &'a str) -> &'a str {
    if text.is_empty() { fallback } else { text }
}

async fn resolve_head_commit(cwd: &str) -> Result<Option<String>> {
    let output = Git::new(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
        .allow()
        .run("GitVcsDriver.checkpoints.resolveHeadCommit", cwd)
        .await?;
    let commit = output.stdout.trim();
    Ok((output.exit_code == 0 && !commit.is_empty()).then(|| commit.to_owned()))
}

async fn has_head_commit(cwd: &str, env: &[(String, String)]) -> Result<bool> {
    let output = Git::new(["rev-parse", "--verify", "HEAD"])
        .env(env.iter().cloned())
        .allow()
        .run("GitVcsDriver.checkpoints.hasHeadCommit", cwd)
        .await?;
    Ok(output.exit_code == 0)
}

/// The commit a checkpoint ref names, or none when the ref is absent.
pub async fn resolve_checkpoint_commit(cwd: &str, checkpoint_ref: &str) -> Result<Option<String>> {
    let operation = "GitVcsDriver.checkpoints.resolveCheckpointCommit";
    let output = Git::new([
        "rev-parse",
        "--verify",
        "--quiet",
        &format!("{checkpoint_ref}^{{commit}}"),
    ])
    .env([("LC_ALL", "C")])
    .allow()
    .run(operation, cwd)
    .await?;
    // --quiet reports an absent ref as exit 1 with no error; an unreadable object also exits 1
    // but reports an error line.
    if output.exit_code == 1 && !has_stderr_line(&output.stderr, &["error:", "fatal:"]) {
        return Ok(None);
    }
    if output.exit_code != 0 {
        return Err(exit_error(
            operation,
            "git rev-parse",
            cwd,
            output.exit_code,
            non_empty(output.stderr.trim(), "git rev-parse failed"),
        ));
    }
    let commit = output.stdout.trim();
    Ok((!commit.is_empty()).then(|| commit.to_owned()))
}

pub async fn has_checkpoint_ref(cwd: &str, checkpoint_ref: &str) -> Result<bool> {
    Ok(resolve_checkpoint_commit(cwd, checkpoint_ref)
        .await?
        .is_some())
}

async fn resolve_git_common_dir(cwd: &str) -> Result<String> {
    let output = Git::new(["rev-parse", "--git-common-dir"])
        .run("GitVcsDriver.checkpoints.resolveGitCommonDir", cwd)
        .await?;
    let dir = output.stdout.strip_suffix('\n').unwrap_or(&output.stdout);
    if Path::new(dir).is_absolute() {
        return Ok(dir.to_owned());
    }
    let physical = std::fs::canonicalize(cwd).unwrap_or_else(|_| PathBuf::from(cwd));
    Ok(normalize(&physical.join(dir)))
}

/// `path.resolve` for an absolute path: `.` and `..` folded without touching the disk.
fn normalize(path: &Path) -> String {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out.to_string_lossy().into_owned()
}

struct CaptureRepository {
    git_common_dir: String,
    index_path: Option<String>,
    prefix: String,
    head_exists: bool,
    head: Option<String>,
}

async fn resolve_capture_repository(cwd: &str) -> Result<CaptureRepository> {
    let output = Git::new([
        "rev-parse",
        "--path-format=absolute",
        "--git-common-dir",
        "--git-path",
        "index",
        "--show-toplevel",
        "--show-prefix",
        "--verify",
        "--quiet",
        "HEAD",
    ])
    .allow()
    .run(CAPTURE_OPERATION, cwd)
    .await?;
    let head_exists = output.exit_code == 0;
    let head_checked = head_exists || output.exit_code == 1;
    let lines: Vec<&str> = output.stdout.split('\n').collect();
    if head_checked && lines.len() == if head_exists { 6 } else { 5 } && lines.last() == Some(&"") {
        return Ok(CaptureRepository {
            git_common_dir: lines[0].to_owned(),
            index_path: Some(lines[1].to_owned()),

            prefix: lines[3].to_owned(),
            head_exists,
            head: head_exists.then(|| lines[4].to_owned()),
        });
    }
    // A path containing a newline spans lines: read the paths separately.
    let git_common_dir = resolve_git_common_dir(cwd).await?;
    let prefix = Git::new(["rev-parse", "--show-prefix"])
        .run(CAPTURE_OPERATION, cwd)
        .await?
        .stdout;
    Ok(CaptureRepository {
        git_common_dir,
        index_path: None,

        prefix: prefix.strip_suffix('\n').unwrap_or(&prefix).to_owned(),
        head_exists: if head_checked {
            head_exists
        } else {
            has_head_commit(cwd, &[]).await?
        },
        head: None,
    })
}

/// Submodules checked out below `cwd`, as absolute paths (`$displaypath` is relative to cwd, so
/// `../` marks one outside a nested workspace).
async fn list_submodules(cwd: &str) -> Result<Vec<String>> {
    let output = Git::new([
        "submodule",
        "foreach",
        "--quiet",
        r#"printf "%s\0" "$displaypath""#,
    ])
    .run("GitVcsDriver.checkpoints.listSubmodules", cwd)
    .await?;
    Ok(split_nul(&output.stdout)
        .into_iter()
        .filter(|entry| !entry.starts_with("../"))
        .map(|entry| normalize(&Path::new(cwd).join(entry)))
        .collect())
}

/// `filterIgnoredPaths`: the paths Git does not ignore.
async fn filter_ignored_paths(cwd: &str, paths: &[String]) -> Result<Vec<String>> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let stdin: String = paths.iter().map(|p| format!("./{p}\0")).collect();
    let output = Git::new([
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.untrackedCache=false",
        "check-ignore",
        "--no-index",
        "-z",
        "--stdin",
    ])
    .stdin(stdin)
    .allow()
    .timeout(20_000)
    .max(WORKSPACE_FILES_MAX_OUTPUT_BYTES)
    .truncate()
    .run("GitVcsDriver.filterIgnoredPaths", cwd)
    .await?;
    if output.exit_code != 0 && output.exit_code != 1 {
        return Err(exit_error(
            "GitVcsDriver.filterIgnoredPaths",
            "git check-ignore",
            cwd,
            output.exit_code,
            non_empty(output.stderr.trim(), "git check-ignore failed"),
        ));
    }
    let ignored: HashSet<String> = split_nul(&output.stdout)
        .into_iter()
        .map(|p| p.get(2..).unwrap_or_default().to_owned())
        .collect();
    Ok(paths
        .iter()
        .filter(|p| !ignored.contains(*p))
        .cloned()
        .collect())
}

/// The working-tree root is never ignored; a subfolder is probed by its name from its parent.
async fn is_workspace_ignored(cwd: &str, prefix: &str) -> Result<bool> {
    if prefix.is_empty() {
        return Ok(false);
    }
    let name = prefix
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default();
    Ok(filter_ignored_paths(cwd, &[format!("../{name}")])
        .await?
        .is_empty())
}

struct HeadMove {
    to: String,
    at: String,
    reason: String,
}

/// Newest first: the commit each HEAD move landed on, when, and Git's reason for it.
async fn read_head_moves(cwd: &str) -> Vec<HeadMove> {
    static LINE: OnceLock<regex::Regex> = OnceLock::new();
    let line = LINE
        .get_or_init(|| regex::Regex::new(r"^([0-9a-f]+) HEAD@\{(\d+)\} (.*)$").expect("valid"));
    let limit = HEAD_MOVES_SCAN_LIMIT.to_string();
    let Ok(output) = Git::new([
        "-c",
        "log.showSignature=false",
        "log",
        "--walk-reflogs",
        "-n",
        &limit,
        "--date=unix",
        "--format=%H %gd %gs",
        "HEAD",
        "--",
    ])
    .allow()
    .run(CAPTURE_OPERATION, cwd)
    .await
    else {
        return Vec::new();
    };
    if output.exit_code != 0 {
        return Vec::new();
    }
    output
        .stdout
        .split('\n')
        .filter_map(|text| {
            line.captures(text).map(|c| HeadMove {
                to: c[1].to_owned(),
                at: c[2].to_owned(),
                reason: c[3].to_owned(),
            })
        })
        .collect()
}

fn head_mark(moves: &[HeadMove], head: &str) -> Option<String> {
    let last = moves.first()?;
    (last.to == head).then(|| {
        format!(
            "{} {}",
            last.at,
            moves.iter().filter(|m| m.at == last.at).count()
        )
    })
}

// ---------------------------------------------------------------------------------------------
// Capture

/// Inputs of `captureCheckpoint`.
#[derive(Debug, Clone, Default)]
pub struct CaptureInput {
    pub cwd: String,
    pub checkpoint_ref: String,
    /// The checkpoint this one follows, so a turn that switched branches starts where it landed.
    pub previous_ref: Option<String>,
    /// Folders below `cwd` (relative, `/`-separated) that have their own checkpoints.
    pub exclude_paths: Vec<String>,
}

fn set_mtime(path: &str, seconds: i64) -> std::io::Result<()> {
    let at = SystemTime::UNIX_EPOCH + Duration::from_secs(u64::try_from(seconds).unwrap_or(0));
    std::fs::File::options()
        .write(true)
        .open(path)?
        .set_times(std::fs::FileTimes::new().set_modified(at).set_accessed(at))
}

fn mtime_ms(path: &str) -> Option<f64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(
        modified
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()?
            .as_secs_f64()
            * 1000.0,
    )
}

/// The flagged (assume-unchanged or skip-worktree) entries of the scratch index, as index-info
/// records; sparse skip-worktree entries are returned apart. `None` to rebuild the index.
async fn flagged_index_entries(
    cwd: &str,
    env: &[(String, String)],
    sparse: bool,
) -> Result<Option<(Vec<String>, Vec<String>)>> {
    let args = args_with(
        &INDEX_CONFIG,
        &["ls-files", "--full-name", "--sparse", "--stage", "-v", "-z"],
    );
    let output = Git::new(args)
        .env(env.iter().cloned())
        .max(512 * 1024 * 1024)
        .truncate()
        .run(CAPTURE_OPERATION, cwd)
        .await?;
    let mut flagged = Vec::new();
    let mut skipped = Vec::new();
    let mut flagged_bytes = 0usize;
    for record in output.stdout.split('\0') {
        let Some(&tag) = record.as_bytes().first() else {
            continue;
        };
        let collect = if tag == b'S' && sparse {
            Some(false)
        } else if tag.is_ascii_lowercase() || tag == b'S' {
            Some(true)
        } else {
            None
        };
        if tag == b's' && sparse {
            return Ok(None);
        }
        let Some(is_flagged) = collect else { continue };
        if is_flagged {
            flagged_bytes += record.len();
            if flagged_bytes > FLAGGED_INDEX_ENTRIES_MAX_BYTES {
                return Ok(None);
            }
        }
        if !is_flagged && record.ends_with('/') {
            continue;
        }
        let entry = record.get(2..).unwrap_or_default().to_owned();
        if entry.contains('\u{FFFD}') {
            return Ok(None);
        }
        if is_flagged {
            flagged.push(entry);
        } else {
            skipped.push(entry);
        }
    }
    Ok(Some((flagged, skipped)))
}

/// Seeds the scratch index from the user's, keeping its stat data so unchanged files are not
/// rehashed. False when the index has to be rebuilt from HEAD instead.
async fn reuse_user_index(
    cwd: &str,
    repository: &CaptureRepository,
    temp_index: &str,
    env: &[(String, String)],
    sparse: bool,
) -> bool {
    let attempt = async {
        let user_index = match &repository.index_path {
            Some(path) => path.clone(),
            None => Git::new(["rev-parse", "--path-format=absolute", "--git-path", "index"])
                .run(CAPTURE_OPERATION, cwd)
                .await?
                .stdout
                .trim()
                .to_owned(),
        };
        let Some(mtime) = mtime_ms(&user_index) else {
            return Ok(false);
        };
        // Below the source timestamp even when it rounds up, preserving Git's racy check.
        #[allow(clippy::cast_possible_truncation)]
        let index_time = ((mtime - 1.0) / 1000.0).floor() as i64;
        if index_time <= 0 {
            return Ok(false);
        }
        std::fs::copy(&user_index, temp_index).map_err(|e| io_error(cwd, &e))?;
        Git::new(args_with(&INDEX_CONFIG, &["read-tree", "--reset", "HEAD"]))
            .env(env.iter().cloned())
            .run(CAPTURE_OPERATION, cwd)
            .await?;
        set_mtime(temp_index, index_time).map_err(|e| io_error(cwd, &e))?;
        let Some((mut flagged, skipped)) = flagged_index_entries(cwd, env, sparse).await? else {
            return Ok(false);
        };
        if !skipped.is_empty() {
            let paths: Vec<&str> = skipped
                .iter()
                .map(|entry| entry.split_once('\t').map_or("", |(_, p)| p))
                .collect();
            let stdin = format!("{}\0", paths.join("\0"));
            let rules = Git::new(args_with(
                &INDEX_CONFIG,
                &["sparse-checkout", "check-rules", "-z"],
            ))
            .env(env.iter().cloned())
            .max(stdin.len())
            .stdin(stdin)
            .run(CAPTURE_OPERATION, cwd)
            .await?;
            let selected: HashSet<&str> = rules.stdout.split('\0').collect();
            for (index, entry) in skipped.iter().enumerate() {
                if selected.contains(paths[index]) {
                    flagged.push(entry.clone());
                }
            }
        }
        if !flagged.is_empty() {
            // Flagged gitlinks keep the fresh-index behaviour rather than a guessed one.
            if flagged.iter().any(|entry| entry.starts_with("160000 ")) {
                return Ok(false);
            }
            Git::new(args_with(
                &INDEX_CONFIG,
                &["update-index", "-z", "--index-info"],
            ))
            .env(env.iter().cloned())
            .stdin(format!("{}\0", flagged.join("\0")))
            .run(CAPTURE_OPERATION, cwd)
            .await?;
            set_mtime(temp_index, index_time).map_err(|e| io_error(cwd, &e))?;
        }
        Ok::<bool, Error>(true)
    };
    attempt.await.unwrap_or(false)
}

fn io_error(cwd: &str, error: &std::io::Error) -> Error {
    Error::Vcs(VcsError {
        fields: json!({
            "_tag": "VcsCheckpointStorageError",
            "operation": CAPTURE_OPERATION,
            "cwd": cwd,
            "cause": {"name": "Error", "message": error.to_string()},
        }),
        message: format!("Checkpoint storage failed in {cwd}: {error}"),
    })
}

struct Previous {
    commit: String,
    tree: String,
    captured_at: String,
    head: String,
    message: String,
}

async fn read_previous(cwd: &str, previous_ref: &str) -> Option<Previous> {
    let output = Git::new([
        "-c",
        "log.showSignature=false",
        "log",
        "--no-walk",
        "--format=%H %T %ct %P%n%B",
        &format!("{previous_ref}^{{commit}}"),
    ])
    .allow()
    .run(CAPTURE_OPERATION, cwd)
    .await
    .ok()?;
    if output.exit_code != 0 {
        return None;
    }
    let first = output.stdout.split('\n').next().unwrap_or_default();
    let mut fields = first.split(' ');
    let commit = fields.next().unwrap_or_default().to_owned();
    let tree = fields.next().unwrap_or_default().to_owned();
    let captured_at = fields.next().unwrap_or_default().to_owned();
    let head = fields.next().unwrap_or_default().to_owned();
    (!commit.is_empty() && !tree.is_empty()).then_some(Previous {
        commit,
        tree,
        captured_at,
        head,
        message: output.stdout,
    })
}

struct TurnStart {
    commit: String,
    tree: String,
    landed_on: String,
}

/// Switching branches rewrites files the turn never wrote; only HEAD's reflog tells a switch from
/// a reset. Replays the switches since the previous checkpoint onto its tree, committed as the
/// turn's start.
async fn branch_switch_turn_start(
    cwd: &str,
    checkpoint_ref: &str,
    previous: &Previous,
    moves: &[HeadMove],
    env: &[(String, String)],
) -> Result<Option<TurnStart>> {
    let Some((marked_at, marked_count)) = head_mark_trailer(&previous.message) else {
        return Ok(None);
    };
    let oldest_marked = moves.iter().rposition(|m| m.at == marked_at);
    // -1 when the scan ended inside the marked second, so the count cannot be placed.
    let since: i64 = match oldest_marked {
        Some(index) if index == HEAD_MOVES_SCAN_LIMIT - 1 => -1,
        Some(index) => index as i64 - marked_count.parse::<i64>().unwrap_or(0) + 1,
        None => -1 - marked_count.parse::<i64>().unwrap_or(0) + 1,
    };
    let Some(since) = usize::try_from(since).ok() else {
        return Ok(None);
    };
    if moves.get(since).map(|m| m.to.as_str()) != Some(previous.head.as_str()) {
        return Ok(None);
    }
    let mut switches: Vec<(String, String)> = moves[..since]
        .iter()
        .enumerate()
        .filter(|(index, m)| {
            m.reason.starts_with("checkout: moving from ") && moves[index + 1].to != m.to
        })
        .map(|(index, m)| (moves[index + 1].to.clone(), m.to.clone()))
        .collect();
    switches.reverse();
    let Some(landed_on) = switches.last().map(|(_, to)| to.clone()) else {
        return Ok(None);
    };
    Git::new(args_with(
        &INDEX_CONFIG,
        &["-c", "index.sparse=false", "read-tree", &previous.tree],
    ))
    .env(env.iter().cloned())
    .run(CAPTURE_OPERATION, cwd)
    .await?;
    static ENTRY: OnceLock<regex::Regex> = OnceLock::new();
    let entry = ENTRY.get_or_init(|| {
        regex::Regex::new(r"^:[0-7]{6} ([0-7]{6}) [0-9a-f]+ ([0-9a-f]+) [A-Z]\t").expect("valid")
    });
    static GITLINK: OnceLock<regex::Regex> = OnceLock::new();
    let gitlink = GITLINK
        .get_or_init(|| regex::Regex::new(r"^:(?:160000 |[0-7]{6} 160000 )").expect("valid"));
    for (from, to) in &switches {
        let changes = Git::new([
            "-c",
            "core.quotePath=true",
            "diff-tree",
            "-r",
            "--no-renames",
            from,
            to,
        ])
        .max(DIFF_MAX_OUTPUT_BYTES)
        .run(CAPTURE_OPERATION, cwd)
        .await?;
        let entries: Vec<String> = changes
            .stdout
            .split('\n')
            .filter(|line| !line.is_empty() && !gitlink.is_match(line))
            .map(|line| entry.replace(line, "$1 $2\t").into_owned())
            .collect();
        if entries.is_empty() {
            continue;
        }
        Git::new(args_with(
            &INDEX_CONFIG,
            &["-c", "index.sparse=false", "update-index", "--index-info"],
        ))
        .env(env.iter().cloned())
        .stdin(format!("{}\n", entries.join("\n")))
        .run(CAPTURE_OPERATION, cwd)
        .await?;
    }
    let mut write_args: Vec<&str> = INDEX_CONFIG.to_vec();
    write_args.extend(DURABLE_WRITE);
    write_args.push("write-tree");
    let start_tree = Git::new(write_args)
        .env(env.iter().cloned())
        .run(CAPTURE_OPERATION, cwd)
        .await?
        .stdout
        .trim()
        .to_owned();
    if start_tree.is_empty() || start_tree == previous.tree {
        return Ok(None);
    }
    let message = format!("t3 checkpoint turn start ref={checkpoint_ref}");
    let mut commit_args: Vec<&str> = DURABLE_WRITE.to_vec();
    commit_args.extend([
        "commit-tree",
        &start_tree,
        "-p",
        &landed_on,
        "-p",
        &previous.commit,
        "-m",
        &message,
    ]);
    let committer_date = format!("{} +0000", previous.captured_at);
    let start = Git::new(commit_args)
        .env(env.iter().cloned())
        .env([("GIT_COMMITTER_DATE", committer_date.as_str())])
        .run(CAPTURE_OPERATION, cwd)
        .await?
        .stdout
        .trim()
        .to_owned();
    Ok((!start.is_empty()).then_some(TurnStart {
        commit: start,
        tree: start_tree,
        landed_on,
    }))
}

/// Stages the folder (`git add -A`), retrying past uncommitted embedded repositories.
async fn stage_files(
    cwd: &str,
    env: &[(String, String)],
    exclusions: &[String],
    sparse: bool,
    workspace_ignored: bool,
) -> Result<()> {
    let stage = |extra: Vec<String>, ignore_errors: bool| {
        let mut args: Vec<String> = INDEX_CONFIG.iter().map(|a| (*a).to_owned()).collect();
        args.extend(DURABLE_WRITE.iter().map(|a| (*a).to_owned()));
        args.extend([
            "-c".to_owned(),
            "core.safecrlf=false".to_owned(),
            "add".to_owned(),
        ]);
        if ignore_errors {
            args.push("--ignore-errors".into());
        }
        if sparse {
            args.push("--sparse".into());
        }
        args.push(if workspace_ignored { "-u" } else { "-A" }.into());
        args.push("--".into());
        args.push(".".into());
        args.extend(exclusions.iter().cloned());
        args.extend(extra);
        async move {
            match Git::new(args)
                .env(env.iter().cloned())
                .run(CAPTURE_OPERATION, cwd)
                .await
            {
                // With --ignore-errors, exit 1 only reports the files it skipped.
                Err(Error::Vcs(error))
                    if ignore_errors
                        && error.tag() == "VcsProcessExitError"
                        && error.fields["exitCode"] == 1 =>
                {
                    Ok(())
                }
                other => other.map(|_| ()),
            }
        }
    };
    let Err(error) = stage(Vec::new(), false).await else {
        return Ok(());
    };
    if error.tag() != "VcsProcessExitError" {
        return Err(error);
    }
    // Git cannot stage uncommitted embedded repositories; look for them only once staging fails.
    let recover = async {
        let untracked = Git::new([
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            ".",
        ])
        .env(env.iter().cloned())
        .max(WORKSPACE_FILES_MAX_OUTPUT_BYTES)
        .truncate()
        .run(CAPTURE_OPERATION, cwd)
        .await?;
        if untracked.stdout_truncated {
            return Err(error.clone());
        }
        let candidates: Vec<String> = split_nul(&untracked.stdout)
            .into_iter()
            .filter(|entry| entry.ends_with('/'))
            .collect();
        if candidates.len() > RECOVERY_MAX_CANDIDATES {
            return Err(error.clone());
        }
        let mut exclusions = Vec::new();
        for entry in candidates {
            let nested = Path::new(cwd).join(&entry);
            if nested.join(".git").exists()
                && !has_head_commit(&nested.to_string_lossy(), &[]).await?
            {
                exclusions.push(format!(":(exclude,literal){entry}"));
            }
        }
        stage(exclusions, true).await
    };
    match tokio::time::timeout(RECOVERY_TIMEOUT, recover).await {
        Ok(result) => result,
        Err(_) => Err(error),
    }
}

/// Snapshots `input.cwd` under `input.checkpoint_ref`. The range from `previous_ref`, or none
/// when there is none to compare with.
pub async fn capture_checkpoint(input: &CaptureInput) -> Result<Option<Range>> {
    let range = capture_root(input).await?;
    let top_level_has_modules = match resolve_top_level(&input.cwd).await {
        Some(top) => Path::new(&top).join(".gitmodules").exists(),
        None => true,
    };
    if top_level_has_modules {
        // A submodule that cannot be captured drops its ref, so restore leaves it alone.
        if let Ok(submodules) = list_submodules(&input.cwd).await {
            for cwd in submodules {
                let nested = CaptureInput {
                    cwd: cwd.clone(),
                    checkpoint_ref: input.checkpoint_ref.clone(),
                    previous_ref: None,
                    exclude_paths: Vec::new(),
                };
                if let Err(cause) = Box::pin(capture_checkpoint(&nested)).await {
                    eprintln!("submodule checkpoint capture failed in {cwd}: {cause}");
                    let _ =
                        delete_checkpoint_refs(&cwd, std::slice::from_ref(&input.checkpoint_ref))
                            .await;
                }
            }
        }
    }
    Ok(range)
}

async fn resolve_top_level(cwd: &str) -> Option<String> {
    let output = Git::new(["rev-parse", "--show-toplevel"])
        .allow()
        .run(CAPTURE_OPERATION, cwd)
        .await
        .ok()?;
    (output.exit_code == 0).then(|| output.stdout.trim_end_matches('\n').to_owned())
}

#[allow(clippy::too_many_lines)]
async fn capture_root(input: &CaptureInput) -> Result<Option<Range>> {
    let cwd = input.cwd.as_str();
    // git add rejects a pathspec naming an ignored folder, and skips that folder anyway.
    let exclusions = if input.exclude_paths.is_empty() {
        Vec::new()
    } else {
        excluded_pathspecs(&filter_ignored_paths(cwd, &input.exclude_paths).await?)
    };
    let repository = resolve_capture_repository(cwd).await?;
    // Read before the snapshot and pinned to the same HEAD: a switch that lands while files are
    // being staged then belongs to the next checkpoint.
    let (moves, config, workspace_ignored) = tokio::join!(
        async {
            match &repository.head {
                Some(_) => read_head_moves(cwd).await,
                None => Vec::new(),
            }
        },
        read_capture_config(cwd),
        is_workspace_ignored(cwd, &repository.prefix),
    );
    let config = config?;
    let workspace_ignored = workspace_ignored?;
    let mark = repository
        .head
        .as_deref()
        .and_then(|head| head_mark(&moves, head));
    let temp_index = Path::new(&repository.git_common_dir)
        .join(format!("t3-checkpoint-index-{}", uuid::Uuid::new_v4()))
        .to_string_lossy()
        .into_owned();
    let env: Vec<(String, String)> =
        std::iter::once(("GIT_INDEX_FILE".to_owned(), temp_index.clone()))
            .chain(
                IDENTITY
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned())),
            )
            .collect();
    let result = capture_into(
        input,
        &repository,
        &temp_index,
        &env,
        &config,
        &exclusions,
        workspace_ignored,
        &moves,
        mark,
    )
    .await;
    for file in [
        temp_index.clone(),
        format!("{temp_index}.lock"),
        format!("{temp_index}.keep"),
    ] {
        let _ = std::fs::remove_file(file);
    }
    result
}

async fn read_capture_config(cwd: &str) -> Result<Output> {
    Git::new([
        "config",
        "--null",
        "--get-regexp",
        r"^(core\.(sparsecheckout|autocrlf|eol|filemode|symlinks|ignorecase|precomposeunicode|checkstat|trustctime|ignorestat|attributesfile|checkroundtripencoding)|filter\..*)$",
    ])
    .allow()
    .run(CAPTURE_OPERATION, cwd)
    .await
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn capture_into(
    input: &CaptureInput,
    repository: &CaptureRepository,
    temp_index: &str,
    env: &[(String, String)],
    config: &Output,
    exclusions: &[String],
    workspace_ignored: bool,
    moves: &[HeadMove],
    mark: Option<String>,
) -> Result<Option<Range>> {
    let cwd = input.cwd.as_str();
    let mut sparse = config_enabled(&config.stdout, "core.sparsecheckout");
    if sparse {
        let help = Git::new(["add", "-h"])
            .allow()
            .run(CAPTURE_OPERATION, cwd)
            .await?;
        static SPARSE_FLAG: OnceLock<regex::Regex> = OnceLock::new();
        let flag = SPARSE_FLAG
            .get_or_init(|| regex::Regex::new(r"--(?:\[no-\])?sparse\b").expect("valid"));
        sparse = flag.is_match(&format!("{}{}", help.stdout, help.stderr));
    }
    if repository.head_exists && !reuse_user_index(cwd, repository, temp_index, env, sparse).await {
        if sparse {
            let cone = Git::new(["config", "--bool", "core.sparseCheckoutCone"])
                .allow()
                .run(CAPTURE_OPERATION, cwd)
                .await?;
            // Rebuilding a non-cone index loses exclusions; do not publish false deletions.
            if cone.stdout.trim() != "true" {
                return Err(exit_error(
                    CAPTURE_OPERATION,
                    "git read-tree",
                    cwd,
                    1,
                    "Cannot rebuild a checkpoint index for non-cone sparse checkout.",
                ));
            }
        }
        for file in [temp_index.to_owned(), format!("{temp_index}.lock")] {
            let _ = std::fs::remove_file(file);
        }
        let args = if sparse {
            args_with(
                &INDEX_CONFIG,
                &["-c", "index.sparse=true", "read-tree", "--reset", "HEAD"],
            )
        } else {
            args_with(&INDEX_CONFIG, &["read-tree", "HEAD"])
        };
        Git::new(args)
            .env(env.iter().cloned())
            .run(CAPTURE_OPERATION, cwd)
            .await?;
    }

    if workspace_ignored {
        // HEAD omits staged-only paths: seed just this workspace's additions.
        let additions = Git::new([
            "-c",
            "core.quotePath=true",
            "diff",
            "--cached",
            "--raw",
            "--no-abbrev",
            "--no-renames",
            "--no-relative",
            "--ignore-submodules=none",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--ita-visible-in-index",
            "--diff-filter=A",
            "--",
            ".",
        ])
        .max(WORKSPACE_FILES_MAX_OUTPUT_BYTES)
        .run(CAPTURE_OPERATION, cwd)
        .await?;
        if !additions.stdout.is_empty() {
            static ADDED: OnceLock<regex::Regex> = OnceLock::new();
            let added = ADDED.get_or_init(|| {
                regex::Regex::new(r"(?m)^:000000 ([0-7]{6}) 0+ ([0-9a-f]+) A\t").expect("valid")
            });
            Git::new(args_with(
                &INDEX_CONFIG,
                &["-c", "index.sparse=false", "update-index", "--index-info"],
            ))
            .env(env.iter().cloned())
            .stdin(added.replace_all(&additions.stdout, "$1 $2\t").into_owned())
            .run(CAPTURE_OPERATION, cwd)
            .await?;
        }
        let tracked = Git::new(args_with(
            &INDEX_CONFIG,
            &["ls-files", "--cached", "-z", "--", "."],
        ))
        .env(env.iter().cloned())
        .max(1)
        .truncate()
        .run(CAPTURE_OPERATION, cwd)
        .await?;
        if tracked.stdout.is_empty() {
            return Err(Error::Unsupported(
                "The workspace directory is ignored by its Git repository.".into(),
            ));
        }
    }

    stage_files(cwd, env, exclusions, sparse, workspace_ignored).await?;

    let mut write_args: Vec<&str> = INDEX_CONFIG.to_vec();
    write_args.extend(DURABLE_WRITE);
    write_args.push("write-tree");
    let tree = Git::new(write_args)
        .env(env.iter().cloned())
        .run(CAPTURE_OPERATION, cwd)
        .await?
        .stdout
        .trim()
        .to_owned();
    if tree.is_empty() {
        return Err(exit_error(
            CAPTURE_OPERATION,
            "git write-tree",
            cwd,
            0,
            "git write-tree returned an empty tree oid.",
        ));
    }

    let previous = match &input.previous_ref {
        Some(previous_ref) => read_previous(cwd, previous_ref).await,
        None => None,
    };
    let turn_start = match (&mark, &previous) {
        (Some(_), Some(previous)) => {
            match branch_switch_turn_start(cwd, &input.checkpoint_ref, previous, moves, env).await {
                Ok(start) => start,
                Err(cause) => {
                    eprintln!(
                        "checkpoint branch switch turn start failed in {cwd} ({}): {cause}",
                        input.checkpoint_ref
                    );
                    None
                }
            }
        }
        _ => None,
    };

    let message = match &mark {
        Some(mark) => format!(
            "t3 checkpoint ref={}\n\n{HEAD_MARK_TRAILER}: {mark}",
            input.checkpoint_ref
        ),
        None => format!("t3 checkpoint ref={}", input.checkpoint_ref),
    };
    // A path that spans lines leaves `head` unread; a range names the parent the commit got.
    let parent_head = if !repository.head_exists || repository.head.is_some() {
        repository.head.clone().unwrap_or_default()
    } else if previous.is_none() {
        String::new()
    } else {
        resolve_head_commit(cwd).await?.unwrap_or_default()
    };
    let parent = if parent_head.is_empty() {
        "HEAD".to_owned()
    } else {
        parent_head.clone()
    };
    let mut commit_args: Vec<&str> = DURABLE_WRITE.to_vec();
    commit_args.extend(["commit-tree", &tree]);
    if repository.head_exists {
        commit_args.extend(["-p", &parent]);
    }
    if let Some(start) = &turn_start {
        commit_args.extend(["-p", &start.commit]);
    }
    commit_args.extend(["-m", &message]);
    let commit = Git::new(commit_args)
        .env(env.iter().cloned())
        .run(CAPTURE_OPERATION, cwd)
        .await?
        .stdout
        .trim()
        .to_owned();
    if commit.is_empty() {
        return Err(exit_error(
            CAPTURE_OPERATION,
            "git commit-tree",
            cwd,
            0,
            "git commit-tree returned an empty commit oid.",
        ));
    }
    let mut update_args: Vec<&str> = DURABLE_WRITE.to_vec();
    update_args.extend(["update-ref", &input.checkpoint_ref, &commit]);
    Git::new(update_args).run(CAPTURE_OPERATION, cwd).await?;
    let Some(previous) = previous else {
        return Ok(None);
    };
    // A turn start is committed at the previous checkpoint's time, after `landedOn`.
    Ok(Some(Range {
        from: turn_start
            .as_ref()
            .map_or_else(|| previous.commit.clone(), |s| s.commit.clone()),
        to: commit,
        from_captured_at: previous.captured_at.clone(),
        start_head: turn_start
            .as_ref()
            .map_or_else(|| previous.head.clone(), |s| s.landed_on.clone()),
        end_head: parent_head,
        unchanged: tree
            == turn_start
                .as_ref()
                .map_or(previous.tree.as_str(), |s| &s.tree),
    }))
}

// ---------------------------------------------------------------------------------------------
// Clean HEAD snapshots

/// Index files known to hold no assume-unchanged or skip-worktree entry, by their stat.
fn unflagged_indexes() -> &'static std::sync::Mutex<HashMap<String, String>> {
    static INDEXES: OnceLock<std::sync::Mutex<HashMap<String, String>>> = OnceLock::new();
    INDEXES.get_or_init(Default::default)
}

/// Status hides edits to assume-unchanged and skip-worktree entries; a capture reads them.
async fn has_flagged_index_entries(cwd: &str) -> Result<bool> {
    let index = Path::new(cwd).join(".git").join("index");
    let stat = std::fs::metadata(&index).ok().and_then(|meta| {
        let modified = meta.modified().ok()?;
        let ms = modified
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()?
            .as_millis();
        Some(format!("{ms}:{}", meta.len()))
    });
    if let Some(stat) = &stat
        && unflagged_indexes()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(cwd)
            == Some(stat)
    {
        return Ok(false);
    }
    let output = Git::new(["ls-files", "-v", "-z"])
        .max(512 * 1024 * 1024)
        .truncate()
        .run("GitVcsDriver.checkpoints.resolveCleanHead", cwd)
        .await?;
    let flagged = output.stdout.split('\0').any(|record| {
        record
            .as_bytes()
            .first()
            .is_some_and(|tag| tag.is_ascii_lowercase() || *tag == b'S')
    });
    let mut cache = unflagged_indexes()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if flagged {
        cache.remove(cwd);
    } else if let Some(stat) = stat {
        cache.insert(cwd.to_owned(), stat);
    }
    Ok(flagged)
}

/// HEAD's commit when the folder matches it exactly: nothing staged, modified or untracked.
pub async fn resolve_clean_head(cwd: &str) -> Result<Option<String>> {
    let output = Git::new([
        "-c",
        "core.fsmonitor=false",
        "status",
        "--porcelain=v2",
        "--branch",
        "--untracked-files=normal",
        "--ignore-submodules=none",
    ])
    .env([("GIT_OPTIONAL_LOCKS", "0")])
    .max(4_096)
    .truncate()
    .run("GitVcsDriver.checkpoints.resolveCleanHead", cwd)
    .await?;
    if output.stdout_truncated {
        return Ok(None);
    }
    let lines: Vec<&str> = output
        .stdout
        .split('\n')
        .filter(|l| !l.is_empty())
        .collect();
    if lines.iter().any(|line| !line.starts_with("# ")) {
        return Ok(None);
    }
    let Some(head) = lines.iter().find_map(|l| l.strip_prefix("# branch.oid ")) else {
        return Ok(None);
    };
    let valid = (40..=64).contains(&head.len())
        && head
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase());
    if !valid {
        return Ok(None);
    }
    Ok(if has_flagged_index_entries(cwd).await? {
        None
    } else {
        Some(head.to_owned())
    })
}

/// Snapshots a folder that was clean at `head` from that commit, without reading its files.
pub async fn capture_head_checkpoint(
    cwd: &str,
    checkpoint_ref: &str,
    head: &str,
    seen_at: Option<i64>,
) -> Result<()> {
    let moves: Vec<HeadMove> = read_head_moves(cwd)
        .await
        .into_iter()
        .filter(|m| seen_at.is_none_or(|seen| m.at.parse::<i64>().is_ok_and(|at| at <= seen)))
        .collect();
    let message = match head_mark(&moves, head) {
        Some(mark) => format!("t3 checkpoint ref={checkpoint_ref}\n\n{HEAD_MARK_TRAILER}: {mark}"),
        None => format!("t3 checkpoint ref={checkpoint_ref}"),
    };
    let tree = format!("{head}^{{tree}}");
    let mut args: Vec<&str> = DURABLE_WRITE.to_vec();
    args.extend(["commit-tree", &tree, "-p", head, "-m", &message]);
    let mut git = Git::new(args).env(IDENTITY);
    if let Some(seen) = seen_at {
        git = git.env([("GIT_COMMITTER_DATE", format!("@{seen} +0000"))]);
    }
    let commit = git
        .run(CAPTURE_OPERATION, cwd)
        .await?
        .stdout
        .trim()
        .to_owned();
    let mut update: Vec<&str> = DURABLE_WRITE.to_vec();
    update.extend(["update-ref", checkpoint_ref, &commit]);
    Git::new(update).run(CAPTURE_OPERATION, cwd).await?;
    Ok(())
}

/// Copies `from` to `to` when `to` is absent; false when `from` is absent or submodules would
/// need their own copies.
pub async fn copy_checkpoint_ref(cwd: &str, from: &str, to: &str) -> Result<bool> {
    let Some(commit) = resolve_checkpoint_commit(cwd, from).await? else {
        return Ok(false);
    };
    if !list_submodules(cwd).await?.is_empty() {
        return Ok(false);
    }
    let mut args: Vec<&str> = DURABLE_WRITE.to_vec();
    // An empty old value creates the ref only if it is absent.
    args.extend(["update-ref", to, &commit, ""]);
    match Git::new(args).run(CAPTURE_OPERATION, cwd).await {
        Ok(_) => Ok(true),
        Err(error) => match resolve_checkpoint_commit(cwd, to).await? {
            Some(_) => Ok(true),
            None => Err(error),
        },
    }
}

// ---------------------------------------------------------------------------------------------
// Restore

/// Puts the folder back as the checkpoint recorded it: tracked files restored, untracked ones
/// cleaned, the index reset to HEAD. False when the ref is absent.
#[allow(clippy::too_many_lines)]
pub async fn restore_checkpoint(
    cwd: &str,
    checkpoint_ref: &str,
    fallback_to_head: bool,
    exclude_paths: &[String],
) -> Result<bool> {
    let operation = "GitVcsDriver.checkpoints.restoreCheckpoint";
    let mut commit = resolve_checkpoint_commit(cwd, checkpoint_ref).await?;
    if commit.is_none() && fallback_to_head {
        commit = resolve_head_commit(cwd).await?;
    }
    let Some(commit) = commit else {
        return Ok(false);
    };
    let mut scope = vec![".".to_owned()];
    scope.extend(excluded_pathspecs(exclude_paths));
    let with_tree = format!("--with-tree={commit}");
    let mut ls_args = vec!["ls-files", "--cached", with_tree.as_str(), "-z", "--"];
    ls_args.extend(scope.iter().map(String::as_str));
    let tracked = Git::new(ls_args).run(operation, cwd).await?;
    let config = if tracked.stdout.is_empty() {
        None
    } else {
        Some(
            Git::new([
                "config",
                "--null",
                "--get-regexp",
                r"^core\.(sparsecheckout|ignorecase)$",
            ])
            .allow()
            .run(operation, cwd)
            .await?,
        )
    };
    let enabled = |key: &str| {
        config
            .as_ref()
            .is_some_and(|c| config_enabled(&c.stdout, key))
    };
    let sparse = enabled("core.sparsecheckout");
    let ignore_case = enabled("core.ignorecase");
    let recreate = || {
        std::fs::create_dir_all(cwd).map_err(|cause| {
            exit_error(
                operation,
                "git restore",
                cwd,
                0,
                &format!("Could not recreate the checkpoint workspace: {cause}"),
            )
        })
    };
    let reset_index = || async {
        recreate()?;
        let mut args = vec!["reset", "--quiet", "--"];
        args.extend(scope.iter().map(String::as_str));
        Git::new(args).run(operation, cwd).await.map(|_| ())
    };
    if !tracked.stdout.is_empty() {
        let restore_base = [
            "restore",
            "--source",
            commit.as_str(),
            "--worktree",
            "--staged",
        ];
        let restore_all = || async {
            let mut args: Vec<&str> = restore_base.to_vec();
            if !sparse {
                args.push("--ignore-skip-worktree-bits");
            }
            args.push("--");
            args.extend(scope.iter().map(String::as_str));
            Git::new(args).run(operation, cwd).await.map(|_| ())
        };
        restore_all().await?;
        // On a case-insensitive volume one pass can delete what it wrote; a second writes back
        // what is missing.
        if ignore_case {
            let mut args = vec!["ls-files", "--deleted", "-z", "--"];
            args.extend(scope.iter().map(String::as_str));
            let missing = Git::new(args).max(1).truncate().run(operation, cwd).await?;
            if !missing.stdout.is_empty() {
                restore_all().await?;
            }
        }
        if sparse {
            let manual = sparse_manual_entries(cwd, &scope).await.unwrap_or_default();
            if !manual.is_empty() {
                let mut args: Vec<&str> = restore_base.to_vec();
                args.extend([
                    "--ignore-skip-worktree-bits",
                    "--pathspec-from-file=-",
                    "--pathspec-file-nul",
                ]);
                let stdin: String = manual
                    .iter()
                    .map(|entry| format!(":(top,literal){entry}\0"))
                    .collect();
                Git::new(args).stdin(stdin).run(operation, cwd).await?;
            }
        }
    }
    recreate()?;
    let clean = || async {
        let mut args = vec!["clean", "-fd", "--"];
        args.extend(scope.iter().map(String::as_str));
        Git::new(args)
            .env([("LC_ALL", "C")])
            .allow()
            .run(operation, cwd)
            .await
    };
    let removing = |output: &Output| {
        output.exit_code == 0 && output.stdout.lines().any(|l| l.starts_with("Removing "))
    };
    let mut cleaned = clean().await?;
    // Removing a new .gitignore exposes the files it hid; clean again until nothing is left.
    let mut pass = 1;
    while pass < 4 && removing(&cleaned) {
        recreate()?;
        cleaned = clean().await?;
        pass += 1;
    }
    if removing(&cleaned) {
        recreate()?;
        let mut args = vec!["clean", "-dn", "--"];
        args.extend(scope.iter().map(String::as_str));
        let remaining = Git::new(args)
            .env([("LC_ALL", "C")])
            .run(operation, cwd)
            .await?;
        if remaining
            .stdout
            .lines()
            .any(|l| l.starts_with("Would remove "))
        {
            reset_index().await?;
            return Err(exit_error(
                operation,
                "git clean",
                cwd,
                0,
                "Could not clean the checkpoint workspace: untracked files remain.",
            ));
        }
    }
    if cleaned.exit_code != 0 {
        // Git can remove every child, then fail trying to remove './' itself.
        static DOT: OnceLock<regex::Regex> = OnceLock::new();
        let dot = DOT.get_or_init(|| {
            regex::Regex::new(r"^warning: failed to remove \./: [^\n]+$").expect("valid")
        });
        let emptied = cleaned.exit_code == 1
            && dot.is_match(cleaned.stderr.trim())
            && std::fs::read_dir(cwd).is_ok_and(|mut entries| entries.next().is_none());
        if !emptied {
            reset_index().await?;
            return Err(exit_error(
                operation,
                "git clean",
                cwd,
                cleaned.exit_code,
                non_empty(
                    cleaned.stderr.trim(),
                    "Could not clean the checkpoint workspace.",
                ),
            ));
        }
    }
    reset_index().await?;
    // A submodule without this ref was not captured; restoring it to HEAD would lose edits.
    match list_submodules(cwd).await {
        Ok(submodules) => {
            for nested in submodules {
                if let Err(cause) =
                    Box::pin(restore_checkpoint(&nested, checkpoint_ref, false, &[])).await
                {
                    eprintln!("submodule checkpoint restore failed in {nested}: {cause}");
                }
            }
        }
        Err(cause) => eprintln!("submodule checkpoint restore failed in {cwd}: {cause}"),
    }
    Ok(true)
}

/// Skip-worktree paths the sparse rules select: their bits were set by hand.
async fn sparse_manual_entries(cwd: &str, scope: &[String]) -> Result<Vec<String>> {
    let mut args = vec!["ls-files", "--full-name", "--sparse", "-v", "-z", "--"];
    args.extend(scope.iter().map(String::as_str));
    let output = Git::new(args)
        .max(512 * 1024 * 1024)
        .truncate()
        .run("GitVcsDriver.checkpoints.restoreCheckpoint", cwd)
        .await?;
    let skipped: Vec<String> = output
        .stdout
        .split('\0')
        .filter(|record| record.starts_with("S ") || record.starts_with("s "))
        .map(|record| record[2..].to_owned())
        .filter(|entry| !entry.ends_with('/') && !entry.contains('\u{FFFD}'))
        .collect();
    if skipped.is_empty() {
        return Ok(skipped);
    }
    let stdin = format!("{}\0", skipped.join("\0"));
    let rules = Git::new(["sparse-checkout", "check-rules", "-z"])
        .max(stdin.len())
        .stdin(stdin)
        .run("GitVcsDriver.checkpoints.restoreCheckpoint", cwd)
        .await?;
    Ok(split_nul(&rules.stdout))
}

// ---------------------------------------------------------------------------------------------
// Diffs

/// Inputs of `diffCheckpoints`.
#[derive(Debug, Clone, Default)]
pub struct DiffInput {
    pub cwd: String,
    pub from_ref: String,
    pub to_ref: String,
    pub ignore_whitespace: bool,
    pub numstat: bool,
    pub max_output_bytes: Option<usize>,
    /// Limits the diff to these exact paths; an empty list yields an empty diff.
    pub file_paths: Option<Vec<String>>,
    pub exclude_paths: Vec<String>,
    /// The refs' range as their capture returned it; the refs are then not read.
    pub range: Option<Range>,
}

/// A checkpoint taken after a branch switch has a second parent: the checkpoint before it with
/// the switch applied, which is where that turn started.
async fn resolve_turn_start(cwd: &str, from: &str, to: &str) -> String {
    let output = Git::new([
        "-c",
        "log.showSignature=false",
        "log",
        "--no-walk=unsorted",
        "--format=%H %P",
        &format!("{from}^{{commit}}"),
        &format!("{to}^2"),
    ])
    .allow()
    .run("GitVcsDriver.checkpoints.resolveTurnStart", cwd)
    .await;
    let Ok(output) = output else {
        return from.to_owned();
    };
    let trimmed = output.stdout.trim_end();
    let mut lines = trimmed.split('\n');
    let from_line = lines.next().unwrap_or_default();
    let start_line = lines.next().unwrap_or_default();
    let mut start_fields = start_line.split(' ');
    let start = start_fields.next().unwrap_or_default();
    let _ = start_fields.next();
    let started_from = start_fields.next();
    if output.exit_code == 0
        && started_from == Some(from_line.split(' ').next().unwrap_or_default())
    {
        start.to_owned()
    } else {
        from.to_owned()
    }
}

/// A diff's output, and whether it ran past `max_output_bytes`.
#[derive(Debug, Clone, Default)]
pub struct Diff {
    pub text: String,
    pub truncated: bool,
}

/// The patch (or numstat) between two checkpoints.
pub async fn diff_checkpoints(input: &DiffInput) -> Result<Diff> {
    let operation = "GitVcsDriver.checkpoints.diffCheckpoints";
    if input.file_paths.as_ref().is_some_and(Vec::is_empty) {
        return Ok(Diff::default());
    }
    let exclusions = excluded_pathspecs(&input.exclude_paths);
    let from = match &input.range {
        Some(range) => range.from.clone(),
        None => resolve_turn_start(&input.cwd, &input.from_ref, &input.to_ref).await,
    };
    let to = input
        .range
        .as_ref()
        .map_or(input.to_ref.as_str(), |range| range.to.as_str());
    let mut args: Vec<String> = [
        "-c",
        "diff.relative=false",
        "-c",
        "diff.suppressBlankEmpty=false",
        "diff",
    ]
    .iter()
    .map(|a| (*a).to_owned())
    .collect();
    if input.numstat {
        args.extend(["--numstat".into(), "-z".into()]);
    } else {
        args.push("--patch".into());
    }
    args.extend(
        [
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--submodule=short",
        ]
        .iter()
        .chain(PATCH_PREFIX_ARGS.iter())
        .map(|a| (*a).to_owned()),
    );
    if input.ignore_whitespace {
        args.push("--ignore-all-space".into());
    }
    args.push(format!("{from}^{{commit}}"));
    args.push(format!("{to}^{{commit}}"));
    if let Some(paths) = &input.file_paths {
        args.push("--".into());
        args.extend(paths.iter().map(|p| format!(":(top,literal){p}")));
        args.extend(exclusions);
    } else if !exclusions.is_empty() {
        args.push("--".into());
        args.push(":(top)".into());
        args.extend(exclusions);
    }
    let mut git = Git::new(args)
        .allow()
        .max(input.max_output_bytes.unwrap_or(DIFF_MAX_OUTPUT_BYTES));
    if !input.numstat {
        git = git.truncate();
    }
    let output = git.run(operation, &input.cwd).await?;
    if output.exit_code != 0 {
        return Err(exit_error(
            operation,
            "git diff",
            &input.cwd,
            output.exit_code,
            non_empty(
                output.stderr.trim(),
                "Checkpoint ref is unavailable for diff operation.",
            ),
        ));
    }
    Ok(Diff {
        text: output.stdout,
        truncated: output.stdout_truncated,
    })
}

/// Reflog subjects that only point a ref at an existing commit.
fn is_ref_move_subject(subject: &str) -> bool {
    static PATTERN: OnceLock<regex::Regex> = OnceLock::new();
    PATTERN
        .get_or_init(|| {
            regex::Regex::new(
                r"(?i)^(?:$|(?:checkout|reset|branch|clone|fetch)\b|[^:]*\((?:start|finish|abort|reset)\): |(?:merge|pull|rebase|cherry-pick)\b[^()]*: fast-forward$)",
            )
            .expect("valid")
        })
        .is_match(subject)
}

struct ReflogEntry {
    commit: String,
    fetched: bool,
    subject: String,
}

fn parse_reflog_entry(line: &str) -> ReflogEntry {
    let mut parts = line.split(' ');
    let commit = parts.next().unwrap_or_default().to_owned();
    let selector = parts.next().unwrap_or_default();
    ReflogEntry {
        commit,
        fetched: selector.starts_with("refs/remotes/"),
        subject: parts.collect::<Vec<_>>().join(" "),
    }
}

fn is_local_creation(entry: &ReflogEntry) -> bool {
    !entry.fetched && !is_ref_move_subject(&entry.subject)
}

/// Paths the turn between two checkpoints wrote itself, as opposed to ones a pull, rebase or
/// branch switch brought in. `None` means HEAD did not move: every changed path is the turn's.
#[allow(clippy::too_many_lines)]
pub async fn list_authored_paths(
    cwd: &str,
    from_ref: &str,
    to_ref: &str,
    range: Option<&Range>,
) -> Result<Option<HashSet<String>>> {
    let operation = "GitVcsDriver.checkpoints.listAuthoredPaths";
    let (turn_start, to, captured_at, start_head, end_head) = match range {
        Some(range) => (
            range.from.clone(),
            range.to.clone(),
            range.from_captured_at.clone(),
            range.start_head.clone(),
            range.end_head.clone(),
        ),
        None => {
            let turn_start = resolve_turn_start(cwd, from_ref, to_ref).await;
            let heads = Git::new([
                "log",
                "--no-walk=unsorted",
                "--format=%ct %P",
                &format!("{turn_start}^{{commit}}"),
                &format!("{to_ref}^{{commit}}"),
            ])
            .run(operation, cwd)
            .await?;
            let trimmed = heads.stdout.trim_end();
            let mut lines = trimmed.split('\n');
            let from_line = lines.next().unwrap_or_default();
            let to_line = lines.next().unwrap_or_default();
            let mut from_fields = from_line.split(' ');
            let captured_at = from_fields.next().unwrap_or_default().to_owned();
            let start_head = from_fields.next().unwrap_or_default().to_owned();
            let end_head = to_line.split(' ').nth(1).unwrap_or_default().to_owned();
            (
                turn_start,
                to_ref.to_owned(),
                captured_at,
                start_head,
                end_head,
            )
        }
    };
    if start_head.is_empty() || end_head.is_empty() || start_head == end_head {
        return Ok(None);
    }
    let list_lines = |args: Vec<String>, stdin: Option<String>, timeout: Option<u64>| async move {
        let mut full = vec!["-c".to_owned(), "log.showSignature=false".to_owned()];
        full.extend(args);
        let mut git = Git::new(full).max(DIFF_MAX_OUTPUT_BYTES);
        if let Some(stdin) = stdin {
            git = git.stdin(stdin);
        }
        if let Some(timeout) = timeout {
            git = git.timeout(timeout);
        }
        git.run(operation, cwd).await.map(|output| {
            output
                .stdout
                .split('\n')
                .filter(|l| !l.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
    };
    let list_paths = |args: Vec<String>, stdin: Option<String>| async move {
        let mut full: Vec<String> = ["-c", "diff.relative=false", "-c", "log.showSignature=false"]
            .iter()
            .map(|a| (*a).to_owned())
            .collect();
        full.extend(args);
        full.extend(
            ["--name-only", "-z", "--no-renames", "--no-ext-diff"]
                .iter()
                .map(|a| (*a).to_owned()),
        );
        let mut git = Git::new(full).max(DIFF_MAX_OUTPUT_BYTES);
        if let Some(stdin) = stdin {
            git = git.stdin(stdin);
        }
        git.run(operation, cwd).await.map(|output| {
            output
                .stdout
                .split('\0')
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
    };
    let s = |items: &[&str]| items.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
    let remerge = supports_remerge_diff(cwd).await;
    let list_commit_paths = |args: Vec<String>, stdin: Option<String>| async move {
        if remerge {
            let mut full = vec!["log".to_owned()];
            full.extend(args);
            full.extend(["--format=".to_owned(), "--diff-merges=remerge".to_owned()]);
            return list_paths(full, stdin).await;
        }
        let mut combined = vec!["log".to_owned()];
        combined.extend(args.clone());
        combined.extend(["--format=".to_owned(), "--cc".to_owned()]);
        let mut paths = list_paths(combined, stdin.clone()).await?;
        // Older Git: also every path more than one parent changed since the merge base.
        let mut merges_args = vec![
            "rev-list".to_owned(),
            "--merges".to_owned(),
            "--parents".to_owned(),
        ];
        merges_args.extend(args);
        for merge in list_lines(merges_args, stdin, None).await? {
            let parents: Vec<String> = merge.split(' ').skip(1).map(str::to_owned).collect();
            let mut base_args = vec!["merge-base".to_owned(), "--octopus".to_owned()];
            base_args.extend(parents.clone());
            let Some(base) = list_lines(base_args, None, None)
                .await
                .unwrap_or_default()
                .into_iter()
                .next()
            else {
                continue;
            };
            let mut counts: HashMap<String, usize> = HashMap::new();
            for parent in parents {
                let changed: HashSet<String> =
                    list_paths(vec!["diff".to_owned(), base.clone(), parent], None)
                        .await?
                        .into_iter()
                        .collect();
                for path in changed {
                    if !path.is_empty() {
                        *counts.entry(path).or_default() += 1;
                    }
                }
            }
            paths.extend(counts.into_iter().filter(|(_, c)| *c > 1).map(|(p, _)| p));
        }
        Ok::<Vec<String>, Error>(paths)
    };

    let (recent, start_paths, end_paths, back_paths) = tokio::join!(
        list_lines(
            vec![
                "rev-list".into(),
                format!("--max-age={captured_at}"),
                format!("{start_head}..{end_head}"),
            ],
            None,
            None
        ),
        list_paths(
            vec![
                "diff".into(),
                start_head.clone(),
                format!("{turn_start}^{{commit}}")
            ],
            None
        ),
        list_paths(
            vec!["diff".into(), end_head.clone(), format!("{to}^{{commit}}")],
            None
        ),
        list_commit_paths(vec![format!("{end_head}..{start_head}")], None),
    );
    let recent = recent?;
    let mut paths: HashSet<String> = HashSet::new();
    for list in [start_paths?, end_paths?, back_paths?] {
        paths.extend(list.into_iter().filter(|p| !p.is_empty()));
    }
    // Local creation evidence already overrides fetched history in the full scan.
    let mut unproven: HashSet<String> = recent.iter().cloned().collect();
    if !recent.is_empty()
        && recent.len() <= HEAD_MOVES_SCAN_LIMIT
        && let Ok(lines) = list_lines(
            vec![
                "log".into(),
                "--walk-reflogs".into(),
                format!("--max-count={HEAD_MOVES_SCAN_LIMIT}"),
                "HEAD".into(),
                format!("--since=@{captured_at}"),
                "--format=%H %gD %gs".into(),
            ],
            None,
            Some(1_000),
        )
        .await
    {
        for line in lines {
            let entry = parse_reflog_entry(&line);
            if is_local_creation(&entry) {
                unproven.remove(&entry.commit);
            }
        }
    }
    let imported = if unproven.is_empty() {
        HashSet::new()
    } else {
        imported_commits(cwd, &unproven, &captured_at, &start_head)
            .await
            .unwrap_or_default()
    };
    let own: Vec<&String> = recent.iter().filter(|c| !imported.contains(*c)).collect();
    if !own.is_empty() {
        let stdin = format!(
            "{}\n",
            own.iter()
                .map(|c| c.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        );
        let own_paths =
            list_commit_paths(s(&["--no-walk=unsorted", "--stdin"]), Some(stdin)).await?;
        paths.extend(own_paths.into_iter().filter(|p| !p.is_empty()));
    }
    Ok(Some(paths))
}

/// Commits a fetch delivered since the previous checkpoint that no reflog shows this repository
/// creating.
async fn imported_commits(
    cwd: &str,
    candidates: &HashSet<String>,
    captured_at: &str,
    start_head: &str,
) -> Result<HashSet<String>> {
    let operation = "GitVcsDriver.checkpoints.listAuthoredPaths";
    let lines = |args: Vec<String>, stdin: String| async move {
        let mut full = vec!["-c".to_owned(), "log.showSignature=false".to_owned()];
        full.extend(args);
        Git::new(full)
            .stdin(stdin)
            .max(DIFF_MAX_OUTPUT_BYTES)
            .run(operation, cwd)
            .await
            .map(|output| {
                output
                    .stdout
                    .split('\n')
                    .filter(|l| !l.is_empty())
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
    };
    let refs_containing = |commits: HashSet<String>, namespace: &'static str| async move {
        let stdin = format!(
            "{}\n",
            commits.iter().cloned().collect::<Vec<_>>().join("\n")
        );
        let roots: Vec<String> = lines(
            vec![
                "rev-list".into(),
                "--no-walk=unsorted".into(),
                "--parents".into(),
                "--stdin".into(),
            ],
            stdin,
        )
        .await?
        .into_iter()
        .filter_map(|line| {
            let mut parts = line.split(' ');
            let commit = parts.next().unwrap_or_default().to_owned();
            (!parts.any(|p| commits.contains(p))).then_some(commit)
        })
        .collect();
        let mut refs = Vec::new();
        for chunk in roots.chunks(256) {
            let mut args = vec!["for-each-ref".to_owned(), "--format=%(refname)".to_owned()];
            for commit in chunk {
                args.push("--contains".into());
                args.push(commit.clone());
            }
            args.push(namespace.into());
            let output = Git::new(args)
                .max(DIFF_MAX_OUTPUT_BYTES)
                .run(operation, cwd)
                .await?;
            refs.extend(
                output
                    .stdout
                    .split('\n')
                    .filter(|r| !r.is_empty())
                    .map(str::to_owned),
            );
        }
        refs.sort();
        refs.dedup();
        Ok::<Vec<String>, Error>(refs)
    };
    let walk = |revision_args: Vec<String>, refs: Vec<String>| async move {
        let mut args = vec!["log".to_owned(), "--walk-reflogs".to_owned()];
        args.extend(revision_args);
        args.extend([
            format!("--max-age={captured_at}"),
            "--format=%H %gD %gs".into(),
            "--ignore-missing".into(),
            "--stdin".into(),
        ]);
        lines(args, format!("{}\n", refs.join("\n")))
            .await
            .map(|lines| {
                lines
                    .iter()
                    .map(|l| parse_reflog_entry(l))
                    .collect::<Vec<_>>()
            })
    };
    let remote = refs_containing(candidates.clone(), "refs/remotes").await?;
    if remote.is_empty() {
        return Ok(HashSet::new());
    }
    let fetched_tips: Vec<String> = walk(Vec::new(), remote)
        .await?
        .into_iter()
        .filter(|e| e.fetched && e.subject != "update by push")
        .map(|e| e.commit)
        .collect();
    if fetched_tips.is_empty() {
        return Ok(HashSet::new());
    }
    let mut stdin_items = fetched_tips;
    stdin_items.push(format!("^{start_head}"));
    let fetched: HashSet<String> = lines(
        vec![
            "rev-list".into(),
            format!("--max-age={captured_at}"),
            "--stdin".into(),
        ],
        format!("{}\n", stdin_items.join("\n")),
    )
    .await?
    .into_iter()
    .filter(|c| candidates.contains(c))
    .collect();
    if fetched.is_empty() {
        return Ok(fetched);
    }
    let local = refs_containing(fetched.clone(), "refs/heads").await?;
    let created: HashSet<String> = walk(vec!["--exclude=refs/*".into(), "--all".into()], local)
        .await?
        .into_iter()
        .filter(is_local_creation)
        .map(|e| e.commit)
        .collect();
    Ok(fetched
        .into_iter()
        .filter(|c| !created.contains(c))
        .collect())
}

/// `--diff-merges=remerge` needs Git 2.36.
async fn supports_remerge_diff(cwd: &str) -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    if let Some(supported) = SUPPORTED.get() {
        return *supported;
    }
    let Ok(output) = Git::new(["version"]).run("GitVcsDriver.version", cwd).await else {
        return false;
    };
    static VERSION: OnceLock<regex::Regex> = OnceLock::new();
    let version =
        VERSION.get_or_init(|| regex::Regex::new(r"^git version (\d+)\.(\d+)").expect("valid"));
    let supported = version.captures(&output.stdout).is_some_and(|c| {
        let major: u32 = c[1].parse().unwrap_or(0);
        let minor: u32 = c[2].parse().unwrap_or(0);
        major > 2 || (major == 2 && minor >= 36)
    });
    *SUPPORTED.get_or_init(|| supported)
}

// ---------------------------------------------------------------------------------------------
// Deletion

/// Deletes checkpoint refs here and in populated submodules.
pub async fn delete_checkpoint_refs(cwd: &str, refs: &[String]) -> Result<()> {
    for checkpoint_ref in refs {
        Git::new(["update-ref", "-d", checkpoint_ref])
            .allow()
            .run("GitVcsDriver.checkpoints.deleteCheckpointRefs", cwd)
            .await?;
    }
    // A populated submodule may still be indexed when .gitmodules is absent from the worktree.
    let has_gitlinks = match Git::new(["ls-files", "--format=%(objectmode)", "-z"])
        .truncate()
        .run("GitVcsDriver.checkpoints.hasGitlinks", cwd)
        .await
    {
        Ok(output) => output.stdout_truncated || output.stdout.contains("160000\0"),
        Err(_) => true,
    };
    if !has_gitlinks {
        return Ok(());
    }
    for nested in list_submodules(cwd).await.unwrap_or_default() {
        Box::pin(delete_checkpoint_refs(&nested, refs)).await?;
    }
    Ok(())
}

/// The repository's absolute common Git directory, or `None` outside a repository
/// (`StorageCleanup.checkpointRepository`).
pub async fn git_common_dir(cwd: &str) -> Result<Option<String>> {
    let output = Git::new(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .allow()
        .run("StorageCleanup.checkpointRepository", cwd)
        .await?;
    Ok((output.exit_code == 0).then(|| output.stdout.trim().to_owned()))
}

/// Deletes the checkpoint refs under `prefixes` that end in an ordinal (`listCheckpointRefs`
/// then `deleteCheckpointRefs`), returning how many went.
pub async fn delete_owned_checkpoint_refs(cwd: &str, prefixes: &[String]) -> Result<usize> {
    // Small sets need not enumerate active threads' refs; large ones keep one broad query.
    let patterns: Vec<String> = if prefixes.len() <= 64 {
        prefixes
            .iter()
            .map(|prefix| prefix[..prefix.len() - 1].to_owned())
            .collect()
    } else {
        vec![
            "refs/t3/checkpoints/".to_owned(),
            "refs/t3/orchestration-v2/checkpoints/".to_owned(),
        ]
    };
    let mut args = vec!["for-each-ref".to_owned(), "--format=%(refname)".to_owned()];
    args.extend(patterns);
    let listed = Git::new(args)
        .max(16 * 1024 * 1024)
        .run("StorageCleanup.listCheckpointRefs", cwd)
        .await?;
    let refs: Vec<&str> = listed
        .stdout
        .split('\n')
        .filter(|reference| {
            let start = reference.rfind('/').map_or(0, |index| index + 1);
            let ordinal = &reference[start..];
            prefixes.iter().any(|prefix| prefix == &reference[..start])
                && (ordinal == "0"
                    || (!ordinal.is_empty()
                        && !ordinal.starts_with('0')
                        && ordinal.bytes().all(|b| b.is_ascii_digit())))
        })
        .collect();
    if refs.is_empty() {
        return Ok(0);
    }
    // Remove a symbolic checkpoint itself, never its branch or tag target.
    let stdin: String = refs.iter().map(|r| format!("delete {r}\0\0")).collect();
    Git::new(["update-ref", "--no-deref", "-z", "--stdin"])
        .stdin(stdin)
        .run("StorageCleanup.deleteCheckpointRefs", cwd)
        .await?;
    Ok(refs.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_git_booleans_like_git() {
        assert!(git_bool(None));
        assert!(git_bool(Some("Yes")));
        assert!(!git_bool(Some("")));
        assert!(!git_bool(Some("0")));
        assert!(git_bool(Some("0x10")));
        assert!(git_bool(Some(" 2k")));
        assert!(!git_bool(Some("false")));
        assert_eq!(
            last_config_value(
                "core.ignorecase\ntrue\0core.ignorecase\0",
                "core.ignorecase"
            ),
            Some(None)
        );
    }

    #[test]
    fn tells_ref_moves_from_creations() {
        assert!(is_ref_move_subject("checkout: moving from a to b"));
        assert!(is_ref_move_subject(
            "rebase (finish): returning to refs/heads/x"
        ));
        assert!(is_ref_move_subject("pull: fast-forward"));
        assert!(!is_ref_move_subject("commit: add file"));
    }
}
