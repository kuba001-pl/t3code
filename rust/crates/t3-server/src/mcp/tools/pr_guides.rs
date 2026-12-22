//! `write_pull_request_guides`: start a review guide run per pull request through
//! `PullRequestReviewGuideService.generate`, each failure reported on its own row.

use serde_json::{Value, json};

use super::pull_requests::{
    known_projects, project_for, require_capability, resolve_target, service_error_message,
    target_error_message, text,
};
use super::{access, ok};
use crate::SharedState;
use crate::mcp::{Caller, ToolResult};

pub async fn write_pull_request_guides(
    state: &SharedState,
    caller: &Caller,
    args: &Value,
) -> ToolResult {
    access::capability_writer(state, caller).await?;
    require_capability(state, caller)?;
    let caller_thread = match &caller.thread {
        Some(thread) => access::shell(state, &thread.thread_id).await.ok().flatten(),
        None => None,
    };
    let known = known_projects(state).await;
    let caller_project = caller_thread
        .as_ref()
        .and_then(|thread| thread["projectId"].as_str())
        .and_then(|id| known.iter().find(|project| project.id == id));
    let inputs = args["pullRequests"].as_array().cloned().unwrap_or_default();
    let rows = inputs.iter().map(|input| {
        let known = &known;
        async move {
            let url_project = match (text(input, "url"), text(input, "host"), text(input, "repository")) {
                (None, Some(host), Some(repository)) => {
                    project_for(known, host, repository, caller_project).or(caller_project)
                }
                _ => caller_project,
            };
            let target = match resolve_target(input, url_project.and_then(|p| p.identity.as_ref())) {
                Ok(target) => target,
                Err(error) => {
                    return json!({
                        "host": text(input, "host").unwrap_or_default(),
                        "repository": text(input, "repository").unwrap_or_default(),
                        "number": input["number"].as_u64().unwrap_or(0),
                        "url": text(input, "url").unwrap_or_default(),
                        "outcome": "failed",
                        "detail": target_error_message(&error),
                    });
                }
            };
            let mut row = target.identity();
            let Some(project) =
                project_for(known, &target.key.host, &target.key.repository, caller_project)
            else {
                row["outcome"] = json!("failed");
                row["detail"] = json!(format!(
                    "No project in this environment is a checkout of {}, so its pull requests cannot be read here. Add one with t3_project_create.",
                    target.key.repository
                ));
                return row;
            };
            let reference = crate::forge::pr_reads::Ref {
                project_id: project.id.clone(),
                host: Some(target.key.host.clone()),
                repository: target.key.repository.clone(),
                number: target.key.number,
                expected_account_id: None,
            };
            match crate::forge::pr_dispatch::generate_review_guide(state, &reference).await {
                Ok(result) => {
                    row["outcome"] =
                        json!(if result["started"] == true { "started" } else { "running" });
                    row["detail"] = Value::Null;
                }
                Err(error) => {
                    row["outcome"] = json!("failed");
                    row["detail"] = json!(
                        error["detail"]
                            .as_str()
                            .map_or_else(|| service_error_message(&error), str::to_owned)
                    );
                }
            }
            row
        }
    });
    let guides = futures_util::future::join_all(rows).await;
    ok(json!({"guides": guides}))
}
