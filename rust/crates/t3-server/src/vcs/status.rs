//! Local and remote status reads (`readStatusDetailsLocal`, `readStatusDetailsRemote` and
//! `readBranchChangeTotals` in `GitVcsDriverCore.ts`, `readLocalStatus`/`readRemoteStatus` in
//! `GitManager.ts`) and the ref snapshot behind `refsDigest`.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::driver::{
    self, GitCommandError, Opts, REVIEW_METADATA_MAX_OUTPUT_BYTES,
    WORKSPACE_GIT_HARDENED_CONFIG_ARGS, js_len, trim_ascii,
};
use crate::workspace::entries::locale_compare;
use crate::workspace::paths;

const REVIEW_UNTRACKED_MAX_FILES: usize = 5_000;
const REVIEW_UNTRACKED_MAX_BYTES: u64 = 256 * 1024 * 1024;
const STATUS_UPSTREAM_REFRESH_INTERVAL: Duration = Duration::from_secs(15);
const STATUS_UPSTREAM_REFRESH_TIMEOUT: Duration = Duration::from_secs(5);
const STATUS_UPSTREAM_FETCH_TIMEOUT_MS: u64 = 5 * 60 * 1000;
const UNTRACKED_SHOWN: [&str; 6] = ["normal", "all", "true", "yes", "on", "1"];

/// `VcsStatusLocalResult` for a folder that is not a repository.
pub fn non_repository_local() -> Value {
    json!({
        "isRepo": false,
        "hasPrimaryRemote": false,
        "isDefaultRef": false,
        "refName": null,
        "hasWorkingTreeChanges": false,
        "workingTree": {"files": [], "insertions": 0, "deletions": 0},
    })
}

/// Effect encodes a struct in its schema's field order (`VcsRefreshStatusResult`).
const STATUS_FIELDS: [&str; 15] = [
    "isRepo",
    "sourceControlProvider",
    "hasPrimaryRemote",
    "isDefaultRef",
    "refName",
    "hasWorkingTreeChanges",
    "workingTree",
    "branchChanges",
    "hasUpstream",
    "aheadCount",
    "behindCount",
    "aheadOfDefaultCount",
    "pr",
    "refsRevision",
    "refsDigest",
];
const WORKING_TREE_FIELDS: [&str; 7] = [
    "rootPath",
    "files",
    "filesOmitted",
    "fileCount",
    "filesDigest",
    "insertions",
    "deletions",
];

fn ordered(value: Value, fields: &[&str]) -> Value {
    let Value::Object(mut rest) = value else {
        return value;
    };
    let mut out = serde_json::Map::new();
    for field in fields {
        if let Some(value) = rest.shift_remove(*field) {
            out.insert((*field).to_owned(), value);
        }
    }
    out.extend(rest);
    Value::Object(out)
}

/// A status (or its local part) with keys where Node's encoder puts them.
pub fn in_status_order(value: Value) -> Value {
    let mut value = ordered(value, &STATUS_FIELDS);
    if let Some(tree) = value.get_mut("workingTree") {
        *tree = ordered(tree.take(), &WORKING_TREE_FIELDS);
    }
    value
}

/// `mergeGitStatusParts`.
pub fn merge_status(local: &Value, remote: Option<&Value>) -> Value {
    let mut merged = local.clone();
    let remote = remote.filter(|r| !r.is_null()).cloned().unwrap_or_else(|| {
        json!({"hasUpstream": false, "aheadCount": 0, "behindCount": 0, "aheadOfDefaultCount": 0, "pr": null})
    });
    if let (Some(target), Some(source)) = (merged.as_object_mut(), remote.as_object()) {
        for (key, value) in source {
            target.insert(key.clone(), value.clone());
        }
    }
    in_status_order(merged)
}

fn parse_porcelain_path(record: &str) -> Option<String> {
    let fields_before = match record.chars().next()? {
        '1' => 8,
        '2' => 9,
        'u' => 10,
        '?' | '!' => 1,
        _ => return None,
    };
    let path = record
        .split(' ')
        .skip(fields_before)
        .collect::<Vec<_>>()
        .join(" ");
    (!path.is_empty()).then_some(path)
}

