//! Linear as an issue tracker (`issue-tracker-linear/src/server/{LinearIssueTracker,LinearApi}.ts`).
//! A scope is a team key (`ENG`) and an issue key its identifier (`ENG-123`).

use serde_json::{Map, Value, json};

use super::linear_docs as docs;
use super::tracker::{Api, ListInput, Target, TrackerError, TrackerResult, UpdateInput};
use crate::forge::issue_trackers::{decode_credential, http, secret_name};
use crate::secrets::SecretStore;

const KIND: &str = "linear";
pub const HOST: &str = "linear.app";
const DEFAULT_API_URL: &str = "https://api.linear.app/graphql";
const COMMENTS_PAGE: u64 = 50;
const CLOSED_STATE_TYPES: [&str; 3] = ["completed", "canceled", "duplicate"];
const STATE_TYPE_ORDER: [&str; 7] = [
    "triage",
    "backlog",
    "unstarted",
    "started",
    "completed",
    "canceled",
    "duplicate",
];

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

/// A Linear issue link: `https://linear.app/<workspace>/issue/<TEAM>-<n>[/<slug>]`.
pub struct Link {
    pub workspace: String,
    pub scope: String,
    pub key: String,
}

/// `parseLinearIssueUrl`.
pub fn parse_issue_url(url: &url::Url) -> Option<Link> {
    if url.scheme() != "https" || url.host_str()?.to_lowercase() != HOST || url.port().is_some() {
        return None;
    }
    let mut parts = url.path().split('/');
    parts.next();
    let workspace = parts.next().filter(|w| !w.is_empty())?;
    if parts.next()? != "issue" {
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
        workspace: workspace.to_owned(),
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

fn not_found(operation: &str) -> TrackerError {
    fail(
        operation,
        "not-found",
        "Linear has no issue by that identifier, or this account cannot see it.",
    )
}

/// Linear's reset headers are UTC epoch milliseconds.
fn reset_at(headers: &reqwest::header::HeaderMap, now: i64) -> Option<i64> {
    let value = headers
        .get("x-ratelimit-requests-reset")
        .or_else(|| headers.get("x-ratelimit-complexity-reset"))?
        .to_str()
        .ok()?
        .trim();
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let at: i64 = value.parse().ok()?;
    (at <= 9_007_199_254_740_991 && at > now).then_some(at)
}

fn stored_token(api: &Api, operation: &str) -> TrackerResult<String> {
    let store = SecretStore::new(api.state.config.secrets_dir());
    match store.get(&secret_name(KIND, api.account.as_deref())) {
        Ok(Some(bytes)) => Ok(decode_credential(&bytes).token),
        _ => Err(fail(
            operation,
            "unauthenticated",
            "Linear is not connected on this server.",
        )),
    }
}

fn operation_name(document: &str) -> &str {
    let after = document
        .split_once(' ')
        .map(|(_, rest)| rest)
        .unwrap_or_default();
    let end = after
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(after.len());
    &after[..end]
}

/// `LinearApi.call`: one operation with the stored API key, failures as Linear says them.
async fn call(api: &Api, operation: &str, document: &str, variables: Value) -> TrackerResult {
    let token = stored_token(api, operation)?;
    let url = std::env::var("T3CODE_LINEAR_API_URL").unwrap_or_else(|_| DEFAULT_API_URL.to_owned());
    let response = http()
        .post(url)
        .header("authorization", token)
        .header(
            "accept",
            "application/graphql-response+json, application/json",
        )
        .json(&json!({
            "query": document,
            "operationName": operation_name(document),
            "variables": variables,
        }))
        .send()
        .await
        .map_err(|_| failed(operation, "Linear could not be reached."))?;
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let content_type = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_lowercase();
    let text = response.text().await.unwrap_or_default();
    let parsed: Option<Value> = serde_json::from_str(&text).ok();
    let ok = (200..300).contains(&status);
    let graphql_body = parsed.as_ref().filter(|body| {
        body.is_object()
            && (body.get("data").is_some() || body.get("errors").is_some())
            && body.get("errors").is_none_or(Value::is_array)
            && body
                .get("data")
                .is_none_or(|d| d.is_null() || d.is_object())
    });
    let is_json = content_type.contains("application/json")
        || content_type.contains("application/graphql-response+json");
    let unexpected = || {
        failed(
            operation,
            format!("Linear returned HTTP {status} with an unexpected body."),
        )
    };
    let body = match (is_json, graphql_body) {
        (true, Some(body)) => body.clone(),
        (true, None) if ok && parsed.is_some() => {
            return Err(failed(operation, "Linear returned an unexpected body."));
        }
        _ => {
            if status == 429 {
                let retry_at = reset_at(&headers, crate::time::now_ms());
                return Err(fail(
                    operation,
                    "rate-limited",
                    "Linear's rate limit was reached.",
                )
                .with_retry_at(retry_at));
            }
            if status == 401 || status == 403 {
                return Err(fail(
                    operation,
                    "unauthenticated",
                    "Linear rejected the API key.",
                ));
            }
            return Err(unexpected());
        }
    };
    let errors = body["errors"].as_array().cloned().unwrap_or_default();
    let has_code = |code: &str| errors.iter().any(|e| e["extensions"]["code"] == code);
    if !errors.is_empty() || (body["data"].is_null() && !ok) {
        if status == 429 || has_code("RATELIMITED") {
            let retry_at = reset_at(&headers, crate::time::now_ms());
            return Err(fail(
                operation,
                "rate-limited",
                "Linear's rate limit was reached.",
            )
            .with_retry_at(retry_at));
        }
        if status == 401 || status == 403 || has_code("AUTHENTICATION_ERROR") {
            return Err(fail(
                operation,
                "unauthenticated",
                "Linear rejected the API key.",
            ));
        }
        if errors.is_empty() {
            return Err(unexpected());
        }
        let message = errors[0]["message"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_owned();
        return Err(failed(
            operation,
            if message.is_empty() {
                "Linear refused the request.".to_owned()
            } else {
                message
            },
        ));
    }
    if !body["data"].is_object() {
        return Err(failed(operation, "Linear returned an unexpected body."));
    }
    Ok(body["data"].clone())
}

fn applied(operation: &str, result: &Value) -> TrackerResult<()> {
    if result["success"] == true {
        Ok(())
    } else {
        Err(failed(operation, "Linear did not apply the change."))
    }
}

fn next_cursor(page_info: &Value) -> Value {
    if page_info["hasNextPage"] == true {
        page_info["endCursor"].clone()
    } else {
        Value::Null
    }
}

fn list(value: &Value) -> Vec<Value> {
    value.as_array().cloned().unwrap_or_default()
}

// ----- mapping -----

fn str_or_null(value: &Value) -> Value {
    if value.is_string() {
        value.clone()
    } else {
        Value::Null
    }
}

/// `toActor`: the login is Linear's handle, falling back to the id.
fn to_actor(user: &Value) -> Value {
    let login = match user["displayName"].as_str() {
        Some(name) if !name.is_empty() => name.to_owned(),
        _ => user["id"].as_str().unwrap_or_default().to_owned(),
    };
    json!({"login": login, "name": str_or_null(&user["name"]), "avatarUrl": str_or_null(&user["avatarUrl"])})
}

/// `actorOf`: the person, else the integration that acted.
fn actor_of(user: &Value, bot: &Value) -> Value {
    if user.is_object() {
        return to_actor(user);
    }
    let name = bot["userDisplayName"]
        .as_str()
        .or_else(|| bot["name"].as_str());
    let Some(name) = name.filter(|n| !n.is_empty()) else {
        return Value::Null;
    };
    if !bot.is_object() {
        return Value::Null;
    }
    json!({
        "isBot": true,
        "login": bot["name"].as_str().unwrap_or(name),
        "name": name,
        "avatarUrl": str_or_null(&bot["avatarUrl"]),
    })
}

/// `userName`: display name, name, email, else id.
fn user_name(user: &Value) -> String {
    ["displayName", "name", "email", "id"]
        .iter()
        .find_map(|k| user[*k].as_str())
        .unwrap_or_default()
        .to_owned()
}

fn is_closed_type(kind: &Value) -> bool {
    kind.as_str()
        .is_some_and(|k| CLOSED_STATE_TYPES.contains(&k))
}

fn to_state(state: &Value) -> Value {
    if is_closed_type(&state["type"]) {
        json!({"category": "closed", "name": state["name"], "closeReason": state["type"]})
    } else {
        json!({"category": "open", "name": state["name"]})
    }
}

fn in_workflow_order(mut states: Vec<Value>) -> Vec<Value> {
    let rank = |s: &Value| -> i64 {
        s["type"]
            .as_str()
            .and_then(|t| STATE_TYPE_ORDER.iter().position(|o| *o == t))
            .map_or(-1, |i| i as i64)
    };
    states.sort_by(|a, b| {
        rank(a).cmp(&rank(b)).then_with(|| {
            let pa = a["position"].as_f64().unwrap_or(0.0);
            let pb = b["position"].as_f64().unwrap_or(0.0);
            pa.partial_cmp(&pb).unwrap_or(std::cmp::Ordering::Equal)
        })
    });
    states
}

fn emoji_of(content: &str) -> &'static str {
    match content {
        "thumbs-up" => "👍",
        "thumbs-down" => "👎",
        "laugh" => "😄",
        "hooray" => "🎉",
        "confused" => "😕",
        "heart" => "❤️",
        "rocket" => "🚀",
        _ => "👀",
    }
}

/// `CONTENT_BY_EMOJI`: the emoji Linear takes on a write and the short name it answers with.
fn content_of(emoji: &str) -> Option<&'static str> {
    Some(match emoji {
        "👍" | "+1" => "thumbs-up",
        "👎" | "-1" => "thumbs-down",
        "😄" | "smile" => "laugh",
        "🎉" | "tada" => "hooray",
        "😕" | "confused" => "confused",
        "❤️" | "heart" => "heart",
        "🚀" | "rocket" => "rocket",
        "👀" | "eyes" => "eyes",
        _ => return None,
    })
}

fn to_reactions(reactions: &Value, viewer_id: Option<&str>) -> Vec<Value> {
    let mut grouped: Vec<Value> = Vec::new();
    for reaction in list(reactions) {
        let Some(content) = reaction["emoji"].as_str().and_then(content_of) else {
            continue;
        };
        let user = &reaction["user"];
        let mine = user.is_object() && viewer_id.is_some() && user["id"].as_str() == viewer_id;
        let actor: Vec<String> = if !user.is_object() || mine {
            Vec::new()
        } else {
            vec![user_name(user)]
        };
        match grouped.iter_mut().find(|g| g["content"] == content) {
            None => grouped.push(json!({
                "content": content,
                "count": 1,
                "actors": actor,
                "viewerHasReacted": mine,
            })),
            Some(existing) => {
                existing["count"] = json!(existing["count"].as_i64().unwrap_or(0) + 1);
                if let Some(actors) = existing["actors"].as_array_mut() {
                    actors.extend(actor.into_iter().map(Value::String));
                }
                if mine {
                    existing["viewerHasReacted"] = json!(true);
                }
            }
        }
    }
    grouped
}

fn to_comment(comment: &Value, viewer_id: Option<&str>) -> Value {
    json!({
        "id": comment["id"],
        "author": actor_of(&comment["user"], &comment["botActor"]),
        "body": comment["body"],
        "createdAt": comment["createdAt"],
        "url": comment["url"],
        "reactions": to_reactions(&comment["reactions"], viewer_id),
    })
}

fn to_events(history: &Value) -> Vec<Value> {
    let mut events = Vec::new();
    for entry in list(history) {
        let actor = actor_of(&entry["actor"], &entry["botActor"]);
        let id = entry["id"].as_str().unwrap_or_default();
        let mut add = |kind: &str, detail: Value, suffix: String| {
            events.push(json!({
                "id": format!("{id}:{suffix}"),
                "kind": kind,
                "actor": actor,
                "createdAt": entry["createdAt"],
                "detail": detail,
            }));
        };
        let (from_state, to_state) = (&entry["fromState"], &entry["toState"]);
        if to_state.is_object() && to_state["id"] != from_state["id"] {
            let was_closed = from_state.is_object() && is_closed_type(&from_state["type"]);
            let is_closed = is_closed_type(&to_state["type"]);
            let kind = if is_closed && !was_closed {
                "closed"
            } else if was_closed && !is_closed {
                "reopened"
            } else {
                "state-changed"
            };
            add(kind, to_state["name"].clone(), "state".into());
        }
        for label in list(&entry["addedLabels"]) {
            add(
                "labeled",
                label["name"].clone(),
                format!("label+{}", label["id"].as_str().unwrap_or_default()),
            );
        }
        for label in list(&entry["removedLabels"]) {
            add(
                "unlabeled",
                label["name"].clone(),
                format!("label-{}", label["id"].as_str().unwrap_or_default()),
            );
        }
        let (from, to) = (&entry["fromAssignee"], &entry["toAssignee"]);
        if from.is_object() && from["id"] != to["id"] {
            add("unassigned", json!(user_name(from)), "unassigned".into());
        }
        if to.is_object() && to["id"] != from["id"] {
            add("assigned", json!(user_name(to)), "assigned".into());
        }
        if entry["toTitle"].is_string() && entry["toTitle"] != entry["fromTitle"] {
            add("renamed", entry["toTitle"].clone(), "title".into());
        }
    }
    events
}

fn pull_request_url() -> &'static regex::Regex {
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| {
        regex::Regex::new(
            r"^https://(?:github\.com/([^/]+/[^/]+)/pull|gitlab\.com/(.+?)/-/merge_requests)/(\d+)/?(?:[?#]|$)",
        )
        .expect("pattern")
    })
}

