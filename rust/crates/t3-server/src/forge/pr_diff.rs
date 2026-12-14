//! `PullRequestService.diffFileContents` over GitHub: a file's two sides, offered only for files
//! the change request's diff names (`changesFile`), read at the merge base and the head.
//!
//! Gap: a diff GitHub refuses whole (over 300 files or 8 MiB) pages through `pulls/:n/files`
//! in T3; here such a file reads as not part of the change request.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use serde_json::{Value, json};

use super::github::{self, GitHubError};
use super::pr_details::{github_project, owner_name};
use super::pr_reads::{Ref, github_failure};
use super::pull_requests::ListProject;
use crate::SharedState;

const DIFF_TTL_MS: i64 = 60_000;
const DIFF_MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const DIFF_FILE_MAX_OUTPUT_BYTES: usize = 1024 * 1024;

/// `unquoteGitPatchPath`: C-style quoted names git writes for unusual bytes.
pub fn unquote(token: &str) -> String {
    if token.len() < 2 || !token.starts_with('"') || !token.ends_with('"') {
        return token.to_owned();
    }
    let body = &token[1..token.len() - 1];
    let mut bytes: Vec<u8> = Vec::new();
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            let mut buffer = [0u8; 4];
            bytes.extend_from_slice(c.encode_utf8(&mut buffer).as_bytes());
            continue;
        }
        match chars.next() {
            Some('"') => bytes.push(0x22),
            Some('\\') => bytes.push(0x5c),
            Some('a') => bytes.push(0x07),
            Some('b') => bytes.push(0x08),
            Some('f') => bytes.push(0x0c),
            Some('n') => bytes.push(0x0a),
            Some('r') => bytes.push(0x0d),
            Some('t') => bytes.push(0x09),
            Some('v') => bytes.push(0x0b),
            Some(d) if d.is_digit(8) => {
                let mut value = d.to_digit(8).unwrap_or(0);
                for _ in 0..2 {
                    match chars.peek() {
                        Some(n) if n.is_digit(8) => {
                            value = value * 8 + n.to_digit(8).unwrap_or(0);
                            chars.next();
                        }
                        _ => break,
                    }
                }
                bytes.push((value & 0xff) as u8);
            }
            Some(other) => {
                bytes.push(b'\\');
                let mut buffer = [0u8; 4];
                bytes.extend_from_slice(other.encode_utf8(&mut buffer).as_bytes());
            }
            None => bytes.push(b'\\'),
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn quoted_end(rest: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    let mut at = 1;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => at += 2,
            b'"' => return Some(at),
            _ => at += 1,
        }
    }
    None
}

fn side_path(rest: &str, prefix: &str) -> Option<String> {
    let token = rest.split('\t').next().unwrap_or_default();
    if token == "/dev/null" {
        return None;
    }
    let path = unquote(token);
    Some(path.strip_prefix(prefix).map(str::to_owned).unwrap_or(path))
}

fn header_side(token: &str, prefix: &str) -> Option<String> {
    unquote(token).strip_prefix(prefix).map(str::to_owned)
}

fn header_paths(rest: &str) -> (Option<String>, Option<String>) {
    if rest.starts_with('"') {
        let Some(end) = quoted_end(rest) else {
            return (None, None);
        };
        if rest.as_bytes().get(end + 1) != Some(&b' ') {
            return (None, None);
        }
        return (
            header_side(&rest[..=end], "a/"),
            header_side(&rest[end + 2..], "b/"),
        );
    }
    if rest.ends_with('"') {
        let Some(opens) = rest.find('"') else {
            return (None, None);
        };
        if opens < 1 || rest.as_bytes()[opens - 1] != b' ' {
            return (None, None);
        }
        return (
            header_side(&rest[..opens - 1], "a/"),
            header_side(&rest[opens..], "b/"),
        );
    }
    if !rest.starts_with("a/") {
        return (None, None);
    }
    let splits: Vec<usize> = rest.match_indices(" b/").map(|(at, _)| at).collect();
    let chosen = splits
        .iter()
        .copied()
        .find(|&at| rest.get(2..at) == rest.get(at + 3..))
        .or(if splits.len() == 1 {
            Some(splits[0])
        } else {
            None
        });
    match chosen {
        Some(at) if at >= 2 => (
            Some(rest[2..at].to_owned()),
            Some(rest[at + 3..].to_owned()),
        ),
        _ => (None, None),
    }
}

