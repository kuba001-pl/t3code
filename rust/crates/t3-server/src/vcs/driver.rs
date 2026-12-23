//! The git driver core the VCS RPCs share (`apps/server/src/vcs/GitVcsDriverCore.ts`): command
//! execution with `GitCommandError`, failure classification, config and ref reads, remotes, the
//! default branch, and the base branch a branch without an upstream compares against.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde_json::{Map, Value, json};

use super::process::{self, Run, VcsError};
use crate::workspace::paths;

pub const DEFAULT_BASE_BRANCH_CANDIDATES: [&str; 2] = ["main", "master"];
pub const WORKSPACE_GIT_HARDENED_CONFIG_ARGS: [&str; 4] = [
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.untrackedCache=false",
];
pub const REVIEW_METADATA_MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

/// `GitCommandError` (`packages/contracts/src/git.ts`).
#[derive(Debug, Clone)]
pub struct GitCommandError {
    pub operation: String,
    pub command: String,
    pub cwd: String,
    pub argument_count: Option<usize>,
    pub exit_code: Option<i32>,
    pub stdout_length: Option<usize>,
    pub stderr_length: Option<usize>,
    pub output_length: Option<usize>,
    pub reason: Option<&'static str>,
    pub detail: String,
    pub cause: Option<Value>,
}

impl GitCommandError {
    pub fn new(operation: &str, command: &str, cwd: &str, detail: impl Into<String>) -> Self {
        Self {
            operation: operation.to_owned(),
            command: command.to_owned(),
            cwd: cwd.to_owned(),
            argument_count: None,
            exit_code: None,
            stdout_length: None,
            stderr_length: None,
            output_length: None,
            reason: None,
            detail: detail.into(),
            cause: None,
        }
    }

    pub fn message(&self) -> String {
        let reason = self.reason.map(|r| format!(" ({r})")).unwrap_or_default();
        format!(
            "Git command failed in {} ({}): {}{reason}",
            self.operation, self.cwd, self.detail
        )
    }

    pub fn to_wire(&self) -> Value {
        let mut map = Map::new();
        map.insert("_tag".into(), json!("GitCommandError"));
        map.insert("operation".into(), json!(self.operation));
        map.insert("command".into(), json!(self.command));
        map.insert("cwd".into(), json!(self.cwd));
        if let Some(n) = self.argument_count {
            map.insert("argumentCount".into(), json!(n));
        }
        if let Some(n) = self.exit_code {
            map.insert("exitCode".into(), json!(n));
        }
        if let Some(n) = self.stdout_length {
            map.insert("stdoutLength".into(), json!(n));
        }
        if let Some(n) = self.stderr_length {
            map.insert("stderrLength".into(), json!(n));
        }
        if let Some(n) = self.output_length {
            map.insert("outputLength".into(), json!(n));
        }
        if let Some(reason) = self.reason {
            map.insert("reason".into(), json!(reason));
        }
        map.insert("detail".into(), json!(self.detail));
        if let Some(cause) = &self.cause {
            map.insert("cause".into(), cause.clone());
        }
        Value::Object(map)
    }

    /// From a `VcsError` raised by the process layer (spawn, timeout, output limits).
    pub fn from_vcs(operation: &str, cwd: &str, args: usize, error: &VcsError) -> Self {
        Self {
            argument_count: Some(args),
            cause: Some(error.as_defect()),
            ..Self::new(operation, "git", cwd, error.message.clone())
        }
    }
}

/// JS `String.length` (UTF-16 code units).
pub fn js_len(text: &str) -> usize {
    text.encode_utf16().count()
}

pub fn trim_ascii(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_ascii_whitespace())
}

const NON_REPOSITORY_STDERR_PHRASES: [&str; 2] = [
    "not a git repository",
    "gitfile does not point to a valid repository",
];

pub fn is_non_repository_stderr(stderr: &str) -> bool {
    let normalized = stderr.to_lowercase();
    NON_REPOSITORY_STDERR_PHRASES
        .iter()
        .any(|phrase| normalized.contains(phrase))
}

