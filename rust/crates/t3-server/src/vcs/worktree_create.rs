//! The steps of `GitVcsDriverCore.createWorktree` around `git worktree add`: the registration
//! lock that marks a worktree this call is still creating, checkout progress, submodule
//! initialization (`updateWorktreeSubmodules`) and the racy-index refresh
//! (`refreshNewWorktreeIndex`).
//!
//! Not ported: the fast checkout cache (macOS only in T3).

use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::Value;

use super::driver::{self, Opts};
use crate::workspace::paths;

/// What a worktree's creation reports while it runs (`CreateWorktreeProgress`).
pub trait Progress: Send + Sync {
    fn checkout(&self, _percent: i64) {}
    /// The checkout exists; its submodules do not yet.
    fn claimed(&self, _worktree_path: &str) {}
    fn submodules_started(&self) {}
    fn submodules_disabled(&self, _source: &str) {}
    fn submodule_line(&self, _line: &str) {}
    fn submodules_finished(&self, _ok: bool, _detail: Option<&str>) {}
}

static CHECKOUT_PROGRESS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Updating files:\s+(\d+)%\s+\((\d+)/(\d+)\)").expect("valid"));

/// `parseGitCheckoutProgressLine`: the percent of an "Updating files" line.
pub fn checkout_percent(line: &str) -> Option<i64> {
    let captures = CHECKOUT_PROGRESS.captures(line)?;
    captures[2].parse::<u64>().ok()?;
    captures[3].parse::<u64>().ok()?;
    captures[1].parse::<i64>().ok().map(|p| p.clamp(0, 100))
}

/// A line sink whose lines go to `each` on a task, until the sender is dropped.
pub fn line_sink(
    each: impl Fn(&str) + Send + 'static,
) -> (
    tokio::sync::mpsc::UnboundedSender<String>,
    tokio::task::JoinHandle<()>,
) {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<String>();
    let task = tokio::spawn(async move {
        while let Some(line) = receiver.recv().await {
            each(&line);
        }
    });
    (sender, task)
}

/// The lock reason `worktree add --lock --reason` records while this call creates the worktree,
/// when this Git supports one (older Git cannot prove the registration is this call's).
pub async fn lock_reason(cwd: &str) -> Option<String> {
    let help = driver::exec(
        "GitVcsDriver.createWorktree.capabilities",
        cwd,
        &["worktree", "add", "-h"],
        Opts::lenient(),
    )
    .await
    .ok()?;
    format!("{}\n{}", help.stdout, help.stderr)
        .contains("--reason")
        .then(|| format!("t3-create-{}", uuid::Uuid::new_v4()))
}

/// `releaseWorktreeRegistration`: unlocks the registration Git wrote with `reason`, and removes
/// it too when `remove`. Git writes the reason before checkout or any hook runs.
pub async fn release_registration(cwd: &str, reason: &str, remove: bool) {
    let Some(common_dir) = super::git::read_git_common_dir(cwd).await else {
        return;
    };
    let registrations = paths::join(&[&paths::resolve(&[cwd, &common_dir]), "worktrees"]);
    let Ok(entries) = std::fs::read_dir(&registrations) else {
        return;
    };
    for entry in entries.flatten() {
        let admin = entry.path();
        let locked = std::fs::read_to_string(admin.join("locked")).unwrap_or_default();
        if locked
            .strip_suffix('\n')
            .unwrap_or(&locked)
            .trim_end_matches('\r')
            != reason
        {
            continue;
        }
        // gitdir can be relative to the registration with worktree.useRelativePaths.
        let Ok(gitdir) = std::fs::read_to_string(admin.join("gitdir")) else {
            continue;
        };
        let gitdir = gitdir.trim_end_matches(['\n', '\r']);
        let registered = paths::dirname(&paths::resolve(&[&admin.to_string_lossy(), gitdir]));
        let unlocked = driver::exec(
            "GitVcsDriver.createWorktree.unlock",
            cwd,
            &["worktree", "unlock", "--", &registered],
            Opts::default(),
        )
        .await;
        if let Err(error) = unlocked {
            eprintln!("could not unlock a created worktree: {}", error.message());
            continue;
        }
        if remove {
            let _ = super::refs::remove_worktree(cwd, &registered, true).await;
        }
    }
}

