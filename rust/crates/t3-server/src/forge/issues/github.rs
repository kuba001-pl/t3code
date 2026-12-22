//! GitHub as an issue tracker (`source-control-github/src/server/GitHubIssueTracker.ts` and
//! `gitHubIssueJson.ts`): search, the issue with its conversation, events and closing pull
//! requests, issue statuses on github.com, REST writes, reactions, templates and candidates.

use serde_json::{Value, json};

use super::templates;
use super::tracker::{
    Api, ListInput, Target, TrackerError, TrackerResult, UpdateInput, nodes, trimmed,
};
use crate::forge::github::{self, GitHubError, Request, documents as docs};
use crate::forge::pr_details::reactions as to_reactions;

const KIND: &str = "github";

pub fn capabilities() -> Value {
    json!({
        "create": true,
        "edit": true,
        "comment": true,
        "labels": true,
        "assignees": true,
        "reactions": true,
        "templates": true,
        "linkedPullRequests": true,
        "events": true,
        "search": true,
    })
}

/// Issue statuses are a github.com preview; Enterprise Server rejects a query that names them.
fn asks_statuses(host: &str) -> bool {
    host.to_lowercase() == "github.com"
}

fn reason_for(error: &GitHubError) -> &'static str {
    match error {
        GitHubError::CliMissing { .. } => "missing-tool",
        GitHubError::NotSignedIn { .. }
        | GitHubError::HostDisabled { .. }
        | GitHubError::Authentication { .. } => "unauthenticated",
        GitHubError::RateLimit { .. } | GitHubError::Paused { .. } => "rate-limited",
        GitHubError::NotFound { .. } => "not-found",
        _ => "failed",
    }
}

fn failure_detail(reason: &str) -> &'static str {
    match reason {
        "missing-tool" => "GitHub CLI is not installed.",
        "unauthenticated" => "GitHub authentication is unavailable. Sign in and retry.",
        "rate-limited" => "GitHub API rate limit exceeded.",
        "not-found" => "GitHub could not find the requested issue.",
        _ => "The GitHub issue request failed.",
    }
}

fn fail(operation: &str, error: &GitHubError) -> TrackerError {
    let reason = reason_for(error);
    TrackerError::new(KIND, operation, reason, failure_detail(reason))
        .with_retry_at(error.retry_at())
        .with_cause(error.defect())
}

fn invalid(operation: &str, detail: &str) -> TrackerError {
    TrackerError::new(KIND, operation, "failed", detail)
}

fn not_found(operation: &str) -> TrackerError {
    TrackerError::new(
        KIND,
        operation,
        "not-found",
        "GitHub could not find the requested issue.",
    )
}

/// GitHub refused the status fields themselves, as it may for an account the preview skips.
fn statuses_refused(error: &GitHubError) -> bool {
    let GitHubError::Response {
        messages: Some(messages),
        ..
    } = error
    else {
        return false;
    };
    messages.iter().any(|message| {
        let lower = message.to_lowercase();
        lower.contains("planningstatus")
            || lower.contains("viewercansetstatus")
            || has_word(&lower, "status")
    })
}

/// `\bword\b`.
fn has_word(text: &str, word: &str) -> bool {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    text.match_indices(word).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + word.len()..].chars().next();
        !before.is_some_and(is_word) && !after.is_some_and(is_word)
    })
}

/// `REPOSITORY`: `owner/name` GitHub can address.
fn repository(scope: &str, operation: &str) -> TrackerResult<(String, String)> {
    let valid = (|| {
        let (owner, name) = scope.split_once('/')?;
        let mut owner_chars = owner.chars();
        let owner_ok = owner_chars
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
            && owner_chars.all(|c| c.is_ascii_alphanumeric() || c == '-');
        let name_ok = !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
        (owner_ok && name_ok && !scope.ends_with("/.") && !scope.ends_with("/.."))
            .then(|| (owner.to_owned(), name.to_owned()))
    })();
    valid.ok_or_else(|| {
        invalid(
            operation,
            "A repository was named that GitHub cannot address.",
        )
    })
}

struct IssueRef {
    owner: String,
    name: String,
    number: u64,
    path: String,
}

fn issue(target: &Target, operation: &str) -> TrackerResult<IssueRef> {
    let (owner, name) = repository(&target.scope, operation)?;
    let key = target.key.as_str();
    let digits =
        !key.is_empty() && key.chars().all(|c| c.is_ascii_digit()) && !key.starts_with('0');
    let number = key
        .parse::<u64>()
        .ok()
        .filter(|n| digits && *n <= 2_147_483_647);
    let Some(number) = number else {
        return Err(not_found(operation));
    };
    Ok(IssueRef {
        path: format!("repos/{owner}/{name}/issues/{number}"),
        owner,
        name,
        number,
    })
}

