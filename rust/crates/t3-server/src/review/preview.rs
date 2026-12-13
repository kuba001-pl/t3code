//! `getReviewDiffPreview`: the working-tree and branch-range comparisons (or one commit), with
//! the tracked-first read the client uses (`trackedOnly`, then `completionToken`).
//!
//! Gap: per-file content fingerprints (`includeFileFingerprints`) are not attached; the field is
//! optional and clients then re-read a loaded patch on every preview revision.

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::index::{self, Untracked};
use super::numstat::{self, appended_files, collapse_binary_format_patches};
use super::{
    MergeBase, ReviewRepository, empty_tree_hash, git, resolve_merge_base, resolve_review_commit,
    resolve_review_repository, review_commit_error, truncate_subject,
};
use crate::vcs::driver::{
    GitCommandError, Opts, REVIEW_METADATA_MAX_OUTPUT_BYTES, WORKSPACE_GIT_HARDENED_CONFIG_ARGS,
    is_unborn_head_stderr,
};

const REVIEW_DIFF_PATCH_MAX_OUTPUT_BYTES: usize = 120_000;
const REVIEW_DIFF_FILE_MAX_OUTPUT_BYTES: usize = 1024 * 1024;
const REVIEW_TRACKED_PREVIEW_CAPACITY: usize = 16;
const REVIEW_TRACKED_PREVIEW_TTL: Duration = Duration::from_secs(30);

fn review_diff_args(ignore_whitespace: bool) -> Vec<String> {
    let mut args: Vec<String> = WORKSPACE_GIT_HARDENED_CONFIG_ARGS
        .iter()
        .map(|a| (*a).to_owned())
        .collect();
    args.extend(
        [
            "-c",
            "diff.suppressBlankEmpty=false",
            "diff",
            "--find-renames",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--submodule=short",
            "--src-prefix=a/",
            "--dst-prefix=b/",
        ]
        .map(str::to_owned),
    );
    if ignore_whitespace {
        args.push("--ignore-all-space".into());
    }
    args
}

#[derive(Clone)]
struct TrackedDiff {
    stdout: String,
    truncated: bool,
    /// `None` when untracked files were left out, so the file list is partial.
    files: Option<Vec<Value>>,
}

struct TrackedEntry {
    key: String,
    expires_at: Instant,
    worktree_root: String,
    current_branch: Option<String>,
    review: MergeBase,
    dirty: TrackedDiff,
    base: TrackedDiff,
}

fn tracked_previews() -> &'static Mutex<Vec<(String, TrackedEntry)>> {
    static PREVIEWS: OnceLock<Mutex<Vec<(String, TrackedEntry)>>> = OnceLock::new();
    PREVIEWS.get_or_init(Mutex::default)
}

fn tracked_key(input: &Value) -> String {
    json!([
        input["cwd"],
        input.get("baseRef").cloned().unwrap_or(Value::Null),
        input.get("sourceKind").cloned().unwrap_or(Value::Null),
        input["ignoreWhitespace"] == json!(true),
        input["metadataOnly"] == json!(true),
        input["includeFileFingerprints"] == json!(true),
    ])
    .to_string()
}

fn take_tracked(input: &Value) -> Option<TrackedEntry> {
    let token = input["completionToken"].as_str()?;
    if input["trackedOnly"] == json!(true) {
        return None;
    }
    let mut previews = tracked_previews().lock().expect("tracked previews");
    let position = previews.iter().position(|(t, _)| t == token)?;
    let (_, entry) = previews.remove(position);
    (entry.key == tracked_key(input) && Instant::now() <= entry.expires_at).then_some(entry)
}

