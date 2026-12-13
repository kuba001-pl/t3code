//! Pull request listings (`GitHubPullRequestApi.listPullRequests` / `searchPullRequests` over
//! `pullRequestListings.graphql`, rows through `gitHubPullRequestJson.toPullRequestRows`).

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use serde_json::{Value, json};

use super::{GitHubError, graphql};

const ROW_FRAGMENT: &str = "fragment PullRequestRow on PullRequest{number title url author{__typename login avatarUrl...on User{name}}headRefName baseRefName state isDraft mergeable reviewDecision latestReviews(first:20){nodes{state isMinimized author{__typename login}}}additions@include(if:$stats)deletions@include(if:$stats)createdAt updatedAt mergedAt repository{nameWithOwner}reviewRequests(first:20){nodes{requestedReviewer{__typename...on User{login}...on Team{slug}}}}labels(first:20){nodes{name color description}}commits(last:1){nodes{commit{statusCheckRollup{state}}}}}";
const ROW_STACK_FRAGMENT: &str = "fragment PullRequestRowStack on PullRequest{stack{number size baseRefName}stackEntry{position}}";

fn search_document(stacks: bool) -> String {
    if stacks {
        format!(
            "query PullRequestSearchWithStacks($q:String!,$first:Int!,$after:String,$stats:Boolean!){{search(query:$q type:ISSUE first:$first after:$after){{pageInfo{{hasNextPage endCursor}}nodes{{__typename...PullRequestRow...PullRequestRowStack}}}}}}{ROW_FRAGMENT}{ROW_STACK_FRAGMENT}"
        )
    } else {
        format!(
            "query PullRequestSearch($q:String!,$first:Int!,$after:String,$stats:Boolean!){{search(query:$q type:ISSUE first:$first after:$after){{pageInfo{{hasNextPage endCursor}}nodes{{__typename...PullRequestRow}}}}}}{ROW_FRAGMENT}"
        )
    }
}

fn list_document() -> String {
    format!(
        "query PullRequestList($owner:String!,$name:String!,$states:[PullRequestState!],$first:Int!,$after:String,$stats:Boolean!){{repository(owner:$owner name:$name){{pullRequests(first:$first after:$after states:$states orderBy:{{field:CREATED_AT direction:DESC}}){{pageInfo{{hasNextPage endCursor}}nodes{{...PullRequestRow}}}}}}}}{ROW_FRAGMENT}"
    )
}

const STACK_MEMBERSHIP_DOCUMENT: &str = "query PullRequestStackMembership($owner:String!,$name:String!,$number:Int!){repository(owner:$owner name:$name){pullRequest(number:$number){stack{number size baseRefName}stackEntry{position}}}}";

/// Search rejects `first` > 100 with EXCESSIVE_PAGINATION.
pub const SEARCH_MAX_ROWS: u64 = 100;
const FALLBACK_MAX_ROWS: u64 = 1_000;

pub fn page_rows(rows: u64) -> u64 {
    rows.clamp(1, SEARCH_MAX_ROWS)
}

