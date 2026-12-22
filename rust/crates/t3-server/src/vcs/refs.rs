//! Branch and worktree operations (`listRefs`, `createRef`, `switchRef`, `pullCurrentBranch`,
//! `initRepo`, `createWorktree`, `removeWorktree` in `GitVcsDriverCore.ts`).

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::driver::{self, GitCommandError, Opts, js_len, trim_ascii};
use super::process::Output;
use super::worktree_removal;
use crate::workspace::paths;

const GIT_LIST_BRANCHES_DEFAULT_LIMIT: usize = 100;

fn fold(text: &str) -> String {
    text.to_lowercase().replace('ς', "σ")
}

/// `refSearchMatches` (NFD comparison approximated by the composed one).
fn ref_search_matches(name: &str, query: &str) -> bool {
    fold(name).contains(&fold(query))
}

struct Snapshot {
    default_branch: Option<String>,
    local: Vec<(Value, i64)>,
    remote: Vec<(Value, i64)>,
    has_primary_remote: bool,
}

/// `parseRemoteRefWithRemoteNames`: the longest remote name prefixing the ref.
fn parse_remote_ref(name: &str, remotes: &[String]) -> Option<(String, String)> {
    let mut sorted: Vec<&String> = remotes.iter().collect();
    sorted.sort_by_key(|r| std::cmp::Reverse(r.len()));
    sorted.into_iter().find_map(|remote| {
        let branch = name.strip_prefix(&format!("{remote}/"))?;
        (!branch.is_empty()).then(|| (remote.clone(), branch.to_owned()))
    })
}

async fn read_snapshot(git_common_dir: &str) -> Result<Snapshot, GitCommandError> {
    let cwd = if paths::basename(git_common_dir) == ".git" {
        paths::dirname(git_common_dir)
    } else {
        git_common_dir.to_owned()
    };
    let worktrees = driver::worktree_branch_paths(git_common_dir)
        .await
        .map(|(p, _)| p)
        .unwrap_or_default();
    let refs = driver::exec(
        "GitVcsDriver.listRefs.snapshotRefs",
        &cwd,
        &[
            "--git-dir",
            git_common_dir,
            "for-each-ref",
            "--format=%(refname)%09%(committerdate:unix)%09%(symref)%09%(upstream)",
            "refs/heads",
            "refs/remotes",
        ],
        Opts {
            timeout_ms: Some(30_000),
            max_output_bytes: Some(16 * 1024 * 1024),
            fallback_detail: Some("Git ref snapshot enumeration failed.".into()),
            env: vec![("LANGUAGE".into(), "C".into())],
            ..Opts::default()
        },
    )
    .await?;
    let remotes = driver::list_remote_names(&cwd, &["--git-dir", git_common_dir]).await;
    let origin_default =
        driver::resolve_default_branch_name(&cwd, "origin", &["--git-dir", git_common_dir]).await;
    let fallback_remote = (origin_default.is_none() && !remotes.iter().any(|r| r == "origin"))
        .then(|| remotes.first().cloned())
        .flatten();
    let default_branch = match &fallback_remote {
        None => origin_default,
        Some(remote) => {
            driver::resolve_default_branch_name(&cwd, remote, &["--git-dir", git_common_dir]).await
        }
    };
    let default_remote = fallback_remote.unwrap_or_else(|| "origin".into());
    let mut local = Vec::new();
    let mut remote = Vec::new();
    for line in refs.stdout.split('\n').filter(|l| !l.is_empty()) {
        let mut parts = line.split('\t');
        let (Some(full), last, symref, upstream) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if full.is_empty() || symref.is_some_and(|s| !s.is_empty()) {
            continue;
        }
        let last_commit: i64 = last.and_then(|s| s.parse().ok()).unwrap_or(0);
        if let Some(name) = full.strip_prefix("refs/heads/") {
            let mut entry = json!({
                "name": name,
                "current": false,
                "isRemote": false,
                "isDefault": Some(name) == default_branch.as_deref(),
                "worktreePath": worktrees.get(name),
            });
            if let Some(upstream) = upstream.filter(|u| !u.is_empty()) {
                entry["upstreamRef"] = json!(upstream);
            }
            local.push((entry, last_commit));
        } else if let Some(name) = full.strip_prefix("refs/remotes/") {
            let parsed = parse_remote_ref(name, &remotes);
            let is_default = default_branch.as_ref().is_some_and(|d| {
                parsed
                    .as_ref()
                    .is_some_and(|(r, b)| *r == default_remote && b == d)
            });
            let mut entry = json!({"name": name, "current": false, "isRemote": true, "isDefault": is_default, "worktreePath": null});
            if let Some((remote_name, _)) = parsed {
                entry["remoteName"] = json!(remote_name);
            }
            remote.push((entry, last_commit));
        }
    }
    let order = |a: &(Value, i64), b: &(Value, i64)| {
        b.1.cmp(&a.1).then_with(|| {
            crate::workspace::entries::locale_compare(
                a.0["name"].as_str().unwrap_or(""),
                b.0["name"].as_str().unwrap_or(""),
            )
        })
    };
    local.sort_by(order);
    remote.sort_by(order);
    Ok(Snapshot {
        default_branch,
        local,
        remote,
        has_primary_remote: !remotes.is_empty(),
    })
}

