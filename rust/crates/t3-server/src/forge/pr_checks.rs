//! The pull request reads and writes only the agent tools use (`PullRequestService.diff`,
//! `checkLogs`, `rerunChecks`) over GitHub (`GitHubPullRequestApi.getPullRequestDiff`,
//! `readCheckLogs`, `rerunChecks`), and `reviewPositionInPatch` for line comments.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{Value, json};

use super::github::{self, GitHubError};
use super::pr_details::{github_project, operation_error, owner_name};
use super::pr_reads::{Ref, github_failure};
use super::pull_requests::ListProject;
use crate::SharedState;

const DIFF_MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const DIFF_FILES_PAGE_SIZE: usize = 30;
const CHECK_LOG_MAX_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_CHECK_LOGS: usize = 5;
const LOG_TAIL_MAX_CHARS: usize = 32_000;
const NOT_A_JOB: &str = "This check is not a GitHub Actions job, so GitHub cannot re-run it.";
const NO_LOG: &str = "This check is not a GitHub Actions job, so GitHub holds no log for it.";
const ONE_JOB_AT_A_TIME: &str =
    "GitHub re-runs one job of a run at a time. Re-run this one after the other finishes.";
const FAILED_CONCLUSIONS: [&str; 4] = ["failure", "cancelled", "timed_out", "startup_failure"];

/// `quoteGitPatchPath`: quoted only when a byte needs an escape.
pub(crate) fn quote_patch_path(path: &str) -> String {
    let mut body = String::new();
    let mut quoting = false;
    for ch in path.chars() {
        let escape = match ch {
            '"' => Some("\\\""),
            '\\' => Some("\\\\"),
            '\u{7}' => Some("\\a"),
            '\u{8}' => Some("\\b"),
            '\t' => Some("\\t"),
            '\n' => Some("\\n"),
            '\u{b}' => Some("\\v"),
            '\u{c}' => Some("\\f"),
            '\r' => Some("\\r"),
            _ => None,
        };
        if let Some(escape) = escape {
            body.push_str(escape);
            quoting = true;
        } else if (ch as u32) < 0x20 || ch as u32 == 0x7f {
            body.push_str(&format!("\\{:03o}", ch as u32));
            quoting = true;
        } else {
            body.push(ch);
        }
    }
    if quoting { format!("\"{body}\"") } else { body }
}

/// `toFilesPatch`: the files API without `diff --git` headers, assembled into a unified patch.
fn files_patch(entries: &[Value]) -> (String, bool) {
    let mut sections = String::new();
    let mut truncated = false;
    for value in entries {
        let Some(filename) = value["filename"].as_str() else {
            continue;
        };
        let hunks = value["patch"].as_str().unwrap_or_default();
        let status = value["status"].as_str().map(|s| s.trim().to_lowercase());
        let status = status.as_deref();
        let additions = value["additions"].as_u64().unwrap_or(0);
        let deletions = value["deletions"].as_u64().unwrap_or(0);
        if hunks.is_empty() && (additions + deletions > 0 || status == Some("modified")) {
            truncated = true;
        }
        let old_path = if status == Some("renamed") {
            value["previous_filename"]
                .as_str()
                .filter(|p| !p.is_empty())
                .unwrap_or(filename)
        } else {
            filename
        };
        let mut header = vec![format!(
            "diff --git {} {}",
            quote_patch_path(&format!("a/{old_path}")),
            quote_patch_path(&format!("b/{filename}"))
        )];
        match status {
            Some("added") => header.push("new file mode 100644".into()),
            Some("removed") => header.push("deleted file mode 100644".into()),
            Some("renamed") => {
                let similarity = if !hunks.is_empty() || additions + deletions > 0 {
                    0
                } else {
                    100
                };
                header.push(format!("similarity index {similarity}%"));
                header.push(format!("rename from {}", quote_patch_path(old_path)));
                header.push(format!("rename to {}", quote_patch_path(filename)));
            }
            _ => {}
        }
        header.push(format!(
            "--- {}",
            if status == Some("added") {
                "/dev/null".to_owned()
            } else {
                quote_patch_path(&format!("a/{old_path}"))
            }
        ));
        header.push(format!(
            "+++ {}",
            if status == Some("removed") {
                "/dev/null".to_owned()
            } else {
                quote_patch_path(&format!("b/{filename}"))
            }
        ));
        let header = header.join("\n");
        if hunks.is_empty() {
            sections.push_str(&format!("{header}\n"));
        } else {
            let hunks = hunks.strip_suffix('\n').unwrap_or(hunks);
            sections.push_str(&format!("{header}\n{hunks}\n"));
        }
    }
    (sections, truncated)
}