/// Linear's GitHub and GitLab integrations record change requests as attachments.
fn to_linked_pull_requests(attachments: &Value) -> Vec<Value> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for attachment in list(&attachments["nodes"]) {
        let url = attachment["url"].as_str().unwrap_or_default();
        let Some(found) = pull_request_url().captures(url) else {
            continue;
        };
        if !seen.insert(url.to_owned()) {
            continue;
        }
        let fields = attachment["metadata"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        let status = fields.get("status").and_then(Value::as_str);
        let title = attachment["title"].as_str().unwrap_or_default().trim();
        let number: f64 = found[3].parse().unwrap_or(0.0);
        out.push(json!({
            "repository": found.get(1).or_else(|| found.get(2)).map(|m| m.as_str()),
            "number": if number.fract() == 0.0 && number < 9e15 { json!(number as i64) } else { json!(number) },
            "title": if title.is_empty() { url } else { title },
            "url": url,
            "state": match status { Some("merged") => "merged", Some("closed") => "closed", _ => "open" },
            "isDraft": status == Some("draft") || fields.get("draft") == Some(&Value::Bool(true)),
            "closesIssue": false,
        }));
    }
    out
}

fn to_summary(issue: &Value, comment_count: usize) -> Value {
    let closed_at = [&issue["completedAt"], &issue["canceledAt"]]
        .into_iter()
        .find(|v| v.is_string())
        .cloned()
        .unwrap_or(Value::Null);
    json!({
        "key": issue["identifier"],
        "displayKey": issue["identifier"],
        "title": issue["title"],
        "url": issue["url"],
        "author": actor_of(&issue["creator"], &issue["botActor"]),
        "state": to_state(&issue["state"]),
        "createdAt": issue["createdAt"],
        "updatedAt": issue["updatedAt"],
        "closedAt": closed_at,
        "assignees": if issue["assignee"].is_object() { vec![to_actor(&issue["assignee"])] } else { Vec::new() },
        "labels": list(&issue["labels"]["nodes"]).iter().map(|l| json!({"name": l["name"], "color": l["color"]})).collect::<Vec<_>>(),
        "commentCount": comment_count,
    })
}

