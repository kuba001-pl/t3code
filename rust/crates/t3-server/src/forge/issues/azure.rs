//! Azure DevOps work items as an issue tracker, over `az` (`AzureDevOpsIssueTracker`). Work items
//! belong to a project, so the scope is `organization/project` and every call names the
//! organization. Listing is a WIQL query paged by a `(date, id)` keyset cursor.

use std::collections::HashMap;
use std::io::Write as _;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use futures_util::FutureExt as _;
use futures_util::stream::{self, StreamExt as _};
use regex::Regex;
use serde_json::{Map, Value, json};

use super::tracker::{Api, ListInput, Target, TrackerError, TrackerResult, UpdateInput};
use crate::forge::remote::encode_uri_component;
use crate::vcs::process::{self, VcsError};

const KIND: &str = "azure-devops";
const REST_API_VERSION: &str = "7.1";
const PAGE_SIZE: u64 = 100;
const CLOSED_STATES_TTL: Duration = Duration::from_secs(10 * 60);
/// Updates are read a page per `az` process, oldest first, so a long history is bounded.
const UPDATE_PAGE_LIMIT: u64 = 5;
/// Linked pull requests are read one `az` process each, so a work item's links are bounded.
const LINKED_PULL_REQUEST_LIMIT: usize = 10;
/// Endpoint security that scans each file `az` opens can make it take a minute to start.
const TIMEOUT_MS: u64 = 120_000;
const CREATE_TYPES: [&str; 5] = ["Issue", "Bug", "Task", "User Story", "Product Backlog Item"];
const LIST_FIELDS: [&str; 11] = [
    "System.Id",
    "System.Title",
    "System.State",
    "System.CreatedDate",
    "System.ChangedDate",
    "System.CreatedBy",
    "System.AssignedTo",
    "System.CommentCount",
    "System.Tags",
    "System.TeamProject",
    "Microsoft.VSTS.Common.ClosedDate",
];
const STOCK_CLOSED_STATES: [&str; 5] = ["closed", "done", "removed", "resolved", "completed"];
const FINISHED_CATEGORIES: [&str; 3] = ["Resolved", "Completed", "Removed"];
const STOCK_STATES: [(&str, &str); 8] = [
    ("open", "New"),
    ("open", "To Do"),
    ("open", "Active"),
    ("open", "Doing"),
    ("closed", "Resolved"),
    ("closed", "Done"),
    ("closed", "Closed"),
    ("closed", "Removed"),
];
/// Azure names comment reactions after its own icons.
const REACTIONS: [(&str, &str); 6] = [
    ("like", "thumbs-up"),
    ("dislike", "thumbs-down"),
    ("heart", "heart"),
    ("hooray", "hooray"),
    ("smile", "laugh"),
    ("confused", "confused"),
];

pub fn capabilities() -> Value {
    json!({
        "create": true,
        "edit": true,
        "comment": true,
        "labels": true,
        "assignees": true,
        "reactions": true,
        "templates": false,
        "linkedPullRequests": true,
        "events": true,
        "search": true,
    })
}

/// Everything granted: Azure states no permission anywhere `az boards` reaches.
fn viewer_permissions() -> Value {
    json!({"setState": true, "comment": true, "edit": true, "labels": true, "assignees": true})
}

// ----- scope -----

/// `decodeUrlPathSegment`: `decodeURIComponent`, or the segment as written when malformed.
fn decode_segment(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = segment
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok());
            let Some(byte) = hex else {
                return segment.to_owned();
            };
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| segment.to_owned())
}

/// The definition's `issueScope`: `organization/project` out of `organization/project/_git/repo`.
pub fn issue_scope(identity: &Value) -> Option<String> {
    let segments: Vec<String> = identity["displayName"]
        .as_str()
        .unwrap_or_default()
        .split('/')
        .filter(|p| !p.is_empty())
        .map(decode_segment)
        .collect();
    let at = segments.iter().position(|s| s == "_git");
    if at == Some(2) {
        return Some(segments[..2].join("/"));
    }
    let repository = segments.get(at.map_or(0, |a| a + 1))?;
    if !matches!(at, Some(0 | 1)) {
        return None;
    }
    let host = identity["canonicalKey"]
        .as_str()
        .and_then(|k| k.split('/').next())
        .unwrap_or_default()
        .to_lowercase();
    let legacy = host.ends_with(".visualstudio.com");
    let first = segments.first().map(String::as_str).unwrap_or_default();
    if at == Some(0) {
        return legacy.then(|| repository.clone());
    }
    if host == "dev.azure.com" {
        return Some(format!("{first}/{repository}"));
    }
    if !legacy {
        return None;
    }
    Some(if first.eq_ignore_ascii_case("defaultcollection") {
        repository.clone()
    } else {
        first.to_owned()
    })
}

#[derive(Clone)]
struct Scope {
    organization: String,
    project: String,
}

fn parse_scope(host: &str, scope: &str) -> Option<Scope> {
    let parts: Vec<&str> = scope
        .split('/')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    // `az` replaces a value starting with `@` by the contents of that local file.
    if parts.iter().any(|p| p.starts_with('@')) {
        return None;
    }
    if host.to_lowercase().ends_with(".visualstudio.com") {
        if parts.len() == 1 || parts.len() == 2 {
            return Some(Scope {
                organization: format!("https://{host}"),
                project: parts[parts.len() - 1].to_owned(),
            });
        }
        return None;
    }
    if parts.len() != 2 {
        return None;
    }
    Some(Scope {
        organization: format!("https://{host}/{}", encode_uri_component(parts[0])),
        project: parts[1].to_owned(),
    })
}

fn is_id(text: &str) -> bool {
    static ID: OnceLock<Regex> = OnceLock::new();
    ID.get_or_init(|| Regex::new(r"^[1-9]\d{0,9}$").expect("valid"))
        .is_match(text)
}

fn scoped(operation: &str, target: &Target) -> TrackerResult<Scope> {
    parse_scope(&target.host, &target.scope).ok_or_else(|| {
        refused(
            operation,
            "An Azure DevOps scope is named `organization/project`.",
        )
    })
}

/// The work item as `az` addresses it, or a not-found for a key that names no id.
fn work_item_target(operation: &str, target: &Target) -> TrackerResult<(Scope, u64)> {
    let scope = scoped(operation, target)?;
    if !is_id(&target.key) {
        return Err(not_found(operation));
    }
    Ok((scope, target.key.parse().unwrap_or_default()))
}

/// WIQL string literals are single-quoted and escape a quote by doubling it.
fn quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

// ----- failures -----

/// `classifyAzFailure`.
fn classify_az_failure(stderr: &str) -> Option<&'static str> {
    static LOGIN: OnceLock<Regex> = OnceLock::new();
    let normalized = stderr.to_lowercase();
    if normalized.contains("az devops login")
        || LOGIN
            .get_or_init(|| Regex::new(r"please run '?az login'?").expect("valid"))
            .is_match(&normalized)
    {
        return Some("authentication");
    }
    if normalized.contains("tf400733") {
        return Some("rate-limited");
    }
    (normalized.contains("pull request")
        && (normalized.contains("not found") || normalized.contains("does not exist")))
    .then_some("not-found")
}

