//! What GitLab does as a checkout's source control provider (`GitLabCli.ts`,
//! `GitLabSourceControlProvider.ts`, `gitLabMergeRequests.ts`): merge requests by branch or
//! reference, opening and checking one out, and projects by name.

use std::collections::HashMap;

use serde_json::{Value, json};

use super::{Call, CliError, execute, host_of, parsed};
use crate::forge::github::pulls::{ListState, ReadFailure};
use crate::forge::remote::encode_uri_component;
use crate::time::normalize_iso;

const LIST_MAX_BYTES: usize = 8_000_000;
const REPOSITORY_UNREADABLE: &str = "GitLab CLI returned invalid repository JSON.";

impl From<CliError> for ReadFailure {
    fn from(error: CliError) -> Self {
        Self {
            cause: Some(error.defect()),
            command: Some("glab"),
            ..Self::new(error.detail)
        }
    }
}

fn trimmed(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// `projectPathWithNamespace`.
fn project_path(project: &Value) -> Option<&str> {
    let namespace = &project["namespace"];
    [
        &project["path_with_namespace"],
        &project["pathWithNamespace"],
        &namespace["full_path"],
        &namespace["fullPath"],
        &namespace["path"],
    ]
    .into_iter()
    .find_map(trimmed)
}

fn set_source_project(record: &mut Value, path: Option<&str>) {
    let Some(path) = path else {
        return;
    };
    record["headRepositoryNameWithOwner"] = json!(path);
    if let Some(owner) = path
        .split('/')
        .next()
        .map(str::trim)
        .filter(|o| !o.is_empty())
    {
        record["headRepositoryOwnerLogin"] = json!(owner);
    }
}

/// `normalizeGitLabMergeRequestRecord`: the change request, and the id of its source project when
/// that is all GitLab says about another repository.
fn change_request(raw: &Value) -> Option<(Value, Option<i64>)> {
    let text_or_null = |key: &str| match &raw[key] {
        Value::Null => Some(Value::Null),
        text @ Value::String(_) => Some(text.clone()),
        _ => None,
    };
    let updated = match &raw["updated_at"] {
        Value::Null => Value::Null,
        at => json!(normalize_iso(
            at.as_str()
                .filter(|at| crate::time::parse_iso(at).is_some())?
        )),
    };
    let state = match trimmed(&raw["state"]).map(str::to_lowercase).as_deref() {
        Some("merged") => "merged",
        Some("closed") => "closed",
        _ => "open",
    };
    let mut record = json!({
        "number": raw["iid"].as_u64().filter(|number| *number > 0)?,
        "title": trimmed(&raw["title"])?,
        "url": trimmed(&raw["web_url"])?,
        "baseRefName": trimmed(&raw["target_branch"])?,
        "headRefName": trimmed(&raw["source_branch"])?,
        "state": state,
        "closedAt": text_or_null("closed_at")?,
        "mergedAt": text_or_null("merged_at")?,
        "updatedAt": updated,
    });
    if let Some(sha) = trimmed(&raw["sha"]) {
        record["headSha"] = json!(sha);
    }
    if raw["draft"] == true || raw["work_in_progress"] == true {
        record["isDraft"] = json!(true);
    }
    let (source, target) = (
        project_path(&raw["source_project"]),
        project_path(&raw["target_project"]),
    );
    let source_id = raw["source_project_id"].as_i64();
    let is_cross = match (source_id, raw["target_project_id"].as_i64()) {
        (Some(from), Some(to)) => Some(from != to),
        _ => source
            .zip(target)
            .map(|(from, to)| from.to_lowercase() != to.to_lowercase()),
    };
    if let Some(is_cross) = is_cross {
        record["isCrossRepository"] = json!(is_cross);
    }
    set_source_project(&mut record, source);
    let unresolved = source_id.filter(|_| is_cross == Some(true) && source.is_none());
    Some((record, unresolved))
}

/// Names the source projects of merge requests from forks, each asked for once.
async fn with_source_projects(
    cwd: &str,
    records: Vec<(Value, Option<i64>)>,
    known: &mut HashMap<i64, Option<String>>,
) -> Vec<Value> {
    let mut missing: Vec<i64> = records.iter().filter_map(|(_, id)| *id).collect();
    missing.sort_unstable();
    missing.dedup();
    missing.retain(|id| !known.contains_key(id));
    for some in missing.chunks(8) {
        let read = some.iter().map(|id| async move {
            let args = vec!["api".to_owned(), format!("projects/{id}")];
            let project = execute(Call {
                cwd,
                args,
                ..Call::default()
            })
            .await
            .ok();
            let project = project.as_ref().and_then(parsed).unwrap_or_default();
            (
                *id,
                trimmed(&project["path_with_namespace"]).map(str::to_owned),
            )
        });
        known.extend(futures_util::future::join_all(read).await);
    }
    records
        .into_iter()
        .map(|(mut record, id)| {
            let path = id.and_then(|id| known.get(&id)?.as_deref());
            set_source_project(&mut record, path);
            record
        })
        .collect()
}

/// A head selector's owner, when it names one, and its branch.
fn split_selector(selector: &str) -> (Option<&str>, &str) {
    let selector = selector.trim();
    match selector.split_once(':') {
        Some((owner, branch)) if !owner.trim().is_empty() && !branch.trim().is_empty() => {
            (Some(owner.trim()), branch.trim())
        }
        _ => (None, selector),
    }
}

/// `listMergeRequests`: those from a branch, in the checkout's project or in `repository`.
pub async fn list(
    cwd: &str,
    head_selector: &str,
    state: ListState,
    limit: usize,
    repository: Option<&str>,
) -> Result<Vec<Value>, CliError> {
    let (owner, branch) = split_selector(head_selector);
    let mut known = HashMap::new();
    let (mut page_size, mut page) = (limit, 1);
    let mut items = Vec::new();
    while items.len() < limit {
        let args = match repository {
            None => {
                let mut args: Vec<String> = ["mr", "list", "--source-branch", branch]
                    .map(str::to_owned)
                    .into();
                match state {
                    ListState::Open => {}
                    ListState::Closed => args.push("--closed".into()),
                    ListState::Merged => args.push("--merged".into()),
                    ListState::All => args.push("--all".into()),
                }
                args.extend(["--per-page".into(), page_size.to_string()]);
                if page > 1 {
                    args.extend(["--page".into(), page.to_string()]);
                }
                args.extend(["--output".into(), "json".into()]);
                args
            }
            Some(repository) => {
                let query = url::form_urlencoded::Serializer::new(String::new())
                    .append_pair("source_branch", branch)
                    .append_pair(
                        "state",
                        match state {
                            ListState::Open => "opened",
                            ListState::Closed => "closed",
                            ListState::Merged => "merged",
                            ListState::All => "all",
                        },
                    )
                    .append_pair("per_page", &page_size.to_string())
                    .append_pair("page", &page.to_string())
                    .finish();
                let project = encode_uri_component(repository);
                vec![
                    "api".into(),
                    format!("projects/{project}/merge_requests?{query}"),
                ]
            }
        };
        let output = execute(Call {
            cwd,
            args,
            max_output_bytes: Some(LIST_MAX_BYTES),
            ..Call::default()
        })
        .await?;
        if output.stdout_truncated && page_size > 1 {
            (page_size, page) = ((page_size / 2).max(1), 1);
            items.clear();
            continue;
        }
        if output.stdout.trim().is_empty() {
            break;
        }
        let rows = match parsed(&output) {
            Some(Value::Array(rows)) if !output.stdout_truncated => rows,
            _ => {
                return Err(CliError::unreadable(
                    "GitLabMergeRequestListDecodeError",
                    "listMergeRequests",
                    "GitLab CLI returned invalid MR list JSON.",
                    "MR list output was truncated",
                ));
            }
        };
        let records: Vec<(Value, Option<i64>)> = rows.iter().filter_map(change_request).collect();
        if owner.is_some() {
            items.extend(with_source_projects(cwd, records, &mut known).await);
        } else {
            items.extend(records.into_iter().map(|(record, _)| record));
        }
        if page * page_size >= limit || rows.len() < page_size {
            break;
        }
        page += 1;
    }
    items.truncate(limit);
    Ok(items)
}

fn is_url(reference: &str) -> bool {
    let lower = reference.to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://")
}

async fn on_reference(
    cwd: &str,
    reference: &str,
    args: &[&str],
) -> Result<crate::vcs::process::Output, CliError> {
    let host = is_url(reference).then(|| host_of(reference));
    let mut args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    args.extend(["--".to_owned(), reference.to_owned()]);
    execute(Call {
        cwd,
        named_host: host.as_deref(),
        args,
        ..Call::default()
    })
    .await
    .map_err(|error| {
        if error.is_not_found {
            CliError {
                tag: "GitLabMergeRequestNotFoundError",
                detail: format!(
                    "Merge request {reference} was not found. Check the MR number or URL and try again."
                ),
                ..error
            }
        } else {
            error
        }
    })
}

/// `getMergeRequest`.
pub async fn read(cwd: &str, reference: &str) -> Result<Value, CliError> {
    let output = on_reference(cwd, reference, &["mr", "view", "--output", "json"]).await?;
    let record = parsed(&output).as_ref().and_then(change_request);
    let record = record.ok_or_else(|| {
        CliError::unreadable(
            "GitLabMergeRequestDecodeError",
            "getMergeRequest",
            "GitLab CLI returned invalid merge request JSON.",
            "Expected a merge request",
        )
    })?;
    let mut named = with_source_projects(cwd, vec![record], &mut HashMap::new()).await;
    Ok(named.remove(0))
}

/// `checkoutMergeRequest`.
pub async fn check_out(cwd: &str, reference: &str) -> Result<(), CliError> {
    on_reference(cwd, reference, &["mr", "checkout"])
        .await
        .map(drop)
}

/// The project `glab` takes a checkout for: `GITLAB_REPO`, else its pick among the remotes.
async fn own_project(cwd: &str) -> Result<Value, CliError> {
    let args = vec!["api".to_owned(), "projects/:fullpath".to_owned()];
    let output = execute(Call {
        cwd,
        args,
        ..Call::default()
    })
    .await?;
    parsed(&output).filter(Value::is_object).ok_or_else(|| {
        CliError::unreadable(
            "GitLabRepositoryDecodeError",
            "getDefaultBranch",
            REPOSITORY_UNREADABLE,
            "Expected object",
        )
    })
}

pub async fn default_branch(cwd: &str) -> Result<Option<String>, CliError> {
    Ok(trimmed(&own_project(cwd).await?["default_branch"]).map(str::to_owned))
}

/// `createsChangeRequestsIn`: whether a merge request from this checkout lands in `repository`.
pub async fn creates_change_requests_in(cwd: &str, repository: Option<&str>) -> bool {
    let Some(repository) = repository else {
        return true;
    };
    let identity = |project: &Value| {
        let path = trimmed(&project["path_with_namespace"])?.to_lowercase();
        Some((project["id"].as_i64()?, path))
    };
    let Some((id, path)) = own_project(cwd).await.ok().as_ref().and_then(identity) else {
        return true;
    };
    if path == repository.to_lowercase() {
        return true;
    }
    // A remote that still names a renamed project reaches it through GitLab's redirect.
    let project = format!("projects/{}", encode_uri_component(repository));
    let args = vec!["api".to_owned(), project];
    let renamed = execute(Call {
        cwd,
        args,
        ..Call::default()
    })
    .await
    .ok();
    renamed
        .as_ref()
        .and_then(parsed)
        .as_ref()
        .and_then(identity)
        .is_some_and(|(renamed, _)| renamed == id)
}

fn draft_title(title: &str) -> String {
    let start = title.trim_start().to_ascii_lowercase();
    if ["[draft]", "(draft)", "draft:"]
        .iter()
        .any(|mark| start.starts_with(mark))
    {
        title.to_owned()
    } else {
        format!("Draft: {title}")
    }
}

pub struct Creation<'a> {
    pub base: &'a str,
    pub head_selector: &'a str,
    /// The project the branch is in, when it is another one than the target.
    pub source_repository: Option<&'a str>,
    pub title: &'a str,
    pub body: &'a str,
    pub draft: bool,
}

