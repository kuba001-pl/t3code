//! Reads of one pull request's surroundings (`PullRequestService.filterOptions`,
//! `reviewerCandidates`, `labelCandidates`, `filesViewed`, `changeBreakdown`, `threadComments`)
//! over the GitHub provider (`GitHubPullRequestApi`), with T3's documents byte for byte.

use serde_json::{Map, Value, json};

use super::github::documents as docs;
use super::github::listing::{nodes_of, trimmed};
use super::github::{self, GitHubError};
use super::pr_reads::{Ref, github_failure, require_project};
use super::pull_requests::{ListProject, workspace_projects};
use crate::SharedState;

pub const REVIEWER_REQUEST_REFUSAL: &str =
    "You need write access on this repository to ask for a review.";
pub const LABEL_CHANGE_REFUSAL: &str =
    "You need triage access on this repository to change its labels.";
const FILTER_OPTIONS_LIMIT: usize = 100;
const REPOSITORY_CONCURRENCY: usize = 12;
const FILES_VIEWED_MAX_PAGES: usize = 5;

pub fn operation_error(operation: &str, detail: &str) -> Value {
    json!({"_tag": "PullRequestOperationError", "operation": operation, "detail": detail})
}

/// The GitHub project a reference routes through; other hosts are not served here.
pub async fn github_project(state: &SharedState, reference: &Ref) -> Result<ListProject, Value> {
    let project = require_project(state, reference).await?;
    if project.kind != "github" {
        return Err(
            json!({"_tag": "PullRequestUnavailableError", "reason": "provider-unsupported"}),
        );
    }
    Ok(project)
}

pub fn owner_name(repository: &str) -> (String, String) {
    let parts: Vec<&str> = repository
        .trim()
        .split('/')
        .filter(|p| !p.is_empty())
        .collect();
    match parts.as_slice() {
        [owner, name] => ((*owner).to_owned(), (*name).to_owned()),
        _ => (String::new(), String::new()),
    }
}

/// `found`: a null mapping is GitHub's not-found.
fn found(host: &str, operation: &str) -> GitHubError {
    GitHubError::NotFound {
        host: github::normalize_host(host),
        operation: operation.to_owned(),
        github_errors: Vec::new(),
        credential: None,
        account: None,
        repository_visible: false,
    }
}

/// `nextCursorOf`.
pub fn next_cursor(page_info: &Value) -> Option<String> {
    if page_info["hasNextPage"] == json!(true) {
        trimmed(&page_info["endCursor"])
    } else {
        None
    }
}

/// `readPages` over `GraphQLClient.pages`: the first page without `after`, then each end cursor,
/// until GitHub has no more or `max_pages` were read. A cursor handed back twice stops truncated.
#[allow(clippy::too_many_arguments)]
pub async fn graphql_pages(
    settings: &Value,
    host: &str,
    operation: &str,
    document: &str,
    variables: Value,
    max_pages: usize,
    interactive: bool,
    cursor_of: impl Fn(&Value) -> Option<String>,
) -> Result<(Vec<Value>, bool), GitHubError> {
    let mut pages = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let mut vars = variables.clone();
        if let Some(after) = &after {
            vars["after"] = json!(after);
        }
        let data = github::graphql(settings, host, operation, document, vars, interactive).await?;
        let next = cursor_of(&data);
        pages.push(data);
        match next {
            Some(cursor) if pages.len() < max_pages => {
                if after.as_deref() == Some(cursor.as_str()) {
                    return Ok((pages, true));
                }
                after = Some(cursor);
            }
            Some(_) => return Ok((pages, true)),
            None => return Ok((pages, false)),
        }
    }
}

/// `toActor`.
pub fn actor(raw: &Value) -> Value {
    let Some(login) = trimmed(&raw["login"]) else {
        return Value::Null;
    };
    let mut actor = json!({
        "login": login,
        "name": trimmed(&raw["name"]),
        "avatarUrl": trimmed(&raw["avatarUrl"]),
    });
    if raw["__typename"] == "Bot" {
        actor["isBot"] = json!(true);
    }
    actor
}