async fn files_page(
    settings: &Value,
    project: &ListProject,
    number: u64,
    page: u64,
) -> Result<Value, GitHubError> {
    let (owner, name) = owner_name(&project.repository);
    let (base, _) = github::api_urls(&project.host);
    let answer = github::send(
        settings,
        github::Request {
            host: &project.host,
            operation: "getPullRequestDiff",
            method: reqwest::Method::GET,
            url: format!(
                "{base}/repos/{owner}/{name}/pulls/{number}/files?per_page={DIFF_FILES_PAGE_SIZE}&page={page}"
            ),
            body: None,
            interactive: false,
            graphql: false,
            accept: None,
        },
    )
    .await?;
    if answer.text.len() > DIFF_MAX_OUTPUT_BYTES {
        return Err(GitHubError::Other {
            tag: "GitHubPullRequestReadError",
            message: "GitHub returned an unreadable getPullRequestDiff response.".into(),
            cause: None,
        });
    }
    let entries = answer.body.as_array().cloned().unwrap_or_default();
    let (patch, truncated) = files_patch(&entries);
    Ok(json!({
        "patch": patch,
        "truncated": truncated,
        "nextCursor": if entries.len() >= DIFF_FILES_PAGE_SIZE { json!((page + 1).to_string()) } else { Value::Null },
    }))
}

fn diff_cursor_page(cursor: &str) -> Option<u64> {
    let valid = !cursor.is_empty()
        && cursor.len() <= 7
        && !cursor.starts_with('0')
        && cursor.bytes().all(|b| b.is_ascii_digit());
    valid.then(|| cursor.parse().ok()).flatten()
}

/// `DIFF_CACHE_TTL`: a page read is held a minute, until a write to its pull request.
const DIFF_CACHE_TTL_MS: i64 = 60_000;
const DIFF_CACHE_CAPACITY: usize = 128;

type HeldDiffs = HashMap<String, (i64, Value)>;

fn diff_cache() -> &'static std::sync::Mutex<HeldDiffs> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<HeldDiffs>> = std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// A write bumps its pull request's epoch in T3, which retires every held page of its diff.
pub fn forget_diffs(key: Option<&str>) {
    let mut held = diff_cache().lock().expect("diff cache");
    match key {
        Some(key) => held.retain(|k, _| k.split('\u{0}').next() != Some(key)),
        None => held.clear(),
    }
}

/// `PullRequestService.diff` over `getPullRequestDiff`: the whole diff, or the changed files a
/// page at a time when GitHub refuses or it is too large.
pub async fn diff(
    state: &SharedState,
    reference: &Ref,
    cursor: Option<&str>,
) -> Result<Value, Value> {
    let project = github_project(state, reference).await?;
    let key = format!(
        "{}\u{0}{}",
        super::pr_reads::ref_key(
            &project.project_id,
            Some(&project.host),
            &project.repository,
            reference.number
        ),
        cursor.unwrap_or_default()
    );
    let now = crate::time::now_ms();
    if let Some((at, value)) = diff_cache().lock().expect("diff cache").get(&key)
        && now - at < DIFF_CACHE_TTL_MS
    {
        return Ok(value.clone());
    }
    let read = diff_uncached(state, &project, reference, cursor).await?;
    let mut held = diff_cache().lock().expect("diff cache");
    if held.len() >= DIFF_CACHE_CAPACITY {
        held.retain(|_, (at, _)| now - *at < DIFF_CACHE_TTL_MS);
        if held.len() >= DIFF_CACHE_CAPACITY {
            held.clear();
        }
    }
    held.insert(key, (crate::time::now_ms(), read.clone()));
    Ok(read)
}