/// `parseReviewNumstatWithMeta` (numstat only): `(path, additions, deletions)`.
fn parse_numstat(stdout: &str) -> Vec<(String, u64, u64)> {
    let fields: Vec<&str> = stdout.split('\0').collect();
    let mut files = Vec::new();
    let mut index = 0;
    while index < fields.len() {
        let field = fields[index];
        let mut parts = field.splitn(3, '\t');
        let (Some(add), Some(del), Some(rest)) = (parts.next(), parts.next(), parts.next()) else {
            index += 1;
            continue;
        };
        let is_count =
            |s: &str| s == "-" || (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
        if !is_count(add) || !is_count(del) {
            index += 1;
            continue;
        }
        let path = if rest.is_empty() {
            // A rename: the previous path, then the new one, as separate records.
            index += 2;
            fields.get(index).copied().unwrap_or_default().to_owned()
        } else {
            rest.to_owned()
        };
        let binary = add == "-" || super::binary_format::is_binary_format(&path);
        files.push((
            path,
            if binary { 0 } else { add.parse().unwrap_or(0) },
            if binary { 0 } else { del.parse().unwrap_or(0) },
        ));
        index += 1;
    }
    files
}

async fn empty_tree_hash(cwd: &str) -> Result<String, GitCommandError> {
    Ok(driver::stdout(
        "GitVcsDriver.review.emptyTree",
        cwd,
        &["hash-object", "-t", "tree", "/dev/null"],
        false,
    )
    .await?
    .trim()
    .to_owned())
}

async fn numstat(
    operation: &str,
    cwd: &str,
    reference: &str,
    env: Vec<(String, String)>,
) -> Result<super::process::Output, GitCommandError> {
    let mut args: Vec<&str> = WORKSPACE_GIT_HARDENED_CONFIG_ARGS.to_vec();
    args.extend(["diff-index", "-M", "--numstat", "-z", reference, "--"]);
    driver::exec(
        operation,
        cwd,
        &args,
        Opts {
            max_output_bytes: Some(REVIEW_METADATA_MAX_OUTPUT_BYTES),
            env,
            ..Opts::lenient()
        },
    )
    .await
}

/// A temporary index holding the untracked files as intent-to-add, so `diff-index` counts their
/// lines (`prepareUntrackedReviewIndexOrReason` + `prepareReviewIndex`). The guard removes it.
pub struct ReviewIndex {
    pub env: Vec<(String, String)>,
    _dir: Option<tempfile::TempPath>,
}

pub async fn prepare_untracked_index(
    cwd: &str,
    pathspecs: &[String],
    index_path: Option<&str>,
) -> Result<Option<ReviewIndex>, String> {
    let mut args: Vec<&str> = WORKSPACE_GIT_HARDENED_CONFIG_ARGS.to_vec();
    args.extend(["ls-files", "--others", "--exclude-standard", "-z", "--"]);
    args.extend(pathspecs.iter().map(String::as_str));
    let listed = driver::exec(
        "GitVcsDriver.review.listUntracked",
        cwd,
        &args,
        Opts {
            max_output_bytes: Some(REVIEW_METADATA_MAX_OUTPUT_BYTES),
            ..Opts::default()
        },
    )
    .await
    .map_err(|e| format!("Could not list untracked files: {}", e.detail))?;
    let untracked: Vec<String> = listed
        .stdout
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect();
    if untracked.is_empty() {
        return Ok(None);
    }
    if untracked.len() > REVIEW_UNTRACKED_MAX_FILES {
        return Err("Too many untracked files to count.".into());
    }
    let staged = driver::exec(
        "GitVcsDriver.readUnifiedWorkingTreeReviewDiff.stagedDeletions",
        cwd,
        &[
            WORKSPACE_GIT_HARDENED_CONFIG_ARGS.as_slice(),
            &[
                "diff",
                "--cached",
                "--no-renames",
                "--name-only",
                "--diff-filter=D",
                "-z",
                "HEAD",
                "--",
            ],
        ]
        .concat(),
        Opts {
            max_output_bytes: Some(REVIEW_METADATA_MAX_OUTPUT_BYTES),
            ..Opts::lenient()
        },
    )
    .await
    .map(|r| r.stdout)
    .unwrap_or_default();
    let staged: HashSet<&str> = staged.split('\0').filter(|s| !s.is_empty()).collect();
    let mut candidates = Vec::new();
    for path in untracked.iter().filter(|p| !staged.contains(p.as_str())) {
        if path.ends_with('/') {
            let nested = paths::resolve(&[cwd, path]);
            let head = driver::exec(
                "GitVcsDriver.readUnifiedWorkingTreeReviewDiff.nestedRepositoryHead",
                &nested,
                &["rev-parse", "--verify", "--quiet", "HEAD"],
                Opts::lenient(),
            )
            .await;
            if head.is_ok_and(|r| r.exit_code == 1) {
                continue;
            }
        }
        let size = std::fs::symlink_metadata(paths::resolve(&[cwd, path]))
            .ok()
            .filter(std::fs::Metadata::is_file)
            .map_or(0, |m| m.len());
        candidates.push((path.clone(), size));
    }
    candidates.sort_by_key(|(_, size)| *size);
    let mut to_add = Vec::new();
    let mut bytes = 0;
    for (path, size) in &candidates {
        bytes += size;
        if bytes > REVIEW_UNTRACKED_MAX_BYTES {
            break;
        }
        to_add.push(path.clone());
    }
    if to_add.len() < candidates.len() {
        return Err("Untracked files are too large to count.".into());
    }
    if to_add.is_empty() {
        return Ok(None);
    }
    let temp = tempfile::Builder::new()
        .prefix(&format!("t3code-review-index-{}-", std::process::id()))
        .tempfile()
        .map_err(|e| e.to_string())?
        .into_temp_path();
    let temp_path = temp.to_string_lossy().into_owned();
    let env = vec![("GIT_INDEX_FILE".to_owned(), temp_path.clone())];
    let index_path = match index_path {
        Some(path) => path.to_owned(),
        None => {
            let value = driver::stdout(
                "GitVcsDriver.readUnifiedWorkingTreeReviewDiff.indexPath",
                cwd,
                &["rev-parse", "--git-path", "index"],
                false,
            )
            .await
            .map_err(|e| e.detail)?;
            paths::resolve(&[cwd, value.trim_end_matches('\n')])
        }
    };
    let temp_config: Vec<&str> = [
        WORKSPACE_GIT_HARDENED_CONFIG_ARGS.as_slice(),
        &[
            "-c",
            "core.splitIndex=false",
            "-c",
            "splitIndex.sharedIndexExpire=never",
        ],
    ]
    .concat();
    if let Ok(meta) = std::fs::metadata(&index_path) {
        std::fs::copy(&index_path, &temp_path).map_err(|e| e.to_string())?;
        // Whole seconds, so no entry written in the same second turns racily clean.
        if let Ok(modified) = meta.modified() {
            let secs = modified
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let time = std::time::UNIX_EPOCH + Duration::from_secs(secs);
            if let Ok(file) = std::fs::File::options().write(true).open(&temp_path) {
                let _ = file.set_modified(time);
            }
        }
    } else {
        let mut args = temp_config[..4].to_vec();
        args.extend(["read-tree", "--empty"]);
        driver::exec(
            "GitVcsDriver.review.emptyIndex",
            cwd,
            &args,
            Opts {
                env: env.clone(),
                ..Opts::default()
            },
        )
        .await
        .map_err(|e| e.detail)?;
    }
    let mut split = temp_config.clone();
    split.extend(["update-index", "--no-split-index"]);
    driver::exec(
        "GitVcsDriver.readUnifiedWorkingTreeReviewDiff.expandSplitIndex",
        cwd,
        &split,
        Opts {
            env: env.clone(),
            ..Opts::default()
        },
    )
    .await
    .map_err(|e| e.detail)?;
    let mut add = temp_config.clone();
    add.extend([
        "-c",
        "core.preloadIndex=false",
        "--literal-pathspecs",
        "add",
        "--sparse",
        "--intent-to-add",
        "--pathspec-from-file=-",
        "--pathspec-file-nul",
    ]);
    driver::exec(
        "GitVcsDriver.readUnifiedWorkingTreeReviewDiff.addUntracked",
        cwd,
        &add,
        Opts {
            env: env.clone(),
            stdin: Some(format!("{}\0", to_add.join("\0"))),
            ..Opts::default()
        },
    )
    .await
    .map_err(|e| e.detail)?;
    Ok(Some(ReviewIndex {
        env,
        _dir: Some(temp),
    }))
}

/// `resolveReviewMergeBase` without an explicit base: `(baseRef, mergeBase)`.
async fn resolve_review_merge_base(
    cwd: &str,
    branch: Option<&str>,
) -> Result<(Option<String>, String), GitCommandError> {
    let base = match branch {
        Some(branch) => driver::resolve_base_branch_for_no_upstream(cwd, branch, true).await,
        None => None,
    };
    let Some(base) = base else {
        return Ok((None, "HEAD".into()));
    };
    let args = [
        "merge-base",
        "--end-of-options",
        base.comparison_ref.as_str(),
        "HEAD",
    ];
    let result = driver::exec(
        "GitVcsDriver.resolveReviewMergeBase",
        cwd,
        &args,
        Opts::lenient(),
    )
    .await?;
    let merge_base = result.stdout.trim().to_owned();
    if result.exit_code != 0 || merge_base.is_empty() {
        let head = driver::exec(
            "GitVcsDriver.resolveReviewMergeBase.head",
            cwd,
            &["rev-parse", "--verify", "--quiet", "HEAD"],
            Opts::lenient(),
        )
        .await?;
        if head.exit_code != 0 {
            return Ok((None, "HEAD".into()));
        }
        return Err(GitCommandError {
            argument_count: Some(args.len()),
            exit_code: Some(result.exit_code),
            ..GitCommandError::new(
                "GitVcsDriver.resolveReviewMergeBase",
                "git",
                cwd,
                format!(
                    "Could not find a common commit between '{}' and HEAD.",
                    base.base_ref
                ),
            )
        });
    }
    Ok((Some(base.base_ref), merge_base))
}

/// `readBranchChangeTotals`.
async fn branch_change_totals(
    cwd: &str,
    branch: Option<&str>,
    untracked_roots: &[String],
    index_path: Option<&str>,
) -> Result<Value, GitCommandError> {
    let resolved = resolve_review_merge_base(cwd, branch).await?;
    let (base_ref, merge_base) = match branch {
        Some(name) if !driver::branch_exists(cwd, name).await => (None, "HEAD".to_owned()),
        _ => resolved,
    };
    let total_len: usize = untracked_roots.iter().map(|r| r.len() + 16).sum();
    let pathspecs: Vec<String> = if untracked_roots.len() <= 128 && total_len < 8_000 {
        untracked_roots
            .iter()
            .map(|r| format!(":(top,literal){r}"))
            .collect()
    } else {
        Vec::new()
    };
    let index = if untracked_roots.is_empty() {
        None
    } else {
        prepare_untracked_index(cwd, &pathspecs, index_path)
            .await
            .map_err(|detail| {
                GitCommandError::new(
                    "GitVcsDriver.readBranchChangeTotals",
                    "git ls-files",
                    cwd,
                    detail,
                )
            })?
    };
    let env = index.as_ref().map(|i| i.env.clone()).unwrap_or_default();
    let mut result = numstat(
        "GitVcsDriver.readBranchChangeTotals",
        cwd,
        &merge_base,
        env.clone(),
    )
    .await?;
    if result.exit_code != 0
        && merge_base == "HEAD"
        && driver::is_unborn_head_stderr(&result.stderr)
    {
        let empty = empty_tree_hash(cwd).await?;
        result = numstat("GitVcsDriver.readBranchChangeTotals", cwd, &empty, env).await?;
    }
    if result.exit_code != 0 {
        return Err(GitCommandError {
            exit_code: Some(result.exit_code),
            ..GitCommandError::new(
                "GitVcsDriver.readBranchChangeTotals",
                "git diff --numstat",
                cwd,
                "Could not read Changes totals.",
            )
        });
    }
    let (mut insertions, mut deletions) = (0u64, 0u64);
    for (_, add, del) in parse_numstat(&result.stdout) {
        insertions += add;
        deletions += del;
    }
    drop(index);
    Ok(json!({"baseRef": base_ref, "insertions": insertions, "deletions": deletions}))
}

/// `resolveHostingProvider` for the status chip: the primary remote's known host.
async fn hosting_provider(cwd: &str) -> Option<Value> {
    let remote = driver::find_primary_remote_name(cwd).await?;
    let url = driver::stdout(
        "GitVcsDriver.readRemoteUrl",
        cwd,
        &["remote", "get-url", "--", &remote],
        true,
    )
    .await
    .ok()?;
    let url = url.trim().to_lowercase();
    let host_of = |host: &str| {
        url.contains(&format!("@{host}:"))
            || url.contains(&format!("://{host}/"))
            || url.contains(&format!("@{host}/"))
    };
    if host_of("github.com") {
        return Some(json!({"kind": "github", "name": "GitHub", "baseUrl": "https://github.com"}));
    }
    if host_of("gitlab.com") {
        return Some(json!({"kind": "gitlab", "name": "GitLab", "baseUrl": "https://gitlab.com"}));
    }
    None
}

/// `GitManager.readLocalStatus` over `readStatusDetailsLocal` (no divergence).
pub async fn local_status(
    cwd: &str,
    include_branch_changes: bool,
) -> Result<Value, GitCommandError> {
    if !std::path::Path::new(cwd).is_dir() {
        return Ok(non_repository_local());
    }
    let shown = driver::read_config_value(cwd, "status.showUntrackedFiles").await;
    let hidden = shown.is_some_and(|v| !UNTRACKED_SHOWN.contains(&v.to_lowercase().as_str()));
    let mut status_args: Vec<&str> = WORKSPACE_GIT_HARDENED_CONFIG_ARGS.to_vec();
    status_args.extend(["status", "--porcelain=2", "--branch", "-z"]);
    if hidden {
        status_args.push("--untracked-files=normal");
    }
    status_args.push("--no-ahead-behind");
    let path_args = [
        "rev-parse",
        "--path-format=absolute",
        "--git-path",
        "index",
        "--git-common-dir",
        "--show-toplevel",
    ];
    let probe = driver::exec(
        "GitVcsDriver.statusDetails.indexPath",
        cwd,
        &path_args,
        Opts {
            env: vec![("LANGUAGE".into(), "C".into())],
            ..Opts::lenient()
        },
    )
    .await?;
    if probe.exit_code != 0 && driver::is_non_repository_stderr(&probe.stderr) {
        return Ok(non_repository_local());
    }
    let fields: Vec<&str> = probe.stdout.trim_end_matches('\n').split('\n').collect();
    let (index, root) = if probe.exit_code == 0
        && fields.len() == 3
        && fields.iter().all(|f| paths::is_absolute(f))
    {
        (
            Some(fields[0].to_owned()),
            Some(paths::normalize(fields[2])),
        )
    } else {
        (None, None)
    };
    if let Some(index) = &index
        && std::path::Path::new(&format!("{}.lock", paths::resolve(&[cwd, index]))).exists()
    {
        return Err(GitCommandError::new(
            "GitVcsDriver.statusDetails.indexPath",
            "git",
            cwd,
            "Git index is locked. Status will resume when the index lock is removed.",
        ));
    }
    let root = match root {
        Some(root) => Some(root),
        None => driver::repository_paths(cwd).await.map(|p| p.worktree_root),
    };
    // GIT_OPTIONAL_LOCKS=0: a status read must not rewrite the index, which the HEAD watch
    // treats as a commit.
    let status_future = driver::exec(
        "GitVcsDriver.statusDetails.status",
        cwd,
        &status_args,
        Opts {
            max_output_bytes: Some(REVIEW_METADATA_MAX_OUTPUT_BYTES),
            env: vec![
                ("LANGUAGE".into(), "C".into()),
                ("GIT_OPTIONAL_LOCKS".into(), "0".into()),
            ],
            ..Opts::lenient()
        },
    );
    let numstat_future = async {
        let mut result = numstat(
            "GitVcsDriver.statusDetails.numstat",
            cwd,
            "HEAD",
            Vec::new(),
        )
        .await?;
        if result.exit_code != 0 && driver::is_unborn_head_stderr(&result.stderr) {
            let empty = empty_tree_hash(cwd).await?;
            result = numstat(
                "GitVcsDriver.statusDetails.numstat",
                cwd,
                &empty,
                Vec::new(),
            )
            .await?;
        }
        if result.exit_code != 0 {
            return Err(GitCommandError {
                argument_count: Some(6),
                exit_code: Some(result.exit_code),
                stdout_length: Some(js_len(&result.stdout)),
                stderr_length: Some(js_len(&result.stderr)),
                ..GitCommandError::new(
                    "GitVcsDriver.statusDetails.numstat",
                    "git",
                    cwd,
                    "git diff-index HEAD --numstat failed.",
                )
            });
        }
        Ok(parse_numstat(&result.stdout))
    };
    let remote_future = async {
        let has_remote = driver::has_any_remote(cwd).await;
        let default = if has_remote {
            driver::resolve_primary_default_branch_name(cwd).await
        } else {
            None
        };
        (has_remote, default)
    };
    let (status, numstat_entries, (has_primary_remote, default_branch)) =
        tokio::join!(status_future, numstat_future, remote_future);
    let status = status?;
    if status.exit_code != 0 {
        if driver::is_non_repository_stderr(&status.stderr) {
            return Ok(non_repository_local());
        }
        return Err(GitCommandError {
            argument_count: Some(status_args.len()),
            exit_code: Some(status.exit_code),
            stdout_length: Some(js_len(&status.stdout)),
            stderr_length: Some(js_len(&status.stderr)),
            ..GitCommandError::new(
                "GitVcsDriver.statusDetails.status",
                "git",
                cwd,
                "Git status failed.",
            )
        });
    }
    let numstat_entries = numstat_entries?;
    let mut ref_name: Option<String> = None;
    let mut has_changes = false;
    let mut without_numstat: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut untracked_roots = Vec::new();
    let records: Vec<&str> = status.stdout.split('\0').collect();
    let mut i = 0;
    while i < records.len() {
        let line = records[i];
        if let Some(value) = line.strip_prefix("# branch.head ") {
            let value = trim_ascii(value);
            ref_name = (value != "(detached)" && value != "(unknown)").then(|| value.to_owned());
        } else if !line.is_empty() && !line.starts_with('#') {
            has_changes = true;
            if let Some(path) = parse_porcelain_path(line) {
                if seen.insert(path.clone()) {
                    without_numstat.push(path.clone());
                }
                if line.starts_with("? ") {
                    untracked_roots.push(path);
                }
            }
            if line.starts_with("2 ") {
                i += 1;
                if let Some(original) = records.get(i).filter(|o| !o.is_empty())
                    && seen.insert((*original).to_owned())
                {
                    without_numstat.push((*original).to_owned());
                }
            }
        }
        i += 1;
    }
    let is_default = ref_name.as_deref().is_some_and(|name| {
        Some(name) == default_branch.as_deref()
            || (default_branch.is_none() && (name == "main" || name == "master"))
    });
    let branch_changes = if include_branch_changes {
        branch_change_totals(
            root.as_deref().unwrap_or(cwd),
            ref_name.as_deref(),
            &untracked_roots,
            index.as_deref(),
        )
        .await
        .ok()
    } else {
        None
    };
    let mut stats: Vec<(String, u64, u64)> = Vec::new();
    let mut by_path: HashMap<String, usize> = HashMap::new();
    for (path, add, del) in numstat_entries {
        match by_path.get(&path) {
            Some(&at) => {
                stats[at].1 += add;
                stats[at].2 += del;
            }
            None => {
                by_path.insert(path.clone(), stats.len());
                stats.push((path, add, del));
            }
        }
    }
    let (mut insertions, mut deletions) = (0u64, 0u64);
    for (_, add, del) in &stats {
        insertions += add;
        deletions += del;
    }
    for path in without_numstat {
        if !by_path.contains_key(&path) {
            stats.push((path, 0, 0));
        }
    }
    stats.sort_by(|a, b| locale_compare(&a.0, &b.0));
    let mut working_tree = json!({
        "files": stats.iter().map(|(p, a, d)| json!({"path": p, "insertions": a, "deletions": d})).collect::<Vec<_>>(),
        "insertions": insertions,
        "deletions": deletions,
    });
    if let Some(root) = &root {
        working_tree["rootPath"] = json!(root);
    }
    let mut local = json!({
        "isRepo": true,
        "hasPrimaryRemote": has_primary_remote,
        "isDefaultRef": is_default,
        "refName": ref_name,
        "hasWorkingTreeChanges": has_changes,
        "workingTree": working_tree,
    });
    if has_primary_remote && let Some(provider) = hosting_provider(cwd).await {
        local["sourceControlProvider"] = provider;
    }
    if let Some(changes) = branch_changes {
        local["branchChanges"] = changes;
    }
    Ok(in_status_order(local))
}

/// Fetch state per `(gitCommonDir, remote)`: last success or failure streak, and a fetch running.
struct FetchState {
    fresh_until: Instant,
    failures: u32,
    running: Option<tokio::sync::watch::Receiver<bool>>,
}

fn fetches() -> &'static Mutex<HashMap<String, FetchState>> {
    static FETCHES: OnceLock<Mutex<HashMap<String, FetchState>>> = OnceLock::new();
    FETCHES.get_or_init(Default::default)
}