pub fn trimmed(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub fn nodes_of(connection: &Value) -> Vec<&Value> {
    connection["nodes"]
        .as_array()
        .map(|nodes| nodes.iter().filter(|n| !n.is_null()).collect())
        .unwrap_or_default()
}

/// `PullRequestListFilters`.
#[derive(Debug, Clone, Default)]
pub struct Filters {
    pub draft: Option<String>,
    pub review: Option<String>,
    pub checks: Option<String>,
    pub labels: Option<Vec<Vec<String>>>,
    pub excluded_labels: Option<Vec<String>>,
    pub author: Option<String>,
}

impl Filters {
    pub fn from_value(value: &Value) -> Option<Filters> {
        let object = value.as_object()?;
        let strings = |v: &Value| -> Vec<String> {
            v.as_array()
                .into_iter()
                .flatten()
                .filter_map(|s| s.as_str().map(str::to_owned))
                .collect()
        };
        Some(Filters {
            draft: object
                .get("draft")
                .and_then(Value::as_str)
                .map(str::to_owned),
            review: object
                .get("review")
                .and_then(Value::as_str)
                .map(str::to_owned),
            checks: object
                .get("checks")
                .and_then(Value::as_str)
                .map(str::to_owned),
            labels: object
                .get("labels")
                .and_then(Value::as_array)
                .map(|groups| groups.iter().map(strings).collect()),
            excluded_labels: object.get("excludedLabels").map(strings),
            author: object
                .get("author")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }
}

/// `resolvePullRequestAuthorFilter`: `me`/`@me` names the signed-in viewer.
pub fn resolve_author_filter(author: &str, viewer: &str) -> String {
    let trimmed = author.trim();
    let is_me = trimmed.eq_ignore_ascii_case("me") || trimmed.eq_ignore_ascii_case("@me");
    if !is_me || viewer.trim().is_empty() {
        trimmed.to_owned()
    } else {
        viewer.to_owned()
    }
}

/// A listed change request (`ProviderChangeRequest` + the search row's repository).
#[derive(Debug, Clone)]
pub struct ChangeRequest {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub author: Value,
    pub head_branch: String,
    pub base_branch: String,
    pub state: &'static str,
    pub is_draft: bool,
    pub mergeability: &'static str,
    pub review_decision: Option<&'static str>,
    pub additions: u64,
    pub deletions: u64,
    pub created_at: String,
    pub updated_at: String,
    pub review_request_logins: Vec<String>,
    pub has_team_review_request: bool,
    pub labels: Vec<Value>,
    pub checks_state: Option<&'static str>,
    pub stack: Option<Value>,
    pub repository: Option<String>,
}

impl ChangeRequest {
    fn author_login(&self) -> Option<&str> {
        self.author["login"].as_str()
    }

    /// `matchesRowFilters` / `matchesFilters` (`unknown_passes`: the service lets rows the host
    /// did not rate through).
    pub fn matches_filters(&self, filters: Option<&Filters>, viewer: &str) -> bool {
        let Some(filters) = filters else { return true };
        let labels: HashSet<String> = self
            .labels
            .iter()
            .filter_map(|l| l["name"].as_str())
            .map(|n| n.trim().to_lowercase())
            .collect();
        let holds = |label: &String| labels.contains(&label.trim().to_lowercase());
        filters
            .draft
            .as_ref()
            .is_none_or(|d| self.is_draft == (d == "only"))
            && filters.review.as_ref().is_none_or(|r| {
                if r == "none" {
                    self.review_decision.is_none()
                } else {
                    self.review_decision == Some(r.as_str())
                }
            })
            && filters
                .checks
                .as_ref()
                .is_none_or(|c| self.checks_state == Some(c.as_str()))
            && filters
                .labels
                .as_ref()
                .is_none_or(|groups| groups.iter().all(|g| g.iter().any(holds)))
            && filters
                .excluded_labels
                .as_ref()
                .is_none_or(|ex| !ex.iter().any(holds))
            && filters.author.as_ref().is_none_or(|a| {
                self.author_login().map(str::to_lowercase)
                    == Some(resolve_author_filter(a, viewer).to_lowercase())
            })
    }
}

fn to_actor(raw: &Value) -> Value {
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

/// `withAvatar` without a known avatar map: a guessed profile picture for plain logins.
pub fn with_avatar(mut actor: Value, host: &str) -> Value {
    if actor.is_null() || !actor["avatarUrl"].is_null() {
        return actor;
    }
    let login = actor["login"].as_str().unwrap_or_default().to_owned();
    if login_avatar_ok(&login) {
        actor["avatarUrl"] = json!(format!("https://{host}/{login}.png?size=80"));
    }
    actor
}

fn login_avatar_ok(login: &str) -> bool {
    let bytes = login.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 39
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
}

pub fn to_state(raw: &Value) -> &'static str {
    if trimmed(&raw["mergedAt"]).is_some() {
        return "merged";
    }
    match raw["state"]
        .as_str()
        .map(|s| s.trim().to_uppercase())
        .as_deref()
    {
        Some("MERGED") => "merged",
        Some("CLOSED") => "closed",
        _ => "open",
    }
}

pub fn to_mergeability(value: &Value) -> &'static str {
    match value.as_str().map(|s| s.trim().to_uppercase()).as_deref() {
        Some("MERGEABLE") => "mergeable",
        Some("CONFLICTING") => "conflicting",
        _ => "unknown",
    }
}

fn to_review_decision(value: &Value) -> Option<&'static str> {
    match value.as_str().map(|s| s.trim().to_uppercase()).as_deref() {
        Some("APPROVED") => Some("approved"),
        Some("CHANGES_REQUESTED") => Some("changes-requested"),
        Some("REVIEW_REQUIRED") => Some("review-required"),
        _ => None,
    }
}

/// `toReviewDecisionWithReviews`: GitHub's decision first, latest unhidden reviews otherwise.
pub fn to_review_decision_with_reviews(value: &Value, reviews: &[&Value]) -> Option<&'static str> {
    let summarized = to_review_decision(value);
    if matches!(summarized, Some("approved" | "changes-requested")) {
        return summarized;
    }
    let states: HashSet<String> = reviews
        .iter()
        .filter(|r| r["isMinimized"] != json!(true))
        .map(|r| {
            r["state"]
                .as_str()
                .map(|s| s.trim().to_uppercase())
                .unwrap_or_default()
        })
        .collect();
    if states.contains("CHANGES_REQUESTED") {
        return Some("changes-requested");
    }
    if summarized.is_none() && states.contains("APPROVED") {
        return Some("approved");
    }
    summarized
}