pub fn is_unborn_head_stderr(stderr: &str) -> bool {
    let normalized = stderr.to_lowercase();
    normalized.contains("bad revision 'head'")
        || (normalized.contains("unknown revision")
            && normalized.contains("path not in the working tree"))
}

fn reason_patterns() -> &'static [(regex::Regex, &'static str)] {
    static PATTERNS: OnceLock<Vec<(regex::Regex, &'static str)>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        [
            (r"(?i)would clobber existing tag", "tag_would_be_clobbered"),
            (
                r"(?i)is already (?:used by worktree at|checked out at)",
                "branch_checked_out_in_worktree",
            ),
            (r"(?i)a branch named .+ already exists", "branch_already_exists"),
            (r"(?i)'refs/[^'\n]+' exists; cannot create 'refs/", "ref_name_conflict"),
            (r"(?i)could not lock config file .+: File exists", "config_locked"),
            (
                r"(?i)(?:authentication failed|could not read Username|could not read Password|permission denied \([a-z-]+(?:,[a-z-]+)*\)|permission denied, please try again)",
                "authentication_failed",
            ),
            (r"(?i)host key verification failed", "host_key_unverified"),
            (
                r"(?i)(?:could not read from remote repository|does not appear to be a git repository|repository .+ not found)",
                "remote_unreachable",
            ),
            (
                r"(?i)fatal: '[^']+' already exists|destination path .+ already exists",
                "path_already_exists",
            ),
            (
                r"(?im)^fatal: (?:invalid reference: |not a valid object name|needed a single revision|bad revision |'.+' is not a commit and a branch '.+' cannot be created from it)",
                "ref_not_found",
            ),
            (r"(?im)^[ \t]*![ \t]+\[remote rejected\]", "push_rejected_by_remote"),
            (
                r"(?ims)^[ \t]*![ \t]+\[rejected\][^\n]*\((?:non-fast-forward|fetch first)\).*^error: failed to push some refs",
                "push_rejected_non_fast_forward",
            ),
        ]
        .into_iter()
        .map(|(pattern, reason)| (regex::Regex::new(pattern).expect("valid"), reason))
        .collect()
    })
}

/// `classifyGitFailure`: a fixed reason from git's own diagnostic lines.
pub fn classify_git_failure(stderr: &str) -> Option<&'static str> {
    static LINE: OnceLock<regex::Regex> = OnceLock::new();
    static SSH: OnceLock<regex::Regex> = OnceLock::new();
    static NOT_COMMIT: OnceLock<regex::Regex> = OnceLock::new();
    let line =
        LINE.get_or_init(|| regex::Regex::new(r"^(?:fatal|error):|^!\s|^\s+!\s").expect("valid"));
    let ssh = SSH.get_or_init(|| {
        regex::Regex::new(r"(?i)Permission denied \((?:publickey|password|keyboard-interactive)|Permission denied, please try again|Host key verification failed").expect("valid")
    });
    let not_commit = NOT_COMMIT.get_or_init(|| {
        regex::Regex::new(r"(?im)^error: .+(?:, not a commit|expected commit type)").expect("valid")
    });
    let diagnostics = stderr
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .filter(|l| line.is_match(l) || (!l.starts_with("remote:") && ssh.is_match(l)))
        .collect::<Vec<_>>()
        .join("\n");
    if diagnostics.is_empty() {
        return None;
    }
    if is_non_repository_stderr(&diagnostics) {
        return Some("not_a_repository");
    }
    for (pattern, reason) in reason_patterns() {
        if !pattern.is_match(&diagnostics) {
            continue;
        }
        if *reason == "ref_not_found" && not_commit.is_match(&diagnostics) {
            continue;
        }
        return Some(reason);
    }
    None
}