/// `refreshStatusUpstreamIfStale`: fetches the upstream's remote at most every 15 seconds (with
/// backoff after failures), waiting at most five seconds for it. Returns the remote name read.
pub async fn refresh_upstream_if_stale(cwd: &str, head_ref: Option<&str>) -> Option<String> {
    let head_ref = match head_ref {
        Some(h) => h.to_owned(),
        None => trim_ascii(
            &driver::stdout(
                "GitVcsDriver.refreshStatusUpstreamIfStale.headRef",
                cwd,
                &["symbolic-ref", "--quiet", "HEAD"],
                true,
            )
            .await
            .ok()?,
        )
        .to_owned(),
    };
    if head_ref.is_empty() {
        return None;
    }
    let result = driver::exec(
        "GitVcsDriver.refreshStatusUpstreamIfStale.upstreamRemote",
        cwd,
        &["for-each-ref", "--format=%(upstream:remotename)", &head_ref],
        Opts::lenient(),
    )
    .await
    .ok()?;
    if result.exit_code != 0 {
        return None;
    }
    let remote = trim_ascii(&result.stdout).to_owned();
    if remote.is_empty() || remote == "." {
        return Some(remote);
    }
    let common = driver::repository_paths(cwd).await?.git_common_dir;
    let key = format!("{common}\0{remote}");
    let waiter = {
        let mut map = fetches()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state = map.entry(key.clone()).or_insert(FetchState {
            fresh_until: Instant::now(),
            failures: 0,
            running: None,
        });
        if let Some(running) = &state.running {
            Some(running.clone())
        } else if Instant::now() < state.fresh_until {
            None
        } else {
            let (tx, rx) = tokio::sync::watch::channel(false);
            state.running = Some(rx.clone());
            let fetch_cwd = if paths::basename(&common) == ".git" {
                paths::dirname(&common)
            } else {
                common.clone()
            };
            let remote_name = remote.clone();
            let key = key.clone();
            tokio::spawn(async move {
                let ok = driver::exec(
                    "GitVcsDriver.refreshStatusUpstream",
                    &fetch_cwd,
                    &[
                        "--git-dir",
                        &common,
                        "fetch",
                        "--quiet",
                        "--no-write-fetch-head",
                        "--",
                        &remote_name,
                    ],
                    Opts {
                        timeout_ms: Some(STATUS_UPSTREAM_FETCH_TIMEOUT_MS),
                        env: [
                            ("GCM_INTERACTIVE", "never"),
                            ("GIT_ASKPASS", ""),
                            ("GIT_TERMINAL_PROMPT", "0"),
                            ("SSH_ASKPASS", ""),
                            ("SSH_ASKPASS_REQUIRE", "never"),
                        ]
                        .iter()
                        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                        .collect(),
                        ..Opts::default()
                    },
                )
                .await
                .is_ok();
                let mut map = fetches()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(state) = map.get_mut(&key) {
                    state.running = None;
                    if ok {
                        state.failures = 0;
                        state.fresh_until = Instant::now() + STATUS_UPSTREAM_REFRESH_INTERVAL;
                    } else {
                        state.failures += 1;
                        let backoff = Duration::from_secs(30)
                            .saturating_mul(2u32.saturating_pow(state.failures - 1))
                            .min(Duration::from_secs(15 * 60));
                        state.fresh_until = Instant::now() + backoff;
                    }
                }
                let _ = tx.send(true);
            });
            Some(rx)
        }
    };
    if let Some(mut waiter) = waiter {
        let _ = tokio::time::timeout(
            STATUS_UPSTREAM_REFRESH_TIMEOUT,
            waiter.wait_for(|done| *done),
        )
        .await;
    }
    Some(remote)
}

