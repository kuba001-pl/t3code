//! GitLab's issue tracker over `glab api` (`GitLabIssueTracker.ts`, `gitLabIssueJson.ts`). GitLab
//! pages by offset, so every cursor is a page number. Notes, label events, linked merge requests
//! and awards are separate endpoints, joined into the detail.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use super::tracker::{Api, ListInput, Target, TrackerError, TrackerResult, UpdateInput};
use crate::forge::remote::encode_uri_component;
use crate::vcs::process::{self, VcsError};

const KIND: &str = "gitlab";
/// GitLab's ceiling on `per_page`, which is what every bounded read asks for.
const PAGE_SIZE: u64 = 100;
const MAX_ACTIVITY_PAGES: usize = 20;
/// How many of a scope's templates are read in full; each one is a request of its own.
const TEMPLATE_LIMIT: usize = 20;
const TIMEOUT_MS: u64 = 30_000;

const ISSUE_AWARD_EMOJI_GRAPHQL_QUERY: &str =
    "query($fullPath: ID!, $iid: String!, $cursor: String) {
  currentUser { username }
  project(fullPath: $fullPath) {
    mergeRequest: issue(iid: $iid) {
      notes(first: 100, after: $cursor) {
        pageInfo { hasNextPage endCursor }
        nodes { id awardEmoji { nodes { name user { username } } } }
      }
    }
  }
}";

const AWARDS: [(&str, &str); 8] = [
    ("thumbs-up", "thumbsup"),
    ("thumbs-down", "thumbsdown"),
    ("laugh", "laughing"),
    ("hooray", "tada"),
    ("confused", "confused"),
    ("heart", "heart"),
    ("rocket", "rocket"),
    ("eyes", "eyes"),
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

/// Everything granted: GitLab never says whether the viewer opened the issue, and its author may
/// close, reopen and edit it whatever their role, so GitLab explains any refusal itself.
fn viewer_permissions() -> Value {
    json!({"setState": true, "comment": true, "edit": true, "labels": true, "assignees": true})
}

fn issue_states() -> Value {
    json!([{"category": "open", "name": "Open"}, {"category": "closed", "name": "Closed"}])
}

// ----- glab -----

/// `hostOf`.
fn host_of(value: &str) -> String {
    static SCHEME: OnceLock<Regex> = OnceLock::new();
    let lower = value.trim().to_lowercase();
    let stripped = SCHEME
        .get_or_init(|| Regex::new(r"^[a-z][a-z0-9+.-]*://").expect("valid"))
        .replace(&lower, "");
    stripped.split('/').next().unwrap_or_default().to_owned()
}

/// `classifyGlabFailure`.
fn classify_glab_failure(stderr: &str) -> Option<&'static str> {
    let normalized = stderr.to_lowercase();
    if normalized.contains("glab auth login") || normalized.contains("invalid_grant") {
        return Some("authentication");
    }
    if normalized.contains("not found") || normalized.contains("404") {
        return Some("not-found");
    }
    None
}

/// `GitLabCliCommandError.fromVcsError` as the tracker's failure.
fn cli_failure(operation: &str, error: &VcsError) -> TrackerError {
    let (tag, reason, detail) = match (error.tag(), error.fields["failureKind"].as_str()) {
        ("VcsProcessSpawnError", _) => (
            "GitLabCliUnavailableError",
            "missing-tool",
            "GitLab CLI (`glab`) is required but not available on PATH.",
        ),
        ("VcsProcessExitError", Some("authentication")) => (
            "GitLabCliAuthenticationError",
            "unauthenticated",
            "GitLab CLI is not authenticated. Run `glab auth login` and retry.",
        ),
        ("VcsProcessExitError", Some("rate-limited")) => (
            "GitLabCliRateLimitError",
            "rate-limited",
            "GitLab API rate limit exceeded.",
        ),
        _ => (
            "GitLabCliCommandError",
            "failed",
            "GitLab CLI command failed.",
        ),
    };
    TrackerError::new(KIND, operation, reason, detail).with_cause(json!({
        "name": tag,
        "message": format!("GitLab CLI failed in execute: {detail}"),
        "cause": error.as_defect(),
    }))
}

/// `unreadable(operation, cause)`, the cause being the decode's `Cause` of a `SchemaError`.
fn unreadable(operation: &str, message: &str) -> TrackerError {
    TrackerError::new(
        KIND,
        operation,
        "failed",
        format!("GitLab returned an unreadable {operation} response."),
    )
    .with_cause(json!({
        "_id": "Cause",
        "reasons": [{"_tag": "Fail", "error": {"_tag": "SchemaError", "message": message}}],
    }))
}

/// The first schema issue Effect reports for a payload a decoder refused, for the shapes those
/// decoders read: JSON, a list, and an issue row's leading scalar fields.
fn decode_failure(raw: &str) -> String {
    let Ok(value) = serde_json::from_str::<Value>(raw) else {
        return "Expected a valid JSON string".to_owned();
    };
    match &value {
        Value::Array(rows) => rows
            .iter()
            .enumerate()
            .find_map(|(index, row)| issue_failure(row, &format!("[{index}]")))
            .unwrap_or_else(|| "Expected array".to_owned()),
        Value::Object(object) if object.contains_key("iid") => {
            issue_failure(&value, "").unwrap_or_else(|| "Expected array".to_owned())
        }
        _ => "Expected array".to_owned(),
    }
}

fn issue_failure(row: &Value, path: &str) -> Option<String> {
    let Some(object) = row.as_object() else {
        return Some(format!("Expected object\n  at {path}"));
    };
    let at = |key: &str| format!("\n  at {path}[\"{key}\"]");
    let fields: [(&str, bool); 5] = [
        ("iid", true),
        ("title", false),
        ("web_url", false),
        ("created_at", false),
        ("updated_at", false),
    ];
    for (key, is_int) in fields {
        match object.get(key) {
            None => return Some(format!("Missing key{}", at(key))),
            Some(value) if is_int && int(value).is_none() => {
                return Some(format!("Expected number{}", at(key)));
            }
            Some(value) if !is_int && !value.is_string() => {
                return Some(format!("Expected string{}", at(key)));
            }
            _ => {}
        }
    }
    None
}

fn not_found(operation: &str) -> TrackerError {
    TrackerError::new(
        KIND,
        operation,
        "not-found",
        "GitLab could not find the requested issue.",
    )
}

fn refused(operation: &str, detail: impl Into<String>) -> TrackerError {
    TrackerError::new(KIND, operation, "failed", detail)
}

struct Call<'a> {
    operation: &'a str,
    path: String,
    method: Option<&'a str>,
    body: Option<Value>,
    include_headers: bool,
}