/// `LinearTemplateData`: a JSON string or an object; anything else reads as empty.
fn template_data(raw: &Value) -> Map<String, Value> {
    let decoded = match raw {
        Value::String(text) => serde_json::from_str::<Value>(text).ok(),
        other => Some(other.clone()),
    };
    let Some(Value::Object(data)) = decoded else {
        return Map::new();
    };
    let string_or_null = |key: &str| data.get(key).is_none_or(|v| v.is_null() || v.is_string());
    let labels_ok = data.get("labelIds").is_none_or(|v| {
        v.is_null() || v.as_array().is_some_and(|a| a.iter().all(Value::is_string))
    });
    if string_or_null("title") && string_or_null("assigneeId") && labels_ok {
        data
    } else {
        Map::new()
    }
}

/// `toTemplate`: a body the composer can hold, else a link into Linear.
fn to_template(
    template: &Value,
    team_key: &str,
    labels: &[(String, String)],
) -> Result<Value, Value> {
    let data = template_data(&template["templateData"]);
    let body = template["content"].as_str().map(str::to_owned).or_else(|| {
        data.get("description")
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    let has_description_data = data.get("descriptionData").is_some_and(|v| !v.is_null());
    if template["hasFormFields"] == true || (body.is_none() && has_description_data) {
        let mut url = url::Url::parse("https://linear.app/").expect("url");
        url.path_segments_mut()
            .expect("base")
            .pop_if_empty()
            .extend(["team", team_key, "new"]);
        url.query_pairs_mut()
            .append_pair("template", template["id"].as_str().unwrap_or_default());
        return Err(json!({
            "name": template["name"],
            "about": template["description"].as_str().unwrap_or_default(),
            "url": url.as_str(),
        }));
    }
    let label_names: Vec<String> = data
        .get("labelIds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|id| {
            let id = id.as_str()?;
            labels
                .iter()
                .rev()
                .find(|(k, _)| k == id)
                .map(|(_, name)| name.clone())
        })
        .collect();
    let assignees: Vec<&str> = data
        .get("assigneeId")
        .and_then(Value::as_str)
        .filter(|a| !a.is_empty())
        .into_iter()
        .collect();
    Ok(json!({
        "key": template["id"],
        "name": template["name"],
        "about": template["description"].as_str().unwrap_or_default(),
        "title": data.get("title").and_then(Value::as_str).unwrap_or_default(),
        "body": body.unwrap_or_default(),
        "labels": label_names,
        "assignees": assignees,
    }))
}

/// `parseIdentifier`: `ENG-123` upper-cased, or `None`.
fn parse_identifier(key: &str) -> Option<String> {
    let key = key.trim();
    let (team, number) = key.split_once('-')?;
    let mut team_chars = team.chars();
    let team_ok = team_chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && team_chars.all(|c| c.is_ascii_alphanumeric());
    let mut number_chars = number.chars();
    let number_ok = number_chars.next().is_some_and(|c| matches!(c, '1'..='9'))
        && number_chars.all(|c| c.is_ascii_digit());
    (team_ok && number_ok).then(|| key.to_uppercase())
}

fn require_identifier(operation: &str, key: &str) -> TrackerResult<String> {
    parse_identifier(key).ok_or_else(|| not_found(operation))
}

// ----- API reads -----

async fn viewer(api: &Api) -> TrackerResult {
    call(api, "viewer", docs::VIEWER, json!({})).await
}

/// `viewerId`: the viewer's id, or `None` when it cannot be read.
async fn viewer_id(api: &Api) -> Option<String> {
    viewer(api).await.ok()?["viewer"]["id"]
        .as_str()
        .map(str::to_owned)
}

/// `LinearApi.getIssue`: `None` for an identifier Linear does not know.
async fn read_issue(api: &Api, identifier: &str, comments: u64) -> TrackerResult<Option<Value>> {
    match call(
        api,
        "getIssue",
        docs::ISSUE,
        json!({"id": identifier, "comments": comments}),
    )
    .await
    {
        Ok(data) => {
            let mut issue = data["issue"].clone();
            if let Some(object) = issue.as_object_mut()
                && let Some(all) = object.remove("allLabels")
            {
                object.insert("labels".into(), all);
            }
            Ok(Some(issue).filter(|i| !i.is_null()))
        }
        Err(error)
            if error.reason == "failed" && error.detail.to_lowercase().contains("not found") =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

struct TeamScope {
    team: Value,
    workspace_labels: Vec<Value>,
    truncated: bool,
}

impl TeamScope {
    fn labels(&self) -> Vec<Value> {
        let mut labels = list(&self.team["labels"]["nodes"]);
        labels.extend(self.workspace_labels.iter().cloned());
        labels
    }
}

async fn require_team(api: &Api, operation: &str, scope: &str) -> TrackerResult<TeamScope> {
    let data = call(
        api,
        "getTeam",
        docs::TEAM,
        json!({"key": scope.trim().to_uppercase()}),
    )
    .await?;
    let Some(team) = data["teams"]["nodes"]
        .as_array()
        .and_then(|n| n.first())
        .cloned()
    else {
        return Err(failed(
            operation,
            format!("No Linear team has the key \"{scope}\"."),
        ));
    };
    let has_next = |v: &Value| v["pageInfo"]["hasNextPage"] == true;
    let truncated = has_next(&team["states"])
        || has_next(&team["labels"])
        || has_next(&team["members"])
        || has_next(&data["issueLabels"]);
    Ok(TeamScope {
        workspace_labels: list(&data["issueLabels"]["nodes"]),
        team,
        truncated,
    })
}

/// `requireTeamIssue`: a write's issue, refused unless it sits in the bound team.
async fn require_team_issue(api: &Api, operation: &str, target: &Target) -> TrackerResult<Value> {
    let identifier = require_identifier(operation, &target.key)?;
    let Some(issue) = read_issue(api, &identifier, 1).await? else {
        return Err(not_found(operation));
    };
    let team = target.scope.trim().to_uppercase();
    let issue_team = issue["team"]["key"].as_str().unwrap_or_default();
    if issue_team != team {
        return Err(failed(
            operation,
            format!(
                "{} belongs to Linear team {issue_team}, not {team}.",
                issue["identifier"].as_str().unwrap_or_default()
            ),
        ));
    }
    Ok(issue)
}

fn label_ids(operation: &str, scope: &TeamScope, names: &[String]) -> TrackerResult<Vec<Value>> {
    let labels = scope.labels();
    names
        .iter()
        .map(|name| {
            labels
                .iter()
                .find(|l| {
                    l["name"].as_str().unwrap_or_default().to_lowercase()
                        == name.trim().to_lowercase()
                })
                .map(|l| l["id"].clone())
                .ok_or_else(|| {
                    failed(
                        operation,
                        format!("Linear has no label named \"{name}\" for this team."),
                    )
                })
        })
        .collect()
}

fn assignee_id(operation: &str, scope: &TeamScope, assignees: &[String]) -> TrackerResult<Value> {
    let Some(first) = assignees.first() else {
        return Ok(Value::Null);
    };
    if assignees.len() > 1 {
        return Err(failed(
            operation,
            "A Linear issue has one assignee at most.",
        ));
    }
    let lower = first.to_lowercase();
    list(&scope.team["members"]["nodes"])
        .into_iter()
        .find(|user| {
            user["id"].as_str() == Some(first.as_str())
                || user["email"].as_str().map(str::to_lowercase).as_deref() == Some(lower.as_str())
                || user["displayName"]
                    .as_str()
                    .map(str::to_lowercase)
                    .as_deref()
                    == Some(lower.as_str())
        })
        .map(|user| user["id"].clone())
        .ok_or_else(|| {
            failed(
                operation,
                format!("\"{first}\" is not a member of this Linear team."),
            )
        })
}

// ----- tracker -----

pub async fn get_viewer(api: &Api) -> TrackerResult<String> {
    let data = viewer(api).await?;
    Ok(to_actor(&data["viewer"])["login"]
        .as_str()
        .unwrap_or_default()
        .to_owned())
}

fn involvement_filter(input: &ListInput) -> Option<(&'static str, Value)> {
    let viewer = json!({"displayName": {"eq": input.viewer}});
    match input.involvement.as_str() {
        "assigned" => Some(("assignee", viewer)),
        "authored" => Some(("creator", viewer)),
        "mentioned" => Some(("subscribers", json!({"some": viewer}))),
        _ => None,
    }
}

/// A qualified issue number applies only to its own team: `ENG-12`, `#12` or `12`.
fn query_number(query: &str, team: &str) -> Option<Value> {
    let query = query.trim();
    let (prefix, digits) = if let Some(rest) = query.strip_prefix('#') {
        (None, rest)
    } else if let Some((left, right)) = query.split_once('-') {
        (Some(left), right)
    } else {
        (None, query)
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if let Some(prefix) = prefix {
        let mut chars = prefix.chars();
        let valid = chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            && chars.all(|c| c.is_ascii_alphanumeric());
        if !valid || prefix.to_uppercase() != team {
            return None;
        }
    }
    let number: f64 = digits.parse().ok()?;
    Some(if number < 9e15 {
        json!(number as i64)
    } else {
        json!(number)
    })
}

pub async fn list_issues(api: &Api, target: &Target, input: &ListInput) -> TrackerResult {
    let team = target.scope.trim().to_uppercase();
    let mut clauses: Vec<Value> = Vec::new();
    if let Some(assignee) = &input.assignee {
        clauses.push(json!({"assignee": {"displayName": {"eq": assignee}}}));
    }
    for name in &input.labels {
        clauses.push(json!({"labels": {"some": {"name": {"eq": name}}}}));
    }
    let mut filter = Map::new();
    filter.insert("team".into(), json!({"key": {"eq": team}}));
    if let Some((key, value)) = involvement_filter(input) {
        filter.insert(key.into(), value);
    }
    if input.state != "all" {
        let op = if input.state == "closed" { "in" } else { "nin" };
        filter.insert("state".into(), json!({"type": {op: CLOSED_STATE_TYPES}}));
    }
    if !clauses.is_empty() {
        filter.insert("and".into(), Value::Array(clauses));
    }
    if let Some(query) = &input.query {
        let mut or = vec![
            json!({"title": {"containsIgnoreCase": query}}),
            json!({"description": {"containsIgnoreCase": query}}),
        ];
        if let Some(number) = query_number(query, &team) {
            or.push(json!({"number": {"eq": number}}));
        }
        filter.insert("or".into(), Value::Array(or));
    }
    let data = call(
        api,
        "listIssues",
        docs::ISSUES,
        json!({
            "first": input.limit,
            "after": input.cursor,
            "filter": filter,
            "orderBy": if input.sort == "created" { "createdAt" } else { "updatedAt" },
        }),
    )
    .await?;
    Ok(json!({
        "items": list(&data["issues"]["nodes"]).iter().map(|n| to_summary(n, 0)).collect::<Vec<_>>(),
        "nextCursor": next_cursor(&data["issues"]["pageInfo"]),
    }))
}

pub async fn get_issue(api: &Api, target: &Target) -> TrackerResult {
    let identifier = require_identifier("getIssue", &target.key)?;
    // A missing issue stops the viewer read rather than waiting for it, as in Node.
    let (issue, me) = tokio::try_join!(
        async {
            read_issue(api, &identifier, COMMENTS_PAGE)
                .await?
                .ok_or_else(|| not_found("getIssue"))
        },
        async { Ok(viewer(api).await.ok()) }
    )?;
    let me = me
        .map(|data| data["viewer"].clone())
        .filter(Value::is_object);
    let viewer_id = me
        .as_ref()
        .and_then(|m| m["id"].as_str())
        .map(str::to_owned);
    let comments = list(&issue["comments"]["nodes"]);
    let mut detail = to_summary(&issue, comments.len());
    let extra = json!({
        "body": issue["description"].as_str().unwrap_or_default(),
        "viewer": me.as_ref().map(|m| to_actor(m)["login"].clone()),
        "viewerPermissions": {"setState": true, "comment": true, "edit": true, "labels": true, "assignees": true},
        "states": in_workflow_order(list(&issue["team"]["states"]["nodes"])).iter().map(to_state).collect::<Vec<_>>(),
        "reactions": to_reactions(&issue["reactions"], viewer_id.as_deref()),
        "comments": comments.iter().map(|c| to_comment(c, viewer_id.as_deref())).collect::<Vec<_>>(),
        "commentsCursor": next_cursor(&issue["comments"]["pageInfo"]),
        "events": to_events(&issue["history"]["nodes"]),
        "linkedPullRequests": to_linked_pull_requests(&issue["attachments"]),
    });
    for (key, value) in extra.as_object().expect("object") {
        detail[key] = value.clone();
    }
    Ok(detail)
}

pub async fn get_comments(api: &Api, target: &Target, cursor: &str) -> TrackerResult {
    let identifier = require_identifier("getComments", &target.key)?;
    let data = call(
        api,
        "getComments",
        docs::COMMENTS,
        json!({"id": identifier, "first": COMMENTS_PAGE, "after": cursor}),
    )
    .await?;
    if data["issue"].is_null() {
        return Err(fail(
            "getComments",
            "not-found",
            "This issue no longer exists.",
        ));
    }
    let comments = &data["issue"]["comments"];
    let nodes = list(&comments["nodes"]);
    let viewer = if nodes.iter().any(|c| !list(&c["reactions"]).is_empty()) {
        viewer_id(api).await
    } else {
        None
    };
    Ok(json!({
        "comments": nodes.iter().map(|c| to_comment(c, viewer.as_deref())).collect::<Vec<_>>(),
        "nextCursor": next_cursor(&comments["pageInfo"]),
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
    let scope = require_team(api, "create", &target.scope).await?;
    let labels = label_ids("create", &scope, labels)?;
    let assignee = assignee_id("create", &scope, assignees)?;
    let mut input = json!({
        "teamId": scope.team["id"],
        "title": title,
        "description": body,
        "labelIds": labels,
    });
    if !assignee.is_null() {
        input["assigneeId"] = assignee;
    }
    let data = call(
        api,
        "createIssue",
        docs::ISSUE_CREATE,
        json!({"input": input}),
    )
    .await?;
    let created = &data["issueCreate"];
    if created["success"] != true || !created["issue"].is_object() {
        return Err(failed("createIssue", "Linear did not create the issue."));
    }
    let issue = &created["issue"];
    Ok(json!({"key": issue["identifier"], "displayKey": issue["identifier"], "url": issue["url"]}))
}

pub async fn comment(api: &Api, target: &Target, body: &str) -> TrackerResult<()> {
    let issue = require_team_issue(api, "comment", target).await?;
    let data = call(
        api,
        "createComment",
        docs::COMMENT_CREATE,
        json!({"input": {"issueId": issue["id"], "body": body}}),
    )
    .await?;
    applied("createComment", &data["commentCreate"])
}

pub async fn update(api: &Api, target: &Target, input: &UpdateInput) -> TrackerResult<()> {
    let issue = require_team_issue(api, "update", target).await?;
    let scope = if input.labels.is_some() || input.assignees.is_some() {
        Some(require_team(api, "update", &target.scope).await?)
    } else {
        None
    };
    let mut fields = Map::new();
    if let Some(title) = &input.title {
        fields.insert("title".into(), json!(title));
    }
    if let Some(body) = &input.body {
        fields.insert("description".into(), json!(body));
    }
    if let Some(scope) = &scope {
        if let Some(labels) = &input.labels {
            fields.insert(
                "labelIds".into(),
                Value::Array(label_ids("update", scope, labels)?),
            );
        }
        if let Some(assignees) = &input.assignees {
            fields.insert(
                "assigneeId".into(),
                assignee_id("update", scope, assignees)?,
            );
        }
    }
    let data = call(
        api,
        "updateIssue",
        docs::ISSUE_UPDATE,
        json!({"id": issue["identifier"], "input": fields}),
    )
    .await?;
    applied("updateIssue", &data["issueUpdate"])
}

pub async fn set_state(api: &Api, target: &Target, state: &str) -> TrackerResult<()> {
    let issue = require_team_issue(api, "setState", target).await?;
    let scope = require_team(api, "setState", &target.scope).await?;
    let Some(wanted) = list(&scope.team["states"]["nodes"])
        .into_iter()
        .find(|s| s["name"].as_str() == Some(state))
    else {
        return Err(failed(
            "setState",
            format!("This team's workflow has no \"{state}\" state."),
        ));
    };
    let data = call(
        api,
        "updateIssue",
        docs::ISSUE_UPDATE,
        json!({"id": issue["identifier"], "input": {"stateId": wanted["id"]}}),
    )
    .await?;
    applied("updateIssue", &data["issueUpdate"])
}

pub async fn set_reaction(
    api: &Api,
    target: &Target,
    subject_id: Option<&str>,
    content: &str,
    reacted: bool,
) -> TrackerResult<()> {
    let issue = require_team_issue(api, "setReaction", target).await?;
    let emoji = emoji_of(content);
    let subject = if subject_id.is_none() && reacted {
        None
    } else {
        Some(match subject_id {
            None => {
                let data = call(
                    api,
                    "listReactions",
                    docs::ISSUE_REACTIONS,
                    json!({"id": issue["id"]}),
                )
                .await?;
                (issue["id"].clone(), data["issue"]["reactions"].clone())
            }
            Some(comment_id) => {
                let data = call(
                    api,
                    "listReactions",
                    docs::COMMENT_REACTIONS,
                    json!({"id": comment_id}),
                )
                .await?;
                (
                    data["comment"]["issue"]["id"].clone(),
                    data["comment"]["reactions"].clone(),
                )
            }
        })
    };
    if let Some((issue_id, _)) = &subject
        && *issue_id != issue["id"]
    {
        return Err(failed(
            "setReaction",
            "The comment does not belong to the selected issue.",
        ));
    }
    let Some((_, reactions)) = subject.filter(|_| !reacted) else {
        let input = match subject_id {
            None => json!({"issueId": issue["id"], "emoji": emoji}),
            Some(comment_id) => json!({"commentId": comment_id, "emoji": emoji}),
        };
        let data = call(
            api,
            "createReaction",
            docs::REACTION_CREATE,
            json!({"input": input}),
        )
        .await?;
        return applied("createReaction", &data["reactionCreate"]);
    };
    let viewer = viewer_id(api).await;
    let own = list(&reactions).into_iter().find(|reaction| {
        reaction["emoji"].as_str().and_then(content_of) == Some(content)
            && reaction["user"]["id"].as_str().is_some()
            && reaction["user"]["id"].as_str() == viewer.as_deref()
    });
    if let Some(own) = own {
        let data = call(
            api,
            "deleteReaction",
            docs::REACTION_DELETE,
            json!({"id": own["id"]}),
        )
        .await?;
        applied("deleteReaction", &data["reactionDelete"])?;
    }
    Ok(())
}

pub async fn list_templates(api: &Api, target: &Target) -> TrackerResult {
    let scope = require_team(api, "listTemplates", &target.scope).await?;
    let labels: Vec<(String, String)> = scope
        .labels()
        .iter()
        .map(|l| {
            (
                l["id"].as_str().unwrap_or_default().to_owned(),
                l["name"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    let team_key = scope.team["key"].as_str().unwrap_or_default();
    let mut templates = Vec::new();
    let mut external = Vec::new();
    for template in list(&scope.team["templates"]["nodes"]) {
        if template["type"] != "issue" {
            continue;
        }
        match to_template(&template, team_key, &labels) {
            Ok(template) => templates.push(template),
            Err(link) => external.push(link),
        }
    }
    Ok(json!({"templates": templates, "externalTemplates": external, "blankIssuesEnabled": true}))
}

pub async fn list_candidates(api: &Api, target: &Target) -> TrackerResult {
    let scope = require_team(api, "listCandidates", &target.scope).await?;
    Ok(json!({
        "labels": scope.labels().iter().map(|l| json!({
            "name": l["name"],
            "color": l["color"],
            "description": str_or_null(&l["description"]),
        })).collect::<Vec<_>>(),
        "assignees": list(&scope.team["members"]["nodes"]).iter().map(|user| {
            let mut actor = to_actor(user);
            actor["id"] = user["id"].clone();
            actor
        }).collect::<Vec<_>>(),
        "truncated": scope.truncated,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_links_and_identifiers_like_node() {
        let url = url::Url::parse("https://linear.app/acme/issue/ENG-12/some-slug").unwrap();
        let link = parse_issue_url(&url).expect("link");
        assert_eq!(
            (
                link.workspace.as_str(),
                link.scope.as_str(),
                link.key.as_str()
            ),
            ("acme", "ENG", "ENG-12")
        );
        assert!(
            parse_issue_url(&url::Url::parse("https://linear.app/acme/issue/eng-12").unwrap())
                .is_none()
        );
        assert_eq!(parse_identifier(" eng-7 ").as_deref(), Some("ENG-7"));
        assert_eq!(parse_identifier("ENG-07"), None);
        assert_eq!(query_number("eng-12", "ENG"), Some(json!(12)));
        assert_eq!(query_number("OPS-12", "ENG"), None);
        assert_eq!(operation_name(docs::VIEWER), "T3Viewer");
    }
}
