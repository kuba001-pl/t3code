//! Routes the pull request reads of one pull request (`ws.ts` `pullRequests.*` handlers wrapped
//! in `withPullRequestViewer`) to their services.

use serde_json::{Value, json};

use super::pr_details as details;
use super::pr_reads::{Ref, verify_account};
use crate::SharedState;
use crate::auth::Session;
use crate::rpc::Reply;
use crate::workspace::wire::{die, fail, require, success};

const READ: &str = "orchestration:read";
const OPERATE: &str = "orchestration:operate";
const WRITE: &str = "source-control:write";

fn reply(result: Result<Value, Value>) -> Reply {
    match result {
        Ok(value) => success(value),
        Err(error) => fail(error),
    }
}

fn required_str<'a>(payload: &'a Value, key: &str) -> Result<&'a str, Reply> {
    let value = crate::forge::non_blank_string(payload, key)?;
    Ok(value.trim())
}

fn optional_query(payload: &Value) -> Result<Option<String>, Reply> {
    match &payload["query"] {
        Value::Null => Ok(None),
        Value::String(q) if !q.trim().is_empty() && q.trim().chars().count() <= 100 => {
            Ok(Some(q.trim().to_owned()))
        }
        Value::String(q) if q.trim().is_empty() => Err(die(
            "Expected a non-blank string\n  at [\"query\"]".to_owned(),
        )),
        _ => Err(die(
            "Expected a string at most 100 character(s) long\n  at [\"query\"]".to_owned(),
        )),
    }
}

/// `PullRequestDiffFileContentsInput` past the pull request reference.
fn diff_file_input(payload: &Value) -> Result<(), Reply> {
    const CHANGE_TYPES: [&str; 5] = ["change", "rename-pure", "rename-changed", "new", "deleted"];
    match &payload["commit"] {
        Value::Null => {}
        Value::String(commit) if !commit.trim().is_empty() => {}
        _ => {
            return Err(die(
                "Expected a non-blank string\n  at [\"commit\"]".to_owned()
            ));
        }
    }
    match &payload["changeType"] {
        Value::Null => return Err(die("Missing key\n  at [\"changeType\"]".to_owned())),
        Value::String(kind) if CHANGE_TYPES.contains(&kind.as_str()) => {}
        _ => {
            return Err(die(
                "Expected \"change\" | \"rename-pure\" | \"rename-changed\" | \"new\" | \"deleted\"\n  at [\"changeType\"]"
                    .to_owned(),
            ));
        }
    }
    for key in ["oldPath", "newPath"] {
        match &payload[key] {
            Value::Null => return Err(die(format!("Missing key\n  at [\"{key}\"]"))),
            Value::String(path) if !path.is_empty() => {}
            _ => {
                return Err(die(format!(
                    "Expected a value with a length of at least 1\n  at [\"{key}\"]"
                )));
            }
        }
    }
    Ok(())
}