pub fn failure_detail(reason: Option<&str>) -> &'static str {
    match reason {
        Some("push_rejected_by_remote") => {
            "The remote rejected the push. Push this branch from a terminal to see the server's message."
        }
        Some("push_rejected_non_fast_forward") => {
            "The remote has commits this branch doesn't have. Pull or rebase, then push again."
        }
        Some("config_locked") => {
            "Another Git process kept the repository's config locked. Wait for it to finish, then retry."
        }
        _ => "Git command exited with a non-zero status.",
    }
}

/// Options for [`exec`].
#[derive(Default, Clone)]
pub struct Opts {
    pub allow_non_zero_exit: bool,
    pub timeout_ms: Option<u64>,
    pub max_output_bytes: Option<usize>,
    pub stdin: Option<String>,
    pub env: Vec<(String, String)>,
    pub fallback_detail: Option<String>,
    pub append_truncation_marker: bool,
    pub stop_at_output_limit: bool,
    /// Receives each output line as it arrives (`progress` line callbacks).
    pub lines: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    /// Like `lines`, for stdout alone.
    pub stdout_lines: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    /// The caller has decided this command's hooks; otherwise none run where hooks are limited.
    pub hooks_decided: bool,
}

impl Opts {
    pub fn lenient() -> Self {
        Self {
            allow_non_zero_exit: true,
            ..Self::default()
        }
    }
}

/// `executeGit`: runs git, failing a non-zero exit with a classified `GitCommandError` unless
/// allowed.
pub async fn exec(
    operation: &str,
    cwd: &str,
    args: &[&str],
    opts: Opts,
) -> Result<process::Output, GitCommandError> {
    let mut env = opts.env.clone();
    let mut spawn_args = if opts.hooks_decided {
        Vec::new()
    } else {
        Box::pin(super::push::without_hooks(operation, cwd, &mut env)).await?
    };
    spawn_args.extend(args.iter().map(|a| (*a).to_owned()));
    let run = Run {
        unset_env: &[],
        operation,
        command: "git",
        args: spawn_args,
        cwd,
        stdin: opts.stdin.clone(),
        env,
        allow_non_zero_exit: true,
        timeout_ms: opts.timeout_ms,
        max_output_bytes: opts.max_output_bytes,
        append_truncation_marker: opts.append_truncation_marker,
        not_found_detail: None,
        host_language: true,
        stop_at_limit: opts.stop_at_output_limit,
        lines: opts.lines.clone(),
        stdout_lines: opts.stdout_lines.clone(),
        classify: None,
    };
    let result = process::run(run)
        .await
        .map_err(|error| GitCommandError::from_vcs(operation, cwd, args.len(), &error))?;
    if !opts.append_truncation_marker
        && let Some(length) = result.stdout_overflow_length
    {
        let max = opts.max_output_bytes.unwrap_or(1_000_000);
        return Err(GitCommandError {
            argument_count: Some(args.len()),
            output_length: Some(length),
            ..GitCommandError::new(
                operation,
                "git",
                cwd,
                format!("Git output exceeded {max} bytes and was truncated."),
            )
        });
    }
    if opts.allow_non_zero_exit || result.exit_code == 0 {
        return Ok(result);
    }
    let reason = classify_git_failure(&result.stderr);
    Err(GitCommandError {
        argument_count: Some(args.len()),
        exit_code: Some(result.exit_code),
        stdout_length: Some(js_len(&result.stdout)),
        stderr_length: Some(js_len(&result.stderr)),
        reason,
        ..GitCommandError::new(
            operation,
            "git",
            cwd,
            opts.fallback_detail
                .unwrap_or_else(|| failure_detail(reason).to_owned()),
        )
    })
}

pub async fn stdout(
    operation: &str,
    cwd: &str,
    args: &[&str],
    allow_non_zero: bool,
) -> Result<String, GitCommandError> {
    let opts = Opts {
        allow_non_zero_exit: allow_non_zero,
        ..Opts::default()
    };
    exec(operation, cwd, args, opts).await.map(|r| r.stdout)
}