/// The `worktreeSubmodules` a project's `t3.json` names at HEAD: `Err` when the file is invalid.
/// `readWorktreeSparsePatterns`: the sparse-checkout patterns the start point's `t3.json` names.
pub async fn sparse_patterns(
    cwd: &str,
    ref_name: &str,
) -> Result<Option<String>, driver::GitCommandError> {
    // `git show` does not read a lone - as the previous checkout either.
    let start = if ref_name == "-" { "@{-1}" } else { ref_name };
    let file = driver::exec(
        "GitVcsDriver.createWorktree.readProjectFile",
        cwd,
        &["show", &format!("{start}:t3.json")],
        Opts::lenient(),
    )
    .await?;
    if file.exit_code != 0 {
        return Ok(None);
    }
    let named = match serde_json::from_str::<Value>(&file.stdout) {
        Ok(file) if file.is_object() => match file.get("worktreeSparsePatternsPath") {
            None => return Ok(None),
            Some(Value::String(path)) if !path.trim().is_empty() => path.trim().to_owned(),
            Some(_) => {
                eprintln!("t3.json is invalid; checking out the full worktree ({cwd} {start})");
                return Ok(None);
            }
        },
        _ => {
            eprintln!("t3.json is invalid; checking out the full worktree ({cwd} {start})");
            return Ok(None);
        }
    };
    // Git reads <ref>:./path from the working directory, so keep the path repository-relative.
    let mut path = named.as_str();
    while let Some(rest) = path.strip_prefix("./") {
        path = rest;
    }
    if !path.split('/').any(|part| part == "..") {
        let patterns = driver::exec(
            "GitVcsDriver.createWorktree.readSparsePatterns",
            cwd,
            &["cat-file", "blob", &format!("{start}:{path}")],
            Opts::lenient(),
        )
        .await?;
        if patterns.exit_code == 0 {
            return Ok(Some(patterns.stdout));
        }
    }
    Err(driver::GitCommandError::new(
        "GitVcsDriver.createWorktree",
        "git worktree add",
        cwd,
        format!(
            "t3.json names the sparse-checkout pattern file \"{named}\", which is not a file in {ref_name}."
        ),
    ))
}

/// Fills a `--no-checkout` worktree with the files `patterns` select.
pub async fn sparse_checkout(
    worktree_path: &str,
    patterns: String,
    workers: &str,
    checkout: Opts,
) -> Result<(), driver::GitCommandError> {
    driver::exec(
        "GitVcsDriver.createWorktree.sparseCheckout",
        worktree_path,
        &["sparse-checkout", "set", "--no-cone", "--stdin"],
        Opts {
            stdin: Some(patterns),
            ..Opts::default()
        },
    )
    .await?;
    driver::exec(
        "GitVcsDriver.createWorktree.checkout",
        worktree_path,
        &["-c", workers, "checkout"],
        Opts {
            fallback_detail: Some("git checkout failed".into()),
            ..checkout
        },
    )
    .await
    .map(|_| ())
}

fn project_file_submodules(text: &str) -> Result<Option<String>, ()> {
    let file: Value = serde_json::from_str(text).map_err(|_| ())?;
    if !file.is_object() {
        return Err(());
    }
    match file.get("worktreeSubmodules") {
        None => Ok(None),
        Some(Value::String(mode))
            if matches!(mode.as_str(), "recursive" | "top-level" | "none") =>
        {
            Ok(Some(mode.clone()))
        }
        Some(_) => Err(()),
    }
}

async fn has_gitmodules(repository: &str) -> Result<bool, ()> {
    driver::exec(
        "GitVcsDriver.createWorktree.findSubmodules",
        repository,
        &["ls-tree", "-z", "HEAD", "--", ".gitmodules"],
        Opts::default(),
    )
    .await
    .map(|output| !output.stdout.is_empty())
    .map_err(|_| ())
}