impl<'a> Call<'a> {
    fn get(operation: &'a str, path: String) -> Self {
        Self {
            operation,
            path,
            method: None,
            body: None,
            include_headers: false,
        }
    }

    fn send(operation: &'a str, path: String, method: &'a str, body: Option<Value>) -> Self {
        Self {
            operation,
            path,
            method: Some(method),
            body,
            include_headers: false,
        }
    }
}

/// `GitLabCli.execute` of `glab api`: stdout, trimmed.
async fn call(target: &Target, input: Call<'_>) -> TrackerResult<String> {
    let mut args = vec!["api".to_owned(), input.path];
    if input.include_headers {
        args.push("--include".into());
    }
    if let Some(method) = input.method {
        args.extend(["--method".into(), method.to_owned()]);
    }
    // A JSON body from stdin: argv is visible in process listings, and `glab api --input` sends
    // no Content-Type of its own, which GitLab answers with HTTP 415.
    if input.body.is_some() {
        args.extend([
            "--input".into(),
            "-".into(),
            "--header".into(),
            "Content-Type: application/json".into(),
        ]);
    }
    let default_host = host_of(
        std::env::var("GITLAB_HOST")
            .ok()
            .map(|h| h.trim().to_owned())
            .filter(|h| !h.is_empty())
            .as_deref()
            .unwrap_or("gitlab.com"),
    );
    let mut env = vec![("GITLAB_HOST".to_owned(), target.host.clone())];
    // The environment's token is the default host's login; another host uses its own.
    if host_of(&target.host) != default_host {
        for name in ["GITLAB_TOKEN", "GITLAB_ACCESS_TOKEN", "OAUTH_TOKEN"] {
            env.push((name.to_owned(), String::new()));
        }
    }
    let result = process::run(process::Run {
        operation: "GitLabCli.execute",
        command: "glab",
        args,
        cwd: &target.cwd,
        stdin: input.body.as_ref().map(Value::to_string),
        env,
        timeout_ms: Some(TIMEOUT_MS),
        not_found_detail: Some("Merge request not found.".into()),
        classify: Some(classify_glab_failure),
        ..Default::default()
    })
    .await
    .map_err(|error| cli_failure(input.operation, &error))?;
    Ok(result.stdout.trim().to_owned())
}

async fn read<T>(
    target: &Target,
    input: Call<'_>,
    decode: impl FnOnce(&str) -> Option<T>,
) -> TrackerResult<T> {
    let operation = input.operation.to_owned();
    let raw = call(target, input).await?;
    decode(&raw).ok_or_else(|| unreadable(&operation, &decode_failure(&raw)))
}

async fn write(target: &Target, input: Call<'_>) -> TrackerResult<()> {
    call(target, input).await.map(|_| ())
}

// ----- decoding -----

fn json(raw: &str) -> Option<Value> {
    serde_json::from_str(raw).ok()
}

fn json_list(raw: &str) -> Option<Vec<Value>> {
    match json(raw)? {
        Value::Array(rows) => Some(rows),
        _ => None,
    }
}

fn int(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| {
        value
            .as_f64()
            .filter(|f| f.fract() == 0.0)
            .map(|f| f as i64)
    })
}

/// `Schema.optional(Schema.NullOr(Schema.String))`: `Err` for any other value.
fn opt_str<'a>(object: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, ()> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(()),
    }
}

fn req_str<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    object.get(key)?.as_str()
}

fn req_int(object: &Map<String, Value>, key: &str) -> Option<i64> {
    int(object.get(key)?)
}

/// `Schema.optional(Schema.Boolean)`.
fn opt_bool(object: &Map<String, Value>, key: &str) -> Result<Option<bool>, ()> {
    match object.get(key) {
        None => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(()),
    }
}

/// `Schema.optional(Schema.NullOr(Schema.Int))`.
fn opt_int(object: &Map<String, Value>, key: &str) -> Result<Option<i64>, ()> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => int(value).map(Some).ok_or(()),
    }
}

fn trimmed(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// `RawUserSchema`.
struct User {
    id: Option<i64>,
    username: String,
    name: Option<String>,
    avatar_url: Option<String>,
}

fn user(value: &Value) -> Option<User> {
    let object = value.as_object()?;
    let id = match object.get("id") {
        None => None,
        Some(v) => Some(int(v)?),
    };
    Some(User {
        id,
        username: req_str(object, "username")?.to_owned(),
        name: opt_str(object, "name").ok()?.map(str::to_owned),
        avatar_url: opt_str(object, "avatar_url").ok()?.map(str::to_owned),
    })
}

/// `Schema.optional(Schema.NullOr(RawUserSchema))`.
fn opt_user(object: &Map<String, Value>, key: &str) -> Result<Option<User>, ()> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => user(value).map(Some).ok_or(()),
    }
}

/// `toActor`.
fn actor(user: Option<&User>) -> Value {
    match user.and_then(|u| trimmed(Some(&u.username))) {
        None => Value::Null,
        Some(login) => {
            let user = user.expect("login came from it");
            json!({
                "login": login,
                "name": trimmed(user.name.as_deref()),
                "avatarUrl": trimmed(user.avatar_url.as_deref()),
            })
        }
    }
}

/// `RawIssueSchema` as a summary (with its description).
fn issue(value: &Value) -> Option<(Value, String)> {
    let object = value.as_object()?;
    let iid = req_int(object, "iid")?;
    let title = req_str(object, "title")?;
    let web_url = req_str(object, "web_url")?;
    let description = opt_str(object, "description").ok()?;
    let author = opt_user(object, "author").ok()?;
    let state = opt_str(object, "state").ok()?;
    let created_at = req_str(object, "created_at")?;
    let updated_at = req_str(object, "updated_at")?;
    let closed_at = opt_str(object, "closed_at").ok()?;
    let assignees = match object.get("assignees") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(rows)) => rows.iter().map(user).collect::<Option<Vec<_>>>()?,
        Some(_) => return None,
    };
    let labels = match object.get("labels") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(rows)) => rows
            .iter()
            .map(label_ref)
            .collect::<Option<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect(),
        Some(_) => return None,
    };
    let comment_count = opt_int(object, "user_notes_count")
        .ok()?
        .unwrap_or(0)
        .max(0);
    let closed = state.is_some_and(|s| s.trim().to_lowercase() == "closed");
    let summary = json!({
        "key": iid.to_string(),
        "displayKey": format!("#{iid}"),
        "title": title,
        "url": web_url,
        "author": actor(author.as_ref()),
        "state": if closed { json!({"category": "closed", "name": "Closed"}) } else { json!({"category": "open", "name": "Open"}) },
        "createdAt": created_at,
        "updatedAt": updated_at,
        "closedAt": trimmed(closed_at),
        "assignees": assignees.iter().map(|u| actor(Some(u))).filter(|a| !a.is_null()).collect::<Vec<_>>(),
        "labels": labels,
        "commentCount": comment_count,
    });
    Some((summary, description.unwrap_or_default().to_owned()))
}