/// `parseDiffFilePaths`: each file section's old and new path.
pub fn diff_file_paths(patch: &str) -> Vec<(Option<String>, Option<String>)> {
    let mut entries = Vec::new();
    let mut entry: Option<(Option<String>, Option<String>, bool)> = None;
    for line in patch.split('\n') {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some((old, new, _)) = entry.take() {
                entries.push((old, new));
            }
            let (old, new) = header_paths(rest);
            entry = Some((old, new, false));
            continue;
        }
        let Some((old, new, in_body)) = entry.as_mut() else {
            continue;
        };
        if *in_body {
            continue;
        }
        if line.starts_with("@@") {
            *in_body = true;
        } else if let Some(rest) = line
            .strip_prefix("copy from ")
            .or_else(|| line.strip_prefix("rename from "))
        {
            *old = Some(unquote(rest));
        } else if let Some(rest) = line
            .strip_prefix("copy to ")
            .or_else(|| line.strip_prefix("rename to "))
        {
            *new = Some(unquote(rest));
        } else if let Some(rest) = line.strip_prefix("--- ") {
            *old = side_path(rest, "a/");
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            *new = side_path(rest, "b/");
        }
    }
    if let Some((old, new, _)) = entry {
        entries.push((old, new));
    }
    entries
        .into_iter()
        .filter(|(old, new)| old.is_some() || new.is_some())
        .collect()
}

type FileSet = Vec<(String, String)>;

fn diff_files() -> &'static Mutex<HashMap<String, (i64, FileSet)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (i64, FileSet)>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// The files the pull request's whole diff names, held a minute.
async fn changed_files(
    settings: &Value,
    project: &ListProject,
    number: u64,
    commit: Option<&str>,
) -> Result<FileSet, GitHubError> {
    let key = format!(
        "{}\0{}",
        super::pr_reads::ref_key(
            &project.project_id,
            Some(&project.host),
            &project.repository,
            number,
        ),
        commit.unwrap_or_default()
    );
    let now = crate::time::now_ms();
    if let Some((at, files)) = diff_files().lock().expect("diff files").get(&key).cloned()
        && now - at <= DIFF_TTL_MS
    {
        return Ok(files);
    }
    let (owner, name) = owner_name(&project.repository);
    let (base, _) = github::api_urls(&project.host);
    let answer = github::send(
        settings,
        github::Request {
            host: &project.host,
            operation: "getPullRequestDiff",
            method: reqwest::Method::GET,
            url: match commit {
                Some(commit) => format!("{base}/repos/{owner}/{name}/commits/{commit}"),
                None => format!("{base}/repos/{owner}/{name}/pulls/{number}"),
            },
            body: None,
            interactive: false,
            graphql: false,
            accept: Some("application/vnd.github.diff"),
        },
    )
    .await?;
    let patch = if answer.text.len() > DIFF_MAX_OUTPUT_BYTES {
        ""
    } else {
        answer.text.as_str()
    };
    let files: FileSet = diff_file_paths(patch)
        .into_iter()
        .map(|(old, new)| {
            let old_path = old.clone().or_else(|| new.clone()).unwrap_or_default();
            let new_path = new.or(old).unwrap_or_default();
            (old_path, new_path)
        })
        .collect();
    diff_files()
        .lock()
        .expect("diff files")
        .insert(key, (now, files.clone()));
    Ok(files)
}

fn is_commit_sha(value: &str) -> bool {
    (7..=64).contains(&value.len()) && value.chars().all(|c| c.is_ascii_hexdigit())
}

fn read_error(tag: &'static str, message: &str) -> GitHubError {
    GitHubError::Other {
        tag,
        message: message.to_owned(),
        cause: None,
    }
}