async fn graphql(
    api: &Api,
    host: &str,
    operation: &str,
    query: &str,
    variables: Value,
) -> TrackerResult {
    github::graphql(
        &api.settings,
        host,
        operation,
        query,
        variables,
        api.interactive,
    )
    .await
    .map_err(|error| fail(operation, &error))
}

/// The raw GitHub error, for callers that tell some apart.
async fn graphql_raw(
    api: &Api,
    host: &str,
    operation: &str,
    query: &str,
    variables: Value,
) -> Result<Value, GitHubError> {
    github::graphql(
        &api.settings,
        host,
        operation,
        query,
        variables,
        api.interactive,
    )
    .await
}

async fn rest(
    api: &Api,
    host: &str,
    operation: &str,
    method: reqwest::Method,
    path: &str,
    body: Value,
) -> TrackerResult<github::Answer> {
    let (base, _) = github::api_urls(host);
    github::send(
        &api.settings,
        Request {
            host,
            operation,
            method,
            url: format!("{base}/{}", path.trim_start_matches('/')),
            body: Some(body),
            interactive: api.interactive,
            graphql: false,
            accept: None,
        },
    )
    .await
    .map_err(|error| fail(operation, &error))
}

struct Verified {
    issue: IssueRef,
    id: String,
    state: String,
    state_reason: Option<String>,
}

/// REST issue endpoints also accept pull requests; resolve an Issue before writing.
async fn verified_issue(api: &Api, target: &Target, operation: &str) -> TrackerResult<Verified> {
    let issue = issue(target, operation)?;
    let data = graphql(
        api,
        &target.host,
        operation,
        docs::ISSUE_NODE_ID,
        json!({"owner": issue.owner, "name": issue.name, "number": issue.number}),
    )
    .await?;
    let found = &data["repository"]["issue"];
    if found.is_null() {
        return Err(not_found(operation));
    }
    Ok(Verified {
        id: found["id"].as_str().unwrap_or_default().to_owned(),
        state: found["state"].as_str().unwrap_or_default().to_owned(),
        state_reason: found["stateReason"].as_str().map(str::to_owned),
        issue,
    })
}

// ----- JSON (gitHubIssueJson.ts) -----

fn to_actor(raw: &Value) -> Value {
    match trimmed(&raw["login"]) {
        None => Value::Null,
        Some(login) => json!({
            "login": login,
            "name": trimmed(&raw["name"]),
            "avatarUrl": trimmed(&raw["avatarUrl"]),
        }),
    }
}

fn to_actors(connection: &Value) -> Vec<Value> {
    nodes(connection)
        .into_iter()
        .map(to_actor)
        .filter(|a| !a.is_null())
        .collect()
}

fn to_labels(connection: &Value) -> Vec<Value> {
    nodes(connection)
        .into_iter()
        .filter_map(|label| {
            let name = trimmed(&label["name"])?;
            Some(json!({"name": name, "color": trimmed(&label["color"])}))
        })
        .collect()
}

fn open_state() -> Value {
    json!({"category": "open", "name": "Open"})
}

/// `ISSUE_STATES`: open, or closed for one of the reasons GitHub records.
pub fn issue_states() -> Vec<Value> {
    vec![
        open_state(),
        json!({"category": "closed", "name": "Completed", "closeReason": "completed"}),
        json!({"category": "closed", "name": "Not planned", "closeReason": "not-planned"}),
        json!({"category": "closed", "name": "Duplicate", "closeReason": "duplicate"}),
    ]
}

/// `toPlanningState`.
fn to_planning_state(status: &Value) -> Value {
    let name = status["name"].clone();
    if status["category"]["state"] != "CLOSED" {
        return json!({"category": "open", "name": name});
    }
    let mut state = json!({"category": "closed", "name": name});
    if let Some(reason) = status["category"]["stateReason"].as_str()
        && reason != "REOPENED"
    {
        state["closeReason"] = json!(reason.to_lowercase().replacen('_', "-", 1));
    }
    state
}

fn planning_statuses(connection: &Value) -> Vec<Value> {
    nodes(connection).into_iter().cloned().collect()
}

fn to_issue_state(state: &Value, reason: &Value, status: &Value) -> Value {
    if status.is_object() {
        return to_planning_state(status);
    }
    if state.as_str().map(|s| s.trim().to_uppercase()).as_deref() != Some("CLOSED") {
        return open_state();
    }
    match reason.as_str().map(|r| r.trim().to_uppercase()).as_deref() {
        Some("COMPLETED") => {
            json!({"category": "closed", "name": "Completed", "closeReason": "completed"})
        }
        Some("NOT_PLANNED") => {
            json!({"category": "closed", "name": "Not planned", "closeReason": "not-planned"})
        }
        Some("DUPLICATE") => {
            json!({"category": "closed", "name": "Duplicate", "closeReason": "duplicate"})
        }
        _ => json!({"category": "closed", "name": "Closed"}),
    }
}