/// `GitManager.readRemoteStatus` over `readStatusDetailsRemote`. The pull request lookup needs the
/// forge layer, so `pr` is always null here.
pub async fn remote_status(
    cwd: &str,
    refresh_upstream: bool,
) -> Result<Option<Value>, GitCommandError> {
    Ok(remote_status_details(cwd, refresh_upstream)
        .await?
        .map(|(value, _)| value))
}

/// What the status pull request lookup reads off `statusDetailsRemote`.
pub struct RemoteDetails {
    pub branch: Option<String>,
    pub upstream_ref: Option<String>,
    pub default_branch: Option<String>,
    pub is_default_branch: bool,
    pub has_primary_remote: bool,
}

/// `statusDetailsRemote` as the remote status part, with the details its pull request lookup
/// takes.
pub async fn remote_status_details(
    cwd: &str,
    refresh_upstream: bool,
) -> Result<Option<(Value, RemoteDetails)>, GitCommandError> {
    if !std::path::Path::new(cwd).is_dir() {
        return Ok(None);
    }
    let head = driver::exec(
        "GitVcsDriver.statusDetailsRemote.branch",
        cwd,
        &["rev-parse", "--symbolic-full-name", "HEAD"],
        Opts {
            env: vec![("LANGUAGE".into(), "C".into())],
            ..Opts::lenient()
        },
    )
    .await?;
    let (branch, head_ref) = if head.exit_code != 0 {
        if driver::is_non_repository_stderr(&head.stderr) {
            return Ok(None);
        }
        if !driver::is_unborn_head_stderr(&head.stderr) {
            return Err(GitCommandError {
                argument_count: Some(3),
                exit_code: Some(head.exit_code),
                stdout_length: Some(js_len(&head.stdout)),
                stderr_length: Some(js_len(&head.stderr)),
                ..GitCommandError::new(
                    "GitVcsDriver.statusDetailsRemote.branch",
                    "git",
                    cwd,
                    "Git branch lookup failed.",
                )
            });
        }
        let value = driver::stdout(
            "GitVcsDriver.statusDetailsRemote.unbornBranch",
            cwd,
            &["symbolic-ref", "--quiet", "HEAD"],
            false,
        )
        .await?;
        (branch_from_head_ref(&value), String::new())
    } else {
        (
            branch_from_head_ref(&head.stdout),
            trim_ascii(&head.stdout).to_owned(),
        )
    };
    let mut upstream_remote = None;
    if refresh_upstream {
        upstream_remote = refresh_upstream_if_stale(
            cwd,
            Some(if head_ref.starts_with("refs/") {
                &head_ref
            } else {
                ""
            }),
        )
        .await;
    }
    let status_branch = branch
        .as_ref()
        .filter(|_| head_ref.starts_with("refs/heads/"))
        .cloned();
    let upstream_ref = if upstream_remote.as_deref() == Some("") {
        None
    } else {
        let spec = match &status_branch {
            Some(name) => format!("{name}@{{upstream}}"),
            None => "@{upstream}".into(),
        };
        driver::exec(
            "GitVcsDriver.readCurrentUpstreamRef",
            cwd,
            &["rev-parse", "--symbolic-full-name", &spec],
            Opts::lenient(),
        )
        .await
        .ok()
        .filter(|r| r.exit_code == 0)
        .map(|r| trim_ascii(&r.stdout).to_owned())
        .filter(|r| !r.is_empty())
    };
    let (mut ahead, mut behind) = (0u64, 0u64);
    if upstream_ref.is_some() {
        let range = match &status_branch {
            Some(name) => format!("{head_ref}...{name}@{{upstream}}"),
            None => "HEAD...@{upstream}".into(),
        };
        if let Ok(result) = driver::exec(
            "GitVcsDriver.statusDetailsRemote.divergence",
            cwd,
            &["rev-list", "--left-right", "--count", &range],
            Opts::lenient(),
        )
        .await
            && result.exit_code == 0
        {
            let mut parts = result.stdout.split_whitespace();
            ahead = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
            behind = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        }
    } else if let Some(name) = &branch {
        let head_for_count = if status_branch.is_some() {
            head_ref.as_str()
        } else {
            "HEAD"
        };
        ahead = driver::ahead_count_against_base(cwd, name, head_for_count).await;
    }
    let has_primary_remote = driver::has_any_remote(cwd).await;
    let default_branch = if has_primary_remote {
        driver::resolve_primary_default_branch_name(cwd).await
    } else {
        None
    };
    let is_default = branch.as_deref().is_some_and(|name| {
        Some(name) == default_branch.as_deref()
            || (default_branch.is_none() && (name == "main" || name == "master"))
    });
    let ahead_of_default = match &branch {
        Some(name) if !is_default => {
            if upstream_ref.is_none() {
                ahead
            } else {
                driver::ahead_count_against_base(cwd, name, "HEAD").await
            }
        }
        _ => 0,
    };
    let value = json!({
        "hasUpstream": upstream_ref.is_some(),
        "aheadCount": ahead,
        "behindCount": behind,
        "aheadOfDefaultCount": ahead_of_default,
        "pr": null,
    });
    Ok(Some((
        value,
        RemoteDetails {
            branch,
            upstream_ref,
            default_branch,
            is_default_branch: is_default,
            has_primary_remote,
        },
    )))
}

