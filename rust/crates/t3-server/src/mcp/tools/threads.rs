//! Thread tools (`toolkits/thread`, `toolkits/orchestrator`, `OrchestratorMcpService`):
//! `t3_thread_list`, `t3_pending_request`, `t3_queue`, `t3_thread_configure`,
//! `t3_thread_interrupt`.

use serde_json::{Map, Value, json};

use super::access::{
    self, Context, required, sequence, target_thread, thread_not_found, unavailable,
};
use super::{failure, ok};
use crate::SharedState;
use crate::mcp::{Caller, ToolResult};
use crate::orchestration::shell::{Location, read_thread_shells};
use crate::orchestration::{locale_compare, str_field};

const DEFAULT_THREAD_LIST_LIMIT: usize = 10;
const PULL_REQUEST_PREVIEW_LIMIT: usize = 5;
const LIVE_STATUSES: [&str; 5] = ["queued", "preparing", "starting", "running", "waiting"];

pub(super) fn ms(value: &Value) -> Option<i64> {
    value.as_str().and_then(crate::time::parse_iso)
}

/// `isSnoozed` (`ProjectionStore`), as the sidebar decides it.
pub(crate) fn is_snoozed(shell: &Value, now_ms: i64) -> bool {
    let Some(until) = ms(&shell["snoozedUntil"]) else {
        return false;
    };
    if until <= now_ms {
        return false;
    }
    if shell["pendingGuestMessageCount"].as_i64().unwrap_or(0) > 0 {
        return false;
    }
    let snoozed_at = ms(&shell["snoozedAt"]);
    let request = &shell["pendingRuntimeRequest"];
    if !request.is_null()
        && (request["kind"] != "user_input"
            || snoozed_at.is_none()
            || ms(&request["createdAt"]).unwrap_or(0) > snoozed_at.unwrap_or(0))
    {
        return false;
    }
    let completed = ms(&shell["latestRunCompletedAt"]);
    let woke_on_error = shell["status"] == "failed"
        && (snoozed_at.is_none() || completed.is_some_and(|c| c > snoozed_at.unwrap_or(0)));
    !woke_on_error
}

/// `backgroundWorkHoldsCompletion`.
pub(crate) fn background_holds_completion(tasks: &Value) -> bool {
    tasks.as_array().is_some_and(|tasks| {
        tasks.iter().any(|task| {
            task["awaited"] == true
                || matches!(task["kind"].as_str(), Some("subagent" | "background_task"))
        })
    })
}

/// `threadStatus`: awaited background work keeps a thread live after its turn ends.
pub(super) fn thread_status(shell: &Value) -> Value {
    if !shell["activityRunStatus"].is_null() && shell.get("activityRunStatus").is_some() {
        return shell["activityRunStatus"].clone();
    }
    if shell["status"] == "failed" {
        return shell["status"].clone();
    }
    if background_holds_completion(&shell["pendingBackgroundTasks"]) {
        json!("waiting")
    } else {
        shell["status"].clone()
    }
}

pub(super) fn settled(shell: &Value) -> bool {
    shell["settledOverride"] == "settled"
}

/// `threadPullRequests` with links.
pub(super) fn pull_requests(shell: &Value) -> Map<String, Value> {
    let visible: Vec<&Value> = shell["pullRequests"]
        .as_array()
        .map(|links| {
            links
                .iter()
                .filter(|link| link["source"] != "stack-dismissed")
                .collect()
        })
        .unwrap_or_default();
    let state = |link: &Value| link["snapshot"]["state"].clone();
    let mut open: Vec<&Value> = visible
        .iter()
        .copied()
        .filter(|link| {
            !matches!(
                link["snapshot"]["state"].as_str(),
                Some("merged" | "closed")
            )
        })
        .collect();
    let updated = |link: &Value| {
        link["snapshot"]["updatedAt"]
            .as_str()
            .or(link["linkedAt"].as_str())
            .and_then(crate::time::parse_iso)
            .unwrap_or(0)
    };
    let open_count = open.len();
    open.sort_by(|left, right| {
        let watched = |link: &Value| i32::from(link.get("watch").is_some_and(|w| !w.is_null()));
        (watched(right) - watched(left))
            .cmp(&0)
            .then_with(|| updated(right).cmp(&updated(left)))
    });
    let previews: Vec<Value> = open
        .into_iter()
        .take(PULL_REQUEST_PREVIEW_LIMIT)
        .map(|link| {
            let watch = link.get("watch").filter(|w| !w.is_null());
            json!({
                "host": link["host"].as_str().unwrap_or_default().trim().to_lowercase(),
                "repository": link["repository"],
                "number": link["number"],
                "url": link["url"],
                "source": link["source"],
                "state": state(link),
                "watching": watch.is_some(),
                "watchStartedAt": watch.map_or(Value::Null, |w| w["startedAt"].clone()),
            })
        })
        .collect();
    let mut out = Map::new();
    out.insert("pullRequests".into(), Value::Array(previews));
    out.insert("pullRequestCount".into(), json!(visible.len()));
    out.insert("openPullRequestCount".into(), json!(open_count));
    out
}

