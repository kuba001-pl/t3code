//! The disposable index a review diff reads untracked files through (`prepareReviewIndex` and
//! `prepareUntrackedReviewIndexOrReason` in `GitVcsDriverCore.ts`, `allowPartial` true).

use std::collections::HashSet;
use std::sync::OnceLock;
use std::time::Duration;

use super::git;
use crate::vcs::driver::{GitCommandError, Opts, REVIEW_METADATA_MAX_OUTPUT_BYTES};
use crate::workspace::paths;

const REVIEW_UNTRACKED_MAX_FILES: usize = 5_000;
const REVIEW_UNTRACKED_MAX_BYTES: u64 = 256 * 1024 * 1024;

/// A prepared index: `GIT_INDEX_FILE` for later reads, removed on drop.
pub struct ReviewIndex {
    pub env: Vec<(String, String)>,
    _file: Option<tempfile::TempPath>,
    _dir: Option<tempfile::TempDir>,
}

pub struct Untracked {
    /// `None` when there are no untracked files to add.
    pub index: Option<ReviewIndex>,
    /// Some untracked files did not fit the byte budget.
    pub omitted: bool,
}

async fn git_at_least(cwd: &str, minor: u32) -> bool {
    static VERSION: OnceLock<String> = OnceLock::new();
    let output = match VERSION.get() {
        Some(output) => output.clone(),
        None => match git("GitVcsDriver.version", cwd, &["version"], Opts::default()).await {
            Ok(result) => VERSION.get_or_init(|| result.stdout).clone(),
            Err(_) => return false,
        },
    };
    let Some(rest) = output.strip_prefix("git version ") else {
        return false;
    };
    let mut parts = rest.split('.');
    let major = parts.next().and_then(|p| p.parse::<u32>().ok());
    let found_minor = parts
        .next()
        .map(|p| {
            p.chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
        })
        .and_then(|p| p.parse::<u32>().ok());
    match (major, found_minor) {
        (Some(major), Some(found)) => major > 2 || (major == 2 && found >= minor),
        _ => false,
    }
}

fn io_error(cwd: &str) -> impl Fn(std::io::Error) -> GitCommandError + '_ {
    move |error| GitCommandError {
        cause: Some(serde_json::json!({"name": "PlatformError", "message": error.to_string()})),
        ..GitCommandError::new(
            "GitVcsDriver.prepareReviewIndex",
            "git diff",
            cwd,
            "Could not prepare the review index.",
        )
    }
}

