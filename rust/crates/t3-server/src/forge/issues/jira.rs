//! Jira Cloud as an issue tracker (`issue-tracker-jira/src/server/{JiraIssueTracker,JiraApi}.ts`).
//! A scope is a project key (`ENG`), an issue key its own (`ENG-123`); a status is closed when its
//! category is Done, and states are the transitions the workflow offers from where it stands.

use serde_json::{Map, Value, json};

use super::adf::{adf_to_markdown, has_unwritable_content, markdown_to_adf};
use super::tracker::{Api, ListInput, Target, TrackerError, TrackerResult, UpdateInput};
use crate::forge::issue_trackers::{decode_credential, http, jira_site_origin, secret_name};
use crate::secrets::SecretStore;

const KIND: &str = "jira";
pub const HOST: &str = "atlassian.net";
const PAGE: usize = 100;
const MAX_PAGES: usize = 5;
const COMMENTS_PAGE: u64 = 50;
const ISSUE_FIELDS: [&str; 9] = [
    "summary",
    "status",
    "project",
    "reporter",
    "assignee",
    "labels",
    "created",
    "updated",
    "resolutiondate",
];

pub fn capabilities() -> Value {
    json!({
        "create": true,
        "edit": true,
        "comment": true,
        "labels": true,
        "assignees": true,
        "reactions": false,
        "templates": false,
        "linkedPullRequests": false,
        "events": true,
        "search": true,
        "internalComments": true,
    })
}

pub struct Link {
    pub workspace: String,
    pub scope: String,
    pub key: String,
}

/// `parseJiraIssueUrl`: `https://<site>.atlassian.net/browse/<PROJECT>-<n>`.
pub fn parse_issue_url(url: &url::Url) -> Option<Link> {
    let site = url.host_str()?.to_lowercase();
    if url.scheme() != "https" || !site.ends_with(&format!(".{HOST}")) {
        return None;
    }
    let mut parts = url.path().split('/');
    parts.next();
    if parts.next()? != "browse" {
        return None;
    }
    let key = parts.next()?;
    let (scope, number) = key.split_once('-')?;
    let mut scope_chars = scope.chars();
    let scope_ok = scope_chars.next().is_some_and(|c| c.is_ascii_uppercase())
        && scope_chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    let mut number_chars = number.chars();
    let number_ok = number_chars.next().is_some_and(|c| matches!(c, '1'..='9'))
        && number_chars.all(|c| c.is_ascii_digit());
    (scope_ok && number_ok).then(|| Link {
        workspace: site,
        scope: scope.to_owned(),
        key: key.to_owned(),
    })
}

fn fail(operation: &str, reason: &'static str, detail: impl Into<String>) -> TrackerError {
    TrackerError::new(KIND, operation, reason, detail)
}

fn failed(operation: &str, detail: impl Into<String>) -> TrackerError {
    fail(operation, "failed", detail)
}

struct Site {
    origin: String,
    email: String,
    token: String,
}

fn stored_site(api: &Api, operation: &str) -> TrackerResult<Site> {
    let store = SecretStore::new(api.state.config.secrets_dir());
    let Ok(Some(bytes)) = store.get(&secret_name(KIND, api.account.as_deref())) else {
        return Err(fail(
            operation,
            "unauthenticated",
            "Jira is not connected on this server.",
        ));
    };
    let credential = decode_credential(&bytes);
    let field = |key: &str| {
        credential
            .fields
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
    };
    let Some(origin) = jira_site_origin(field("site")) else {
        return Err(fail(
            operation,
            "unauthenticated",
            "Enter the Jira site as yourteam.atlassian.net.",
        ));
    };
    let email = field("email").trim().to_owned();
    if email.is_empty() {
        return Err(fail(
            operation,
            "unauthenticated",
            "Enter the Jira account's email.",
        ));
    }
    Ok(Site {
        origin,
        email,
        token: credential.token,
    })
}