async fn diff_uncached(
    state: &SharedState,
    project: &ListProject,
    reference: &Ref,
    cursor: Option<&str>,
) -> Result<Value, Value> {
    let project = project.clone();
    let settings = crate::forge::settings(state);
    let number = reference.number;
    let fail = |error: &GitHubError| github_failure("diff", "getDiff", error);
    if let Some(cursor) = cursor {
        let Some(page) = diff_cursor_page(cursor) else {
            return Err(operation_error("diff", "This diff cursor is not valid."));
        };
        return files_page(&settings, &project, number, page)
            .await
            .map_err(|e| fail(&e));
    }
    let (owner, name) = owner_name(&project.repository);
    let (base, _) = github::api_urls(&project.host);
    let answer = github::send(
        &settings,
        github::Request {
            host: &project.host,
            operation: "getPullRequestDiff",
            method: reqwest::Method::GET,
            url: format!("{base}/repos/{owner}/{name}/pulls/{number}"),
            body: None,
            interactive: false,
            graphql: false,
            accept: Some("application/vnd.github.diff"),
        },
    )
    .await;
    match answer {
        Ok(answer) if answer.text.len() <= DIFF_MAX_OUTPUT_BYTES => {
            Ok(json!({"patch": answer.text, "truncated": false, "nextCursor": null}))
        }
        Ok(_) => files_page(&settings, &project, number, 1)
            .await
            .map_err(|e| fail(&e)),
        Err(error @ GitHubError::Response { .. }) => files_page(&settings, &project, number, 1)
            .await
            .map_err(|_| fail(&error)),
        Err(error) => Err(fail(&error)),
    }
}

/// `headerPath`: a `--- ` or `+++ ` line's path without its side prefix.
fn header_path(line: &str, prefix: &str) -> Option<String> {
    let rest = line.get(4..)?;
    let token = rest.split('\t').next().unwrap_or(rest);
    let path = if token.starts_with('"') {
        super::pr_diff::unquote(token)
    } else {
        token.to_owned()
    };
    path.strip_prefix(prefix).map(str::to_owned)
}

/// `HUNK_HEADER`: the old and new start lines.
fn hunk_starts(line: &str) -> Option<(u64, u64)> {
    let rest = line.strip_prefix("@@ -")?;
    let digits = |text: &str| -> Option<(u64, usize)> {
        let end = text
            .bytes()
            .position(|b| !b.is_ascii_digit())
            .unwrap_or(text.len());
        (end > 0).then(|| text[..end].parse().ok().map(|n| (n, end)))?
    };
    let skip_count = |text: &str| -> Option<usize> {
        match text.strip_prefix(',') {
            Some(after) => digits(after).map(|(_, end)| end + 1),
            None => Some(0),
        }
    };
    let (old, end) = digits(rest)?;
    let rest = &rest[end..];
    let rest = &rest[skip_count(rest)?..];
    let rest = rest.strip_prefix(" +")?;
    let (new, end) = digits(rest)?;
    let rest = &rest[end..];
    let rest = &rest[skip_count(rest)?..];
    rest.starts_with(" @@").then_some((old, new))
}

/// `reviewPositionInPatch`: where a line of `path` sits in a unified patch, with the base path
/// when the file was renamed.
pub fn review_position(
    patch: &str,
    path: &str,
    line: u64,
    side: &str,
) -> Option<(Value, Option<String>)> {
    let mut old_path: Option<String> = None;
    let mut renamed_from: Option<String> = None;
    let mut in_file = false;
    let mut in_hunks = false;
    let mut old_line = 0u64;
    let mut new_line = 0u64;
    for text in patch.split('\n') {
        let text = text.strip_suffix('\r').unwrap_or(text);
        if text.starts_with("diff --git ") {
            old_path = None;
            renamed_from = None;
            in_file = false;
            in_hunks = false;
        } else if !in_hunks && text.starts_with("--- ") {
            old_path = header_path(text, "a/");
        } else if !in_hunks && text.starts_with("+++ ") {
            in_file = header_path(text, "b/")
                .or_else(|| old_path.clone())
                .as_deref()
                == Some(path);
            renamed_from = old_path.clone().filter(|old| in_file && old != path);
        } else if text.starts_with("@@") {
            let Some((old, new)) = hunk_starts(text) else {
                continue;
            };
            in_hunks = true;
            old_line = old;
            new_line = new;
        } else if in_file && in_hunks {
            if text.starts_with('+') {
                if side == "new" && new_line == line {
                    return Some((json!({"kind": "added", "newLine": new_line}), renamed_from));
                }
                new_line += 1;
            } else if text.starts_with('-') {
                if side == "old" && old_line == line {
                    return Some((
                        json!({"kind": "deleted", "oldLine": old_line}),
                        renamed_from,
                    ));
                }
                old_line += 1;
            } else if text.starts_with(' ') {
                if (if side == "new" { new_line } else { old_line }) == line {
                    return Some((
                        json!({
                            "kind": "context",
                            "oldLine": old_line,
                            "newLine": new_line,
                            "side": if side == "new" { "right" } else { "left" },
                        }),
                        renamed_from,
                    ));
                }
                old_line += 1;
                new_line += 1;
            }
        }
    }
    None
}