fn to_summary(raw: &Value) -> Value {
    let number = raw["number"].as_i64().unwrap_or(0);
    json!({
        "key": number.to_string(),
        "displayKey": format!("#{number}"),
        "title": raw["title"],
        "url": raw["url"],
        "author": to_actor(&raw["author"]),
        "state": to_issue_state(&raw["state"], &raw["stateReason"], &raw["status"]),
        "createdAt": raw["createdAt"],
        "updatedAt": raw["updatedAt"],
        "closedAt": trimmed(&raw["closedAt"]),
        "assignees": to_actors(&raw["assignees"]),
        "labels": to_labels(&raw["labels"]),
        "commentCount": raw["comments"]["totalCount"].as_i64().unwrap_or(0).max(0),
    })
}

fn to_pull_request_state(value: &Value) -> &'static str {
    match value.as_str().map(|v| v.trim().to_uppercase()).as_deref() {
        Some("MERGED") => "merged",
        Some("CLOSED") => "closed",
        _ => "open",
    }
}

fn to_linked_pull_request(raw: &Value, closes_issue: bool) -> Option<Value> {
    if !raw.is_object() {
        return None;
    }
    Some(json!({
        "repository": raw["repository"]["nameWithOwner"],
        "number": raw["number"],
        "title": raw["title"],
        "url": raw["url"],
        "state": to_pull_request_state(&raw["state"]),
        "isDraft": raw["isDraft"].as_bool().unwrap_or(false),
        "closesIssue": closes_issue,
    }))
}

fn assignee_login(raw: &Value) -> Option<String> {
    if raw.is_object() && raw.get("login").is_some() {
        trimmed(&raw["login"])
    } else {
        None
    }
}

/// The change GitHub recorded, or `None` for a kind this page has no vocabulary for.
fn to_event_fields(raw: &Value) -> Option<Value> {
    Some(match raw["__typename"].as_str()? {
        "ClosedEvent" => json!({"kind": "closed", "detail": null}),
        "ReopenedEvent" => json!({"kind": "reopened", "detail": null}),
        "LabeledEvent" => json!({"kind": "labeled", "detail": trimmed(&raw["label"]["name"])}),
        "UnlabeledEvent" => json!({"kind": "unlabeled", "detail": trimmed(&raw["label"]["name"])}),
        "AssignedEvent" => json!({"kind": "assigned", "detail": assignee_login(&raw["assignee"])}),
        "UnassignedEvent" => {
            json!({"kind": "unassigned", "detail": assignee_login(&raw["assignee"])})
        }
        "RenamedTitleEvent" => json!({"kind": "renamed", "detail": trimmed(&raw["currentTitle"])}),
        "CrossReferencedEvent" => {
            let source = &raw["source"];
            let typename = source["__typename"].as_str();
            let source = matches!(typename, Some("PullRequest" | "Issue")).then_some(source);
            let repository = source.and_then(|s| trimmed(&s["repository"]["nameWithOwner"]));
            let url = source.and_then(|s| trimmed(&s["url"]));
            let number = source.and_then(|s| s["number"].as_i64()).unwrap_or(0);
            let (Some(source), Some(repository)) = (source, repository) else {
                return Some(json!({"kind": "referenced", "detail": null}));
            };
            if number <= 0 {
                return Some(json!({"kind": "referenced", "detail": null}));
            }
            let mut fields =
                json!({"kind": "referenced", "detail": format!("{repository}#{number}")});
            if let Some(url) = url {
                fields["reference"] = json!({
                    "repository": repository,
                    "number": number,
                    "kind": if source["__typename"] == "PullRequest" { "pull-request" } else { "issue" },
                    "url": url,
                });
            }
            fields
        }
        _ => return None,
    })
}

fn to_comments(connection: &Value, viewer: Option<&str>) -> Vec<Value> {
    nodes(connection)
        .into_iter()
        .filter_map(|comment| {
            let id = trimmed(&comment["id"])?;
            Some(json!({
                "id": id,
                "author": to_actor(&comment["author"]),
                "body": comment["body"].as_str().unwrap_or_default(),
                "createdAt": comment["createdAt"],
                "url": trimmed(&comment["url"]),
                "reactions": to_reactions(&comment["reactionGroups"], viewer),
            }))
        })
        .collect()
}

fn previous_cursor(page_info: &Value) -> Value {
    if page_info["hasPreviousPage"] == true {
        page_info["startCursor"].clone()
    } else {
        Value::Null
    }
}