/// Submodule paths a repository declares at HEAD that are gitlinks there.
async fn declared_submodules(repository: &str) -> Result<Vec<String>, String> {
    let listed = driver::exec(
        "GitVcsDriver.createWorktree.listSubmodules",
        repository,
        &[
            "config",
            "-z",
            "--blob",
            "HEAD:.gitmodules",
            "--get-regexp",
            "^submodule\\..*\\.path$",
        ],
        Opts::lenient(),
    )
    .await
    .map_err(|error| error.message())?;
    // Exit 1 means no submodule declares a path.
    if listed.exit_code != 0 && listed.exit_code != 1 {
        return Err(
            driver::failure_detail(driver::classify_git_failure(&listed.stderr)).to_owned(),
        );
    }
    let stdout = if listed.exit_code == 0 {
        listed.stdout.as_str()
    } else {
        ""
    };
    let declared: Vec<String> = stdout
        .split('\0')
        .filter(|record| !record.is_empty())
        .filter_map(|record| {
            let (_, declared) = record.split_once('\n')?;
            let mut segments: Vec<&str> = Vec::new();
            for segment in declared.split('/') {
                match segment {
                    "" | "." => {}
                    ".." => {
                        segments.pop()?;
                    }
                    other => segments.push(other),
                }
            }
            (!declared.starts_with('/') && !segments.is_empty()).then(|| segments.join("/"))
        })
        .collect();
    if declared.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec!["--literal-pathspecs", "ls-tree", "-z", "HEAD", "--"];
    args.extend(declared.iter().map(String::as_str));
    let tree = driver::exec(
        "GitVcsDriver.createWorktree.listGitlinks",
        repository,
        &args,
        Opts::default(),
    )
    .await
    .map_err(|error| error.message())?;
    Ok(tree
        .stdout
        .split('\0')
        .filter_map(|entry| {
            let (meta, path) = entry.split_once('\t')?;
            (meta.starts_with("160000 ") && declared.iter().any(|d| d == path))
                .then(|| path.to_owned())
        })
        .collect())
}

struct Updater {
    recursive: bool,
    progress: Option<Arc<dyn Progress>>,
}