/// `selectChecks`: the failing checks, or the one named (case-insensitively).
async fn select_checks(
    settings: &Value,
    project: &ListProject,
    number: u64,
    check: Option<&str>,
    operation: &str,
) -> Result<Vec<Value>, Value> {
    let checks = super::pr_detail::fresh_checks(settings, project, number)
        .await
        .map_err(|e| github_failure(operation, "getChangeRequestChecks", &e))?;
    let named = check.map(|c| c.trim().to_lowercase());
    let matches: Vec<&Value> = match &named {
        None => checks
            .iter()
            .filter(|c| matches!(c["status"].as_str(), Some("failure" | "cancelled")))
            .collect(),
        Some(named) => checks
            .iter()
            .filter(|c| c["name"].as_str().unwrap_or_default().to_lowercase() == *named)
            .collect(),
    };
    if named.is_some() && matches.is_empty() {
        let names: Vec<&str> = checks.iter().filter_map(|c| c["name"].as_str()).collect();
        let names = if names.is_empty() {
            "none".to_owned()
        } else {
            names.join(", ")
        };
        return Err(operation_error(
            operation,
            &format!(
                "No check is named {}. Checks: {names}.",
                check.unwrap_or_default()
            ),
        ));
    }
    Ok(matches
        .into_iter()
        .map(|c| json!({"name": c["name"], "url": c["url"]}))
        .collect())
}

/// `gitHubActionsJobId`: the job id of an Actions check run, from its run or job link.
pub fn actions_job_id(url: Option<&str>) -> Option<String> {
    let url = url?;
    static JOB: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static RUN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let job =
        JOB.get_or_init(|| regex::Regex::new(r"/runs/\d+/jobs?/(\d+)(?:[/?#]|$)").expect("valid"));
    let run = RUN.get_or_init(|| {
        regex::Regex::new(r"^https://[^/]+/[^/]+/[^/]+/runs/(\d+)(?:[/?#]|$)").expect("valid")
    });
    job.captures(url)
        .or_else(|| run.captures(url))
        .map(|c| c[1].to_owned())
}

/// `tailLogLines`: the last lines of a log, at most 32,000 UTF-16 units.
fn tail_log_lines(text: &str, lines: usize) -> (String, bool) {
    let text = text.strip_suffix('\n').unwrap_or(text);
    let all: Vec<&str> = text.split('\n').collect();
    let log = all[all.len().saturating_sub(lines)..].join("\n");
    let units: Vec<u16> = log.encode_utf16().collect();
    if units.len() <= LOG_TAIL_MAX_CHARS {
        return (log, all.len() > lines);
    }
    let mut start = units.len() - LOG_TAIL_MAX_CHARS;
    if (0xDC00..0xE000).contains(&units[start])
        && start > 0
        && (0xD800..0xDC00).contains(&units[start - 1])
    {
        start += 1;
    }
    (String::from_utf16_lossy(&units[start..]), true)
}

fn within_repository(error: &GitHubError) -> String {
    match error {
        GitHubError::NotFound { github_errors, .. } if !github_errors.is_empty() => format!(
            "GitHub could not find the requested resource. GitHub said: {}",
            github_errors.join("; ")
        ),
        _ => "GitHub could not find the requested resource.".into(),
    }
}

