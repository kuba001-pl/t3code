//! The pull request writes over GitHub (`PullRequestService.comment`, `update`, `updateComment`,
//! `submitReview`, `replyToThread`, `setThreadResolution`, `setReaction`, `requestReviewers`,
//! `setLabels`, `setFilesViewed`): the service's refusals, the viewer's permission read, then
//! the same GraphQL mutations and REST calls `GitHubPullRequestApi` sends. A write that may have
//! reached GitHub refreshes the pull request's readers (`invalidatedByMutation`).

use std::sync::{Mutex, OnceLock};

use serde_json::{Map, Value, json};

use super::github::documents as docs;
use super::github::listing::trimmed;
use super::github::{self, GitHubError};
use super::pr_details::{
    LABEL_CHANGE_REFUSAL, REVIEWER_REQUEST_REFUSAL, github_project, operation_error, owner_name,
    read_viewer_access, viewer_permissions,
};
use super::pr_reads::{Ref, github_failure};
use super::pull_requests::ListProject;
use crate::SharedState;

const NODE_ID_CAPACITY: usize = 512;

fn node_ids() -> &'static Mutex<Vec<(String, String)>> {
    static CACHE: OnceLock<Mutex<Vec<(String, String)>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn not_found(host: &str, operation: &str) -> GitHubError {
    GitHubError::NotFound {
        host: github::normalize_host(host),
        operation: operation.to_owned(),
        github_errors: Vec::new(),
        credential: None,
        account: None,
        repository_visible: false,
    }
}

fn scope_error() -> GitHubError {
    GitHubError::Other {
        tag: "GitHubSubjectScopeError",
        message: "The named subject did not belong to the named pull request.".into(),
        cause: None,
    }
}

async fn mutate(
    settings: &Value,
    project: &ListProject,
    operation: &str,
    document: &str,
    variables: Value,
) -> Result<Value, GitHubError> {
    github::graphql(
        settings,
        &project.host,
        operation,
        document,
        variables,
        true,
    )
    .await
}

/// `pullRequestNodeId`: held per pull request, most recently used last.
pub async fn node_id(
    settings: &Value,
    project: &ListProject,
    number: u64,
    operation: &str,
) -> Result<String, GitHubError> {
    let (owner, name) = owner_name(&project.repository);
    let key = format!("{} {owner}/{name} {number}", project.host);
    {
        let mut held = node_ids().lock().expect("node ids");
        if let Some(at) = held.iter().position(|(k, _)| *k == key) {
            let entry = held.remove(at);
            let id = entry.1.clone();
            held.push(entry);
            return Ok(id);
        }
    }
    let data = github::graphql(
        settings,
        &project.host,
        operation,
        docs::PULL_REQUEST_NODE_ID,
        json!({"owner": owner, "name": name, "number": number}),
        true,
    )
    .await?;
    let id = trimmed(&data["repository"]["pullRequest"]["id"])
        .ok_or_else(|| not_found(&project.host, operation))?;
    let mut held = node_ids().lock().expect("node ids");
    if held.len() >= NODE_ID_CAPACITY {
        held.remove(0);
    }
    held.push((key, id.clone()));
    Ok(id)
}

/// `subjectBelongsToPullRequest` (`isSubjectOfPullRequest`).
async fn subject_belongs(
    settings: &Value,
    project: &ListProject,
    number: u64,
    subject_id: &str,
    operation: &str,
) -> Result<bool, GitHubError> {
    let (owner, name) = owner_name(&project.repository);
    let data = github::graphql(
        settings,
        &project.host,
        operation,
        docs::PULL_REQUEST_SUBJECT,
        json!({"owner": owner, "name": name, "number": number, "subjectId": subject_id}),
        true,
    )
    .await?;
    let expected = data["repository"]["pullRequest"]["id"].as_str();
    let node = &data["node"];
    let actual = if node.is_null() {
        None
    } else {
        match node["__typename"].as_str() {
            Some("IssueComment") => node["pullRequest"]["id"].as_str(),
            Some("PullRequestReviewComment") => node["reviewCommentPullRequest"]["id"].as_str(),
            Some("PullRequestReview") => node["reviewPullRequest"]["id"].as_str(),
            Some("PullRequestReviewThread") => node["threadPullRequest"]["id"].as_str(),
            _ => node["id"].as_str(),
        }
    };
    Ok(expected.is_some() && expected == actual)
}