/// `RawLabelRefSchema` through `toLabels`: `Some(None)` for a label with a blank name.
fn label_ref(value: &Value) -> Option<Option<Value>> {
    match value {
        Value::String(name) => {
            Some(trimmed(Some(name)).map(|name| json!({"name": name, "color": null})))
        }
        Value::Object(object) => {
            let name = req_str(object, "name")?;
            let color = opt_str(object, "color").ok()?;
            let description = opt_str(object, "description").ok()?;
            Some(trimmed(Some(name)).map(|name| {
                json!({"name": name, "color": trimmed(color), "description": trimmed(description)})
            }))
        }
        _ => None,
    }
}

/// `decodeViewerJson`.
fn viewer_login(raw: &str) -> Option<Option<String>> {
    let value = json(raw)?;
    let object = value.as_object()?;
    Some(trimmed(opt_str(object, "username").ok()?))
}

/// `toSystemEvent`: `(kind, detail)`.
fn system_event(body: &str) -> Option<(&'static str, Option<String>)> {
    static RENAMED: OnceLock<Regex> = OnceLock::new();
    static RENAMED_TO: OnceLock<Regex> = OnceLock::new();
    static TAG: OnceLock<Regex> = OnceLock::new();
    static ENTITY: OnceLock<Regex> = OnceLock::new();
    static INSERTED: OnceLock<Regex> = OnceLock::new();
    let text = body.trim();
    if text == "closed" {
        return Some(("closed", None));
    }
    if text == "reopened" {
        return Some(("reopened", None));
    }
    let without_at = |rest: &str| trimmed(Some(rest.strip_prefix('@').unwrap_or(rest)));
    if let Some(rest) = text.strip_prefix("assigned to ") {
        return Some(("assigned", without_at(rest)));
    }
    if let Some(rest) = text.strip_prefix("unassigned ") {
        return Some(("unassigned", without_at(rest)));
    }
    if let Some(rest) = text.strip_prefix("mentioned in ") {
        return Some(("referenced", trimmed(Some(rest))));
    }
    // GitLab 17.11+ uses HTML <code class="idiff"> diffs; older notes used **…** with {-…-}/{+…+}.
    if RENAMED
        .get_or_init(|| Regex::new(r"^<(?:p|div)>changed title\b").expect("valid"))
        .is_match(text)
    {
        let html = RENAMED_TO
            .get_or_init(|| {
                Regex::new(r#"(?s) to <code class="idiff">(.*?)</code></(?:p|div)>$"#)
                    .expect("valid")
            })
            .captures(text)
            .map(|c| c[1].to_owned());
        let detail = html.map(|html| {
            let stripped = TAG
                .get_or_init(|| Regex::new(r"<[^<>]*>").expect("valid"))
                .replace_all(&html, "")
                .into_owned();
            ENTITY
                .get_or_init(|| Regex::new(r"&(?:amp|lt|gt|quot|#39);").expect("valid"))
                .replace_all(&stripped, |c: &regex::Captures<'_>| {
                    match &c[0] {
                        "&amp;" => "&",
                        "&lt;" => "<",
                        "&gt;" => ">",
                        "&quot;" => "\"",
                        _ => "'",
                    }
                    .to_owned()
                })
                .into_owned()
        });
        return Some(("renamed", trimmed(detail.as_deref())));
    }
    if text.starts_with("changed title") {
        let detail = legacy_new_title(text).map(|raw| {
            INSERTED
                .get_or_init(|| Regex::new(r"(?s)\{\+(.*?)\+\}").expect("valid"))
                .replace_all(raw, "$1")
                .into_owned()
        });
        return Some(("renamed", trimmed(detail.as_deref())));
    }
    None
}

/// `legacyNewTitle`: the new side of "changed title from **old** to **new**".
fn legacy_new_title(text: &str) -> Option<&str> {
    const PREFIX: &str = "changed title from **";
    const BOUNDARY: &str = "** to **";
    if !text.starts_with(PREFIX) || !text.ends_with("**") {
        return None;
    }
    let bytes = text.as_bytes();
    let mut index = PREFIX.len();
    let mut deletions_close = true;
    while index < bytes.len() && !text[index..].starts_with(BOUNDARY) {
        if deletions_close && text[index..].starts_with("{-") {
            if let Some(end) = text[index + 2..].find("-}") {
                index = index + 2 + end + 2;
                continue;
            }
            deletions_close = false;
        }
        index += 1;
        while index < bytes.len() && !text.is_char_boundary(index) {
            index += 1;
        }
    }
    let start = index + BOUNDARY.len();
    (start + 2 <= text.len()).then(|| &text[start..text.len() - 2])
}

/// `withMentionReference`.
fn with_mention_reference(mut event: Value, issue_url: &str, scope: &str) -> Value {
    static MENTION: OnceLock<Regex> = OnceLock::new();
    if event["kind"] != "referenced" {
        return event;
    }
    let detail = event["detail"].as_str().unwrap_or_default().to_owned();
    let Some(caps) = MENTION
        .get_or_init(|| {
            Regex::new(
                r"^(?:merge request ([A-Za-z0-9_.\-/]*)!|issue ([A-Za-z0-9_.\-/]*)#)([1-9][0-9]*)$",
            )
            .expect("valid")
        })
        .captures(&detail)
    else {
        return event;
    };
    let project_url = issue_url.split("/-/").next().unwrap_or_default();
    if !project_url
        .to_lowercase()
        .ends_with(&format!("/{}", scope.to_lowercase()))
    {
        return event;
    }
    let is_merge_request = caps.get(1).is_some();
    let path = caps
        .get(1)
        .or_else(|| caps.get(2))
        .map_or("", |m| m.as_str());
    let digits = &caps[3];
    let repository = if path.is_empty() {
        scope.to_owned()
    } else if path.contains('/') {
        path.to_owned()
    } else {
        let namespace = scope.rfind('/').map_or("", |i| &scope[..=i]);
        format!("{namespace}{path}")
    };
    let base = &project_url[..project_url.len().saturating_sub(scope.len())];
    event["reference"] = json!({
        "repository": repository,
        "number": digits.parse::<u64>().unwrap_or_default(),
        "kind": if is_merge_request { "pull-request" } else { "issue" },
        "url": format!(
            "{base}{repository}/-/{}/{digits}",
            if is_merge_request { "merge_requests" } else { "issues" }
        ),
    });
    event
}