/// `vcs.listRefs`.
pub async fn list_refs(input: &Value) -> Result<Value, GitCommandError> {
    let cwd = input["cwd"].as_str().unwrap_or_default();
    let Some(repo) = driver::repository_paths(cwd).await else {
        return Ok(
            json!({"refs": [], "isRepo": false, "hasPrimaryRemote": false, "nextCursor": null, "totalCount": 0}),
        );
    };
    let is_at_root = std::fs::canonicalize(cwd)
        .ok()
        .map(|p| paths::relative(&repo.worktree_root, &p.to_string_lossy()).is_empty());
    let (snapshot, current) = tokio::join!(
        read_snapshot(&repo.git_common_dir),
        driver::current_branch(cwd)
    );
    let snapshot = snapshot?;
    let current = current.ok().flatten();
    let query = input["query"].as_str();
    let refresh = input["refresh"].as_bool() == Some(true);
    let mut locals: Vec<Value> = Vec::new();
    if let Some(name) = &current
        && !snapshot
            .local
            .iter()
            .any(|(r, _)| r["name"] == name.as_str())
        && driver::branch_exists(cwd, name).await
    {
        locals.push(json!({"name": name, "current": true, "isRemote": false, "isDefault": Some(name) == snapshot.default_branch.as_ref(), "worktreePath": repo.worktree_root}));
    }
    if refresh
        && let Some(queried) = query
        && Some(queried) != current.as_deref()
        && !snapshot.local.iter().any(|(r, _)| r["name"] == queried)
        && driver::branch_exists(cwd, queried).await
    {
        locals.push(json!({"name": queried, "current": false, "isRemote": false, "isDefault": Some(queried) == snapshot.default_branch.as_deref(), "worktreePath": null}));
    }
    for (entry, _) in &snapshot.local {
        let mut entry = entry.clone();
        let is_current = current.as_deref() == entry["name"].as_str();
        entry["current"] = json!(is_current);
        if is_current {
            entry["worktreePath"] = json!(repo.worktree_root);
        } else if entry["worktreePath"] == repo.worktree_root.as_str() {
            entry["worktreePath"] = Value::Null;
        }
        locals.push(entry);
    }
    let local_names: std::collections::HashSet<String> = locals
        .iter()
        .filter_map(|r| r["name"].as_str().map(str::to_owned))
        .collect();
    let include_matching = input["includeMatchingRemoteRefs"].as_bool() == Some(true);
    let ref_kind = input["refKind"].as_str().unwrap_or("all");
    let remotes: Vec<Value> = snapshot
        .remote
        .iter()
        .map(|(r, _)| r.clone())
        .filter(|r| {
            include_matching
                || ref_kind == "remote"
                || !local_names.contains(r["name"].as_str().unwrap_or(""))
        })
        .collect();
    let mut combined: Vec<Value> = locals.into_iter().chain(remotes).collect();
    if !include_matching {
        // `dedupeRemoteBranchesWithLocalMatches`: origin refs a local branch already covers.
        combined.retain(|r| {
            if r["isRemote"] != true || r["remoteName"] != "origin" {
                return true;
            }
            let name = r["name"].as_str().unwrap_or("");
            let local = name.split_once('/').map_or("", |(_, rest)| rest);
            local.is_empty() || !local_names.contains(local)
        });
    }
    let priority = |r: &Value| {
        if r["current"] == true {
            0
        } else if r["isDefault"] == true {
            1
        } else {
            2
        }
    };
    combined.sort_by_key(priority);
    let filtered: Vec<Value> = combined
        .into_iter()
        .filter(|r| match ref_kind {
            "local" => r["isRemote"] != true,
            "remote" => r["isRemote"] == true,
            _ => true,
        })
        .filter(|r| {
            query.is_none_or(|q| {
                q.is_empty() || ref_search_matches(r["name"].as_str().unwrap_or(""), q)
            })
        })
        .collect();
    let cursor = input["cursor"].as_u64().unwrap_or(0) as usize;
    let limit = input["limit"]
        .as_u64()
        .map_or(GIT_LIST_BRANCHES_DEFAULT_LIMIT, |l| l as usize);
    let total = filtered.len();
    let page: Vec<Value> = filtered
        .into_iter()
        .skip(cursor)
        .take(limit)
        .map(in_ref_order)
        .collect();
    let next = (cursor + page.len() < total).then_some(cursor + page.len());
    // `VcsListRefsResult`'s field order, as T3 encodes it.
    let mut result = serde_json::Map::new();
    if let Some(at_root) = is_at_root {
        result.insert("isAtRepositoryRoot".into(), json!(at_root));
    }
    result.insert("refs".into(), json!(page));
    result.insert("isRepo".into(), json!(true));
    result.insert(
        "hasPrimaryRemote".into(),
        json!(snapshot.has_primary_remote),
    );
    result.insert("nextCursor".into(), json!(next));
    result.insert("totalCount".into(), json!(total));
    Ok(Value::Object(result))
}