fn to_viewer_permissions(viewer_permission: &Value, issue: &Value, has_statuses: bool) -> Value {
    let can_update = issue["viewerCanUpdate"] != false;
    let can_triage = matches!(
        viewer_permission
            .as_str()
            .map(|p| p.trim().to_uppercase())
            .as_deref(),
        Some("ADMIN" | "MAINTAIN" | "WRITE" | "TRIAGE")
    );
    let set_state = if issue.is_null() {
        true
    } else if has_statuses
        && issue
            .get("viewerCanSetStatus")
            .is_some_and(|v| !v.is_null())
    {
        issue["viewerCanSetStatus"] == true
    } else if issue["state"] == "CLOSED" {
        issue["viewerCanReopen"] == true
    } else {
        issue["viewerCanClose"] == true
    };
    json!({
        "setState": set_state,
        "comment": true,
        "edit": can_update,
        "labels": can_triage,
        "assignees": can_triage,
    })
}

/// `toIssueDetail`: `None` for a number that names no issue the viewer can see.
fn to_issue_detail(result: &Value, status_read: Option<&Value>) -> Option<Value> {
    let repository = &result["repository"];
    let raw = &repository["issue"];
    if !raw.is_object() {
        return None;
    }
    let mut issue = raw.clone();
    issue["status"] = status_read.map_or(Value::Null, |s| s["issue"]["status"].clone());
    match status_read.and_then(|s| s["issue"].get("viewerCanSetStatus")) {
        Some(value) => issue["viewerCanSetStatus"] = value.clone(),
        None => {
            issue
                .as_object_mut()
                .expect("object")
                .remove("viewerCanSetStatus");
        }
    }
    let viewer = trimmed(&result["viewer"]["login"]);
    let statuses = status_read.map_or_else(Vec::new, |s| planning_statuses(&s["planningStatuses"]));

    let mut links: Vec<(String, Value)> = Vec::new();
    for node in nodes(&issue["closedByPullRequestsReferences"]) {
        if let Some(link) = to_linked_pull_request(node, true) {
            let key = format!(
                "{}#{}",
                link["repository"]
                    .as_str()
                    .unwrap_or_default()
                    .to_lowercase(),
                link["number"]
            );
            match links.iter_mut().find(|(k, _)| *k == key) {
                Some(entry) => entry.1 = link,
                None => links.push((key, link)),
            }
        }
    }
    let mut events = Vec::new();
    for item in nodes(&issue["timelineItems"]) {
        if item["__typename"] == "CrossReferencedEvent"
            && item["source"]["__typename"] == "PullRequest"
            && let Some(link) = to_linked_pull_request(&item["source"], false)
        {
            let key = format!(
                "{}#{}",
                link["repository"]
                    .as_str()
                    .unwrap_or_default()
                    .to_lowercase(),
                link["number"]
            );
            if !links.iter().any(|(k, _)| *k == key) {
                links.push((key, link));
            }
        }
        let Some(fields) = to_event_fields(item) else {
            continue;
        };
        let (Some(id), Some(created_at)) = (trimmed(&item["id"]), trimmed(&item["createdAt"]))
        else {
            continue;
        };
        // `IssueEvent`'s schema order, which is how Node encodes it.
        let mut event = json!({
            "id": id,
            "kind": fields["kind"],
            "actor": to_actor(&item["actor"]),
            "createdAt": created_at,
            "detail": fields["detail"],
        });
        if let Some(reference) = fields.get("reference") {
            event["reference"] = reference.clone();
        }
        events.push(event);
    }
    let mut detail = to_summary(&issue);
    let extra = json!({
        "body": issue["body"].as_str().unwrap_or_default(),
        "viewer": viewer,
        "viewerPermissions": to_viewer_permissions(&repository["viewerPermission"], &issue, !statuses.is_empty()),
        "states": if statuses.is_empty() { issue_states() } else { statuses.iter().map(to_planning_state).collect() },
        "reactions": to_reactions(&issue["reactionGroups"], viewer.as_deref()),
        "comments": to_comments(&issue["comments"], viewer.as_deref()),
        "commentsCursor": previous_cursor(&issue["comments"]["pageInfo"]),
        "events": events,
        "linkedPullRequests": links.into_iter().map(|(_, link)| link).collect::<Vec<_>>(),
    });
    for (key, value) in extra.as_object().expect("object") {
        detail[key] = value.clone();
    }
    Some(detail)
}

fn to_issue_search(data: &Value) -> Value {
    let search = &data["search"];
    let items: Vec<Value> = nodes(search)
        .into_iter()
        .filter(|n| n["__typename"] == "Issue")
        .map(to_summary)
        .collect();
    let next = if search["pageInfo"]["hasNextPage"] == true {
        search["pageInfo"]["endCursor"].clone()
    } else {
        Value::Null
    };
    json!({"items": items, "nextCursor": next})
}

// ----- search query -----