/// `toReactions`: the viewer counts but is not listed as an actor.
pub fn reactions(groups: &Value, viewer: Option<&str>) -> Value {
    let viewer = viewer.map(str::to_lowercase);
    let mut out = Vec::new();
    for group in groups.as_array().into_iter().flatten() {
        let content = match trimmed(&group["content"])
            .map(|c| c.to_uppercase())
            .as_deref()
        {
            Some("THUMBS_UP") => "thumbs-up",
            Some("THUMBS_DOWN") => "thumbs-down",
            Some("LAUGH") => "laugh",
            Some("HOORAY") => "hooray",
            Some("CONFUSED") => "confused",
            Some("HEART") => "heart",
            Some("ROCKET") => "rocket",
            Some("EYES") => "eyes",
            _ => continue,
        };
        let logins: Vec<String> = nodes_of(&group["reactors"])
            .iter()
            .filter_map(|n| trimmed(&n["login"]))
            .collect();
        let count = group["reactors"]["totalCount"]
            .as_u64()
            .unwrap_or(0)
            .max(logins.len() as u64);
        if count == 0 {
            continue;
        }
        let actors: Vec<String> = match &viewer {
            None => logins,
            Some(viewer) => logins
                .into_iter()
                .filter(|l| l.to_lowercase() != *viewer)
                .collect(),
        };
        out.push(json!({
            "content": content,
            "count": count,
            "actors": actors,
            "viewerHasReacted": group["viewerHasReacted"],
        }));
    }
    Value::Array(out)
}

/// `toCanWrite`: null is an app installation, which GitHub itself polices.
pub fn can_write(permission: &Value) -> bool {
    if permission.is_null() {
        return true;
    }
    matches!(
        permission
            .as_str()
            .map(|p| p.trim().to_uppercase())
            .as_deref(),
        Some("ADMIN" | "MAINTAIN" | "WRITE")
    )
}

fn can_triage(permission: &Value) -> bool {
    permission
        .as_str()
        .map(|p| p.trim().to_uppercase())
        .as_deref()
        == Some("TRIAGE")
        || can_write(permission)
}

/// `GitHubViewerAccess` and repository access, as `toViewerPermissions` reads them.
#[derive(Debug, Clone, Default)]
pub struct ViewerAccess {
    pub merge_capabilities: Value,
    pub auto_merge_allowed: bool,
    pub can_write: bool,
    pub can_delete_branch: Option<bool>,
    pub can_triage: bool,
    pub can_update: bool,
    pub did_author: bool,
    pub can_update_branch: Option<bool>,
    pub can_merge_now: Option<bool>,
}

/// `toViewerPermissions` over a repository node holding the permission fields.
pub fn viewer_access(repository: &Value) -> ViewerAccess {
    let pr = &repository["pullRequest"];
    ViewerAccess {
        merge_capabilities: json!({
            "merge": repository["mergeCommitAllowed"],
            "squash": repository["squashMergeAllowed"],
            "rebase": repository["rebaseMergeAllowed"],
        }),
        auto_merge_allowed: repository["autoMergeAllowed"] == json!(true),
        can_write: can_write(&repository["viewerPermission"]),
        can_delete_branch: Some(
            pr["headRepository"].is_object()
                && can_write(&pr["headRepository"]["viewerPermission"]),
        ),
        can_triage: can_triage(&repository["viewerPermission"]),
        can_update: pr["viewerCanUpdate"] != json!(false),
        did_author: pr["viewerDidAuthor"] == json!(true),
        can_update_branch: None,
        can_merge_now: None,
    }
}

pub const REVIEW_VERDICTS: [&str; 3] = ["comment", "approve", "request-changes"];
pub const UPDATE_METHODS: [&str; 2] = ["merge", "rebase"];