struct Notes {
    comments: Vec<Value>,
    events: Vec<Value>,
    next_cursor: Option<String>,
}

/// `decodeIssueNotesJson`: `(comments, events, rawCount)`.
fn decode_notes(raw: &str) -> Option<(Vec<Value>, Vec<Value>, usize)> {
    let rows = json_list(raw)?;
    let mut comments = Vec::new();
    let mut events = Vec::new();
    for entry in &rows {
        let Some(note) = (|| {
            let object = entry.as_object()?;
            Some((
                req_int(object, "id")?,
                opt_str(object, "body").ok()?.unwrap_or_default().to_owned(),
                opt_user(object, "author").ok()?,
                req_str(object, "created_at")?.to_owned(),
                opt_bool(object, "system").ok()?,
            ))
        })() else {
            continue;
        };
        let (id, body, author, created_at, system) = note;
        if system == Some(true) {
            let Some((kind, detail)) = system_event(&body) else {
                continue;
            };
            events.push(json!({
                "id": format!("note-{id}"),
                "kind": kind,
                "actor": actor(author.as_ref()),
                "createdAt": created_at,
                "detail": detail,
            }));
            continue;
        }
        comments.push(json!({
            "id": id.to_string(),
            "author": actor(author.as_ref()),
            "body": body,
            "createdAt": created_at,
            "url": null,
        }));
    }
    Some((comments, events, rows.len()))
}

/// `splitPagedResponse`: the body, and `X-Next-Page` (`Some(None)` when it is empty, `None`
/// without headers).
fn split_paged_response(raw: &str) -> (&str, Option<Option<u64>>) {
    static END: OnceLock<Regex> = OnceLock::new();
    static NEXT: OnceLock<Regex> = OnceLock::new();
    if !raw.starts_with("HTTP/") {
        return (raw, None);
    }
    let end = END
        .get_or_init(|| Regex::new(r"\r?\n\r?\n").expect("valid"))
        .find(raw);
    let headers = end.map_or(raw, |m| &raw[..m.start()]);
    let body = end.map_or("", |m| &raw[m.end()..]);
    let next = NEXT
        .get_or_init(|| {
            Regex::new(r"(?im)^x-next-page:[ \t]*([1-9][0-9]{0,6})?[ \t]*\r?$").expect("valid")
        })
        .captures(headers);
    (
        body,
        next.map(|c| c.get(1).and_then(|m| m.as_str().parse().ok())),
    )
}

fn decode_label_events(raw: &str) -> Option<Vec<Value>> {
    Some(
        json_list(raw)?
            .iter()
            .filter_map(|entry| {
                let object = entry.as_object()?;
                let id = req_int(object, "id")?;
                let action = req_str(object, "action")?.trim().to_lowercase();
                let created_at = req_str(object, "created_at")?;
                let user = opt_user(object, "user").ok()?;
                let label = match object.get("label") {
                    None | Some(Value::Null) => None,
                    Some(Value::Object(label)) => match label.get("name") {
                        None => None,
                        Some(Value::String(name)) => Some(name.clone()),
                        Some(_) => return None,
                    },
                    Some(_) => return None,
                };
                if action != "add" && action != "remove" {
                    return None;
                }
                Some(json!({
                    "id": format!("label-{id}"),
                    "kind": if action == "add" { "labeled" } else { "unlabeled" },
                    "actor": actor(user.as_ref()),
                    "createdAt": created_at,
                    "detail": trimmed(label.as_deref()),
                }))
            })
            .collect(),
    )
}

fn decode_linked_merge_requests(raw: &str, closes_issue: bool) -> Option<Vec<Value>> {
    Some(
        json_list(raw)?
            .iter()
            .filter_map(|entry| {
                let object = entry.as_object()?;
                let iid = req_int(object, "iid")?;
                let title = req_str(object, "title")?;
                let web_url = req_str(object, "web_url")?;
                let state = opt_str(object, "state").ok()?;
                let draft = opt_bool(object, "draft").ok()?;
                let wip = opt_bool(object, "work_in_progress").ok()?;
                let full = match object.get("references") {
                    None | Some(Value::Null) => None,
                    Some(Value::Object(references)) => opt_str(references, "full").ok()?,
                    Some(_) => return None,
                };
                let repository = trimmed(full.and_then(|f| f.split('!').next()))?;
                let title = trimmed(Some(title))?;
                let url = trimmed(Some(web_url))?;
                if iid <= 0 {
                    return None;
                }
                let state = match state.map(|s| s.trim().to_lowercase()).as_deref() {
                    Some("merged") => "merged",
                    Some("closed") => "closed",
                    _ => "open",
                };
                Some(json!({
                    "repository": repository,
                    "number": iid,
                    "title": title,
                    "url": url,
                    "state": state,
                    "isDraft": draft.or(wip).unwrap_or(false),
                    "closesIssue": closes_issue,
                }))
            })
            .collect(),
    )
}

/// A REST award: `(id, name, username)`.
type Award = (i64, Option<String>, Option<String>);

fn award(value: &Value) -> Option<Award> {
    let object = value.as_object()?;
    let id = req_int(object, "id")?;
    let name = opt_str(object, "name").ok()?.map(str::to_owned);
    let username = match object.get("user") {
        None | Some(Value::Null) => None,
        Some(Value::Object(user)) => opt_str(user, "username").ok()?.map(str::to_owned),
        Some(_) => return None,
    };
    Some((id, name, username))
}

