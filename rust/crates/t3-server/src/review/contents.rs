//! `getReviewDiffFileContents`: both sides of one diff file, for expanding unchanged lines.

use std::sync::OnceLock;

use serde_json::{Value, json};

use super::{git, resolve_merge_base, resolve_review_commit};
use crate::SharedState;
use crate::vcs::driver::{GitCommandError, Opts};
use crate::workspace::paths;

const REVIEW_DIFF_FILE_MAX_OUTPUT_BYTES: usize = 1024 * 1024;

fn file_error(cwd: &str, detail: impl Into<String>) -> GitCommandError {
    GitCommandError::new("GitVcsDriver.getReviewDiffFileContents", "git", cwd, detail)
}

fn str_or_null<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload.get(key).and_then(Value::as_str)
}

async fn read_at_revision(
    cwd: &str,
    revision: &str,
    relative_path: &str,
) -> Result<String, GitCommandError> {
    let spec = format!("{revision}:{relative_path}");
    let result = git(
        "GitVcsDriver.getReviewDiffFileContents.revision",
        cwd,
        &["show", "--end-of-options", &spec],
        Opts {
            max_output_bytes: Some(REVIEW_DIFF_FILE_MAX_OUTPUT_BYTES),
            ..Opts::default()
        },
    )
    .await?;
    if result.stdout.contains('\0') {
        return Err(file_error(
            cwd,
            format!("Cannot expand binary file '{relative_path}'."),
        ));
    }
    Ok(result.stdout)
}

fn ident_keyword() -> &'static regex::Regex {
    static PATTERN: OnceLock<regex::Regex> = OnceLock::new();
    PATTERN.get_or_init(|| regex::Regex::new(r"\$Id:[^$\n]*\$").expect("valid"))
}

async fn read_working_tree(
    state: &SharedState,
    cwd: &str,
    new_path: &str,
    root: &str,
) -> Result<String, GitCommandError> {
    let stage_error =
        |stage: &str, detail: String, cause: Option<&std::io::Error>| GitCommandError {
            cause: cause.map(|e| json!({"name": "PlatformError", "message": e.to_string()})),
            ..GitCommandError::new(
                &format!("GitVcsDriver.getReviewDiffFileContents.workingTree.{stage}"),
                stage,
                cwd,
                detail,
            )
        };
    let outside = || format!("Diff file '{new_path}' resolves outside the review workspace.");
    let requested = paths::resolve(&[root, new_path]);
    if !paths::is_within_root(&requested, root) {
        return Err(stage_error("path.resolve", outside(), None));
    }
    let real = |path: &str| std::fs::canonicalize(path).map(|p| p.to_string_lossy().into_owned());
    let (real_root, real_target) = match (real(root), real(&requested)) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(error), _) | (_, Err(error)) => {
            return Err(stage_error(
                "fs.realPath",
                format!("Could not resolve diff file '{new_path}'."),
                Some(&error),
            ));
        }
    };
    if !paths::is_within_root(&real_target, &real_root) {
        return Err(stage_error("fs.realPath", outside(), None));
    }
    if crate::workspace::files::is_server_internal_path(state, &real_target) {
        return Err(stage_error(
            "fs.realPath",
            format!("Diff file '{new_path}' is not available."),
            None,
        ));
    }
    let info = std::fs::metadata(&real_target).map_err(|error| {
        stage_error(
            "fs.stat",
            format!("Could not inspect diff file '{new_path}'."),
            Some(&error),
        )
    })?;
    if !info.is_file() {
        return Err(stage_error(
            "fs.stat",
            format!("Diff path '{new_path}' is not a file."),
            None,
        ));
    }
    if info.len() > REVIEW_DIFF_FILE_MAX_OUTPUT_BYTES as u64 {
        return Err(stage_error(
            "fs.stat",
            format!("Diff file '{new_path}' exceeds the 1 MB expansion limit."),
            None,
        ));
    }
    let bytes = std::fs::read(&real_target).map_err(|error| {
        stage_error(
            "fs.readFile",
            format!("Could not read diff file '{new_path}'."),
            Some(&error),
        )
    })?;
    if bytes.contains(&0) {
        return Err(stage_error(
            "fs.readFile",
            format!("Cannot expand binary file '{new_path}'."),
            None,
        ));
    }
    let contents = String::from_utf8_lossy(&bytes).into_owned();
    if !contents.contains("$Id:") {
        return Ok(contents);
    }
    let collapsed = ident_keyword()
        .replace_all(&contents, "$$Id$$")
        .into_owned();
    if collapsed == contents {
        return Ok(contents);
    }
    // check-attr reports both boolean ident and literal ident=set as "set".
    let attribute = git(
        "GitVcsDriver.getReviewDiffFileContents.workingTree.ident",
        root,
        &["check-attr", "-z", "ident", "filter", "--", new_path],
        Opts::default(),
    )
    .await?
    .stdout;
    let attributes: Vec<&str> = attribute.split('\0').collect();
    if attributes.get(2) != Some(&"set") || attributes.get(5) != Some(&"unspecified") {
        return Ok(contents);
    }
    let filters = git(
        "GitVcsDriver.getReviewDiffFileContents.workingTree.filters",
        root,
        &[
            "config",
            "--name-only",
            "--get-regexp",
            "^filter\\.unspecified\\.",
        ],
        Opts::lenient(),
    )
    .await?;
    if filters.exit_code != 1 || !filters.stdout.is_empty() {
        return Ok(contents);
    }
    let path_arg = format!("--path={new_path}");
    let hash = |operation: &'static str, stdin: &'static str| {
        let path_arg = path_arg.clone();
        async move {
            git(
                operation,
                root,
                &["hash-object", "--stdin", &path_arg],
                Opts {
                    stdin: Some(stdin.to_owned()),
                    ..Opts::default()
                },
            )
            .await
            .map(|r| r.stdout)
        }
    };
    let (canonical, collapsed_hash) = tokio::try_join!(
        hash(
            "GitVcsDriver.getReviewDiffFileContents.workingTree.canonicalHash",
            "$Id: probe $"
        ),
        hash(
            "GitVcsDriver.getReviewDiffFileContents.workingTree.collapsedHash",
            "$Id$"
        ),
    )?;
    Ok(if canonical == collapsed_hash {
        collapsed
    } else {
        contents
    })
}

