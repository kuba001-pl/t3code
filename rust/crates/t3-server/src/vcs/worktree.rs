//! The git reads and writes a new worktree thread needs (`GitVcsDriverCore.ts`:
//! `resolveWorktreeBaseRemote`, `fetchWorktreeBaseCommit`, `renameBranch`, `resolveBranchBase`;
//! `GitWorkflowService.ts`: `hasCommit`, `hasRefNamed`).

use super::driver::{self, GitCommandError, Opts, trim_ascii};

/// `hasCommit`: whether `ref^{commit}` resolves.
pub async fn has_commit(cwd: &str, ref_name: &str) -> Result<bool, GitCommandError> {
    let operation = "GitWorkflowService.hasCommit";
    let target = format!("{ref_name}^{{commit}}");
    let args = ["rev-parse", "--verify", &target];
    let result = driver::exec(operation, cwd, &args, Opts::lenient()).await?;
    if result.exit_code != 0 && result.stderr.contains("not a git repository") {
        let detail = "Failed to resolve the VCS driver for this Git command.";
        return Err(GitCommandError::new(operation, "vcs-route", cwd, detail));
    }
    Ok(result.exit_code == 0)
}

/// `GitVcsDriver.resolveCommit`: the commit `revision` names.
pub async fn resolve_commit(cwd: &str, revision: &str) -> Result<String, GitCommandError> {
    let target = format!("{revision}^{{commit}}");
    driver::stdout(
        "GitVcsDriver.resolveCommit",
        cwd,
        &["rev-parse", "--verify", &target],
        false,
    )
    .await
    .map(|stdout| stdout.trim().to_owned())
}

/// `hasRefNamed`: any ref whose path ends with this name.
pub async fn has_ref_named(cwd: &str, ref_name: &str) -> Result<bool, GitCommandError> {
    if ref_name.contains(['*', '?', '[', '\\']) {
        return Ok(false);
    }
    let pattern = format!("refs/**/{ref_name}");
    driver::stdout(
        "GitWorkflowService.hasRefNamed",
        cwd,
        &["for-each-ref", "--count=1", "--format=%(refname)", &pattern],
        false,
    )
    .await
    .map(|stdout| !stdout.trim().is_empty())
}

/// `listLocalBranchNames`.
pub async fn list_local_branch_names(cwd: &str) -> Result<Vec<String>, GitCommandError> {
    driver::stdout(
        "GitVcsDriver.listLocalBranchNames",
        cwd,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads/"],
        false,
    )
    .await
    .map(|stdout| {
        stdout
            .lines()
            .map(|line| line.trim().to_owned())
            .filter(|line| !line.is_empty())
            .collect()
    })
}

/// `resolvePrimaryRemoteName`: the primary remote, failing when there is none.
pub async fn resolve_primary_remote_name(cwd: &str) -> Result<String, GitCommandError> {
    driver::find_primary_remote_name(cwd).await.ok_or_else(|| {
        GitCommandError::new(
            "GitVcsDriver.resolvePrimaryRemoteName",
            "git",
            cwd,
            "No git remote is configured for this repository.",
        )
    })
}

/// A remote branch a worktree can start from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteBase {
    pub remote_name: String,
    pub branch_name: String,
}

/// `parseRemoteRefWithRemoteNames` (longest remote names first).
fn parse_remote_ref(ref_name: &str, remote_names: &[String]) -> Option<RemoteBase> {
    let trimmed = trim_ascii(ref_name);
    for remote in remote_names {
        if let Some(branch) = trimmed.strip_prefix(&format!("{remote}/")) {
            if branch.is_empty() {
                return None;
            }
            return Some(RemoteBase {
                remote_name: remote.clone(),
                branch_name: branch.to_owned(),
            });
        }
    }
    None
}

fn sorted_remotes(mut names: Vec<String>) -> Vec<String> {
    names.sort_by_key(|name| std::cmp::Reverse(name.encode_utf16().count()));
    names
}