/// `AzureDevOpsCommandFailedError.fromVcsError` as the tracker's failure.
fn cli_failure(operation: &str, error: &VcsError) -> TrackerError {
    let (tag, reason, detail) = match (error.tag(), error.fields["failureKind"].as_str()) {
        ("VcsProcessSpawnError", _) => (
            "AzureDevOpsCliUnavailableError",
            "missing-tool",
            "Azure CLI (`az`) with the Azure DevOps extension is required but not available on PATH.",
        ),
        ("VcsProcessExitError", Some("authentication")) => (
            "AzureDevOpsCliAuthenticationError",
            "unauthenticated",
            "Azure DevOps CLI is not authenticated. Run `az devops login` and retry.",
        ),
        ("VcsProcessExitError", Some("rate-limited")) => (
            "AzureDevOpsCliRateLimitError",
            "rate-limited",
            "Azure DevOps API rate limit exceeded.",
        ),
        ("VcsProcessExitError", Some("not-found")) => (
            "AzureDevOpsPullRequestNotFoundError",
            "not-found",
            "Pull request not found. Check the PR number or URL and try again.",
        ),
        _ => (
            "AzureDevOpsCommandFailedError",
            "failed",
            "Azure DevOps CLI command failed.",
        ),
    };
    TrackerError::new(KIND, operation, reason, detail).with_cause(json!({
        "name": tag,
        "message": format!("Azure DevOps CLI failed in execute: {detail}"),
        "cause": error.as_defect(),
    }))
}

fn refused(operation: &str, detail: impl Into<String>) -> TrackerError {
    TrackerError::new(KIND, operation, "failed", detail)
}

/// `unreadable(operation, cause)`, the cause being the decode's `Cause` of a `SchemaError`.
fn unreadable(operation: &str, message: &str) -> TrackerError {
    refused(
        operation,
        format!("Azure DevOps returned an unreadable {operation} response."),
    )
    .with_cause(json!({
        "_id": "Cause",
        "reasons": [{"_tag": "Fail", "error": {"_tag": "SchemaError", "message": message}}],
    }))
}

fn not_found(operation: &str) -> TrackerError {
    TrackerError::new(
        KIND,
        operation,
        "not-found",
        "Azure DevOps could not find the requested work item.",
    )
}

/// The first schema issue Effect reports for a refused payload, as far as these decoders go.
fn decode_failure(raw: &str) -> String {
    match serde_json::from_str::<Value>(raw) {
        Err(_) => "Expected a valid JSON string".to_owned(),
        Ok(Value::Object(_)) => "Expected a valid response".to_owned(),
        Ok(_) => "Expected object".to_owned(),
    }
}

// ----- az -----

fn json_args(mut args: Vec<String>) -> Vec<String> {
    args.extend(["--only-show-errors", "--output", "json"].map(String::from));
    args
}

/// `AzureDevOpsCli.execute` with JSON output: stdout, trimmed.
async fn run(
    target: &Target,
    operation: &str,
    args: Vec<String>,
    stdin: Option<String>,
) -> TrackerResult<String> {
    let output = process::run(process::Run {
        operation: "AzureDevOpsCli.execute",
        command: "az",
        args: json_args(args),
        cwd: &target.cwd,
        stdin,
        timeout_ms: Some(TIMEOUT_MS),
        not_found_detail: Some("Pull request not found.".into()),
        classify: Some(classify_az_failure),
        ..Default::default()
    })
    .await
    .map_err(|error| cli_failure(operation, &error))?;
    Ok(output.stdout.trim().to_owned())
}

/// `executeAll`: every command runs, `concurrency` at a time, answered in order.
async fn run_all(
    target: &Target,
    operation: &str,
    commands: Vec<Vec<String>>,
    concurrency: usize,
) -> Vec<TrackerResult<String>> {
    stream::iter(commands)
        .map(|args| run(target, operation, args, None))
        .buffered(concurrency.max(1))
        .collect()
        .await
}

/// `--option=value` for free text; a value starting with `@` goes through stdin as `@-`.
fn text_option(option: &str, value: &str) -> (String, Option<String>) {
    if value.starts_with('@') {
        (format!("{option}=@-"), Some(value.to_owned()))
    } else {
        (format!("{option}={value}"), None)
    }
}

/// A `wit` REST route, addressed by resource and route parameters rather than by URL.
struct Invoke<'a> {
    scope: &'a Scope,
    resource: &'a str,
    route: Vec<String>,
    query: Vec<String>,
    method: Option<&'a str>,
    api_version: Option<&'a str>,
}

impl<'a> Invoke<'a> {
    fn new(scope: &'a Scope, resource: &'a str) -> Self {
        Self {
            scope,
            resource,
            route: Vec::new(),
            query: Vec::new(),
            method: None,
            api_version: None,
        }
    }

    fn args(&self) -> Vec<String> {
        let mut args: Vec<String> = [
            "devops",
            "invoke",
            "--detect",
            "false",
            "--organization",
            &self.scope.organization,
            "--area",
            "wit",
            "--resource",
            self.resource,
            "--api-version",
            self.api_version.unwrap_or(REST_API_VERSION),
            "--route-parameters",
        ]
        .map(String::from)
        .to_vec();
        args.push(format!("project={}", self.scope.project));
        args.extend(self.route.iter().cloned());
        if !self.query.is_empty() {
            args.push("--query-parameters".into());
            args.extend(self.query.iter().cloned());
        }
        if let Some(method) = self.method {
            args.extend(["--http-method".to_owned(), method.to_owned()]);
        }
        args
    }
}

/// A request with a body, which `az devops invoke` only takes from a file.
async fn invoke_with_body(
    target: &Target,
    operation: &str,
    mut args: Vec<String>,
    body: &Value,
) -> TrackerResult<String> {
    let unwritable = |error: std::io::Error| {
        refused(operation, "Could not write the Azure DevOps request body.").with_cause(json!({
            "name": "PlatformError",
            "message": error.to_string(),
        }))
    };
    let mut file = tempfile::Builder::new()
        .prefix("t3-azure-issue-")
        .tempfile()
        .map_err(unwritable)?;
    file.write_all(body.to_string().as_bytes())
        .and_then(|()| file.flush())
        .map_err(unwritable)?;
    args.extend([
        "--in-file".to_owned(),
        file.path().to_string_lossy().into_owned(),
        "--media-type".to_owned(),
        "application/json".to_owned(),
    ]);
    run(target, operation, args, None).await
}

// ----- workflow -----

#[derive(Clone)]
struct WorkItemType {
    name: String,
    is_disabled: bool,
    states: Vec<(String, String)>,
}

fn decode_types(raw: &str) -> Option<Vec<WorkItemType>> {
    let value: Value = serde_json::from_str(raw).ok()?;
    value["value"]
        .as_array()?
        .iter()
        .map(|row| {
            let states = match row.get("states") {
                None => Vec::new(),
                Some(states) => states
                    .as_array()?
                    .iter()
                    .map(|s| {
                        Some((
                            s["name"].as_str()?.to_owned(),
                            s["category"].as_str()?.to_owned(),
                        ))
                    })
                    .collect::<Option<_>>()?,
            };
            let is_disabled = match row.get("isDisabled") {
                None => false,
                Some(value) => value.as_bool()?,
            };
            Some(WorkItemType {
                name: row["name"].as_str()?.to_owned(),
                is_disabled,
                states,
            })
        })
        .collect()
}

async fn work_item_types(
    target: &Target,
    operation: &str,
    scope: &Scope,
) -> TrackerResult<Vec<WorkItemType>> {
    let mut args = Invoke::new(scope, "workitemtypes").args();
    // Form layouts can exceed the CLI output cap; only workflow metadata is needed.
    args.extend([
        "--query".to_owned(),
        "{value: value[].{name: name, isDisabled: isDisabled || `false`, states: (states || `[]`)[].{name: name, category: category}}}".to_owned(),
    ]);
    let raw = run(target, operation, args, None).await?;
    decode_types(&raw).ok_or_else(|| unreadable(operation, &decode_failure(&raw)))
}

/// Lowercased names of the states a project treats as finished, in first-seen order.
type ClosedStates = Vec<String>;

/// `closedStateNames`: custom processes name their own columns, so the category decides.
fn closed_state_names(types: &[WorkItemType]) -> ClosedStates {
    let mut names: ClosedStates = Vec::new();
    for (name, category) in types.iter().flat_map(|t| &t.states) {
        let lower = name.to_lowercase();
        if FINISHED_CATEGORIES.contains(&category.as_str()) && !names.contains(&lower) {
            names.push(lower);
        }
    }
    if names.is_empty() {
        STOCK_CLOSED_STATES.map(String::from).to_vec()
    } else {
        names
    }
}

