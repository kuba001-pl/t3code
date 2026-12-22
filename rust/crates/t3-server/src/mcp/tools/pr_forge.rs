//! The forge pull request tools (`apps/server/src/mcp/toolkits/pullRequests/handlers.ts`):
//! read, update, respond to, review and merge the thread's pull request, and read or re-run its
//! CI, through the pull request service.

use base64::Engine as _;
use serde_json::{Map, Value, json};

use super::pull_requests::{
    Target, forge_failure, links, project_identity, require_thread, resolve_target, text,
};
use super::{access, ok};
use crate::SharedState;
use crate::forge::pr_reads::Ref;
use crate::mcp::{Caller, ToolResult};

const CONVERSATION_PAGE_CHARS: usize = 32_000;
const THREAD_COMMENT_PAGES: usize = 4;
const REVIEW_DIFF_PAGES: usize = 10;

fn forge_error(detail: impl Into<String>) -> Value {
    json!({"_tag": "PullRequestForgeError", "detail": detail.into()})
}

fn nothing_to_do(detail: &str) -> Value {
    json!({"_tag": "PullRequestNothingToDoError", "detail": detail})
}

fn cursor_invalid() -> Value {
    json!({"_tag": "PullRequestCursorInvalidError"})
}

fn non_null(value: &Value) -> Value {
    if value.is_null() {
        Value::Null
    } else {
        value.clone()
    }
}

/// `sourceControlDefinitions.repositorySelector`: how the project's forge names its repository.
pub(crate) fn repository_selector(identity: &Value) -> Option<String> {
    let display = identity["displayName"].as_str().filter(|d| !d.is_empty());
    let owner = identity["owner"].as_str().filter(|o| !o.is_empty());
    let name = identity["name"].as_str().filter(|n| !n.is_empty());
    match identity["provider"].as_str() {
        Some("azure-devops") => {
            let segments: Vec<&str> = display
                .unwrap_or_default()
                .split('/')
                .filter(|part| *part != "_git")
                .collect();
            name.or_else(|| segments.last().copied().filter(|s| !s.is_empty()))
                .map(|n| {
                    crate::forge::remote::decode_uri_component(n).unwrap_or_else(|| n.to_owned())
                })
        }
        _ => display
            .map(str::to_owned)
            .or_else(|| owner.zip(name).map(|(o, n)| format!("{o}/{n}"))),
    }
}

/// What `locate` found: the thread, its project, and the pull request the input names.
pub(super) struct Located {
    pub thread: Value,
    pub workspace_root: String,
    pub target: Target,
    pub reference: Ref,
}

async fn workspace_root(state: &SharedState, project_id: &str) -> Option<String> {
    crate::forge::pull_requests::project_rows(state, Some(&[project_id.to_owned()]))
        .await
        .into_iter()
        .next()
        .map(|row| row.workspace_root)
}

/// `locate`: the thread's checkout, its project, and the PR the input names (default: the
/// branch's).
pub(super) async fn locate(
    state: &SharedState,
    caller: &Caller,
    args: &Value,
) -> Result<Located, Value> {
    let thread = require_thread(state, caller, None, "PullRequestForgeError").await?;
    let project_id = thread["projectId"].as_str().unwrap_or_default().to_owned();
    let Some(workspace_root) = workspace_root(state, &project_id).await else {
        return Err(json!({
            "_tag": "PullRequestProjectNotFoundError",
            "repository": text(args, "repository").unwrap_or_default(),
        }));
    };
    let identity = project_identity(state, &thread).await;
    let branch = thread["branch"].as_str();
    let all = links(&thread);
    let opened = if thread["branchPullRequest"].is_object() {
        None
    } else {
        all.iter()
            .rev()
            .find(|link| {
                link["source"] == "created"
                    && (link["snapshot"].is_null()
                        || link["snapshot"]["headBranch"].as_str() == branch)
            })
            .cloned()
    };
    let branch_pull_request = if thread["branchPullRequest"].is_object() {
        Some(thread["branchPullRequest"].clone())
    } else {
        opened.clone()
    };
    let number = args.get("number").and_then(Value::as_u64);
    let named = match (number, &branch_pull_request) {
        (Some(number), _) => {
            let repository = text(args, "repository")
                .map(str::to_owned)
                .or_else(|| identity.as_ref().and_then(repository_selector));
            let mut named = json!({"number": number});
            if let Some(repository) = repository {
                named["repository"] = json!(repository);
            }
            named
        }
        (None, Some(branch)) => {
            json!({"number": branch["number"], "repository": branch["repository"]})
        }
        (None, None) => return Err(json!({"_tag": "PullRequestBranchHasNoneError"})),
    };
    let target = resolve_target(&named, identity.as_ref())?;
    let reference = Ref {
        project_id: project_id.clone(),
        host: Some(target.key.host.clone()),
        repository: target.key.repository.clone(),
        number: target.key.number,
        expected_account_id: None,
    };
    if number.is_none()
        && let Some(opened) = &opened
        && opened["snapshot"].is_null()
    {
        let summary = crate::forge::pr_reads::summary(state, &reference)
            .await
            .map_err(|e| forge_failure(&e))?;
        if summary["headBranch"].as_str() != branch {
            return Err(json!({"_tag": "PullRequestBranchHasNoneError"}));
        }
    }
    Ok(Located {
        workspace_root: thread["worktreePath"]
            .as_str()
            .map_or(workspace_root, str::to_owned),
        thread,
        target,
        reference,
    })
}