pub fn to_labels(raw: &[&Value]) -> Vec<Value> {
    raw.iter()
        .filter_map(|label| {
            let name = trimmed(&label["name"])?;
            Some(json!({
                "name": name,
                "color": trimmed(&label["color"]),
                "description": trimmed(&label["description"]),
            }))
        })
        .collect()
}

/// `toCheckStatus`.
pub fn check_status(raw: &Value) -> &'static str {
    if let Some(status) = raw["status"].as_str().map(|s| s.trim().to_uppercase())
        && status != "COMPLETED"
        && !status.is_empty()
    {
        return "pending";
    }
    let verdict = if raw["conclusion"].is_string() {
        &raw["conclusion"]
    } else {
        &raw["state"]
    };
    match verdict.as_str().map(|s| s.trim().to_uppercase()).as_deref() {
        Some("SUCCESS") => "success",
        Some("ACTION_REQUIRED") => "action-required",
        Some("FAILURE" | "ERROR" | "TIMED_OUT" | "STARTUP_FAILURE") => "failure",
        Some("CANCELLED") => "cancelled",
        Some("SKIPPED") => "skipped",
        Some("PENDING" | "EXPECTED") => "pending",
        _ => "neutral",
    }
}

/// `rollupCheckStatuses`.
pub fn rollup_check_statuses(statuses: &[&str]) -> Option<&'static str> {
    if statuses.is_empty() {
        return None;
    }
    if statuses
        .iter()
        .any(|s| *s == "failure" || *s == "cancelled")
    {
        return Some("failing");
    }
    if statuses
        .iter()
        .any(|s| *s == "pending" || *s == "action-required")
    {
        return Some("pending");
    }
    statuses.contains(&"success").then_some("passing")
}

fn stack_membership(raw: &Value) -> Option<Value> {
    let stack = raw.get("stack").filter(|s| s.is_object())?;
    let entry = raw.get("stackEntry").filter(|s| s.is_object())?;
    Some(json!({
        "number": stack["number"],
        "size": stack["size"],
        "base": stack["baseRefName"],
        "position": entry["position"],
    }))
}

fn is_string(v: &Value) -> bool {
    v.is_string()
}

/// `decodeRow`: the generated row schema, strict per row so one bad node is skipped alone.
fn decodes_as_row(node: &Value) -> bool {
    let nullable_obj = |v: &Value| v.is_null() || v.is_object();
    node["number"].as_i64().is_some()
        && is_string(&node["title"])
        && is_string(&node["url"])
        && (node["author"].is_null()
            || (node["author"]["login"].is_string() && node["author"]["avatarUrl"].is_string()))
        && is_string(&node["headRefName"])
        && is_string(&node["baseRefName"])
        && is_string(&node["state"])
        && node["isDraft"].is_boolean()
        && is_string(&node["mergeable"])
        && (node["reviewDecision"].is_null() || is_string(&node["reviewDecision"]))
        && nullable_obj(&node["latestReviews"])
        && node.get("additions").is_none_or(|v| v.as_i64().is_some())
        && node.get("deletions").is_none_or(|v| v.as_i64().is_some())
        && is_string(&node["createdAt"])
        && is_string(&node["updatedAt"])
        && (node["mergedAt"].is_null() || is_string(&node["mergedAt"]))
        && is_string(&node["repository"]["nameWithOwner"])
        && nullable_obj(&node["reviewRequests"])
        && nullable_obj(&node["labels"])
        && node["commits"].is_object()
}