/// A ref in `VcsRef`'s field order.
fn in_ref_order(entry: Value) -> Value {
    let Value::Object(mut fields) = entry else {
        return entry;
    };
    let mut ordered = serde_json::Map::new();
    for key in [
        "name",
        "isRemote",
        "remoteName",
        "upstreamRef",
        "current",
        "isDefault",
        "worktreePath",
    ] {
        if let Some(value) = fields.remove(key) {
            ordered.insert(key.into(), value);
        }
    }
    ordered.extend(fields);
    Value::Object(ordered)
}

fn refuse_option_like(
    operation: &str,
    cwd: &str,
    name: Option<&str>,
) -> Result<(), GitCommandError> {
    match name {
        // A lone - still means the previous checkout.
        Some(name) if name != "-" && name.starts_with('-') => Err(GitCommandError::new(
            operation,
            "git",
            cwd,
            "Ref names cannot start with '-'.",
        )),
        _ => Ok(()),
    }
}

/// `vcs.createRef`.
pub async fn create_ref(cwd: &str, ref_name: &str, switch: bool) -> Result<Value, GitCommandError> {
    driver::exec(
        "GitVcsDriver.createRef",
        cwd,
        &["branch", "--", ref_name],
        Opts {
            timeout_ms: Some(10_000),
            fallback_detail: Some("git branch create failed".into()),
            ..Opts::default()
        },
    )
    .await?;
    if switch {
        switch_ref(cwd, ref_name).await?;
    }
    Ok(json!({"refName": ref_name}))
}

fn checkout_failure_detail(stderr: &str) -> &'static str {
    let blocked = stderr.lines().any(|l| {
        l.starts_with(
            "error: Your local changes to the following files would be overwritten by checkout:",
        )
    });
    if blocked {
        "Your local changes would be overwritten by switching branches. Commit, stash, or discard them, then switch again."
    } else {
        "git checkout failed"
    }
}

