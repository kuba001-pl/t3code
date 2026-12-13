//! `getReviewBranchCommits`: the commits a branch adds over its merge base.

use serde_json::{Value, json};

use super::{
    git, is_object_id, resolve_merge_base, resolve_review_repository, review_commit_error,
    truncate_subject,
};
use crate::vcs::driver::{GitCommandError, Opts};

const REVIEW_BRANCH_COMMIT_LIMIT: usize = 100;
const REVIEW_BRANCH_COMMIT_MAX_OUTPUT_BYTES: usize = 128 * 1024;

pub async fn branch_commits(cwd: &str, base_ref: Option<&str>) -> Result<Value, GitCommandError> {
    let Some(repository) = resolve_review_repository(cwd, true).await? else {
        return Ok(json!({"commits": [], "truncated": false}));
    };
    let cwd = repository.worktree_root.as_str();
    let head = git(
        "GitVcsDriver.getReviewBranchCommits.head",
        cwd,
        &["rev-parse", "--verify", "--quiet", "HEAD"],
        Opts::lenient(),
    )
    .await?;
    if head.exit_code != 0 {
        if head.exit_code == 1 && head.stderr.trim().is_empty() {
            return Ok(json!({"commits": [], "truncated": false}));
        }
        return Err(review_commit_error(
            cwd,
            "Could not resolve the current branch commit.",
        ));
    }
    let merge_base = resolve_merge_base(cwd, repository.current_branch.as_deref(), base_ref)
        .await?
        .merge_base;
    let max_count = format!("--max-count={}", REVIEW_BRANCH_COMMIT_LIMIT + 1);
    let range = format!("{merge_base}..HEAD");
    let result = git(
        "GitVcsDriver.getReviewBranchCommits",
        cwd,
        &[
            "log",
            "-z",
            "--no-notes",
            "--no-show-signature",
            "--format=%H%x00%s%x00%cI",
            &max_count,
            &range,
        ],
        Opts {
            max_output_bytes: Some(REVIEW_BRANCH_COMMIT_MAX_OUTPUT_BYTES),
            append_truncation_marker: true,
            ..Opts::default()
        },
    )
    .await?;
    let unreadable = || review_commit_error(cwd, "Could not read branch commit metadata.");
    if !result.stdout_truncated && !result.stdout.is_empty() && !result.stdout.ends_with('\0') {
        return Err(unreadable());
    }
    let fields: Vec<&str> = result.stdout.split('\0').collect();
    let complete = fields.len() - 1;
    let mut commits = Vec::new();
    let mut index = 0;
    while index + 2 < complete && commits.len() <= REVIEW_BRANCH_COMMIT_LIMIT {
        let (sha, subject, committed_at) = (fields[index], fields[index + 1], fields[index + 2]);
        if sha.is_empty() || committed_at.is_empty() || !is_object_id(sha) {
            return Err(unreadable());
        }
        commits.push(json!({
            "sha": sha,
            "subject": truncate_subject(subject),
            "committedAt": committed_at,
        }));
        index += 3;
    }
    if result.stdout_truncated && commits.is_empty() {
        return Err(review_commit_error(
            cwd,
            "Branch commit metadata exceeds the response limit.",
        ));
    }
    let truncated = result.stdout_truncated || commits.len() > REVIEW_BRANCH_COMMIT_LIMIT;
    commits.truncate(REVIEW_BRANCH_COMMIT_LIMIT);
    Ok(json!({"commits": commits, "truncated": truncated}))
}