/// `toRow`.
pub fn to_row(node: &Value) -> Option<ChangeRequest> {
    if !decodes_as_row(node) {
        return None;
    }
    let mut logins = Vec::new();
    let mut team = false;
    for request in nodes_of(&node["reviewRequests"]) {
        let reviewer = &request["requestedReviewer"];
        if reviewer.is_null() {
            continue;
        }
        if let Some(login) = trimmed(&reviewer["login"]) {
            logins.push(login);
        } else if trimmed(&reviewer["slug"]).is_some() {
            team = true;
        }
    }
    let rollups: Vec<&str> = nodes_of(&node["commits"])
        .iter()
        .filter_map(|c| trimmed(&c["commit"]["statusCheckRollup"]["state"]))
        .map(|state| check_status(&json!({ "state": state })))
        .collect();
    Some(ChangeRequest {
        number: node["number"].as_u64().unwrap_or_default(),
        title: node["title"].as_str().unwrap_or_default().to_owned(),
        url: node["url"].as_str().unwrap_or_default().to_owned(),
        author: to_actor(&node["author"]),
        head_branch: node["headRefName"].as_str().unwrap_or_default().to_owned(),
        base_branch: node["baseRefName"].as_str().unwrap_or_default().to_owned(),
        state: to_state(node),
        is_draft: node["isDraft"].as_bool().unwrap_or(false),
        mergeability: to_mergeability(&node["mergeable"]),
        review_decision: to_review_decision_with_reviews(
            &node["reviewDecision"],
            &nodes_of(&node["latestReviews"]),
        ),
        additions: node["additions"].as_u64().unwrap_or(0),
        deletions: node["deletions"].as_u64().unwrap_or(0),
        created_at: node["createdAt"].as_str().unwrap_or_default().to_owned(),
        updated_at: node["updatedAt"].as_str().unwrap_or_default().to_owned(),
        review_request_logins: logins,
        has_team_review_request: team,
        labels: to_labels(&nodes_of(&node["labels"])),
        checks_state: rollup_check_statuses(&rollups),
        stack: stack_membership(node),
        repository: trimmed(&node["repository"]["nameWithOwner"]),
    })
}

struct Page {
    items: Vec<ChangeRequest>,
    raw_count: u64,
    end_cursor: Option<String>,
}

/// `toPullRequestRows`.
fn to_rows(connection: &Value) -> Page {
    let nodes = connection["nodes"].as_array().cloned().unwrap_or_default();
    let has_next = connection["pageInfo"]["hasNextPage"] == json!(true);
    Page {
        items: nodes.iter().filter_map(to_row).collect(),
        raw_count: nodes.len() as u64,
        end_cursor: if has_next {
            trimmed(&connection["pageInfo"]["endCursor"])
        } else {
            None
        },
    }
}

struct Collected {
    items: Vec<ChangeRequest>,
    raw_count: u64,
    truncated: bool,
}

/// `collect`: pages until `rows` arrived or GitHub has no more.
async fn collect<F, Fut>(rows: u64, mut page: F) -> Result<Collected, GitHubError>
where
    F: FnMut(Option<String>, u64) -> Fut,
    Fut: Future<Output = Result<Page, GitHubError>>,
{
    let mut items = Vec::new();
    let mut raw_count = 0;
    let mut seen = HashSet::new();
    let mut after = None;
    let mut truncated = false;
    loop {
        let read = page(after.clone(), rows.saturating_sub(raw_count)).await?;
        raw_count += read.raw_count;
        items.extend(read.items);
        let Some(next) = read.end_cursor else { break };
        if seen.contains(&next) || raw_count >= rows {
            truncated = true;
            break;
        }
        seen.insert(next.clone());
        after = Some(next);
    }
    Ok(Collected {
        items,
        raw_count,
        truncated,
    })
}

fn search_repository_ok(repository: &str) -> bool {
    let mut parts = repository.split('/');
    let ok = |p: Option<&str>| {
        p.is_some_and(|p| {
            !p.is_empty()
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        })
    };
    ok(parts.next()) && ok(parts.next()) && parts.next().is_none()
}

/// `searchPhrase`: quoted so GitHub cannot read user text as qualifiers.
pub fn search_phrase(query: &str) -> String {
    format!("\"{}\"", query.replace('\\', "\\\\").replace('"', "\\\""))
}

fn qualifier_value(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "").trim())
}

fn filter_qualifiers(filters: Option<&Filters>, viewer: &str) -> Vec<String> {
    let Some(filters) = filters else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for group in filters.labels.iter().flatten() {
        if !group.is_empty() {
            out.push(format!(
                "label:{}",
                group
                    .iter()
                    .map(|l| qualifier_value(l))
                    .collect::<Vec<_>>()
                    .join(",")
            ));
        }
    }
    for label in filters.excluded_labels.iter().flatten() {
        out.push(format!("-label:{}", qualifier_value(label)));
    }
    if let Some(author) = &filters.author {
        out.push(format!(
            "author:{}",
            qualifier_value(&resolve_author_filter(author, viewer))
        ));
    }
    if let Some(draft) = &filters.draft {
        out.push(format!("draft:{}", draft == "only"));
    }
    if let Some(review) = &filters.review {
        let q = match review.as_str() {
            "approved" => "approved",
            "changes-requested" => "changes_requested",
            "review-required" => "required",
            _ => "none",
        };
        out.push(format!("review:{q}"));
    }
    if let Some(checks) = &filters.checks {
        out.push(format!(
            "status:{}",
            if checks == "passing" {
                "success"
            } else {
                "failure"
            }
        ));
    }
    out
}

