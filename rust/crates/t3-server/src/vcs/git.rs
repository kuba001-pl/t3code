//! Git reads shared by several services (`apps/server/src/vcs/GitVcsDriverCore.ts`).

use super::driver::{self, GitCommandError, Opts};
use super::process::{self, Run, VcsError};
use crate::workspace::paths;

const REF_SNAPSHOT_MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

/// `executeWorktreeList`: `git worktree list --porcelain -z`, falling back to lines for Git older
/// than 2.36.
pub async fn worktree_list(
    operation: &str,
    cwd: &str,
    git_args: &[&str],
    max: usize,
) -> Result<process::Output, VcsError> {
    let mut args: Vec<&str> = git_args.to_vec();
    args.extend(["worktree", "list", "--porcelain"]);
    let mut with_z = args.clone();
    with_z.push("-z");
    let result = process::run(Run {
        append_truncation_marker: true,
        ..Run::git(operation, cwd, &with_z)
            .allow_non_zero()
            .max_output(max)
    })
    .await?;
    if result.exit_code == 0 {
        return Ok(result);
    }
    let mut lines = process::run(Run {
        append_truncation_marker: true,
        ..Run::git(operation, cwd, &args).max_output(max)
    })
    .await?;
    lines.stdout = lines.stdout.replace('\n', "\0");
    Ok(lines)
}

/// `readGitCommonDir`: the absolute common git dir, or `None` outside a repository.
pub async fn read_git_common_dir(cwd: &str) -> Option<String> {
    let result = process::run(
        Run::git(
            "GitVcsDriver.resolveGitCommonDir",
            cwd,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .allow_non_zero()
        .timeout(5_000),
    )
    .await
    .ok()?;
    if result.exit_code != 0 {
        return None;
    }
    let dir = result.stdout.trim_end_matches('\n');
    (!dir.is_empty()).then(|| paths::resolve(&[cwd, dir]))
}

/// `pruneWorktrees`.
pub async fn prune_worktrees(cwd: &str) -> Result<(), GitCommandError> {
    driver::exec(
        "GitVcsDriver.pruneWorktrees",
        cwd,
        &["worktree", "prune"],
        Opts {
            timeout_ms: Some(15_000),
            fallback_detail: Some("git worktree prune failed".into()),
            ..Opts::default()
        },
    )
    .await
    .map(|_| ())
}

/// `GitVcsDriver.listWorktreePaths`: registered worktrees that still are checkouts of this
/// repository.
pub async fn list_worktree_paths(cwd: &str) -> Result<Vec<String>, VcsError> {
    let result = worktree_list(
        "GitVcsDriver.listWorktreePaths",
        cwd,
        &[],
        REF_SNAPSHOT_MAX_OUTPUT_BYTES,
    )
    .await?;
    if result.stdout_truncated {
        return Ok(Vec::new());
    }
    let candidates: Vec<String> = result
        .stdout
        .split("\0\0")
        .filter_map(|record| {
            let mut fields = record.split('\0');
            let header = fields.next()?;
            let worktree = header.strip_prefix("worktree ")?;
            if fields.any(|f| f == "bare" || f == "prunable" || f.starts_with("prunable ")) {
                return None;
            }
            paths::is_absolute(worktree).then(|| paths::normalize(worktree))
        })
        .collect();
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let Some(common_dir) = read_git_common_dir(cwd).await else {
        return Ok(Vec::new());
    };
    let mut valid = Vec::new();
    for worktree in candidates {
        let Ok(physical) = std::fs::canonicalize(&worktree) else {
            continue;
        };
        let physical = physical.to_string_lossy().into_owned();
        let Ok(probe) = process::run(
            Run::git(
                "GitVcsDriver.validateWorktreePath",
                &physical,
                &[
                    "rev-parse",
                    "--is-inside-git-dir",
                    "--is-inside-work-tree",
                    "--show-toplevel",
                ],
            )
            .allow_non_zero()
            .timeout(5_000),
        )
        .await
        else {
            continue;
        };
        let prefix = "false\ntrue\n";
        if probe.exit_code != 0 || probe.stdout_truncated || !probe.stdout.starts_with(prefix) {
            continue;
        }
        let root = probe.stdout[prefix.len()..].trim_end_matches('\n');
        if !paths::is_absolute(root) {
            continue;
        }
        let Ok(physical_root) = std::fs::canonicalize(root) else {
            continue;
        };
        if !paths::relative(&physical_root.to_string_lossy(), &physical).is_empty() {
            continue;
        }
        match read_git_common_dir(&physical).await {
            Some(candidate) if paths::relative(&common_dir, &candidate).is_empty() => {
                valid.push(worktree);
            }
            _ => {}
        }
    }
    Ok(valid)
}
