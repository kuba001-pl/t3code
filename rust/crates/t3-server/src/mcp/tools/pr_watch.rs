//! `watch_pull_request` and `unwatch_pull_request` over T3's `PullRequestWatchService.setWatching`.

use serde_json::{Value, json};

use super::pull_requests::{
    Key, command_id, link_key, links, normalize_key, parse_change_request_url, project_identity,
    require_capability, resolve_target, text,
};
use super::{access, ok};
use crate::SharedState;
use crate::mcp::{Caller, ToolResult};

const CHECKS_ALREADY_PASSED_WATCH_NEXT: &str = "Checks already pass on this head, so no wake will come for them. Act on that now; the watch still wakes you on later changes.";

fn already_ended_next(state: &str) -> String {
    format!(
        "This PR is already {state}, so there is nothing to watch. Report that and end your turn."
    )
}

fn snoozed_unwatch_next(until: &str) -> String {
    format!(
        "This thread stays snoozed until {until}, so it is not back in the user's inbox. If you hand the work back, say the thread is snoozed rather than in their inbox."
    )
}

fn watch_failed() -> Value {
    json!({"_tag": "PullRequestWatchFailedError"})
}

/// `requireThread`: a missing or deleted thread is `PullRequestWatchThreadNotFoundError`, which
/// the toolkit answers as the thread tools do.
async fn require_thread(
    state: &SharedState,
    caller: &Caller,
    thread_id: &str,
) -> Result<Value, Value> {
    match access::shell(state, thread_id).await {
        Ok(Some(shell)) if shell["deletedAt"].is_null() => Ok(shell),
        Ok(_) => Err(access::thread_not_found(
            caller,
            &format!("Thread {thread_id} was not found."),
        )),
        Err(_) => Err(watch_failed()),
    }
}

fn visible_watched(thread: &Value, key: &Key) -> bool {
    links(thread).iter().any(|link| {
        link["source"] != "stack-dismissed" && link_key(link) == *key && !link["watch"].is_null()
    })
}

pub async fn watch_pull_request(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    set_watching(state, caller, args, true).await
}

pub async fn unwatch_pull_request(
    state: &SharedState,
    caller: &Caller,
    args: &Value,
) -> ToolResult {
    set_watching(state, caller, args, false).await
}

#[allow(clippy::too_many_lines)]
async fn set_watching(
    state: &SharedState,
    caller: &Caller,
    args: &Value,
    watching: bool,
) -> ToolResult {
    let requested = text(args, "threadId");
    access::writes_threads(state, caller, &[requested]).await?;
    require_capability(state, caller)?;
    let Some(thread_id) = requested
        .map(str::to_owned)
        .or_else(|| caller.thread.as_ref().map(|t| t.thread_id.clone()))
    else {
        return Err(json!({"_tag": "PullRequestThreadRequiredError"}));
    };
    let thread = require_thread(state, caller, &thread_id).await?;
    let identity = project_identity(state, &thread).await;
    let target = resolve_target(args, identity.as_ref())?;
    let visible: Vec<Value> = links(&thread)
        .into_iter()
        .filter(|link| link["source"] != "stack-dismissed")
        .collect();
    // A link made before a repository rename keeps the old name, while its URL names the new one.
    let before = visible
        .iter()
        .find(|link| link_key(link) == target.key)
        .or_else(|| {
            visible.iter().find(|link| {
                link["url"]
                    .as_str()
                    .and_then(parse_change_request_url)
                    .is_some_and(|named| {
                        normalize_key(
                            &named.host,
                            &named.repository,
                            named.number,
                            None,
                            named.authority.as_deref(),
                        ) == target.key
                    })
            })
        })
        .cloned();
    let key = before.as_ref().map_or_else(|| target.key.clone(), link_key);
    if watching && thread["lineage"]["relationshipToParent"] == "subagent" {
        return Err(json!({"_tag": "PullRequestWatchFromSubagentError"}));
    }
    let was_watching = before.as_ref().is_some_and(|b| !b["watch"].is_null());
    let already_ended = |ended: &str| {
        let mut out = target.identity();
        out["watching"] = json!(false);
        out["wasWatching"] = json!(was_watching);
        out["state"] = json!(ended);
        out["next"] = json!(already_ended_next(ended));
        ok(out)
    };
    if watching
        && before
            .as_ref()
            .is_some_and(|b| b["snapshot"]["state"] == "merged")
    {
        return already_ended("merged");
    }
    let mut checks_pending_at_start = None;
    let mut checks_state_at_start: Option<Value> = None;
    if watching && !was_watching {
        let reference = crate::forge::pr_reads::Ref {
            project_id: thread["projectId"].as_str().unwrap_or_default().to_owned(),
            host: Some(target.key.host.clone()),
            repository: target.key.repository.clone(),
            number: target.key.number,
            expected_account_id: None,
        };
        let read = match crate::forge::pr_reads::summary_with(
            state,
            &reference,
            crate::forge::pr_reads::SummaryOptions {
                recover_transient_failure: false,
                bypass_cache: true,
                allow_stale: false,
            },
        )
        .await
        {
            Ok(read) => Some(read),
            // Host and transport errors can recover while the watch is active.
            Err(error) if error["_tag"] == "PullRequestOperationError" => None,
            Err(error) => return Err(error),
        };
        if let Some(read) = &read
            && let Some(ended @ ("merged" | "closed")) = read["state"].as_str()
        {
            return already_ended(ended);
        }
        if let Some(read) = &read {
            checks_pending_at_start = Some(read["checksState"] == "pending");
            checks_state_at_start = Some(read["checksState"].clone()).filter(|s| !s.is_null());
        }
    }
    let expected_ended_watch = before
        .as_ref()
        .map(|b| b["endedWatch"]["startedAt"].clone())
        .unwrap_or(Value::Null);
    let mut command = json!({
        "type": "thread.pull-request.watch",
        "commandId": command_id("mcp-pr-watch", &thread_id),
        "threadId": thread_id,
        "host": key.host,
        "repository": key.repository,
        "number": key.number,
        "watching": watching,
    });
    if watching {
        command["link"] = json!({"url": target.url, "source": "agent"});
        if let Some(until) = args.get("until").filter(|u| !u.is_null()) {
            command["until"] = until.clone();
        }
        command["expectedEndedWatch"] = expected_ended_watch;
        if let Some(pending) = checks_pending_at_start {
            command["checksPending"] = json!(pending);
        }
    }
    state
        .orchestrator
        .dispatch_json(command)
        .await
        .map_err(|_| watch_failed())?;
    let after = require_thread(state, caller, &thread_id).await?;
    let snoozed_until = if watching {
        None
    } else {
        after["snoozedUntil"]
            .as_str()
            .filter(|until| {
                crate::time::parse_iso(until).is_some_and(|at| at > crate::time::now_ms())
            })
            .and_then(|until| crate::time::parse_iso(until).map(crate::time::format_iso))
    };
    let mut out = target.identity();
    out["watching"] = json!(visible_watched(&after, &key));
    out["wasWatching"] = json!(was_watching);
    if let Some(checks) = &checks_state_at_start {
        out["checksState"] = checks.clone();
    }
    if let Some(until) = &snoozed_until {
        out["snoozedUntil"] = json!(until);
    }
    if checks_state_at_start
        .as_ref()
        .is_some_and(|s| s == "passing")
    {
        out["next"] = json!(CHECKS_ALREADY_PASSED_WATCH_NEXT);
    } else if let Some(until) = &snoozed_until {
        out["next"] = json!(snoozed_unwatch_next(until));
    }
    ok(out)
}