async fn prepare_index(
    cwd: &str,
    untracked: Vec<String>,
    isolated: bool,
) -> Result<Untracked, GitCommandError> {
    let staged = if isolated {
        String::new()
    } else {
        git(
            "GitVcsDriver.readUnifiedWorkingTreeReviewDiff.stagedDeletions",
            cwd,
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
            Opts {
                max_output_bytes: Some(REVIEW_METADATA_MAX_OUTPUT_BYTES),
                ..Opts::lenient()
            },
        )
        .await?
        .stdout
    };
    let index_value = if isolated {
        String::new()
    } else {
        git(
            "GitVcsDriver.readUnifiedWorkingTreeReviewDiff.indexPath",
            cwd,
            &["rev-parse", "--git-path", "index"],
            Opts::default(),
        )
        .await?
        .stdout
    };
    let staged: HashSet<&str> = staged.split('\0').filter(|s| !s.is_empty()).collect();
    let mut sizes = Vec::new();
    for path in untracked.iter().filter(|p| !staged.contains(p.as_str())) {
        if path.ends_with('/') {
            let nested = paths::resolve(&[cwd, path]);
            let head = git(
                "GitVcsDriver.readUnifiedWorkingTreeReviewDiff.nestedRepositoryHead",
                &nested,
                &["rev-parse", "--verify", "--quiet", "HEAD"],
                Opts::lenient(),
            )
            .await?;
            if head.exit_code == 1 {
                continue;
            }
        }
        let size = std::fs::symlink_metadata(paths::resolve(&[cwd, path]))
            .ok()
            .filter(std::fs::Metadata::is_file)
            .map_or(0, |m| m.len());
        sizes.push((path.clone(), size));
    }
    let candidates = sizes.len();
    sizes.sort_by_key(|(_, size)| *size);
    let mut to_add = Vec::new();
    let mut bytes = 0;
    for (path, size) in sizes {
        bytes += size;
        if bytes > REVIEW_UNTRACKED_MAX_BYTES {
            break;
        }
        to_add.push(path);
    }
    let omitted = to_add.len() < candidates;
    if to_add.is_empty() {
        return Ok(Untracked {
            index: None,
            omitted,
        });
    }
    let prefix = format!("t3code-review-index-{}-", std::process::id());
    let fail = io_error(cwd);
    let (temp_path, file, dir) = if isolated {
        let dir = tempfile::Builder::new()
            .prefix(&prefix)
            .tempdir()
            .map_err(&fail)?;
        let path = dir.path().join("index").to_string_lossy().into_owned();
        (path, None, Some(dir))
    } else {
        let file = tempfile::Builder::new()
            .prefix(&prefix)
            .tempfile()
            .map_err(&fail)?
            .into_temp_path();
        (file.to_string_lossy().into_owned(), Some(file), None)
    };
    let env = vec![("GIT_INDEX_FILE".to_owned(), temp_path.clone())];
    let temp_config = [
        "-c",
        "core.splitIndex=false",
        "-c",
        "splitIndex.sharedIndexExpire=never",
    ];
    let with_env = || Opts {
        env: env.clone(),
        ..Opts::default()
    };
    if !isolated {
        let index_path = paths::resolve(&[cwd, index_value.trim_end_matches('\n')]);
        if let Ok(meta) = std::fs::metadata(&index_path) {
            std::fs::copy(&index_path, &temp_path).map_err(&fail)?;
            // Whole seconds, so no entry written in the same second turns racily clean.
            if let Ok(modified) = meta.modified() {
                let secs = modified
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                let time = std::time::UNIX_EPOCH + Duration::from_secs(secs);
                if let Ok(file) = std::fs::File::options().write(true).open(&temp_path) {
                    let _ = file.set_times(
                        std::fs::FileTimes::new()
                            .set_accessed(time)
                            .set_modified(time),
                    );
                }
            }
        } else {
            git(
                "GitVcsDriver.review.emptyIndex",
                cwd,
                &["read-tree", "--empty"],
                with_env(),
            )
            .await?;
        }
        let mut args = temp_config.to_vec();
        args.extend(["update-index", "--no-split-index"]);
        git(
            "GitVcsDriver.readUnifiedWorkingTreeReviewDiff.expandSplitIndex",
            cwd,
            &args,
            with_env(),
        )
        .await?;
    }
    let add_sparse = git_at_least(cwd, 34).await;
    let mut args = temp_config.to_vec();
    args.extend(["-c", "core.preloadIndex=false"]);
    if !add_sparse {
        args.extend(["-c", "core.sparseCheckout=false"]);
    }
    args.extend(["--literal-pathspecs", "add"]);
    if add_sparse {
        args.push("--sparse");
    }
    args.extend([
        "--intent-to-add",
        "--pathspec-from-file=-",
        "--pathspec-file-nul",
    ]);
    git(
        "GitVcsDriver.readUnifiedWorkingTreeReviewDiff.addUntracked",
        cwd,
        &args,
        Opts {
            stdin: Some(format!("{}\0", to_add.join("\0"))),
            ..with_env()
        },
    )
    .await?;
    Ok(Untracked {
        index: Some(ReviewIndex {
            env,
            _file: file,
            _dir: dir,
        }),
        omitted,
    })
}

/// `prepareUntrackedReviewIndex`: `None` when untracked files could not be listed or counted.
pub async fn prepare_untracked(
    cwd: &str,
    path_args: &[String],
    only_path: Option<&str>,
) -> Result<Option<Untracked>, GitCommandError> {
    let isolated = only_path.is_some() && path_args.len() == 1;
    let list = |with_tree: bool| async move {
        let mut args = vec!["ls-files", "--others", "--exclude-standard"];
        if with_tree {
            args.push("--with-tree=HEAD");
        }
        args.extend(["-z", "--"]);
        args.extend(path_args.iter().map(String::as_str));
        git(
            "GitVcsDriver.review.listUntracked",
            cwd,
            &args,
            Opts {
                max_output_bytes: Some(REVIEW_METADATA_MAX_OUTPUT_BYTES),
                allow_non_zero_exit: with_tree,
                ..Opts::default()
            },
        )
        .await
    };
    let listed = if isolated {
        match list(true).await {
            Ok(result) if result.exit_code == 0 => Ok(result),
            Ok(_) => list(false).await,
            Err(error) => Err(error),
        }
    } else {
        list(false).await
    };
    let Ok(listed) = listed else {
        return Ok(None);
    };
    let mut records: Vec<&str> = listed.stdout.split('\0').collect();
    // A truncated listing's last record may be cut.
    if listed.stdout_truncated || records.last() == Some(&"") {
        records.pop();
    }
    let untracked: Vec<String> = records
        .into_iter()
        .filter(|p| !p.is_empty())
        .filter(|candidate| {
            only_path.is_none_or(|only| *candidate == only || *candidate == format!("{only}/"))
        })
        .map(str::to_owned)
        .collect();
    if untracked.is_empty() {
        return Ok(Some(Untracked {
            index: None,
            omitted: false,
        }));
    }
    if untracked.len() > REVIEW_UNTRACKED_MAX_FILES {
        return Ok(None);
    }
    prepare_index(cwd, untracked, isolated).await.map(Some)
}