/// `readConfigValue`.
pub async fn read_config_value(cwd: &str, key: &str) -> Option<String> {
    let value = stdout(
        "GitVcsDriver.readConfigValue",
        cwd,
        &["config", "--get", key],
        true,
    )
    .await
    .ok()?;
    let trimmed = trim_ascii(&value);
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

pub fn branch_base_config_key(branch: &str) -> String {
    format!("branch.{branch}.t3-merge-base")
}

pub async fn read_branch_base(cwd: &str, branch: &str) -> Option<String> {
    match read_config_value(cwd, &branch_base_config_key(branch)).await {
        Some(base) => Some(base),
        None => read_config_value(cwd, &format!("branch.{branch}.gh-merge-base")).await,
    }
}

pub async fn show_ref_exists(operation: &str, cwd: &str, full_ref: &str) -> bool {
    exec(
        operation,
        cwd,
        &["show-ref", "--verify", "--quiet", full_ref],
        Opts {
            timeout_ms: Some(5_000),
            ..Opts::lenient()
        },
    )
    .await
    .is_ok_and(|r| r.exit_code == 0)
}

pub async fn branch_exists(cwd: &str, name: &str) -> bool {
    show_ref_exists(
        "GitVcsDriver.branchExists",
        cwd,
        &format!("refs/heads/{name}"),
    )
    .await
}

pub async fn remote_branch_exists(cwd: &str, remote: &str, name: &str) -> bool {
    show_ref_exists(
        "GitVcsDriver.remoteBranchExists",
        cwd,
        &format!("refs/remotes/{remote}/{name}"),
    )
    .await
}

/// `parseRemoteNamesInGitOrder`.
pub fn parse_remote_names(stdout: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in stdout.split('\n') {
        let name = trim_ascii(line);
        if !name.is_empty() && !names.iter().any(|n: &String| n == name) {
            names.push(name.to_owned());
        }
    }
    names
}

pub async fn list_remote_names(cwd: &str, git_dir_args: &[&str]) -> Vec<String> {
    let mut args = git_dir_args.to_vec();
    args.push("remote");
    stdout("GitVcsDriver.listRemoteNames", cwd, &args, false)
        .await
        .map(|s| parse_remote_names(&s))
        .unwrap_or_default()
}

pub async fn has_any_remote(cwd: &str) -> bool {
    !list_remote_names(cwd, &[]).await.is_empty()
}

/// `findPrimaryRemoteName`: `origin` when it exists, else the first remote.
pub async fn find_primary_remote_name(cwd: &str) -> Option<String> {
    let names = list_remote_names(cwd, &[]).await;
    if names.is_empty() {
        return None;
    }
    let origin = exec(
        "GitVcsDriver.remoteExists",
        cwd,
        &["remote", "get-url", "--", "origin"],
        Opts::lenient(),
    )
    .await
    .is_ok_and(|r| r.exit_code == 0);
    if origin {
        return Some("origin".into());
    }
    names.into_iter().next()
}

fn parse_default_branch(value: &str, remote: &str) -> Option<String> {
    let trimmed = trim_ascii(value);
    let name = trimmed.strip_prefix(&format!("refs/remotes/{remote}/"))?;
    (!name.is_empty() && name != "HEAD").then(|| name.to_owned())
}

/// `resolveDefaultBranchName`.
pub async fn resolve_default_branch_name(
    cwd: &str,
    remote: &str,
    git_dir_args: &[&str],
) -> Option<String> {
    let head = format!("refs/remotes/{remote}/HEAD");
    let mut args = git_dir_args.to_vec();
    args.extend([
        "rev-parse",
        "--verify",
        "--quiet",
        "--symbolic-full-name",
        head.as_str(),
    ]);
    let result = exec(
        "GitVcsDriver.resolveDefaultBranchName",
        cwd,
        &args,
        Opts::lenient(),
    )
    .await
    .ok()?;
    if result.exit_code != 0 {
        return None;
    }
    parse_default_branch(&result.stdout, remote)
}

/// `resolvePrimaryDefaultBranchName`.
pub async fn resolve_primary_default_branch_name(cwd: &str) -> Option<String> {
    if let Some(origin) = resolve_default_branch_name(cwd, "origin", &[]).await {
        return Some(origin);
    }
    let names = list_remote_names(cwd, &[]).await;
    match names.first() {
        None => None,
        Some(_) if names.iter().any(|n| n == "origin") => None,
        Some(first) => resolve_default_branch_name(cwd, first, &[]).await,
    }
}

/// A base branch: the name shown (`baseRef`) and the full ref compared against.
#[derive(Debug, Clone, PartialEq)]
pub struct Base {
    pub base_ref: String,
    pub comparison_ref: String,
}

pub async fn resolve_comparison_base_ref(cwd: &str, base_ref: &str) -> Option<Base> {
    let comparison = if base_ref.starts_with("refs/heads/") || base_ref.starts_with("refs/remotes/")
    {
        base_ref.to_owned()
    } else if base_ref.contains('/') && !base_ref.starts_with("refs/") {
        format!("refs/remotes/{base_ref}")
    } else {
        return None;
    };
    exec(
        "GitVcsDriver.resolveComparisonBaseRef",
        cwd,
        &["show-ref", "--verify", "--quiet", &comparison],
        Opts::lenient(),
    )
    .await
    .ok()
    .filter(|r| r.exit_code == 0)
    .map(|_| Base {
        base_ref: base_ref.to_owned(),
        comparison_ref: comparison,
    })
}

async fn resolve_tracked_remote_base_ref(cwd: &str, name: &str) -> Option<Base> {
    let spec = format!("{name}@{{upstream}}");
    let result = exec(
        "GitVcsDriver.resolveTrackedRemoteBaseRef",
        cwd,
        &["rev-parse", "--symbolic-full-name", &spec],
        Opts::lenient(),
    )
    .await
    .ok()?;
    let comparison = trim_ascii(&result.stdout).to_owned();
    if result.exit_code != 0 || !comparison.starts_with("refs/remotes/") {
        return None;
    }
    Some(Base {
        base_ref: comparison["refs/remotes/".len()..].to_owned(),
        comparison_ref: comparison,
    })
}

/// `findBaseBranchForNoUpstream`.
pub async fn resolve_base_branch_for_no_upstream(
    cwd: &str,
    ref_name: &str,
    allow_remote_of_current: bool,
) -> Option<Base> {
    if let Some(configured) =
        read_config_value(cwd, &format!("branch.{ref_name}.t3-merge-base-ref")).await
        && (configured.starts_with("refs/heads/") || configured.starts_with("refs/remotes/"))
        && let Some(base) = resolve_comparison_base_ref(cwd, &configured).await
    {
        let short = configured
            .strip_prefix("refs/remotes/")
            .unwrap_or(&configured)
            .to_owned();
        let base_ref = if branch_exists(cwd, &short).await {
            configured.clone()
        } else {
            short
        };
        return Some(Base { base_ref, ..base });
    }
    let configured_branch = read_branch_base(cwd, ref_name).await.unwrap_or_default();
    let configured_base = resolve_comparison_base_ref(cwd, &configured_branch).await;
    if configured_base.is_some()
        && configured_branch.contains('/')
        && !configured_branch.starts_with("refs/")
        && branch_exists(cwd, &configured_branch).await
    {
        let comparison = format!("refs/heads/{configured_branch}");
        return Some(Base {
            base_ref: comparison.clone(),
            comparison_ref: comparison,
        });
    }
    if configured_base.is_some() {
        return configured_base;
    }
    if !configured_branch.is_empty()
        && configured_branch != ref_name
        && let Some(tracked) = resolve_tracked_remote_base_ref(cwd, &configured_branch).await
    {
        return Some(tracked);
    }
    let primary = find_primary_remote_name(cwd).await;
    let mut candidates: Vec<Option<String>> = vec![Some(configured_branch)];
    candidates.push(match &primary {
        Some(remote) => resolve_default_branch_name(cwd, remote, &[]).await,
        None => None,
    });
    candidates.extend(
        DEFAULT_BASE_BRANCH_CANDIDATES
            .iter()
            .map(|c| Some((*c).to_owned())),
    );
    for candidate in candidates.into_iter().flatten() {
        if candidate.is_empty() {
            continue;
        }
        let remote_prefix = primary
            .as_ref()
            .filter(|r| r.as_str() != "origin")
            .map(|r| format!("{r}/"));
        let normalized = if let Some(rest) = candidate.strip_prefix("origin/") {
            rest.to_owned()
        } else if let Some(rest) = remote_prefix
            .as_ref()
            .and_then(|p| candidate.strip_prefix(p.as_str()))
        {
            rest.to_owned()
        } else {
            candidate.clone()
        };
        if normalized.is_empty() {
            continue;
        }
        if normalized == ref_name {
            if allow_remote_of_current {
                if let Some(tracked) = resolve_tracked_remote_base_ref(cwd, ref_name).await {
                    return Some(tracked);
                }
                if let Some(remote) = &primary
                    && remote_branch_exists(cwd, remote, &normalized).await
                {
                    return Some(Base {
                        base_ref: format!("{remote}/{normalized}"),
                        comparison_ref: format!("refs/remotes/{remote}/{normalized}"),
                    });
                }
            }
            continue;
        }
        if let Some(remote) = &primary
            && remote_branch_exists(cwd, remote, &normalized).await
        {
            return Some(Base {
                base_ref: format!("{remote}/{normalized}"),
                comparison_ref: format!("refs/remotes/{remote}/{normalized}"),
            });
        }
        if branch_exists(cwd, &normalized).await {
            return Some(Base {
                base_ref: normalized.clone(),
                comparison_ref: format!("refs/heads/{normalized}"),
            });
        }
    }
    None
}

/// `computeAheadCountAgainstBase`.
pub async fn ahead_count_against_base(cwd: &str, ref_name: &str, head: &str) -> u64 {
    let Some(base) = resolve_base_branch_for_no_upstream(cwd, ref_name, false).await else {
        return 0;
    };
    let range = format!("{}..{head}", base.comparison_ref);
    match exec(
        "GitVcsDriver.computeAheadCountAgainstBase",
        cwd,
        &["rev-list", "--count", "--end-of-options", &range],
        Opts::lenient(),
    )
    .await
    {
        Ok(r) if r.exit_code == 0 => trim_ascii(&r.stdout).parse().unwrap_or(0),
        _ => 0,
    }
}

/// `resolveRepositoryPaths`: the common git dir (real path) and the worktree root.
#[derive(Debug, Clone)]
pub struct RepositoryPaths {
    pub git_common_dir: String,
    pub worktree_root: String,
}

pub async fn repository_paths(cwd: &str) -> Option<RepositoryPaths> {
    let result = exec(
        "GitVcsDriver.resolveRepositoryPaths",
        cwd,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
            "--show-toplevel",
        ],
        Opts::lenient(),
    )
    .await
    .ok()?;
    if result.exit_code != 0 {
        return None;
    }
    let fields: Vec<&str> = result.stdout.trim_end_matches('\n').split('\n').collect();
    let [common, root] = fields.as_slice() else {
        return None;
    };
    let common = std::fs::canonicalize(common)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| paths::normalize(common));
    Some(RepositoryPaths {
        git_common_dir: common,
        worktree_root: paths::normalize(root),
    })
}

