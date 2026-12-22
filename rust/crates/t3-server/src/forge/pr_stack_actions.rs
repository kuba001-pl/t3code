//! `runGitHubStackAction` (`githubStackActions.ts`, `githubStackRebase.ts`): merging a stack up
//! to a layer, arming its auto-merge, and rebasing every open layer. A stack whose number, layers
//! or heads are not the ones the user reviewed is refused before anything is written.

use std::time::Duration;

use base64::Engine;
use serde_json::{Value, json};

use super::github::documents as docs;
use super::github::{self, GitHubError, Request, aliased};
use super::pr_actions::{action_summary, merge_method};
use super::pr_details::owner_name;
use super::pr_writes::node_id;
use super::pull_requests::ListProject;
use crate::vcs::process::{self, Output, Run, VcsError};

const OPERATION: &str = "runGitHubStackAction";
const MERGE_WAIT_MS: i64 = 5 * 60_000;

fn stack_error(tag: &'static str, message: impl Into<String>, cause: Option<Value>) -> GitHubError {
    GitHubError::Other {
        tag,
        message: message.into(),
        cause,
    }
}

fn changed() -> GitHubError {
    stack_error(
        "GitHubStackChangedError",
        "The stack changed. Refresh it before trying again.",
        None,
    )
}

fn unsupported() -> GitHubError {
    stack_error(
        "GitHubStackUnsupportedError",
        "This operation is not supported for this stack.",
        None,
    )
}

fn invalid(cause: Option<Value>) -> GitHubError {
    stack_error(
        "GitHubStackResponseInvalidError",
        "GitHub returned an unreadable stack operation response.",
        cause,
    )
}

/// One stack action; `Some` carries the pull request an auto-merge mutation answered with.
pub async fn run(
    settings: &Value,
    project: &ListProject,
    number: u64,
    payload: &Value,
) -> Result<Option<Value>, GitHubError> {
    let op = "runPullRequestAction";
    match payload["action"].as_str().unwrap_or_default() {
        // A stack's auto-merge request sits on the layer it was armed on and covers those below.
        "disable-auto-merge" => {
            let id = node_id(settings, project, number, op).await?;
            let data = github::graphql(
                settings,
                &project.host,
                op,
                docs::DISABLE_STACK_AUTO_MERGE,
                json!({"pullRequestId": id}),
                true,
            )
            .await?;
            Ok(action_summary(
                &data["disablePullRequestAutoMerge"]["pullRequest"],
            ))
        }
        "enable-auto-merge" => {
            let armed = async {
                pinned_stack(settings, project, number, payload, "enable-auto-merge").await?;
                let id = node_id(settings, project, number, op).await?;
                let mut input = json!({
                    "pullRequestId": id,
                    "mergeMethod": merge_method(payload["mergeMethod"].as_str()),
                });
                if let Some(head) = expected_head(payload, number) {
                    input["expectedHeadOid"] = json!(head);
                }
                input["includeStack"] = json!(true);
                github::graphql(
                    settings,
                    &project.host,
                    op,
                    docs::ENABLE_PULL_REQUEST_AUTO_MERGE,
                    json!({"input": input}),
                    true,
                )
                .await
            };
            match armed.await {
                Ok(data) => Ok(action_summary(
                    &data["enablePullRequestAutoMerge"]["pullRequest"],
                )),
                // Like `gh pr merge --auto`: a stack that can merge now merges.
                Err(GitHubError::Response {
                    messages: Some(messages),
                    ..
                }) if messages.iter().any(|m| m.contains("already mergeable")) => {
                    merge(settings, project, number, payload).await?;
                    Ok(None)
                }
                Err(error) => Err(error),
            }
        }
        "update-branch" => {
            rebase(settings, project, number, payload).await?;
            Ok(None)
        }
        _ => {
            merge(settings, project, number, payload).await?;
            Ok(None)
        }
    }
}

fn expected_head(payload: &Value, number: u64) -> Option<&str> {
    payload["expectedStackHeads"]
        .as_array()?
        .iter()
        .find(|layer| layer["number"].as_u64() == Some(number))?["headSha"]
        .as_str()
        .map(str::trim)
}

struct Pinned {
    stack: Value,
    /// The open layers the action touches, bottom first.
    open: Vec<Value>,
    target_head: String,
}