/// `threadBackgroundWork`: provider-internal links stay out of agent results.
pub(super) fn background_work(shell: &Value) -> (Value, Value) {
    let tasks: Vec<Value> = shell["pendingBackgroundTasks"]
        .as_array()
        .map(|tasks| {
            tasks
                .iter()
                .map(|task| {
                    let mut out = Map::new();
                    out.insert("taskId".into(), task["taskId"].clone());
                    out.insert("kind".into(), task["kind"].clone());
                    if let Some(description) = task.get("description") {
                        out.insert("description".into(), description.clone());
                    }
                    if let Some(awaited) = task.get("awaited") {
                        out.insert("awaited".into(), awaited.clone());
                    }
                    if task["kind"] == "subagent"
                        && let Some(child) = task.get("childThreadId")
                    {
                        out.insert("childThreadId".into(), child.clone());
                    }
                    Value::Object(out)
                })
                .collect()
        })
        .unwrap_or_default();
    (
        json!(shell["blockedOnThreadWait"] == true),
        Value::Array(tasks),
    )
}

/// `listItemFromShell`.
fn list_item(state: &SharedState, caller: &Caller, shell: &Value, now_ms: i64) -> Value {
    let id = shell["id"].as_str().unwrap_or_default();
    let title = shell["title"].as_str().unwrap_or_default();
    let mut item = Map::new();
    let mut put = |key: &str, value: Value| {
        item.insert(key.to_owned(), value);
    };
    put("threadId", json!(id));
    put("projectId", shell["projectId"].clone());
    put("title", json!(title));
    put(
        "link",
        json!(access::caller_thread_link(state, caller, id, Some(title))),
    );
    put("createdBy", shell["createdBy"].clone());
    put("creationSource", shell["creationSource"].clone());
    put("status", thread_status(shell));
    put("latestRunId", shell["latestRunId"].clone());
    put(
        "providerInstanceId",
        shell["modelSelection"]["instanceId"].clone(),
    );
    put("model", shell["modelSelection"]["model"].clone());
    put("runtimeMode", shell["runtimeMode"].clone());
    put("interactionMode", shell["interactionMode"].clone());
    put(
        "linkedPullRequest",
        shell
            .get("linkedPullRequest")
            .cloned()
            .unwrap_or(Value::Null),
    );
    for (key, value) in pull_requests(shell) {
        put(&key, value);
    }
    let is_settled = settled(shell);
    put("settled", json!(is_settled));
    put(
        "settledAt",
        if is_settled {
            shell["settledAt"].clone()
        } else {
            Value::Null
        },
    );
    let snoozed = is_snoozed(shell, now_ms);
    put("snoozed", json!(snoozed));
    put(
        "snoozedUntil",
        if snoozed {
            shell["snoozedUntil"].clone()
        } else {
            Value::Null
        },
    );
    put(
        "pinned",
        json!(shell.get("pinnedAt").is_some_and(|p| !p.is_null())),
    );
    if caller.flags.thread_groups
        && let Some(group) = shell.get("group").filter(|g| !g.is_null())
    {
        put("group", group.clone());
    }
    let (blocked, tasks) = background_work(shell);
    put("blockedOnThreadWait", blocked);
    put("pendingBackgroundTasks", tasks);
    put(
        "waitingForInput",
        json!(!shell["pendingRuntimeRequest"].is_null()),
    );
    put("parentThreadId", shell["lineage"]["parentThreadId"].clone());
    put(
        "relationshipToParent",
        shell["lineage"]["relationshipToParent"].clone(),
    );
    if is_native_subagent(shell) {
        put("readOnly", json!(true));
    }
    if let Some(from) = shell.get("delegatedFrom").filter(|d| !d.is_null()) {
        put("delegatedFrom", from.clone());
    }
    put("itemCount", shell["visibleItemCount"].clone());
    put("createdAt", shell["createdAt"].clone());
    put("updatedAt", shell["updatedAt"].clone());
    Value::Object(item)
}

/// `isProviderNativeSubagentThread`.
pub(super) fn is_native_subagent(shell: &Value) -> bool {
    shell["lineage"]["relationshipToParent"] == "subagent" && shell["creationSource"] == "provider"
}

/// `isListedThreadLineage` and not `isDelegatedAppThread`.
fn is_listed(shell: &Value) -> bool {
    let lineage = &shell["lineage"];
    lineage["relationshipToParent"] != "subagent"
        && lineage["sideChat"] != true
        && lineage["workflowStep"] != true
        && shell.get("delegatedFrom").is_none_or(Value::is_null)
}

/// `OrchestratorMcpService.loadCaller`: the capability, then the calling thread's shell.
pub(super) async fn service_caller(state: &SharedState, caller: &Caller) -> Result<Context, Value> {
    access::require_orchestration(caller)?;
    access::load_caller(state, caller).await
}