/// `resolveWorktreeBaseRemote`: the remote branch a base ref follows, if any.
pub async fn resolve_worktree_base_remote(
    cwd: &str,
    ref_name: &str,
) -> Result<Option<RemoteBase>, GitCommandError> {
    let remote_names = sorted_remotes(driver::list_remote_names(cwd, &[]).await);
    let local_ref = format!("refs/heads/{ref_name}");
    let listing = driver::stdout(
        "GitVcsDriver.resolveWorktreeBaseRemote",
        cwd,
        &[
            "for-each-ref",
            "--format=%(refname)\t%(upstream:remotename)\t%(upstream:remoteref)",
            &local_ref,
        ],
        false,
    )
    .await?;
    let local = listing
        .split('\n')
        .map(|line| line.split('\t').collect::<Vec<_>>())
        .find(|fields| fields.first() == Some(&local_ref.as_str()));
    let target = match local {
        Some(fields) => {
            let remote = fields.get(1).copied().unwrap_or_default();
            let merge = fields.get(2).copied().unwrap_or_default();
            match merge.strip_prefix("refs/heads/") {
                Some(branch) if remote_names.iter().any(|name| name == remote) => {
                    Some(RemoteBase {
                        remote_name: remote.to_owned(),
                        branch_name: branch.to_owned(),
                    })
                }
                _ => None,
            }
        }
        None => parse_remote_ref(ref_name, &remote_names),
    };
    let target = target.unwrap_or_else(|| RemoteBase {
        remote_name: "origin".into(),
        branch_name: ref_name.to_owned(),
    });
    let branch = &target.branch_name;
    let revision_like = branch
        .chars()
        .any(|c| c <= ' ' || c == '\x7f' || "~^:?*[\\".contains(c))
        || branch.contains("..")
        || branch.contains("@{");
    Ok((remote_names.contains(&target.remote_name)
        && branch != "HEAD"
        && !branch.starts_with('-')
        && !revision_like)
        .then_some(target))
}

/// `fetchRemote` for one branch: false when the remote has no such branch.
async fn fetch_remote_branch(
    cwd: &str,
    remote: &str,
    branch: &str,
) -> Result<bool, GitCommandError> {
    let refspec = format!("+refs/heads/{branch}:refs/remotes/{remote}/{branch}");
    let args = [
        "fetch",
        "--quiet",
        "--no-tags",
        "--",
        remote,
        refspec.as_str(),
    ];
    let run = || {
        driver::exec(
            "GitVcsDriver.fetchRemote",
            cwd,
            &args,
            Opts {
                timeout_ms: Some(120_000),
                env: vec![("GIT_TERMINAL_PROMPT".into(), "0".into())],
                ..Opts::lenient()
            },
        )
    };
    let mut result = run().await?;
    if result.exit_code != 0 && result.stderr.contains(".lock") {
        result = run().await?;
    }
    if result.exit_code == 0 {
        return Ok(true);
    }
    if result
        .stderr
        .lines()
        .any(|line| line == format!("fatal: couldn't find remote ref refs/heads/{branch}"))
    {
        return Ok(false);
    }
    Err(GitCommandError {
        argument_count: Some(args.len()),
        exit_code: Some(result.exit_code),
        stdout_length: Some(driver::js_len(&result.stdout)),
        stderr_length: Some(driver::js_len(&result.stderr)),
        ..GitCommandError::new(
            "GitVcsDriver.fetchRemote",
            "git",
            cwd,
            crate::vcs::refs::fetch_failure_detail(&result.stderr)
                .map_or_else(|| format!("git fetch {remote} failed"), str::to_owned),
        )
    })
}

/// A fetched base: its commit and `<remote>/<branch>`.
#[derive(Debug, Clone)]
pub struct FetchedBase {
    pub commit_sha: String,
    pub remote_ref_name: String,
}

/// `fetchWorktreeBaseCommit`.
pub async fn fetch_worktree_base_commit(
    cwd: &str,
    remote: &RemoteBase,
) -> Result<Option<FetchedBase>, GitCommandError> {
    let remote_ref_name = format!("{}/{}", remote.remote_name, remote.branch_name);
    if !fetch_remote_branch(cwd, &remote.remote_name, &remote.branch_name).await? {
        return Ok(None);
    }
    let target = format!("refs/remotes/{remote_ref_name}^{{commit}}");
    let resolved = driver::exec(
        "GitVcsDriver.fetchWorktreeBaseCommit",
        cwd,
        &["rev-parse", "--verify", "--quiet", &target],
        Opts::lenient(),
    )
    .await?;
    Ok((resolved.exit_code == 0).then(|| FetchedBase {
        commit_sha: resolved.stdout.trim().to_owned(),
        remote_ref_name,
    }))
}

/// `resolveBranchBase`: the branch a new branch's base config names, and the full base ref.
pub async fn resolve_branch_base(cwd: &str, ref_name: &str) -> Option<(String, String)> {
    let result = driver::exec(
        "GitVcsDriver.resolveBranchName.resolveRef",
        cwd,
        &[
            "rev-parse",
            "--symbolic-full-name",
            "--verify",
            "--end-of-options",
            ref_name,
        ],
        Opts::lenient(),
    )
    .await
    .ok()?;
    if result.exit_code != 0 {
        if driver::is_non_repository_stderr(&result.stderr)
            || ref_name == "HEAD"
            || ref_name == "@"
            || ref_name.starts_with("refs/")
        {
            return None;
        }
        let remote = driver::find_primary_remote_name(cwd).await?;
        return driver::remote_branch_exists(cwd, &remote, ref_name)
            .await
            .then(|| {
                (
                    format!("refs/remotes/{remote}/{ref_name}"),
                    ref_name.to_owned(),
                )
            });
    }
    let full = trim_ascii(&result.stdout).to_owned();
    if let Some(branch) = full.strip_prefix("refs/heads/") {
        return Some((full.clone(), branch.to_owned()));
    }
    let remote_ref = full.strip_prefix("refs/remotes/")?;
    let remotes = sorted_remotes(driver::list_remote_names(cwd, &[]).await);
    let parsed = parse_remote_ref(remote_ref, &remotes)?;
    Some((full.clone(), parsed.branch_name))
}