/// `vcs.switchRef`.
pub async fn switch_ref(cwd: &str, ref_name: &str) -> Result<Value, GitCommandError> {
    let quick = Opts {
        timeout_ms: Some(5_000),
        ..Opts::lenient()
    };
    let local_ref = format!("refs/heads/{ref_name}");
    let remote_ref = format!("refs/remotes/{ref_name}");
    let local_args = ["show-ref", "--verify", "--quiet", local_ref.as_str()];
    let remote_args = ["show-ref", "--verify", "--quiet", remote_ref.as_str()];
    let (local_exists, remote_exists) = tokio::join!(
        driver::exec(
            "GitVcsDriver.switchRef.localInputExists",
            cwd,
            &local_args,
            quick.clone()
        ),
        driver::exec(
            "GitVcsDriver.switchRef.remoteExists",
            cwd,
            &remote_args,
            quick.clone()
        ),
    );
    let local_exists = local_exists?.exit_code == 0;
    let remote_exists = remote_exists?.exit_code == 0;
    let tracking = if remote_exists && !local_exists {
        let result = driver::exec(
            "GitVcsDriver.switchRef.localTrackingBranch",
            cwd,
            &[
                "for-each-ref",
                "--format=%(refname:lstrip=2)\t%(upstream)",
                "refs/heads",
            ],
            quick.clone(),
        )
        .await?;
        (result.exit_code == 0)
            .then(|| {
                result.stdout.lines().find_map(|l| {
                    l.split_once('\t')
                        .filter(|(_, u)| *u == remote_ref)
                        .map(|(b, _)| b.to_owned())
                })
            })
            .flatten()
    } else {
        None
    };
    let candidate = if remote_exists && !local_exists && tracking.is_none() {
        let remotes = driver::list_remote_names(cwd, &[]).await;
        Some(parse_remote_ref(ref_name, &remotes).map_or_else(
            || {
                ref_name
                    .split_once('/')
                    .map_or(ref_name.to_owned(), |(_, b)| b.to_owned())
            },
            |(_, b)| b,
        ))
    } else {
        None
    };
    let candidate_exists = match &candidate {
        Some(name) => driver::branch_exists(cwd, name).await,
        None => false,
    };
    let new_tracking = candidate.clone().filter(|_| !candidate_exists);
    let checkout: Vec<String> = if local_exists {
        vec!["checkout".into(), ref_name.into()]
    } else if let Some(name) = &new_tracking {
        vec!["checkout".into(), name.clone()]
    } else if remote_exists && tracking.is_none() {
        match &candidate {
            Some(name) => vec![
                "checkout".into(),
                "--track".into(),
                "-b".into(),
                name.clone(),
                remote_ref.clone(),
            ],
            None => vec!["checkout".into(), "--track".into(), ref_name.into()],
        }
    } else if let (true, Some(branch)) = (remote_exists, &tracking) {
        vec!["checkout".into(), branch.clone()]
    } else {
        vec!["checkout".into(), ref_name.into()]
    };
    refuse_option_like(
        "GitVcsDriver.switchRef",
        cwd,
        checkout.last().map(String::as_str),
    )?;
    if let Some(name) = &new_tracking {
        driver::exec(
            "GitVcsDriver.switchRef.createTrackingBranch",
            cwd,
            &["branch", "--no-track", "--", name, &remote_ref],
            Opts {
                fallback_detail: Some("git branch create failed".into()),
                env: vec![("LANGUAGE".into(), "C".into())],
                ..Opts::default()
            },
        )
        .await?;
        let upstream = format!("--set-upstream-to={remote_ref}");
        if let Err(error) = driver::exec(
            "GitVcsDriver.switchRef.trackRemote",
            cwd,
            &["branch", &upstream, "--", name],
            Opts::default(),
        )
        .await
        {
            let _ = driver::exec(
                "GitVcsDriver.switchRef.removeUntrackedBranch",
                cwd,
                &[
                    "update-ref",
                    "-d",
                    &format!("refs/heads/{name}"),
                    &remote_ref,
                ],
                Opts::lenient(),
            )
            .await;
            return Err(error);
        }
    }
    let mut args: Vec<&str> = checkout.iter().map(String::as_str).collect();
    args.push("--");
    let result = driver::exec(
        "GitVcsDriver.switchRef.checkout",
        cwd,
        &args,
        Opts {
            timeout_ms: Some(u64::MAX / 4),
            env: vec![("LANGUAGE".into(), "C".into())],
            ..Opts::lenient()
        },
    )
    .await?;
    if result.exit_code != 0 {
        return Err(GitCommandError {
            argument_count: Some(args.len()),
            reason: driver::classify_git_failure(&result.stderr),
            exit_code: Some(result.exit_code),
            stdout_length: Some(js_len(&result.stdout)),
            stderr_length: Some(js_len(&result.stderr)),
            ..GitCommandError::new(
                "GitVcsDriver.switchRef.checkout",
                "git",
                cwd,
                checkout_failure_detail(&result.stderr),
            )
        });
    }
    let current = driver::stdout(
        "GitVcsDriver.switchRef.currentBranch",
        cwd,
        &["branch", "--show-current"],
        false,
    )
    .await?;
    let current = trim_ascii(&current);
    Ok(json!({"refName": if current.is_empty() { Value::Null } else { json!(current) }}))
}