async fn require_subject(
    settings: &Value,
    project: &ListProject,
    number: u64,
    subject_id: &str,
    operation: &str,
) -> Result<(), GitHubError> {
    if subject_belongs(settings, project, number, subject_id, operation).await? {
        Ok(())
    } else {
        Err(scope_error())
    }
}

async fn viewer(
    settings: &Value,
    project: &ListProject,
    number: u64,
    operation: &str,
) -> Result<Map<String, Value>, Value> {
    read_viewer_access(settings, project, number)
        .await
        .map(|access| viewer_permissions(&access))
        .map_err(|e| github_failure(operation, "getViewerPermissions", &e))
}

fn allowed(viewer: &Map<String, Value>, key: &str) -> bool {
    viewer.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn str_of<'a>(payload: &'a Value, key: &str) -> &'a str {
    payload[key].as_str().unwrap_or_default()
}

/// `isHeadSha`: a short hash names the head it prefixes.
fn is_head_sha(head: &str, expected: &str) -> bool {
    let wanted = expected.to_lowercase();
    if wanted.len() >= 7 && wanted.chars().all(|c| c.is_ascii_hexdigit()) {
        head.to_lowercase().starts_with(&wanted)
    } else {
        head == expected
    }
}

/// `pinnedHead`: a write pinned to a commit is refused once the head moved.
pub async fn pinned_head(
    settings: &Value,
    project: &ListProject,
    number: u64,
    expected: Option<&str>,
    operation: &str,
) -> Result<Option<String>, Value> {
    let Some(expected) = expected else {
        return Ok(None);
    };
    let head = super::pr_detail::current_head(settings, project, number)
        .await
        .map_err(|e| github_failure(operation, "getChangeRequest", &e))?;
    match head {
        Some(head) if is_head_sha(&head, expected) => Ok(Some(head)),
        head => Err(operation_error(
            operation,
            &format!(
                "The head is now {}, not {expected}. Review the new commits first.",
                head.as_deref().unwrap_or("unknown")
            ),
        )),
    }
}

/// `gitHubReviewPosition`.
fn review_position(position: &Value) -> (u64, &'static str) {
    let line = |key: &str| position[key].as_u64().unwrap_or(0);
    match position["kind"].as_str() {
        Some("added") => (line("newLine"), "RIGHT"),
        Some("deleted") => (line("oldLine"), "LEFT"),
        _ if position["side"] == "left" => (line("oldLine"), "LEFT"),
        _ => (line("newLine"), "RIGHT"),
    }
}

/// `buildReviewSubmission`: a one-line range is sent as one line.
fn review_submission(payload: &Value, expected_head: Option<&str>) -> Value {
    let event = match str_of(payload, "verdict") {
        "approve" => "APPROVE",
        "request-changes" => "REQUEST_CHANGES",
        _ => "COMMENT",
    };
    let comments: Vec<Value> = payload["comments"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|comment| {
            let (line, side) = review_position(&comment["position"]);
            let mut out = json!({"path": comment["path"]});
            if comment["startPosition"].is_object() {
                let (start_line, start_side) = review_position(&comment["startPosition"]);
                if start_line != line || start_side != side {
                    out["start_line"] = json!(start_line);
                    out["start_side"] = json!(start_side);
                }
            }
            out["line"] = json!(line);
            out["side"] = json!(side);
            out["body"] = comment["body"].clone();
            out
        })
        .collect();
    let mut body = json!({"event": event, "body": payload["body"], "comments": comments});
    if let Some(head) = expected_head {
        body["commit_id"] = json!(head);
    }
    body
}