/// Quoted, so no character in it can start a qualifier of its own.
fn quoted_term(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn search_query(scope: &str, input: &ListInput) -> String {
    let mut parts = vec!["is:issue".to_owned(), format!("repo:{}", scope.trim())];
    if input.state != "all" {
        parts.push(format!("is:{}", input.state));
    }
    if input.involvement != "all" {
        let qualifier = match input.involvement.as_str() {
            "assigned" => "assignee",
            "authored" => "author",
            _ => "mentions",
        };
        parts.push(format!(
            "{qualifier}:{}",
            input.viewer.as_deref().unwrap_or_default()
        ));
    }
    for label in &input.labels {
        parts.push(format!("label:{}", quoted_term(label)));
    }
    if let Some(assignee) = &input.assignee {
        parts.push(format!("assignee:{}", quoted_term(assignee)));
    }
    parts.push(format!("sort:{}-desc", input.sort));
    if let Some(query) = &input.query {
        parts.extend(query.split_whitespace().map(quoted_term));
    }
    parts.join(" ")
}

// ----- operations -----

pub async fn get_viewer(api: &Api, target: &Target) -> TrackerResult<String> {
    let data = graphql(
        api,
        &target.host,
        "getViewer",
        docs::ISSUE_VIEWER,
        json!({}),
    )
    .await?;
    Ok(data["viewer"]["login"]
        .as_str()
        .unwrap_or_default()
        .to_owned())
}

pub async fn list_issues(api: &Api, target: &Target, input: &ListInput) -> TrackerResult {
    repository(&target.scope, "listIssues")?;
    let mut variables = json!({
        "q": search_query(&target.scope, input),
        "rows": input.limit.clamp(1, 100),
    });
    if let Some(cursor) = &input.cursor {
        variables["cursor"] = json!(cursor);
    }
    if asks_statuses(&target.host) {
        match graphql_raw(
            api,
            &target.host,
            "listIssues",
            docs::ISSUE_SEARCH_WITH_STATUS,
            variables.clone(),
        )
        .await
        {
            Ok(data) => return Ok(to_issue_search(&data)),
            Err(error) if statuses_refused(&error) => {}
            Err(error) => return Err(fail("listIssues", &error)),
        }
    }
    let data = graphql(
        api,
        &target.host,
        "listIssues",
        docs::ISSUE_SEARCH,
        variables,
    )
    .await?;
    Ok(to_issue_search(&data))
}

pub async fn get_issue(api: &Api, target: &Target) -> TrackerResult {
    let IssueRef {
        owner,
        name,
        number,
        ..
    } = issue(target, "getIssue")?;
    let variables = json!({"owner": owner, "name": name, "number": number});
    let mut status_read: Option<Value> = None;
    let mut result: Option<Value> = None;
    if asks_statuses(&target.host) {
        match graphql_raw(
            api,
            &target.host,
            "getIssue",
            docs::ISSUE_DETAIL_WITH_STATUS,
            variables.clone(),
        )
        .await
        {
            Ok(data) => {
                status_read = Some(data["repository"].clone());
                result = Some(data);
            }
            Err(error) if statuses_refused(&error) => {}
            Err(error) => return Err(fail("getIssue", &error)),
        }
    }
    let mut result = match result {
        Some(result) => result,
        None => graphql(api, &target.host, "getIssue", docs::ISSUE_DETAIL, variables).await?,
    };
    if !result["repository"].is_object() || !result["repository"]["issue"].is_object() {
        return Err(not_found("getIssue"));
    }
    // Editing replaces labels and assignees, and a closing reference can sit past the first
    // page. Finish their pages before handing the issue to a client.
    let raw = result["repository"]["issue"].clone();
    let mut labels = raw["labels"].clone();
    let mut assignees = raw["assignees"].clone();
    let mut closing = raw["closedByPullRequestsReferences"].clone();
    let mut seen = std::collections::HashSet::new();
    let mut more_labels: Vec<Value> = Vec::new();
    let mut more_assignees: Vec<Value> = Vec::new();
    let mut all_closing: Vec<Value> = closing["nodes"].as_array().cloned().unwrap_or_default();
    let has_next = |c: &Value| c["pageInfo"]["hasNextPage"] == true;
    while has_next(&labels) || has_next(&assignees) || has_next(&closing) {
        let cursor = |c: &Value| -> Value {
            if has_next(c) {
                c["pageInfo"]["endCursor"].clone()
            } else {
                Value::Null
            }
        };
        let (labels_cursor, assignees_cursor, closing_cursor) =
            (cursor(&labels), cursor(&assignees), cursor(&closing));
        let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
        let key = format!(
            "{} {} {}",
            text(&labels_cursor),
            text(&assignees_cursor),
            text(&closing_cursor)
        );
        if (has_next(&labels) && labels_cursor.is_null())
            || (has_next(&assignees) && assignees_cursor.is_null())
            || (has_next(&closing) && closing_cursor.is_null())
            || !seen.insert(key)
        {
            return Err(invalid(
                "getIssue",
                "GitHub did not return complete issue labels, assignees or linked pull requests.",
            ));
        }
        let page = graphql(
            api,
            &target.host,
            "getIssue",
            docs::ISSUE_COLLECTIONS,
            json!({
                "owner": owner,
                "name": name,
                "number": number,
                "labelsCursor": labels_cursor,
                "assigneesCursor": assignees_cursor,
                "closingPullRequestsCursor": closing_cursor,
                "withLabels": !labels_cursor.is_null(),
                "withAssignees": !assignees_cursor.is_null(),
                "withClosingPullRequests": !closing_cursor.is_null(),
            }),
        )
        .await?;
        let next = &page["repository"]["issue"];
        if !next.is_object() {
            return Err(not_found("getIssue"));
        }
        if !labels_cursor.is_null() {
            if !next["labels"].is_object() {
                return Err(invalid(
                    "getIssue",
                    "GitHub did not return complete issue labels.",
                ));
            }
            labels = next["labels"].clone();
            more_labels.extend(
                nodes(&labels)
                    .into_iter()
                    .map(|n| json!({"name": n["name"], "color": n["color"]})),
            );
        }
        if !assignees_cursor.is_null() {
            if next.get("assignees").is_none() {
                return Err(invalid(
                    "getIssue",
                    "GitHub did not return complete issue assignees.",
                ));
            }
            assignees = next["assignees"].clone();
            more_assignees.extend(nodes(&assignees).into_iter().map(
                |n| json!({"login": n["login"], "name": n["name"], "avatarUrl": n["avatarUrl"]}),
            ));
        }
        if !closing_cursor.is_null() {
            if !next["closedByPullRequestsReferences"].is_object() {
                return Err(invalid(
                    "getIssue",
                    "GitHub did not return complete linked pull requests.",
                ));
            }
            closing = next["closedByPullRequestsReferences"].clone();
            all_closing.extend(closing["nodes"].as_array().cloned().unwrap_or_default());
        }
    }
    if raw["closedByPullRequestsReferences"].is_object() {
        result["repository"]["issue"]["closedByPullRequestsReferences"]["nodes"] =
            Value::Array(all_closing);
    }
    let Some(mut detail) = to_issue_detail(&result, status_read.as_ref()) else {
        return Err(not_found("getIssue"));
    };
    if let Some(labels) = detail["labels"].as_array_mut() {
        labels.extend(more_labels);
    }
    if let Some(assignees) = detail["assignees"].as_array_mut() {
        assignees.extend(more_assignees);
    }
    Ok(detail)
}

pub async fn get_issue_link(api: &Api, target: &Target) -> TrackerResult {
    let IssueRef {
        owner,
        name,
        number,
        ..
    } = issue(target, "getIssue")?;
    let data = graphql(
        api,
        &target.host,
        "getIssue",
        docs::ISSUE_LINK_METADATA,
        json!({"owner": owner, "name": name, "number": number}),
    )
    .await?;
    let found = &data["repository"]["issue"];
    if !found.is_object() {
        return Err(not_found("getIssue"));
    }
    Ok(json!({
        "displayKey": format!("#{}", found["number"]),
        "title": found["title"],
        "url": found["url"],
    }))
}

pub async fn get_comments(api: &Api, target: &Target, cursor: &str) -> TrackerResult {
    let IssueRef {
        owner,
        name,
        number,
        ..
    } = issue(target, "getComments")?;
    let data = graphql(
        api,
        &target.host,
        "getComments",
        docs::ISSUE_COMMENTS,
        json!({"owner": owner, "name": name, "number": number, "cursor": cursor}),
    )
    .await?;
    let comments = &data["repository"]["issue"]["comments"];
    if !data["repository"]["issue"].is_object() {
        return Err(not_found("getComments"));
    }
    Ok(json!({
        "comments": to_comments(comments, data["viewer"]["login"].as_str()),
        "nextCursor": previous_cursor(&comments["pageInfo"]),
    }))
}

pub async fn create(
    api: &Api,
    target: &Target,
    title: &str,
    body: &str,
    labels: &[String],
    assignees: &[String],
) -> TrackerResult {
    let (owner, name) = repository(&target.scope, "create")?;
    let answer = rest(
        api,
        &target.host,
        "create",
        reqwest::Method::POST,
        &format!("repos/{owner}/{name}/issues"),
        json!({"title": title, "body": body, "labels": labels, "assignees": assignees}),
    )
    .await?;
    let number = answer.body["number"].as_i64();
    let url = trimmed(&answer.body["html_url"]);
    match (number, url) {
        (Some(number), Some(url))
            if answer.body["number"].is_i64() || answer.body["number"].is_u64() =>
        {
            Ok(json!({
                "key": number.to_string(),
                "displayKey": format!("#{number}"),
                "url": url,
            }))
        }
        _ => Err(invalid(
            "create",
            "GitHub returned an unreadable create response.",
        )),
    }
}

pub async fn comment(api: &Api, target: &Target, body: &str) -> TrackerResult<()> {
    let verified = verified_issue(api, target, "comment").await?;
    rest(
        api,
        &target.host,
        "comment",
        reqwest::Method::POST,
        &format!("{}/comments", verified.issue.path),
        json!({"body": body}),
    )
    .await?;
    Ok(())
}

/// As sets: GitHub applies a name asked for twice once.
fn same_names(wanted: &[String], applied: &[String]) -> bool {
    let wanted: std::collections::HashSet<String> =
        wanted.iter().map(|n| n.trim().to_lowercase()).collect();
    let applied_set: std::collections::HashSet<&String> = applied.iter().collect();
    wanted.len() == applied_set.len() && wanted.iter().all(|n| applied.contains(n))
}

/// The labels and assignees a REST issue answer reports, lower case for comparison.
fn applied_metadata(body: &Value) -> Option<(Vec<String>, Vec<String>)> {
    let labels = body["labels"]
        .as_array()?
        .iter()
        .map(|label| match label {
            Value::String(name) => Some(name.trim().to_lowercase()),
            other => other["name"].as_str().map(|n| n.trim().to_lowercase()),
        })
        .collect::<Option<Vec<_>>>()?;
    let assignees = body["assignees"]
        .as_array()?
        .iter()
        .map(|a| a["login"].as_str().map(|l| l.trim().to_lowercase()))
        .collect::<Option<Vec<_>>>()?;
    Some((labels, assignees))
}

pub async fn update(api: &Api, target: &Target, input: &UpdateInput) -> TrackerResult<()> {
    let verified = verified_issue(api, target, "update").await?;
    let mut body = serde_json::Map::new();
    if let Some(title) = &input.title {
        body.insert("title".into(), json!(title));
    }
    if let Some(text) = &input.body {
        body.insert("body".into(), json!(text));
    }
    if let Some(labels) = &input.labels {
        body.insert("labels".into(), json!(labels));
    }
    if let Some(assignees) = &input.assignees {
        body.insert("assignees".into(), json!(assignees));
    }
    let answer = rest(
        api,
        &target.host,
        "update",
        reqwest::Method::PATCH,
        &verified.issue.path,
        Value::Object(body),
    )
    .await?;
    // Without triage access GitHub drops labels and assignees and still answers with success.
    if let Some((labels, assignees)) = applied_metadata(&answer.body)
        && (input
            .labels
            .as_ref()
            .is_some_and(|w| !same_names(w, &labels))
            || input
                .assignees
                .as_ref()
                .is_some_and(|w| !same_names(w, &assignees)))
    {
        return Err(invalid(
            "update",
            "GitHub did not apply the labels or assignees. Changing them needs triage access to the repository.",
        ));
    }
    Ok(())
}

pub async fn set_state(api: &Api, target: &Target, wanted_name: &str) -> TrackerResult<()> {
    let verified = verified_issue(api, target, "setState").await?;
    let statuses = if asks_statuses(&target.host) {
        match graphql_raw(
            api,
            &target.host,
            "setState",
            docs::ISSUE_STATUSES,
            json!({"owner": verified.issue.owner, "name": verified.issue.name, "number": verified.issue.number}),
        )
        .await
        {
            Ok(data) => planning_statuses(&data["repository"]["planningStatuses"]),
            Err(error) if statuses_refused(&error) => Vec::new(),
            Err(error) => return Err(fail("setState", &error)),
        }
    } else {
        Vec::new()
    };
    let status = statuses.iter().find(|s| s["name"] == wanted_name);
    // Closing as a duplicate through a status needs the original issue, which nothing here
    // names; closing it over REST leaves GitHub to pick the duplicate status.
    if let Some(status) = status
        && status["category"]["key"] != "duplicate"
    {
        graphql(
            api,
            &target.host,
            "setState",
            docs::SET_ISSUE_STATUS,
            json!({"issueId": verified.id, "statusId": status["id"]}),
        )
        .await?;
        return Ok(());
    }
    if status.is_none() && !statuses.is_empty() {
        return Err(invalid(
            "setState",
            &format!("This repository has no \"{wanted_name}\" issue status."),
        ));
    }
    let wanted = match status {
        None => issue_states()
            .into_iter()
            .find(|s| s["name"] == wanted_name),
        Some(status) => Some(to_planning_state(status)),
    };
    let Some(wanted) = wanted else {
        return Err(invalid(
            "setState",
            &format!("A GitHub issue has no \"{wanted_name}\" state."),
        ));
    };
    let reason = wanted["closeReason"]
        .as_str()
        .map(|r| r.replacen('-', "_", 1));
    // GitHub ignores `state_reason` unless the state changes, and would answer with success.
    if let Some(reason) = &reason
        && verified.state == "CLOSED"
        && verified
            .state_reason
            .as_deref()
            .map(str::to_lowercase)
            .as_deref()
            != Some(reason.as_str())
    {
        return Err(invalid(
            "setState",
            "GitHub cannot change why a closed issue was closed. Reopen it, then close it again.",
        ));
    }
    let mut body = json!({"state": wanted["category"]});
    if let Some(reason) = reason {
        body["state_reason"] = json!(reason);
    }
    rest(
        api,
        &target.host,
        "setState",
        reqwest::Method::PATCH,
        &verified.issue.path,
        body,
    )
    .await?;
    Ok(())
}

fn reaction_content(content: &str) -> &'static str {
    match content {
        "thumbs-up" => "THUMBS_UP",
        "thumbs-down" => "THUMBS_DOWN",
        "laugh" => "LAUGH",
        "hooray" => "HOORAY",
        "confused" => "CONFUSED",
        "heart" => "HEART",
        "rocket" => "ROCKET",
        _ => "EYES",
    }
}