/// `encodeURIComponent`.
fn component(text: &str) -> String {
    const KEEP: &[u8] = b"-_.!~*'()";
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || KEEP.contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The refusal Jira wrote, as `refusal` reads it.
fn said(text: &str) -> Option<String> {
    let body: Value = serde_json::from_str(text).ok()?;
    let strings = |v: &Value| -> Option<Vec<String>> {
        match v {
            Value::Null => Some(Vec::new()),
            Value::Array(items) => items
                .iter()
                .map(|i| i.as_str().map(str::to_owned))
                .collect(),
            _ => None,
        }
    };
    let messages = strings(&body["errorMessages"])?;
    let errors: Vec<String> = match &body["errors"] {
        Value::Null => Vec::new(),
        Value::Object(map) => map
            .values()
            .map(|v| v.as_str().map(str::to_owned))
            .collect::<Option<_>>()?,
        _ => return None,
    };
    let message = match &body["message"] {
        Value::Null => None,
        Value::String(m) => Some(m.clone()),
        _ => return None,
    };
    messages
        .into_iter()
        .chain(errors)
        .chain(message)
        .map(|m| m.trim().to_owned())
        .find(|m| !m.is_empty())
}

/// `JiraApi.send`: `None` for a 204.
async fn send(
    api: &Api,
    operation: &str,
    method: reqwest::Method,
    path: &str,
    query: &[(&str, String)],
    body: Option<Value>,
) -> TrackerResult<Option<Value>> {
    let site = stored_site(api, operation)?;
    let mut url = url::Url::parse(&format!("{}{path}", site.origin))
        .map_err(|_| failed(operation, "Jira could not be reached."))?;
    if !query.is_empty() {
        let mut pairs = url.query_pairs_mut();
        for (key, value) in query {
            pairs.append_pair(key, value);
        }
    }
    let mut request = http()
        .request(method, url)
        .header("accept", "application/json")
        .basic_auth(&site.email, Some(&site.token));
    if let Some(body) = body {
        request = request.json(&body);
    }
    let unreachable = || failed(operation, "Jira could not be reached.");
    let response = request.send().await.map_err(|_| unreachable())?;
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let text = response.text().await.map_err(|_| unreachable())?;
    if !(200..300).contains(&status) {
        let said = said(&text);
        return Err(match status {
            429 => {
                let retry_at = retry_after
                    .map(|v| v.trim().to_owned())
                    .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
                    .and_then(|v| v.parse::<i64>().ok())
                    .map(|seconds| crate::time::now_ms() + seconds * 1000);
                fail(operation, "rate-limited", "Jira's rate limit was reached.")
                    .with_retry_at(retry_at)
            }
            401 => fail(
                operation,
                "unauthenticated",
                "Jira rejected the email or API token.",
            ),
            404 => fail(
                operation,
                "not-found",
                said.unwrap_or_else(|| "Jira has nothing at that address.".into()),
            ),
            403 => failed(
                operation,
                said.unwrap_or_else(|| "This Jira account is not allowed to do that.".into()),
            ),
            _ => failed(
                operation,
                said.unwrap_or_else(|| format!("Jira returned HTTP {status}.")),
            ),
        });
    }
    if status == 204 {
        return Ok(None);
    }
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|_| failed(operation, "Jira returned an unexpected body."))
}

async fn get(api: &Api, operation: &str, path: &str, query: &[(&str, String)]) -> TrackerResult {
    send(api, operation, reqwest::Method::GET, path, query, None)
        .await
        .map(Option::unwrap_or_default)
}

fn unexpected(operation: &str) -> TrackerError {
    failed(operation, "Jira returned an unexpected body.")
}

/// The fields `Issue` requires of every issue Jira returns.
fn check_issue(operation: &str, issue: &Value) -> TrackerResult<()> {
    let fields = &issue["fields"];
    let ok = issue["id"].is_string()
        && issue["key"].is_string()
        && fields["summary"].is_string()
        && fields["status"]["name"].is_string()
        && fields["created"].is_string()
        && fields["updated"].is_string();
    if ok {
        Ok(())
    } else {
        Err(unexpected(operation))
    }
}

/// A list read in `startAt` pages: Jira's labels, or the people a project assigns.
enum Pager<'a> {
    Labels,
    Assignable(&'a str, AssignableFilter<'a>),
}

async fn read_page(api: &Api, pager: &Pager<'_>, start_at: usize) -> TrackerResult<Vec<Value>> {
    match pager {
        Pager::Labels => {
            let page = get(
                api,
                "labels",
                "/rest/api/3/label",
                &[
                    ("startAt", start_at.to_string()),
                    ("maxResults", PAGE.to_string()),
                ],
            )
            .await?;
            page["values"]
                .as_array()
                .cloned()
                .ok_or_else(|| unexpected("labels"))
        }
        Pager::Assignable(project, filter) => {
            let mut query = vec![
                ("project", (*project).to_owned()),
                ("startAt", start_at.to_string()),
                ("maxResults", PAGE.to_string()),
            ];
            match filter {
                AssignableFilter::None => {}
                AssignableFilter::Query(q) => query.push(("query", (*q).to_owned())),
                AssignableFilter::AccountId(id) => query.push(("accountId", (*id).to_owned())),
            }
            let users = get(
                api,
                "assignable",
                "/rest/api/3/user/assignable/search",
                &query,
            )
            .await?;
            users
                .as_array()
                .cloned()
                .ok_or_else(|| unexpected("assignable"))
        }
    }
}