/// `createMergeRequest`: GitLab opens one through the project its branch is in.
pub async fn create(cwd: &str, creation: &Creation<'_>) -> Result<(), CliError> {
    let (owner, branch) = split_selector(creation.head_selector);
    let mut project = ":fullpath".to_owned();
    let mut fields = vec![
        format!("source_branch={branch}"),
        format!("target_branch={}", creation.base),
    ];
    if creation.source_repository.is_some() || owner.is_some() {
        let target = own_project(cwd).await?;
        let known = target["id"].as_i64().zip(trimmed(&target["path"]));
        let (id, path) = known.ok_or_else(|| {
            CliError::unreadable(
                "GitLabRepositoryDecodeError",
                "createMergeRequest",
                REPOSITORY_UNREADABLE,
                "Expected a project",
            )
        })?;
        project = encode_uri_component(&match creation.source_repository {
            Some(repository) => repository.to_owned(),
            None => format!("{}/{path}", owner.unwrap_or_default()),
        });
        fields.push(format!("target_project_id={id}"));
    }
    fields.push(format!(
        "title={}",
        if creation.draft {
            draft_title(creation.title)
        } else {
            creation.title.to_owned()
        }
    ));
    let mut args: Vec<String> = ["api", "--method", "POST"].map(str::to_owned).into();
    args.push(format!("projects/{project}/merge_requests"));
    for field in fields {
        args.extend(["--raw-field".to_owned(), field]);
    }
    args.extend(["--field".to_owned(), "description=@-".to_owned()]);
    execute(Call {
        cwd,
        args,
        stdin: Some(creation.body.to_owned()),
        ..Call::default()
    })
    .await
    .map(drop)
}

