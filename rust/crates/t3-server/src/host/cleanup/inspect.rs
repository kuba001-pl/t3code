//! What Git says about a worktree before cleanup may delete it: its branch, the changes in it
//! (those Git hides included), and its submodules.

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;

use super::measure::{read_dir_sorted, submodule_paths};
use super::rules::{KeepWhen, Rules};
use super::{Fault, exists, first_line};
use crate::vcs::driver::{self, GitCommandError, Opts};
use crate::vcs::process::Output;
use crate::vcs::worktree_removal::{self, Run};
use crate::workspace::paths;

fn marked(max: usize) -> Opts {
    Opts {
        max_output_bytes: Some(max),
        append_truncation_marker: true,
        ..Opts::default()
    }
}

/// `inside`: below `root`, and not `root` itself. Both are resolved paths.
pub fn inside(root: &str, target: &str) -> bool {
    target != root && paths::is_within_root(target, root)
}

fn command_failed(stderr: &str) -> String {
    let line: String = first_line(stderr.trim()).chars().take(1000).collect();
    if line.is_empty() {
        "command failed".into()
    } else {
        line
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Branch {
    Same,
    Changed,
    /// A detached HEAD on no branch, which only a merged pull request can hold.
    Detached,
}

/// `branchChanged`. Without a `branch`, any will do. `merged_head` is the commit a merged pull request was found to hold.
pub async fn branch_changed(
    cwd: &str,
    branch: Option<&str>,
    merged_head: Option<&str>,
) -> Result<Branch, Fault> {
    const OPERATION: &str = "StorageCleanup.branchChanged";
    let failure = |detail: String| Fault::from(GitCommandError::new(OPERATION, "git", cwd, detail));
    // `None` for a missing or non-repository cwd; untranslated diagnostics are matched.
    let read = async |args: &[&str], allowed: Option<i32>| -> Result<Option<Output>, Fault> {
        let result = driver::exec(
            OPERATION,
            cwd,
            args,
            Opts {
                env: vec![("LC_ALL".into(), "C".into())],
                ..Opts::lenient()
            },
        )
        .await;
        let result = match result {
            Ok(result) => result,
            Err(error) if exists(cwd)? => return Err(error.into()),
            Err(_) => return Ok(None),
        };
        if result.exit_code == 0 || Some(result.exit_code) == allowed {
            return Ok(Some(result));
        }
        if driver::is_non_repository_stderr(&result.stderr) {
            return Ok(None);
        }
        Err(failure(command_failed(&result.stderr)))
    };
    let Some(index) = read(&["rev-parse", "--git-path", "index"], None).await? else {
        return Ok(Branch::Changed);
    };
    if exists(&format!(
        "{}.lock",
        paths::resolve(&[cwd, index.stdout.trim()])
    ))? {
        return Err(failure(
            "Git index is locked. Status will resume when the index lock is removed.".into(),
        ));
    }
    // Detached HEAD exits 1; full refs avoid shortening when a tag shares the branch name.
    let Some(head) = read(&["symbolic-ref", "--quiet", "HEAD"], Some(1)).await? else {
        return Ok(Branch::Changed);
    };
    // Removal keeps branches but drops a detached HEAD, so only commits held elsewhere are safe.
    if head.exit_code != 0 {
        // A paused rebase, merge or bisect would lose its progress (and any autostash).
        let mut args = vec!["rev-parse"];
        for state in [
            "rebase-merge",
            "rebase-apply",
            "MERGE_HEAD",
            "MERGE_AUTOSTASH",
            "BISECT_LOG",
        ] {
            args.extend(["--git-path", state]);
        }
        let Some(operations) = read(&args, None).await? else {
            return Ok(Branch::Changed);
        };
        for state in operations.stdout.trim().lines() {
            if exists(&paths::resolve(&[cwd, state]))? {
                return Ok(Branch::Changed);
            }
        }
        let unreachable = [
            "rev-list",
            "--max-count=1",
            "HEAD",
            "--not",
            "--branches",
            "--remotes",
        ];
        let Some(unreachable) = read(&unreachable, None).await? else {
            return Ok(Branch::Changed);
        };
        // The first commit listed is HEAD itself: a reachable HEAD has no unreachable ancestor.
        let detached = unreachable.stdout.trim();
        return Ok(if detached.is_empty() || Some(detached) == merged_head {
            Branch::Same
        } else {
            Branch::Detached
        });
    }
    let name = driver::trim_ascii(&head.stdout).strip_prefix("refs/heads/");
    Ok(if branch.is_none() || name == branch {
        Branch::Same
    } else {
        Branch::Changed
    })
}

struct Flagged {
    mode: String,
    id: String,
    file: String,
}

/// `hiddenTrackedChange`: Git status and non-forced worktree removal both skip assume-unchanged
/// and skip-worktree files.
async fn hidden_tracked_change(cwd: &str) -> Result<Option<String>, Fault> {
    const OPERATION: &str = "StorageCleanup.hiddenTrackedChanges";
    let inspect = async |args: &[&str], stdin: Option<String>| {
        driver::exec(
            OPERATION,
            cwd,
            args,
            Opts {
                stdin,
                max_output_bytes: Some(1024 * 1024),
                ..Opts::default()
            },
        )
        .await
        .map(|output| output.stdout)
    };
    let sparse = inspect(
        &[
            "config",
            "--type=bool",
            "--default=false",
            "core.sparseCheckout",
        ],
        None,
    )
    .await?;
    // Sparse checkouts flag every file outside the cone; Git 2.37+ unflags those it finds on disk.
    let sparse = sparse.trim() == "true";
    static ENTRY: OnceLock<Regex> = OnceLock::new();
    let entry =
        ENTRY.get_or_init(|| Regex::new(r"(?s)^(\S) (\d+) ([0-9a-f]+) \d\t(.*)$").expect("valid"));
    let (lines, mut received) = tokio::sync::mpsc::unbounded_channel::<String>();
    let list = async {
        let opts = Opts {
            stdout_lines: Some(lines),
            ..marked(64 * 1024)
        };
        let args = ["-c", "core.quotePath=false", "ls-files", "-s", "-v"];
        driver::exec(OPERATION, cwd, &args, opts).await
    };
    let collect = async {
        let mut flagged: Vec<Flagged> = Vec::new();
        let mut overflow = false;
        while let Some(line) = received.recv().await {
            let Some(found) = entry.captures(&line) else {
                continue;
            };
            let hidden = match found[1].as_bytes() {
                [b'a'..=b'z'] => true,
                b"S" => !sparse,
                _ => false,
            };
            if !hidden || &found[2] == "160000" {
                continue;
            }
            if flagged.len() < 10_000 {
                flagged.push(Flagged {
                    mode: found[2].to_owned(),
                    id: found[3].to_owned(),
                    file: found[4].to_owned(),
                });
            } else {
                overflow = true;
            }
        }
        (flagged, overflow)
    };
    let (listed, (flagged, overflow)) = tokio::join!(list, collect);
    listed?;
    if overflow {
        return Ok(Some(
            "hidden tracked files exceed the inspection limit".into(),
        ));
    }
    let reason = |file: &str| {
        Ok(Some(format!(
            "has uncommitted changes hidden from git status ({file})"
        )))
    };
    // Quoted names (control characters, quotes, backslashes) and names that are not valid UTF-8
    // decode to text that is not the path on disk.
    if let Some(unreadable) = flagged
        .iter()
        .find(|entry| entry.file.starts_with('"') || entry.file.contains('\u{FFFD}'))
    {
        return reason(&unreadable.file);
    }
    let mut files: Vec<&Flagged> = Vec::new();
    // Without core.symlinks a tracked link is a regular file holding its target, compared
    // unfiltered.
    let mut link_files: Vec<&Flagged> = Vec::new();
    for entry in &flagged {
        let path = paths::join(&[cwd, &entry.file]);
        let missing = |error: &std::io::Error| {
            matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            )
        };
        match std::fs::read_link(&path) {
            Ok(target) => {
                // Hashing a link's path would hash the file it points to.
                let target = target.to_string_lossy().into_owned();
                if entry.mode != "120000"
                    || inspect(&["hash-object", "--stdin"], Some(target))
                        .await?
                        .trim()
                        != entry.id
                {
                    return reason(&entry.file);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {
                match std::fs::metadata(&path) {
                    Ok(info) if info.is_file() && entry.mode == "120000" => link_files.push(entry),
                    Ok(info) if info.is_file() => files.push(entry),
                    Ok(_) => return reason(&entry.file),
                    Err(error) if missing(&error) => {}
                    Err(error) => return Err(Fault::io(&error, "stat", &path)),
                }
            }
            Err(error) if missing(&error) => {}
            Err(error) => return Err(Fault::io(&error, "readLink", &path)),
        }
    }
    for (entries, args) in [
        (&files, &["hash-object", "--stdin-paths"][..]),
        (
            &link_files,
            &["hash-object", "--no-filters", "--stdin-paths"][..],
        ),
    ] {
        if entries.is_empty() {
            continue;
        }
        let names: String = entries.iter().map(|e| format!("{}\n", e.file)).collect();
        let ids = inspect(args, Some(names)).await?;
        let mut ids = ids.split('\n');
        if let Some(changed) = entries.iter().find(|entry| ids.next() != Some(&entry.id)) {
            return reason(&changed.file);
        }
    }
    Ok(None)
}

/// `localChangesReason`. `nested`: checkouts inspected on their own, whose gitlink may differ on
/// disk.
pub async fn local_changes(
    cwd: &str,
    rules: &Rules,
    nested: &[String],
) -> Result<Option<String>, Fault> {
    let status = driver::exec(
        "StorageCleanup.localChanges",
        cwd,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--ignore-submodules=none",
            if rules.keep_when == KeepWhen::TrackedChanges {
                "--untracked-files=no"
            } else {
                "--untracked-files=normal"
            },
        ],
        marked(64 * 1024),
    )
    .await?;
    if status.stdout_truncated {
        return Ok(Some("local changes exceed the inspection limit".into()));
    }
    let mut records = status
        .stdout
        .split('\0')
        .filter(|record| !record.is_empty());
    let mut count = 0;
    while let Some(record) = records.next() {
        if record.starts_with(' ')
            && let Some(path) = record.get(3..)
            && nested.iter().any(|checkout| checkout == path)
        {
            continue;
        }
        count += 1;
        // A rename or copy is followed by the path it came from.
        if record
            .chars()
            .take(2)
            .any(|state| matches!(state, 'R' | 'C'))
        {
            records.next();
        }
    }
    if count > 0 {
        let noun = if count == 1 { "file" } else { "files" };
        return Ok(Some(format!("has uncommitted changes ({count} {noun})")));
    }
    if let Some(hidden) = hidden_tracked_change(cwd).await? {
        return Ok(Some(hidden));
    }
    if rules.keep_when != KeepWhen::AnyLocalFiles {
        return Ok(None);
    }
    let (lines, mut received) = tokio::sync::mpsc::unbounded_channel::<String>();
    let list = driver::exec(
        "StorageCleanup.ignoredFiles",
        cwd,
        &[
            "-c",
            "core.quotePath=false",
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ],
        Opts {
            stdout_lines: Some(lines),
            ..marked(64 * 1024)
        },
    );
    let first = async {
        while let Some(line) = received.recv().await {
            let entry = crate::forge::pr_diff::unquote(&line);
            let modules = entry == "node_modules/" || entry.ends_with("/node_modules/");
            if !entry.is_empty() && !modules {
                return Some(entry);
            }
        }
        None
    };
    // The first file decides, so the listing stops there.
    let (list, first) = (std::pin::pin!(list), std::pin::pin!(first));
    let found = match futures_util::future::select(first, list).await {
        futures_util::future::Either::Left((Some(file), _)) => Some(file),
        futures_util::future::Either::Left((None, list)) => {
            list.await?;
            None
        }
        futures_util::future::Either::Right((listed, first)) => match first.await {
            Some(file) => Some(file),
            None => {
                listed?;
                None
            }
        },
    };
    Ok(found.map(|file| format!("has ignored files ({file})")))
}

/// `nestedGitlinksOnly`: Git removes a worktree whose nested checkout's gitlink is gone only with
/// force. Force only then: status cannot see files inside any other gitlink directory.
pub async fn nested_gitlinks_only(cwd: &str, nested: &[String]) -> Result<bool, Fault> {
    if nested.is_empty() {
        return Ok(false);
    }
    let index = driver::exec(
        "StorageCleanup.nestedGitlinks",
        cwd,
        &["ls-files", "--stage", "-z"],
        marked(16 * 1024 * 1024),
    )
    .await?;
    if index.stdout_truncated {
        return Ok(false);
    }
    let mut found = false;
    let links = index.stdout.split('\0');
    for entry in links.filter(|entry| entry.starts_with("160000 ")) {
        let file = entry.split_once('\t').map_or(entry, |(_, file)| file);
        if nested.iter().any(|checkout| checkout == file) {
            found = true;
        } else if exists(&paths::join(&[cwd, file]))? {
            return Ok(false);
        }
    }
    Ok(found)
}

/// Whether removing the worktree needs force, or why its submodules keep it.
pub enum Submodules {
    Remove { force: bool },
    Keep(String),
}

/// `submoduleRemoval`.
pub async fn submodule_removal(cwd: &str, rules: &Rules) -> Submodules {
    match read_submodules(cwd, rules).await {
        Ok(found) => found,
        Err(_) => Submodules::Keep("submodules could not be inspected".into()),
    }
}

async fn read_submodules(cwd: &str, rules: &Rules) -> Result<Submodules, Fault> {
    const OPERATION: &str = "StorageCleanup.submodules";
    let exceeded = || {
        Ok(Submodules::Keep(
            "submodule inspection exceeded the limit".into(),
        ))
    };
    // `None` when the output was cut.
    let inspect = async |args: &[&str], max: usize| -> Result<Option<String>, Fault> {
        let output = driver::exec(OPERATION, cwd, args, marked(max)).await?;
        Ok((!output.stdout_truncated && !output.stderr_truncated).then_some(output.stdout))
    };
    let line = |text: String| text.strip_suffix('\n').map_or(text.clone(), str::to_owned);
    const SMALL: usize = 64 * 1024;
    let Some(admin) = inspect(&["rev-parse", "--absolute-git-dir"], SMALL).await? else {
        return exceeded();
    };
    let modules = paths::join(&[&line(admin), "modules"]);
    let stored = exists(&modules)?;
    if !stored && !exists(&paths::join(&[cwd, ".gitmodules"]))? {
        return Ok(Submodules::Remove { force: false });
    }
    let Some(submodules) = submodule_paths(OPERATION, cwd).await? else {
        return exceeded();
    };
    let mut pending = vec![modules];
    for submodule in &submodules {
        let args = ["-C", submodule, "rev-parse", "--absolute-git-dir"];
        let Some(directory) = inspect(&args, SMALL).await? else {
            return exceeded();
        };
        pending.push(line(directory));
    }
    let mut visited = HashSet::new();
    while let Some(directory) = pending.pop() {
        if !exists(&directory)? {
            continue;
        }
        let canonical = std::fs::canonicalize(&directory)
            .map_err(|error| Fault::io(&error, "realPath", &directory))?;
        if !visited.insert(canonical) {
            continue;
        }
        if visited.len() > 10_000 {
            return exceeded();
        }
        let info =
            std::fs::metadata(&directory).map_err(|error| Fault::io(&error, "stat", &directory))?;
        if !info.is_dir() {
            return Ok(Submodules::Keep(
                "submodule repository could not be inspected".into(),
            ));
        }
        if exists(&paths::join(&[&directory, "HEAD"]))? {
            let args = [
                "--git-dir",
                &directory,
                "--work-tree",
                cwd,
                "rev-list",
                "--max-count=1",
                "HEAD",
                // Checkpoint refs hold workspace snapshots, not commits a user could lose.
                "--exclude=refs/t3/*",
                "--all",
                "--reflog",
                "--not",
                "--remotes",
            ];
            let Some(unpushed) = inspect(&args, SMALL).await? else {
                return exceeded();
            };
            if !unpushed.trim().is_empty() {
                return Ok(Submodules::Keep(
                    "submodule has commits not on a remote-tracking ref".into(),
                ));
            }
            pending.push(paths::join(&[&directory, "modules"]));
        } else {
            for name in read_names(&directory)? {
                pending.push(paths::join(&[&directory, &name]));
            }
        }
    }
    // Check files after walking stored history to shorten the gap before forced removal.
    for submodule in &submodules {
        if let Some(changes) = Box::pin(local_changes(submodule, rules, &[])).await? {
            return Ok(Submodules::Keep(format!("submodule {changes}")));
        }
    }
    let force = stored || !submodules.is_empty();
    if force && rules.keep_when != KeepWhen::TrackedChanges {
        let root = std::fs::canonicalize(cwd)
            .map_err(|error| Fault::io(&error, "realPath", cwd))?
            .to_string_lossy()
            .into_owned();
        // Git status and foreach omit files inside deinitialized gitlink directories.
        let populated: HashSet<String> = submodules
            .iter()
            .map(|path| paths::resolve(&[path]))
            .collect();
        let mut unchecked: Vec<String> = Vec::new();
        for repository in std::iter::once(&root).chain(&submodules) {
            let args = ["-C", repository, "ls-files", "--stage", "-z"];
            let Some(index) = inspect(&args, 16 * 1024 * 1024).await? else {
                return exceeded();
            };
            for entry in index.split('\0').filter(|e| e.starts_with("160000 ")) {
                let file = entry.split_once('\t').map_or(entry, |(_, file)| file);
                let submodule = paths::resolve(&[repository, file]);
                if !inside(&root, &submodule) {
                    return Ok(Submodules::Keep("submodules could not be inspected".into()));
                }
                if !populated.contains(&submodule) && exists(&submodule)? {
                    unchecked.push(submodule);
                }
            }
        }
        let mut inspected = unchecked.len();
        while let Some(target) = unchecked.pop() {
            if inspected > 10_000 {
                return exceeded();
            }
            let real = std::fs::canonicalize(&target)
                .map_err(|error| Fault::io(&error, "realPath", &target))?;
            let directory = std::fs::metadata(&target)
                .map_err(|error| Fault::io(&error, "stat", &target))?
                .is_dir();
            if real.to_string_lossy() != target || !directory {
                return Ok(Submodules::Keep("submodule has local files".into()));
            }
            if paths::basename(&target) == "node_modules" {
                continue;
            }
            let names = read_names(&target)?;
            inspected += names.len();
            unchecked.extend(names.iter().map(|name| paths::join(&[&target, name])));
        }
    }
    Ok(Submodules::Remove { force })
}

/// Names as Node reads them; one that is not UTF-8 names nothing on disk, so it fails later.
pub fn read_names(directory: &str) -> Result<Vec<String>, Fault> {
    read_dir_sorted(directory.as_ref())
        .map(|names| {
            names
                .iter()
                .map(|name| name.to_string_lossy().into_owned())
                .collect()
        })
        .map_err(|error| Fault::io(&error, "readDirectory", directory))
}

/// `cleanupGit`.
async fn cleanup_git(cwd: &str, args: &[&str], command: &str) -> Result<Output, GitCommandError> {
    let result = driver::exec(
        "StorageCleanup.cleanupGit",
        cwd,
        args,
        Opts {
            timeout_ms: Some(300_000),
            append_truncation_marker: true,
            ..Opts::lenient()
        },
    )
    .await?;
    if result.exit_code == 0 {
        return Ok(result);
    }
    Err(GitCommandError::new(
        "StorageCleanup.cleanupGit",
        command,
        cwd,
        command_failed(&result.stderr),
    ))
}

/// Deletes what Git does not track, before a removal without force.
pub async fn clean_untracked(cwd: &str) -> Result<(), Fault> {
    cleanup_git(cwd, &["clean", "-ffdx", "-q"], "git clean").await?;
    Ok(())
}

struct CleanupRun;

impl Run for CleanupRun {
    async fn run(&self, args: &[&str], cwd: &str) -> Result<Output, GitCommandError> {
        cleanup_git(cwd, args, "git worktree remove").await
    }
}

pub async fn remove_worktree(
    repository: &str,
    worktree_path: &str,
    force: bool,
) -> Result<(), Fault> {
    let removal = worktree_removal::Removal {
        operation: "StorageCleanup.cleanupGit",
        cwd: repository,
        worktree_path,
        force,
    };
    worktree_removal::remove_linked_worktree(removal, &CleanupRun).await?;
    Ok(())
}

/// `worktreeRepository`: a worktree can outlive its project moving to another clone. Git removes
/// it through the repository that registered it, not through the project's current checkout.
pub async fn worktree_repository(worktree_path: &str) -> Result<String, Fault> {
    let common = driver::exec(
        "StorageCleanup.worktreeRepository",
        worktree_path,
        &["rev-parse", "--git-common-dir"],
        Opts::default(),
    )
    .await?;
    let resolved = paths::resolve(&[worktree_path, common.stdout.trim()]);
    Ok(if paths::basename(&resolved) == ".git" {
        paths::dirname(&resolved)
    } else {
        resolved
    })
}

/// `worktreeAdminDir`.
pub async fn worktree_admin_dir(worktree_path: &str) -> Result<String, Fault> {
    let directory = driver::exec(
        "StorageCleanup.worktreeAdminDir",
        worktree_path,
        &["rev-parse", "--absolute-git-dir"],
        Opts::default(),
    )
    .await?;
    Ok(directory.stdout.trim().to_owned())
}

/// `git merge-base --is-ancestor`.
pub async fn is_ancestor(
    operation: &str,
    cwd: &str,
    commit: &str,
    of: &str,
) -> Result<bool, Fault> {
    let args = ["merge-base", "--is-ancestor", commit, of];
    let result = driver::exec(operation, cwd, &args, Opts::lenient()).await?;
    Ok(result.exit_code == 0)
}

/// `integrated`: every commit is on the base, as itself or as a patch-equivalent one, which a
/// rebase or cherry-pick land leaves. Merge commits have no patch id, so they always count.
pub async fn is_integrated(cwd: &str, base: &str, head: &str) -> Result<bool, Fault> {
    if is_ancestor("StorageCleanup.integratedBranch", cwd, head, base).await? {
        return Ok(true);
    }
    let range = format!("{base}...{head}");
    let patches = driver::exec(
        "StorageCleanup.integratedPatches",
        cwd,
        &["rev-list", "--cherry-pick", "--right-only", &range],
        Opts {
            append_truncation_marker: true,
            ..Opts::lenient()
        },
    )
    .await?;
    Ok(patches.exit_code == 0
        && !patches.stdout_truncated
        && driver::trim_ascii(&patches.stdout).is_empty())
}

/// The default branch the remote itself names. Without a local HEAD ref, a conventional name may
/// be a feature branch.
pub async fn remote_default_branch(cwd: &str, remote: &str) -> Option<String> {
    static HEAD: OnceLock<Regex> = OnceLock::new();
    let listed = driver::exec(
        "StorageCleanup.resolveDefaultBranch",
        cwd,
        &["ls-remote", "--symref", "--", remote, "HEAD"],
        Opts {
            timeout_ms: Some(20_000),
            ..Opts::default()
        },
    )
    .await
    .ok()?;
    HEAD.get_or_init(|| Regex::new(r"(?m)^ref: refs/heads/(.+)\tHEAD\r?$").expect("valid"))
        .captures(&listed.stdout)
        .map(|found| found[1].to_owned())
}

/// `fetchRemoteTrackingBranch`.
pub async fn fetch_remote_tracking_branch(
    cwd: &str,
    remote: &str,
    branch: &str,
) -> Result<(), Fault> {
    let refspec = format!("+refs/heads/{branch}:refs/remotes/{remote}/{branch}");
    let args = ["fetch", "--quiet", "--no-tags", "--", remote, &refspec];
    let result = driver::exec(
        "GitVcsDriver.fetchRemoteTrackingBranch",
        cwd,
        &args,
        Opts {
            // A killed fetch strands a `tmp_pack_*`, and every sweep runs this.
            timeout_ms: Some(5 * 60_000),
            env: vec![("LANGUAGE".into(), "C".into())],
            ..Opts::lenient()
        },
    )
    .await?;
    if result.exit_code == 0 {
        return Ok(());
    }
    let reason = driver::classify_git_failure(&result.stderr);
    Err(GitCommandError {
        reason,
        ..GitCommandError::new(
            "GitVcsDriver.fetchRemoteTrackingBranch",
            "git",
            cwd,
            crate::vcs::refs::fetch_failure_detail(&result.stderr)
                .unwrap_or_else(|| driver::failure_detail(reason)),
        )
    }
    .into())
}
