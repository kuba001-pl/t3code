//! The issue tools (`apps/server/src/mcp/toolkits/issues/handlers.ts`): read, file, comment on and
//! move issues in a project's trackers, and link them to threads.

use serde_json::{Map, Value, json};

use super::{access, ok};
use crate::SharedState;
use crate::forge::issues::{self as service, ScopeRef};
use crate::mcp::{Caller, ToolResult};

/// `requireMcpCapability("issues")`.
fn require_capability(state: &SharedState, caller: &Caller) -> Result<(), Value> {
    if caller.has_capability("issues") {
        return Ok(());
    }
    let mut error = json!({
        "_tag": "McpCapabilityUnavailableError",
        "capability": "issues",
        "environmentId": state.environment_id,
    });
    if let Some(thread) = &caller.thread {
        error["threadId"] = json!(thread.thread_id);
        error["providerSessionId"] = json!(thread.provider_session_id);
        error["providerInstanceId"] = json!(thread.provider_instance_id);
    }
    Err(error)
}

fn text<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn strings(args: &Value, key: &str) -> Vec<String> {
    args[key]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(|s| s.trim().to_owned()))
        .collect()
}

/// The caller's own thread, read when a tool defaults to it.
async fn caller_thread(state: &SharedState, caller: &Caller) -> Result<Option<Value>, Value> {
    require_capability(state, caller)?;
    match &caller.thread {
        None => Ok(None),
        Some(thread) => Ok(access::shell(state, &thread.thread_id)
            .await
            .unwrap_or(None)),
    }
}

async fn require_thread(
    state: &SharedState,
    caller: &Caller,
    requested: Option<&str>,
) -> Result<Value, Value> {
    require_capability(state, caller)?;
    let Some(thread_id) = requested.or(caller.thread.as_ref().map(|t| t.thread_id.as_str())) else {
        return Err(json!({"_tag": "IssueThreadRequiredError"}));
    };
    match access::shell(state, thread_id).await {
        Ok(Some(shell)) => Ok(shell),
        Ok(None) => Err(json!({"_tag": "IssueThreadNotFoundError", "threadId": thread_id})),
        Err(_) => Err(link_failed("The thread could not be read.")),
    }
}

fn link_failed(message: &str) -> Value {
    json!({"_tag": "IssueLinkFailedError", "cause": {"name": "Error", "message": message}})
}

/// Where a key-only reference is read: the named project's tracker, or the caller's thread's.
async fn require_project_scope(
    state: &SharedState,
    caller: &Caller,
    requested: Option<&str>,
    key: Option<&str>,
    scope: Option<&str>,
) -> Result<Value, Value> {
    require_capability(state, caller)?;
    let project_id = match requested {
        Some(id) => id.to_owned(),
        None => match caller_thread(state, caller).await? {
            Some(shell) => shell["projectId"].as_str().unwrap_or_default().to_owned(),
            None => return Err(json!({"_tag": "IssueProjectRequiredError"})),
        },
    };
    service::project_scope(state, &project_id, key, scope)
        .await
        .map_err(|error| {
            if error["_tag"] == "IssueUnavailableError" {
                json!({"_tag": "IssueProjectNotFoundError", "projectId": project_id})
            } else {
                error
            }
        })
}

/// A resolved reference, with the host the link stores and whether it may be written.
struct Resolved {
    project_id: String,
    tracker: String,
    host: String,
    scope: String,
    key: String,
    url: Option<String>,
    writable: bool,
    issue: Option<Value>,
}

impl Resolved {
    fn reference(&self) -> ScopeRef {
        ScopeRef {
            project_id: self.project_id.clone(),
            tracker: self.tracker.clone(),
            host: Some(self.host.clone()),
            scope: self.scope.clone(),
        }
    }