/// `vcs.init` (git only).
pub async fn init_repo(cwd: &str) -> Result<(), GitCommandError> {
    driver::exec(
        "GitVcsDriver.initRepo",
        cwd,
        &["init"],
        Opts {
            timeout_ms: Some(10_000),
            fallback_detail: Some("git init failed".into()),
            ..Opts::default()
        },
    )
    .await
    .map(|_| ())
}

pub(crate) fn fetch_failure_detail(stderr: &str) -> Option<&'static str> {
    let lines: Vec<&str> = stderr.lines().map(str::trim).collect();
    let any = |pattern: &str| {
        let re = regex::Regex::new(pattern).expect("valid");
        lines.iter().any(|l| re.is_match(l))
    };
    if any(
        r"(?i)^(?:fatal: (?:Authentication failed|could not read (?:Username|Password))\b|\S+: Permission denied \(publickey)",
    ) {
        return Some(
            "Git could not authenticate with the remote. Check Git credentials or SSH access on the server, then retry.",
        );
    }
    if any(
        r"(?i)^(?:(?:fatal: |ssh: )?Could not resolve host(?:name)?\b|fatal: unable to access .+: (?:Could not resolve host|Failed to connect)\b|ssh: connect to host \S+ port \d+: (?:Connection timed out|Connection refused|Network is unreachable)\b)",
    ) {
        return Some(
            "Git could not reach the remote. Check the server's network connection and remote host, then retry.",
        );
    }
    if any(
        r"(?i)^(?:remote: Repository not found\.?$|fatal: repository .+ not found$|fatal: .+ does not appear to be a git repository$)",
    ) {
        return Some(
            "Git could not access the remote repository. Check the remote URL and repository permissions on the server.",
        );
    }
    if any(
        r#"(?i)^(?:(?:error|fatal): cannot lock ref\b|fatal: Unable to create ['"].+\.lock['"]:|error: fetching ref \S+ failed: (?:incorrect old value provided|reference already exists)$)"#,
    ) {
        return Some(
            "Git could not update a local reference. Another Git operation or a stale lock may be blocking the fetch; check the repository on the server, then retry.",
        );
    }
    if any(r"(?i)^fatal: bad object refs/") {
        return Some(
            "Git found a broken local ref. Check the local repository on the server for a damaged or stray ref, then retry.",
        );
    }
    None
}