async fn project_exists(state: &SharedState, project_id: &str) -> Result<bool, Value> {
    let id = project_id.to_owned();
    state
        .read(move |connection| {
            connection.query_row(
                "SELECT EXISTS (SELECT 1 FROM projection_projects
                 WHERE project_id = ?1 AND deleted_at IS NULL)",
                [id],
                |row| row.get(0),
            )
        })
        .await
        .map_err(|error| {
            failure(
                "orchestration_error",
                &format!("Unable to read project {project_id}: {error}"),
            )
        })
}

pub async fn list(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let context = service_caller(state, caller).await?;
    let all_projects = args["allProjects"] == true;
    let project_id = if all_projects {
        None
    } else {
        match (str_field(args, "projectId"), &context.shell) {
            (Some(id), _) => Some(id.to_owned()),
            (None, Some(shell)) => str_field(shell, "projectId").map(str::to_owned),
            (None, None) => {
                return Err(failure(
                    "target_required",
                    "Pass projectId, or allProjects: true for every project. This MCP client is not running inside a T3 thread.",
                ));
            }
        }
    };
    if !all_projects
        && let Some(id) = str_field(args, "projectId")
        && !project_exists(state, id).await?
    {
        return Err(failure(
            "invalid_request",
            &format!("Project {id} was not found."),
        ));
    }
    let include_subagents = args["includeSubagents"] != false;
    let shells = state
        .read(|connection| read_thread_shells(connection, Location::Active))
        .await
        .map_err(|error| {
            failure(
                "orchestration_error",
                &format!("Unable to list threads: {error}"),
            )
        })?;
    let mut threads: Vec<Value> = shells
        .into_iter()
        .filter(|shell| {
            project_id
                .as_deref()
                .is_none_or(|id| str_field(shell, "projectId") == Some(id))
        })
        .filter(|shell| {
            if include_subagents {
                shell["lineage"]["sideChat"] != true
            } else {
                is_listed(shell)
            }
        })
        .collect();
    threads.sort_by(|left, right| {
        ms(&right["updatedAt"])
            .cmp(&ms(&left["updatedAt"]))
            .then_with(|| {
                locale_compare(
                    str_field(right, "id").unwrap_or_default(),
                    str_field(left, "id").unwrap_or_default(),
                )
            })
    });
    let now_ms = crate::time::now_ms();
    let statuses: Option<Vec<&str>> = args["statuses"]
        .as_array()
        .filter(|s| !s.is_empty())
        .map(|s| s.iter().filter_map(Value::as_str).collect());
    let title_contains = str_field(args, "titleContains").map(str::to_lowercase);
    let snoozed = args.get("snoozed").and_then(Value::as_bool);
    let settled_filter = args.get("settled").and_then(Value::as_bool);
    let live_only = statuses
        .as_ref()
        .is_some_and(|s| s.iter().all(|status| LIVE_STATUSES.contains(status)));
    let candidates: Vec<Value> = threads
        .into_iter()
        .filter(|shell| !live_only || shell_may_be_live(shell))
        .filter(|shell| settled_filter.is_none_or(|want| settled(shell) == want))
        .filter(|shell| {
            title_contains.as_deref().is_none_or(|needle| {
                str_field(shell, "title")
                    .unwrap_or_default()
                    .to_lowercase()
                    .contains(needle)
            })
        })
        .filter(|shell| {
            snoozed != Some(true) || ms(&shell["snoozedUntil"]).is_some_and(|u| u > now_ms)
        })
        .collect();
    let cursor = args["cursor"].as_u64().unwrap_or(0) as usize;
    let limit = args["limit"]
        .as_u64()
        .map_or(DEFAULT_THREAD_LIST_LIMIT, |l| l as usize);
    let filtered: Vec<Value> = if statuses.is_none() && snoozed.is_none() {
        candidates
    } else {
        candidates
            .into_iter()
            .filter(|shell| {
                statuses.as_ref().is_none_or(|statuses| {
                    thread_status(shell)
                        .as_str()
                        .is_some_and(|status| statuses.contains(&status))
                })
            })
            .filter(|shell| snoozed.is_none_or(|want| is_snoozed(shell, now_ms) == want))
            .collect()
    };
    let total = filtered.len();
    let page: Vec<Value> = filtered
        .iter()
        .skip(cursor)
        .take(limit)
        .map(|shell| list_item(state, caller, shell, now_ms))
        .collect();
    let next_cursor = if cursor + limit < total {
        json!(cursor + limit)
    } else {
        Value::Null
    };
    ok(json!({
        "projectId": project_id,
        "currentThreadId": context.shell.as_ref().map_or(Value::Null, |s| s["id"].clone()),
        "threads": page,
        "nextCursor": next_cursor,
        "total": total,
    }))
}