/// `gitHubViewerPermissions`.
pub fn viewer_permissions(access: &ViewerAccess) -> Map<String, Value> {
    let mut actions: Vec<&str> = Vec::new();
    if access.can_delete_branch == Some(true) {
        actions.push("delete-branch");
    }
    if access.can_write {
        actions.push("merge");
        if access.auto_merge_allowed && access.can_merge_now != Some(true) {
            actions.push("enable-auto-merge");
        }
        actions.extend(["disable-auto-merge", "revert", "approve-workflows"]);
    }
    if access.can_update {
        actions.extend(["ready", "draft", "close", "reopen"]);
    }
    if access.can_update_branch == Some(true) {
        actions.push("update-branch");
    }
    let mut out = Map::new();
    if access.can_write {
        out.insert("stackRebase".into(), json!(true));
    }
    out.insert("actions".into(), json!(actions));
    out.insert("comment".into(), json!(true));
    out.insert(
        "resolve".into(),
        json!(access.can_write || access.did_author),
    );
    out.insert(
        "verdicts".into(),
        if access.did_author {
            json!(["comment"])
        } else {
            json!(REVIEW_VERDICTS)
        },
    );
    out.insert("requestReviewers".into(), json!(access.can_write));
    if access.can_update_branch == Some(true) {
        out.insert("updateMethods".into(), json!(UPDATE_METHODS));
    }
    out.insert("labels".into(), json!(access.can_triage));
    out
}

/// `getViewerAccess`: the light permission read.
pub async fn read_viewer_access(
    settings: &Value,
    project: &ListProject,
    number: u64,
) -> Result<ViewerAccess, GitHubError> {
    let (owner, name) = owner_name(&project.repository);
    let operation = "getViewerAccess";
    let data = github::graphql(
        settings,
        &project.host,
        operation,
        docs::VIEWER_PERMISSIONS,
        json!({"owner": owner, "name": name, "number": number}),
        false,
    )
    .await?;
    if data["repository"].is_null() {
        return Err(found(&project.host, operation));
    }
    Ok(viewer_access(&data["repository"]))
}

/// `reviewerCandidates`.
pub async fn reviewer_candidates(
    state: &SharedState,
    reference: &Ref,
    query: Option<&str>,
) -> Result<Value, Value> {
    let operation = "reviewerCandidates";
    let project = github_project(state, reference).await?;
    let settings = crate::forge::settings(state);
    let access = read_viewer_access(&settings, &project, reference.number)
        .await
        .map_err(|e| github_failure(operation, "getViewerPermissions", &e))?;
    if !viewer_permissions(&access)["requestReviewers"]
        .as_bool()
        .unwrap_or(false)
    {
        return Err(operation_error(operation, REVIEWER_REQUEST_REFUSAL));
    }
    let (owner, name) = owner_name(&project.repository);
    let api_operation = "listReviewerCandidates";
    let data = github::graphql(
        &settings,
        &project.host,
        api_operation,
        docs::REVIEWER_CANDIDATES,
        json!({"owner": owner, "name": name, "number": reference.number, "query": query}),
        false,
    )
    .await
    .map_err(|e| github_failure(operation, api_operation, &e))?;
    let repository = &data["repository"];
    if repository.is_null() {
        return Err(github_failure(
            operation,
            api_operation,
            &found(&project.host, api_operation),
        ));
    }
    Ok(to_reviewer_candidates(repository, query))
}