/// `vcs.pull` (`pullCurrentBranch`, fast-forward only).
pub async fn pull_current_branch(cwd: &str) -> Result<Value, GitCommandError> {
    let pull_args = ["pull", "--ff-only"];
    let base_error = |detail: &str| GitCommandError {
        argument_count: Some(pull_args.len()),
        ..GitCommandError::new("GitVcsDriver.pullCurrentBranch", "git", cwd, detail)
    };
    let ref_name = driver::current_branch(cwd).await.ok().flatten();
    let mut upstream = driver::exec(
        "GitVcsDriver.readCurrentUpstreamRef",
        cwd,
        &[
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{upstream}",
        ],
        Opts::lenient(),
    )
    .await
    .ok()
    .filter(|r| r.exit_code == 0)
    .map(|r| trim_ascii(&r.stdout).to_owned())
    .filter(|s| !s.is_empty());
    if upstream.is_none()
        && let Some(name) = &ref_name
    {
        let remote = driver::read_config_value(cwd, &format!("branch.{name}.remote")).await;
        let merge = driver::read_config_value(cwd, &format!("branch.{name}.merge")).await;
        if let (Some(remote), Some(merge)) = (remote, merge) {
            let merge = merge
                .strip_prefix("refs/heads/")
                .unwrap_or(&merge)
                .to_owned();
            upstream = Some(if remote == "." {
                merge
            } else {
                format!("{remote}/{merge}")
            });
        }
    }
    let Some(ref_name) = ref_name else {
        return Err(base_error("Cannot pull from detached HEAD."));
    };
    let Some(upstream) = upstream else {
        return Err(base_error(
            "Current branch has no upstream configured. Push with upstream first.",
        ));
    };
    let head = || {
        driver::stdout(
            "GitVcsDriver.pullCurrentBranch.beforeSha",
            cwd,
            &["rev-parse", "HEAD"],
            true,
        )
    };
    let before = head().await?.trim().to_owned();
    let result = driver::exec(
        "GitVcsDriver.pullCurrentBranch.pull",
        cwd,
        &pull_args,
        Opts {
            timeout_ms: Some(u64::MAX / 4),
            env: vec![("LANGUAGE".into(), "C".into())],
            ..Opts::lenient()
        },
    )
    .await?;
    if result.exit_code != 0 {
        return Err(GitCommandError {
            argument_count: Some(pull_args.len()),
            reason: driver::classify_git_failure(&result.stderr),
            exit_code: Some(result.exit_code),
            stdout_length: Some(js_len(&result.stdout)),
            stderr_length: Some(js_len(&result.stderr)),
            ..GitCommandError::new(
                "GitVcsDriver.pullCurrentBranch.pull",
                "git",
                cwd,
                fetch_failure_detail(&result.stderr).unwrap_or("git pull failed"),
            )
        });
    }
    let after = head().await?.trim().to_owned();
    Ok(json!({
        "status": if !before.is_empty() && before == after { "skipped_up_to_date" } else { "pulled" },
        "refName": ref_name,
        "upstreamRef": upstream,
    }))
}

/// `vcs.createWorktree` for a project without a task folder plan (`createWorktree`).
pub async fn create_worktree(
    input: &Value,
    worktrees_directory: &str,
) -> Result<Value, GitCommandError> {
    create_worktree_with(input, worktrees_directory, None, None).await
}