/// The shell index's `mayBeLive`: anything that could hold a live status.
/// `t3_thread_search` (`ThreadSearch.searchThreads`): titles, then message text.
pub async fn search(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let context = access::read_caller(state, caller).await?;
    let query = crate::orchestration::search::js::string(crate::orchestration::search::js::trim(
        &crate::orchestration::search::js::u16s(str_field(args, "query").unwrap_or_default()),
    ));
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let limit = args["limit"].as_f64().map_or(50, |limit| limit as usize);
    let project_id = str_field(args, "projectId").map(str::to_owned).or_else(|| {
        context
            .shell
            .as_ref()
            .and_then(|shell| str_field(shell, "projectId").map(str::to_owned))
    });
    let matches = state
        .read(move |connection| {
            crate::orchestration::search::search_threads(
                connection,
                &query,
                limit,
                project_id.as_deref(),
            )
        })
        .await
        .map_err(|_| unavailable())?;
    let matches: Vec<Value> = matches
        .into_iter()
        .map(|found| {
            let thread_id = str_field(&found, "threadId").unwrap_or_default();
            let link =
                access::caller_thread_link(state, caller, thread_id, str_field(&found, "title"));
            let mut out = Map::new();
            for key in ["threadId", "projectId", "title"] {
                out.insert(key.into(), found[key].clone());
            }
            out.insert("link".into(), json!(link));
            for key in ["source", "snippet", "messageCreatedAt"] {
                if let Some(value) = found.get(key) {
                    out.insert(key.into(), value.clone());
                }
            }
            Value::Object(out)
        })
        .collect();
    ok(json!({
        "currentThreadId": caller.thread.as_ref().map(|thread| thread.thread_id.clone()),
        "matches": matches,
    }))
}

fn shell_may_be_live(shell: &Value) -> bool {
    !shell["activeRunId"].is_null()
        || !shell["activityRunStatus"].is_null() && shell.get("activityRunStatus").is_some()
        || background_holds_completion(&shell["pendingBackgroundTasks"])
        || LIVE_STATUSES.contains(&shell["status"].as_str().unwrap_or_default())
}

/// `readThread` (threadAccess): the named thread, else the caller's own, with its records.
async fn read_target(
    state: &SharedState,
    caller: &Caller,
    thread_id: Option<&str>,
) -> Result<(Context, Value), Value> {
    let context = access::read_caller(state, caller).await?;
    let target = target_thread(&context, thread_id)?;
    match access::shell(state, &target).await? {
        Some(shell) => Ok((context, shell)),
        None => Err(thread_not_found(caller, "The thread was not found.")),
    }
}

fn payloads(
    connection: &rusqlite::Connection,
    sql: &str,
    key: &str,
) -> rusqlite::Result<Vec<Value>> {
    let mut statement = connection.prepare(sql)?;
    let rows = statement.query_map([key], |row| row.get::<_, String>(0))?;
    rows.map(|text| crate::orchestration::parse_payload(&text?))
        .collect()
}

async fn thread_rows(
    state: &SharedState,
    sql: &'static str,
    thread_id: &str,
) -> Result<Vec<Value>, Value> {
    let id = thread_id.to_owned();
    state
        .read(move |connection| payloads(connection, sql, &id))
        .await
        .map_err(|_| unavailable())
}

/// `readQuestion`: a pending user-input request and its card.
async fn read_question(
    state: &SharedState,
    thread_id: &str,
    request_id: &str,
) -> Result<Value, Value> {
    let requests = thread_rows(
        state,
        "SELECT payload_json FROM orchestration_v2_projection_runtime_requests
         WHERE thread_id = ?1 AND kind = 'user_input'",
        thread_id,
    )
    .await?;
    let items = thread_rows(
        state,
        "SELECT payload_json FROM orchestration_v2_projection_turn_items
         WHERE thread_id = ?1 AND type = 'user_input_request'",
        thread_id,
    )
    .await?;
    let request = requests.iter().find(|r| r["id"] == request_id);
    let item = items.iter().find(|i| i["requestId"] == request_id);
    let (Some(request), Some(item)) = (request, item) else {
        return Err(failure(
            "invalid_request",
            "The pending user-input request was not found.",
        ));
    };
    match request["status"].as_str() {
        Some("pending") => Ok(item.clone()),
        Some("resolved") => Err(failure(
            "invalid_request",
            "The user-input request was already answered.",
        )),
        status => Err(failure(
            "invalid_request",
            &format!(
                "The user-input request is no longer pending ({}).",
                status.unwrap_or_default()
            ),
        )),
    }
}

pub async fn pending_request(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let action = str_field(args, "action").unwrap_or_default();
    let thread_id = str_field(args, "threadId");
    if action != "respond" {
        let (_, shell) = read_target(state, caller, thread_id).await?;
        let id = str_field(&shell, "id").unwrap_or_default().to_owned();
        if action == "list" {
            let requests = thread_rows(
                state,
                "SELECT payload_json FROM orchestration_v2_projection_runtime_requests
                 WHERE thread_id = ?1 ORDER BY created_at, rowid",
                &id,
            )
            .await?;
            let ids: Vec<Value> = requests
                .iter()
                .filter(|r| r["kind"] == "user_input" && r["status"] == "pending")
                .map(|r| r["id"].clone())
                .collect();
            return ok(json!({"requestIds": ids}));
        }
        let request_id = required(args, "requestId")?.as_str().unwrap_or_default();
        let item = read_question(state, &id, request_id).await?;
        return ok(json!({"requestId": request_id, "questions": item["questions"]}));
    }
    access::writes_threads(state, caller, &[thread_id]).await?;
    let request_id = required(args, "requestId")?
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let answers = required(args, "answers")?.clone();
    let (_, shell) = read_target(state, caller, thread_id).await?;
    let id = str_field(&shell, "id").unwrap_or_default().to_owned();
    let item = read_question(state, &id, &request_id).await?;
    let question_ids: Vec<&str> = item["questions"]
        .as_array()
        .map(|q| q.iter().filter_map(|q| q["id"].as_str()).collect())
        .unwrap_or_default();
    let answers = normalize_answer_keys(&answers, &question_ids);
    let command = json!({
        "type": "runtime-request.respond",
        "threadId": id,
        "commandId": access::new_command_id(),
        "requestId": request_id,
        "answers": answers,
        "createdBy": "agent",
        "creationSource": "mcp",
    });
    dispatch(state, command).await
}