/// `toReviewerCandidates`: requested reviewers stay listed so they can be withdrawn.
fn to_reviewer_candidates(repository: &Value, query: Option<&str>) -> Value {
    let pr = &repository["pullRequest"];
    let author = trimmed(&pr["author"]["login"]);
    let mut candidates: Vec<(String, Value)> = Vec::new();
    let put = |key: String, value: Value, candidates: &mut Vec<(String, Value)>| {
        if let Some(slot) = candidates.iter_mut().find(|(k, _)| *k == key) {
            slot.1 = value;
        } else {
            candidates.push((key, value));
        }
    };
    for request in nodes_of(&pr["reviewRequests"]) {
        let raw = &request["requestedReviewer"];
        if raw.is_null() {
            continue;
        }
        let slug = trimmed(&raw["slug"]);
        let Some(id) = slug.clone().or_else(|| trimmed(&raw["login"])) else {
            continue;
        };
        let team = slug.is_some();
        let login = if team {
            trimmed(&raw["combinedSlug"]).unwrap_or_else(|| id.clone())
        } else {
            id.clone()
        };
        let name = if raw.get("teamName").is_some() {
            trimmed(&raw["teamName"])
        } else {
            trimmed(&raw["name"])
        };
        let avatar = if raw.get("teamAvatarUrl").is_some() {
            trimmed(&raw["teamAvatarUrl"])
        } else {
            trimmed(&raw["avatarUrl"])
        };
        let kind = if team { "team" } else { "user" };
        put(
            format!("{kind} {id}"),
            json!({"id": id, "kind": kind, "login": login, "name": name, "avatarUrl": avatar, "isRequested": true}),
            &mut candidates,
        );
    }
    let mut host_matches: Vec<String> = Vec::new();
    for node in nodes_of(&repository["assignableUsers"]) {
        let login = trimmed(&node["login"]);
        if let Some(login) = &login {
            host_matches.push(login.clone());
        }
        let Some(login) = login else { continue };
        if Some(&login) == author.as_ref()
            || candidates
                .iter()
                .any(|(k, _)| *k == format!("user {login}"))
        {
            continue;
        }
        put(
            format!("user {login}"),
            json!({"id": login, "kind": "user", "login": login, "name": trimmed(&node["name"]), "avatarUrl": trimmed(&node["avatarUrl"]), "isRequested": false}),
            &mut candidates,
        );
    }
    let filtering = query.is_some_and(|q| !q.trim().is_empty());
    let list: Vec<Value> = candidates
        .into_iter()
        .map(|(_, v)| v)
        .filter(|c| {
            !filtering
                || (c["kind"] == "user"
                    && host_matches
                        .iter()
                        .any(|m| Some(m.as_str()) == c["id"].as_str()))
        })
        .collect();
    json!({
        "candidates": list,
        "truncated": repository["assignableUsers"]["pageInfo"]["hasNextPage"] == json!(true),
    })
}

/// `labelCandidates`.
pub async fn label_candidates(state: &SharedState, reference: &Ref) -> Result<Value, Value> {
    let operation = "labelCandidates";
    let project = github_project(state, reference).await?;
    let settings = crate::forge::settings(state);
    let access = read_viewer_access(&settings, &project, reference.number)
        .await
        .map_err(|e| github_failure(operation, "getViewerPermissions", &e))?;
    if viewer_permissions(&access)["labels"] == json!(false) {
        return Err(operation_error(operation, LABEL_CHANGE_REFUSAL));
    }
    let (owner, name) = owner_name(&project.repository);
    let api_operation = "listLabelCandidates";
    let data = github::graphql(
        &settings,
        &project.host,
        api_operation,
        docs::LABEL_CANDIDATES,
        json!({"owner": owner, "name": name, "number": reference.number}),
        false,
    )
    .await
    .map_err(|e| github_failure(operation, api_operation, &e))?;
    let repository = &data["repository"];
    if repository.is_null() {
        return Err(github_failure(
            operation,
            api_operation,
            &found(&project.host, api_operation),
        ));
    }
    let applied: Vec<String> = nodes_of(&repository["pullRequest"]["labels"])
        .iter()
        .filter_map(|l| trimmed(&l["name"]))
        .fold(Vec::new(), |mut acc, name| {
            if !acc.contains(&name) {
                acc.push(name);
            }
            acc
        });
    let mut candidates: Vec<(String, Value)> = Vec::new();
    for node in nodes_of(&repository["labels"]) {
        let Some(name) = trimmed(&node["name"]) else {
            continue;
        };
        let value = json!({
            "name": name,
            "color": trimmed(&node["color"]),
            "description": trimmed(&node["description"]),
            "isApplied": applied.contains(&name),
        });
        match candidates.iter_mut().find(|(k, _)| *k == name) {
            Some(slot) => slot.1 = value,
            None => candidates.push((name, value)),
        }
    }
    let mut list: Vec<Value> = applied
        .iter()
        .filter(|name| !candidates.iter().any(|(k, _)| k == *name))
        .map(|name| json!({"name": name, "color": null, "description": null, "isApplied": true}))
        .collect();
    list.extend(candidates.into_iter().map(|(_, v)| v));
    Ok(json!({
        "candidates": list,
        "truncated": repository["labels"]["pageInfo"]["hasNextPage"] == json!(true),
    }))
}