/// The stack as GitHub has it now, once it matches what the user reviewed.
async fn pinned_stack(
    settings: &Value,
    project: &ListProject,
    number: u64,
    payload: &Value,
    action: &str,
) -> Result<Pinned, GitHubError> {
    let listed = github::rest_get(
        settings,
        &project.host,
        OPERATION,
        &format!("repos/{}/stacks?pull_request={number}", project.repository),
        true,
    )
    .await?;
    let stack = super::pr_reads::decode_stack(&listed).map_err(|message| {
        let GitHubError::Other { cause, .. } = GitHubError::unreadable(OPERATION, &message) else {
            return invalid(None);
        };
        invalid(cause)
    })?;
    let layers = stack["layers"].as_array().cloned().unwrap_or_default();
    let updating = action == "update-branch";
    let Some(at) = layers
        .iter()
        .position(|layer| layer["number"].as_u64() == Some(number))
        .filter(|at| {
            stack["number"] == payload["stackNumber"] && (!updating || at + 1 == layers.len())
        })
    else {
        return Err(changed());
    };
    let affected = if updating {
        &layers[..]
    } else {
        &layers[..=at]
    };
    let open: Vec<Value> = affected
        .iter()
        .filter(|layer| layer["state"] != "merged")
        .cloned()
        .collect();
    if !updating && layers[at]["state"] != "open" {
        return Err(unsupported());
    }
    let expected: Vec<(u64, &str)> = payload["expectedStackHeads"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| Some((e["number"].as_u64()?, e["headSha"].as_str()?.trim())))
        .collect();
    let distinct: std::collections::HashSet<u64> = expected.iter().map(|(n, _)| *n).collect();
    let pinned = |layer: &Value| {
        let head = layer["headSha"].as_str().filter(|h| !h.is_empty());
        head.is_some_and(|head| {
            expected
                .iter()
                .any(|(n, sha)| layer["number"].as_u64() == Some(*n) && *sha == head)
        })
    };
    if !payload["expectedStackHeads"].is_array()
        || expected.len() != open.len()
        || distinct.len() != open.len()
        || !open.iter().all(pinned)
    {
        return Err(changed());
    }
    if open.is_empty() || open.iter().any(|layer| layer["state"] != "open") {
        return Err(unsupported());
    }
    if !updating && open.iter().any(|layer| layer["isDraft"] == json!(true)) {
        return Err(unsupported());
    }
    Ok(Pinned {
        target_head: layers[at]["headSha"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        stack,
        open,
    })
}

/// `MergeResponse`, without fields it does not declare.
fn decode_merge(text: &str) -> Result<Value, GitHubError> {
    let unreadable =
        |message: String| invalid(Some(json!({"name": "SchemaError", "message": message})));
    let body: Value = serde_json::from_str(text)
        .map_err(|_| unreadable("Expected a valid JSON string".to_owned()))?;
    if !body.is_object() {
        return Err(unreadable("Expected object".to_owned()));
    }
    let missing = |key: &str| unreadable(format!("Missing key\n  at [\"{key}\"]"));
    let status = body.get("status").ok_or_else(|| missing("status"))?;
    if !matches!(
        status.as_str(),
        Some("pending" | "merged" | "enqueued" | "failed")
    ) {
        return Err(unreadable(
            "Expected \"pending\" | \"merged\" | \"enqueued\" | \"failed\"\n  at [\"status\"]"
                .to_owned(),
        ));
    }
    let details = body.get("details").ok_or_else(|| missing("details"))?;
    if !details.is_object() {
        return Err(unreadable("Expected object\n  at [\"details\"]".to_owned()));
    }
    let mut kept = json!({});
    for key in ["uuid", "message"] {
        match details.get(key) {
            None => {}
            Some(Value::String(text)) => kept[key] = json!(text),
            Some(_) => {
                return Err(unreadable(format!(
                    "Expected string | undefined\n  at [\"details\"][\"{key}\"]"
                )));
            }
        }
    }
    Ok(json!({"status": status, "details": kept}))
}

/// GitHub merges a stack in the background; its status is read until it settles.
async fn merge(
    settings: &Value,
    project: &ListProject,
    number: u64,
    payload: &Value,
) -> Result<(), GitHubError> {
    let pinned = pinned_stack(settings, project, number, payload, "merge").await?;
    let (base, _) = github::api_urls(&project.host);
    let path = format!(
        "{base}/repos/{}/pulls/{number}/merge-async",
        project.repository
    );
    let request = |method: reqwest::Method, url: String, body: Option<Value>| Request {
        host: &project.host,
        operation: OPERATION,
        method,
        url,
        body,
        interactive: true,
        graphql: false,
        accept: None,
    };
    let answer = github::send(
        settings,
        request(
            reqwest::Method::PUT,
            path.clone(),
            Some(json!({
                "merge_method": payload["mergeMethod"].as_str().unwrap_or("merge"),
                "merge_action": "default",
                "sha": pinned.target_head,
            })),
        ),
    )
    .await?;
    let mut result = decode_merge(&answer.text)?;
    let deadline = crate::time::now_ms() + MERGE_WAIT_MS;
    let mut wait = 1_000;
    while result["status"] == "pending" && crate::time::now_ms() < deadline {
        let Some(uuid) = result["details"]["uuid"].as_str().filter(|u| !u.is_empty()) else {
            return Err(invalid(None));
        };
        let poll = format!("{path}/{}", super::remote::encode_uri_component(uuid));
        tokio::time::sleep(Duration::from_millis(wait)).await;
        wait = (wait * 2).min(10_000);
        let answer = github::send(settings, request(reqwest::Method::GET, poll, None)).await?;
        result = decode_merge(&answer.text)?;
    }
    match result["status"].as_str() {
        Some("pending") => Err(stack_error(
            "GitHubStackMergePendingError",
            "The merge is still running on GitHub. Check its status there before submitting another request.",
            None,
        )),
        Some("failed") => Err(stack_error(
            "GitHubStackMergeRejectedError",
            "GitHub refused the stack merge. Check the stack's branch rules and merge requirements.",
            Some(result),
        )),
        _ => Ok(()),
    }
}

struct Layer {
    number: u64,
    branch: String,
    head: String,
}

async fn rebase(
    settings: &Value,
    project: &ListProject,
    number: u64,
    payload: &Value,
) -> Result<(), GitHubError> {
    let Pinned { stack, open, .. } =
        pinned_stack(settings, project, number, payload, "update-branch").await?;
    let (owner, name) = owner_name(&project.repository);
    let access = aliased::request_all(
        settings,
        &project.host,
        OPERATION,
        &aliased::BRANCH_ACCESS,
        open.iter()
            .map(|layer| json!({"owner": owner, "name": name, "number": layer["number"]}))
            .collect(),
    )
    .await?;
    // A current layer reports viewerCanUpdateBranch=false even when restacking makes it stale.
    let writable = |data: &Value| {
        let pull = &data["repository"]["pullRequest"];
        let head = &pull["headRepository"];
        head.is_object()
            && (pull["maintainerCanModify"] == json!(true)
                || super::pr_details::can_write(&head["viewerPermission"]))
    };
    if !access.iter().all(writable) {
        return Err(stack_error(
            "GitHubStackPermissionError",
            "You cannot update every branch in this stack. Check write access and fork maintainer permissions before retrying.",
            None,
        ));
    }
    let merged_head = stack["layers"].as_array().and_then(|layers| {
        let first = layers
            .iter()
            .position(|l| l["number"] == open[0]["number"])?;
        layers[first.checked_sub(1)?]["headSha"]
            .as_str()
            .map(str::to_owned)
    });
    let layers: Vec<Layer> = open
        .iter()
        .map(|layer| Layer {
            number: layer["number"].as_u64().unwrap_or_default(),
            branch: layer["headBranch"].as_str().unwrap_or_default().to_owned(),
            head: layer["headSha"].as_str().unwrap_or_default().to_owned(),
        })
        .collect();
    let base = stack["base"].as_str().unwrap_or_default();
    // GitHub has no stack rebase; per-PR updates replay the lower layers' old commits.
    Box::pin(cascade(
        settings,
        project,
        base,
        &layers,
        merged_head.as_deref(),
    ))
    .await
}

/// The step a cascade stopped in (`GitHubStackRebaseGitError` in a `GitHubStackRebaseFailedError`).
fn stopped(step: &str, number: u64, completed: usize, cause: Value) -> GitHubError {
    let message = format!(
        "Stack rebase stopped at PR #{number} while {step}. {completed} layers were rebased."
    );
    let cause = json!({"name": "GitHubStackRebaseGitError", "message": message, "cause": cause});
    stack_error("GitHubStackRebaseFailedError", message, Some(cause))
}

/// `cascadeRebaseStack`: replays each layer onto the one below in a throwaway clone and pushes it
/// with a lease on the reviewed head.
async fn cascade(
    settings: &Value,
    project: &ListProject,
    base: &str,
    layers: &[Layer],
    merged_head: Option<&str>,
) -> Result<(), GitHubError> {
    let credential =
        github::app::credential_for(settings, &project.host, &project.repository).await?;
    let first = &layers[0];
    let directory = tempfile::Builder::new()
        .prefix("t3-stack-rebase-")
        .tempdir()
        .map_err(|error| {
            let path = std::env::temp_dir().to_string_lossy().into_owned();
            let cause = crate::workspace::wire::platform_defect(
                &error,
                "makeTempDirectoryScoped",
                "mkdtemp",
                &path,
            );
            stopped("preparing", first.number, 0, cause)
        })?;
    let cwd = directory.path().to_string_lossy().into_owned();
    let remote = format!(
        "https://{}/{}.git",
        project.host.trim().to_lowercase(),
        project.repository
    );
    // The token stays in the process's environment, out of URLs, arguments and git's config.
    let basic = base64::engine::general_purpose::STANDARD
        .encode(format!("x-access-token:{}", credential.token));
    let env: Vec<(String, String)> = [
        ("GIT_TERMINAL_PROMPT", "0".to_owned()),
        ("GIT_CONFIG_COUNT", "3".to_owned()),
        ("GIT_CONFIG_KEY_0", format!("http.{remote}.extraheader")),
        (
            "GIT_CONFIG_VALUE_0",
            format!("AUTHORIZATION: basic {basic}"),
        ),
        ("GIT_CONFIG_KEY_1", "user.name".to_owned()),
        ("GIT_CONFIG_VALUE_1", "T3 Code".to_owned()),
        ("GIT_CONFIG_KEY_2", "user.email".to_owned()),
        ("GIT_CONFIG_VALUE_2", "noreply@t3.codes".to_owned()),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value))
    .collect();
    let git = async |args: &[&str], any_exit: bool| -> Result<Output, VcsError> {
        let mut run = Run::git("cascadeRebaseStack", &cwd, args).timeout(120_000);
        run.env = env.clone();
        run.allow_non_zero_exit = any_exit;
        process::run(run).await
    };
    let failed = |step: &'static str, number: u64, completed: usize| {
        move |error: VcsError| stopped(step, number, completed, error.as_defect())
    };

    git(&["init", "--quiet"], false)
        .await
        .map_err(failed("preparing", first.number, 0))?;
    git(&["remote", "add", "origin", &remote], false)
        .await
        .map_err(failed("preparing", first.number, 0))?;
    let refspec = |branch: &str| format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
    let refspecs: Vec<String> = std::iter::once(refspec(base))
        .chain(layers.iter().map(|layer| refspec(&layer.branch)))
        .collect();
    let mut fetch = vec!["fetch", "--quiet", "--no-tags", "origin"];
    fetch.extend(refspecs.iter().map(String::as_str));
    git(&fetch, false)
        .await
        .map_err(failed("fetching", first.number, 0))?;

    let mut parent_old = format!("origin/{base}");
    let mut parent_new = parent_old.clone();
    // A squash or rebase merge leaves the merged layer's commits outside the base's history.
    let mut merged_parent = None;
    if let Some(merged) = merged_head {
        let ancestor = git(&["merge-base", "--is-ancestor", merged, &first.head], true)
            .await
            .map_err(failed("reading the fork point", first.number, 0))?;
        if ancestor.exit_code == 0 {
            merged_parent = Some(merged.to_owned());
        }
    }
    for (index, layer) in layers.iter().enumerate() {
        // The bottom layer leaves out the merged layer or its fork point, a higher one the
        // reviewed head below it.
        let upstream = match (index, merged_parent.take()) {
            (0, Some(merged)) => merged,
            (0, None) => git(&["merge-base", &parent_old, &layer.head], false)
                .await
                .map_err(failed("reading the fork point", layer.number, index))?
                .stdout
                .trim()
                .to_owned(),
            _ => parent_old.clone(),
        };
        git(&["checkout", "--quiet", "--detach", &layer.head], false)
            .await
            .map_err(failed("checking out", layer.number, index))?;
        let replayed = git(
            &["rebase", "--quiet", "--onto", &parent_new, &upstream],
            true,
        )
        .await
        .map_err(failed("rebasing", layer.number, index))?;
        if replayed.exit_code != 0 {
            let _ = git(&["rebase", "--abort"], true).await;
            let number = layer.number;
            let message = format!(
                "PR #{number} conflicts with the layer below it. {index} layers were rebased; resolve #{number} with `gh stack rebase` and push."
            );
            let cause = json!({"name": "GitHubStackRebaseConflictError", "message": message});
            return Err(stack_error(
                "GitHubStackRebaseFailedError",
                message,
                Some(cause),
            ));
        }
        let rebased = git(&["rev-parse", "HEAD"], false)
            .await
            .map_err(failed("rebasing", layer.number, index))?
            .stdout
            .trim()
            .to_owned();
        if rebased != layer.head {
            let lease = format!(
                "--force-with-lease=refs/heads/{}:{}",
                layer.branch, layer.head
            );
            let target = format!("{rebased}:refs/heads/{}", layer.branch);
            git(&["push", "--quiet", &lease, "origin", &target], false)
                .await
                .map_err(failed("pushing", layer.number, index))?;
        }
        parent_old = layer.head.clone();
        parent_new = rebased;
    }
    Ok(())
}