/// `resolveAvailableBranchName`: the requested name, flattened under an existing parent ref and
/// suffixed past taken names.
pub async fn resolve_available_branch_name(
    cwd: &str,
    requested: &str,
) -> Result<String, GitCommandError> {
    let listing = driver::exec(
        "GitVcsDriver.resolveAvailableBranchName",
        cwd,
        &["for-each-ref", "--format=%(refname:strip=2)", "refs/heads/"],
        Opts {
            max_output_bytes: Some(16 * 1024 * 1024),
            ..Opts::default()
        },
    )
    .await?
    .stdout;
    Ok(available_branch_name(&listing, requested))
}

fn available_branch_name(listing: &str, requested: &str) -> String {
    let branches: std::collections::HashSet<String> = listing
        .split('\n')
        .filter(|name| !name.is_empty())
        .map(str::to_lowercase)
        .collect();
    let mut blocked = branches.clone();
    for branch in &branches {
        let segments: Vec<&str> = branch.split('/').collect();
        for index in 1..segments.len() {
            blocked.insert(segments[..index].join("/"));
        }
    }
    let segments: Vec<&str> = requested.split('/').collect();
    let blocked_by_parent = (1..segments.len())
        .any(|index| branches.contains(&segments[..index].join("/").to_lowercase()));
    let desired = if blocked_by_parent {
        segments.join("-")
    } else {
        requested.to_owned()
    };
    if !blocked.contains(&desired.to_lowercase()) {
        return desired;
    }
    (1..)
        .map(|suffix| format!("{desired}-{suffix}"))
        .find(|candidate| !blocked.contains(&candidate.to_lowercase()))
        .unwrap_or(desired)
}

/// `renameBranch`: renames to the requested name, or the first free variant of it.
pub async fn rename_branch(
    cwd: &str,
    old_branch: &str,
    new_branch: &str,
    exact_name: bool,
) -> Result<String, GitCommandError> {
    if old_branch == new_branch {
        return Ok(new_branch.to_owned());
    }
    let target = if exact_name {
        new_branch.to_owned()
    } else {
        resolve_available_branch_name(cwd, new_branch).await?
    };
    let renamed = driver::exec(
        "GitVcsDriver.renameBranch",
        cwd,
        &["branch", "-m", "--", old_branch, &target],
        Opts {
            timeout_ms: Some(10_000),
            fallback_detail: Some("git branch rename failed".into()),
            ..Opts::default()
        },
    )
    .await;
    if let Err(error) = renamed {
        // Git exits non-zero after moving the ref when it cannot rewrite the locked config.
        if driver::branch_exists(cwd, old_branch).await
            || !driver::branch_exists(cwd, &target).await
        {
            return Err(error);
        }
    }
    Ok(target)
}

/// `deleteLocalBranch`.
pub async fn delete_local_branch(
    cwd: &str,
    ref_name: &str,
    force: bool,
) -> Result<(), GitCommandError> {
    driver::exec(
        "GitVcsDriver.deleteLocalBranch",
        cwd,
        &["branch", if force { "-D" } else { "-d" }, "--", ref_name],
        Opts {
            timeout_ms: Some(10_000),
            fallback_detail: Some("git branch delete failed".into()),
            ..Opts::default()
        },
    )
    .await
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn available_branch_names_follow_t3() {
        assert_eq!(available_branch_name("main\n", "t3/fix"), "t3/fix");
        assert_eq!(
            available_branch_name("main\nt3/fix\n", "t3/fix"),
            "t3/fix-1"
        );
        assert_eq!(available_branch_name("t3\n", "t3/fix"), "t3-fix");
        assert_eq!(
            available_branch_name("t3/fix/child\n", "t3/fix"),
            "t3/fix-1"
        );
        assert_eq!(
            available_branch_name("T3/Fix\nt3/fix-1\n", "t3/fix"),
            "t3/fix-2"
        );
    }

    #[test]
    fn remote_refs_take_the_longest_remote() {
        let remotes = sorted_remotes(vec!["origin".into(), "origin/fork".into()]);
        assert_eq!(
            parse_remote_ref("origin/fork/main", &remotes),
            Some(RemoteBase {
                remote_name: "origin/fork".into(),
                branch_name: "main".into()
            })
        );
        assert_eq!(parse_remote_ref("origin/", &remotes), None);
    }
}