/// `foldPullRequestCompletionSearch`.
pub fn fold_search(text: &str) -> String {
    let lower = text.to_lowercase();
    let mut out = String::with_capacity(lower.len());
    let mut previous = '\0';
    for c in lower.chars() {
        if c == '\u{0307}' && previous == 'i' {
            continue;
        }
        out.push(c);
        previous = c;
    }
    crate::forge::nfc(&out).replace('ς', "σ")
}

/// `rankFilterOptions`: exact matches, then prefixes, then the rest.
fn rank_filter_options(
    pages: &[(Vec<Value>, bool)],
    query: Option<&str>,
    key_of: impl Fn(&Value) -> String,
    texts_of: impl Fn(&Value) -> Vec<Option<String>>,
    host_order: bool,
) -> (Vec<Value>, bool) {
    let query = fold_search(query.map(str::trim).unwrap_or_default());
    let mut unique: Vec<(String, &Value)> = Vec::new();
    for (items, _) in pages {
        for item in items {
            let key = key_of(item).to_lowercase();
            if !unique.iter().any(|(k, _)| *k == key) {
                unique.push((key, item));
            }
        }
    }
    let mut ranked: Vec<(u8, String, &Value)> = unique
        .into_iter()
        .filter_map(|(_, item)| {
            let texts: Vec<String> = texts_of(item)
                .into_iter()
                .flatten()
                .filter(|t| !t.is_empty())
                .map(|t| fold_search(&t))
                .collect();
            let score = if query.is_empty() || texts.contains(&query) {
                0
            } else if texts.iter().any(|t| t.starts_with(&query)) {
                1
            } else if texts.iter().any(|t| t.contains(&query)) {
                2
            } else {
                return None;
            };
            Some((score, key_of(item), item))
        })
        .collect();
    ranked.sort_by(|a, b| {
        a.0.cmp(&b.0).then_with(|| {
            if host_order {
                std::cmp::Ordering::Equal
            } else {
                a.1.to_lowercase().cmp(&b.1.to_lowercase())
            }
        })
    });
    let truncated = ranked.len() > FILTER_OPTIONS_LIMIT || pages.iter().any(|(_, t)| *t);
    (
        ranked
            .into_iter()
            .take(FILTER_OPTIONS_LIMIT)
            .map(|(_, _, item)| item.clone())
            .collect(),
        truncated,
    )
}

/// `referenceSearchQuery`.
pub fn reference_search_query(repository: &str, query: Option<&str>) -> String {
    let text = query.map(str::trim).unwrap_or_default();
    let mut parts = vec![format!("repo:{repository}")];
    if !text.is_empty() && !text.chars().all(|c| c.is_ascii_digit()) {
        parts.push(format!("in:title {}", search_phrase(text)));
    }
    parts.push("sort:updated-desc".into());
    parts.join(" ")
}

/// `searchPhrase`: user text quoted so it cannot add qualifiers.
pub fn search_phrase(query: &str) -> String {
    format!("\"{}\"", query.replace('\\', "\\\\").replace('"', "\\\""))
}

