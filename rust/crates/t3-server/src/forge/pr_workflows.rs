//! Workflow runs of a pull request's head: the ones GitHub holds back until a maintainer approves
//! them, the ones still to finish, and the approval itself.

use serde_json::{Value, json};

use super::github::documents as docs;
use super::github::listing::{nodes_of, trimmed};
use super::github::{self, GitHubError};
use super::pr_detail::read_core;
use super::pr_details::{next_cursor, owner_name};
use super::pull_requests::ListProject;

const WORKFLOW_APPROVAL_LIMIT: usize = 1_000;
const LIST: &str = "listWorkflowRunsRequiringApproval";

pub(super) struct Run {
    pub(super) id: u64,
    pub(super) name: String,
    pub(super) url: Option<String>,
    pull_requests: Vec<u64>,
}

/// `RawWorkflowRunsSchema`: the page's runs, or what about it cannot be read.
fn decode_runs(body: &Value) -> Result<Vec<(&Value, Run)>, String> {
    if body.is_null() {
        return Err("Expected a valid JSON string".to_owned());
    }
    let runs = match body.get("workflow_runs") {
        None => return Err("Missing key\n  at [\"workflow_runs\"]".to_owned()),
        Some(runs) => runs
            .as_array()
            .ok_or("Expected array\n  at [\"workflow_runs\"]")?,
    };
    runs.iter()
        .enumerate()
        .map(|(index, run)| {
            let at = |key: &str| format!("  at [\"workflow_runs\"][{index}][\"{key}\"]");
            let id = run["id"]
                .as_u64()
                .ok_or_else(|| format!("Expected number\n{}", at("id")))?;
            let pull_requests = match run.get("pull_requests") {
                None => Vec::new(),
                Some(listed) => listed
                    .as_array()
                    .ok_or_else(|| format!("Expected array | undefined\n{}", at("pull_requests")))?
                    .iter()
                    .filter_map(|pr| pr["number"].as_u64())
                    .collect(),
            };
            let decoded = Run {
                id,
                name: trimmed(&run["name"]).unwrap_or_else(|| format!("Workflow run {id}")),
                url: trimmed(&run["html_url"]),
                pull_requests,
            };
            Ok((run, decoded))
        })
        .collect()
}

fn encode(value: &str) -> String {
    super::remote::encode_uri_component(value)
}

pub(super) struct Head<'a> {
    pub(super) number: u64,
    pub(super) sha: &'a str,
    pub(super) branch: &'a str,
    pub(super) owner: &'a str,
    pub(super) cross_repository: bool,
}

async fn list_heads(
    settings: &Value,
    project: &ListProject,
    branch: &str,
) -> Result<(Vec<Value>, bool), GitHubError> {
    let (owner, name) = owner_name(&project.repository);
    let mut heads: Vec<Value> = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let mut vars = json!({"owner": owner, "name": name, "head": branch});
        if let Some(after) = &after {
            vars["after"] = json!(after);
        }
        let data = github::graphql(
            settings,
            &project.host,
            LIST,
            docs::PULL_REQUEST_HEADS,
            vars,
            true,
        )
        .await?;
        let connection = &data["repository"]["pullRequests"];
        heads.extend(nodes_of(connection).into_iter().cloned());
        match next_cursor(&connection["pageInfo"]) {
            Some(cursor) if after.as_deref() == Some(cursor.as_str()) => return Ok((heads, true)),
            Some(_) if heads.len() > WORKFLOW_APPROVAL_LIMIT => return Ok((heads, true)),
            Some(cursor) => after = Some(cursor),
            None => return Ok((heads, false)),
        }
    }
}

async fn action_required_runs(
    settings: &Value,
    project: &ListProject,
    head: &Head<'_>,
    interactive: bool,
) -> Result<Vec<Run>, GitHubError> {
    let (owner, name) = owner_name(&project.repository);
    let mut runs = Vec::new();
    let mut page = 1;
    while runs.len() <= WORKFLOW_APPROVAL_LIMIT {
        let path = format!(
            "repos/{owner}/{name}/actions/runs?head_sha={}&branch={}&event=pull_request&status=action_required&per_page=100&page={page}",
            encode(head.sha),
            encode(head.branch)
        );
        let body = github::rest_get(settings, &project.host, LIST, &path, interactive).await?;
        let listed = decode_runs(&body).map_err(|said| GitHubError::unreadable(LIST, &said))?;
        let last = listed.len() < 100;
        runs.extend(listed.into_iter().map(|(_, run)| run));
        if last {
            break;
        }
        page += 1;
    }
    Ok(runs)
}

fn refused(message: String) -> GitHubError {
    GitHubError::Other {
        tag: "GitHubWorkflowApprovalRefusedError",
        message,
        cause: None,
    }
}

/// `workflowApprovalReadError`.
fn unreadable(cause: Value) -> GitHubError {
    GitHubError::Other {
        tag: "GitHubPullRequestReadError",
        message: format!("GitHub returned an unreadable {LIST} response."),
        cause: Some(cause),
    }
}