/// `createWorktree` with its progress callbacks and the project's `worktreeSubmodules`. `path`
/// puts the worktree back at a folder it had before; new worktrees get their own.
pub async fn create_worktree_with(
    input: &Value,
    worktrees_directory: &str,
    progress: Option<std::sync::Arc<dyn super::worktree_create::Progress>>,
    submodules: Option<&str>,
) -> Result<Value, GitCommandError> {
    let cwd = input["cwd"].as_str().unwrap_or_default();
    let ref_name = input["refName"].as_str().unwrap_or_default();
    let new_ref = input["newRefName"].as_str();
    let base_ref = input["baseRefName"].as_str();
    refuse_option_like("GitVcsDriver.createWorktree", cwd, Some(ref_name))?;
    refuse_option_like("GitVcsDriver.createWorktree", cwd, new_ref)?;
    let prefix = driver::exec(
        "GitVcsDriver.createWorktree.checkRoot",
        cwd,
        &["rev-parse", "--show-prefix"],
        Opts {
            timeout_ms: Some(5_000),
            ..Opts::default()
        },
    )
    .await?;
    if !prefix.stdout.trim().is_empty() {
        let tracked = driver::exec(
            "GitVcsDriver.createWorktree.checkTracked",
            cwd,
            &["rev-parse", "--verify", "--quiet", "HEAD:./"],
            Opts {
                timeout_ms: Some(5_000),
                ..Opts::lenient()
            },
        )
        .await?;
        if tracked.exit_code != 0 {
            let root = driver::repository_root(cwd).await;
            return Err(GitCommandError::new(
                "GitVcsDriver.createWorktree",
                "git worktree add",
                cwd,
                format!(
                    "Cannot create a worktree from \"{cwd}\" because it is not tracked by the Git repository at \"{}\" that contains it. Add the repository root as a project to create a worktree of that repository, or run git init in the project folder to give it its own repository.",
                    root.as_deref().unwrap_or("an ancestor folder")
                ),
            ));
        }
    }
    let target = new_ref.unwrap_or(ref_name);
    let common = super::git::read_git_common_dir(cwd)
        .await
        .unwrap_or_default();
    let repo_name = paths::basename(&paths::resolve(&[cwd]));
    let hash = Sha256::digest(format!("{common}\0{target}").as_bytes());
    let hex: String = hash.iter().take(8).map(|b| format!("{b:02x}")).collect();
    let mut short = String::new();
    for c in target.replace('/', "-").chars() {
        if short.len() + c.len_utf8() > 23 {
            break;
        }
        short.push(c);
    }
    let base_path = paths::join(&[worktrees_directory, &repo_name, &format!("{short}-{hex}")]);
    // Read before the branch exists, so a missing pattern file leaves nothing behind.
    let sparse = super::worktree_create::sparse_patterns(cwd, ref_name).await?;
    // Older Git still creates worktrees, but cannot prove which registration is this call's.
    let lock_reason = match new_ref {
        Some(_) => super::worktree_create::lock_reason(cwd).await,
        None => None,
    };
    if let Some(new_ref) = new_ref {
        let start = if ref_name == "-" { "@{-1}" } else { ref_name };
        driver::exec(
            "GitVcsDriver.createWorktree.createBranch",
            cwd,
            &["branch", "--no-track", "--", new_ref, start],
            Opts {
                fallback_detail: Some("git branch failed".into()),
                env: vec![("LANGUAGE".into(), "C".into())],
                ..Opts::default()
            },
        )
        .await?;
        let start_ref = driver::exec(
            "GitVcsDriver.createWorktree.createBranch.resolveStartPoint",
            cwd,
            &["rev-parse", "--symbolic-full-name", start],
            Opts::lenient(),
        )
        .await
        .ok()
        .filter(|r| r.exit_code == 0)
        .map(|r| trim_ascii(&r.stdout).to_owned())
        .unwrap_or_default();
        if start_ref.starts_with("refs/remotes/") {
            let _ = driver::exec(
                "GitVcsDriver.createWorktree.createBranch.track",
                cwd,
                &[
                    "branch",
                    &format!("--set-upstream-to={start_ref}"),
                    "--",
                    new_ref,
                ],
                Opts::default(),
            )
            .await;
        }
    }
    let base = match (new_ref, base_ref) {
        (Some(_), Some(base)) => super::worktree::resolve_branch_base(cwd, base).await,
        _ => None,
    };
    let worktree_path = match input["path"].as_str() {
        Some(path) => paths::resolve(&[cwd, path]),
        None => {
            let mut free = base_path.clone();
            let mut suffix = 2;
            while std::path::Path::new(&free).exists() {
                free = format!("{base_path}-{suffix}");
                suffix += 1;
            }
            free
        }
    };
    let workers = driver::read_config_value(cwd, "checkout.workers")
        .await
        .unwrap_or_else(|| "0".into());
    let workers_arg = format!("checkout.workers={workers}");
    let mut add_args = vec!["-c", &workers_arg, "worktree", "add"];
    if sparse.is_some() {
        add_args.push("--no-checkout");
    }
    if let Some(reason) = &lock_reason {
        add_args.extend(["--lock", "--reason", reason]);
    }
    add_args.extend(["--", &worktree_path, target]);
    // Git prints checkout progress to a pipe only once its delay passes; 0 forces it through.
    let (lines, progress_task) = match &progress {
        Some(progress) => {
            let progress = progress.clone();
            let (sender, task) = super::worktree_create::line_sink(move |line| {
                if let Some(percent) = super::worktree_create::checkout_percent(line) {
                    progress.checkout(percent);
                }
            });
            (Some(sender), Some(task))
        }
        None => (None, None),
    };
    let mut env = vec![("LANGUAGE".to_owned(), "C".to_owned())];
    if lines.is_some() {
        env.push(("GIT_PROGRESS_DELAY".into(), "0".into()));
    }
    let checkout = Opts {
        timeout_ms: Some(u64::MAX / 4),
        env,
        // Hooks and filter drivers may print without bound; only progress lines are read.
        append_truncation_marker: true,
        lines,
        ..Opts::default()
    };
    let mut created = driver::exec(
        "GitVcsDriver.createWorktree",
        cwd,
        &add_args,
        Opts {
            fallback_detail: Some("git worktree add failed".into()),
            ..checkout.clone()
        },
    )
    .await
    .map(|_| ());
    if let (Ok(()), Some(patterns)) = (&created, sparse) {
        created = super::worktree_create::sparse_checkout(
            &worktree_path,
            patterns,
            &workers_arg,
            checkout.clone(),
        )
        .await;
        // A worktree without its files is no use. A locked one refuses removal, so one that
        // carries the lock reason is unlocked first.
        if created.is_err() {
            match &lock_reason {
                Some(reason) => {
                    super::worktree_create::release_registration(cwd, reason, true).await;
                }
                None => {
                    let _ = remove_worktree(cwd, &worktree_path, true).await;
                }
            }
        }
    }
    drop(checkout);
    if let (Ok(()), Some(progress)) = (&created, &progress) {
        progress.claimed(&worktree_path);
    }
    if let Some(task) = progress_task {
        let _ = task.await;
    }
    if let Some(reason) = &lock_reason {
        super::worktree_create::release_registration(cwd, reason, false).await;
    }
    if let Err(error) = created {
        if let Some(new_ref) = new_ref {
            let _ = driver::exec(
                "GitVcsDriver.createWorktree.deleteBranch",
                cwd,
                &["branch", "-D", "--", new_ref],
                Opts::lenient(),
            )
            .await;
        }
        return Err(error);
    }
    super::worktree_create::update_submodules(&worktree_path, submodules, progress).await;
    // Before the worktree is returned: a refresh holds index.lock, so running it in the
    // background would race the setup script's and the agent's own git commands.
    super::worktree_create::refresh_index(&worktree_path).await;
    if let (Some(new_ref), Some((base_ref, base_branch))) = (new_ref, base) {
        let mut entries = vec![(driver::branch_base_config_key(new_ref), base_branch)];
        // The base key names a branch on the host; this one keeps the remote it came from.
        if base_ref.starts_with("refs/remotes/") {
            entries.push((format!("branch.{new_ref}.t3-merge-base-ref"), base_ref));
        }
        for (key, value) in entries {
            let _ = driver::exec(
                "GitVcsDriver.writeConfigValue",
                cwd,
                &["config", &key, &value],
                Opts::default(),
            )
            .await;
        }
    }
    Ok(json!({"worktree": {"path": worktree_path, "refName": target}}))
}