fn reference_candidate(node: &Value) -> Option<Value> {
    let number = node["number"].as_u64()?;
    match node["__typename"].as_str()? {
        "Issue" => Some(json!({
            "reference": format!("#{number}"),
            "kind": "issue",
            "number": number,
            "title": node["title"],
            "state": if node["issueState"] == "OPEN" { "open" } else { "closed" },
        })),
        "PullRequest" => Some(json!({
            "reference": format!("#{number}"),
            "kind": "change-request",
            "number": number,
            "title": node["title"],
            "state": match node["pullRequestState"].as_str() {
                Some("OPEN") => "open",
                Some("MERGED") => "merged",
                _ => "closed",
            },
        })),
        _ => None,
    }
}

async fn filter_page(
    settings: &Value,
    project: &ListProject,
    kind: &str,
    query: Option<&str>,
) -> Result<(Vec<Value>, bool), GitHubError> {
    let (owner, name) = owner_name(&project.repository);
    let host = &project.host;
    match kind {
        "labels" => {
            let operation = "listRepositoryLabels";
            let data = github::graphql(
                settings,
                host,
                operation,
                docs::REPOSITORY_LABELS,
                json!({"owner": owner, "name": name, "query": query}),
                false,
            )
            .await?;
            let repository = &data["repository"];
            if repository.is_null() {
                return Err(found(host, operation));
            }
            let items = nodes_of(&repository["labels"])
                .iter()
                .filter_map(|n| {
                    trimmed(&n["name"])
                        .map(|name| json!({"name": name, "color": trimmed(&n["color"])}))
                })
                .collect();
            Ok((
                items,
                repository["labels"]["pageInfo"]["hasNextPage"] == json!(true),
            ))
        }
        "authors" => {
            let operation = "searchRepositoryAuthors";
            let data = github::graphql(
                settings,
                host,
                operation,
                docs::REPOSITORY_AUTHORS,
                json!({"owner": owner, "name": name, "query": query}),
                false,
            )
            .await?;
            let repository = &data["repository"];
            if repository.is_null() {
                return Err(found(host, operation));
            }
            let items = nodes_of(&repository["mentionableUsers"])
                .iter()
                .filter_map(|n| {
                    trimmed(&n["login"]).map(|login| {
                        json!({"login": login, "name": trimmed(&n["name"]), "avatarUrl": trimmed(&n["avatarUrl"])})
                    })
                })
                .collect();
            Ok((
                items,
                repository["mentionableUsers"]["pageInfo"]["hasNextPage"] == json!(true),
            ))
        }
        _ => {
            let operation = "searchRepositoryReferences";
            let parsed = query
                .filter(|q| !q.is_empty() && q.chars().all(|c| c.is_ascii_digit()))
                .and_then(|q| q.parse::<u64>().ok())
                .unwrap_or(0);
            let exact = parsed > 0 && parsed <= 2_147_483_647;
            let search = |lookup: bool| {
                github::graphql(
                    settings,
                    host,
                    operation,
                    docs::REPOSITORY_REFERENCES,
                    json!({
                        "owner": owner,
                        "name": name,
                        "q": reference_search_query(&project.repository, query),
                        "number": if lookup { parsed } else { 0 },
                        "exact": lookup,
                    }),
                    false,
                )
            };
            let data = match search(exact).await {
                Err(GitHubError::NotFound { .. }) if exact => search(false).await?,
                other => other?,
            };
            let exact_node = &data["repository"]["issueOrPullRequest"];
            let mut nodes: Vec<&Value> = Vec::new();
            if !exact_node.is_null() {
                nodes.push(exact_node);
            }
            nodes.extend(nodes_of(&data["search"]));
            Ok((
                nodes.into_iter().filter_map(reference_candidate).collect(),
                data["search"]["pageInfo"]["hasNextPage"] == json!(true),
            ))
        }
    }
}