fn hash_diff(diff: &str, files: &[Value]) -> String {
    let encoded = json!([diff, files]).to_string();
    let digest = Sha256::digest(encoded.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

struct Request {
    cwd: String,
    path_args: Vec<String>,
    patch_args: &'static [&'static str],
    patch_limit: usize,
    diff_args: Vec<String>,
}

impl Request {
    fn args<'b>(&'b self, extra: &[&'b str], reference: &'b str) -> Vec<&'b str> {
        let mut args: Vec<&str> = self.diff_args.iter().map(String::as_str).collect();
        args.extend_from_slice(extra);
        args.push(reference);
        args.push("--");
        args.extend(self.path_args.iter().map(String::as_str));
        args
    }

    /// `readStats`: the numstat against `reference`, falling back to the empty tree for an
    /// unborn HEAD. Returns the ref actually compared.
    async fn read_stats(
        &self,
        reference: &str,
        env: &[(String, String)],
    ) -> Result<(String, Vec<Value>), GitCommandError> {
        let stat = ["--raw", "--no-abbrev", "--numstat", "-z"];
        let opts = || Opts {
            max_output_bytes: Some(REVIEW_METADATA_MAX_OUTPUT_BYTES),
            env: env.to_vec(),
            ..Opts::default()
        };
        let result = git(
            "GitVcsDriver.getReviewDiffPreview.stat",
            &self.cwd,
            &self.args(&stat, reference),
            Opts {
                allow_non_zero_exit: true,
                ..opts()
            },
        )
        .await?;
        if result.exit_code == 0 {
            return Ok((reference.to_owned(), numstat::parse(&result.stdout)));
        }
        if reference == "HEAD" && is_unborn_head_stderr(&result.stderr) {
            let empty = empty_tree_hash(&self.cwd).await?;
            let stdout = git(
                "GitVcsDriver.getReviewDiffPreview.unbornStat",
                &self.cwd,
                &self.args(&stat, &empty),
                opts(),
            )
            .await?
            .stdout;
            return Ok((empty, numstat::parse(&stdout)));
        }
        Err(GitCommandError {
            exit_code: Some(result.exit_code),
            ..GitCommandError::new(
                "GitVcsDriver.getReviewDiffPreview.stat",
                "git diff --numstat",
                &self.cwd,
                "Could not read complete diff statistics.",
            )
        })
    }

    async fn read_patch(
        &self,
        reference: &str,
        env: &[(String, String)],
        allow_non_zero: bool,
    ) -> Result<crate::vcs::process::Output, GitCommandError> {
        let mut result = git(
            "GitVcsDriver.getReviewDiffPreview.patch",
            &self.cwd,
            &self.args(self.patch_args, reference),
            Opts {
                allow_non_zero_exit: allow_non_zero,
                max_output_bytes: Some(self.patch_limit),
                append_truncation_marker: true,
                stop_at_output_limit: true,
                env: env.to_vec(),
                ..Opts::default()
            },
        )
        .await?;
        result.stdout = collapse_binary_format_patches(&result.stdout);
        Ok(result)
    }

    /// `readTrackedDiff`.
    async fn read_tracked(
        &self,
        reference: Option<&str>,
        env: &[(String, String)],
        mode: Mode,
        indexed: Option<&(String, Vec<Value>)>,
    ) -> Result<TrackedDiff, GitCommandError> {
        let Some(reference) = reference else {
            return Ok(TrackedDiff {
                stdout: String::new(),
                truncated: false,
                files: Some(Vec::new()),
            });
        };
        if mode == Mode::Partial {
            let mut patch = self.read_patch(reference, env, true).await?;
            if patch.exit_code != 0 && reference == "HEAD" && is_unborn_head_stderr(&patch.stderr) {
                let empty = empty_tree_hash(&self.cwd).await?;
                patch = self.read_patch(&empty, env, true).await?;
            }
            if patch.exit_code != 0 {
                return Err(GitCommandError {
                    exit_code: Some(patch.exit_code),
                    ..GitCommandError::new(
                        "GitVcsDriver.getReviewDiffPreview.patch",
                        "git diff --patch",
                        &self.cwd,
                        "Could not read the diff.",
                    )
                });
            }
            return Ok(TrackedDiff {
                stdout: patch.stdout,
                truncated: patch.stdout_truncated,
                files: Some(Vec::new()),
            });
        }
        let (stat_ref, files) = match indexed {
            Some((r, f)) if env.is_empty() && r == reference => (r.clone(), f.clone()),
            _ => self.read_stats(reference, env).await?,
        };
        if mode == Mode::Metadata || files.is_empty() {
            return Ok(TrackedDiff {
                stdout: String::new(),
                truncated: false,
                files: Some(files),
            });
        }
        let patch = self.read_patch(&stat_ref, env, false).await?;
        Ok(TrackedDiff {
            stdout: patch.stdout,
            truncated: patch.stdout_truncated,
            files: Some(files),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Patch,
    Metadata,
    Partial,
}

fn preview_result(cwd: &Value, sources: Vec<Value>) -> Map<String, Value> {
    let mut result = Map::new();
    result.insert("cwd".into(), cwd.clone());
    result.insert("generatedAt".into(), json!(crate::time::now_iso()));
    result.insert("sources".into(), Value::Array(sources));
    result
}

fn selector_error(cwd: &str) -> GitCommandError {
    GitCommandError::new(
        "GitVcsDriver.getReviewDiffPreview",
        "git diff",
        cwd,
        "Review source selectors must agree.",
    )
}

pub async fn diff_preview(input: &Value) -> Result<Value, GitCommandError> {
    let input_cwd = input["cwd"].as_str().unwrap_or_default();
    let file = input.get("file").filter(|f| f.is_object());
    let file_source = file.and_then(|f| f["sourceKind"].as_str());
    let file_path = file.and_then(|f| f["path"].as_str());
    let path_args: Vec<String> = file
        .map(|f| {
            [f["path"].as_str(), f["previousPath"].as_str()]
                .into_iter()
                .flatten()
                .map(|p| format!(":(top,literal){p}"))
                .collect()
        })
        .unwrap_or_default();
    let patch_limit = if file.is_some() {
        REVIEW_DIFF_FILE_MAX_OUTPUT_BYTES
    } else {
        REVIEW_DIFF_PATCH_MAX_OUTPUT_BYTES
    };
    let requested_source = input["sourceKind"].as_str();
    if let (Some(requested), Some(file_source)) = (requested_source, file_source)
        && requested != file_source
    {
        return Err(selector_error(input_cwd));
    }
    let source_kind = file_source.or(requested_source);
    let commit_sha = input["commitSha"].as_str();
    let explicit_base_ref = input["baseRef"].as_str();
    let preview_merge_base = if file_source == Some("branch-range") {
        input["mergeBase"].as_str()
    } else {
        None
    };
    let needs_current_branch = commit_sha.is_none()
        && file_source != Some("commit")
        && source_kind != Some("working-tree")
        && preview_merge_base.is_none();
    let reuses_tracked = file.is_none() && commit_sha.is_none();
    let tracked = if reuses_tracked {
        take_tracked(input)
    } else {
        None
    };
    let repository = match &tracked {
        Some(entry) => Some(ReviewRepository {
            worktree_root: entry.worktree_root.clone(),
            current_branch: entry.current_branch.clone(),
        }),
        None => resolve_review_repository(input_cwd, needs_current_branch).await?,
    };
    let Some(repository) = repository else {
        return Ok(Value::Object(preview_result(&input["cwd"], Vec::new())));
    };
    let include_fingerprints = input["includeFileFingerprints"] == json!(true);
    let metadata_only = input["metadataOnly"] == json!(true);
    let request = Request {
        cwd: repository.worktree_root.clone(),
        path_args,
        patch_args: if file.is_some() && include_fingerprints {
            &["--patch", "--full-index"]
        } else {
            &["--patch"]
        },
        patch_limit,
        diff_args: review_diff_args(input["ignoreWhitespace"] == json!(true)),
    };
    let cwd = request.cwd.clone();

    if commit_sha.is_some() || file_source == Some("commit") {
        let Some(sha) =
            commit_sha.filter(|s| !s.is_empty() && file_source.is_none_or(|k| k == "commit"))
        else {
            return Err(review_commit_error(
                &cwd,
                "Selected commit request is invalid.",
            ));
        };
        let commit = resolve_review_commit(&cwd, sha).await?;
        let subject = commit_subject(&cwd, &commit.sha).await?;
        let mut stat_args: Vec<&str> = request.diff_args.iter().map(String::as_str).collect();
        stat_args.extend([
            "--raw",
            "--no-abbrev",
            "--numstat",
            "-z",
            &commit.parent,
            &commit.sha,
            "--",
        ]);
        stat_args.extend(request.path_args.iter().map(String::as_str));
        let stats = git(
            "GitVcsDriver.getReviewDiffPreview.commitStat",
            &cwd,
            &stat_args,
            Opts {
                max_output_bytes: Some(REVIEW_METADATA_MAX_OUTPUT_BYTES),
                ..Opts::default()
            },
        )
        .await?;
        let files = numstat::parse(&stats.stdout);
        let deferred = metadata_only && file.is_none();
        let (diff, truncated) = if deferred {
            (String::new(), false)
        } else {
            let mut args: Vec<&str> = request.diff_args.iter().map(String::as_str).collect();
            args.extend_from_slice(request.patch_args);
            args.extend([commit.parent.as_str(), commit.sha.as_str(), "--"]);
            args.extend(request.path_args.iter().map(String::as_str));
            let patch = git(
                "GitVcsDriver.getReviewDiffPreview.commitPatch",
                &cwd,
                &args,
                Opts {
                    max_output_bytes: Some(patch_limit),
                    append_truncation_marker: true,
                    ..Opts::default()
                },
            )
            .await?;
            (
                collapse_binary_format_patches(&patch.stdout),
                patch.stdout_truncated,
            )
        };
        let mut source = Map::new();
        source.insert("id".into(), json!(commit.sha));
        source.insert("kind".into(), json!("commit"));
        source.insert(
            "title".into(),
            json!(format!("Commit {}", &commit.sha[..7])),
        );
        if !subject.trim().is_empty() {
            source.insert("commitSubject".into(), json!(subject.trim()));
        }
        source.insert("baseRef".into(), json!(commit.parent));
        source.insert("headRef".into(), json!(commit.sha));
        source.insert("diff".into(), json!(diff));
        source.insert("files".into(), json!(files));
        source.insert("diffHash".into(), json!(hash_diff(&diff, &files)));
        source.insert("truncated".into(), json!(truncated));
        if deferred {
            source.insert("patchesDeferred".into(), json!(true));
        }
        return Ok(Value::Object(preview_result(
            &input["cwd"],
            vec![Value::Object(source)],
        )));
    }

    let dirty_ref = (source_kind != Some("branch-range")).then_some("HEAD");
    let review = match &tracked {
        Some(entry) => MergeBase {
            base_ref: entry.review.base_ref.clone(),
            merge_base: entry.review.merge_base.clone(),
        },
        None if source_kind == Some("working-tree") => MergeBase {
            base_ref: explicit_base_ref.map(str::to_owned),
            // `null` merge base: the branch side is not read.
            merge_base: String::new(),
        },
        None => match preview_merge_base {
            Some(merge_base) => MergeBase {
                base_ref: explicit_base_ref.map(str::to_owned),
                merge_base: merge_base.to_owned(),
            },
            None => {
                resolve_merge_base(
                    &cwd,
                    repository.current_branch.as_deref(),
                    explicit_base_ref,
                )
                .await?
            }
        },
    };
    let merge_base = (!review.merge_base.is_empty()).then_some(review.merge_base.as_str());
    let tracked_only = input["trackedOnly"] == json!(true);

    // A file the preview did not list as new is stat-ed against the real index first.
    let indexed_ref = match file.and_then(|f| f["changeType"].as_str()) {
        Some(kind) if !tracked_only && kind != "new" => dirty_ref.or(merge_base),
        _ => None,
    };
    let indexed_stat = match indexed_ref {
        Some(reference) => Some(request.read_stats(reference, &[]).await?),
        None => None,
    };
    let indexed = indexed_stat.as_ref().is_some_and(|(_, files)| {
        files.iter().any(|f| {
            Some(f["path"].as_str().unwrap_or_default()) == file_path
                && f.get("changeType")
                    .and_then(Value::as_str)
                    .is_some_and(|k| k != "deleted")
        })
    });
    let indexed_pair = indexed_stat
        .as_ref()
        .zip(indexed_ref)
        .map(|((_, files), r)| (r.to_owned(), files.clone()));

    let untracked: Option<Untracked> = if tracked_only || indexed {
        Some(Untracked {
            index: None,
            omitted: false,
        })
    } else {
        index::prepare_untracked(&cwd, &request.path_args, file_path).await?
    };
    let complete = untracked.as_ref().is_some_and(|u| !u.omitted);
    let env: Vec<(String, String)> = untracked
        .as_ref()
        .and_then(|u| u.index.as_ref())
        .map(|i| i.env.clone())
        .unwrap_or_default();
    let (dirty, base, completion_unchanged) =
        if let Some(entry) = tracked.as_ref().filter(|_| complete && env.is_empty()) {
            (entry.dirty.clone(), entry.base.clone(), true)
        } else {
            let mode = if !complete {
                Mode::Partial
            } else if metadata_only && file.is_none() {
                Mode::Metadata
            } else {
                Mode::Patch
            };
            let (dirty, base) = if merge_base == dirty_ref {
                let result = request
                    .read_tracked(dirty_ref, &env, mode, indexed_pair.as_ref())
                    .await?;
                (result.clone(), result)
            } else {
                tokio::try_join!(
                    request.read_tracked(dirty_ref, &env, mode, indexed_pair.as_ref()),
                    request.read_tracked(merge_base, &env, mode, indexed_pair.as_ref()),
                )?
            };
            if complete {
                (dirty, base, false)
            } else {
                let incomplete = |reference: Option<&str>, result: TrackedDiff| {
                    if reference.is_none() {
                        result
                    } else {
                        TrackedDiff {
                            files: None,
                            truncated: true,
                            ..result
                        }
                    }
                };
                (
                    incomplete(dirty_ref, dirty),
                    incomplete(merge_base, base),
                    false,
                )
            }
        };
    drop(untracked);
    let completion_delta = input["completionDelta"] == json!(true);
    if completion_unchanged && completion_delta {
        let mut result = preview_result(&input["cwd"], Vec::new());
        result.insert("completionMode".into(), json!("unchanged"));
        return Ok(Value::Object(result));
    }
    let mut completion_token = None;
    if tracked_only
        && reuses_tracked
        && let (Some(_), Some(_)) = (&dirty.files, &base.files)
    {
        let token = uuid::Uuid::new_v4().to_string();
        let mut previews = tracked_previews().lock().expect("tracked previews");
        previews.push((
            token.clone(),
            TrackedEntry {
                key: tracked_key(input),
                expires_at: Instant::now() + REVIEW_TRACKED_PREVIEW_TTL,
                worktree_root: repository.worktree_root.clone(),
                current_branch: repository.current_branch.clone(),
                review: MergeBase {
                    base_ref: review.base_ref.clone(),
                    merge_base: review.merge_base.clone(),
                },
                dirty: dirty.clone(),
                base: base.clone(),
            },
        ));
        if previews.len() > REVIEW_TRACKED_PREVIEW_CAPACITY {
            previews.remove(0);
        }
        completion_token = Some(token);
    }

    let source = |id: &str,
                  kind: &str,
                  title: String,
                  diff: &TrackedDiff,
                  refs: (Value, Value),
                  merge_base: Option<&str>| {
        let mut source = Map::new();
        source.insert("id".into(), json!(id));
        source.insert("kind".into(), json!(kind));
        source.insert("title".into(), json!(title));
        source.insert("baseRef".into(), refs.0);
        source.insert("headRef".into(), refs.1);
        if let Some(merge_base) = merge_base {
            source.insert("mergeBase".into(), json!(merge_base));
        }
        source.insert("diff".into(), json!(diff.stdout));
        if let Some(files) = &diff.files {
            source.insert("files".into(), json!(files));
        }
        let files = diff.files.clone().unwrap_or_default();
        source.insert("diffHash".into(), json!(hash_diff(&diff.stdout, &files)));
        source.insert("truncated".into(), json!(diff.truncated));
        if metadata_only && file.is_none() && diff.files.is_some() {
            source.insert("patchesDeferred".into(), json!(true));
        }
        Value::Object(source)
    };
    let sources = vec![
        source(
            "working-tree",
            "working-tree",
            "Uncommitted".into(),
            &dirty,
            (json!("HEAD"), Value::Null),
            None,
        ),
        source(
            "branch-range",
            "branch-range",
            match &review.base_ref {
                Some(base_ref) => format!("Changes vs {base_ref}"),
                None => "Changes".into(),
            },
            &base,
            (
                json!(review.base_ref),
                json!(repository.current_branch.as_deref().unwrap_or("HEAD")),
            ),
            merge_base,
        ),
    ];
    let filtered: Vec<Value> = match requested_source {
        Some(kind) => sources.into_iter().filter(|s| s["kind"] == kind).collect(),
        None => sources,
    };

    if let Some(entry) = &tracked
        && completion_delta
        && metadata_only
        && file.is_none()
        && dirty.files.is_some()
        && base.files.is_some()
    {
        let mut delta = Vec::new();
        let mut can_append = true;
        let mut has_additions = false;
        for source in &filtered {
            let previous = if source["kind"] == "working-tree" {
                &entry.dirty.files
            } else {
                &entry.base.files
            };
            let added = match (source["files"].as_array(), previous) {
                (Some(files), Some(previous)) => appended_files(previous, files),
                _ => None,
            };
            let Some(added) = added else {
                can_append = false;
                break;
            };
            has_additions |= !added.is_empty();
            let mut next = source.clone();
            next["files"] = json!(added);
            delta.push(next);
        }
        if can_append {
            let (sources, mode) = if has_additions {
                (delta, "append-files")
            } else {
                (Vec::new(), "unchanged")
            };
            let mut result = preview_result(&input["cwd"], sources);
            result.insert("completionMode".into(), json!(mode));
            return Ok(Value::Object(result));
        }
    }

    let mut result = preview_result(&input["cwd"], filtered);
    if tracked_only {
        result.insert("incomplete".into(), json!(true));
    }
    if let Some(token) = completion_token {
        result.insert("completionToken".into(), json!(token));
    }
    Ok(Value::Object(result))
}

/// `readReviewCommitMessage`: the subject line.
async fn commit_subject(cwd: &str, sha: &str) -> Result<String, GitCommandError> {
    let result = git(
        "GitVcsDriver.readReviewCommitMessage",
        cwd,
        &[
            "show",
            "-s",
            "--no-notes",
            "--no-show-signature",
            "--format=%s",
            sha,
        ],
        Opts {
            max_output_bytes: Some(8_192),
            append_truncation_marker: true,
            ..Opts::default()
        },
    )
    .await?;
    let subject = result.stdout.split('\n').next().unwrap_or_default();
    Ok(truncate_subject(subject))
}