    /// `identityOf`: without a URL when the issue was named by key and never read.
    fn identity(&self) -> Value {
        let mut identity = json!({
            "projectId": self.project_id,
            "tracker": self.tracker,
            "host": self.host,
            "scope": self.scope,
            "key": self.key,
        });
        if let Some(url) = &self.url {
            identity["url"] = json!(url);
        }
        identity
    }
}

fn str_of(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_default().to_owned()
}

async fn resolve_target(
    state: &SharedState,
    caller: &Caller,
    args: &Value,
    project_id: Option<&str>,
) -> Result<Resolved, Value> {
    require_capability(state, caller)?;
    if let Some(url) = text(args, "url") {
        let preferred = match project_id {
            Some(id) => Some(id.to_owned()),
            None => caller_thread(state, caller)
                .await?
                .and_then(|shell| shell["projectId"].as_str().map(str::to_owned)),
        };
        let resolved = service::resolve_url(state, url, preferred.as_deref()).await?;
        return Ok(Resolved {
            project_id: str_of(&resolved, "projectId"),
            tracker: str_of(&resolved, "tracker"),
            host: str_of(&resolved, "host"),
            scope: str_of(&resolved, "scope"),
            key: str_of(&resolved, "key"),
            url: Some(url.to_owned()),
            writable: resolved["writable"] == true,
            issue: resolved.get("issue").cloned(),
        });
    }
    let Some(key) = text(args, "key") else {
        return Err(json!({"_tag": "IssueTargetIncompleteError"}));
    };
    let scope = require_project_scope(state, caller, project_id, Some(key), None).await?;
    Ok(Resolved {
        project_id: str_of(&scope, "projectId"),
        tracker: str_of(&scope, "tracker"),
        host: str_of(&scope, "host"),
        scope: str_of(&scope, "scope"),
        key: key.to_owned(),
        url: None,
        writable: true,
        issue: None,
    })
}

async fn read_detail(state: &SharedState, target: &Resolved) -> Result<Value, Value> {
    match &target.issue {
        Some(issue) => Ok(issue.clone()),
        None => service::detail(state, &target.reference(), &target.key, false).await,
    }
}

fn logins(actors: &Value) -> Vec<Value> {
    actors
        .as_array()
        .into_iter()
        .flatten()
        .map(|a| a["login"].clone())
        .collect()
}

fn names(labels: &Value) -> Vec<Value> {
    labels
        .as_array()
        .into_iter()
        .flatten()
        .map(|l| l["name"].clone())
        .collect()
}

fn login_or_null(actor: &Value) -> Value {
    if actor.is_object() {
        actor["login"].clone()
    } else {
        Value::Null
    }
}

pub async fn list_issues(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let scope = require_project_scope(state, caller, text(args, "projectId"), None, None).await?;
    let mut payload = json!({
        "projectId": scope["projectId"],
        "state": text(args, "state").unwrap_or("open"),
    });
    for key in ["query", "limit", "cursors"] {
        if let Some(value) = args.get(key) {
            payload[key] = value.clone();
        }
    }
    let result = service::list_payload(state, &payload).await?;
    let issues: Vec<Value> = result["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| {
            json!({
                "projectId": entry["projectId"],
                "tracker": entry["tracker"],
                "host": entry["host"],
                "scope": entry["scope"],
                "key": entry["key"],
                "url": entry["url"],
                "displayKey": entry["displayKey"],
                "title": entry["title"],
                "state": entry["state"],
                "author": login_or_null(&entry["author"]),
                "assignees": logins(&entry["assignees"]),
                "labels": names(&entry["labels"]),
                "updatedAt": entry["updatedAt"],
                "commentCount": entry["commentCount"],
            })
        })
        .collect();
    let errors: Vec<Value> = result["errors"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| json!({"projectId": e["projectId"], "message": e["message"]}))
        .collect();
    ok(json!({"issues": issues, "nextCursors": result["nextCursors"], "errors": errors}))
}

