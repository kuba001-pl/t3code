//! Review RPCs: `review.getDiffPreview`, `review.getDiffFileContents`, `review.getBranchCommits`
//! (`apps/server/src/review/ReviewService.ts` over the review half of `GitVcsDriverCore.ts`).

// Errors carry the whole wire context and are built once per failed request.
#![allow(clippy::result_large_err)]

mod commits;
mod contents;
mod index;
pub(crate) mod numstat;
mod preview;

use serde_json::{Value, json};

use crate::SharedState;
use crate::auth::Session;
use crate::rpc::Reply;
use crate::vcs::driver::{self, GitCommandError, Opts};
use crate::workspace::paths;
use crate::workspace::wire::{die, fail, require, str_field, success};

const FILESYSTEM_READ: &str = "filesystem:read";

/// Handles `tag` if it is a review method.
pub async fn dispatch(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Option<Reply> {
    let subject = match tag {
        "review.getBranchCommits" => "commit list",
        "review.getDiffPreview" => "diff preview",
        "review.getDiffFileContents" => "diff file contents",
        _ => return None,
    };
    if let Some(denied) = require(session, &[FILESYSTEM_READ]) {
        return Some(denied);
    }
    let cwd = match str_field(payload, "cwd") {
        Ok(cwd) if cwd.trim().is_empty() => {
            return Some(die("Expected a non-blank string\n  at [\"cwd\"]"));
        }
        Ok(cwd) => cwd.to_owned(),
        Err(reply) => return Some(reply),
    };
    let operation = format!("ReviewService.{}", &tag["review.".len()..]);
    if let Err(error) = assert_workspace_bound(state, &operation, &cwd, subject).await {
        return Some(fail(error));
    }
    let result = match tag {
        "review.getBranchCommits" => {
            if !is_git_repository(&cwd).await {
                return Some(success(json!({"commits": [], "truncated": false})));
            }
            commits::branch_commits(&cwd, payload["baseRef"].as_str()).await
        }
        "review.getDiffPreview" => {
            if !is_git_repository(&cwd).await {
                return Some(success(empty_preview(&cwd)));
            }
            preview::diff_preview(payload).await
        }
        _ => {
            if !is_git_repository(&cwd).await {
                return Some(fail(json!({
                    "_tag": "VcsUnsupportedOperationError",
                    "operation": "ReviewService.getDiffFileContents",
                    "kind": "unknown",
                    "detail": "Unchanged diff expansion currently requires a Git repository.",
                })));
            }
            contents::file_contents(state, payload).await
        }
    };
    Some(match result {
        Ok(value) => success(value),
        Err(error) => fail(error.to_wire()),
    })
}

fn empty_preview(cwd: &str) -> Value {
    json!({"cwd": cwd, "generatedAt": crate::time::now_iso(), "sources": []})
}

/// `VcsDriverRegistry.detect` for git: a work tree resolves.
async fn is_git_repository(cwd: &str) -> bool {
    driver::repository_root(cwd).await.is_some()
}

fn canonicalize(operation: &str, value: &str) -> Result<String, Value> {
    let resolved = paths::resolve(&[value]);
    match std::fs::canonicalize(&resolved) {
        Ok(real) => Ok(real.to_string_lossy().into_owned()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(resolved),
        Err(error) => Err(json!({
            "_tag": "VcsRepositoryDetectionError",
            "operation": format!("{operation}.canonicalizePath"),
            "cwd": resolved,
            "detail": "Failed to resolve a path while validating the review workspace.",
            "cause": {"name": "PlatformError", "message": error.to_string()},
        })),
    }
}

/// `assertWorkspaceBoundCwd`: the server's cwd or a known workspace.
async fn assert_workspace_bound(
    state: &SharedState,
    operation: &str,
    cwd: &str,
    subject: &str,
) -> Result<(), Value> {
    let base = "ReviewService.assertWorkspaceBoundCwd";
    let candidate = canonicalize(base, cwd)?;
    let root = canonicalize(base, &state.config.cwd.to_string_lossy())?;
    if paths::is_within_root(&candidate, &root)
        || crate::workspace::known::contains(state, &candidate).await
    {
        return Ok(());
    }
    Err(json!({
        "_tag": "VcsRepositoryDetectionError",
        "operation": operation,
        "cwd": cwd,
        "detail": format!("Review {subject} cwd must stay within the configured workspace root."),
    }))
}

/// `GitCommandError` with `gitCommandContext` fields.
fn command_error(
    operation: &str,
    cwd: &str,
    args: usize,
    detail: impl Into<String>,
) -> GitCommandError {
    GitCommandError {
        argument_count: Some(args),
        ..GitCommandError::new(operation, "git", cwd, detail)
    }
}

/// `executeGit` with a capped output, as the review reads run it.
async fn git(
    operation: &str,
    cwd: &str,
    args: &[&str],
    opts: Opts,
) -> Result<crate::vcs::process::Output, GitCommandError> {
    driver::exec(operation, cwd, args, opts).await
}

async fn empty_tree_hash(cwd: &str) -> Result<String, GitCommandError> {
    Ok(git(
        "GitVcsDriver.review.emptyTree",
        cwd,
        &["hash-object", "-t", "tree", "/dev/null"],
        Opts::default(),
    )
    .await?
    .stdout
    .trim()
    .to_owned())
}

const REVIEW_BRANCH_SUBJECT_LIMIT: usize = 300;

/// `truncateReviewSubject`: at most 300 UTF-16 units, cut between grapheme clusters.
fn truncate_subject(subject: &str) -> String {
    use unicode_segmentation::UnicodeSegmentation;
    if driver::js_len(subject) <= REVIEW_BRANCH_SUBJECT_LIMIT {
        return subject.to_owned();
    }
    let mut end = 0;
    let mut units = 0;
    for segment in subject.graphemes(true) {
        let len = driver::js_len(segment);
        if units + len > REVIEW_BRANCH_SUBJECT_LIMIT {
            break;
        }
        units += len;
        end += segment.len();
    }
    subject[..end].to_owned()
}

fn is_object_id(value: &str) -> bool {
    (value.len() == 40 || value.len() == 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn review_commit_error(cwd: &str, detail: &str) -> GitCommandError {
    GitCommandError::new("GitVcsDriver.reviewCommit", "git cat-file", cwd, detail)
}

struct ReviewCommit {
    sha: String,
    parent: String,
}

/// `resolveReviewCommit`.
async fn resolve_review_commit(cwd: &str, sha: &str) -> Result<ReviewCommit, GitCommandError> {
    let unavailable = "Selected commit is invalid or no longer available.";
    if !is_object_id(sha) {
        return Err(review_commit_error(cwd, unavailable));
    }
    let no_lazy = || Opts {
        env: vec![("GIT_NO_LAZY_FETCH".into(), "1".into())],
        ..Opts::lenient()
    };
    let spec = format!("{sha}^{{commit}}");
    let present = git(
        "GitVcsDriver.reviewCommit.present",
        cwd,
        &["cat-file", "-e", &spec],
        no_lazy(),
    )
    .await?;
    if present.exit_code != 0 {
        return Err(review_commit_error(cwd, unavailable));
    }
    let object = git(
        "GitVcsDriver.reviewCommit.parents",
        cwd,
        &["cat-file", "commit", sha],
        Opts::default(),
    )
    .await?
    .stdout;
    let first_parent = object
        .split('\n')
        .nth(1)
        .and_then(|line| line.strip_prefix("parent "))
        .map(str::to_owned);
    if let Some(parent) = &first_parent {
        let spec = format!("{parent}^{{commit}}");
        let present = git(
            "GitVcsDriver.reviewCommit.parent",
            cwd,
            &["cat-file", "-e", &spec],
            no_lazy(),
        )
        .await?;
        if present.exit_code != 0 {
            return Err(review_commit_error(
                cwd,
                "Selected commit's parent is not available locally.",
            ));
        }
    }
    let parent = match first_parent {
        Some(parent) => parent,
        None => empty_tree_hash(cwd).await?,
    };
    Ok(ReviewCommit {
        sha: sha.to_lowercase(),
        parent,
    })
}

pub struct MergeBase {
    pub base_ref: Option<String>,
    pub merge_base: String,
}

/// `resolveReviewMergeBase`.
async fn resolve_merge_base(
    cwd: &str,
    branch: Option<&str>,
    explicit_base_ref: Option<&str>,
) -> Result<MergeBase, GitCommandError> {
    let base = match (explicit_base_ref, branch) {
        (Some(explicit), _) => Some(
            match driver::resolve_comparison_base_ref(cwd, explicit).await {
                Some(base) => base,
                None => driver::Base {
                    base_ref: explicit.to_owned(),
                    comparison_ref: if !explicit.starts_with("refs/")
                        && driver::branch_exists(cwd, explicit).await
                    {
                        format!("refs/heads/{explicit}")
                    } else {
                        explicit.to_owned()
                    },
                },
            },
        ),
        (None, Some(branch)) => {
            driver::resolve_base_branch_for_no_upstream(cwd, branch, true).await
        }
        (None, None) => None,
    };
    let Some(base) = base else {
        return Ok(MergeBase {
            base_ref: None,
            merge_base: "HEAD".into(),
        });
    };
    let args = [
        "merge-base",
        "--end-of-options",
        base.comparison_ref.as_str(),
        "HEAD",
    ];
    let result = git(
        "GitVcsDriver.resolveReviewMergeBase",
        cwd,
        &args,
        Opts::lenient(),
    )
    .await?;
    let merge_base = result.stdout.trim().to_owned();
    if result.exit_code != 0 || merge_base.is_empty() {
        let head = git(
            "GitVcsDriver.resolveReviewMergeBase.head",
            cwd,
            &["rev-parse", "--verify", "--quiet", "HEAD"],
            Opts::lenient(),
        )
        .await?;
        if explicit_base_ref.is_none() && head.exit_code != 0 {
            return Ok(MergeBase {
                base_ref: None,
                merge_base: "HEAD".into(),
            });
        }
        return Err(GitCommandError {
            exit_code: Some(result.exit_code),
            ..command_error(
                "GitVcsDriver.resolveReviewMergeBase",
                cwd,
                args.len(),
                format!(
                    "Could not find a common commit between '{}' and HEAD.",
                    base.base_ref
                ),
            )
        });
    }
    Ok(MergeBase {
        base_ref: Some(base.base_ref),
        merge_base,
    })
}

/// `readCurrentBranch`.
async fn read_current_branch(
    operation: &str,
    cwd: &str,
) -> Result<Option<String>, GitCommandError> {
    let result = git(
        operation,
        cwd,
        &["symbolic-ref", "--quiet", "HEAD"],
        Opts {
            timeout_ms: Some(5_000),
            ..Opts::lenient()
        },
    )
    .await?;
    if result.exit_code != 0 {
        return Ok(None);
    }
    let name = driver::trim_ascii(&result.stdout);
    let name = name.strip_prefix("refs/heads/").unwrap_or(name);
    Ok((!name.is_empty()).then(|| name.to_owned()))
}

struct ReviewRepository {
    worktree_root: String,
    current_branch: Option<String>,
}

/// `resolveReviewRepository`.
async fn resolve_review_repository(
    cwd: &str,
    needs_current_branch: bool,
) -> Result<Option<ReviewRepository>, GitCommandError> {
    if !std::path::Path::new(cwd).exists() {
        // A cached layout outlives a removed cwd; the branch read fails like a missing cwd.
        return Ok(None);
    }
    let Some(repository) = driver::repository_paths(cwd).await else {
        return Ok(None);
    };
    let current_branch = if needs_current_branch {
        read_current_branch("GitVcsDriver.review.currentBranch", cwd).await?
    } else {
        None
    };
    Ok(Some(ReviewRepository {
        worktree_root: repository.worktree_root,
        current_branch,
    }))
}