/// `RawGitLabRepositoryCloneUrlsSchema`, as `nameWithOwner`, `url` and `sshUrl`.
fn clone_urls(
    output: &crate::vcs::process::Output,
    operation: &'static str,
) -> Result<Value, CliError> {
    let read = |project: &Value| {
        trimmed(&project["http_url_to_repo"])?;
        Some(json!({
            "nameWithOwner": trimmed(&project["path_with_namespace"])?,
            "url": trimmed(&project["web_url"])?,
            "sshUrl": trimmed(&project["ssh_url_to_repo"])?,
        }))
    };
    parsed(output).as_ref().and_then(read).ok_or_else(|| {
        CliError::unreadable(
            "GitLabRepositoryDecodeError",
            operation,
            REPOSITORY_UNREADABLE,
            "Expected a project",
        )
    })
}

/// `parseRepositoryLookup`: a project's address as its host and path; a path alone has no host.
fn lookup_parts(repository: &str) -> (Option<String>, String) {
    let whole = || (None, repository.to_owned());
    if !is_url(repository.trim()) {
        return whole();
    }
    let Ok(url) = reqwest::Url::parse(repository.trim()) else {
        return whole();
    };
    let Some(path) = crate::host::assets::decode_uri_component(url.path()) else {
        return whole();
    };
    let path = path
        .split_once("/-/")
        .map_or(path.as_str(), |(project, _)| project);
    let path = path.strip_suffix("/-").unwrap_or(path).trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    match url.host_str() {
        Some(host) if !path.is_empty() => {
            let host = url
                .port()
                .map_or(host.to_owned(), |port| format!("{host}:{port}"));
            (Some(host), path.to_owned())
        }
        _ => whole(),
    }
}