/// `normalizeAnswerKeys`: a key wrapped in quotes names the question it unwraps to.
fn normalize_answer_keys(answers: &Value, question_ids: &[&str]) -> Value {
    let Some(entries) = answers.as_object() else {
        return answers.clone();
    };
    let unwrap = |key: &str| -> Option<String> {
        if key.len() < 2 || !key.starts_with('"') || !key.ends_with('"') {
            return None;
        }
        if let Ok(Value::String(parsed)) = serde_json::from_str::<Value>(key)
            && question_ids.contains(&parsed.as_str())
        {
            return Some(parsed);
        }
        let stripped = &key[1..key.len() - 1];
        question_ids
            .contains(&stripped)
            .then(|| stripped.to_owned())
    };
    let mut remapped: Vec<(String, String)> = Vec::new();
    for key in entries.keys() {
        if question_ids.contains(&key.as_str()) {
            continue;
        }
        if let Some(target) = unwrap(key)
            && !entries.contains_key(&target)
        {
            remapped.push((key.clone(), target));
        }
    }
    if remapped.is_empty() {
        return answers.clone();
    }
    let count = |target: &str| remapped.iter().filter(|(_, t)| t == target).count();
    let mut out = Map::new();
    for (key, value) in entries {
        match remapped.iter().find(|(k, _)| k == key) {
            Some((_, target)) if count(target) == 1 => {
                out.insert(target.clone(), value.clone());
            }
            _ => {
                out.insert(key.clone(), value.clone());
            }
        }
    }
    Value::Object(out)
}

/// `threads.dispatch`, mapped as `dispatchFailure` maps refusals.
async fn dispatch(state: &SharedState, command: Value) -> ToolResult {
    match state.orchestrator.dispatch_json(command).await {
        Ok(at) => ok(sequence(at)),
        Err(crate::orchestration::engine::CommitError::Refused(refusal))
            if !refusal.0.is_empty() =>
        {
            Err(failure(
                "orchestration_error",
                &refusal.0.chars().take(1000).collect::<String>(),
            ))
        }
        Err(_) => Err(unavailable()),
    }
}

/// `cutQueuedText` by code points (grapheme clusters are kept whole in TS; ASCII agrees).
fn cut_text(text: &str, limit: usize) -> (String, bool) {
    if text.chars().count() <= limit {
        (text.to_owned(), false)
    } else {
        (text.chars().take(limit).collect(), true)
    }
}