pub async fn read_issue(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let target = resolve_target(state, caller, args, text(args, "projectId")).await?;
    let detail = read_detail(state, &target).await?;
    let mut out = target.identity();
    let extra = json!({
        "url": target.url.as_deref().map_or_else(|| detail["url"].clone(), |u| json!(u)),
        "displayKey": detail["displayKey"],
        "title": detail["title"],
        "state": detail["state"],
        "writable": detail["writable"],
        "capabilities": detail["capabilities"],
        "states": detail["states"],
        "author": login_or_null(&detail["author"]),
        "assignees": logins(&detail["assignees"]),
        "labels": names(&detail["labels"]),
        "createdAt": detail["createdAt"],
        "updatedAt": detail["updatedAt"],
        "closedAt": detail["closedAt"],
        "body": detail["body"],
        "comments": detail["comments"].as_array().into_iter().flatten().map(|comment| {
            let mut out = json!({
                "id": comment["id"],
                "author": login_or_null(&comment["author"]),
                "body": comment["body"],
                "createdAt": comment["createdAt"],
            });
            if comment["internal"] == true {
                out["internal"] = json!(true);
            }
            out
        }).collect::<Vec<_>>(),
        "commentsTruncated": !detail["commentsCursor"].is_null() || detail["commentsUnavailable"] == true,
        "linkedPullRequests": detail["linkedPullRequests"].as_array().into_iter().flatten().map(|pr| json!({
            "url": pr["url"],
            "title": pr["title"],
            "state": pr["state"],
            "closesIssue": pr["closesIssue"],
        })).collect::<Vec<_>>(),
    });
    for (key, value) in extra.as_object().expect("object") {
        out[key] = value.clone();
    }
    ok(out)
}

pub async fn create_issue(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    access::capability_writer(state, caller).await?;
    let scope = require_project_scope(
        state,
        caller,
        text(args, "projectId"),
        None,
        text(args, "scope"),
    )
    .await?;
    let reference = ScopeRef {
        project_id: str_of(&scope, "projectId"),
        tracker: str_of(&scope, "tracker"),
        host: Some(str_of(&scope, "host")),
        scope: str_of(&scope, "scope"),
    };
    let created = service::create(
        state,
        &reference,
        text(args, "title").unwrap_or_default(),
        text(args, "body").unwrap_or_default(),
        &strings(args, "labels"),
        &strings(args, "assignees"),
    )
    .await?;
    let mut out = scope;
    out["key"] = created["key"].clone();
    out["url"] = created["url"].clone();
    out["displayKey"] = created["displayKey"].clone();
    ok(out)
}

pub async fn comment_on_issue(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    access::capability_writer(state, caller).await?;
    let target = resolve_target(state, caller, args, text(args, "projectId")).await?;
    service::comment(
        state,
        &target.reference(),
        &target.key,
        text(args, "body").unwrap_or_default(),
        text(args, "audience"),
    )
    .await?;
    ok(target.identity())
}

pub async fn set_issue_state(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    access::capability_writer(state, caller).await?;
    let target = resolve_target(state, caller, args, text(args, "projectId")).await?;
    service::set_state(
        state,
        &target.reference(),
        &target.key,
        text(args, "state").unwrap_or_default(),
    )
    .await?;
    ok(target.identity())
}

/// `threadIssueKeyOf`.
fn key_of(tracker: &str, host: &str, scope: &str, key: &str) -> String {
    format!(
        "{tracker}\u{0}{}\u{0}{}\u{0}{}",
        host.trim().to_lowercase(),
        scope.trim().to_lowercase(),
        key.trim()
    )
}

fn linked_issue<'a>(thread: &'a Value, target: &Resolved) -> Option<&'a Value> {
    let wanted = key_of(&target.tracker, &target.host, &target.scope, &target.key);
    thread["issues"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|link| {
            key_of(
                link["tracker"].as_str().unwrap_or_default(),
                link["host"].as_str().unwrap_or_default(),
                link["scope"].as_str().unwrap_or_default(),
                link["key"].as_str().unwrap_or_default(),
            ) == wanted
        })
}