/// `toReactions` over `(name, username)` pairs.
fn to_reactions<'a>(
    awards: impl IntoIterator<Item = (Option<&'a str>, Option<&'a str>)>,
    viewer: Option<&str>,
) -> Vec<Value> {
    let viewer = viewer.map(str::to_lowercase);
    let mut groups: Vec<(&'static str, u64, Vec<String>, bool)> = Vec::new();
    for (name, username) in awards {
        let award_name = trimmed(name).map(|n| n.to_lowercase()).unwrap_or_default();
        let Some((content, _)) = AWARDS.iter().find(|(_, n)| *n == award_name) else {
            continue;
        };
        let Some(username) = trimmed(username) else {
            continue;
        };
        let index = match groups.iter().position(|(c, ..)| c == content) {
            Some(index) => index,
            None => {
                groups.push((content, 0, Vec::new(), false));
                groups.len() - 1
            }
        };
        let group = &mut groups[index];
        group.1 += 1;
        if viewer.as_deref() == Some(username.to_lowercase().as_str()) {
            group.3 = true;
        } else {
            group.2.push(username);
        }
    }
    groups
        .into_iter()
        .map(|(content, count, actors, viewer)| {
            json!({"content": content, "count": count, "actors": actors, "viewerHasReacted": viewer})
        })
        .collect()
}

struct AwardPage {
    by_note: Vec<(String, Vec<Value>)>,
    next_cursor: Option<String>,
}

impl AwardPage {
    fn reactions(page: Option<&AwardPage>, note: &str) -> Vec<Value> {
        page.and_then(|p| p.by_note.iter().find(|(id, _)| id == note))
            .map(|(_, r)| r.clone())
            .unwrap_or_default()
    }
}

/// `{nodes: [{name, user: {username}}]}` as `(name, username)` pairs.
fn award_nodes(value: Option<&Value>) -> Option<Vec<(Option<&str>, Option<&str>)>> {
    let nodes = match value {
        None | Some(Value::Null) => return Some(Vec::new()),
        Some(Value::Object(o)) => match o.get("nodes") {
            None | Some(Value::Null) => return Some(Vec::new()),
            Some(Value::Array(nodes)) => nodes,
            Some(_) => return None,
        },
        Some(_) => return None,
    };
    let mut pairs = Vec::new();
    for node in nodes {
        let Value::Object(node) = node else {
            if node.is_null() {
                pairs.push((None, None));
                continue;
            }
            return None;
        };
        let name = opt_str(node, "name").ok()?;
        let username = match node.get("user") {
            None | Some(Value::Null) => None,
            Some(Value::Object(user)) => opt_str(user, "username").ok()?,
            Some(_) => return None,
        };
        pairs.push((name, username));
    }
    Some(pairs)
}

/// `decodeAwardEmojiJson` for an issue's notes.
fn decode_award_page(raw: &str) -> Option<AwardPage> {
    let value = json(raw)?;
    let data = value.get("data")?.as_object()?;
    let viewer = match data.get("currentUser") {
        None | Some(Value::Null) => None,
        Some(Value::Object(user)) => trimmed(opt_str(user, "username").ok()?),
        Some(_) => return None,
    };
    let project = data.get("project")?;
    let issue = match project {
        Value::Null => None,
        Value::Object(project) => match project.get("mergeRequest")? {
            Value::Null => None,
            Value::Object(issue) => Some(issue),
            _ => return None,
        },
        _ => return None,
    };
    let notes = match issue.and_then(|i| i.get("notes")) {
        None | Some(Value::Null) => None,
        Some(Value::Object(notes)) => Some(notes),
        Some(_) => return None,
    };
    let mut by_note = Vec::new();
    if let Some(notes) = notes {
        for node in notes.get("nodes")?.as_array()? {
            let Value::Object(node) = node else {
                if node.is_null() {
                    continue;
                }
                return None;
            };
            let gid = opt_str(node, "id").ok()?;
            let awards = award_nodes(node.get("awardEmoji"))?;
            let id = trimmed(gid)
                .and_then(|g| g.rsplit('/').next().map(str::to_owned))
                .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()));
            let Some(id) = id else { continue };
            let reactions = to_reactions(awards, viewer.as_deref());
            if !reactions.is_empty() {
                by_note.push((id, reactions));
            }
        }
    }
    let page_info = notes
        .and_then(|n| n.get("pageInfo"))
        .and_then(Value::as_object);
    let next_cursor = page_info
        .filter(|p| p.get("hasNextPage") == Some(&Value::Bool(true)))
        .and_then(|p| trimmed(p.get("endCursor").and_then(Value::as_str)));
    Some(AwardPage {
        by_note,
        next_cursor,
    })
}

// ----- reads -----

/// `query`: `key=value` pairs, each value URI-encoded.
fn query(params: &[(&str, String)]) -> String {
    params
        .iter()
        .map(|(key, value)| format!("{key}={}", encode_uri_component(value)))
        .collect::<Vec<_>>()
        .join("&")
}

fn project_path(scope: &str) -> String {
    encode_uri_component(scope.trim())
}

fn paged(path: &str, page: u64) -> String {
    format!(
        "{path}?{}",
        query(&[
            ("per_page", PAGE_SIZE.to_string()),
            ("page", page.to_string())
        ])
    )
}

fn is_positive_int(text: &str) -> bool {
    !text.is_empty() && !text.starts_with('0') && text.bytes().all(|b| b.is_ascii_digit())
}

/// The issue as REST addresses it, or a not-found for a key that names no iid.
fn issue_path(target: &Target, operation: &str) -> TrackerResult<(u64, String)> {
    if !is_positive_int(&target.key) {
        return Err(not_found(operation));
    }
    let number: u64 = target.key.parse().map_err(|_| not_found(operation))?;
    Ok((
        number,
        format!("projects/{}/issues/{number}", project_path(&target.scope)),
    ))
}

/// The signed-in account; an answer naming nobody is a failure.
async fn viewer(target: &Target, operation: &str) -> TrackerResult<String> {
    read(target, Call::get(operation, "user".into()), viewer_login)
        .await?
        .ok_or_else(|| {
            refused(
                operation,
                "GitLab returned no username for the signed-in account.",
            )
        })
}

/// GitLab writes assignees by numeric id; a kept assignee named by username is looked up.
async fn assignee_ids(
    target: &Target,
    operation: &str,
    assignees: &[String],
) -> TrackerResult<Vec<u64>> {
    let mut ids = Vec::new();
    for assignee in assignees {
        if is_positive_int(assignee)
            && let Ok(id) = assignee.parse::<u64>()
        {
            ids.push(id);
            continue;
        }
        let found = read(
            target,
            Call::get(
                operation,
                format!("users?{}", query(&[("username", assignee.clone())])),
            ),
            |raw| {
                Some(
                    json_list(raw)?
                        .iter()
                        .filter_map(|entry| user(entry)?.id)
                        .collect::<Vec<_>>(),
                )
            },
        )
        .await?;
        match found.first() {
            Some(id) => ids.push(u64::try_from(*id).unwrap_or_default()),
            None => {
                return Err(refused(
                    operation,
                    format!("GitLab has no user named {assignee}."),
                ));
            }
        }
    }
    Ok(ids)
}

async fn notes_page(
    target: &Target,
    path: &str,
    page: u64,
    operation: &str,
    only_activity: bool,
) -> TrackerResult<Notes> {
    let mut params = vec![
        ("per_page", PAGE_SIZE.to_string()),
        ("page", page.to_string()),
        ("order_by", "created_at".to_owned()),
        ("sort", "asc".to_owned()),
    ];
    if only_activity {
        params.push(("activity_filter", "only_activity".to_owned()));
    }
    let call = Call {
        include_headers: true,
        ..Call::get(operation, format!("{path}/notes?{}", query(&params)))
    };
    read(target, call, |raw| {
        let (body, next_page) = split_paged_response(raw);
        let (comments, events, raw_count) = decode_notes(body)?;
        let next = match next_page {
            None if (raw_count as u64) < PAGE_SIZE => None,
            None => Some(page + 1),
            Some(next) => next,
        };
        Some(Notes {
            comments,
            events,
            next_cursor: next.map(|n| n.to_string()),
        })
    })
    .await
}