/// Reads pages until Jira has no more or the cap is reached. Jira drops assignable users the
/// caller may not see after paging, so only an empty page ends that list.
async fn paged(api: &Api, pager: Pager<'_>) -> TrackerResult<(Vec<Value>, bool)> {
    let filtered = matches!(pager, Pager::Assignable(..));
    let mut items = Vec::new();
    for page in 0..MAX_PAGES {
        let batch = read_page(api, &pager, page * PAGE).await?;
        let len = batch.len();
        items.extend(batch);
        if if filtered { len == 0 } else { len < PAGE } {
            return Ok((items, false));
        }
    }
    Ok((items, true))
}

async fn myself(api: &Api) -> TrackerResult {
    let me = get(api, "myself", "/rest/api/3/myself", &[]).await?;
    if me["accountId"].is_string() {
        Ok(me)
    } else {
        Err(unexpected("myself"))
    }
}

async fn read_issue(api: &Api, key: &str) -> TrackerResult {
    let mut fields: Vec<&str> = ISSUE_FIELDS.to_vec();
    fields.push("description");
    let issue = get(
        api,
        "getIssue",
        &format!("/rest/api/3/issue/{}", component(key)),
        &[
            ("fields", fields.join(",")),
            ("expand", "transitions,changelog".into()),
        ],
    )
    .await?;
    check_issue("getIssue", &issue)?;
    Ok(issue)
}

async fn comments_page(api: &Api, key: &str, start_at: u64) -> TrackerResult<(Vec<Value>, f64)> {
    let page = get(
        api,
        "getComments",
        &format!("/rest/api/3/issue/{}/comment", component(key)),
        &[
            ("startAt", start_at.to_string()),
            ("maxResults", COMMENTS_PAGE.to_string()),
            ("orderBy", "-created".into()),
        ],
    )
    .await?;
    let (Some(comments), Some(total)) = (page["comments"].as_array(), page["total"].as_f64())
    else {
        return Err(unexpected("getComments"));
    };
    Ok((comments.clone(), total))
}

async fn find_users(api: &Api, query: &str) -> TrackerResult<Vec<Value>> {
    let users = get(
        api,
        "findUsers",
        "/rest/api/3/user/search",
        &[("query", query.to_owned()), ("maxResults", "20".into())],
    )
    .await?;
    users
        .as_array()
        .cloned()
        .ok_or_else(|| unexpected("findUsers"))
}