/// `getPullRequestDiffFileContents`.
async fn file_contents(
    settings: &Value,
    project: &ListProject,
    number: u64,
    commit: Option<&str>,
    change_type: &str,
    old_path: &str,
    new_path: &str,
) -> Result<Value, GitHubError> {
    let (owner, name) = owner_name(&project.repository);
    let host = &project.host;
    let operation = "getPullRequestDiffFileContents";
    let refs = github::rest_get(
        settings,
        host,
        operation,
        &match commit {
            Some(commit) => format!("repos/{owner}/{name}/commits/{commit}"),
            None => format!("repos/{owner}/{name}/pulls/{number}"),
        },
        false,
    )
    .await?;
    let (base_ref, head_ref) = match commit {
        Some(_) => (
            Some(
                refs["parents"][0]["sha"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            ),
            refs["sha"].as_str().map(str::to_owned),
        ),
        None => (
            refs["base"]["sha"].as_str().map(str::to_owned),
            refs["head"]["sha"].as_str().map(str::to_owned),
        ),
    };
    let root_commit_new_file =
        commit.is_some() && change_type == "new" && base_ref.as_deref() == Some("");
    let (Some(base_ref), Some(head_ref)) = (base_ref, head_ref) else {
        return Err(read_error(
            "GitHubDiffRevisionsUnavailableError",
            &format!("Pull request #{number} reported no usable base and head revisions."),
        ));
    };
    if (!root_commit_new_file && !is_commit_sha(&base_ref)) || !is_commit_sha(&head_ref) {
        return Err(read_error(
            "GitHubDiffRevisionsUnavailableError",
            &format!("Pull request #{number} reported no usable base and head revisions."),
        ));
    }
    let old_ref = if change_type == "new" || commit.is_some() {
        base_ref.clone()
    } else {
        match github::rest_get(
            settings,
            host,
            operation,
            &format!("repos/{owner}/{name}/compare/{base_ref}...{head_ref}?per_page=1&page=2"),
            false,
        )
        .await
        {
            Ok(compare) => compare["merge_base_commit"]["sha"]
                .as_str()
                .filter(|sha| is_commit_sha(sha))
                .map(str::to_owned)
                .unwrap_or_else(|| base_ref.clone()),
            Err(_) => base_ref.clone(),
        }
    };
    let (owner, name) = (&owner, &name);
    let read = |revision: String, path: String| async move {
        let encoded = path
            .split('/')
            .map(crate::forge::remote::encode_uri_component)
            .collect::<Vec<_>>()
            .join("/");
        let (base, _) = github::api_urls(host);
        let answer = github::send(
            settings,
            github::Request {
                host,
                operation,
                method: reqwest::Method::GET,
                url: format!(
                    "{base}/repos/{owner}/{name}/contents/{encoded}?ref={}",
                    crate::forge::remote::encode_uri_component(&revision)
                ),
                body: None,
                interactive: false,
                graphql: false,
                accept: Some("application/vnd.github.raw+json"),
            },
        )
        .await?;
        if answer.text.len() > DIFF_FILE_MAX_OUTPUT_BYTES {
            return Err(read_error(
                "GitHubDiffFileContentsUnavailableError",
                &format!("The diff file '{path}' exceeds the 1 MB expansion limit."),
            ));
        }
        if answer.text.contains('\0') {
            return Err(read_error(
                "GitHubDiffFileContentsUnavailableError",
                &format!("The diff file '{path}' is binary."),
            ));
        }
        Ok(answer.text)
    };
    let old = async {
        if change_type == "new" {
            Ok(String::new())
        } else {
            read(old_ref.clone(), old_path.to_owned()).await
        }
    };
    let new = async {
        if change_type == "deleted" {
            Ok(String::new())
        } else {
            read(head_ref.clone(), new_path.to_owned()).await
        }
    };
    let (old, new) = tokio::join!(old, new);
    Ok(json!({"oldContents": old?, "newContents": new?}))
}

/// `withListedCommit`: a named commit must prefix exactly one of the pull request's commits.
async fn listed_commit(
    state: &SharedState,
    reference: &Ref,
    wanted: &str,
) -> Result<String, Value> {
    let wanted = wanted.trim().to_lowercase();
    let activity = super::pr_activity::activity(state, reference).await?;
    let sha_like = (7..=64).contains(&wanted.len())
        && wanted
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c));
    let listed: Vec<&str> = if sha_like {
        activity["commits"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| c["oid"].as_str())
            .filter(|oid| oid.to_lowercase().starts_with(&wanted))
            .collect()
    } else {
        Vec::new()
    };
    match listed.as_slice() {
        [oid] => Ok((*oid).to_owned()),
        _ => Err(json!({
            "_tag": "PullRequestOperationError",
            "operation": "diffFileContents",
            "detail": "This commit is not part of the change request.",
            "reason": "not-found",
        })),
    }
}

/// `diffFileContents`: only a file the diff changes is read.
pub async fn diff_file_contents(
    state: &SharedState,
    reference: &Ref,
    payload: &Value,
) -> Result<Value, Value> {
    let operation = "diffFileContents";
    let project = github_project(state, reference).await?;
    let settings = crate::forge::settings(state);
    let change_type = payload["changeType"].as_str().unwrap_or("change");
    let old_path = payload["oldPath"].as_str().unwrap_or_default();
    let new_path = payload["newPath"].as_str().unwrap_or_default();
    let commit = match payload["commit"].as_str() {
        Some(wanted) => Some(listed_commit(state, reference, wanted).await?),
        None => None,
    };
    let files = changed_files(&settings, &project, reference.number, commit.as_deref())
        .await
        .map_err(|e| github_failure(operation, "getDiff", &e))?;
    if !files
        .iter()
        .any(|(old, new)| old == old_path && new == new_path)
    {
        return Err(json!({
            "_tag": "PullRequestOperationError",
            "operation": operation,
            "detail": "This file is not part of the change request.",
            "reason": "not-found",
        }));
    }
    file_contents(
        &settings,
        &project,
        reference.number,
        commit.as_deref(),
        change_type,
        old_path,
        new_path,
    )
    .await
    .map_err(|e| github_failure(operation, "getDiffFileContents", &e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_diff_paths_like_t3() {
        let patch = "diff --git a/README b/README\nindex 1..2 100644\n--- a/README\n+++ b/README\n@@ -1 +1 @@\n-a\n+b\ndiff --git a/old name b/new name\nsimilarity index 90%\nrename from old name\nrename to new name\ndiff --git \"a/t\\303\\251st\" \"b/t\\303\\251st\"\nnew file mode 100644\n--- /dev/null\n+++ \"b/t\\303\\251st\"\n";
        assert_eq!(
            diff_file_paths(patch),
            vec![
                (Some("README".into()), Some("README".into())),
                (Some("old name".into()), Some("new name".into())),
                (None, Some("tést".into())),
            ]
        );
    }
}