/// `GitWorkflowService.currentBranch`.
pub async fn current_branch(cwd: &str) -> Result<Option<String>, GitCommandError> {
    if !std::path::Path::new(cwd).exists() {
        return Ok(None);
    }
    let result = exec(
        "GitWorkflowService.currentBranch",
        cwd,
        &["symbolic-ref", "--quiet", "HEAD"],
        Opts {
            timeout_ms: Some(5_000),
            ..Opts::lenient()
        },
    )
    .await?;
    match result.exit_code {
        0 => {
            let name = trim_ascii(&result.stdout);
            let name = name.strip_prefix("refs/heads/").unwrap_or(name);
            Ok((!name.is_empty()).then(|| name.to_owned()))
        }
        1 => Ok(None),
        // Not a repository.
        128 if is_non_repository_stderr(&result.stderr) => Ok(None),
        code => Err(GitCommandError {
            argument_count: Some(3),
            exit_code: Some(code),
            stdout_length: Some(js_len(&result.stdout)),
            stderr_length: Some(js_len(&result.stderr)),
            ..GitCommandError::new(
                "GitWorkflowService.currentBranch",
                "git symbolic-ref",
                cwd,
                "Failed to read the checked-out branch.",
            )
        }),
    }
}

/// `GitWorkflowService.repositoryRoot`.
pub async fn repository_root(cwd: &str) -> Option<String> {
    let result = exec(
        "GitVcsDriver.detectRepository",
        cwd,
        &["rev-parse", "--show-toplevel"],
        Opts::lenient(),
    )
    .await
    .ok()?;
    (result.exit_code == 0).then(|| result.stdout.trim_end_matches('\n').to_owned())
}