/// The last step of `vcs.removeWorktree`, with the arguments that ran.
struct StableRun;

impl worktree_removal::Run for StableRun {
    async fn run(&self, args: &[&str], cwd: &str) -> Result<Output, GitCommandError> {
        driver::exec(
            "GitVcsDriver.removeWorktree",
            cwd,
            args,
            Opts {
                timeout_ms: Some(worktree_removal::WORKTREE_REMOVE_TIMEOUT_MS),
                env: vec![("LANGUAGE".into(), "C".into())],
                ..Opts::lenient()
            },
        )
        .await
    }
}

/// `vcs.removeWorktree` (`removeWorktree`).
pub async fn remove_worktree(cwd: &str, path: &str, force: bool) -> Result<(), GitCommandError> {
    // Git also matches a worktree by its short name, which can name a different folder than this
    // path. Resolving it once keeps Git and the folder deletion on one directory.
    let target = paths::resolve(&[cwd, path]);
    let (result, argument_count) = Box::pin(worktree_removal::remove_linked_worktree(
        worktree_removal::Removal {
            operation: "GitVcsDriver.removeWorktree",
            cwd,
            worktree_path: &target,
            force,
        },
        &StableRun,
    ))
    .await?;
    if result.exit_code == 0 {
        return Ok(());
    }
    let lower = result.stderr.to_lowercase();
    let missing =
        lower.contains("is not a working tree") || lower.contains("cannot remove working tree");
    if missing && !std::path::Path::new(&target).exists() {
        return super::git::prune_worktrees(cwd).await;
    }
    Err(GitCommandError {
        argument_count: Some(argument_count),
        exit_code: Some(result.exit_code),
        stdout_length: Some(js_len(&result.stdout)),
        stderr_length: Some(js_len(&result.stderr)),
        ..GitCommandError::new(
            "GitVcsDriver.removeWorktree",
            "git",
            cwd,
            "git worktree remove failed",
        )
    })
}