pub async fn queue(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let action = str_field(args, "action").unwrap_or_default();
    let thread_id = str_field(args, "threadId");
    if matches!(action, "list" | "read") {
        let (_, shell) = read_target(state, caller, thread_id).await?;
        let id = str_field(&shell, "id").unwrap_or_default().to_owned();
        let runs = thread_rows(
            state,
            "SELECT payload_json FROM orchestration_v2_projection_runs
             WHERE thread_id = ?1 AND status = 'queued'",
            &id,
        )
        .await?;
        let messages = thread_rows(
            state,
            "SELECT m.payload_json FROM orchestration_v2_projection_messages m
             WHERE m.thread_id = ?1 AND m.message_id IN (
               SELECT json_extract(r.payload_json, '$.userMessageId')
               FROM orchestration_v2_projection_runs r
               WHERE r.thread_id = m.thread_id AND r.status = 'queued')",
            &id,
        )
        .await?;
        let entry = |run_id: &str, limit: usize| -> Option<Value> {
            let run = runs.iter().find(|r| r["id"] == run_id)?;
            let message = messages.iter().find(|m| m["id"] == run["userMessageId"])?;
            let (text, truncated) = cut_text(message["text"].as_str().unwrap_or_default(), limit);
            Some(json!({"queuedRunId": run_id, "text": text, "truncated": truncated}))
        };
        if action == "list" {
            let mut ordered: Vec<&Value> = runs.iter().collect();
            ordered.sort_by(|a, b| {
                a["queuePosition"]
                    .as_f64()
                    .unwrap_or(f64::MAX)
                    .total_cmp(&b["queuePosition"].as_f64().unwrap_or(f64::MAX))
                    .then_with(|| {
                        a["ordinal"]
                            .as_i64()
                            .unwrap_or(0)
                            .cmp(&b["ordinal"].as_i64().unwrap_or(0))
                    })
            });
            let cursor = args["cursor"].as_u64().unwrap_or(0) as usize;
            let end = cursor + args["limit"].as_u64().unwrap_or(20) as usize;
            let items: Vec<Value> = ordered
                .iter()
                .skip(cursor)
                .take(end.saturating_sub(cursor))
                .filter_map(|run| entry(run["id"].as_str().unwrap_or_default(), 1000))
                .collect();
            return ok(json!({
                "items": items,
                "nextCursor": if end < ordered.len() { json!(end) } else { Value::Null },
            }));
        }
        let run_id = required(args, "queuedRunId")?.as_str().unwrap_or_default();
        return match entry(run_id, 16000) {
            Some(found) => ok(found),
            None => Err(failure(
                "invalid_request",
                "The queued message was not found.",
            )),
        };
    }
    access::writes_threads(state, caller, &[thread_id]).await?;
    let run_id = required(args, "queuedRunId")?
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let (_, shell) = read_target(state, caller, thread_id).await?;
    let id = str_field(&shell, "id").unwrap_or_default().to_owned();
    let mut command = json!({"commandId": access::new_command_id(), "threadId": id});
    match action {
        "edit" => {
            command["type"] = json!("queued-run.edit");
            command["runId"] = json!(run_id);
            command["text"] = required(args, "text")?.clone();
        }
        "reorder" => {
            command["type"] = json!("queued-run.reorder");
            command["runId"] = json!(run_id);
            command["beforeRunId"] = required(args, "beforeRunId")?.clone();
        }
        "promote_to_steer" => {
            command["type"] = json!("queued-message.promote-to-steer");
            command["queuedRunId"] = json!(run_id);
            command["targetRunId"] = required(args, "targetRunId")?.clone();
        }
        _ => {
            command["type"] = json!("queued-run.cancel");
            command["runId"] = json!(run_id);
        }
    }
    dispatch(state, command).await
}

pub async fn configure(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let thread_id = str_field(args, "threadId");
    if args.get("modelSelection").is_none() {
        let (_, shell) = read_target(state, caller, thread_id).await?;
        return ok(json!({
            "threadId": shell["id"],
            "modelSelection": shell["modelSelection"],
            "runtimeMode": shell["runtimeMode"],
            "interactionMode": shell["interactionMode"],
        }));
    }
    access::writes_threads(state, caller, &[thread_id]).await?;
    let (_, shell) = read_target(state, caller, thread_id).await?;
    let selection = args["modelSelection"].clone();
    let current_instance = shell["providerInstanceId"].as_str().unwrap_or_default();
    // `modelSelectionCommandType`: another instance is a provider switch.
    let kind = if selection["instanceId"].as_str() == Some(current_instance) {
        "thread.model.set"
    } else {
        "thread.provider.switch"
    };
    dispatch(
        state,
        json!({
            "type": kind,
            "threadId": shell["id"],
            "commandId": access::new_command_id(),
            "modelSelection": selection,
        }),
    )
    .await
}

/// `send_to_user` (`toolkits/message`): the client shows the message; the call only confirms it.
pub async fn send_to_user(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    if caller.thread.is_none() {
        return Err(failure(
            "thread_credential_required",
            "This tool acts as the calling T3 thread, so it needs an agent running inside T3 Code. This MCP client signed in from outside a thread.",
        ));
    }
    access::writing_caller(state, caller).await?;
    ok(json!({
        "sentMessage": args["message"],
        "message": "Shown to the user. Don't repeat it.",
    }))
}

/// `t3_thread_group`: joining a group is safe to repeat; moving a grouped thread is the user's.
pub async fn group(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let thread_id = str_field(args, "threadId");
    access::writes_threads(state, caller, &[thread_id]).await?;
    // The tool is hidden while the setting is off; a call that still arrives is refused here too.
    if !caller.flags.thread_groups {
        return Err(failure(
            "capability_denied",
            "Thread groups is off on this machine. The user can turn it on in its Settings → Labs.",
        ));
    }
    let (_, shell) = read_target(state, caller, thread_id).await?;
    let current = shell.get("group").cloned().unwrap_or(Value::Null);
    let requested = args.get("group").filter(|g| !g.is_null());
    let grouping = args["action"] == "group";
    if grouping && requested.is_none() {
        return Err(failure(
            "invalid_request",
            "group requires `group` with an id and name.",
        ));
    }
    if grouping && !current.is_null() && requested.is_some_and(|g| g["id"] != current["id"]) {
        return Err(failure(
            "invalid_request",
            &format!(
                "Thread is already in the group \"{}\" ({}). Use ungroup first to move it.",
                current["name"].as_str().unwrap_or_default(),
                current["id"].as_str().unwrap_or_default()
            ),
        ));
    }
    let mut command = json!({
        "commandId": access::new_command_id(),
        "threadId": shell["id"],
        "type": "thread.group.set",
    });
    match requested.filter(|_| grouping) {
        Some(group) => {
            command["group"] = group.clone();
            command["expectedGroup"] = current;
        }
        None => command["group"] = Value::Null,
    }
    dispatch(state, command).await
}