/// Every system note, wherever it falls among the comments, for the issue's timeline.
async fn activity(target: &Target, path: &str) -> TrackerResult<Vec<Value>> {
    let mut events = Vec::new();
    let mut page = 1;
    for _ in 0..MAX_ACTIVITY_PAGES {
        let notes = notes_page(target, path, page, "getIssue", true).await?;
        events.extend(notes.events);
        let Some(next) = notes.next_cursor else { break };
        page = next.parse().unwrap_or(page + 1);
    }
    Ok(events)
}

/// Awards on the issue's notes; GitLab before 16.1 has none, and comments then load without.
async fn awards(
    target: &Target,
    number: u64,
    operation: &str,
    cursor: Option<&str>,
) -> TrackerResult<Option<AwardPage>> {
    let body = json!({
        "query": ISSUE_AWARD_EMOJI_GRAPHQL_QUERY,
        "variables": {
            "fullPath": target.scope.trim(),
            "iid": number.to_string(),
            "cursor": cursor,
        },
    });
    match read(
        target,
        Call::send(operation, "graphql".into(), "POST", Some(body)),
        decode_award_page,
    )
    .await
    {
        Ok(page) => Ok(Some(page)),
        Err(error) if error.reason == "failed" => Ok(None),
        Err(error) => Err(error),
    }
}

async fn linked(target: &Target, path: &str, endpoint: &str) -> TrackerResult<Vec<Value>> {
    let closes = endpoint == "closed_by";
    read(
        target,
        Call::get("getIssue", paged(&format!("{path}/{endpoint}"), 1)),
        |raw| decode_linked_merge_requests(raw, closes),
    )
    .await
}

fn comments_cursor(notes_next: Option<String>, awards_next: Option<String>) -> Value {
    match (notes_next, awards_next) {
        (None, _) => Value::Null,
        (Some(notes), None) => json!(notes),
        (Some(notes), Some(awards)) => json!(format!("{notes}:{awards}")),
    }
}

fn with_reactions(comments: Vec<Value>, page: Option<&AwardPage>) -> Vec<Value> {
    comments
        .into_iter()
        .map(|mut comment| {
            let id = comment["id"].as_str().unwrap_or_default().to_owned();
            comment["reactions"] = json!(AwardPage::reactions(page, &id));
            comment
        })
        .collect()
}

// ----- the tracker -----

pub async fn get_viewer(_api: &Api, target: &Target) -> TrackerResult<String> {
    viewer(target, "getViewer").await
}

pub async fn list_issues(_api: &Api, target: &Target, input: &ListInput) -> TrackerResult {
    let page = match &input.cursor {
        None => 1,
        Some(cursor) if cursor.len() <= 7 && is_positive_int(cursor) => cursor.parse().unwrap_or(1),
        Some(_) => {
            return Err(refused(
                "listIssues",
                "The cursor was not one GitLab handed out.",
            ));
        }
    };
    let per_page = input.limit.clamp(1, PAGE_SIZE);
    let text = input.query.as_deref().map(str::trim).unwrap_or_default();
    let viewer = input.viewer.clone().unwrap_or_default();
    let also_assigned_to = (input.involvement == "assigned" && input.assignee.is_some())
        .then(|| viewer.to_lowercase());
    let mut params = vec![(
        "state",
        if input.state == "open" {
            "opened".to_owned()
        } else {
            input.state.clone()
        },
    )];
    match input.involvement.as_str() {
        "authored" => params.push(("author_username", viewer.clone())),
        // A named assignee takes the one assignee parameter GitLab reads; the viewer is kept by
        // dropping rows.
        "assigned" if input.assignee.is_none() => {
            params.push(("assignee_username", viewer.clone()));
        }
        _ => {}
    }
    if !text.is_empty() {
        params.push(("search", text.to_owned()));
    }
    if !input.labels.is_empty() {
        params.push(("labels", input.labels.join(",")));
    }
    if let Some(assignee) = &input.assignee {
        params.push(("assignee_username", assignee.clone()));
    }
    params.extend([
        (
            "order_by",
            if input.sort == "created" {
                "created_at"
            } else {
                "updated_at"
            }
            .to_owned(),
        ),
        ("sort", "desc".to_owned()),
        ("with_labels_details", "true".to_owned()),
        ("per_page", per_page.to_string()),
        ("page", page.to_string()),
    ]);
    let path = format!(
        "projects/{}/issues?{}",
        project_path(&target.scope),
        query(&params)
    );
    let (items, raw_count) = read(target, Call::get("listIssues", path), |raw| {
        let rows = json_list(raw)?;
        let items: Vec<Value> = rows
            .iter()
            .filter_map(|r| issue(r).map(|(s, _)| s))
            .collect();
        Some((items, rows.len()))
    })
    .await?;
    let items: Vec<Value> = match &also_assigned_to {
        None => items,
        Some(login) => items
            .into_iter()
            .filter(|issue| {
                issue["assignees"].as_array().is_some_and(|assignees| {
                    assignees
                        .iter()
                        .any(|a| a["login"].as_str().unwrap_or_default().to_lowercase() == *login)
                })
            })
            .collect(),
    };
    Ok(json!({
        "items": items,
        "nextCursor": if (raw_count as u64) < per_page { Value::Null } else { json!((page + 1).to_string()) },
    }))
}

/// Runs `read` once `gate` has a permit for it.
async fn gated<T>(gate: &tokio::sync::Semaphore, read: impl Future<Output = T>) -> T {
    let _permit = gate.acquire().await.expect("gate stays open");
    read.await
}