/// `getRepositoryCloneUrls`.
pub async fn repository_clone_urls(cwd: &str, repository: &str) -> Result<Value, CliError> {
    let (host, path) = lookup_parts(repository);
    let mut args = vec!["api".to_owned()];
    if let Some(host) = &host {
        args.extend(["--hostname".to_owned(), host.clone()]);
    }
    args.push(format!("projects/{}", encode_uri_component(&path)));
    let output = execute(Call {
        cwd,
        named_host: host.as_deref(),
        args,
        ..Call::default()
    })
    .await?;
    clone_urls(&output, "getRepositoryCloneUrls")
}

/// `createRepository`.
pub async fn create_repository(
    cwd: &str,
    repository: &str,
    visibility: &str,
) -> Result<Value, CliError> {
    let parts: Vec<&str> = repository
        .split('/')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    let (name, namespace) = match parts.split_last() {
        Some((name, namespace)) => (*name, namespace.join("/")),
        None => (repository.trim(), String::new()),
    };
    let mut fields = vec![
        format!("path={name}"),
        format!("name={name}"),
        format!("visibility={visibility}"),
    ];
    if !namespace.is_empty() {
        let path = format!("namespaces/{}", encode_uri_component(&namespace));
        let args = vec!["api".to_owned(), path];
        let output = execute(Call {
            cwd,
            args,
            ..Call::default()
        })
        .await?;
        let id = parsed(&output)
            .and_then(|namespace| namespace["id"].as_i64())
            .ok_or_else(|| {
                CliError::unreadable(
                    "GitLabNamespaceDecodeError",
                    "createRepository",
                    "GitLab CLI returned invalid namespace JSON.",
                    "Expected a namespace",
                )
            })?;
        fields.push(format!("namespace_id={id}"));
    }
    let mut args: Vec<String> = ["api", "--method", "POST", "projects"]
        .map(str::to_owned)
        .into();
    for field in fields {
        args.extend(["--raw-field".to_owned(), field]);
    }
    let output = execute(Call {
        cwd,
        args,
        ..Call::default()
    })
    .await?;
    clone_urls(&output, "createRepository")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_merge_request_from_a_fork_names_its_source_or_its_id() {
        let mut raw = json!({"iid": 7, "title": " T ", "web_url": "https://gitlab.com/a/b/-/merge_requests/7",
            "source_branch": "x", "target_branch": "main", "state": "opened", "draft": true, "sha": "abc",
            "source_project_id": 2, "target_project_id": 1, "updated_at": "2026-12-01T10:00:00Z"});
        let (record, unresolved) = change_request(&raw).unwrap();
        assert_eq!(
            (record["title"].as_str(), record["state"].as_str()),
            (Some("T"), Some("open"))
        );
        assert_eq!(record["isCrossRepository"], json!(true));
        assert_eq!(record["updatedAt"], "2026-12-01T10:00:00.000Z");
        assert_eq!(unresolved, Some(2));
        raw["source_project"] = json!({"path_with_namespace": "me/sub/b"});
        let (record, unresolved) = change_request(&raw).unwrap();
        assert_eq!(record["headRepositoryOwnerLogin"], "me");
        assert_eq!(unresolved, None);
        raw["iid"] = json!(0);
        assert!(change_request(&raw).is_none());
    }

    #[test]
    fn a_projects_address_gives_its_host_and_path() {
        let parts = |address: &str| lookup_parts(address);
        assert_eq!(parts("group/sub/app"), (None, "group/sub/app".into()));
        assert_eq!(
            parts("https://git.acme.test:8443/group/app.git/"),
            (Some("git.acme.test:8443".into()), "group/app".into())
        );
        assert_eq!(
            parts("https://gitlab.com/group/app/-/tree/main"),
            (Some("gitlab.com".into()), "group/app".into())
        );
    }
}