fn reaction_content(content: &str) -> &'static str {
    match content {
        "thumbs-up" => "THUMBS_UP",
        "thumbs-down" => "THUMBS_DOWN",
        "laugh" => "LAUGH",
        "hooray" => "HOORAY",
        "confused" => "CONFUSED",
        "heart" => "HEART",
        "rocket" => "ROCKET",
        _ => "EYES",
    }
}

/// `setFileViewedResolver`: one batched mutation, each press under its own alias, in order.
fn files_viewed_mutation(count: usize) -> String {
    let mut declarations = String::new();
    let mut fields = String::new();
    for i in 0..count {
        declarations.push_str(&format!(
            "$_{i}_pullRequestId:ID!$_{i}_path:String!$_{i}_viewed:Boolean!"
        ));
        fields.push_str(&format!(
            "_{i}_markFileAsViewed:markFileAsViewed(input:{{pullRequestId:$_{i}_pullRequestId path:$_{i}_path}})@include(if:$_{i}_viewed){{clientMutationId}}_{i}_unmarkFileAsViewed:unmarkFileAsViewed(input:{{pullRequestId:$_{i}_pullRequestId path:$_{i}_path}})@skip(if:$_{i}_viewed){{clientMutationId}}"
        ));
    }
    format!("mutation SetFileViewed({declarations}){{{fields}}}")
}