impl Updater {
    async fn update(&self, cwd: &str, paths: &[String]) -> Result<(), String> {
        let mut args = vec!["submodule".to_owned(), "update".into(), "--init".into()];
        if self.recursive {
            args.push("--recursive".into());
        }
        if self.progress.is_some() {
            args.push("--progress".into());
        }
        // A clone a failed update left already has HEAD at the gitlink, so it is forced.
        if !paths.is_empty() {
            args.extend(["--force".into(), "--checkout".into(), "--".into()]);
            args.extend(paths.iter().map(|path| format!(":(literal){path}")));
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (lines, task) = match &self.progress {
            Some(progress) => {
                let progress = progress.clone();
                let (sender, task) = line_sink(move |line| progress.submodule_line(line));
                (Some(sender), Some(task))
            }
            None => (None, None),
        };
        let result = driver::exec(
            "GitVcsDriver.createWorktree.updateSubmodules",
            cwd,
            &args,
            Opts {
                timeout_ms: Some(u64::MAX / 4),
                append_truncation_marker: lines.is_some(),
                env: if lines.is_some() {
                    vec![("LANGUAGE".into(), "C".into())]
                } else {
                    Vec::new()
                },
                lines,
                ..Opts::default()
            },
        )
        .await;
        if let Some(task) = task {
            let _ = task.await;
        }
        result.map(|_| ()).map_err(|error| error.message())
    }

    /// `checkOutUncheckedSubmodules`: clones a stopped update left without a checkout.
    async fn check_out_unchecked(&self, repository: String) -> Result<(), String> {
        let mut pending = vec![repository];
        while let Some(repository) = pending.pop() {
            if !has_gitmodules(&repository).await.unwrap_or(false) {
                continue;
            }
            let mut unchecked = Vec::new();
            for submodule in declared_submodules(&repository).await? {
                let directory = paths::join(&[&repository, &submodule]);
                if !std::path::Path::new(&paths::join(&[&directory, ".git"])).exists() {
                    continue;
                }
                let index = driver::exec(
                    "GitVcsDriver.createWorktree.findSubmoduleIndex",
                    &directory,
                    &["rev-parse", "--git-path", "index"],
                    Opts::default(),
                )
                .await
                .map_err(|error| error.message())?;
                let index = paths::resolve(&[&directory, index.stdout.trim()]);
                if std::path::Path::new(&index).exists() {
                    if self.recursive {
                        pending.push(directory);
                    }
                } else {
                    unchecked.push(submodule);
                }
            }
            if !unchecked.is_empty() {
                self.update(&repository, &unchecked).await?;
            }
        }
        Ok(())
    }
}

/// `updateWorktreeSubmodules`: `worktree add` leaves submodules empty, which can leave out a
/// project's skills, tools or source. `setting` is the project's or environment's
/// `worktreeSubmodules`; without one, `t3.json` at HEAD decides, then the built-in "recursive".
pub async fn update_submodules(
    worktree_path: &str,
    setting: Option<&str>,
    progress: Option<Arc<dyn Progress>>,
) {
    // HEAD, because sparse patterns can leave .gitmodules out of the working tree.
    let Ok(has_submodules) = has_gitmodules(worktree_path).await else {
        return;
    };
    let (mode, source) = if !has_submodules {
        ("none".to_owned(), "environment")
    } else if let Some(setting) = setting {
        (setting.to_owned(), "environment")
    } else {
        let file = driver::exec(
            "GitVcsDriver.createWorktree.readProjectFile",
            worktree_path,
            &["show", "HEAD:t3.json"],
            Opts::lenient(),
        )
        .await
        .ok()
        .filter(|output| output.exit_code == 0);
        let from_file = match file {
            None => None,
            Some(output) => match project_file_submodules(&output.stdout) {
                Ok(mode) => mode,
                Err(()) => {
                    eprintln!(
                        "t3.json is invalid; initializing submodules recursively ({worktree_path})"
                    );
                    None
                }
            },
        };
        match from_file {
            Some(mode) => (mode, "t3.json"),
            None => ("recursive".to_owned(), "environment"),
        }
    };
    if has_submodules
        && mode == "none"
        && let Some(progress) = &progress
    {
        progress.submodules_disabled(if source == "t3.json" {
            "t3.json"
        } else {
            "settings"
        });
    }
    if mode == "none" {
        return;
    }
    if let Some(progress) = &progress {
        progress.submodules_started();
    }
    let updater = Updater {
        recursive: mode == "recursive",
        progress: progress.clone(),
    };
    // Registering submodule URLs writes the shared config; the clones that follow do not.
    let outcome = async {
        driver::exec(
            "GitVcsDriver.createWorktree.initSubmodules",
            worktree_path,
            &["submodule", "init"],
            Opts::default(),
        )
        .await
        .map_err(|error| error.message())?;
        updater
            .check_out_unchecked(worktree_path.to_owned())
            .await?;
        updater.update(worktree_path, &[]).await
    }
    .await;
    match outcome {
        Ok(()) => {
            if let Some(progress) = &progress {
                progress.submodules_finished(true, None);
            }
        }
        Err(cause) => {
            eprintln!(
                "worktree submodule checkout failed; submodules may be incomplete ({worktree_path}): {cause}"
            );
            if let Err(retry) = updater.check_out_unchecked(worktree_path.to_owned()).await {
                eprintln!("could not check out the submodules that did clone: {retry}");
            }
            if let Some(progress) = &progress {
                progress.submodules_finished(false, Some(&cause));
            }
        }
    }
}

fn mtime_second(path: &str) -> Option<i64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let seconds = modified.duration_since(UNIX_EPOCH).ok()?.as_secs();
    i64::try_from(seconds).ok()
}

async fn refresh(worktree_path: &str, index_file: Option<&str>) -> Result<(), String> {
    driver::exec(
        "GitVcsDriver.createWorktree.refreshIndex",
        worktree_path,
        &["update-index", "-q", "--refresh", "--force-write-index"],
        Opts {
            // A refresh re-reads every checked-out file.
            timeout_ms: Some(5 * 60 * 1000),
            env: index_file
                .map(|file| vec![("GIT_INDEX_FILE".to_owned(), file.to_owned())])
                .unwrap_or_default(),
            ..Opts::default()
        },
    )
    .await
    .map(|_| ())
    .map_err(|error| error.message())
}

fn index_stamp(path: &str) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let info = std::fs::metadata(path).ok()?;
    Some(format!(
        "{}:{}:{}",
        info.size(),
        info.ino(),
        info.mtime_nsec() + info.mtime() * 1_000_000_000
    ))
}