fn branch_from_head_ref(value: &str) -> Option<String> {
    trim_ascii(value)
        .strip_prefix("refs/heads/")
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// `readBranchPickerRefs` + worktree stamp, hashed: the digest clients compare to decide whether
/// their branch list is stale (`readRefSnapshot`).
pub async fn ref_snapshot_digest(cwd: &str) -> Option<String> {
    let refs = driver::exec(
        "GitVcsDriver.readBranchPickerRefs",
        cwd,
        &["show-ref", "--head"],
        Opts {
            max_output_bytes: Some(16 * 1024 * 1024),
            ..Opts::lenient()
        },
    )
    .await
    .ok()?;
    if refs.exit_code != 0 || refs.stdout_truncated {
        return None;
    }
    let visible: String = refs
        .stdout
        .split_inclusive('\n')
        .filter(|line| !line.contains(" refs/t3/"))
        .collect();
    let head = driver::exec(
        "GitVcsDriver.readBranchPickerRefs",
        cwd,
        &["symbolic-ref", "--quiet", "HEAD"],
        Opts::lenient(),
    )
    .await
    .ok()?;
    if head.exit_code != 0 && head.exit_code != 1 {
        return None;
    }
    let common = driver::repository_paths(cwd).await?.git_common_dir;
    let shallow = std::fs::read_to_string(paths::join(&[&common, "shallow"])).unwrap_or_default();
    let (_, stamp) = driver::worktree_branch_paths(&common).await?;
    let snapshot = format!("{visible}\0{}\0{shallow}\0{stamp}", head.stdout);
    let digest = Sha256::digest(snapshot.as_bytes());
    Some(digest.iter().take(16).map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_porcelain_paths_with_spaces() {
        assert_eq!(
            parse_porcelain_path("? space dir/a b.txt").as_deref(),
            Some("space dir/a b.txt")
        );
        assert_eq!(
            parse_porcelain_path("1 .M N... 100644 100644 100644 abc def README.md").as_deref(),
            Some("README.md")
        );
        assert_eq!(parse_porcelain_path("# branch.head main"), None);
    }

    #[test]
    fn parses_numstat_records_and_renames() {
        let files = parse_numstat("3\t1\ta.txt\0-\t-\tlogo.png\x002\t0\t\0old.txt\0new.txt\0");
        assert_eq!(files[0], ("a.txt".into(), 3, 1));
        assert_eq!(files[1], ("logo.png".into(), 0, 0));
        assert_eq!(files[2], ("new.txt".into(), 2, 0));
    }
}