pub async fn dispatch(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Option<Reply> {
    let scope = match tag {
        "pullRequests.detail"
        | "pullRequests.checks"
        | "pullRequests.filterOptions"
        | "pullRequests.reviewerCandidates"
        | "pullRequests.labelCandidates"
        | "pullRequests.filesViewed"
        | "pullRequests.changeBreakdown"
        | "pullRequests.threadComments"
        | "pullRequests.linkedThreads"
        | "pullRequests.subscribeLinkedThreadRefreshes"
        | "pullRequests.activity"
        | "pullRequests.diffFileContents"
        | "pullRequests.reviewGuide" => READ,
        "pullRequests.generateReviewGuide" => OPERATE,
        "pullRequests.comment"
        | "pullRequests.runAction"
        | "pullRequests.update"
        | "pullRequests.updateComment"
        | "pullRequests.submitReview"
        | "pullRequests.replyToThread"
        | "pullRequests.setThreadResolution"
        | "pullRequests.setReaction"
        | "pullRequests.requestReviewers"
        | "pullRequests.setLabels"
        | "pullRequests.setFilesViewed" => WRITE,
        _ => return None,
    };
    if let Some(denied) = require(session, &[scope]) {
        return Some(denied);
    }
    if tag == "pullRequests.subscribeLinkedThreadRefreshes" {
        return Some(super::pr_linked::subscribe());
    }
    if tag == "pullRequests.filterOptions" {
        if !matches!(
            payload["kind"].as_str(),
            Some("labels" | "authors" | "references")
        ) {
            return Some(die(
                "Expected \"labels\" | \"authors\" | \"references\"\n  at [\"kind\"]".to_owned(),
            ));
        }
        if let Err(reply) = optional_query(payload) {
            return Some(reply);
        }
        return Some(success(details::filter_options(state, payload).await));
    }
    if tag == "pullRequests.runAction"
        && let Err(defect) = super::pr_actions::check_stack(payload)
    {
        return Some(die(defect));
    }
    let reference = match Ref::from_payload(payload) {
        Ok(reference) => reference,
        Err(reply) => return Some(reply),
    };
    if tag == "pullRequests.runAction"
        && let Err(defect) = super::pr_actions::check_action(payload)
    {
        return Some(die(defect));
    }
    if tag == "pullRequests.linkedThreads" {
        let key = super::pr_linked::resolve_sync_key(
            state,
            &reference.project_id,
            reference.host.as_deref(),
            &reference.repository,
            reference.number,
        )
        .await;
        return Some(match key {
            None => success(json!({"threads": []})),
            Some(key) => reply(super::pr_linked::linked_pull_request_threads(state, key).await),
        });
    }
    let account = match verify_account(state, &reference).await {
        Ok(account) => account,
        Err(error) => return Some(fail(error)),
    };
    let run = on_pull_request(state, scope, tag, &reference, payload);
    Some(super::github::pinned(account, run).await)
}

/// A call about one pull request, under the account it named.
async fn on_pull_request(
    state: &SharedState,
    scope: &str,
    tag: &str,
    reference: &Ref,
    payload: &Value,
) -> Reply {
    if let Some(write) = tag.strip_prefix("pullRequests.")
        && WRITE == scope
    {
        return reply(if write == "runAction" {
            super::pr_actions::dispatch(state, reference, payload).await
        } else {
            super::pr_writes::dispatch(state, write, reference, payload).await
        });
    }
    match tag {
        "pullRequests.detail" => reply(super::pr_detail::detail(state, reference).await),
        "pullRequests.checks" => reply(super::pr_detail::checks(state, reference).await),
        "pullRequests.reviewerCandidates" => match optional_query(payload) {
            Ok(query) => {
                reply(details::reviewer_candidates(state, reference, query.as_deref()).await)
            }
            Err(reply) => reply,
        },
        "pullRequests.labelCandidates" => reply(details::label_candidates(state, reference).await),
        "pullRequests.filesViewed" => reply(details::files_viewed(state, reference).await),
        "pullRequests.changeBreakdown" => reply(details::change_breakdown(state, reference).await),
        "pullRequests.threadComments" => {
            let thread = match required_str(payload, "threadId") {
                Ok(v) => v,
                Err(reply) => return reply,
            };
            let cursor = match required_str(payload, "cursor") {
                Ok(v) => v,
                Err(reply) => return reply,
            };
            reply(details::thread_comments(state, reference, thread, cursor).await)
        }
        "pullRequests.activity" => reply(super::pr_activity::activity(state, reference).await),
        "pullRequests.diffFileContents" => {
            if let Err(reply) = diff_file_input(payload) {
                return reply;
            }
            reply(super::pr_diff::diff_file_contents(state, reference, payload).await)
        }
        "pullRequests.reviewGuide" => reply(super::review_guide::get(state, reference).await),
        _ => {
            // Only the MCP tool tells a started run from one that was already running.
            let answer = super::review_guide::generate(state, reference).await;
            reply(answer.map(|mut answer| {
                if let Value::Object(fields) = &mut answer {
                    fields.remove("started");
                }
                answer
            }))
        }
    }
}