/// `listWorkflowRunsRequiringApproval`: approval-gated runs of exactly this pull request's head,
/// or why GitHub cannot say (a head shared by another pull request, a cut list).
pub(super) async fn approval_runs(
    settings: &Value,
    project: &ListProject,
    head: &Head<'_>,
    interactive: bool,
) -> Result<Vec<Run>, GitHubError> {
    let unique = async {
        let (heads, truncated) = list_heads(settings, project, head.branch).await?;
        if truncated || heads.len() > WORKFLOW_APPROVAL_LIMIT {
            return Err(refused(format!(
                "GitHub returned more than {WORKFLOW_APPROVAL_LIMIT} pull requests for this head branch."
            )));
        }
        let exact: Vec<&Value> = heads
            .iter()
            .filter(|h| {
                trimmed(&h["headRefOid"]).as_deref() == Some(head.sha)
                    && h["isCrossRepository"] == json!(head.cross_repository)
                    && trimmed(&h["headRepositoryOwner"]["login"])
                        .is_some_and(|o| o.to_lowercase() == head.owner.to_lowercase())
            })
            .collect();
        if exact.len() != 1 || exact[0]["number"].as_u64() != Some(head.number) {
            return Err(refused(format!(
                "The head revision matched {} pull requests instead of uniquely matching #{}.",
                exact.len(),
                head.number
            )));
        }
        Ok(())
    };
    let runs = async {
        let runs = action_required_runs(settings, project, head, interactive)
            .await
            .map_err(|error| unreadable(error.defect()))?;
        if runs.len() > WORKFLOW_APPROVAL_LIMIT {
            return Err(refused(format!(
                "GitHub returned more than {WORKFLOW_APPROVAL_LIMIT} workflow runs awaiting approval."
            )));
        }
        Ok(runs)
    };
    let ((), runs) = tokio::try_join!(unique, runs)?;
    if !head.cross_repository && runs.iter().any(|r| r.pull_requests.is_empty()) {
        return Err(unreadable(json!({
            "name": "Error",
            "message": "GitHub omitted workflow run pull-request associations.",
        })));
    }
    Ok(runs
        .into_iter()
        .filter(|r| {
            if r.pull_requests.is_empty() {
                head.cross_repository
            } else {
                r.pull_requests.contains(&head.number)
            }
        })
        .collect())
}

/// `listUnfinishedWorkflowRuns`.
pub(super) async fn unfinished_runs(
    settings: &Value,
    project: &ListProject,
    head_sha: &str,
) -> Result<Vec<Run>, GitHubError> {
    let (owner, name) = owner_name(&project.repository);
    let path = format!(
        "repos/{owner}/{name}/actions/runs?head_sha={}&per_page=100",
        encode(head_sha)
    );
    let body = github::rest_get(
        settings,
        &project.host,
        "listUnfinishedWorkflowRuns",
        &path,
        false,
    )
    .await?;
    let runs = decode_runs(&body)
        .map_err(|said| GitHubError::unreadable("listUnfinishedWorkflowRuns", &said))?;
    Ok(runs
        .into_iter()
        .filter(|(raw, _)| {
            matches!(
                raw["status"].as_str(),
                Some("requested" | "queued" | "pending" | "waiting" | "in_progress")
            )
        })
        .map(|(_, run)| run)
        .collect())
}

/// The head a workflow approval holds to.
struct ApprovalHead {
    sha: String,
    branch: String,
    owner: String,
    cross_repository: bool,
}

impl ApprovalHead {
    async fn read(
        settings: &Value,
        project: &ListProject,
        number: u64,
    ) -> Result<Self, GitHubError> {
        let pr = read_core(settings, project, number).await?.pr;
        let (Some(sha), Some(owner)) = (
            trimmed(&pr["headRefOid"]),
            trimmed(&pr["headRepositoryOwner"]["login"]),
        ) else {
            return Err(GitHubError::Other {
                tag: "GitHubWorkflowApprovalHeadUnavailableError",
                message: format!("GitHub did not report a complete head revision for #{number}."),
                cause: None,
            });
        };
        Ok(Self {
            sha,
            branch: pr["headRefName"].as_str().unwrap_or_default().to_owned(),
            owner,
            cross_repository: pr["isCrossRepository"] == json!(true),
        })
    }

    async fn runs(
        &self,
        settings: &Value,
        project: &ListProject,
        number: u64,
    ) -> Result<Vec<Run>, GitHubError> {
        let head = Head {
            number,
            sha: &self.sha,
            branch: &self.branch,
            owner: &self.owner,
            cross_repository: self.cross_repository,
        };
        approval_runs(settings, project, &head, true).await
    }

    fn same(&self, other: &Self) -> bool {
        self.cross_repository == other.cross_repository
            && self.sha == other.sha
            && self.branch == other.branch
            && self.owner.to_lowercase() == other.owner.to_lowercase()
    }
}

/// `runPullRequestAction`'s `approve-workflows`: each held run of this head, one at a time. The
/// head and the list are read again before every approval, so code pushed meanwhile never runs on
/// an approval given for something else.
pub(super) async fn approve(
    settings: &Value,
    project: &ListProject,
    number: u64,
) -> Result<(), GitHubError> {
    let (owner, name) = owner_name(&project.repository);
    let (base, _) = github::api_urls(&project.host);
    let expected = ApprovalHead::read(settings, project, number).await?;
    for run in expected.runs(settings, project, number).await? {
        let current = ApprovalHead::read(settings, project, number).await?;
        if !current.same(&expected) {
            return Err(GitHubError::Other {
                tag: "GitHubWorkflowApprovalHeadChangedError",
                message: format!(
                    "The head revision of #{number} changed before its workflows could be approved."
                ),
                cause: None,
            });
        }
        let listed = current.runs(settings, project, number).await?;
        if !listed.iter().any(|r| r.id == run.id) {
            continue;
        }
        github::send(
            settings,
            github::Request {
                host: &project.host,
                operation: "approveWorkflowRun",
                method: reqwest::Method::POST,
                url: format!(
                    "{base}/repos/{owner}/{name}/actions/runs/{}/approve",
                    run.id
                ),
                body: None,
                interactive: true,
                graphql: false,
                accept: None,
            },
        )
        .await?;
    }
    Ok(())
}