/// A check's own failure (not found, or another refusal), or the call's.
fn check_failure(error: &GitHubError) -> Option<String> {
    match error {
        GitHubError::NotFound { .. } => Some(within_repository(error)),
        GitHubError::Response { .. } => Some(error.message()),
        _ => None,
    }
}

async fn rest(
    settings: &Value,
    host: &str,
    operation: &str,
    method: reqwest::Method,
    path: &str,
) -> Result<github::Answer, GitHubError> {
    let (base, _) = github::api_urls(host);
    github::send(
        settings,
        github::Request {
            host,
            operation,
            method,
            url: format!("{base}/{path}"),
            body: None,
            interactive: false,
            graphql: false,
            accept: None,
        },
    )
    .await
}

/// A job without a log: its check run's conclusion, output and annotations say why.
async fn missing_log(
    settings: &Value,
    host: &str,
    root: &str,
    job: &str,
    fallback: String,
) -> String {
    let run_path = format!("{root}/check-runs/{job}");
    let annotations_path = format!("{root}/check-runs/{job}/annotations?per_page=50");
    let run = rest(
        settings,
        host,
        "readCheckRun",
        reqwest::Method::GET,
        &run_path,
    );
    let annotations = rest(
        settings,
        host,
        "readCheckRun",
        reqwest::Method::GET,
        &annotations_path,
    );
    let (run, annotations) = tokio::join!(run, annotations);
    let (Ok(run), Ok(annotations)) = (run, annotations) else {
        return fallback;
    };
    let Some(annotations) = annotations.body.as_array() else {
        return fallback;
    };
    let run = run.body;
    let conclusion = run["conclusion"].as_str().filter(|c| !c.is_empty());
    let mut lines = vec![format!(
        "GitHub returned no log for this job{}.",
        conclusion.map_or(String::new(), |c| format!("; it concluded {c}"))
    )];
    for key in ["title", "summary"] {
        if let Some(text) = run["output"][key].as_str() {
            lines.push(text.to_owned());
        }
    }
    for annotation in annotations {
        let level = annotation["annotation_level"]
            .as_str()
            .filter(|l| !l.is_empty())
            .map_or(String::new(), |l| format!("{l}: "));
        lines.push(format!(
            "{level}{}",
            annotation["message"].as_str().unwrap_or_default()
        ));
    }
    lines.retain(|line| !line.trim().is_empty());
    lines.join("\n")
}

/// `PullRequestService.checkLogs`: the tails of the failing checks' logs (five at most), or the
/// one check named.
pub async fn check_logs(
    state: &SharedState,
    reference: &Ref,
    check: Option<&str>,
    tail_lines: usize,
) -> Result<Value, Value> {
    let project = github_project(state, reference).await?;
    let settings = crate::forge::settings(state);
    let checks = select_checks(&settings, &project, reference.number, check, "checkLogs").await?;
    if checks.is_empty() {
        return Ok(json!([]));
    }
    let (shown, rest_checks) = if check.is_none() && checks.len() > DEFAULT_CHECK_LOGS {
        (
            checks[..DEFAULT_CHECK_LOGS].to_vec(),
            checks[DEFAULT_CHECK_LOGS..].to_vec(),
        )
    } else {
        (checks, Vec::new())
    };
    let (owner, name) = owner_name(&project.repository);
    let root = format!("repos/{owner}/{name}");
    let host = project.host.clone();
    let reads = futures_util::future::join_all(shown.into_iter().map(|check| {
        let settings = &settings;
        let root = &root;
        let host = &host;
        async move {
            let mut out = check.clone();
            let Some(job) = actions_job_id(check["url"].as_str()) else {
                out["log"] = Value::Null;
                out["truncated"] = json!(false);
                out["detail"] = json!(NO_LOG);
                return Ok(out);
            };
            let (base, _) = github::api_urls(host);
            let read = github::send(
                settings,
                github::Request {
                    host,
                    operation: "readCheckLog",
                    method: reqwest::Method::GET,
                    url: format!("{base}/{root}/actions/jobs/{job}/logs"),
                    body: None,
                    interactive: false,
                    graphql: false,
                    accept: None,
                },
            )
            .await;
            match read {
                Ok(answer) => {
                    let too_large = answer.text.len() > CHECK_LOG_MAX_BYTES;
                    let text = if too_large {
                        let mut end = CHECK_LOG_MAX_BYTES;
                        while !answer.text.is_char_boundary(end) {
                            end -= 1;
                        }
                        &answer.text[..end]
                    } else {
                        answer.text.as_str()
                    };
                    let (log, truncated) = tail_log_lines(text, tail_lines);
                    out["log"] = json!(log);
                    out["truncated"] = json!(truncated || too_large);
                    out["detail"] = if too_large {
                        json!("The log is too large; this is from its start.")
                    } else {
                        Value::Null
                    };
                    Ok(out)
                }
                Err(error) => match check_failure(&error) {
                    Some(fallback) => {
                        let detail = missing_log(settings, host, root, &job, fallback).await;
                        out["log"] = Value::Null;
                        out["truncated"] = json!(false);
                        out["detail"] = json!(detail);
                        Ok(out)
                    }
                    None => Err(error),
                },
            }
        }
    }))
    .await;
    let mut logs = Vec::new();
    for read in reads {
        logs.push(read.map_err(|e| github_failure("checkLogs", "getCheckLogs", &e))?);
    }
    for check in rest_checks {
        logs.push(json!({
            "name": check["name"],
            "url": check["url"],
            "log": null,
            "truncated": false,
            "detail": "Not read, to keep the reply short. Ask for this check by name.",
        }));
    }
    Ok(Value::Array(logs))
}