/// `filterOptions`: labels, authors or references across the repositories a listing covers.
pub async fn filter_options(state: &SharedState, payload: &Value) -> Value {
    let kind = payload["kind"].as_str().unwrap_or("labels");
    let query = payload["query"]
        .as_str()
        .map(str::trim)
        .filter(|q| !q.is_empty());
    let project_ids: Option<Vec<String>> = payload["projectIds"].as_array().map(|ids| {
        ids.iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect()
    });
    let supported = workspace_projects(
        state,
        payload["projectId"].as_str(),
        project_ids.as_deref(),
        payload["host"].as_str().map(str::trim),
    )
    .await
    .supported;
    let mut repositories: Vec<ListProject> = Vec::new();
    for project in supported {
        if project.kind == "github"
            && !repositories
                .iter()
                .any(|r| r.cursor_key == project.cursor_key)
        {
            repositories.push(project);
        }
    }
    let settings = crate::forge::settings(state);
    let mut pages = Vec::new();
    for chunk in repositories.chunks(REPOSITORY_CONCURRENCY) {
        let reads = futures_util::future::join_all(
            chunk
                .iter()
                .map(|project| filter_page(&settings, project, kind, query)),
        )
        .await;
        pages.extend(reads.into_iter().filter_map(Result::ok));
    }
    let empty = || Value::Array(Vec::new());
    match kind {
        "labels" => {
            let (items, truncated) = rank_filter_options(
                &pages,
                query,
                |l| l["name"].as_str().unwrap_or_default().to_owned(),
                |l| vec![trimmed(&l["name"])],
                false,
            );
            json!({"labels": items, "authors": empty(), "references": empty(), "truncated": truncated})
        }
        "references" => {
            let (items, truncated) = rank_filter_options(
                &pages,
                query,
                |c| c["reference"].as_str().unwrap_or_default().to_owned(),
                |c| {
                    vec![
                        Some(c["number"].to_string()),
                        c["title"].as_str().map(str::to_owned),
                    ]
                },
                true,
            );
            json!({"labels": empty(), "authors": empty(), "references": items, "truncated": truncated})
        }
        _ => {
            let (items, truncated) = rank_filter_options(
                &pages,
                query,
                |a| a["login"].as_str().unwrap_or_default().to_owned(),
                |a| vec![trimmed(&a["login"]), trimmed(&a["name"])],
                false,
            );
            json!({"labels": empty(), "authors": items, "references": empty(), "truncated": truncated})
        }
    }
}

fn files_cursor(data: &Value) -> Option<String> {
    next_cursor(&data["repository"]["pullRequest"]["files"]["pageInfo"])
}

/// `filesViewed`: GitHub keeps each reader's viewed marks itself.
pub async fn files_viewed(state: &SharedState, reference: &Ref) -> Result<Value, Value> {
    let operation = "filesViewed";
    let project = github_project(state, reference).await?;
    let settings = crate::forge::settings(state);
    let (owner, name) = owner_name(&project.repository);
    let (pages, truncated) = graphql_pages(
        &settings,
        &project.host,
        "getPullRequestFilesViewed",
        docs::PULL_REQUEST_FILES_VIEWED,
        json!({"owner": owner, "name": name, "number": reference.number}),
        FILES_VIEWED_MAX_PAGES,
        false,
        files_cursor,
    )
    .await
    .map_err(|e| github_failure(operation, "getFilesViewed", &e))?;
    let files: Vec<Value> = pages
        .iter()
        .flat_map(|page| nodes_of(&page["repository"]["pullRequest"]["files"]))
        .filter_map(|node| {
            let path = node["path"].as_str().filter(|p| !p.is_empty())?;
            let state = match node["viewerViewedState"]
                .as_str()
                .map(|s| s.trim().to_uppercase())
                .as_deref()
            {
                Some("VIEWED") => "viewed",
                Some("DISMISSED") => "dismissed",
                _ => "unviewed",
            };
            Some(json!({"path": path, "state": state}))
        })
        .collect();
    Ok(json!({"files": files, "truncated": truncated}))
}