pub async fn set_reaction(
    api: &Api,
    target: &Target,
    subject_id: Option<&str>,
    content: &str,
    reacted: bool,
) -> TrackerResult<()> {
    let subject = match subject_id {
        None => verified_issue(api, target, "setReaction").await?.id,
        Some(comment_id) => {
            let issue = issue(target, "setReaction")?;
            // Node ids are global: prove the comment belongs to this issue before writing.
            let data = graphql(
                api,
                &target.host,
                "setReaction",
                docs::ISSUE_COMMENT_SCOPE,
                json!({"owner": issue.owner, "name": issue.name, "number": issue.number, "commentId": comment_id}),
            )
            .await?;
            let expected = &data["repository"]["issue"]["id"];
            if expected.is_null()
                || data["node"]["__typename"] != "IssueComment"
                || data["node"]["issue"]["id"] != *expected
            {
                return Err(invalid(
                    "setReaction",
                    "The comment does not belong to the selected issue.",
                ));
            }
            comment_id.to_owned()
        }
    };
    let variables = json!({"subjectId": subject, "content": reaction_content(content)});
    let document = if reacted {
        docs::ADD_REACTION
    } else {
        docs::REMOVE_REACTION
    };
    graphql(api, &target.host, "setReaction", document, variables).await?;
    Ok(())
}