pub async fn get_issue(_api: &Api, target: &Target) -> TrackerResult {
    let (number, path) = issue_path(target, "getIssue")?;
    let detail_path = format!(
        "projects/{}/issues?{}",
        project_path(&target.scope),
        query(&[
            ("iids[]", number.to_string()),
            ("with_labels_details", "true".to_owned()),
            ("per_page", "1".to_owned()),
        ])
    );
    let issue_read = async {
        read(target, Call::get("getIssue", detail_path), |raw| {
            let rows = json_list(raw)?;
            let decoded = rows.iter().map(issue).collect::<Option<Vec<_>>>()?;
            Some(decoded.into_iter().next())
        })
        .await?
        .ok_or_else(|| not_found("getIssue"))
    };
    let label_events = read(
        target,
        Call::get(
            "getIssue",
            paged(&format!("{path}/resource_label_events"), 1),
        ),
        decode_label_events,
    );
    let issue_awards = read(
        target,
        Call::get("getIssue", paged(&format!("{path}/award_emoji"), 1)),
        |raw| Some(json_list(raw)?.iter().filter_map(award).collect::<Vec<_>>()),
    );
    // `Effect.all(..., { concurrency: 4 })`: reads start in order, four at a time, and the first
    // failure ends the rest, so a missing issue never starts the later reads. The fair semaphore
    // hands permits out in the order `try_join!` first polls the reads.
    let gate = tokio::sync::Semaphore::new(4);
    let (
        (summary, body),
        viewer_login,
        notes,
        system_events,
        label_events,
        closing,
        related,
        award_page,
        issue_awards,
    ) = tokio::try_join!(
        gated(&gate, issue_read),
        gated(&gate, viewer(target, "getIssue")),
        gated(&gate, notes_page(target, &path, 1, "getIssue", false)),
        gated(&gate, activity(target, &path)),
        gated(&gate, label_events),
        gated(&gate, linked(target, &path, "closed_by")),
        gated(&gate, linked(target, &path, "related_merge_requests")),
        gated(&gate, awards(target, number, "getIssue", None)),
        gated(&gate, issue_awards),
    )?;
    let url = summary["url"].as_str().unwrap_or_default().to_owned();
    let mut events: Vec<Value> = system_events
        .into_iter()
        .map(|event| with_mention_reference(event, &url, &target.scope))
        .chain(label_events)
        .collect();
    events.sort_by(|left, right| {
        left["createdAt"]
            .as_str()
            .unwrap_or_default()
            .cmp(right["createdAt"].as_str().unwrap_or_default())
    });
    let link_key = |link: &Value| {
        format!(
            "{}!{}",
            link["repository"].as_str().unwrap_or_default(),
            link["number"]
        )
    };
    let closing_keys: Vec<String> = closing.iter().map(link_key).collect();
    // A merge request that closes the issue outranks its sighting as a mere mention.
    let linked_pull_requests: Vec<Value> = closing
        .iter()
        .cloned()
        .chain(
            related
                .into_iter()
                .filter(|link| !closing_keys.contains(&link_key(link))),
        )
        .collect();
    let mut detail = summary;
    detail["body"] = json!(body);
    detail["viewer"] = json!(viewer_login);
    detail["viewerPermissions"] = viewer_permissions();
    detail["states"] = issue_states();
    detail["reactions"] = json!(to_reactions(
        issue_awards
            .iter()
            .map(|(_, name, username)| (name.as_deref(), username.as_deref())),
        Some(&viewer_login),
    ));
    detail["comments"] = json!(with_reactions(notes.comments, award_page.as_ref()));
    detail["commentsCursor"] = comments_cursor(
        notes.next_cursor,
        award_page.as_ref().and_then(|p| p.next_cursor.clone()),
    );
    detail["events"] = json!(events);
    detail["linkedPullRequests"] = json!(linked_pull_requests);
    Ok(detail)
}

/// A comments cursor: the next REST page of notes and, after a colon, GraphQL's awards cursor.
fn parse_comments_cursor(cursor: &str) -> Option<(u64, Option<&str>)> {
    let (page, awards) = match cursor.split_once(':') {
        Some((page, awards)) => (page, Some(awards)),
        None => (cursor, None),
    };
    if page.len() > 7 || !is_positive_int(page) {
        return None;
    }
    if let Some(awards) = awards {
        let length = awards.encode_utf16().count();
        if !(1..=512).contains(&length) || awards.contains(['\n', '\r', '\u{2028}', '\u{2029}']) {
            return None;
        }
    }
    Some((page.parse().ok()?, awards))
}

pub async fn get_comments(_api: &Api, target: &Target, cursor: &str) -> TrackerResult {
    let Some((page, awards_cursor)) = parse_comments_cursor(cursor) else {
        return Err(refused(
            "getComments",
            "The cursor was not one GitLab handed out.",
        ));
    };
    let (number, path) = issue_path(target, "getComments")?;
    let award_read = async {
        // Without its awards cursor a later page's awards cannot be found.
        if awards_cursor.is_none() && page > 1 {
            Ok(None)
        } else {
            awards(target, number, "getComments", awards_cursor).await
        }
    };
    let (notes, award_page) = tokio::try_join!(
        notes_page(target, &path, page, "getComments", false),
        award_read,
    )?;
    Ok(json!({
        "comments": with_reactions(notes.comments, award_page.as_ref()),
        "nextCursor": comments_cursor(notes.next_cursor, award_page.and_then(|p| p.next_cursor)),
    }))
}

pub async fn create(
    _api: &Api,
    target: &Target,
    title: &str,
    body: &str,
    labels: &[String],
    assignees: &[String],
) -> TrackerResult {
    let ids = assignee_ids(target, "create", assignees).await?;
    let request = json!({
        "title": title,
        "description": body,
        "labels": labels.join(","),
        "assignee_ids": ids,
    });
    let (number, url) = read(
        target,
        Call::send(
            "create",
            format!("projects/{}/issues", project_path(&target.scope)),
            "POST",
            Some(request),
        ),
        |raw| {
            let value = json(raw)?;
            let (summary, _) = issue(&value)?;
            Some((summary["key"].as_str()?.to_owned(), summary["url"].clone()))
        },
    )
    .await?;
    Ok(json!({"key": number, "displayKey": format!("#{number}"), "url": url}))
}

pub async fn comment(_api: &Api, target: &Target, body: &str) -> TrackerResult<()> {
    let (_, path) = issue_path(target, "comment")?;
    write(
        target,
        Call::send(
            "comment",
            format!("{path}/notes"),
            "POST",
            Some(json!({"body": body})),
        ),
    )
    .await
}

pub async fn update(_api: &Api, target: &Target, input: &UpdateInput) -> TrackerResult<()> {
    let (_, path) = issue_path(target, "update")?;
    let ids = match &input.assignees {
        None => None,
        Some(assignees) => Some(assignee_ids(target, "update", assignees).await?),
    };
    let mut body = Map::new();
    if let Some(title) = &input.title {
        body.insert("title".into(), json!(title));
    }
    if let Some(description) = &input.body {
        body.insert("description".into(), json!(description));
    }
    if let Some(labels) = &input.labels {
        body.insert("labels".into(), json!(labels.join(",")));
    }
    if let Some(ids) = ids {
        body.insert("assignee_ids".into(), json!(ids));
    }
    write(
        target,
        Call::send("update", path, "PUT", Some(Value::Object(body))),
    )
    .await
}