enum AssignableFilter<'a> {
    None,
    Query(&'a str),
    AccountId(&'a str),
}

async fn assignable(
    api: &Api,
    project: &str,
    filter: AssignableFilter<'_>,
) -> TrackerResult<(Vec<Value>, bool)> {
    paged(api, Pager::Assignable(project, filter)).await
}

async fn labels(api: &Api) -> TrackerResult<(Vec<Value>, bool)> {
    paged(api, Pager::Labels).await
}

// ----- mapping -----

/// Jira writes `+0000` where ISO 8601 has `+00:00`.
fn iso(value: &Value) -> Value {
    let Some(text) = value.as_str() else {
        return value.clone();
    };
    let bytes = text.as_bytes();
    let n = bytes.len();
    let spelled = if n >= 5
        && matches!(bytes[n - 5], b'+' | b'-')
        && bytes[n - 4..].iter().all(u8::is_ascii_digit)
    {
        format!("{}:{}", &text[..n - 2], &text[n - 2..])
    } else {
        text.to_owned()
    };
    match crate::time::parse_iso(&spelled) {
        Some(ms) => json!(crate::time::format_iso(ms)),
        None => json!(text),
    }
}

fn is_closed(status: &Value) -> bool {
    status["statusCategory"]["key"] == "done"
}

fn to_state(status: &Value) -> Value {
    json!({"category": if is_closed(status) { "closed" } else { "open" }, "name": status["name"]})
}

fn to_actor(user: &Value) -> Value {
    let mut actor = Map::new();
    if user["accountType"] == "app" {
        actor.insert("isBot".into(), json!(true));
    }
    let login = user["displayName"]
        .as_str()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map_or_else(|| user["accountId"].clone(), |n| json!(n));
    actor.insert("login".into(), login);
    actor.insert(
        "name".into(),
        if user["displayName"].is_string() {
            user["displayName"].clone()
        } else {
            Value::Null
        },
    );
    let avatar = &user["avatarUrls"]["48x48"];
    actor.insert(
        "avatarUrl".into(),
        if avatar.is_string() {
            avatar.clone()
        } else {
            Value::Null
        },
    );
    Value::Object(actor)
}

fn actor_of(user: &Value) -> Value {
    if user.is_object() {
        to_actor(user)
    } else {
        Value::Null
    }
}

fn to_summary(issue: &Value, origin: &str, comment_count: f64) -> Value {
    let fields = &issue["fields"];
    let key = issue["key"].as_str().unwrap_or_default();
    let closed_at = if is_closed(&fields["status"]) && fields["resolutiondate"].is_string() {
        iso(&fields["resolutiondate"])
    } else {
        Value::Null
    };
    json!({
        "key": key,
        "displayKey": key,
        "title": fields["summary"],
        "url": format!("{origin}/browse/{key}"),
        "author": actor_of(&fields["reporter"]),
        "state": to_state(&fields["status"]),
        "createdAt": iso(&fields["created"]),
        "updatedAt": iso(&fields["updated"]),
        "closedAt": closed_at,
        "assignees": if fields["assignee"].is_object() { vec![to_actor(&fields["assignee"])] } else { Vec::new() },
        "labels": fields["labels"].as_array().into_iter().flatten().map(|name| json!({"name": name, "color": null})).collect::<Vec<_>>(),
        "commentCount": if comment_count.fract() == 0.0 { json!(comment_count as i64) } else { json!(comment_count) },
    })
}

/// Where the issue stands and everywhere its workflow lets this account move it, in board order.
fn to_states(issue: &Value) -> Vec<Value> {
    let transitions = issue["transitions"].as_array().cloned().unwrap_or_default();
    if transitions.is_empty() {
        return Vec::new();
    }
    let mut by_name: Vec<(String, Value)> = Vec::new();
    let all = std::iter::once(issue["fields"]["status"].clone())
        .chain(transitions.iter().map(|t| t["to"].clone()));
    for status in all {
        let name = status["name"].as_str().unwrap_or_default().to_owned();
        match by_name.iter_mut().find(|(n, _)| *n == name) {
            Some(entry) => entry.1 = status,
            None => by_name.push((name, status)),
        }
    }
    let rank = |status: &Value| match status["statusCategory"]["key"].as_str() {
        Some("new") => 0,
        Some("done") => 2,
        _ => 1,
    };
    let mut statuses: Vec<Value> = by_name.into_iter().map(|(_, s)| s).collect();
    statuses.sort_by_key(|s| rank(s));
    statuses.iter().map(to_state).collect()
}

fn to_comment(comment: &Value, issue_url: &str) -> Value {
    let mut out = json!({
        "id": comment["id"],
        "author": actor_of(&comment["author"]),
        "body": adf_to_markdown(&comment["body"]),
        "createdAt": iso(&comment["created"]),
        "url": format!("{issue_url}?focusedCommentId={}", comment["id"].as_str().unwrap_or_default()),
    });
    if comment["jsdPublic"] == false {
        out["internal"] = json!(true);
    }
    out
}

fn words(value: &Value) -> Vec<String> {
    value
        .as_str()
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

/// Jira records a resolution beside the status change that closes or reopens an issue.
fn to_events(histories: &Value) -> Vec<Value> {
    let mut events = Vec::new();
    for entry in histories.as_array().into_iter().flatten() {
        let id = entry["id"].as_str().unwrap_or_default();
        let mut add = |kind: &str, detail: &Value, suffix: String| {
            let detail = detail
                .as_str()
                .map(str::trim)
                .filter(|d| !d.is_empty())
                .map_or(Value::Null, |d| json!(d));
            events.push(json!({
                "id": format!("{id}:{suffix}"),
                "kind": kind,
                "actor": actor_of(&entry["author"]),
                "createdAt": iso(&entry["created"]),
                "detail": detail,
            }));
        };
        let items = entry["items"].as_array().cloned().unwrap_or_default();
        let resolution = items.iter().find(|item| item["field"] == "resolution");
        for (index, item) in items.iter().enumerate() {
            let from = &item["fromString"];
            let to = &item["toString"];
            match item["field"].as_str() {
                Some("status") => {
                    let kind = match resolution {
                        None => "state-changed",
                        Some(r) if r["toString"].is_string() => "closed",
                        Some(_) => "reopened",
                    };
                    add(kind, to, format!("status{index}"));
                }
                Some("labels") => {
                    let before = words(from);
                    let after = words(to);
                    let mut seen = std::collections::HashSet::new();
                    for label in &after {
                        if seen.insert(label.clone()) && !before.contains(label) {
                            add("labeled", &json!(label), format!("label+{label}"));
                        }
                    }
                    let mut seen = std::collections::HashSet::new();
                    for label in &before {
                        if seen.insert(label.clone()) && !after.contains(label) {
                            add("unlabeled", &json!(label), format!("label-{label}"));
                        }
                    }
                }
                Some("assignee") => {
                    if from.is_string() {
                        add("unassigned", from, format!("unassigned{index}"));
                    }
                    if to.is_string() {
                        add("assigned", to, format!("assigned{index}"));
                    }
                }
                Some("summary") => {
                    if to.is_string() {
                        add("renamed", to, format!("summary{index}"));
                    }
                }
                _ => {}
            }
        }
    }
    events
}

/// A JQL string literal.
fn quoted(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn same_text(a: &Value, b: &str) -> bool {
    a.as_str()
        .is_some_and(|a| a.trim().to_lowercase() == b.trim().to_lowercase())
}

fn matches_user(user: &Value, named: &str) -> bool {
    user["accountId"].as_str() == Some(named)
        || same_text(&user["displayName"], named)
        || same_text(&user["emailAddress"], named)
}

fn project_key(scope: &str) -> String {
    scope.trim().to_uppercase()
}

fn not_found(operation: &str) -> TrackerError {
    fail(
        operation,
        "not-found",
        "Jira has no issue by that key, or this account cannot see it.",
    )
}

fn is_issue_key(key: &str) -> bool {
    let Some((project, number)) = key.split_once('-') else {
        return false;
    };
    let mut project_chars = project.chars();
    let mut number_chars = number.chars();
    project_chars.next().is_some_and(|c| c.is_ascii_uppercase())
        && project_chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && number_chars.next().is_some_and(|c| matches!(c, '1'..='9'))
        && number_chars.all(|c| c.is_ascii_digit())
}

fn require_key(operation: &str, key: &str) -> TrackerResult<String> {
    let key = key.trim().to_uppercase();
    if is_issue_key(&key) {
        Ok(key)
    } else {
        Err(not_found(operation))
    }
}

fn require_project_key(operation: &str, target: &Target) -> TrackerResult<String> {
    let key = require_key(operation, &target.key)?;
    let project = project_key(&target.scope);
    if !key.starts_with(&format!("{project}-")) {
        return Err(failed(
            operation,
            format!("{key} does not belong to Jira project {project}."),
        ));
    }
    Ok(key)
}

async fn account_id(
    api: &Api,
    operation: &str,
    scope: &str,
    assignees: &[String],
) -> TrackerResult<Option<String>> {
    let Some(first) = assignees.first() else {
        return Ok(None);
    };
    if assignees.len() > 1 {
        return Err(failed(operation, "A Jira issue has one assignee at most."));
    }
    let project = project_key(scope);
    let (users, _) = assignable(api, &project, AssignableFilter::None).await?;
    let mut found = users.into_iter().find(|u| matches_user(u, first));
    if found.is_none() {
        let by_name = find_users(api, first)
            .await?
            .into_iter()
            .find(|u| matches_user(u, first));
        found = if by_name.is_some() || first.chars().any(|c| c.is_whitespace() || c == '@') {
            by_name
        } else {
            assignable(api, &project, AssignableFilter::AccountId(first))
                .await?
                .0
                .into_iter()
                .find(|u| u["accountId"].as_str() == Some(first.as_str()))
        };
    }
    match found {
        Some(user) => Ok(user["accountId"].as_str().map(str::to_owned)),
        None => Err(failed(
            operation,
            format!("\"{first}\" cannot be assigned issues in this Jira project."),
        )),
    }
}

fn label_names(operation: &str, labels: &[String]) -> TrackerResult<Vec<String>> {
    labels
        .iter()
        .map(|label| {
            if label.trim().chars().any(char::is_whitespace) {
                Err(failed(
                    operation,
                    format!("A Jira label has no spaces: \"{label}\"."),
                ))
            } else {
                Ok(label.trim().to_owned())
            }
        })
        .collect()
}

// ----- tracker -----

pub async fn get_viewer(api: &Api) -> TrackerResult<String> {
    let me = myself(api).await?;
    Ok(to_actor(&me)["login"]
        .as_str()
        .unwrap_or_default()
        .to_owned())
}

/// `ENG-12`, `#12` or `12`: the issue number, case-insensitively for the project prefix.
fn reference_number(query: &str, project: &str) -> Option<String> {
    let query = query.trim();
    let lower = query.to_lowercase();
    let prefix = format!("{}-", project.to_lowercase());
    let digits = if let Some(rest) = lower.strip_prefix(&prefix) {
        &query[query.len() - rest.len()..]
    } else if let Some(rest) = query.strip_prefix('#') {
        rest
    } else {
        query
    };
    let mut chars = digits.chars();
    (chars.next().is_some_and(|c| matches!(c, '1'..='9')) && chars.all(|c| c.is_ascii_digit()))
        .then(|| digits.to_owned())
}

async fn search(api: &Api, body: Value) -> TrackerResult {
    send(
        api,
        "search",
        reqwest::Method::POST,
        "/rest/api/3/search/jql",
        &[],
        Some(body),
    )
    .await
    .map(Option::unwrap_or_default)
}

pub async fn list_issues(api: &Api, target: &Target, input: &ListInput) -> TrackerResult {
    let project = project_key(&target.scope);
    let origin = stored_site(api, "origin")?.origin;
    let assignee = match &input.assignee {
        None => None,
        Some(named) => Some(
            find_users(api, named)
                .await?
                .into_iter()
                .find(|u| same_text(&u["displayName"], named))
                .and_then(|u| u["accountId"].as_str().map(str::to_owned))
                .unwrap_or_else(|| named.clone()),
        ),
    };
    let reference = input
        .query
        .as_deref()
        .and_then(|q| reference_number(q, &project));
    let jql = |with_reference: bool| {
        let mut clauses = vec![format!("project = {}", quoted(&project))];
        if input.state != "all" {
            clauses.push(format!(
                "statusCategory {} Done",
                if input.state == "closed" { "=" } else { "!=" }
            ));
        }
        match input.involvement.as_str() {
            "assigned" => clauses.push("assignee = currentUser()".into()),
            "authored" => clauses.push("reporter = currentUser()".into()),
            "mentioned" => clauses.push("watcher = currentUser()".into()),
            _ => {}
        }
        if let Some(assignee) = &assignee {
            clauses.push(format!("assignee = {}", quoted(assignee)));
        }
        for label in &input.labels {
            clauses.push(format!("labels = {}", quoted(label)));
        }
        if let Some(query) = &input.query {
            clauses.push(match (&reference, with_reference) {
                (Some(number), true) => format!(
                    "(text ~ {} OR key = {})",
                    quoted(query),
                    quoted(&format!("{project}-{number}"))
                ),
                _ => format!("text ~ {}", quoted(query)),
            });
        }
        format!(
            "{} ORDER BY {} DESC",
            clauses.join(" AND "),
            if input.sort == "created" {
                "created"
            } else {
                "updated"
            }
        )
    };
    let body = |with_reference: bool| {
        let mut body =
            json!({"jql": jql(with_reference), "maxResults": input.limit, "fields": ISSUE_FIELDS});
        if let Some(cursor) = &input.cursor {
            body["nextPageToken"] = json!(cursor);
        }
        body
    };
    let (first, plain) = (body(true), body(false));
    let page = match search(api, first).await {
        Err(error) if reference.is_some() && error.reason == "failed" => search(api, plain).await?,
        other => other?,
    };
    let Some(issues) = page["issues"].as_array() else {
        return Err(unexpected("search"));
    };
    for issue in issues {
        check_issue("search", issue)?;
    }
    Ok(json!({
        "items": issues.iter().map(|i| to_summary(i, &origin, 0.0)).collect::<Vec<_>>(),
        "nextCursor": if page["nextPageToken"].is_string() { page["nextPageToken"].clone() } else { Value::Null },
    }))
}

pub async fn get_issue(api: &Api, target: &Target) -> TrackerResult {
    let key = require_key("getIssue", &target.key)?;
    let origin = stored_site(api, "origin")?.origin;
    let permissions = async {
        let names = [
            "TRANSITION_ISSUES",
            "ADD_COMMENTS",
            "EDIT_ISSUES",
            "ASSIGN_ISSUES",
        ];
        let answer = get(
            api,
            "permissions",
            "/rest/api/3/mypermissions",
            &[("issueKey", key.clone()), ("permissions", names.join(","))],
        )
        .await
        .ok()?;
        answer["permissions"].as_object()?;
        Some(
            names
                .iter()
                .map(|n| (*n, answer["permissions"][*n]["havePermission"] == true))
                .collect::<Vec<_>>(),
        )
    };
    // Like Node's `Effect.all`, a failed issue or comment read stops the others.
    let (issue, (comments, total), allowed, me) = tokio::try_join!(
        read_issue(api, &key),
        comments_page(api, &key, 0),
        async { Ok(permissions.await) },
        async { Ok(myself(api).await.ok()) }
    )?;
    let summary = to_summary(&issue, &origin, total);
    let url = summary["url"].as_str().unwrap_or_default().to_owned();
    let has = |name: &str| {
        allowed
            .as_ref()
            .is_none_or(|a| a.iter().any(|(n, granted)| *n == name && *granted))
    };
    let mut detail = summary;
    let extra = json!({
        "body": adf_to_markdown(&issue["fields"]["description"]),
        "viewer": me.map(|m| to_actor(&m)["login"].clone()),
        "viewerPermissions": {
            "setState": has("TRANSITION_ISSUES"),
            "comment": has("ADD_COMMENTS"),
            "edit": has("EDIT_ISSUES"),
            "labels": has("EDIT_ISSUES"),
            "assignees": has("ASSIGN_ISSUES"),
        },
        "states": to_states(&issue),
        "comments": comments.iter().map(|c| to_comment(c, &url)).collect::<Vec<_>>(),
    });
    for (k, v) in extra.as_object().expect("object") {
        detail[k] = v.clone();
    }
    if issue["fields"]["project"]["projectTypeKey"] == "service_desk" {
        detail["commentAudiences"] = json!(true);
    }
    detail["commentsCursor"] = if total > comments.len() as f64 {
        json!(comments.len().to_string())
    } else {
        Value::Null
    };
    detail["events"] = Value::Array(to_events(&issue["changelog"]["histories"]));
    detail["linkedPullRequests"] = json!([]);
    Ok(detail)
}

pub async fn get_comments(api: &Api, target: &Target, cursor: &str) -> TrackerResult {
    let key = require_key("getComments", &target.key)?;
    let start_at = if !cursor.is_empty() && cursor.bytes().all(|b| b.is_ascii_digit()) {
        cursor.parse().unwrap_or(0)
    } else {
        0
    };
    let origin = stored_site(api, "origin")?.origin;
    let (comments, total) = comments_page(api, &key, start_at).await?;
    let read = start_at + comments.len() as u64;
    let url = format!("{origin}/browse/{key}");
    Ok(json!({
        "comments": comments.iter().map(|c| to_comment(c, &url)).collect::<Vec<_>>(),
        "nextCursor": if !comments.is_empty() && (read as f64) < total { json!(read.to_string()) } else { Value::Null },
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
    let project = project_key(&target.scope);
    let origin = stored_site(api, "origin")?.origin;
    let types = get(
        api,
        "issueTypes",
        &format!(
            "/rest/api/3/issue/createmeta/{}/issuetypes",
            component(&project)
        ),
        &[("maxResults", PAGE.to_string())],
    )
    .await?;
    let Some(types) = types["issueTypes"].as_array().cloned() else {
        return Err(unexpected("issueTypes"));
    };
    let labels = label_names("create", labels)?;
    let assignee = account_id(api, "create", &target.scope, assignees).await?;
    let wanted = types
        .iter()
        .find(|t| t["name"] == "Task")
        .or_else(|| types.iter().find(|t| t["subtask"] != true));
    let Some(wanted) = wanted else {
        return Err(failed(
            "create",
            format!("Jira project {project} has no issue type this account can create."),
        ));
    };
    let mut fields = json!({
        "project": {"key": project},
        "issuetype": {"id": wanted["id"]},
        "summary": title,
    });
    if !body.trim().is_empty() {
        fields["description"] = markdown_to_adf(body);
    }
    if !labels.is_empty() {
        fields["labels"] = json!(labels);
    }
    if let Some(assignee) = assignee {
        fields["assignee"] = json!({"accountId": assignee});
    }
    let created = send(
        api,
        "createIssue",
        reqwest::Method::POST,
        "/rest/api/3/issue",
        &[],
        Some(json!({"fields": fields})),
    )
    .await?
    .unwrap_or_default();
    let Some(key) = created["key"].as_str() else {
        return Err(unexpected("createIssue"));
    };
    Ok(json!({"key": key, "displayKey": key, "url": format!("{origin}/browse/{key}")}))
}

pub async fn comment(
    api: &Api,
    target: &Target,
    body: &str,
    audience: Option<&str>,
) -> TrackerResult<()> {
    let key = require_project_key("comment", target)?;
    let document = markdown_to_adf(body);
    let issue = get(
        api,
        "addComment",
        &format!("/rest/api/3/issue/{}", component(&key)),
        &[("fields", "project".into())],
    )
    .await?;
    if !issue["fields"].is_object() {
        return Err(unexpected("addComment"));
    }
    let service_desk = issue["fields"]["project"]["projectTypeKey"] == "service_desk";
    if !service_desk && audience == Some("internal") {
        return Err(failed(
            "addComment",
            format!("{key} is not in a Service Management project, so it has no internal notes."),
        ));
    }
    let body = if service_desk {
        json!({
            "body": document,
            "properties": [{"key": "sd.public.comment", "value": {"internal": audience != Some("public")}}],
        })
    } else {
        json!({"body": document})
    };
    send(
        api,
        "addComment",
        reqwest::Method::POST,
        &format!("/rest/api/3/issue/{}/comment", component(&key)),
        &[],
        Some(body),
    )
    .await?;
    Ok(())
}

pub async fn update(api: &Api, target: &Target, input: &UpdateInput) -> TrackerResult<()> {
    let key = require_project_key("update", target)?;
    if input.body.is_some() {
        let current = read_issue(api, &key).await?;
        if has_unwritable_content(&current["fields"]["description"]) {
            return Err(failed(
                "update",
                "This description holds formatting Markdown cannot keep, such as attachments, mentions, panels or colored text. Edit it in Jira.",
            ));
        }
    }
    let mut fields = Map::new();
    if let Some(title) = &input.title {
        fields.insert("summary".into(), json!(title));
    }
    if let Some(body) = &input.body {
        fields.insert("description".into(), markdown_to_adf(body));
    }
    if let Some(labels) = &input.labels {
        fields.insert("labels".into(), json!(label_names("update", labels)?));
    }
    if let Some(assignees) = &input.assignees {
        let id = account_id(api, "update", &target.scope, assignees).await?;
        fields.insert(
            "assignee".into(),
            id.map_or(Value::Null, |id| json!({"accountId": id})),
        );
    }
    send(
        api,
        "updateIssue",
        reqwest::Method::PUT,
        &format!("/rest/api/3/issue/{}", component(&key)),
        &[],
        Some(json!({"fields": fields})),
    )
    .await?;
    Ok(())
}

pub async fn set_state(api: &Api, target: &Target, state: &str) -> TrackerResult<()> {
    let key = require_project_key("setState", target)?;
    let issue = read_issue(api, &key).await?;
    let current = issue["fields"]["status"]["name"]
        .as_str()
        .unwrap_or_default();
    if current == state {
        return Ok(());
    }
    let transitions = issue["transitions"].as_array().cloned().unwrap_or_default();
    let named = transitions.iter().find(|t| t["name"] == state);
    let reaching: Vec<&Value> = transitions
        .iter()
        .filter(|t| t["to"]["name"] == state)
        .collect();
    if named.is_none() && reaching.len() > 1 {
        let moves = reaching
            .iter()
            .map(|t| format!("\"{}\"", t["name"].as_str().unwrap_or_default()))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(failed(
            "setState",
            format!("Several moves reach \"{state}\": {moves}. Name the move to make."),
        ));
    }
    let Some(wanted) = named.or(reaching.first().copied()) else {
        return Err(failed(
            "setState",
            format!("This issue's workflow has no move to \"{state}\" from \"{current}\"."),
        ));
    };
    send(
        api,
        "transition",
        reqwest::Method::POST,
        &format!("/rest/api/3/issue/{}/transitions", component(&key)),
        &[],
        Some(json!({"transition": {"id": wanted["id"]}})),
    )
    .await?;
    Ok(())
}

pub async fn list_candidates(api: &Api, target: &Target, query: Option<&str>) -> TrackerResult {
    let project = project_key(&target.scope);
    let filter = match query {
        None => AssignableFilter::None,
        Some(q) => AssignableFilter::Query(q),
    };
    let label_read = async {
        match query {
            None => labels(api).await,
            Some(_) => Ok((Vec::new(), false)),
        }
    };
    // Like Node's `Effect.all`, the first failure stops the other read.
    let ((names, labels_truncated), (users, people_truncated)) =
        tokio::try_join!(label_read, assignable(api, &project, filter))?;
    Ok(json!({
        "labels": names.iter().filter_map(Value::as_str).filter(|n| !n.trim().is_empty())
            .map(|name| json!({"name": name, "color": null, "description": null})).collect::<Vec<_>>(),
        "assignees": users.iter().map(|user| {
            let mut actor = to_actor(user);
            actor["id"] = user["accountId"].clone();
            actor
        }).collect::<Vec<_>>(),
        "assigneeSearch": true,
        "truncated": labels_truncated || people_truncated,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_keys_dates_and_links_like_node() {
        assert_eq!(
            iso(&json!("2024-01-15T10:30:00.000+0000")),
            json!("2024-01-15T10:30:00.000Z")
        );
        assert_eq!(iso(&json!("garbage")), json!("garbage"));
        assert_eq!(reference_number("eng-12", "ENG").as_deref(), Some("12"));
        assert_eq!(reference_number("#7", "ENG").as_deref(), Some("7"));
        assert_eq!(reference_number("OPS-7", "ENG"), None);
        assert!(require_key("getIssue", " eng-1 ").is_ok());
        let url = url::Url::parse("https://acme.atlassian.net/browse/ENG-4").unwrap();
        assert_eq!(
            parse_issue_url(&url).map(|l| l.workspace),
            Some("acme.atlassian.net".into())
        );
        assert_eq!(component("ENG-1 x"), "ENG-1%20x");
    }
}