/// `stableCommandId`.
fn stable_command_id(caller: &Caller, key: &str, operation: &str) -> String {
    let part = uri_component;
    format!(
        "command:mcp:{}:{}:{}",
        part(&caller.request_namespace()),
        part(operation),
        part(key)
    )
}

/// `encodeURIComponent`.
pub fn uri_component(value: &str) -> String {
    let mut out = String::new();
    for byte in value.as_bytes() {
        let c = *byte as char;
        if c.is_ascii_alphanumeric() || "-_.!~*'()".contains(c) {
            out.push(c);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn terminal_run_status(status: &str) -> bool {
    matches!(
        status,
        "completed" | "interrupted" | "failed" | "cancelled" | "rolled_back"
    )
}

pub async fn interrupt(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let thread_id = str_field(args, "threadId").unwrap_or_default().to_owned();
    let context = access::writes_threads(state, caller, &[Some(&thread_id)]).await?;
    access::require_orchestration(caller)?;
    let Some(target) = access::shell(state, &thread_id).await? else {
        return Err(thread_not_found(
            caller,
            &format!("Thread {thread_id} was not found."),
        ));
    };
    access::assert_target_within_limits(caller, &context.limits, &target)?;
    let key = str_field(args, "clientRequestId")
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let reason = match str_field(args, "reason") {
        None => "Stopped by an agent".to_owned(),
        Some(reason) => format!("Stopped by an agent: {reason}"),
    };
    if args["stop"] == true {
        let command_id = stable_command_id(caller, &key, "thread-stop");
        let before = latest_sequence(state).await;
        state
            .orchestrator
            .dispatch_json(json!({
                "type": "thread.stop",
                "commandId": command_id,
                "threadId": thread_id,
                "stopDelegatedTasks": false,
                "reason": reason,
            }))
            .await
            .map_err(|_| {
                failure(
                    "orchestration_error",
                    &format!("Unable to stop thread {thread_id}."),
                )
            })?;
        let interrupted = interrupted_run(state, &thread_id, &command_id, before).await;
        return ok(json!({
            "threadId": thread_id,
            "runId": interrupted,
            "status": if interrupted.is_null() { "no_active_run" } else { "interrupt_requested" },
        }));
    }
    let runs = thread_rows(
        state,
        "SELECT payload_json FROM orchestration_v2_projection_runs WHERE thread_id = ?1",
        &thread_id,
    )
    .await?;
    let run_id = str_field(args, "runId");
    let explicit = run_id.and_then(|id| runs.iter().find(|r| r["id"] == id));
    if let (Some(id), None) = (run_id, explicit) {
        return Err(failure(
            "run_not_found",
            &format!("Run {id} does not belong to thread {thread_id}."),
        ));
    }
    if let Some(run) = explicit
        && terminal_run_status(run["status"].as_str().unwrap_or_default())
    {
        return ok(json!({"threadId": thread_id, "runId": run["id"], "status": run["status"]}));
    }
    let command_id = stable_command_id(caller, &key, "thread-interrupt");
    if let Some(run) = explicit.filter(|r| r["status"] == "queued") {
        state
            .orchestrator
            .dispatch_json(json!({
                "type": "queued-run.cancel",
                "commandId": command_id,
                "threadId": thread_id,
                "runId": run["id"],
            }))
            .await
            .map_err(|error| {
                failure(
                    "orchestration_error",
                    &format!("Unable to interrupt thread {thread_id}: {error}"),
                )
            })?;
        return ok(
            json!({"threadId": thread_id, "runId": run["id"], "status": "interrupt_requested"}),
        );
    }
    let active = runs
        .iter()
        .filter(|r| {
            matches!(
                r["status"].as_str(),
                Some("preparing" | "starting" | "running" | "waiting")
            )
        })
        .max_by_key(|r| r["ordinal"].as_i64().unwrap_or(0));
    let Some(active) = active else {
        if run_id.is_none() {
            return ok(json!({"threadId": thread_id, "runId": null, "status": "no_active_run"}));
        }
        return Err(failure(
            "thread_not_interruptible",
            &format!(
                "Run {} is not currently interruptible.",
                run_id.unwrap_or_default()
            ),
        ));
    };
    if explicit.is_some_and(|run| run["id"] != active["id"]) {
        return Err(failure(
            "thread_not_interruptible",
            &format!(
                "Run {} is not currently interruptible.",
                run_id.unwrap_or_default()
            ),
        ));
    }
    state
        .orchestrator
        .dispatch_json(json!({
            "type": "run.interrupt",
            "commandId": command_id,
            "threadId": thread_id,
            "runId": active["id"],
            "reason": reason,
        }))
        .await
        .map_err(|error| {
            failure(
                "orchestration_error",
                &format!("Unable to interrupt thread {thread_id}: {error}"),
            )
        })?;
    ok(json!({"threadId": thread_id, "runId": active["id"], "status": "interrupt_requested"}))
}

/// `t3_thread_force_stop` (`OrchestratorMcpService.forceStopThread`).
pub async fn force_stop(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    use crate::orchestration::force_stop::{ForceStopError, force_stop};
    let thread_id = str_field(args, "threadId").unwrap_or_default().to_owned();
    let context = access::writes_threads(state, caller, &[Some(&thread_id)]).await?;
    if caller.thread_id.is_some() {
        return Err(failure(
            "capability_denied",
            "Force stop requires an external MCP client.",
        ));
    }
    let Some(target) = access::shell(state, &thread_id).await? else {
        return Err(thread_not_found(
            caller,
            &format!("Thread {thread_id} was not found."),
        ));
    };
    access::assert_target_within_limits(caller, &context.limits, &target)?;
    match force_stop(&state.orchestrator, &thread_id, str_field(args, "runId")).await {
        Ok(result) => ok(result),
        Err(error) => Err(failure(
            match error {
                ForceStopError::Superseded => "thread_not_interruptible",
                ForceStopError::NotFound | ForceStopError::Failed => "orchestration_error",
            },
            error.message(),
        )),
    }
}

/// `t3_workflow_stop`.
pub async fn workflow_stop(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    use crate::orchestration::force_stop::{StopWorkflowError, stop_workflow};
    let thread_id = str_field(args, "threadId").unwrap_or_default().to_owned();
    access::writes_threads(state, caller, &[Some(&thread_id)]).await?;
    let subagent_id = str_field(args, "subagentId").unwrap_or_default();
    match stop_workflow(&state.orchestrator, &thread_id, subagent_id).await {
        Ok(()) => ok(json!({})),
        Err(error) => Err(failure(
            match error {
                StopWorkflowError::Unavailable | StopWorkflowError::StopFailed => {
                    "orchestration_error"
                }
                _ => "invalid_request",
            },
            error.message(),
        )),
    }
}

/// `t3_background_wait`. Claude can start a turn by itself before T3 starts its run, so a
/// live-run check would refuse the mark.
pub async fn background_wait(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    super::worktree::require_thread_caller(caller, "This tool")?;
    access::read_caller(state, caller).await?;
    let thread_id = super::worktree::require_thread_caller(caller, "t3_background_wait")?;
    let task_ids: Vec<String> = args["taskIds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|id| id.as_str().map(str::to_owned))
        .collect();
    let awaited = args["waiting"].as_bool().unwrap_or(true);
    let needs_user_action = args["needsUserAction"] == true;
    match state
        .orchestrator
        .providers
        .await_background_tasks(&thread_id, &task_ids, awaited, needs_user_action)
        .await
    {
        Ok(result) => ok(result),
        Err((reason, _unmatched_kind)) => {
            let code = match reason {
                "unmatched" => "task_not_found",
                "unsupported" | "user_action_unsupported" => "invalid_request",
                _ => "orchestration_error",
            };
            let message = match reason {
                "unsupported" => "This provider cannot mark background work as awaited.",
                "user_action_unsupported" => {
                    "This provider keeps the thread Working while it waits, so it cannot show that the wait needs the user. Nothing was marked. Tell the user in your message what they must do, then call again without `needsUserAction`."
                }
                "unavailable" => "This thread has no live provider session.",
                "unmatched" => {
                    "None of these IDs is running background work on this thread, so this request registers no wait for them. If the task already finished, read its output now. Otherwise pass the task ID of a background command or Monitor you started. Subagent, Agent tool, and Workflow runs already keep the thread working until they finish, and delegate_task IDs don't go here either."
                }
                _ => "Failed to update the awaited background work.",
            };
            // Node also tells analytics whether the id was ever a task (`unmatchedKind`).
            Err(failure(code, message))
        }
    }
}

async fn latest_sequence(state: &SharedState) -> i64 {
    state
        .read(|connection| {
            connection.query_row(
                "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events",
                [],
                |row| row.get(0),
            )
        })
        .await
        .unwrap_or(0)
}

/// The run a stop interrupted, from the stop's own events.
async fn interrupted_run(
    state: &SharedState,
    thread_id: &str,
    command_id: &str,
    after: i64,
) -> Value {
    let thread = thread_id.to_owned();
    let command = command_id.to_owned();
    state
        .read(move |connection| {
            let mut statement = connection.prepare(
                "SELECT event_type, payload_json FROM orchestration_events
                 WHERE stream_id = ?1 AND command_id = ?2 AND sequence > ?3 ORDER BY sequence",
            )?;
            let rows = statement.query_map(rusqlite::params![thread, command, after], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (kind, payload) = row?;
                let payload = crate::orchestration::parse_payload(&payload)?;
                if (kind == "run.updated" && payload["status"] == "interrupted")
                    || (kind == "turn-item.updated"
                        && payload["type"] == "run_interrupt_request"
                        && !payload["providerTurnId"].is_null())
                {
                    return Ok(payload
                        .get("runId")
                        .or(payload.get("id"))
                        .cloned()
                        .unwrap_or(Value::Null));
                }
            }
            Ok(Value::Null)
        })
        .await
        .unwrap_or(Value::Null)
}