struct Located {
    name: Value,
    job: Option<String>,
    run: Option<u64>,
    detail: Option<String>,
}

/// `PullRequestService.rerunChecks`: each Actions job re-run, a run's failed jobs together when
/// they are exactly the selection; readers refresh either way.
pub async fn rerun_checks(
    state: &SharedState,
    reference: &Ref,
    check: Option<&str>,
) -> Result<Value, Value> {
    let project = github_project(state, reference).await?;
    let settings = crate::forge::settings(state);
    super::pr_detail::forget(Some(&reference.key()));
    let checks = select_checks(&settings, &project, reference.number, check, "rerunChecks").await?;
    if checks.is_empty() {
        return Ok(json!([]));
    }
    let (owner, name) = owner_name(&project.repository);
    let root = format!("repos/{owner}/{name}/actions");
    let host = project.host.clone();
    let located: Vec<Located> = futures_util::future::join_all(checks.into_iter().map(|check| {
        let settings = &settings;
        let root = &root;
        let host = &host;
        async move {
            let job = actions_job_id(check["url"].as_str());
            let name = check["name"].clone();
            let Some(job) = job else {
                return Located {
                    name,
                    job: None,
                    run: None,
                    detail: Some(NOT_A_JOB.into()),
                };
            };
            match rest(
                settings,
                host,
                "readCheckJob",
                reqwest::Method::GET,
                &format!("{root}/jobs/{job}"),
            )
            .await
            {
                Ok(answer) => match answer.body["run_id"].as_f64() {
                    Some(run) => Located {
                        name,
                        job: Some(job),
                        run: Some(run as u64),
                        detail: None,
                    },
                    None => Located {
                        name,
                        job: Some(job),
                        run: None,
                        detail: Some(NOT_A_JOB.into()),
                    },
                },
                Err(error) => Located {
                    name,
                    job: Some(job),
                    run: None,
                    detail: Some(check_failure(&error).unwrap_or_else(|| error.message())),
                },
            }
        }
    }))
    .await;
    let mut by_run: BTreeMap<u64, Vec<&Located>> = BTreeMap::new();
    let mut run_order: Vec<u64> = Vec::new();
    for entry in &located {
        if let Some(run) = entry.run {
            if !by_run.contains_key(&run) {
                run_order.push(run);
            }
            by_run.entry(run).or_default().push(entry);
        }
    }
    let post = |path: String| {
        let settings = &settings;
        let host = &host;
        async move {
            match rest(settings, host, "rerunChecks", reqwest::Method::POST, &path).await {
                Ok(_) => Ok(None),
                Err(error) => match check_failure(&error) {
                    Some(detail) => Ok(Some(detail)),
                    None => Err(error),
                },
            }
        }
    };
    let mut outcomes: HashMap<Option<String>, Option<String>> = HashMap::new();
    let mut failure: Option<GitHubError> = None;
    for run in run_order {
        let jobs = &by_run[&run];
        let first = jobs[0];
        if jobs.len() > 1 {
            let failed: HashSet<String> = match rest(
                &settings,
                &host,
                "readRunJobs",
                reqwest::Method::GET,
                &format!("{root}/runs/{run}/jobs?filter=latest&per_page=100"),
            )
            .await
            {
                Ok(answer) => {
                    let listed = answer.body["jobs"].as_array().cloned().unwrap_or_default();
                    let total = answer.body["total_count"].as_u64().unwrap_or(0);
                    if total as usize > listed.len() {
                        HashSet::new()
                    } else {
                        listed
                            .iter()
                            .filter(|job| {
                                FAILED_CONCLUSIONS
                                    .contains(&job["conclusion"].as_str().unwrap_or_default())
                            })
                            .filter_map(|job| job["id"].as_f64().map(|id| (id as u64).to_string()))
                            .collect()
                    }
                }
                Err(_) => HashSet::new(),
            };
            if failed.len() == jobs.len()
                && jobs
                    .iter()
                    .all(|job| failed.contains(job.job.as_deref().unwrap_or_default()))
            {
                match post(format!("{root}/runs/{run}/rerun-failed-jobs")).await {
                    Ok(detail) => {
                        for job in jobs {
                            outcomes.insert(job.job.clone(), detail.clone());
                        }
                    }
                    Err(error) => failure = Some(error),
                }
                continue;
            }
        }
        match post(format!(
            "{root}/jobs/{}/rerun",
            first.job.as_deref().unwrap_or_default()
        ))
        .await
        {
            Ok(detail) => {
                outcomes.insert(first.job.clone(), detail);
            }
            Err(error) => failure = Some(error),
        }
        for job in &jobs[1..] {
            outcomes.insert(job.job.clone(), Some(ONE_JOB_AT_A_TIME.into()));
        }
    }
    super::pull_requests::refresh_after_mutation(
        state,
        &json!({
            "projectId": reference.project_id,
            "host": project.host,
            "repository": project.repository,
            "number": reference.number,
        }),
    )
    .await;
    if let Some(error) = failure {
        return Err(github_failure("rerunChecks", "rerunChecks", &error));
    }
    Ok(Value::Array(
        located
            .iter()
            .map(|entry| {
                let outcome = match entry.run {
                    None => entry.detail.clone(),
                    Some(_) => outcomes.get(&entry.job).cloned().flatten(),
                };
                json!({
                    "name": entry.name,
                    "rerun": entry.run.is_some() && outcome.is_none(),
                    "detail": outcome,
                })
            })
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_review_lines_like_t3() {
        let patch = "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1,3 +1,3 @@\n one\n-two\n+TWO\n three\n";
        let (added, _) = review_position(patch, "a.txt", 2, "new").expect("added");
        assert_eq!(added, json!({"kind": "added", "newLine": 2}));
        let (deleted, _) = review_position(patch, "a.txt", 2, "old").expect("deleted");
        assert_eq!(deleted, json!({"kind": "deleted", "oldLine": 2}));
        let (context, _) = review_position(patch, "a.txt", 3, "new").expect("context");
        assert_eq!(context["kind"], "context");
        assert!(review_position(patch, "a.txt", 9, "new").is_none());
        assert!(review_position(patch, "b.txt", 1, "new").is_none());
    }

    #[test]
    fn reads_actions_job_ids_and_log_tails() {
        assert_eq!(
            actions_job_id(Some("https://github.com/a/b/actions/runs/5/job/77")).as_deref(),
            Some("77")
        );
        assert_eq!(
            actions_job_id(Some("https://github.com/a/b/runs/88")).as_deref(),
            Some("88")
        );
        assert_eq!(actions_job_id(Some("https://ci.example/x")), None);
        assert_eq!(tail_log_lines("a\nb\nc\n", 2), ("b\nc".to_owned(), true));
        assert_eq!(tail_log_lines("a\nb", 5), ("a\nb".to_owned(), false));
    }
}