/// `refreshNewWorktreeIndex`: a checkout's index entries stamped in the second it was written
/// are racy, so Git re-reads those files until the index is rewritten after that second.
pub async fn refresh_index(worktree_path: &str) {
    if let Err(cause) = refresh_index_inner(worktree_path).await {
        eprintln!(
            "worktree index refresh failed; Git keeps re-reading its files until the index is rewritten ({worktree_path}): {cause}"
        );
    }
}

async fn refresh_index_inner(worktree_path: &str) -> Result<(), String> {
    let index = driver::exec(
        "GitVcsDriver.createWorktree.indexPath",
        worktree_path,
        &["rev-parse", "--git-path", "index"],
        Opts::default(),
    )
    .await
    .map_err(|error| error.message())?;
    let index_path = paths::resolve(&[worktree_path, index.stdout.trim()]);
    let checkout_second = mtime_second(&index_path);
    refresh(worktree_path, None).await?;
    let refreshed_second = mtime_second(&index_path);
    let (Some(checkout_second), Some(refreshed_second)) = (checkout_second, refreshed_second)
    else {
        return Ok(());
    };
    if refreshed_second > checkout_second {
        return Ok(());
    }
    let now_ms = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis()),
    )
    .unwrap_or(i64::MAX);
    let delay = (checkout_second + 1) * 1000 + 50 - now_ms;
    // Two seconds or more: this clock does not match the file timestamps.
    if delay >= 2_000 {
        return Ok(());
    }
    if delay <= 0 {
        return refresh(worktree_path, None).await;
    }
    // Waiting would hold up the thread's agent, and refreshing in place later would hold the
    // index lock while its setup script and agent run Git: refresh a copy and swap it in.
    let worktree_path = worktree_path.to_owned();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(delay.unsigned_abs())).await;
        let copy_path = format!("{index_path}.t3-refresh");
        let lock_path = format!("{index_path}.lock");
        let swapped = async {
            let copied = index_stamp(&index_path).ok_or("index unreadable")?;
            std::fs::copy(&index_path, &copy_path).map_err(|_| "copy failed")?;
            // Keep the checkout's timestamp so this refresh still re-reads the files stamped in it.
            let stamp = UNIX_EPOCH + Duration::from_secs(checkout_second.unsigned_abs());
            std::fs::File::options()
                .write(true)
                .open(&copy_path)
                .and_then(|file| {
                    file.set_times(
                        std::fs::FileTimes::new()
                            .set_accessed(stamp)
                            .set_modified(stamp),
                    )
                })
                .map_err(|_| "stamp failed")?;
            refresh(&worktree_path, Some(&copy_path))
                .await
                .map_err(|_| "refresh failed")?;
            // link fails when Git holds the lock; once it is ours, release it on any failure.
            std::fs::hard_link(&copy_path, &lock_path).map_err(|_| "index locked")?;
            let swap = if index_stamp(&index_path).as_deref() == Some(copied.as_str()) {
                std::fs::rename(&lock_path, &index_path)
            } else {
                std::fs::remove_file(&lock_path)
            };
            if swap.is_err() {
                let _ = std::fs::remove_file(&lock_path);
            }
            Ok::<(), &str>(())
        }
        .await;
        let _ = std::fs::remove_file(&copy_path);
        let _ = swapped;
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_checkout_progress_like_t3() {
        assert_eq!(checkout_percent("Updating files:  45% (9/20)"), Some(45));
        assert_eq!(
            checkout_percent("Updating files: 100% (20/20), done."),
            Some(100)
        );
        assert_eq!(checkout_percent("Receiving objects: 10% (1/10)"), None);
    }

    #[test]
    fn project_files_name_a_submodule_mode() {
        assert_eq!(project_file_submodules("{}"), Ok(None));
        assert_eq!(
            project_file_submodules(r#"{"worktreeSubmodules":"top-level"}"#),
            Ok(Some("top-level".into()))
        );
        assert_eq!(
            project_file_submodules(r#"{"worktreeSubmodules":"all"}"#),
            Err(())
        );
        assert_eq!(project_file_submodules("not json"), Err(()));
    }
}