pub async fn list_templates(api: &Api, target: &Target) -> TrackerResult {
    let (owner, name) = repository(&target.scope, "listTemplates")?;
    let data = graphql(
        api,
        &target.host,
        "listTemplates",
        docs::ISSUE_TEMPLATES,
        json!({"owner": owner, "name": name}),
    )
    .await?;
    let repository = &data["repository"];
    if repository.is_null() {
        return Err(TrackerError::new(
            KIND,
            "listTemplates",
            "not-found",
            "GitHub could not find the requested issue.",
        ));
    }
    templates::read_issue_templates(repository)
}

pub async fn list_candidates(api: &Api, target: &Target) -> TrackerResult {
    let (owner, name) = repository(&target.scope, "listCandidates")?;
    let data = graphql(
        api,
        &target.host,
        "listCandidates",
        docs::ISSUE_CANDIDATES,
        json!({"owner": owner, "name": name}),
    )
    .await?;
    let repository = &data["repository"];
    if repository.is_null() {
        return Err(not_found("listCandidates"));
    }
    let labels: Vec<Value> = nodes(&repository["labels"])
        .into_iter()
        .map(|l| json!({"name": l["name"], "color": l["color"], "description": l["description"]}))
        .collect();
    let assignees: Vec<Value> = to_actors(&repository["assignableUsers"])
        .into_iter()
        .map(|mut actor| {
            actor["id"] = actor["login"].clone();
            actor
        })
        .collect();
    Ok(json!({
        "labels": labels,
        "assignees": assignees,
        "truncated": repository["labels"]["pageInfo"]["hasNextPage"] == true
            || repository["assignableUsers"]["pageInfo"]["hasNextPage"] == true,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_query_matches_node() {
        let input = ListInput {
            involvement: "assigned".into(),
            viewer: Some("octo".into()),
            state: "open".into(),
            limit: 50,
            query: Some("crash \"now\"".into()),
            labels: vec!["bug fix".into()],
            assignee: None,
            sort: "updated".into(),
            cursor: None,
            refresh: false,
        };
        assert_eq!(
            search_query("o/r", &input),
            r#"is:issue repo:o/r is:open assignee:octo label:"bug fix" sort:updated-desc "crash" "\"now\"""#
        );
        assert!(has_word("unknown field status on issue", "status"));
        assert!(!has_word("statuses", "status"));
    }
}