/// `changeBreakdown`: null when the per-file counts are cut short.
pub async fn change_breakdown(state: &SharedState, reference: &Ref) -> Result<Value, Value> {
    let operation = "changeBreakdown";
    let project = github_project(state, reference).await?;
    let settings = crate::forge::settings(state);
    let (owner, name) = owner_name(&project.repository);
    let (pages, truncated) = graphql_pages(
        &settings,
        &project.host,
        "getPullRequestFileStats",
        docs::PULL_REQUEST_FILE_STATS,
        json!({"owner": owner, "name": name, "number": reference.number}),
        FILES_VIEWED_MAX_PAGES,
        false,
        files_cursor,
    )
    .await
    .map_err(|e| github_failure(operation, "getFileStats", &e))?;
    if truncated {
        return Ok(Value::Null);
    }
    let files: Vec<(String, u64, u64)> = pages
        .iter()
        .flat_map(|page| nodes_of(&page["repository"]["pullRequest"]["files"]))
        .filter_map(|node| {
            let path = node["path"].as_str().filter(|p| !p.is_empty())?;
            Some((
                path.to_owned(),
                node["additions"].as_u64().unwrap_or(0),
                node["deletions"].as_u64().unwrap_or(0),
            ))
        })
        .collect();
    Ok(super::changed_files::summarize(&files))
}

/// `toThreadComment`.
pub fn thread_comment(comment: &Value, viewer: Option<&str>) -> Value {
    let mut out = json!({
        "id": comment["id"],
        "author": actor(&comment["author"]),
        "body": comment["body"],
        "createdAt": comment["createdAt"],
        "editedAt": comment["lastEditedAt"],
        "url": trimmed(&comment["url"]),
        "reactions": reactions(&comment["reactionGroups"], viewer),
    });
    if let Some(review_url) = trimmed(&comment["pullRequestReview"]["url"]) {
        out["reviewUrl"] = json!(review_url);
    }
    out
}

/// `threadComments`: a later page of one review thread, refused when the thread is another
/// pull request's.
pub async fn thread_comments(
    state: &SharedState,
    reference: &Ref,
    thread_id: &str,
    cursor: &str,
) -> Result<Value, Value> {
    let operation = "threadComments";
    let api_operation = "getReviewThreadComments";
    let project = github_project(state, reference).await?;
    let settings = crate::forge::settings(state);
    let (owner, name) = owner_name(&project.repository);
    let data = github::graphql(
        &settings,
        &project.host,
        api_operation,
        docs::REVIEW_THREAD_COMMENTS,
        json!({"owner": owner, "name": name, "number": reference.number, "threadId": thread_id, "after": cursor}),
        false,
    )
    .await
    .map_err(|e| github_failure(operation, api_operation, &e))?;
    let viewer = trimmed(&data["viewer"]["login"]);
    let thread = if data["node"]["__typename"] == "PullRequestReviewThread" {
        &data["node"]
    } else {
        &Value::Null
    };
    let pull_request_id = &data["repository"]["pullRequest"]["id"];
    if pull_request_id.is_null() || *pull_request_id != thread["pullRequest"]["id"] {
        return Err(github_failure(
            operation,
            api_operation,
            &GitHubError::Other {
                tag: "GitHubSubjectScopeError",
                message: "The named subject did not belong to the named pull request.".into(),
                cause: None,
            },
        ));
    }
    let loaded = nodes_of(&thread["comments"]);
    let shown: Vec<Value> = loaded
        .iter()
        .filter(|c| c["isMinimized"] != json!(true))
        .map(|c| thread_comment(c, viewer.as_deref()))
        .collect();
    Ok(json!({
        "comments": shown,
        "hiddenCount": loaded.len() - shown.len(),
        "nextCursor": next_cursor(&thread["comments"]["pageInfo"]),
    }))
}