fn closed_cache() -> &'static Mutex<HashMap<String, (Instant, ClosedStates)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (Instant, ClosedStates)>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// `listClosedStates`: each `az` call costs seconds of startup, and states rarely change. A
/// refresh reads them again; only a success replaces what is kept.
async fn list_closed_states(
    target: &Target,
    scope: &Scope,
    refresh: bool,
) -> TrackerResult<ClosedStates> {
    let key = json!([target.cwd, scope.organization, scope.project]).to_string();
    if !refresh
        && let Some((at, closed)) = closed_cache().lock().expect("closed states").get(&key)
        && at.elapsed() < CLOSED_STATES_TTL
    {
        return Ok(closed.clone());
    }
    let closed = closed_state_names(&work_item_types(target, "listIssues", scope).await?);
    closed_cache()
        .lock()
        .expect("closed states")
        .insert(key, (Instant::now(), closed.clone()));
    Ok(closed)
}

fn issue_state(name: Option<&str>, closed: &[String]) -> Value {
    let state = trimmed(name).unwrap_or_else(|| "New".to_owned());
    let category = if closed.contains(&state.to_lowercase()) {
        "closed"
    } else {
        "open"
    };
    json!({"category": category, "name": state})
}

/// `workItemStates`: the item's own type's states, or the stock list, always holding its own.
fn work_item_states(types: &[WorkItemType], item: &WorkItem) -> Vec<Value> {
    let own_type = item.work_item_type.as_deref().map(str::to_lowercase);
    let own: Vec<Value> = types
        .iter()
        .find(|t| Some(t.name.to_lowercase()) == own_type)
        .map(|t| {
            t.states
                .iter()
                .filter_map(|(name, category)| {
                    let name = trimmed(Some(name))?;
                    let category = if FINISHED_CATEGORIES.contains(&category.as_str()) {
                        "closed"
                    } else {
                        "open"
                    };
                    Some(json!({"category": category, "name": name}))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut states = if own.is_empty() {
        STOCK_STATES
            .iter()
            .map(|(category, name)| json!({"category": category, "name": name}))
            .collect()
    } else {
        own
    };
    if !states.iter().any(|s| s["name"] == item.state["name"]) {
        states.push(item.state.clone());
    }
    states
}

// ----- decoding -----

fn trimmed(value: Option<&str>) -> Option<String> {
    let text = value.unwrap_or_default().trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn int(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| {
        value
            .as_f64()
            .filter(|f| f.fract() == 0.0)
            .map(|f| f as i64)
    })
}

/// `Schema.optional(Schema.NullOr(Schema.String))`.
fn opt_str<'a>(object: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, ()> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(()),
    }
}

/// `Identity`: an object of optional, nullable `displayName`, `uniqueName` and `imageUrl`.
fn is_identity(value: &Value) -> bool {
    value.as_object().is_some_and(|o| {
        ["displayName", "uniqueName", "imageUrl"]
            .iter()
            .all(|k| opt_str(o, k).is_ok())
    })
}

/// `IdentityValue`: null, an identity, or a plain "Name <email>" string.
fn is_identity_value(value: &Value) -> bool {
    value.is_null() || value.is_string() || is_identity(value)
}

fn actor(value: Option<&Value>) -> Option<Value> {
    match value? {
        Value::String(text) => trimmed(Some(text))
            .map(|login| json!({"login": login, "name": null, "avatarUrl": null})),
        Value::Object(o) => {
            let name = trimmed(o.get("displayName").and_then(Value::as_str));
            let login = trimmed(o.get("uniqueName").and_then(Value::as_str)).or(name.clone())?;
            Some(json!({
                "login": login,
                "name": name,
                "avatarUrl": trimmed(o.get("imageUrl").and_then(Value::as_str)),
            }))
        }
        _ => None,
    }
}

/// Azure keeps tags as one `; `-separated string, with no colour anywhere.
fn labels(tags: Option<&str>) -> Vec<Value> {
    let mut names: Vec<String> = Vec::new();
    for tag in tags.unwrap_or_default().split(';') {
        if let Some(name) = trimmed(Some(tag))
            && !names.contains(&name)
        {
            names.push(name);
        }
    }
    names
        .into_iter()
        .map(|name| json!({"name": name, "color": null}))
        .collect()
}

/// The organization link `az` returns addresses the REST resource; this is the board's page.
fn browser_url(api_url: Option<&str>, id: i64, project: Option<&str>) -> Option<String> {
    static API: OnceLock<Regex> = OnceLock::new();
    let (api_url, project) = (api_url?, project?);
    let captures = API
        .get_or_init(|| {
            Regex::new(r"(?i)^(https?://([^/]+))(?:/([^/]+))?(?:/[^/]+)?/_apis/wit/workItems/")
                .expect("valid")
        })
        .captures(api_url)?;
    let origin = captures.get(1)?.as_str();
    let host = captures.get(2)?.as_str();
    // A legacy organization is its hostname, so whatever the path starts with is a project.
    let base = if host.to_lowercase().ends_with(".visualstudio.com") {
        origin.to_owned()
    } else {
        format!("{origin}/{}", captures.get(3)?.as_str())
    };
    Some(format!(
        "{base}/{}/_workitems/edit/{id}",
        encode_uri_component(project)
    ))
}

const FIELD_STRINGS: [&str; 10] = [
    "System.Title",
    "System.State",
    "System.CreatedDate",
    "System.ChangedDate",
    "Microsoft.VSTS.Common.ClosedDate",
    "System.Description",
    "Microsoft.VSTS.TCM.ReproSteps",
    "System.Tags",
    "System.TeamProject",
    "System.WorkItemType",
];

/// A work item as this tracker reads it (`AzureDevOpsWorkItem`).
#[derive(Clone)]
struct WorkItem {
    /// The `TrackerIssueSummary` fields.
    summary: Value,
    state: Value,
    body: String,
    body_field: &'static str,
    project: Option<String>,
    work_item_type: Option<String>,
    relations: Vec<(String, String)>,
}

/// `Schema.decodeUnknown(WorkItem)`: whether the row has the shape the decoder takes.
fn valid_work_item(value: &Value) -> bool {
    let Some(row) = value.as_object() else {
        return false;
    };
    if row.get("id").and_then(int).is_none() || opt_str(row, "url").is_err() {
        return false;
    }
    let fields_ok = match row.get("fields") {
        None | Some(Value::Null) => true,
        Some(Value::Object(fields)) => {
            FIELD_STRINGS.iter().all(|k| opt_str(fields, k).is_ok())
                && match fields.get("System.CommentCount") {
                    None | Some(Value::Null) => true,
                    Some(v) => int(v).is_some(),
                }
                && ["System.CreatedBy", "System.AssignedTo"]
                    .iter()
                    .all(|k| fields.get(*k).is_none_or(is_identity_value))
        }
        Some(_) => false,
    };
    let relations_ok = match row.get("relations") {
        None | Some(Value::Null) => true,
        Some(Value::Array(relations)) => relations
            .iter()
            .all(|r| r["rel"].is_string() && r["url"].is_string()),
        Some(_) => false,
    };
    fields_ok && relations_ok
}

/// `toWorkItem`: `None` for a row this cannot place (no title, dates, or project to link from).
fn to_work_item(row: &Value, closed: &[String]) -> Option<WorkItem> {
    let id = int(&row["id"])?;
    let empty = Map::new();
    let fields = row["fields"].as_object().unwrap_or(&empty);
    let field = |key: &str| fields.get(key).and_then(Value::as_str);
    let title = trimmed(field("System.Title"));
    let created_at = trimmed(field("System.CreatedDate"));
    let updated_at = trimmed(field("System.ChangedDate")).or(created_at.clone());
    let project = trimmed(field("System.TeamProject"));
    let url = browser_url(row["url"].as_str(), id, project.as_deref());
    if id <= 0 {
        return None;
    }
    let (title, created_at, updated_at, url) = (title?, created_at?, updated_at?, url?);
    let work_item_type = trimmed(field("System.WorkItemType"));
    let bug = work_item_type.as_deref().map(str::to_lowercase).as_deref() == Some("bug");
    let body_field = if trimmed(field("System.Description")).is_none()
        && (bug || trimmed(field("Microsoft.VSTS.TCM.ReproSteps")).is_some())
    {
        "Microsoft.VSTS.TCM.ReproSteps"
    } else {
        "System.Description"
    };
    let state = issue_state(field("System.State"), closed);
    let assignees: Vec<Value> = actor(fields.get("System.AssignedTo")).into_iter().collect();
    let comment_count = fields
        .get("System.CommentCount")
        .and_then(int)
        .unwrap_or(0)
        .max(0);
    let summary = json!({
        "key": id.to_string(),
        "displayKey": format!("#{id}"),
        "title": title,
        "url": url,
        "author": actor(fields.get("System.CreatedBy")),
        "state": state,
        "createdAt": created_at,
        "updatedAt": updated_at,
        "closedAt": trimmed(field("Microsoft.VSTS.Common.ClosedDate")),
        "assignees": assignees,
        "labels": labels(field("System.Tags")),
        "commentCount": comment_count,
    });
    let relations = row["relations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| Some((r["rel"].as_str()?.to_owned(), r["url"].as_str()?.to_owned())))
        .collect();
    Some(WorkItem {
        summary,
        state,
        body: field(body_field).unwrap_or_default().to_owned(),
        body_field,
        project,
        work_item_type,
        relations,
    })
}

/// The first schema issue Effect reports for a refused work item, for its leading fields.
fn work_item_issue(value: &Value) -> String {
    let Some(row) = value.as_object() else {
        return "Expected object".to_owned();
    };
    match row.get("id") {
        None => return "Missing key\n  at [\"id\"]".to_owned(),
        Some(id) if int(id).is_none() => return "Expected number\n  at [\"id\"]".to_owned(),
        _ => {}
    }
    if opt_str(row, "url").is_err() {
        return "Expected string | null | undefined\n  at [\"url\"]".to_owned();
    }
    if let Some(Value::Object(fields)) = row.get("fields") {
        for key in FIELD_STRINGS {
            if opt_str(fields, key).is_err() {
                return format!("Expected string | null | undefined\n  at [\"fields\"][\"{key}\"]");
            }
        }
    }
    "Expected a valid response".to_owned()
}

/// `decodeWorkItemJson`: `Ok(None)` where az answered with a work item this cannot place.
fn decode_work_item_json(raw: &str, closed: &[String]) -> Result<Option<WorkItem>, String> {
    match serde_json::from_str::<Value>(raw) {
        Ok(value) if valid_work_item(&value) => Ok(to_work_item(&value, closed)),
        Ok(value) => Err(work_item_issue(&value)),
        Err(_) => Err(decode_failure(raw)),
    }
}

/// `decodeWorkItemsJson`: the `{ count, value }` page; a row this cannot place is skipped.
fn decode_work_items_json(raw: &str, closed: &[String]) -> Result<Vec<WorkItem>, String> {
    let page = serde_json::from_str::<Value>(raw)
        .ok()
        .filter(|v| v.is_object() && matches!(v["value"], Value::Null | Value::Array(_)))
        .ok_or_else(|| decode_failure(raw))?;
    Ok(page["value"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| valid_work_item(row))
        .filter_map(|row| to_work_item(row, closed))
        .collect())
}

fn reactions(raw: Option<&Value>) -> Vec<Value> {
    raw.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|reaction| {
            let kind = reaction["type"].as_str()?.to_lowercase();
            let (_, content) = REACTIONS.iter().find(|(k, _)| *k == kind)?;
            let count = int(&reaction["count"])?;
            (count > 0).then(|| {
                json!({
                    "content": content,
                    "count": count,
                    "actors": [],
                    "viewerHasReacted": reaction["isCurrentUserEngaged"].as_bool().unwrap_or(false),
                })
            })
        })
        .collect()
}

fn valid_comment(value: &Value) -> bool {
    let Some(row) = value.as_object() else {
        return false;
    };
    let reactions_ok = match row.get("reactions") {
        None | Some(Value::Null) => true,
        Some(Value::Array(rows)) => rows.iter().all(|r| {
            r["type"].is_string()
                && int(&r["count"]).is_some()
                && r.get("isCurrentUserEngaged").is_none_or(Value::is_boolean)
        }),
        Some(_) => false,
    };
    row.get("id").and_then(int).is_some()
        && opt_str(row, "text").is_ok()
        && row.get("createdDate").is_some_and(Value::is_string)
        && row
            .get("createdBy")
            .is_none_or(|v| v.is_null() || is_identity(v))
        && row.get("isDeleted").is_none_or(Value::is_boolean)
        && reactions_ok
}

/// `decodeCommentsJson`, newest last as the reader reads them.
fn decode_comments_json(raw: &str) -> Result<(Vec<Value>, Option<String>), String> {
    let page = serde_json::from_str::<Value>(raw)
        .ok()
        .filter(|v| {
            v.as_object().is_some_and(|o| {
                matches!(v["comments"], Value::Null | Value::Array(_))
                    && opt_str(o, "continuationToken").is_ok()
            })
        })
        .ok_or_else(|| decode_failure(raw))?;
    let mut comments: Vec<Value> = page["comments"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| valid_comment(c) && c["isDeleted"] != true)
        .map(|c| {
            json!({
                "id": int(&c["id"]).unwrap_or_default().to_string(),
                "author": actor(c.get("createdBy")),
                "body": c["text"].as_str().unwrap_or_default(),
                "createdAt": c["createdDate"],
                "url": null,
                "reactions": reactions(c.get("reactions")),
            })
        })
        .collect();
    comments.reverse();
    Ok((comments, trimmed(page["continuationToken"].as_str())))
}

/// `identityLogin`: the login an identity value names, if it decodes as one.
fn identity_login(value: Option<&Value>) -> Option<String> {
    let value = value?;
    if !is_identity_value(value) {
        return None;
    }
    actor(Some(value)).and_then(|a| a["login"].as_str().map(str::to_owned))
}

fn valid_update(value: &Value) -> bool {
    let Some(row) = value.as_object() else {
        return false;
    };
    row.get("id").and_then(int).is_some()
        && row.get("revisedDate").is_some_and(Value::is_string)
        && row
            .get("revisedBy")
            .is_none_or(|v| v.is_null() || is_identity(v))
        && match row.get("fields") {
            None | Some(Value::Null) => true,
            Some(Value::Object(fields)) => fields.values().all(Value::is_object),
            Some(_) => false,
        }
}

/// `decodeUpdatesJson`: the timeline out of each revision's field changes, and the page's size.
fn decode_updates_json(raw: &str, closed: &[String]) -> Result<(Vec<Value>, usize), String> {
    let page = serde_json::from_str::<Value>(raw)
        .ok()
        .filter(|v| v.is_object() && matches!(v["value"], Value::Null | Value::Array(_)))
        .ok_or_else(|| decode_failure(raw))?;
    let rows = page["value"].as_array().cloned().unwrap_or_default();
    let mut events = Vec::new();
    for update in rows.iter().filter(|u| valid_update(u)) {
        let id = int(&update["id"]).unwrap_or_default();
        if id == 1 {
            continue;
        }
        let empty = Map::new();
        let fields = update["fields"].as_object().unwrap_or(&empty);
        let created_at = match fields.get("System.ChangedDate").map(|c| &c["newValue"]) {
            Some(Value::String(date)) => date.clone(),
            _ => update["revisedDate"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        };
        let by = actor(update.get("revisedBy"));
        let mut own: Vec<Value> = Vec::new();
        let mut add = |kind: &str, detail: Option<String>| {
            own.push(json!({
                "id": format!("update-{id}-{}", own.len()),
                "kind": kind,
                "actor": by,
                "createdAt": created_at,
                "detail": detail,
            }));
        };
        let strings = |key: &str| {
            let change = fields.get(key)?;
            Some((change["oldValue"].as_str()?, change["newValue"].as_str()?))
        };
        if let Some((old, new)) = strings("System.State") {
            let (was, now) = (
                issue_state(Some(old), closed),
                issue_state(Some(new), closed),
            );
            let kind = if was["category"] == now["category"] {
                "state-changed"
            } else if now["category"] == "closed" {
                "closed"
            } else {
                "reopened"
            };
            add(kind, now["name"].as_str().map(str::to_owned));
        }
        if let Some((_, new)) = strings("System.Title") {
            add("renamed", trimmed(Some(new)));
        }
        if let Some(tags) = fields.get("System.Tags") {
            let before = labels(tags["oldValue"].as_str());
            let after = labels(tags["newValue"].as_str());
            for tag in &before {
                if !after.iter().any(|l| l["name"] == tag["name"]) {
                    add("unlabeled", tag["name"].as_str().map(str::to_owned));
                }
            }
            for tag in &after {
                if !before.iter().any(|l| l["name"] == tag["name"]) {
                    add("labeled", tag["name"].as_str().map(str::to_owned));
                }
            }
        }
        if let Some(assigned) = fields.get("System.AssignedTo") {
            let before = identity_login(assigned.get("oldValue"));
            let after = identity_login(assigned.get("newValue"));
            if before != after {
                if before.is_some() {
                    add("unassigned", before);
                }
                if after.is_some() {
                    add("assigned", after);
                }
            }
        }
        events.extend(own);
    }
    Ok((events, rows.len()))
}

/// `pullRequestNumberOf`: `vstfs:///Git/PullRequestId/{project}/{repo}/{id}`.
fn pull_request_number_of(rel: &str, url: &str) -> Option<u64> {
    if rel != "ArtifactLink" {
        return None;
    }
    let rest = url.strip_prefix("vstfs:///Git/PullRequestId/")?;
    if rest.is_empty() {
        return None;
    }
    let decoded = decode_segment(rest);
    let number = decoded.rsplit('/').next().unwrap_or_default();
    is_id(number).then(|| number.parse().ok()).flatten()
}

/// `azureDevOpsOrganizationBaseFromRestApiUrl`.
fn organization_base(rest_url: Option<&str>) -> Option<String> {
    let url = url::Url::parse(&trimmed(rest_url)?).ok()?;
    let host = url.host_str()?.to_lowercase();
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    if !segments.iter().any(|s| s.eq_ignore_ascii_case("_apis")) {
        return None;
    }
    let origin = url.origin().ascii_serialization();
    if host == "dev.azure.com" {
        return segments.first().map(|org| format!("{origin}/{org}"));
    }
    host.ends_with(".visualstudio.com").then_some(origin)
}

/// `decodePullRequestJson` as a linked pull request: `None` where it names no repository.
fn linked_pull_request(raw: &str) -> Result<Option<Value>, String> {
    let value: Value = serde_json::from_str(raw).map_err(|_| decode_failure(raw))?;
    let row = value.as_object().ok_or_else(|| decode_failure(raw))?;
    let non_blank = |key: &str| {
        row.get(key)
            .and_then(Value::as_str)
            .and_then(|s| trimmed(Some(s)))
    };
    let (Some(number), Some(title), Some(source), Some(target), Some(_)) = (
        row.get("pullRequestId").and_then(int),
        row.get("title").and_then(Value::as_str),
        non_blank("sourceRefName"),
        non_blank("targetRefName"),
        non_blank("creationDate"),
    ) else {
        return Err(decode_failure(raw));
    };
    let repository = &value["repository"];
    let project_name = trimmed(repository["project"]["name"].as_str());
    let repository_name = trimmed(repository["name"].as_str());
    let url = trimmed(value["_links"]["web"]["href"].as_str())
        .or_else(|| {
            trimmed(repository["webUrl"].as_str())
                .map(|web| format!("{}/pullrequest/{number}", web.trim_end_matches('/')))
        })
        .or_else(|| {
            let base = organization_base(value["url"].as_str())?;
            Some(format!(
                "{base}/{}/_git/{}/pullrequest/{number}",
                encode_uri_component(project_name.as_deref()?),
                encode_uri_component(repository_name.as_deref()?)
            ))
        })
        .or_else(|| trimmed(value["url"].as_str()));
    let head = source.strip_prefix("refs/heads/").unwrap_or(&source);
    let base = target.strip_prefix("refs/heads/").unwrap_or(&target);
    let (Some(url), false, false, Some(project), Some(repository)) = (
        url,
        head.is_empty(),
        base.is_empty(),
        project_name,
        repository_name,
    ) else {
        return Ok(None);
    };
    let state = match value["status"]
        .as_str()
        .map(|s| s.trim().to_lowercase())
        .as_deref()
    {
        Some("completed") => "merged",
        Some("abandoned") => "closed",
        _ => "open",
    };
    Ok(Some(json!({
        "repository": format!("{project}/{repository}"),
        "number": number,
        "title": title,
        "url": url,
        "state": state,
        "isDraft": value["isDraft"].as_bool().unwrap_or(false),
        // Azure never says whether completing a linked pull request resolves the item.
        "closesIssue": false,
    })))
}

// ----- reads -----

fn work_item_args(scope: &Scope, number: u64) -> Vec<String> {
    [
        "boards",
        "work-item",
        "show",
        "--detect",
        "false",
        "--organization",
        &scope.organization,
        "--id",
        &number.to_string(),
        "--expand",
        "relations",
    ]
    .map(String::from)
    .to_vec()
}

/// `toWorkItem` of a read: decoded, placed, and the scope's own project.
fn placed_work_item(
    operation: &str,
    scope: &Scope,
    raw: &str,
    closed: &[String],
) -> TrackerResult<WorkItem> {
    let item = decode_work_item_json(raw, closed)
        .map_err(|message| unreadable(operation, &message))?
        .ok_or_else(|| not_found(operation))?;
    // `az` addresses a work item by organization and id alone, so one from another project
    // answers too; the scope names a project, and an item outside it is not this scope's.
    if item.project.as_deref().map(str::to_lowercase) != Some(scope.project.to_lowercase()) {
        return Err(not_found(operation));
    }
    Ok(item)
}

async fn work_item(
    target: &Target,
    operation: &str,
    scope: &Scope,
    number: u64,
) -> TrackerResult<WorkItem> {
    let raw = run(target, operation, work_item_args(scope, number), None).await?;
    placed_work_item(operation, scope, &raw, &[])
}

/// Newest first, so the first page is the current discussion and a cursor leads to older ones.
fn comments_args(scope: &Scope, number: u64, cursor: Option<&str>) -> Vec<String> {
    let mut invoke = Invoke::new(scope, "comments");
    invoke.route = vec![format!("workItemId={number}")];
    invoke.api_version = Some("7.1-preview");
    invoke.query = vec![
        format!("$top={PAGE_SIZE}"),
        "order=desc".into(),
        "$expand=reactions".into(),
        "api-version=7.1-preview.4".into(),
    ];
    if let Some(cursor) = cursor {
        invoke.query.push(format!("continuationToken={cursor}"));
    }
    invoke.args()
}

fn comments_page(operation: &str, raw: &str) -> TrackerResult<(Vec<Value>, Option<String>)> {
    decode_comments_json(raw).map_err(|message| unreadable(operation, &message))
}

async fn updates<F>(
    target: &Target,
    scope: &Scope,
    number: u64,
    closed: F,
) -> TrackerResult<Vec<Value>>
where
    F: Future<Output = TrackerResult<ClosedStates>> + Clone,
{
    let mut events = Vec::new();
    for page in 0..UPDATE_PAGE_LIMIT {
        let mut invoke = Invoke::new(scope, "updates");
        invoke.route = vec![format!("id={number}")];
        invoke.query = vec![format!("$top={PAGE_SIZE}")];
        if page > 0 {
            invoke.query.push(format!("$skip={}", page * PAGE_SIZE));
        }
        let raw = run(target, "getIssue", invoke.args(), None).await?;
        let closed = closed.clone().await?;
        let (own, count) = decode_updates_json(&raw, &closed)
            .map_err(|message| unreadable("getIssue", &message))?;
        events.extend(own);
        if (count as u64) < PAGE_SIZE {
            break;
        }
    }
    Ok(events)
}

async fn linked_pull_requests(
    target: &Target,
    scope: &Scope,
    item: &WorkItem,
) -> TrackerResult<Vec<Value>> {
    let mut numbers: Vec<u64> = Vec::new();
    for (rel, url) in &item.relations {
        if let Some(number) = pull_request_number_of(rel, url)
            && !numbers.contains(&number)
        {
            numbers.push(number);
        }
    }
    numbers.truncate(LINKED_PULL_REQUEST_LIMIT);
    let commands = numbers
        .iter()
        .map(|number| {
            [
                "repos",
                "pr",
                "show",
                "--detect",
                "false",
                "--organization",
                &scope.organization,
                "--id",
                &number.to_string(),
            ]
            .map(String::from)
            .to_vec()
        })
        .collect();
    let mut links = Vec::new();
    for result in run_all(target, "getIssue", commands, 2).await {
        let read = result.and_then(|raw| {
            linked_pull_request(&raw).map_err(|message| unreadable("getIssue", &message))
        });
        match read {
            Ok(link) => links.extend(link),
            // A link to a pull request this account cannot see is left out.
            Err(error) if error.reason == "not-found" => {}
            Err(error) => return Err(error),
        }
    }
    Ok(links)
}

/// `fieldArgs`: Azure keeps tags as one `; `-joined field and takes exactly one assignee.
fn field_args(
    operation: &str,
    labels: Option<&[String]>,
    assignees: Option<&[String]>,
) -> TrackerResult<Vec<String>> {
    if assignees.is_some_and(|a| a.len() > 1) {
        return Err(refused(
            operation,
            "An Azure DevOps work item has one assignee at most.",
        ));
    }
    let mut fields = Vec::new();
    if let Some(labels) = labels {
        fields.push(("System.Tags", labels.join("; ")));
    }
    if let Some(assignees) = assignees {
        fields.push((
            "System.AssignedTo",
            assignees.first().cloned().unwrap_or_default(),
        ));
    }
    // `az` reads `field=@path` as that local file, and a field value has no stdin to go through.
    if fields.iter().any(|(_, value)| value.starts_with('@')) {
        return Err(refused(
            operation,
            "Azure DevOps takes no label or assignee that starts with `@`.",
        ));
    }
    Ok(fields
        .into_iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect())
}

async fn update_work_item(
    target: &Target,
    operation: &str,
    scope: &Scope,
    number: u64,
    args: Vec<String>,
    stdin: Option<String>,
) -> TrackerResult<()> {
    let mut all: Vec<String> = [
        "boards",
        "work-item",
        "update",
        "--detect",
        "false",
        "--organization",
        &scope.organization,
        "--id",
        &number.to_string(),
    ]
    .map(String::from)
    .to_vec();
    all.extend(args);
    run(target, operation, all, stdin).await.map(|_| ())
}

// ----- the tracker -----

/// Listing filters with WIQL's `@Me`, so nothing compares against a name.
pub async fn get_viewer(_api: &Api, _target: &Target) -> TrackerResult<String> {
    Ok("@Me".to_owned())
}

/// `<iso date the list is sorted by>|<id>` of the last row handed over.
fn parse_cursor(cursor: &str) -> Option<(String, u64)> {
    static CURSOR: OnceLock<Regex> = OnceLock::new();
    let captures = CURSOR
        .get_or_init(|| {
            Regex::new(r"^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z)\|([1-9]\d{0,9})$")
                .expect("valid")
        })
        .captures(cursor)?;
    Some((captures[1].to_owned(), captures[2].parse().ok()?))
}

pub async fn list_issues(_api: &Api, target: &Target, input: &ListInput) -> TrackerResult {
    let cursor = match &input.cursor {
        None => None,
        Some(cursor) => Some(parse_cursor(cursor).ok_or_else(|| {
            refused(
                "listIssues",
                "The cursor was not one Azure DevOps handed out.",
            )
        })?),
    };
    let limit = input.limit.clamp(1, PAGE_SIZE);
    let text = input.query.as_deref().unwrap_or_default().trim();
    let created = input.sort == "created";
    let date_field = if created {
        "[System.CreatedDate]"
    } else {
        "[System.ChangedDate]"
    };
    let scope = scoped("listIssues", target)?;
    let closed = list_closed_states(target, &scope, cursor.is_none() && input.refresh).await?;
    let closed_list = format!(
        "({})",
        closed
            .iter()
            .map(|s| quoted(s))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let mut query = format!(
        "SELECT [System.Id] FROM WorkItems WHERE [System.TeamProject] = {}",
        quoted(&scope.project)
    );
    match input.state.as_str() {
        "open" => query.push_str(&format!(" AND [System.State] NOT IN {closed_list}")),
        "closed" => query.push_str(&format!(" AND [System.State] IN {closed_list}")),
        _ => {}
    }
    match input.involvement.as_str() {
        "assigned" => query.push_str(" AND [System.AssignedTo] = @Me"),
        "authored" => query.push_str(" AND [System.CreatedBy] = @Me"),
        // WIQL over REST has no way to ask who was mentioned.
        _ => {}
    }
    if !text.is_empty() {
        query.push_str(&format!(" AND [System.Title] CONTAINS {}", quoted(text)));
    }
    for label in &input.labels {
        query.push_str(&format!(" AND [System.Tags] CONTAINS {}", quoted(label)));
    }
    if let Some(assignee) = &input.assignee {
        query.push_str(&format!(" AND [System.AssignedTo] = {}", quoted(assignee)));
    }
    if let Some((date, id)) = &cursor {
        let date = quoted(date);
        query.push_str(&format!(
            " AND ({date_field} < {date} OR ({date_field} = {date} AND [System.Id] < {id}))"
        ));
    }
    query.push_str(&format!(" ORDER BY {date_field} DESC, [System.Id] DESC"));

    let mut wiql = Invoke::new(&scope, "wiql");
    wiql.method = Some("POST");
    // One more than the page, which is how a next page reveals itself.
    wiql.query = vec!["timePrecision=true".into(), format!("$top={}", limit + 1)];
    let raw = invoke_with_body(target, "listIssues", wiql.args(), &json!({"query": query})).await?;
    let ids: Vec<i64> = serde_json::from_str::<Value>(&raw)
        .ok()
        .filter(Value::is_object)
        .and_then(|page| match &page["workItems"] {
            Value::Null => Some(Vec::new()),
            Value::Array(rows) => rows.iter().map(|r| r.get("id").and_then(int)).collect(),
            _ => None,
        })
        .ok_or_else(|| unreadable("listIssues", &decode_failure(&raw)))?;
    if ids.is_empty() {
        return Ok(json!({"items": [], "nextCursor": null}));
    }
    let mut batch = Invoke::new(&scope, "workitemsbatch");
    batch.method = Some("POST");
    let body = json!({
        "ids": ids.iter().take(limit as usize).collect::<Vec<_>>(),
        "fields": LIST_FIELDS,
    });
    let raw = invoke_with_body(target, "listIssues", batch.args(), &body).await?;
    let mut items = decode_work_items_json(&raw, &closed)
        .map_err(|message| unreadable("listIssues", &message))?;
    // The cursor is the last row WIQL sorted, so its order is restored.
    let position = |item: &WorkItem| {
        let key = item.summary["key"].as_str().unwrap_or_default();
        ids.iter().position(|id| id.to_string() == key).unwrap_or(0)
    };
    items.sort_by_key(|item| position(item));
    let next_cursor = match items.last() {
        Some(last) if ids.len() as u64 > limit => {
            let date = &last.summary[if created { "createdAt" } else { "updatedAt" }];
            json!(format!(
                "{}|{}",
                date.as_str().unwrap_or_default(),
                last.summary["key"].as_str().unwrap_or_default()
            ))
        }
        _ => Value::Null,
    };
    Ok(json!({
        "items": items.into_iter().map(|i| i.summary).collect::<Vec<_>>(),
        "nextCursor": next_cursor,
    }))
}

pub async fn get_issue(_api: &Api, target: &Target) -> TrackerResult {
    let (scope, number) = work_item_target("getIssue", target)?;
    let types = work_item_types(target, "getIssue", &scope).boxed().shared();
    let closed = {
        let types = types.clone();
        async move { types.await.map(|t| closed_state_names(&t)) }
            .boxed()
            .shared()
    };
    // Every `az` call costs seconds of startup, so nothing that needs only the id waits on
    // another read. A failed workflow read still decides the error, then the item's own.
    let conversation = async {
        let mut answers = run_all(
            target,
            "getIssue",
            vec![
                work_item_args(&scope, number),
                comments_args(&scope, number, None),
            ],
            2,
        )
        .await
        .into_iter();
        let (item, conversation) = (answers.next(), answers.next());
        let item = match item.expect("item answer") {
            Ok(raw) => match closed.clone().await {
                Ok(closed) => placed_work_item("getIssue", &scope, &raw, &closed),
                Err(error) => Err(error),
            },
            Err(error) => Err(error),
        };
        let conversation = conversation
            .expect("comments answer")
            .and_then(|raw| comments_page("getIssue", &raw));
        (item, conversation)
    };
    let (types, (item, conversation), events) = tokio::join!(
        types,
        conversation,
        updates(target, &scope, number, closed.clone())
    );
    let types = types?;
    let item = item?;
    let (comments, comments_cursor) = conversation?;
    let events = events?;
    let states = work_item_states(&types, &item);
    let links = linked_pull_requests(target, &scope, &item).await?;
    let mut detail = item.summary.clone();
    // Its type's own entry, so the category is the one that type gives the name.
    detail["state"] = states
        .iter()
        .find(|s| s["name"] == item.state["name"])
        .cloned()
        .unwrap_or_else(|| item.state.clone());
    detail["body"] = json!(item.body);
    detail["states"] = json!(states);
    detail["viewer"] = Value::Null;
    detail["viewerPermissions"] = viewer_permissions();
    detail["comments"] = json!(comments);
    detail["commentsCursor"] = json!(comments_cursor);
    detail["events"] = json!(events);
    detail["linkedPullRequests"] = json!(links);
    Ok(detail)
}

pub async fn get_comments(_api: &Api, target: &Target, cursor: &str) -> TrackerResult {
    let (scope, number) = work_item_target("getComments", target)?;
    // `az` would read a `continuationToken=@path` as that local file.
    if cursor.starts_with('@') {
        return Err(refused(
            "getComments",
            "The cursor was not one Azure DevOps handed out.",
        ));
    }
    let raw = run(
        target,
        "getComments",
        comments_args(&scope, number, Some(cursor)),
        None,
    )
    .await?;
    let (comments, next) = comments_page("getComments", &raw)?;
    Ok(json!({"comments": comments, "nextCursor": next}))
}

pub async fn create(
    _api: &Api,
    target: &Target,
    title: &str,
    body: &str,
    labels: &[String],
    assignees: &[String],
) -> TrackerResult {
    let (title_arg, title_stdin) = text_option("--title", title);
    let body = (!body.is_empty()).then(|| text_option("--description", body));
    // az has one stdin, so a second value read from it goes in a call of its own.
    let body_follows =
        title_stdin.is_some() && body.as_ref().is_some_and(|(_, stdin)| stdin.is_some());
    let scope = scoped("create", target)?;
    let types = work_item_types(target, "create", &scope).await?;
    let names: Vec<&str> = types
        .iter()
        .filter(|t| !t.is_disabled)
        .map(|t| t.name.as_str())
        .collect();
    let Some(kind) = CREATE_TYPES
        .iter()
        .find(|name| names.contains(name))
        .copied()
        .or(names.first().copied())
    else {
        return Err(refused(
            "create",
            "The project offers no work item type to file.",
        ));
    };
    let fields = field_args(
        "create",
        (!labels.is_empty()).then_some(labels),
        (!assignees.is_empty()).then_some(assignees),
    )?;
    let closed = closed_state_names(&types);
    let mut args: Vec<String> = [
        "boards",
        "work-item",
        "create",
        "--detect",
        "false",
        "--organization",
        &scope.organization,
        "--project",
        &scope.project,
        "--type",
        kind,
    ]
    .map(String::from)
    .to_vec();
    args.push(title_arg);
    if let Some((body_arg, _)) = &body
        && !body_follows
    {
        args.push(body_arg.clone());
    }
    if !fields.is_empty() {
        args.push("--fields".into());
        args.extend(fields);
    }
    let stdin = title_stdin.or_else(|| body.as_ref().and_then(|(_, stdin)| stdin.clone()));
    let raw = run(target, "create", args, stdin).await?;
    let item = decode_work_item_json(&raw, &closed)
        .map_err(|message| unreadable("create", &message))?
        .ok_or_else(|| {
            refused(
                "create",
                "Azure DevOps returned an unreadable create response.",
            )
            .with_cause(json!("incomplete-response"))
        })?;
    if let Some((body_arg, body_stdin)) = body
        && body_follows
    {
        let number = item.summary["key"]
            .as_str()
            .and_then(|k| k.parse().ok())
            .unwrap_or_default();
        update_work_item(target, "create", &scope, number, vec![body_arg], body_stdin).await?;
    }
    Ok(json!({
        "key": item.summary["key"],
        "displayKey": item.summary["displayKey"],
        "url": item.summary["url"],
    }))
}

pub async fn comment(_api: &Api, target: &Target, body: &str) -> TrackerResult<()> {
    let (scope, number) = work_item_target("comment", target)?;
    let mut invoke = Invoke::new(&scope, "comments");
    invoke.route = vec![format!("workItemId={number}")];
    invoke.method = Some("POST");
    invoke.api_version = Some("7.1-preview");
    invoke.query = vec!["format=markdown".into(), "api-version=7.1-preview.4".into()];
    invoke_with_body(target, "comment", invoke.args(), &json!({"text": body}))
        .await
        .map(|_| ())
}

pub async fn update(_api: &Api, target: &Target, input: &UpdateInput) -> TrackerResult<()> {
    let (scope, number) = work_item_target("update", target)?;
    let fields = field_args(
        "update",
        input.labels.as_deref(),
        input.assignees.as_deref(),
    )?;
    // `az` names a work item by id alone, so the read proves the item is the scope's own; it
    // also names the field the item keeps its text in.
    let body_field = work_item(target, "update", &scope, number)
        .await?
        .body_field;
    // (arg, stdin, whether it goes in `--fields`)
    let mut texts: Vec<(String, Option<String>, bool)> = Vec::new();
    if let Some(title) = &input.title {
        let (arg, stdin) = text_option("--title", title);
        texts.push((arg, stdin, false));
    }
    if let Some(body) = &input.body {
        if body_field == "System.Description" {
            let (arg, stdin) = text_option("--description", body);
            texts.push((arg, stdin, false));
        } else {
            let (arg, stdin) = text_option(body_field, body);
            texts.push((arg, stdin, true));
        }
    }
    // az has one stdin, so each value read from it needs its own call.
    let batches: Vec<Vec<(String, Option<String>, bool)>> =
        if texts.iter().filter(|t| t.1.is_some()).count() > 1 {
            texts.into_iter().map(|t| vec![t]).collect()
        } else {
            vec![texts]
        };
    for (index, batch) in batches.into_iter().enumerate() {
        // az keeps only the last `--fields`, so every field of a call goes in one.
        let mut pairs: Vec<String> = if index == 0 {
            fields.clone()
        } else {
            Vec::new()
        };
        pairs.extend(batch.iter().filter(|t| t.2).map(|t| t.0.clone()));
        let mut args: Vec<String> = batch.iter().filter(|t| !t.2).map(|t| t.0.clone()).collect();
        if !pairs.is_empty() {
            args.push("--fields".into());
            args.extend(pairs);
        }
        let stdin = batch.iter().find_map(|t| t.1.clone());
        update_work_item(target, "update", &scope, number, args, stdin).await?;
    }
    Ok(())
}

pub async fn set_state(_api: &Api, target: &Target, state: &str) -> TrackerResult<()> {
    let (scope, number) = work_item_target("setState", target)?;
    let item = work_item(target, "setState", &scope, number).await?;
    let types = work_item_types(target, "setState", &scope).await?;
    if !work_item_states(&types, &item)
        .iter()
        .any(|s| s["name"] == state)
    {
        return Err(refused(
            "setState",
            format!("This work item has no \"{state}\" state."),
        ));
    }
    update_work_item(
        target,
        "setState",
        &scope,
        number,
        vec!["--state".into(), state.to_owned()],
        None,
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
    let (scope, number) = work_item_target("setReaction", target)?;
    let kind = REACTIONS
        .iter()
        .find(|(_, mapped)| *mapped == content)
        .map(|(kind, _)| *kind);
    let Some(subject_id) = subject_id else {
        return Err(refused(
            "setReaction",
            "Azure DevOps reactions go on comments only.",
        ));
    };
    if !is_id(subject_id) {
        return Err(refused(
            "setReaction",
            "The comment id names no Azure DevOps comment.",
        ));
    }
    let Some(kind) = kind else {
        return Err(refused("setReaction", "Azure DevOps has no such reaction."));
    };
    let mut invoke = Invoke::new(&scope, "commentsReactions");
    invoke.route = vec![
        format!("workItemId={number}"),
        format!("commentId={subject_id}"),
        format!("reactionType={kind}"),
    ];
    invoke.method = Some(if reacted { "PUT" } else { "DELETE" });
    invoke.api_version = Some("7.1-preview");
    invoke.query = vec!["api-version=7.1-preview.1".into()];
    run(target, "setReaction", invoke.args(), None)
        .await
        .map(|_| ())
}

fn decode_members(raw: &str) -> Option<Vec<Value>> {
    let rows: Vec<Value> = serde_json::from_str::<Value>(raw).ok()?.as_array()?.clone();
    rows.iter()
        .all(|row| {
            row["identity"].as_object().is_some_and(|identity| {
                identity.get("uniqueName").is_some_and(Value::is_string)
                    && opt_str(identity, "displayName").is_ok()
                    && opt_str(identity, "imageUrl").is_ok()
                    && matches!(
                        identity.get("isContainer"),
                        None | Some(Value::Null | Value::Bool(_))
                    )
            })
        })
        .then_some(rows)
}

pub async fn list_candidates(_api: &Api, target: &Target) -> TrackerResult {
    const OP: &str = "listCandidates";
    let scope = scoped(OP, target)?;
    let tags = async {
        let raw = run(target, OP, Invoke::new(&scope, "tags").args(), None).await?;
        serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|v| {
                v["value"]
                    .as_array()?
                    .iter()
                    .map(|t| {
                        let name = t["name"].as_str()?;
                        Some(json!({"name": name, "color": null, "description": null}))
                    })
                    .collect::<Option<Vec<_>>>()
            })
            .ok_or_else(|| unreadable(OP, &decode_failure(&raw)))
    };
    // Nothing in `az boards` lists who a work item may go to; the project's teams are the
    // nearest thing, read a handful at a time.
    let assignees = async {
        let team_args: Vec<String> = [
            "devops",
            "team",
            "list",
            "--detect",
            "false",
            "--organization",
            &scope.organization,
            "--project",
            &scope.project,
            "--top",
            "10",
        ]
        .map(String::from)
        .to_vec();
        let raw = run(target, OP, team_args, None).await?;
        let teams: Vec<String> = serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|v| {
                v.as_array()?
                    .iter()
                    .map(|t| t["id"].as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
            })
            .ok_or_else(|| unreadable(OP, &decode_failure(&raw)))?;
        let pages: Vec<TrackerResult<Vec<Value>>> = stream::iter(teams)
            .map(|team| {
                let scope = &scope;
                async move {
                    let args: Vec<String> = [
                        "devops",
                        "team",
                        "list-member",
                        "--detect",
                        "false",
                        "--organization",
                        &scope.organization,
                        "--project",
                        &scope.project,
                        "--team",
                        &team,
                        "--top",
                        &PAGE_SIZE.to_string(),
                    ]
                    .map(String::from)
                    .to_vec();
                    let raw = run(target, OP, args, None).await?;
                    decode_members(&raw).ok_or_else(|| unreadable(OP, &decode_failure(&raw)))
                }
            })
            .buffered(3)
            .collect()
            .await;
        let mut by_login: Vec<(String, Value)> = Vec::new();
        for page in pages {
            for member in page? {
                let identity = &member["identity"];
                let login = identity["uniqueName"]
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .to_owned();
                let lower = login.to_lowercase();
                if identity["isContainer"] == true
                    || login.is_empty()
                    || by_login.iter().any(|(k, _)| *k == lower)
                {
                    continue;
                }
                by_login.push((
                    lower,
                    json!({
                        "login": login,
                        "name": trimmed(identity["displayName"].as_str()),
                        "avatarUrl": trimmed(identity["imageUrl"].as_str()),
                        "id": login,
                    }),
                ));
            }
        }
        Ok::<_, TrackerError>(by_login.into_iter().map(|(_, v)| v).collect::<Vec<_>>())
    };
    let (labels, assignees) = tokio::try_join!(tags, assignees)?;
    // Teams are a sample of who can be assigned, so somebody missing is not ineligible.
    Ok(json!({"labels": labels, "assignees": assignees, "truncated": true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_work_items_like_node() {
        let scope = |display: &str, key: &str| {
            issue_scope(&json!({"displayName": display, "canonicalKey": key}))
        };
        assert_eq!(
            scope("acme/Web%20App/_git/web", "dev.azure.com/acme/web"),
            Some("acme/Web App".into())
        );
        assert_eq!(
            scope("acme/_git/web", "dev.azure.com/acme/_git/web"),
            Some("acme/web".into())
        );
        assert_eq!(
            scope("_git/web", "acme.visualstudio.com/_git/web"),
            Some("web".into())
        );
        assert_eq!(
            scope("DefaultCollection/_git/web", "acme.visualstudio.com/x"),
            Some("web".into())
        );
        assert_eq!(scope("_git/web", "dev.azure.com/x"), None);
        assert_eq!(
            pull_request_number_of("ArtifactLink", "vstfs:///Git/PullRequestId/p%2Fr%2F50"),
            Some(50)
        );
        assert_eq!(
            browser_url(
                Some("https://dev.azure.com/acme/_apis/wit/workItems/7"),
                7,
                Some("Web App")
            ),
            Some("https://dev.azure.com/acme/Web%20App/_workitems/edit/7".into())
        );
    }
}