/// What a listing asks for (`listChangeRequests` / `listChangeRequestsAcross` input).
#[derive(Debug, Clone)]
pub struct ListRequest {
    pub host: String,
    pub state: String,
    pub involvement: String,
    pub viewer: String,
    pub limit: u64,
    pub query: Option<String>,
    pub filters: Option<Filters>,
}

/// `searchQuery`.
fn search_query(
    request: &ListRequest,
    repositories: &[String],
    updated_before: Option<&str>,
) -> Option<String> {
    if repositories.is_empty() {
        return None;
    }
    let repositories: Vec<&str> = repositories.iter().map(|r| r.trim()).collect();
    if !repositories.iter().all(|r| search_repository_ok(r)) {
        return None;
    }
    let query = request.query.as_deref().unwrap_or("").trim();
    let mut parts: Vec<String> = vec!["is:pr".into()];
    match request.state.as_str() {
        "open" => parts.push("is:open".into()),
        "closed" => {
            parts.push("is:closed".into());
            parts.push("is:unmerged".into());
        }
        "merged" => parts.push("is:merged".into()),
        _ => {}
    }
    match request.involvement.as_str() {
        "authored" => parts.push(format!("author:{}", request.viewer)),
        "reviewing" => parts.push(format!("review-requested:{}", request.viewer)),
        _ => {}
    }
    if !query.is_empty() {
        parts.push(search_phrase(query));
    }
    if let Some(before) = updated_before {
        parts.push(format!("updated:<={before}"));
    }
    parts.extend(filter_qualifiers(request.filters.as_ref(), &request.viewer));
    parts.push("sort:updated-desc".into());
    parts.extend(repositories.iter().map(|r| format!("repo:{r}")));
    Some(parts.join(" "))
}

fn selector_error(operation: &str, host: &str) -> GitHubError {
    GitHubError::Response {
        host: host.to_owned(),
        operation: operation.to_owned(),
        status: 0,
        messages: Some(vec!["The repository could not be resolved.".into()]),
    }
}

/// `withViewerRequested`: team review requests name no login, so search rows record the viewer.
fn with_viewer_requested(mut item: ChangeRequest, request: &ListRequest) -> ChangeRequest {
    let viewer = request.viewer.to_lowercase();
    if request.involvement == "reviewing"
        && !item
            .review_request_logins
            .iter()
            .any(|l| l.to_lowercase() == viewer)
    {
        item.review_request_logins.push(request.viewer.clone());
    }
    item
}

/// One repository's slice (`listChangeRequests` result).
pub struct RepositoryPage {
    pub items: Vec<ChangeRequest>,
    pub truncated: bool,
    pub continues: bool,
}

/// A continuation's boundary (`ProviderListCursor`).
#[derive(Debug, Clone)]
pub struct Cursor {
    pub updated_before: String,
    pub delivered: u64,
    pub seen_at: Vec<u64>,
    pub resume_after: Option<String>,
}

fn matches_unsorted_listing(item: &ChangeRequest, request: &ListRequest) -> bool {
    let viewer = request.viewer.to_lowercase();
    let state = request.state == "all" || item.state == request.state;
    let involvement = match request.involvement.as_str() {
        "all" => true,
        "authored" => item.author_login().map(str::to_lowercase) == Some(viewer.clone()),
        _ => {
            item.has_team_review_request
                || item
                    .review_request_logins
                    .iter()
                    .any(|l| l.to_lowercase() == viewer)
        }
    };
    state && involvement && item.matches_filters(request.filters.as_ref(), &request.viewer)
}

fn list_states(state: &str) -> Value {
    match state {
        "open" => json!(["OPEN"]),
        "closed" => json!(["CLOSED", "MERGED"]),
        "merged" => json!(["MERGED"]),
        _ => json!(["OPEN", "CLOSED", "MERGED"]),
    }
}

fn split_repository(repository: &str) -> (String, String) {
    let parts: Vec<&str> = repository
        .trim()
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    (
        parts
            .len()
            .checked_sub(2)
            .map(|i| parts[i])
            .unwrap_or("")
            .to_owned(),
        parts.last().copied().unwrap_or("").to_owned(),
    )
}