/// `GitWorkflowService.headPath`.
pub async fn head_path(cwd: &str) -> Option<String> {
    if !std::path::Path::new(cwd).exists() {
        return None;
    }
    let result = exec(
        "GitWorkflowService.headPath",
        cwd,
        &["rev-parse", "--path-format=absolute", "--git-path", "HEAD"],
        Opts::lenient(),
    )
    .await
    .ok()?;
    let path = result.stdout.trim();
    (result.exit_code == 0 && !path.is_empty()).then(|| path.to_owned())
}

/// `readWorktreeBranchPaths`: branch name to checkout path for every live worktree.
pub async fn worktree_branch_paths(
    git_common_dir: &str,
) -> Option<(HashMap<String, String>, String)> {
    let cwd = if paths::basename(git_common_dir) == ".git" {
        paths::dirname(git_common_dir)
    } else {
        git_common_dir.to_owned()
    };
    let result = super::git::worktree_list(
        "GitVcsDriver.readWorktreeBranchPaths",
        &cwd,
        &["--git-dir", git_common_dir],
        16 * 1024 * 1024,
    )
    .await
    .ok()?;
    if result.exit_code != 0 {
        return None;
    }
    let common = paths::normalize(&paths::resolve(&[git_common_dir]));
    let mut entries = Vec::new();
    for record in result.stdout.split("\0\0") {
        let mut worktree = None;
        let mut branch = None;
        for field in record.split('\0') {
            if let Some(path) = field.strip_prefix("worktree ") {
                worktree = Some(path.to_owned());
            } else if let Some(name) = field.strip_prefix("branch refs/heads/") {
                branch = Some(name.to_owned());
            }
        }
        if let (Some(path), Some(name)) = (worktree, branch) {
            let path = paths::normalize(&paths::resolve(&[&path]));
            if path != common && std::fs::metadata(&path).is_ok() {
                entries.push((name, path));
            }
        }
    }
    let mut stamp: Vec<String> = entries
        .iter()
        .map(|(n, p)| json!([n, p]).to_string())
        .collect();
    stamp.sort();
    Some((entries.into_iter().collect(), stamp.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_git_failures_like_ts() {
        assert_eq!(
            classify_git_failure("fatal: a branch named 'x' already exists"),
            Some("branch_already_exists")
        );
        assert_eq!(
            classify_git_failure(
                "error: pathspec 'nope' did not match any file(s) known to git\nfatal: invalid reference: nope"
            ),
            Some("ref_not_found")
        );
        assert_eq!(classify_git_failure("hint: nothing"), None);
        assert_eq!(
            classify_git_failure("fatal: not a git repository"),
            Some("not_a_repository")
        );
    }

    #[test]
    fn parses_default_branch_refs() {
        assert_eq!(
            parse_default_branch("refs/remotes/origin/main\n", "origin").as_deref(),
            Some("main")
        );
        assert_eq!(
            parse_default_branch("refs/remotes/origin/HEAD", "origin"),
            None
        );
    }
}
