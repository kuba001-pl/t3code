//! What a list, a link and a watch know of a merge request (`getChangeRequestSummary` of
//! `GitLabPullRequestProvider.ts`): the merge request itself, its line counts, and who approved it.

use serde_json::{Map, Value, json};

use super::{Call, CliError, execute, parsed};
use crate::forge::pr_list::ProviderError;
use crate::forge::pull_requests::ListProject;
use crate::forge::remote::encode_uri_component;

const STATS_QUERY: &str = "query($fullPath: ID!, $iids: [String!]) {
  project(fullPath: $fullPath) {
    mergeRequests(iids: $iids, first: 100) {
      nodes { iid diffStatsSummary { additions deletions } }
    }
  }
}";
const STATES_QUERY: &str = "query($fullPath: ID!, $iids: [String!]) {
  metadata { enterprise }
  project(fullPath: $fullPath) {
    mergeRequests(iids: $iids, first: 100) {
      nodes { iid approved approvedBy(first: 1) { nodes { username } }
  reviewers(first: 20) { nodes { username mergeRequestInteraction { reviewState } } }
  headPipeline { status } }
    }
  }
}";

impl CliError {
    /// `gitLabProviderFailure`.
    pub fn reason(&self) -> &'static str {
        match self.tag {
            "GitLabCliUnavailableError" => "missing-tool",
            "GitLabCliAuthenticationError" => "unauthenticated",
            "GitLabCliRateLimitError" => "rate-limited",
            "GitLabMergeRequestNotFoundError" => "not-found",
            _ => "failed",
        }
    }

    /// Whether nothing else would be answered either.
    fn is_final(&self) -> bool {
        matches!(
            self.reason(),
            "missing-tool" | "unauthenticated" | "rate-limited"
        )
    }

    /// `PullRequestProviderError` for `operation`.
    pub fn provider_error(&self, operation: &str) -> ProviderError {
        ProviderError {
            provider: "gitlab".into(),
            operation: operation.to_owned(),
            reason: self.reason(),
            detail: self.detail.clone(),
            access_hint: None,
            retry_at: None,
            cause: Some(self.defect()),
        }
    }
}

fn unreadable(operation: &'static str) -> CliError {
    CliError::unreadable(
        "GitLabMergeRequestReadError",
        operation,
        &format!("GitLab CLI returned an unreadable {operation} response."),
        "Expected a merge request",
    )
}