pub async fn set_state(_api: &Api, target: &Target, state: &str) -> TrackerResult<()> {
    let event = match state {
        "Open" => "reopen",
        "Closed" => "close",
        _ => {
            return Err(refused(
                "setState",
                format!("A GitLab issue has no \"{state}\" state."),
            ));
        }
    };
    let (_, path) = issue_path(target, "setState")?;
    write(
        target,
        Call::send("setState", path, "PUT", Some(json!({"state_event": event}))),
    )
    .await
}

pub async fn set_reaction(
    _api: &Api,
    target: &Target,
    subject_id: Option<&str>,
    content: &str,
    reacted: bool,
) -> TrackerResult<()> {
    let (_, path) = issue_path(target, "setReaction")?;
    if subject_id.is_some_and(|id| !is_positive_int(id)) {
        return Err(refused(
            "setReaction",
            "The comment id names no GitLab note.",
        ));
    }
    let subject = match subject_id {
        None => format!("{path}/award_emoji"),
        Some(id) => format!("{path}/notes/{id}/award_emoji"),
    };
    let name = AWARDS
        .iter()
        .find(|(c, _)| *c == content)
        .map_or("", |(_, n)| n);
    if reacted {
        return write(
            target,
            Call::send(
                "setReaction",
                format!("{subject}?{}", query(&[("name", name.to_owned())])),
                "POST",
                None,
            ),
        )
        .await;
    }
    // GitLab deletes an award by its id, so the reader's own award of that name is looked up.
    // Nothing to delete is success.
    let login = viewer(target, "setReaction").await?;
    let mut page = 1;
    loop {
        let (own, empty) = read(
            target,
            Call::get("setReaction", paged(&subject, page)),
            |raw| {
                let rows = json_list(raw)?;
                let own = rows
                    .iter()
                    .filter_map(award)
                    .find(|(_, award_name, username)| {
                        trimmed(award_name.as_deref())
                            .map(|n| n.to_lowercase())
                            .as_deref()
                            == Some(name)
                            && trimmed(username.as_deref()).as_deref() == Some(login.as_str())
                    });
                Some((own.map(|(id, ..)| id), rows.is_empty()))
            },
        )
        .await?;
        if let Some(id) = own {
            return write(
                target,
                Call::send("setReaction", format!("{subject}/{id}"), "DELETE", None),
            )
            .await;
        }
        // An empty raw page establishes exhaustion even when the host caps page size.
        if empty {
            return Ok(());
        }
        page += 1;
    }
}

pub async fn list_templates(_api: &Api, target: &Target) -> TrackerResult {
    let base = format!("projects/{}/templates/issues", project_path(&target.scope));
    let entries = read(target, Call::get("listTemplates", base.clone()), |raw| {
        Some(
            json_list(raw)?
                .iter()
                .filter_map(|entry| {
                    let object = entry.as_object()?;
                    let key = req_str(object, "key")?;
                    let name = opt_str(object, "name").ok()?;
                    let key = trimmed(Some(key))?;
                    let name = trimmed(name).unwrap_or_else(|| key.clone());
                    Some((key, name))
                })
                .collect::<Vec<_>>(),
        )
    })
    .await?;
    let reads = entries.iter().take(TEMPLATE_LIMIT).map(|(key, name)| {
        let path = format!("{base}/{}", encode_uri_component(key));
        async move {
            read(target, Call::get("listTemplates", path), |raw| {
                let value = json(raw)?;
                let content = opt_str(value.as_object()?, "content").ok()?;
                Some(json!({
                    "key": key,
                    "name": name,
                    "about": "",
                    "title": "",
                    "body": content.unwrap_or_default(),
                    "labels": [],
                    "assignees": [],
                }))
            })
            .await
        }
    });
    let templates = futures_util::future::try_join_all(reads).await?;
    // GitLab has no switch that forbids an issue filed from nothing.
    Ok(json!({"templates": templates, "blankIssuesEnabled": true}))
}

pub async fn list_candidates(_api: &Api, target: &Target) -> TrackerResult {
    let scope = project_path(&target.scope);
    let (labels, assignees) = tokio::try_join!(
        read(
            target,
            Call::get(
                "listCandidates",
                paged(&format!("projects/{scope}/labels"), 1)
            ),
            |raw| {
                Some(
                    json_list(raw)?
                        .iter()
                        .filter_map(|entry| {
                            let object = entry.as_object()?;
                            let name = req_str(object, "name")?;
                            let color = opt_str(object, "color").ok()?;
                            let description = opt_str(object, "description").ok()?;
                            Some(json!({
                                "name": trimmed(Some(name))?,
                                "color": trimmed(color),
                                "description": description,
                            }))
                        })
                        .collect::<Vec<_>>(),
                )
            },
        ),
        read(
            target,
            Call::get(
                "listCandidates",
                paged(&format!("projects/{scope}/members/all"), 1),
            ),
            |raw| {
                Some(
                    json_list(raw)?
                        .iter()
                        .filter_map(|entry| {
                            let user = user(entry)?;
                            let id = user.id?;
                            let mut actor = actor(Some(&user));
                            if actor.is_null() {
                                return None;
                            }
                            actor["id"] = json!(id.to_string());
                            Some(actor)
                        })
                        .collect::<Vec<_>>(),
                )
            },
        ),
    )?;
    let truncated = labels.len() as u64 >= PAGE_SIZE || assignees.len() as u64 >= PAGE_SIZE;
    Ok(json!({"labels": labels, "assignees": assignees, "truncated": truncated}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_system_notes_like_node() {
        assert_eq!(
            system_event("changed title from **a{-b-}** to **a{+c+}**"),
            Some(("renamed", Some("ac".into())))
        );
        assert_eq!(
            system_event(
                r#"<p>changed title from <code class="idiff">a</code> to <code class="idiff">x &amp; <span>y</span></code></p>"#
            ),
            Some(("renamed", Some("x & y".into())))
        );
        assert_eq!(
            system_event("assigned to @alice"),
            Some(("assigned", Some("alice".into())))
        );
        let event = with_mention_reference(
            json!({"kind": "referenced", "detail": "merge request other!12"}),
            "https://gitlab.com/group/project/-/issues/3",
            "group/project",
        );
        assert_eq!(
            event["reference"]["url"],
            "https://gitlab.com/group/other/-/merge_requests/12"
        );
    }

    #[test]
    fn splits_paged_responses() {
        let (body, next) = split_paged_response("HTTP/2 200\r\nX-Next-Page: 3\r\n\r\n[]");
        assert_eq!((body, next), ("[]", Some(Some(3))));
        let (_, next) = split_paged_response("HTTP/2 200\r\nx-next-page: \r\n\r\n[]");
        assert_eq!(next, Some(None));
    }
}