fn command_id(tag: &str, thread_id: &str) -> String {
    format!(
        "server:thread-issue-{tag}:{thread_id}:{}",
        uuid::Uuid::new_v4()
    )
}

async fn dispatch(state: &SharedState, command: Value) -> Result<(), Value> {
    state
        .orchestrator
        .dispatch_json(command)
        .await
        .map(|_| ())
        .map_err(|_| link_failed("The orchestrator refused the command."))
}

pub async fn link_issue(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let thread_id = text(args, "threadId");
    access::writes_threads(state, caller, &[thread_id]).await?;
    let thread = require_thread(state, caller, thread_id).await?;
    let project_id = text(args, "projectId")
        .map(str::to_owned)
        .unwrap_or_else(|| str_of(&thread, "projectId"));
    let target = resolve_target(state, caller, args, Some(&project_id)).await?;
    if !target.writable && target.project_id != project_id {
        return Err(json!({
            "_tag": "IssueOperationError",
            "operation": "link",
            "detail": format!("Project {project_id} has no {} issue tracker for {}.", target.host, target.scope),
        }));
    }
    let issue = match &target.issue {
        Some(issue) => issue.clone(),
        None => service::link_metadata(state, &target.reference(), &target.key).await?,
    };
    let url = target.url.clone().unwrap_or_else(|| str_of(&issue, "url"));
    let id = str_of(&thread, "id");
    let current = access::shell(state, &id).await.ok().flatten();
    let already_linked = current
        .as_ref()
        .is_some_and(|t| linked_issue(t, &target).is_some());
    if !already_linked {
        dispatch(
            state,
            json!({
                "type": "thread.issue.link",
                "commandId": command_id("link", &id),
                "threadId": id,
                "tracker": target.tracker,
                "host": target.host,
                "scope": target.scope,
                "key": target.key,
                "projectId": target.project_id,
                "url": url,
                "displayKey": issue["displayKey"],
                "title": issue["title"],
                "source": "agent",
            }),
        )
        .await?;
    }
    let mut out = target.identity();
    out["url"] = json!(url);
    out["alreadyLinked"] = json!(already_linked);
    ok(out)
}

pub async fn unlink_issue(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let thread_id = text(args, "threadId");
    access::writes_threads(state, caller, &[thread_id]).await?;
    let thread = require_thread(state, caller, thread_id).await?;
    let project_id = text(args, "projectId")
        .map(str::to_owned)
        .unwrap_or_else(|| str_of(&thread, "projectId"));
    let target = resolve_target(state, caller, args, Some(&project_id)).await?;
    let Some(existing) = linked_issue(&thread, &target).cloned() else {
        let mut out = target.identity();
        out["wasLinked"] = json!(false);
        return ok(out);
    };
    let id = str_of(&thread, "id");
    let current = access::shell(state, &id).await.ok().flatten();
    let was_linked = current
        .as_ref()
        .is_some_and(|t| linked_issue(t, &target).is_some());
    if was_linked {
        dispatch(
            state,
            json!({
                "type": "thread.issue.unlink",
                "commandId": command_id("unlink", &id),
                "threadId": id,
                "tracker": target.tracker,
                "host": target.host,
                "scope": target.scope,
                "key": target.key,
            }),
        )
        .await?;
    }
    let mut out = target.identity();
    out["url"] = existing["url"].clone();
    out["wasLinked"] = json!(was_linked);
    ok(out)
}

pub async fn list_thread_issues(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let thread = require_thread(state, caller, text(args, "threadId")).await?;
    let issues: Vec<Value> = thread["issues"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|link| {
            let mut out = Map::new();
            for key in [
                "projectId",
                "tracker",
                "host",
                "scope",
                "key",
                "url",
                "source",
                "displayKey",
                "title",
            ] {
                out.insert(key.into(), link[key].clone());
            }
            Value::Object(out)
        })
        .collect();
    ok(json!({"issues": issues}))
}