/// The host write behind each method, after the service's refusals.
async fn write(
    settings: &Value,
    project: &ListProject,
    tag: &str,
    number: u64,
    payload: &Value,
) -> Result<(), Value> {
    let (owner, name) = owner_name(&project.repository);
    let (rest_base, _) = github::api_urls(&project.host);
    match tag {
        "comment" => {
            if str_of(payload, "body").trim().is_empty() {
                return Err(operation_error("comment", "A comment cannot be empty."));
            }
            if !allowed(
                &viewer(settings, project, number, "comment").await?,
                "comment",
            ) {
                return Err(operation_error(
                    "comment",
                    "You need write access on this repository to comment on a change request.",
                ));
            }
            let op = "commentOnPullRequest";
            let run = async {
                let subject = node_id(settings, project, number, op).await?;
                mutate(
                    settings,
                    project,
                    op,
                    docs::ADD_COMMENT,
                    json!({"subjectId": subject, "body": payload["body"]}),
                )
                .await
            };
            run.await
                .map(drop)
                .map_err(|e| github_failure("comment", "comment", &e))
        }
        "update" => {
            let fields: Vec<&str> = ["title", "body", "maintainerCanModify"]
                .into_iter()
                .filter(|key| !payload[*key].is_null())
                .collect();
            if fields.is_empty() {
                return Err(operation_error("update", "Nothing was changed."));
            }
            let op = "updatePullRequest";
            let run = async {
                let id = node_id(settings, project, number, op).await?;
                let mut variables = json!({"pullRequestId": id});
                for key in fields {
                    variables[key] = payload[key].clone();
                }
                mutate(settings, project, op, docs::UPDATE_PULL_REQUEST, variables).await
            };
            run.await
                .map(drop)
                .map_err(|e| github_failure("update", "updateChangeRequest", &e))
        }
        "updateComment" => {
            if str_of(payload, "body").trim().is_empty() {
                return Err(operation_error(
                    "updateComment",
                    "A comment cannot be empty.",
                ));
            }
            let op = "updateComment";
            let comment = str_of(payload, "commentId");
            let run = async {
                require_subject(settings, project, number, comment, op).await?;
                let variables = json!({"commentId": comment, "body": payload["body"]});
                let document = if payload["kind"] == "issue-comment" {
                    docs::UPDATE_ISSUE_COMMENT
                } else {
                    docs::UPDATE_REVIEW_COMMENT
                };
                mutate(settings, project, op, document, variables).await
            };
            run.await.map(drop).map_err(|e| github_failure(op, op, &e))
        }
        "submitReview" => {
            let op = "submitReview";
            let verdict = str_of(payload, "verdict");
            let has_comments = payload["comments"]
                .as_array()
                .is_some_and(|c| !c.is_empty());
            if verdict != "approve" && str_of(payload, "body").trim().is_empty() && !has_comments {
                return Err(operation_error(
                    op,
                    "A review needs a summary or at least one comment.",
                ));
            }
            let viewer = viewer(settings, project, number, op).await?;
            let verdicts = viewer.get("verdicts").and_then(Value::as_array);
            if !verdicts.is_some_and(|v| v.iter().any(|x| x == verdict)) {
                let label = match verdict {
                    "approve" => "approve",
                    "request-changes" => "request changes on",
                    _ => "review",
                };
                return Err(operation_error(
                    op,
                    &format!(
                        "You need write access on this repository to {label} a change request."
                    ),
                ));
            }
            if has_comments && !allowed(&viewer, "comment") {
                return Err(operation_error(
                    op,
                    "You need write access on this repository to comment on a line of a change request.",
                ));
            }
            let head = pinned_head(
                settings,
                project,
                number,
                payload["expectedHeadSha"].as_str(),
                op,
            )
            .await?;
            github::send(
                settings,
                github::Request {
                    host: &project.host,
                    operation: op,
                    method: reqwest::Method::POST,
                    url: format!("{rest_base}/repos/{owner}/{name}/pulls/{number}/reviews"),
                    body: Some(review_submission(payload, head.as_deref())),
                    interactive: true,
                    graphql: false,
                    accept: None,
                },
            )
            .await
            .map(drop)
            .map_err(|e| github_failure(op, op, &e))
        }
        "replyToThread" => {
            let op = "replyToThread";
            if str_of(payload, "body").trim().is_empty() {
                return Err(operation_error(op, "A reply cannot be empty."));
            }
            if !allowed(&viewer(settings, project, number, op).await?, "comment") {
                return Err(operation_error(
                    op,
                    "You need write access on this repository to reply to a review conversation.",
                ));
            }
            let api = "replyToReviewThread";
            let thread = str_of(payload, "threadId");
            let run = async {
                require_subject(settings, project, number, thread, api).await?;
                mutate(
                    settings,
                    project,
                    api,
                    docs::ADD_REVIEW_THREAD_REPLY,
                    json!({"threadId": thread, "body": payload["body"]}),
                )
                .await
            };
            run.await.map(drop).map_err(|e| github_failure(op, op, &e))
        }
        "setThreadResolution" => {
            let op = "setThreadResolution";
            if !allowed(&viewer(settings, project, number, op).await?, "resolve") {
                return Err(operation_error(
                    op,
                    "You need write access on this repository, or to have opened this change request, to resolve a review conversation.",
                ));
            }
            let api = "setReviewThreadResolution";
            let thread = str_of(payload, "threadId");
            let run = async {
                require_subject(settings, project, number, thread, api).await?;
                let document = if payload["resolved"] == json!(true) {
                    docs::RESOLVE_REVIEW_THREAD
                } else {
                    docs::UNRESOLVE_REVIEW_THREAD
                };
                mutate(
                    settings,
                    project,
                    api,
                    document,
                    json!({"threadId": thread}),
                )
                .await
            };
            run.await.map(drop).map_err(|e| github_failure(op, op, &e))
        }
        "setReaction" => {
            let op = "setReaction";
            let run = async {
                let subject = match payload["subjectId"].as_str() {
                    None => node_id(settings, project, number, op).await?,
                    Some(subject) => {
                        require_subject(settings, project, number, subject, op).await?;
                        subject.to_owned()
                    }
                };
                let variables = json!({
                    "subjectId": subject,
                    "content": reaction_content(str_of(payload, "content")),
                });
                let document = if payload["reacted"] == json!(true) {
                    docs::ADD_REACTION
                } else {
                    docs::REMOVE_REACTION
                };
                mutate(settings, project, op, document, variables).await
            };
            run.await.map(drop).map_err(|e| github_failure(op, op, &e))
        }
        "requestReviewers" => {
            let op = "requestReviewers";
            if !allowed(
                &viewer(settings, project, number, op).await?,
                "requestReviewers",
            ) {
                return Err(operation_error(op, REVIEWER_REQUEST_REFUSAL));
            }
            let reviewers = payload["reviewers"].as_array().cloned().unwrap_or_default();
            let ids = |kind: &str| -> Vec<Value> {
                reviewers
                    .iter()
                    .filter(|r| r["kind"] == kind)
                    .map(|r| r["id"].clone())
                    .collect()
            };
            let requested = payload["requested"] == json!(true);
            github::send(
                settings,
                github::Request {
                    host: &project.host,
                    operation: "setReviewerRequest",
                    method: if requested {
                        reqwest::Method::POST
                    } else {
                        reqwest::Method::DELETE
                    },
                    url: format!(
                        "{rest_base}/repos/{owner}/{name}/pulls/{number}/requested_reviewers"
                    ),
                    body: Some(json!({"reviewers": ids("user"), "team_reviewers": ids("team")})),
                    interactive: true,
                    graphql: false,
                    accept: None,
                },
            )
            .await
            .map(drop)
            .map_err(|e| github_failure(op, "setReviewerRequest", &e))
        }
        "setLabels" => {
            let op = "setLabels";
            if !allowed(&viewer(settings, project, number, op).await?, "labels") {
                return Err(operation_error(op, LABEL_CHANGE_REFUSAL));
            }
            let issue = format!("{rest_base}/repos/{owner}/{name}/issues/{number}/labels");
            let labels: Vec<String> = payload["labels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|l| l.as_str().map(str::to_owned))
                .collect();
            let send = |method: reqwest::Method, url: String, body: Option<Value>| {
                github::send(
                    settings,
                    github::Request {
                        host: &project.host,
                        operation: op,
                        method,
                        url,
                        body,
                        interactive: true,
                        graphql: false,
                        accept: None,
                    },
                )
            };
            let result = if payload["applied"] == json!(true) {
                send(
                    reqwest::Method::POST,
                    issue,
                    Some(json!({"labels": labels})),
                )
                .await
                .map(drop)
            } else {
                let mut result = Ok(());
                for label in &labels {
                    let url = format!("{issue}/{}", super::remote::encode_uri_component(label));
                    if let Err(error) = send(reqwest::Method::DELETE, url, None).await {
                        result = Err(error);
                        break;
                    }
                }
                result
            };
            result.map_err(|e| github_failure(op, op, &e))
        }
        _ => {
            let op = "setFilesViewed";
            let files = payload["files"].as_array().cloned().unwrap_or_default();
            if files.is_empty() {
                return Ok(());
            }
            let api = "setPullRequestFilesViewed";
            let run = async {
                let id = node_id(settings, project, number, api).await?;
                let mut variables = Map::new();
                for (i, file) in files.iter().enumerate() {
                    variables.insert(format!("_{i}_pullRequestId"), json!(id));
                    variables.insert(format!("_{i}_path"), file["path"].clone());
                    variables.insert(format!("_{i}_viewed"), file["viewed"].clone());
                }
                mutate(
                    settings,
                    project,
                    api,
                    &files_viewed_mutation(files.len()),
                    Value::Object(variables),
                )
                .await
            };
            run.await.map(drop).map_err(|e| github_failure(op, op, &e))
        }
    }
}

/// One write: `setFilesViewed` leaves the readers be; the others refresh them when GitHub may
/// have taken the write.
pub async fn dispatch(
    state: &SharedState,
    tag: &str,
    reference: &Ref,
    payload: &Value,
) -> Result<Value, Value> {
    let project = github_project(state, reference).await?;
    let settings = crate::forge::settings(state);
    let result = write(&settings, &project, tag, reference.number, payload).await;
    let reached_host = match &result {
        Ok(()) => true,
        Err(error) => error.get("cause").is_some(),
    };
    if tag != "setFilesViewed" && reached_host {
        super::pull_requests::refresh_after_mutation(state, payload).await;
    } else if tag != "setFilesViewed" {
        super::pr_detail::forget(Some(&reference.key()));
        super::pr_activity::forget(Some(&reference.key()));
    }
    result.map(|()| Value::Null)
}