fn part_ok(part: &str) -> bool {
    !part.is_empty()
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// `pullRequestLookup`.
pub fn lookup(repository: &str, number: u64) -> Option<(String, String, u64)> {
    let parts: Vec<&str> = repository.trim().split('/').collect();
    if parts.len() != 2 || !part_ok(parts[0]) || !part_ok(parts[1]) {
        return None;
    }
    (number > 0 && number <= 2_147_483_647)
        .then(|| (parts[0].to_owned(), parts[1].to_owned(), number))
}

/// `listPullRequests`: one repository, search first, the repository listing when search is silent.
pub async fn list_pull_requests(
    settings: &Value,
    request: &ListRequest,
    repository: &str,
    cursor: Option<&Cursor>,
) -> Result<RepositoryPage, GitHubError> {
    let host = request.host.as_str();
    let fallback_max = (request.limit + 1).max(FALLBACK_MAX_ROWS);
    let (owner, name) = split_repository(repository);
    let Some(query) = search_query(
        request,
        &[repository.to_owned()],
        cursor.map(|c| c.updated_before.as_str()),
    ) else {
        return Err(selector_error("listPullRequests", host));
    };
    let stacks = host.eq_ignore_ascii_case("github.com");
    let seen: HashSet<u64> = cursor
        .map(|c| c.seen_at.iter().copied().collect())
        .unwrap_or_default();
    let is_seen = |item: &ChangeRequest| {
        cursor.is_some_and(|c| item.updated_at == c.updated_before && seen.contains(&item.number))
    };
    let read = |continues: bool, requested: u64| {
        let query = query.clone();
        let owner = owner.clone();
        let name = name.clone();
        async move {
            let collected = collect(requested, |after, rows| {
                let query = query.clone();
                let owner = owner.clone();
                let name = name.clone();
                async move {
                    if continues {
                        let data = graphql(
                            settings,
                            host,
                            "listPullRequests",
                            &search_document(false),
                            json!({"q": query, "first": page_rows(rows), "after": after, "stats": true}),
                            false,
                        )
                        .await?;
                        Ok(to_rows(&data["search"]))
                    } else {
                        let data = graphql(
                            settings,
                            host,
                            "listPullRequests",
                            &list_document(),
                            json!({"owner": owner, "name": name, "states": list_states(&request.state),
                                "first": page_rows(rows), "after": after, "stats": true}),
                            false,
                        )
                        .await?;
                        Ok(to_rows(&data["repository"]["pullRequests"]))
                    }
                }
            })
            .await?;
            Ok::<_, GitHubError>(collected)
        }
    };
    let finish = |collected: Collected, continues: bool| -> (Vec<ChangeRequest>, u64, bool, u64) {
        let raw_len = collected.items.len() as u64;
        let items: Vec<ChangeRequest> = collected
            .items
            .into_iter()
            .filter(|item| {
                if continues {
                    !is_seen(item)
                } else {
                    matches_unsorted_listing(item, request)
                }
            })
            .collect();
        let dropped = raw_len - items.len() as u64;
        (items, collected.raw_count, collected.truncated, dropped)
    };
    let limit = request.limit;
    let searched = async {
        let requested = limit + 1 + seen.len() as u64;
        let collected = read(true, requested).await?;
        let (items, raw_count, cut_short, dropped) = finish(collected, true);
        Ok::<_, GitHubError>(RepositoryPage {
            truncated: cut_short || raw_count - dropped > limit,
            items: items.into_iter().take(limit as usize).collect(),
            continues: true,
        })
    };
    let listing = async {
        let mut requested = limit + 1;
        loop {
            let collected = read(false, requested).await?;
            let (items, raw_count, cut_short, _) = finish(collected, false);
            if (items.len() as u64) < limit && raw_count >= requested && requested < fallback_max {
                let next = (requested * 2).min(fallback_max);
                if next > requested {
                    requested = next;
                    continue;
                }
            }
            return Ok::<_, GitHubError>(RepositoryPage {
                truncated: cut_short || items.len() as u64 > limit || raw_count >= requested,
                items: items.into_iter().take(limit as usize).collect(),
                continues: false,
            });
        }
    };
    let listing_serves =
        cursor.is_none() && request.query.as_deref().is_none_or(|q| q.trim().is_empty());
    let mut page = match searched.await {
        Ok(batch) if !batch.items.is_empty() || !listing_serves => batch,
        Ok(_) => listing.await?,
        Err(GitHubError::Response { status, .. }) if listing_serves && status >= 500 => {
            listing.await?
        }
        Err(error) => return Err(error),
    };
    if stacks && !page.items.is_empty() {
        let enriched = futures_util::future::join_all(page.items.iter().map(|item| async {
            let (owner, name, number) = lookup(repository, item.number)?;
            graphql(
                settings,
                host,
                "listPullRequestStackMemberships",
                STACK_MEMBERSHIP_DOCUMENT,
                json!({"owner": owner, "name": name, "number": number}),
                false,
            )
            .await
            .ok()
            .and_then(|data| stack_membership(&data["repository"]["pullRequest"]))
        }))
        .await;
        for (item, stack) in page.items.iter_mut().zip(enriched) {
            if stack.is_some() {
                item.stack = stack;
            }
        }
    }
    let continues = page.continues;
    page.items = page
        .items
        .into_iter()
        .map(|item| {
            let mut item = if continues {
                with_viewer_requested(item, request)
            } else {
                item
            };
            item.author = with_avatar(item.author, host);
            item
        })
        .collect();
    Ok(page)
}

/// A search across repositories (`listChangeRequestsAcross` result).
pub struct SearchPage {
    pub items: Vec<ChangeRequest>,
    pub truncated: bool,
    pub unresolved: Vec<String>,
}

/// `searchPullRequests`.
async fn search_pull_requests(
    settings: &Value,
    request: &ListRequest,
    repositories: &[String],
    cursor: Option<(&str, &[(String, u64)])>,
) -> Result<(Vec<ChangeRequest>, bool), GitHubError> {
    let host = request.host.as_str();
    let Some(query) = search_query(request, repositories, cursor.map(|(before, _)| before)) else {
        return Err(selector_error("searchPullRequests", host));
    };
    let seen: HashSet<String> = cursor
        .map(|(_, seen)| {
            seen.iter()
                .map(|(r, n)| format!("{}#{n}", r.trim().to_lowercase()))
                .collect()
        })
        .unwrap_or_default();
    let stacks = host.eq_ignore_ascii_case("github.com");
    let ended_short = std::sync::atomic::AtomicBool::new(false);
    let document = search_document(stacks);
    let collected = collect(
        (request.limit + 1).min(SEARCH_MAX_ROWS) + seen.len() as u64,
        |after, rows| {
            let query = query.clone();
            let document = document.clone();
            let ended_short = &ended_short;
            async move {
                let data = graphql(
                    settings,
                    host,
                    "searchPullRequests",
                    &document,
                    json!({"q": query, "first": page_rows(rows), "after": after, "stats": false}),
                    false,
                )
                .await?;
                let mut page = to_rows(&data["search"]);
                let short = page.end_cursor.is_some() && page.raw_count < page_rows(rows);
                if short {
                    ended_short.store(true, std::sync::atomic::Ordering::Relaxed);
                    page.end_cursor = None;
                }
                page.items.retain(|item| item.repository.is_some());
                Ok(page)
            }
        },
    )
    .await?;
    let raw_len = collected.items.len() as u64;
    let before = cursor.map(|(b, _)| b);
    let items: Vec<ChangeRequest> = collected
        .items
        .into_iter()
        .filter(|item| {
            Some(item.updated_at.as_str()) != before
                || !seen.contains(&format!(
                    "{}#{}",
                    item.repository
                        .as_deref()
                        .unwrap_or("")
                        .trim()
                        .to_lowercase(),
                    item.number
                ))
        })
        .collect();
    let dropped = raw_len - items.len() as u64;
    let truncated = collected.truncated
        || ended_short.load(std::sync::atomic::Ordering::Relaxed)
        || collected.raw_count - dropped > request.limit;
    Ok((
        items.into_iter().take(request.limit as usize).collect(),
        truncated,
    ))
}

const SEARCH_COVERAGE_TTL_MS: i64 = 60 * 60 * 1000;

fn coverage() -> &'static Mutex<HashMap<String, (bool, i64)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (bool, i64)>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn coverage_key(host: &str, repository: &str) -> String {
    format!(
        "{}\n{}",
        host.trim().to_lowercase(),
        repository.trim().to_lowercase()
    )
}