/// The `ReadCursor`s `pull_request_read` hands out, base64url JSON.
enum ReadCursor {
    Diff(String),
    Conversation {
        threads: Option<usize>,
        comments: Option<usize>,
        include_resolved: bool,
    },
}

fn encode_cursor(value: &Value) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value.to_string())
}

fn decode_read_cursor(cursor: &str) -> Option<ReadCursor> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cursor.trim_end_matches('='))
        .ok()?;
    let Value::Object(map) = serde_json::from_slice::<Value>(&bytes).ok()? else {
        return None;
    };
    if let Some(diff) = map.get("diff") {
        let diff = diff.as_str()?.trim();
        return (!diff.is_empty()).then(|| ReadCursor::Diff(diff.to_owned()));
    }
    let offset = |key: &str| -> Option<Option<usize>> {
        match map.get(key)? {
            Value::Null => Some(None),
            value => value.as_u64().map(|n| Some(n as usize)),
        }
    };
    Some(ReadCursor::Conversation {
        threads: offset("threads")?,
        comments: offset("comments")?,
        include_resolved: map.get("includeResolved")?.as_bool()?,
    })
}

fn utf16_len(value: &Value) -> usize {
    value.to_string().encode_utf16().count()
}

/// `conversationPage`: review threads first, then comments, near 32,000 characters a page.
fn conversation_page(
    activity: &Value,
    start_threads: Option<usize>,
    start_comments: Option<usize>,
    include_resolved: bool,
) -> (Vec<Value>, Vec<Value>, Value) {
    let threads = activity["reviewThreads"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let comments = activity["comments"].as_array().cloned().unwrap_or_default();
    let mut page_threads = Vec::new();
    let mut page_comments = Vec::new();
    let mut size = 0usize;
    let mut thread = start_threads.map(|n| n.min(threads.len()));
    let mut comment = start_comments.map(|n| n.min(comments.len()));
    let mut fits = |item: &Value, count: usize| {
        let next = size + utf16_len(item);
        if next > CONVERSATION_PAGE_CHARS && count > 0 {
            return false;
        }
        size = next;
        true
    };
    while let Some(index) = thread.filter(|i| *i < threads.len()) {
        let next = &threads[index];
        if include_resolved || next["isResolved"] != json!(true) {
            if !fits(next, page_threads.len()) {
                break;
            }
            page_threads.push(next.clone());
        }
        thread = Some(index + 1);
    }
    let threads_done = thread.is_none_or(|i| i == threads.len());
    if threads_done {
        while let Some(index) = comment.filter(|i| *i < comments.len()) {
            if !fits(&comments[index], page_threads.len() + page_comments.len()) {
                break;
            }
            page_comments.push(comments[index].clone());
            comment = Some(index + 1);
        }
    }
    let done = threads_done && comment.is_none_or(|i| i == comments.len());
    let next = if done {
        Value::Null
    } else {
        json!({"threads": thread, "comments": comment, "includeResolved": include_resolved})
    };
    (page_threads, page_comments, next)
}

/// `checksSummary`.
fn checks_summary(checks: &[Value]) -> Value {
    let (mut passed, mut pending, mut incomplete) = (0, 0, false);
    let mut failed = Vec::new();
    for check in checks {
        let status = check["status"].as_str().unwrap_or_default();
        if check["placeholder"] == json!(true) {
            incomplete = true;
        } else if matches!(status, "failure" | "cancelled") {
            failed.push(check["name"].clone());
        } else if matches!(status, "pending" | "action-required") {
            pending += 1;
        } else {
            passed += 1;
        }
    }
    let mut out = json!({"passed": passed, "pending": pending, "failed": failed});
    if incomplete {
        out["incomplete"] = json!(true);
    }
    out
}

async fn git_output(cwd: &str, args: Vec<String>) -> Option<String> {
    tokio::process::Command::new("git")
        .args(&args)
        .current_dir(cwd)
        .output()
        .await
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `remoteBranchLeftCommit`: the checkout's remote-tracking branch names another commit.
async fn remote_branch_left_commit(cwd: &str, branch: &str, commit: &str) -> bool {
    if !(7..=64).contains(&commit.len()) || !commit.chars().all(|c| c.is_ascii_hexdigit()) {
        return false;
    }
    let Some(remotes) = git_output(cwd, vec!["remote".into()]).await else {
        return false;
    };
    let refs: Vec<String> = remotes
        .lines()
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(|r| format!("refs/remotes/{r}/{branch}"))
        .collect();
    if refs.is_empty() {
        return false;
    }
    let mut args = vec![
        "for-each-ref".to_owned(),
        "--format=%(refname)%00%(objectname)".to_owned(),
    ];
    args.extend(refs.iter().cloned());
    let Some(listed) = git_output(cwd, args).await else {
        return false;
    };
    let tracked: Vec<&str> = listed
        .lines()
        .filter_map(|line| {
            let (name, oid) = line.trim().split_once('\0')?;
            (refs.iter().any(|r| r == name) && !oid.is_empty()).then_some(oid)
        })
        .collect();
    let lower = commit.to_lowercase();
    if tracked.is_empty() || tracked.iter().any(|oid| oid.starts_with(&lower)) {
        return false;
    }
    git_output(
        cwd,
        vec![
            "rev-parse".into(),
            "--verify".into(),
            "--quiet".into(),
            format!("{commit}^{{commit}}"),
        ],
    )
    .await
    .is_some()
}

/// `GitManager.pullRequestDetail`: re-read once when the checkout's push left the held head behind.
async fn pull_request_detail(
    state: &SharedState,
    cwd: &str,
    reference: &Ref,
) -> Result<Value, Value> {
    let started = crate::time::now_ms();
    let detail = crate::forge::pr_detail::detail(state, reference).await?;
    let observed = detail["observedAt"].as_i64();
    let (Some(head), Some(observed)) = (detail["headSha"].as_str(), observed) else {
        return Ok(detail);
    };
    if detail["state"] != "open"
        || observed >= started
        || !remote_branch_left_commit(cwd, detail["headBranch"].as_str().unwrap_or_default(), head)
            .await
    {
        return Ok(detail);
    }
    crate::forge::pr_detail::forget(Some(&reference.key()));
    crate::forge::pr_activity::forget(Some(&reference.key()));
    crate::forge::pr_detail::detail(state, reference).await
}

/// `restOfThread`: a review thread's comments past its first page, four pages at most.
async fn rest_of_thread(
    state: &SharedState,
    reference: &Ref,
    thread: &Value,
) -> (Vec<Value>, bool) {
    let mut comments = Vec::new();
    let mut cursor = thread["nextCommentsCursor"].as_str().map(str::to_owned);
    let mut page = 0;
    while let Some(at) = cursor.clone() {
        if page >= THREAD_COMMENT_PAGES {
            break;
        }
        let Ok(read) = crate::forge::pr_details::thread_comments(
            state,
            reference,
            thread["id"].as_str().unwrap_or_default(),
            &at,
        )
        .await
        else {
            break;
        };
        comments.extend(read["comments"].as_array().cloned().unwrap_or_default());
        cursor = read["nextCursor"].as_str().map(str::to_owned);
        page += 1;
    }
    (comments, cursor.is_some())
}

fn read_comment(comment: &Value) -> Value {
    json!({
        "author": non_null(&comment["author"]["login"]),
        "body": comment["body"],
        "createdAt": comment["createdAt"],
    })
}

/// `readSections`.
async fn read_sections(
    state: &SharedState,
    reference: &Ref,
    cwd: &str,
    sections: &[String],
    include_resolved: bool,
    cursor: Option<&ReadCursor>,
) -> Result<Map<String, Value>, Value> {
    let wants = |section: &str| sections.iter().any(|s| s == section);
    let diff_cursor = match cursor {
        Some(ReadCursor::Diff(cursor)) => Some(cursor.as_str()),
        _ => None,
    };
    let detail = pull_request_detail(state, cwd, reference)
        .await
        .map_err(|e| forge_failure(&e))?;
    let (activity, diff) = tokio::join!(
        crate::forge::pr_activity::activity(state, reference),
        async {
            if wants("diff") {
                Some(crate::forge::pr_checks::diff(state, reference, diff_cursor).await)
            } else {
                None
            }
        }
    );
    let activity = activity.map_err(|e| forge_failure(&e))?;
    let diff = diff.transpose().map_err(|e| forge_failure(&e))?;
    let wants_threads = wants("threads");
    let wants_comments = wants("comments");
    let page = (wants_threads || wants_comments).then(|| match cursor {
        Some(ReadCursor::Conversation {
            threads,
            comments,
            include_resolved: _,
        }) => conversation_page(&activity, *threads, *comments, include_resolved),
        _ => conversation_page(
            &activity,
            wants_threads.then_some(0),
            wants_comments.then_some(0),
            include_resolved,
        ),
    });
    let rests: Vec<(Vec<Value>, bool)> = match &page {
        Some((threads, _, _)) => {
            futures_util::future::join_all(
                threads
                    .iter()
                    .map(|thread| rest_of_thread(state, reference, thread)),
            )
            .await
        }
        None => Vec::new(),
    };
    let review_threads = activity["reviewThreads"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut out = Map::new();
    let mut put = |key: &str, value: Value| {
        out.insert(key.to_owned(), value);
    };
    put("title", detail["title"].clone());
    put("state", detail["state"].clone());
    put("isDraft", detail["isDraft"].clone());
    if !detail["visibility"].is_null() {
        put("visibility", detail["visibility"].clone());
    }
    put("author", non_null(&detail["author"]["login"]));
    put("headBranch", detail["headBranch"].clone());
    put("baseBranch", detail["baseBranch"].clone());
    put("headSha", non_null(&detail["headSha"]));
    put("mergeability", detail["mergeability"].clone());
    put("behindBy", non_null(&detail["behindBy"]));
    put("autoMergeEnabled", non_null(&detail["autoMergeEnabled"]));
    let checks = detail["checks"].as_array().cloned().unwrap_or_default();
    put("checks", checks_summary(&checks));
    put(
        "unresolvedThreads",
        json!(
            review_threads
                .iter()
                .filter(|t| t["isResolved"] != json!(true))
                .count()
        ),
    );
    if activity["reviewThreadsTruncated"] == json!(true) {
        put("unresolvedThreadsTruncated", json!(true));
    }
    if wants("body") {
        put("body", detail["body"].clone());
    }
    if wants("checks") {
        put("checkRuns", json!(checks));
    }
    if let Some((threads, comments, next)) = page {
        let mut conversation = Map::new();
        if wants_threads {
            conversation.insert(
                "reviewThreads".into(),
                json!(
                    threads
                        .iter()
                        .zip(rests.iter())
                        .map(|(thread, (more, more_comments))| {
                            let all: Vec<Value> = thread["comments"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .chain(more.iter())
                                .map(read_comment)
                                .collect();
                            json!({
                                "id": thread["id"],
                                "path": thread["path"],
                                "line": non_null(&thread["line"]),
                                "isResolved": thread["isResolved"],
                                "isOutdated": thread["isOutdated"],
                                "comments": all,
                                "moreComments": more_comments,
                            })
                        })
                        .collect::<Vec<_>>()
                ),
            );
        }
        if wants_comments {
            conversation.insert(
                "comments".into(),
                // The schema's field order: ReadComment's fields first.
                json!(
                    comments
                        .iter()
                        .map(|comment| json!({
                            "author": non_null(&comment["author"]["login"]),
                            "body": comment["body"],
                            "createdAt": comment["createdAt"],
                            "id": comment["id"],
                            "kind": comment["kind"],
                            "path": non_null(&comment["path"]),
                            "reviewState": non_null(&comment["reviewState"]),
                        }))
                        .collect::<Vec<_>>()
                ),
            );
        }
        let truncated = (wants_comments && activity["commentsTruncated"] == json!(true))
            || (wants_threads && activity["reviewThreadsTruncated"] == json!(true));
        conversation.insert("truncated".into(), json!(truncated));
        conversation.insert(
            "nextCursor".into(),
            if next.is_null() {
                Value::Null
            } else {
                json!(encode_cursor(&next))
            },
        );
        put("conversation", Value::Object(conversation));
    }
    if let Some(diff) = diff {
        let next = match diff["nextCursor"].as_str() {
            Some(next) => json!(encode_cursor(&json!({"diff": next}))),
            None => Value::Null,
        };
        put(
            "diff",
            json!({"patch": diff["patch"], "truncated": diff["truncated"], "nextCursor": next}),
        );
    }
    Ok(out)
}

fn with_identity(target: &Target, rest: Map<String, Value>) -> Value {
    let mut out = target.identity().as_object().cloned().unwrap_or_default();
    out.extend(rest);
    Value::Object(out)
}

pub async fn pull_request_read(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let cursor = match text(args, "cursor") {
        None => None,
        Some(cursor) => Some(decode_read_cursor(cursor).ok_or_else(cursor_invalid)?),
    };
    let located = locate(state, caller, args).await?;
    let sections: Vec<String> = match &cursor {
        None => args["include"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        Some(ReadCursor::Diff(_)) => vec!["diff".into()],
        Some(ReadCursor::Conversation {
            threads, comments, ..
        }) => {
            let mut sections = Vec::new();
            if threads.is_some() {
                sections.push("threads".into());
            }
            if comments.is_some() {
                sections.push("comments".into());
            }
            sections
        }
    };
    let include_resolved = match &cursor {
        Some(ReadCursor::Conversation {
            include_resolved, ..
        }) => *include_resolved,
        _ => args["includeResolved"] == json!(true),
    };
    let rest = read_sections(
        state,
        &located.reference,
        &located.workspace_root,
        &sections,
        include_resolved,
        cursor.as_ref(),
    )
    .await?;
    ok(with_identity(&located.target, rest))
}

fn payload(reference: &Ref, extra: Value) -> Value {
    let mut out = json!({
        "projectId": reference.project_id,
        "host": reference.host,
        "repository": reference.repository,
        "number": reference.number,
    });
    if let (Some(out), Some(extra)) = (out.as_object_mut(), extra.as_object()) {
        out.extend(extra.clone());
    }
    out
}

async fn write(state: &SharedState, tag: &str, reference: &Ref, extra: Value) -> Result<(), Value> {
    crate::forge::pr_writes::dispatch(state, tag, reference, &payload(reference, extra))
        .await
        .map(drop)
        .map_err(|e| forge_failure(&e))
}

async fn run_action(state: &SharedState, reference: &Ref, extra: Value) -> Result<(), Value> {
    crate::forge::pr_actions::dispatch(state, reference, &payload(reference, extra))
        .await
        .map(drop)
        .map_err(|e| forge_failure(&e))
}

/// `reviewerNamed`: a login or org/team, matched to the host's own reviewer id.
async fn reviewer_named(state: &SharedState, reference: &Ref, name: &str) -> Result<Value, Value> {
    let listed = crate::forge::pr_details::reviewer_candidates(state, reference, Some(name))
        .await
        .map_err(|e| forge_failure(&e))?;
    let wanted = name.to_lowercase();
    listed["candidates"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|candidate| {
            candidate["login"]
                .as_str()
                .unwrap_or_default()
                .to_lowercase()
                == wanted
                || candidate["id"].as_str().unwrap_or_default().to_lowercase() == wanted
        })
        .map(|candidate| json!({"id": candidate["id"], "kind": candidate["kind"]}))
        .ok_or_else(|| {
            forge_error(format!(
                "No reviewer named {name} can be requested on this PR."
            ))
        })
}

pub async fn pull_request_update(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    access::capability_writer(state, caller).await?;
    let has = |key: &str| args.get(key).is_some();
    if ![
        "title",
        "body",
        "ready",
        "state",
        "addLabels",
        "removeLabels",
        "requestReviewers",
    ]
    .iter()
    .any(|key| has(key))
    {
        return Err(nothing_to_do(
            "Pass title, body, ready, state, addLabels, removeLabels, or requestReviewers.",
        ));
    }
    let located = locate(state, caller, args).await?;
    let reference = &located.reference;
    if has("title") || has("body") {
        let mut extra = json!({});
        for key in ["title", "body"] {
            if let Some(value) = args.get(key) {
                extra[key] = value.clone();
            }
        }
        write(state, "update", reference, extra).await?;
    }
    for (key, applied) in [("addLabels", true), ("removeLabels", false)] {
        if let Some(labels) = args.get(key) {
            write(
                state,
                "setLabels",
                reference,
                json!({"labels": labels, "applied": applied}),
            )
            .await?;
        }
    }
    if let Some(names) = args["requestReviewers"].as_array() {
        let mut reviewers = Vec::new();
        for name in names.iter().filter_map(Value::as_str) {
            reviewers.push(reviewer_named(state, reference, name).await?);
        }
        write(
            state,
            "requestReviewers",
            reference,
            json!({"reviewers": reviewers, "requested": true}),
        )
        .await?;
    }
    if let Some(ready) = args["ready"].as_bool() {
        run_action(
            state,
            reference,
            json!({"action": if ready { "ready" } else { "draft" }}),
        )
        .await?;
    }
    if let Some(wanted) = text(args, "state") {
        run_action(
            state,
            reference,
            json!({"action": if wanted == "closed" { "close" } else { "reopen" }}),
        )
        .await?;
    }
    ok(located.target.identity())
}

pub async fn pull_request_respond(
    state: &SharedState,
    caller: &Caller,
    args: &Value,
) -> ToolResult {
    access::capability_writer(state, caller).await?;
    let body = text(args, "body");
    let thread_id = text(args, "reviewThreadId");
    let resolved = args["resolved"].as_bool();
    if body.is_none() && (thread_id.is_none() || resolved.is_none()) {
        return Err(nothing_to_do("Pass body, or reviewThreadId with resolved."));
    }
    if thread_id.is_none() && resolved.is_some() {
        return Err(nothing_to_do("resolved needs reviewThreadId."));
    }
    let located = locate(state, caller, args).await?;
    let reference = &located.reference;
    if let Some(body) = body {
        match thread_id {
            None => write(state, "comment", reference, json!({"body": body})).await?,
            Some(thread) => {
                write(
                    state,
                    "replyToThread",
                    reference,
                    json!({"threadId": thread, "body": body}),
                )
                .await?;
            }
        }
    }
    if let (Some(thread), Some(resolved)) = (thread_id, resolved) {
        crate::forge::pr_writes::dispatch(
            state,
            "setThreadResolution",
            reference,
            &payload(reference, json!({"threadId": thread, "resolved": resolved})),
        )
        .await
        .map_err(|error| {
            if body.is_none() {
                forge_failure(&error)
            } else {
                let message = forge_failure(&error)["detail"].as_str().unwrap_or_default().to_owned();
                forge_error(format!(
                    "The reply was posted, but setting resolved failed: {message} Retry without body."
                ))
            }
        })?;
    }
    let mut out = located.target.identity();
    out["replied"] = json!(body.is_some());
    out["resolved"] = resolved.map_or(Value::Null, |r| json!(r));
    ok(out)
}

/// `reviewComments`: line comments placed by the PR's diff, ten pages searched at most.
async fn review_comments(
    state: &SharedState,
    reference: &Ref,
    comments: &[Value],
) -> Result<Vec<Value>, Value> {
    let mut placed: Vec<Option<Value>> = vec![None; comments.len()];
    let mut line_shown = vec![false; comments.len()];
    let mut cursor: Option<String> = None;
    let mut page = 0;
    while page < REVIEW_DIFF_PAGES && placed.iter().any(Option::is_none) {
        let diff = crate::forge::pr_checks::diff(state, reference, cursor.as_deref())
            .await
            .map_err(|e| forge_failure(&e))?;
        let patch = diff["patch"].as_str().unwrap_or_default();
        for (index, comment) in comments.iter().enumerate() {
            if placed[index].is_some() {
                continue;
            }
            let side = comment["side"].as_str().unwrap_or("new");
            let path = comment["path"].as_str().unwrap_or_default();
            let end = crate::forge::pr_checks::review_position(
                patch,
                path,
                comment["line"].as_u64().unwrap_or(0),
                side,
            );
            let start = comment["startLine"]
                .as_u64()
                .map(|line| crate::forge::pr_checks::review_position(patch, path, line, side));
            if end.is_some() {
                line_shown[index] = true;
            }
            let (Some((position, old_path)), false) = (end, matches!(start, Some(None))) else {
                continue;
            };
            let mut draft = json!({"path": path});
            if let Some(old_path) = old_path {
                draft["oldPath"] = json!(old_path);
            }
            draft["position"] = position;
            if let Some(Some((start, _))) = start {
                draft["startPosition"] = start;
            }
            draft["body"] = comment["body"].clone();
            placed[index] = Some(draft);
        }
        match diff["nextCursor"].as_str() {
            Some(next) => cursor = Some(next.to_owned()),
            None => break,
        }
        page += 1;
    }
    if let Some(index) = placed.iter().position(Option::is_none) {
        let missing = &comments[index];
        let line = match missing["startLine"].as_u64() {
            Some(start) if line_shown[index] => start,
            _ => missing["line"].as_u64().unwrap_or(0),
        };
        return Err(forge_error(format!(
            "{} line {line} ({} side) is not in this PR's diff. Comment on a changed line or one shown around it.",
            missing["path"].as_str().unwrap_or_default(),
            missing["side"].as_str().unwrap_or("new")
        )));
    }
    Ok(placed.into_iter().flatten().collect())
}

pub async fn pull_request_review(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    access::capability_writer(state, caller).await?;
    let verdict = text(args, "verdict").unwrap_or_default();
    let expected = text(args, "expectedHeadSha");
    if verdict == "approve" && expected.is_none() {
        return Err(forge_error(
            "Approving needs expectedHeadSha: the headSha pull_request_read reported for the commits you reviewed.",
        ));
    }
    let located = locate(state, caller, args).await?;
    let reference = &located.reference;
    let wanted = args["comments"].as_array().cloned().unwrap_or_default();
    let comments = review_comments(state, reference, &wanted).await?;
    let mut extra = json!({
        "verdict": verdict,
        "body": text(args, "body").unwrap_or_default(),
        "comments": comments,
    });
    if let Some(expected) = expected {
        extra["expectedHeadSha"] = json!(expected);
    }
    write(state, "submitReview", reference, extra).await?;
    ok(located.target.identity())
}

/// `stackMergeScope`: the layers below the target, pinned to the heads read now.
async fn stack_merge_scope(
    state: &SharedState,
    reference: &Ref,
    expected: &str,
) -> Result<Value, Value> {
    crate::forge::pr_reads::forget_stacks(Some(&reference.key()));
    let stack = crate::forge::pr_reads::stack(state, reference)
        .await
        .map_err(|e| forge_failure(&e))?;
    let layers = stack["layers"].as_array().cloned().unwrap_or_default();
    let end = layers
        .iter()
        .position(|layer| layer["number"].as_u64() == Some(reference.number));
    let (false, Some(end)) = (stack.is_null(), end) else {
        return Err(forge_error(format!(
            "PR #{} is not in a stack this host can merge. Merge it without stack.",
            reference.number
        )));
    };
    let mut heads = Vec::new();
    for layer in &layers[..=end] {
        if layer["state"] == "merged" {
            continue;
        }
        let number = layer["number"].as_u64().unwrap_or(0);
        let head = layer["headSha"].as_str();
        let head = if number != reference.number {
            head.map(str::to_owned)
        } else {
            match head {
                Some(head) if is_head_sha(head, expected) => Some(head.to_owned()),
                _ => Some(expected.to_owned()),
            }
        };
        let Some(head) = head else {
            return Err(forge_error(format!(
                "The host did not report PR #{number}'s head, so the stack cannot be pinned. Try again."
            )));
        };
        heads.push(json!({"number": number, "headSha": head}));
    }
    Ok(json!({"stackNumber": stack["number"], "expectedStackHeads": heads}))
}

fn is_head_sha(head: &str, expected: &str) -> bool {
    let wanted = expected.to_lowercase();
    if wanted.len() >= 7 && wanted.chars().all(|c| c.is_ascii_hexdigit()) {
        head.to_lowercase().starts_with(&wanted)
    } else {
        head == expected
    }
}

pub async fn pull_request_merge(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    access::capability_writer(state, caller).await?;
    let located = locate(state, caller, args).await?;
    let reference = &located.reference;
    let expected = text(args, "expectedHeadSha").unwrap_or_default();
    let auto = args["auto"] == json!(true);
    let mut extra = json!({
        "action": if auto { "enable-auto-merge" } else { "merge" },
        "expectedHeadSha": expected,
    });
    if let Some(method) = text(args, "method") {
        extra["mergeMethod"] = json!(method);
    }
    if args["stack"] == json!(true) {
        let scope = stack_merge_scope(state, reference, expected).await?;
        extra["stackNumber"] = scope["stackNumber"].clone();
        extra["expectedStackHeads"] = scope["expectedStackHeads"].clone();
    }
    run_action(state, reference, extra).await?;
    let mut out = located.target.identity();
    match crate::forge::pr_reads::summary_with(
        state,
        reference,
        crate::forge::pr_reads::SummaryOptions {
            allow_stale: false,
            ..Default::default()
        },
    )
    .await
    {
        Ok(after) => out["state"] = after["state"].clone(),
        Err(error) => {
            let message = forge_failure(&error)["detail"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            out["state"] = Value::Null;
            out["note"] = json!(format!(
                "{}, but reading the PR afterwards failed: {message} Do not {} again. pull_request_read shows its state.",
                if auto {
                    "Auto-merge is on"
                } else {
                    "The host accepted the merge"
                },
                if auto { "enable it" } else { "merge" }
            ));
        }
    }
    ok(out)
}

pub async fn ci_logs(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let located = locate(state, caller, args).await?;
    let tail = args["tailLines"].as_u64().unwrap_or(200) as usize;
    let checks =
        crate::forge::pr_checks::check_logs(state, &located.reference, text(args, "check"), tail)
            .await
            .map_err(|e| forge_failure(&e))?;
    let mut out = located.target.identity();
    out["checks"] = checks;
    ok(out)
}

pub async fn ci_rerun(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    access::capability_writer(state, caller).await?;
    let located = locate(state, caller, args).await?;
    let checks =
        crate::forge::pr_checks::rerun_checks(state, &located.reference, text(args, "check"))
            .await
            .map_err(|e| forge_failure(&e))?;
    let rerun_any = checks
        .as_array()
        .is_some_and(|checks| checks.iter().any(|c| c["rerun"] == json!(true)));
    let watching_checks = links(&located.thread)
        .iter()
        .any(|link| !link["watch"]["checksPending"].is_null() && link["watch"].is_object());
    if rerun_any && watching_checks {
        let thread_id = located.thread["id"].as_str().unwrap_or_default();
        let command = json!({
            "type": "thread.pull-request-watch.checks-reopen",
            "commandId": super::pull_requests::command_id("mcp-ci-rerun-checks", thread_id),
            "threadId": thread_id,
        });
        // The rerun already happened, so a failed reopen only logs.
        if state
            .orchestrator
            .dispatch_server_json(command)
            .await
            .is_err()
        {
            eprintln!("reopening a watch's checks after a rerun failed");
        }
    }
    let mut out = located.target.identity();
    out["checks"] = checks;
    ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_conversations_like_t3() {
        let activity = json!({
            "reviewThreads": [
                {"id": "t1", "isResolved": true},
                {"id": "t2", "isResolved": false},
            ],
            "comments": [{"id": "c1"}],
        });
        let (threads, comments, next) = conversation_page(&activity, Some(0), Some(0), false);
        assert_eq!(threads.len(), 1);
        assert_eq!(comments.len(), 1);
        assert!(next.is_null());
        let (threads, comments, _) = conversation_page(&activity, None, Some(0), false);
        assert!(threads.is_empty());
        assert_eq!(comments.len(), 1);
    }

    #[test]
    fn round_trips_read_cursors() {
        let cursor =
            encode_cursor(&json!({"threads": 2, "comments": null, "includeResolved": true}));
        match decode_read_cursor(&cursor) {
            Some(ReadCursor::Conversation {
                threads,
                comments,
                include_resolved,
            }) => {
                assert_eq!((threads, comments, include_resolved), (Some(2), None, true));
            }
            _ => panic!("conversation cursor"),
        }
        assert!(decode_read_cursor("not-a-cursor").is_none());
    }
}