pub async fn file_contents(state: &SharedState, payload: &Value) -> Result<Value, GitCommandError> {
    let cwd = payload["cwd"].as_str().unwrap_or_default();
    let source_kind = payload["sourceKind"].as_str().unwrap_or_default();
    let change_type = payload["changeType"].as_str().unwrap_or_default();
    let base_ref = str_or_null(payload, "baseRef");
    let head_ref = str_or_null(payload, "headRef");
    let old_path = payload["oldPath"].as_str().unwrap_or_default();
    let new_path = payload["newPath"].as_str().unwrap_or_default();
    let root = git(
        "GitVcsDriver.getReviewDiffFileContents.repositoryRoot",
        cwd,
        &["rev-parse", "--show-toplevel"],
        Opts::default(),
    )
    .await?
    .stdout;
    let root = root.strip_suffix('\n').unwrap_or(&root).to_owned();
    if root.is_empty() {
        return Err(file_error(
            cwd,
            "Could not resolve the Git repository root.",
        ));
    }
    if source_kind == "commit" {
        let Some(head_ref) = head_ref.filter(|h| !h.is_empty()) else {
            return Err(file_error(cwd, "Selected commit is no longer available."));
        };
        let commit = resolve_review_commit(cwd, head_ref).await?;
        if base_ref != Some(commit.parent.as_str()) {
            return Err(file_error(
                cwd,
                "Selected commit changed. Refresh the comparison.",
            ));
        }
        let old = async {
            if change_type == "new" {
                Ok(String::new())
            } else {
                read_at_revision(cwd, &commit.parent, old_path).await
            }
        };
        let new = async {
            if change_type == "deleted" {
                Ok(String::new())
            } else {
                read_at_revision(cwd, &commit.sha, new_path).await
            }
        };
        let (old_contents, new_contents) = tokio::try_join!(old, new)?;
        return Ok(json!({"oldContents": old_contents, "newContents": new_contents}));
    }
    let old_revision = if source_kind == "working-tree" {
        base_ref.unwrap_or("HEAD").to_owned()
    } else {
        resolve_merge_base(cwd, None, base_ref).await?.merge_base
    };
    let old = async {
        if change_type == "new" {
            Ok(String::new())
        } else {
            read_at_revision(cwd, &old_revision, old_path).await
        }
    };
    let new = async {
        if change_type == "deleted" {
            Ok(String::new())
        } else {
            read_working_tree(state, cwd, new_path, &root).await
        }
    };
    let (old_contents, new_contents) = tokio::try_join!(old, new)?;
    Ok(json!({"oldContents": old_contents, "newContents": new_contents}))
}