fn trimmed(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

async fn read(project: &ListProject, number: u64) -> Result<Value, CliError> {
    let path = format!(
        "projects/{}/merge_requests/{number}?include_diverged_commits_count=true",
        encode_uri_component(project.repository.trim())
    );
    let output = execute(Call {
        cwd: &project.workspace_root,
        host: Some(&project.host),
        args: vec!["api".into(), path],
        ..Call::default()
    })
    .await?;
    let texts = [
        "title",
        "web_url",
        "source_branch",
        "target_branch",
        "created_at",
        "updated_at",
    ];
    parsed(&output)
        .filter(|raw| raw["iid"].is_i64() && texts.iter().all(|key| raw[*key].is_string()))
        .ok_or_else(|| unreadable("getMergeRequestDetail"))
}

/// The answer's `data` about one merge request, and whether this GitLab is a paid one.
async fn ask(
    project: &ListProject,
    number: u64,
    operation: &'static str,
    query: &str,
) -> Result<(Value, Value), CliError> {
    let body = json!({
        "query": query,
        "variables": {"fullPath": project.repository, "iids": [number.to_string()]},
    });
    let args = [
        "api", "graphql", "--method", "POST", "--input", "-", "--header",
    ];
    let mut args: Vec<String> = args.map(str::to_owned).into();
    args.push("Content-Type: application/json".into());
    let output = execute(Call {
        cwd: &project.workspace_root,
        host: Some(&project.host),
        args,
        stdin: Some(body.to_string()),
        ..Call::default()
    })
    .await?;
    let answer = parsed(&output).filter(|answer| answer["data"].is_object());
    let data = answer.ok_or_else(|| unreadable(operation))?["data"].take();
    let node = data["project"]["mergeRequests"]["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|node| node["iid"].as_str() == Some(&number.to_string()))
        .cloned()
        .unwrap_or_default();
    Ok((node, data["metadata"]["enterprise"].clone()))
}

fn actor(raw: &Value) -> Value {
    match trimmed(&raw["username"]) {
        None => Value::Null,
        Some(login) => json!({
            "login": login,
            "name": trimmed(&raw["name"]),
            "avatarUrl": trimmed(&raw["avatar_url"]),
        }),
    }
}

/// `toListState`, into a summary: the review decision is left out where GitLab cannot say.
fn add_list_state(summary: &mut Map<String, Value>, node: &Value, enterprise: &Value) {
    if !node.is_object() {
        return;
    }
    let status = node["headPipeline"]["status"].as_str();
    let checks = status.and_then(|status| match status.trim().to_lowercase().as_str() {
        "success" => Some("passing"),
        "failed" | "canceled" | "canceling" => Some("failing"),
        "skipped" | "manual" => None,
        _ => Some("pending"),
    });
    summary.insert("checksState".into(), json!(checks));
    let asks_for_changes = |reviewer: &Value| {
        reviewer["mergeRequestInteraction"]["reviewState"] == "REQUESTED_CHANGES"
    };
    let reviewers = node["reviewers"]["nodes"].as_array();
    if reviewers.is_some_and(|reviewers| reviewers.iter().any(asks_for_changes)) {
        summary.insert("reviewDecision".into(), json!("changes-requested"));
        return;
    }
    let approvals = node["approvedBy"]["nodes"].as_array().map(Vec::len);
    let (Some(approved), Some(approvals)) = (node["approved"].as_bool(), approvals) else {
        return;
    };
    if !approved && approvals == 0 && enterprise.is_null() {
        return;
    }
    let decision = if !approved && (*enterprise == true || approvals > 0) {
        Some("review-required")
    } else {
        (approvals > 0).then_some("approved")
    };
    summary.insert("reviewDecision".into(), json!(decision));
}

/// The merge request as the pull request service shows it.
pub async fn summary(project: &ListProject, number: u64) -> Result<Value, CliError> {
    let (raw, stats, state) = tokio::join!(
        read(project, number),
        ask(project, number, "listMergeRequestStats", STATS_QUERY),
        ask(project, number, "getListStates", STATES_QUERY),
    );
    let raw = raw?;
    let stats = match stats {
        Ok((stats, _)) => stats["diffStatsSummary"].clone(),
        Err(error) if error.is_final() => return Err(error),
        Err(_) => Value::Null,
    };
    let text = |key: &str| {
        trimmed(&raw[key])
            .map(str::to_lowercase)
            .unwrap_or_default()
    };
    let merged_at = trimmed(&raw["merged_at"]);
    let is_merged = merged_at.is_some() || text("state") == "merged";
    let mergeability = match text("merge_status").as_str() {
        _ if raw["has_conflicts"] == true => "conflicting",
        "can_be_merged" => "mergeable",
        "cannot_be_merged" => "conflicting",
        _ => "unknown",
    };
    let state_name = if is_merged {
        "merged"
    } else if text("state") == "closed" {
        "closed"
    } else {
        "open"
    };
    let is_draft = [&raw["draft"], &raw["work_in_progress"]]
        .into_iter()
        .find_map(Value::as_bool)
        .unwrap_or(false);
    let changed_files = trimmed(&raw["changes_count"])
        .map(|count| count.trim_end_matches(|c: char| !c.is_ascii_digit()))
        .and_then(|count| count.parse::<u64>().ok())
        .unwrap_or(0);
    let Value::Object(mut summary) = json!({
        "provider": project.kind,
        "projectId": project.project_id,
        "repository": project.repository,
        "number": number,
        "title": raw["title"],
        "url": raw["web_url"],
        "state": state_name,
        "headBranch": raw["source_branch"],
        "baseBranch": raw["target_branch"],
        "closedAt": trimmed(&raw["closed_at"]),
        "mergedAt": merged_at,
        "updatedAt": raw["updated_at"],
        "observedAt": crate::time::now_ms(),
        "isDraft": is_draft,
        "author": actor(&raw["author"]),
        "additions": stats["additions"].as_i64().unwrap_or(0),
        "deletions": stats["deletions"].as_i64().unwrap_or(0),
        "changedFiles": changed_files,
        "mergeability": mergeability,
    }) else {
        unreachable!("an object literal");
    };
    match text("detailed_merge_status").as_str() {
        "need_rebase" => summary.insert("rebaseRequired".into(), json!(true)),
        "mergeable" => summary.insert("rebaseRequired".into(), json!(false)),
        _ => None,
    };
    if let Some(sha) = trimmed(&raw["sha"]) {
        summary.insert("headSha".into(), json!(sha));
    }
    let auto = [
        &raw["merge_when_pipeline_succeeds"],
        &raw["auto_merge_enabled"],
    ];
    if auto.iter().any(|flag| !flag.is_null()) {
        let is_on = auto.iter().any(|flag| **flag == true);
        summary.insert("autoMergeEnabled".into(), json!(is_on));
        if is_on && raw["squash_on_merge"] == true {
            summary.insert("autoMergeMethod".into(), json!("squash"));
        }
    }
    if let Ok((node, enterprise)) = state {
        add_list_state(&mut summary, &node, &enterprise);
    }
    Ok(Value::Object(summary))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_free_gitlab_without_approvals_says_nothing_about_the_review() {
        let decide = |node: Value, enterprise: Value| {
            let mut summary = Map::new();
            add_list_state(&mut summary, &node, &enterprise);
            summary.get("reviewDecision").cloned()
        };
        let node = |approved: bool, approvals: usize| json!({"approved": approved, "approvedBy": {"nodes": vec![json!({}); approvals]}});
        assert_eq!(decide(node(false, 0), Value::Null), None);
        assert_eq!(
            decide(node(false, 0), json!(true)),
            Some(json!("review-required"))
        );
        assert_eq!(decide(node(true, 0), json!(false)), Some(Value::Null));
        assert_eq!(decide(node(true, 1), Value::Null), Some(json!("approved")));
        let mut asked = node(true, 1);
        asked["reviewers"] =
            json!({"nodes": [{"mergeRequestInteraction": {"reviewState": "REQUESTED_CHANGES"}}]});
        assert_eq!(decide(asked, Value::Null), Some(json!("changes-requested")));
    }
}