/// Whether GitHub search covers a repository (renamed ones answer with silence), cached an hour.
async fn covered_by_search(settings: &Value, request: &ListRequest, repository: &str) -> bool {
    let key = coverage_key(&request.host, repository);
    let now = crate::time::now_ms();
    if let Some((covered, at)) = coverage().lock().expect("coverage").get(&key).copied()
        && now - at < SEARCH_COVERAGE_TTL_MS
    {
        return covered;
    }
    let probe = ListRequest {
        state: "all".into(),
        involvement: "all".into(),
        limit: 1,
        query: None,
        filters: None,
        ..request.clone()
    };
    match search_pull_requests(settings, &probe, &[repository.to_owned()], None).await {
        Ok((items, _)) => {
            let covered = !items.is_empty();
            coverage()
                .lock()
                .expect("coverage")
                .insert(key, (covered, crate::time::now_ms()));
            covered
        }
        // A failed check is not kept, and the repository is read on its own.
        Err(_) => false,
    }
}

/// `listChangeRequestsAcross`: one search for many repositories, plus which of them search
/// may not cover.
pub async fn list_across(
    settings: &Value,
    request: &ListRequest,
    repositories: &[String],
    cursor: Option<(&str, &[(String, u64)])>,
) -> Result<SearchPage, GitHubError> {
    let (items, truncated) = search_pull_requests(settings, request, repositories, cursor).await?;
    let now = crate::time::now_ms();
    {
        let mut cache = coverage().lock().expect("coverage");
        for item in &items {
            if let Some(repository) = &item.repository {
                cache.insert(coverage_key(&request.host, repository), (true, now));
            }
        }
    }
    let answered: HashSet<String> = items
        .iter()
        .filter_map(|i| i.repository.as_deref())
        .map(|r| r.trim().to_lowercase())
        .collect();
    let silent: Vec<String> = repositories
        .iter()
        .filter(|r| !answered.contains(&r.trim().to_lowercase()))
        .cloned()
        .collect();
    let unresolved = if cursor.is_none() && truncated {
        silent
    } else {
        let mut unresolved = Vec::new();
        for repository in silent {
            if !covered_by_search(settings, request, &repository).await {
                unresolved.push(repository);
            }
        }
        unresolved
    };
    Ok(SearchPage {
        truncated,
        items: items
            .into_iter()
            .map(|item| {
                let mut item = with_viewer_requested(item, request);
                item.author = with_avatar(item.author, &request.host);
                item
            })
            .collect(),
        unresolved,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(state: &str, involvement: &str) -> ListRequest {
        ListRequest {
            host: "github.com".into(),
            state: state.into(),
            involvement: involvement.into(),
            viewer: "me-user".into(),
            limit: 3,
            query: Some("fix \"x\"".into()),
            filters: Some(Filters {
                labels: Some(vec![vec!["bug".into(), "ui\"x".into()]]),
                review: Some("changes-requested".into()),
                author: Some("@me".into()),
                ..Filters::default()
            }),
        }
    }

    #[test]
    fn search_query_matches_node() {
        let q = search_query(
            &request("closed", "reviewing"),
            &["octocat/Hello-World".into(), "a/b".into()],
            Some("2026-01-01T00:00:00Z"),
        )
        .unwrap();
        assert_eq!(
            q,
            "is:pr is:closed is:unmerged review-requested:me-user \"fix \\\"x\\\"\" updated:<=2026-01-01T00:00:00Z label:\"bug\",\"uix\" author:\"me-user\" review:changes_requested sort:updated-desc repo:octocat/Hello-World repo:a/b"
        );
        assert!(search_query(&request("open", "all"), &["bad repo/x".into()], None).is_none());
    }

    #[test]
    fn rows_decode_like_node() {
        let node = json!({
            "__typename": "PullRequest", "number": 7, "title": "T", "url": "https://github.com/a/b/pull/7",
            "author": {"__typename": "Bot", "login": "dep", "avatarUrl": "https://x"},
            "headRefName": "h", "baseRefName": "main", "state": "OPEN", "isDraft": false,
            "mergeable": "CONFLICTING", "reviewDecision": null,
            "latestReviews": {"nodes": [{"state": "APPROVED", "isMinimized": false, "author": null}]},
            "createdAt": "2026-01-01T00:00:00Z", "updatedAt": "2026-01-02T00:00:00Z", "mergedAt": null,
            "repository": {"nameWithOwner": "a/b"},
            "reviewRequests": {"nodes": [{"requestedReviewer": {"__typename": "Team", "slug": "core"}}]},
            "labels": {"nodes": [{"name": " bug ", "color": "f00", "description": null}]},
            "commits": {"nodes": [{"commit": {"statusCheckRollup": {"state": "FAILURE"}}}]},
            "stack": {"number": 2, "size": 3, "baseRefName": "main"}, "stackEntry": {"position": 1}
        });
        let row = to_row(&node).unwrap();
        assert_eq!(row.review_decision, Some("approved"));
        assert_eq!(row.mergeability, "conflicting");
        assert!(row.has_team_review_request);
        assert_eq!(row.checks_state, Some("failing"));
        assert_eq!(row.author["isBot"], json!(true));
        assert_eq!(row.labels[0]["name"], "bug");
        assert_eq!(row.stack.unwrap()["position"], 1);
        assert!(to_row(&json!({"__typename": "Issue"})).is_none());
    }
}
