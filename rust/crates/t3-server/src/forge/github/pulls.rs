//! The pull request reads behind `GitHubSourceControlProvider` (`sourceControlProvider.graphql`):
//! one pull request by number, URL or head branch.

use serde_json::{Map, Value, json};

use super::repository::{self, Locator, Reference};
use super::{GitHubError, graphql};

const PULL_REQUEST_NODE: &str = "fragment PullRequestNode on PullRequest {
  number
  title
  url
  baseRefName
  headRefName
  headRefOid
  state
  isDraft
  mergedAt
  closedAt
  updatedAt
  isCrossRepository
  headRepository {
    name
    nameWithOwner
  }
  headRepositoryOwner {
    login
  }
}";

fn by_number_query() -> String {
    format!(
        "query PullRequestByNumber($owner: String!, $name: String!, $number: Int!) {{
  repository(owner: $owner, name: $name) {{
    pullRequest(number: $number) {{
      ...PullRequestNode
    }}
  }}
}}

{PULL_REQUEST_NODE}"
    )
}

/// `PullRequestsByHead` as T3's batching GraphQL client sends it alone: minified, with its
/// variables and root field aliased `_0_`.
const BY_HEAD_QUERY: &str = "query PullRequestsByHead($_0_owner:String!$_0_name:String!$_0_head:String!$_0_states:[PullRequestState!]$_0_first:Int!){_0_repository:repository(owner:$_0_owner name:$_0_name){pullRequests(headRefName:$_0_head states:$_0_states first:$_0_first orderBy:{field:CREATED_AT direction:DESC}){nodes{...PullRequestNode}}}}fragment PullRequestNode on PullRequest{number title url baseRefName headRefName headRefOid state isDraft mergedAt closedAt updatedAt isCrossRepository headRepository{name nameWithOwner}headRepositoryOwner{__typename login}}";

/// `GitHubFailure`: a failed read as the provider reports it.
#[derive(Debug, Clone)]
pub struct ReadFailure {
    pub reason: Option<&'static str>,
    pub detail: String,
    /// `Schema.Defect` encoding of the cause.
    pub cause: Option<Value>,
}

impl ReadFailure {
    /// `failure(detail)`.
    pub fn new(detail: impl Into<String>) -> Self {
        Self {
            reason: None,
            detail: detail.into(),
            cause: None,
        }
    }

    /// `notFound(cause)`: the pull request detail over a plain `Error`.
    fn not_found(cause: &str) -> Self {
        Self {
            cause: Some(json!({"name": "Error", "message": cause})),
            ..Self::new(PULL_REQUEST_NOT_FOUND)
        }
    }
}

pub const PULL_REQUEST_NOT_FOUND: &str =
    "Pull request not found. Check the PR number or URL and try again.";

/// `fromGitHubApiError`.
pub fn from_github_error(error: &GitHubError, not_found: &str) -> ReadFailure {
    let (detail, reason) = match error {
        GitHubError::CliMissing { .. } => (
            "No GitHub credential on the server. Set GH_TOKEN, or install the GitHub CLI and run `gh auth login`.".to_owned(),
            Some("missing-tool"),
        ),
        GitHubError::NotSignedIn { .. } => (error.message(), Some("unauthenticated")),
        GitHubError::Authentication { .. } => (
            "GitHub is not authenticated. Run `gh auth login` (or set GH_TOKEN) and retry.".to_owned(),
            Some("unauthenticated"),
        ),
        GitHubError::RateLimit { .. } | GitHubError::Paused { .. } => (
            format!(
                "GitHub API rate limit exceeded. Requests resume {}.",
                rate_limit_reset(error.retry_at())
            ),
            Some("rate-limited"),
        ),
        GitHubError::NotFound { .. } => (
            match error.access_hint() {
                None => not_found.to_owned(),
                Some(hint) => format!("{not_found} {hint} {}", super::ACCESS_HINT_STAKES),
            },
            Some("not-found"),
        ),
        GitHubError::Response { status, .. } => (
            non_empty(error.message()),
            if error.reason() == "forbidden" {
                Some("forbidden")
            } else if *status == 422 {
                Some("invalid")
            } else {
                None
            },
        ),
        GitHubError::Request { .. } => (non_empty(error.message()), Some("unreachable")),
        GitHubError::CliFailed { .. }
        | GitHubError::CliTimeout { .. }
        | GitHubError::Other { .. } => {
            (non_empty(error.message()), None)
        }
    };
    ReadFailure {
        reason,
        detail,
        cause: Some(error.defect()),
    }
}

fn non_empty(message: String) -> String {
    if message.trim().is_empty() {
        "GitHub request failed.".to_owned()
    } else {
        message.trim().to_owned()
    }
}

fn rate_limit_reset(retry_at: Option<i64>) -> String {
    match retry_at {
        None => "when the limit resets".into(),
        Some(at) => format!(
            "at {} UTC",
            crate::time::format_iso(at)[..19].replace('T', " ")
        ),
    }
}

fn trimmed(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// `normalizeGitHubPullRequestState`.
fn state_of(node: &Value) -> &'static str {
    let state = node["state"].as_str().map(|s| s.trim().to_uppercase());
    if node["mergedAt"]
        .as_str()
        .is_some_and(|s| !s.trim().is_empty())
        || state.as_deref() == Some("MERGED")
    {
        "merged"
    } else if state.as_deref() == Some("CLOSED") {
        "closed"
    } else {
        "open"
    }
}

/// `toPullRequestRecord` + `normalizeGitHubPullRequestRecord` + `toChangeRequest`: `None` for a
/// row missing what every reader needs.
pub fn change_request(node: &Value) -> Option<Value> {
    let number = node["number"].as_u64().filter(|n| *n >= 1)?;
    let title = trimmed(&node["title"])?;
    let url = trimmed(&node["url"])?;
    let base = node["baseRefName"]
        .as_str()
        .map(|s| s.trim_matches(|c: char| c.is_ascii_whitespace()))
        .filter(|s| !s.is_empty())?
        .to_owned();
    let head = trimmed(&node["headRefName"])?;
    let updated_at = node["updatedAt"].as_str()?;
    let updated_ms = crate::time::parse_iso(updated_at)?;
    let explicit = trimmed(&node["headRepository"]["nameWithOwner"]);
    let repo_name = trimmed(&node["headRepository"]["name"]);
    let owner_login = trimmed(&node["headRepositoryOwner"]["login"]).or_else(|| {
        explicit
            .as_deref()
            .filter(|n| n.contains('/'))
            .and_then(|n| n.split('/').next())
            .map(str::to_owned)
    });
    let name_with_owner = explicit.or_else(|| match (&owner_login, &repo_name) {
        (Some(owner), Some(name)) => Some(format!("{owner}/{name}")),
        _ => None,
    });
    let mut record = Map::new();
    record.insert("provider".into(), json!("github"));
    record.insert("number".into(), json!(number));
    record.insert("title".into(), json!(title));
    record.insert("url".into(), json!(url));
    record.insert("baseRefName".into(), json!(base));
    record.insert("headRefName".into(), json!(head));
    if let Some(sha) = trimmed(&node["headRefOid"]) {
        record.insert("headSha".into(), json!(sha));
    }
    record.insert("state".into(), json!(state_of(node)));
    if node["isDraft"] == json!(true) {
        record.insert("isDraft".into(), json!(true));
    }
    record.insert(
        "closedAt".into(),
        node.get("closedAt").cloned().unwrap_or(Value::Null),
    );
    record.insert(
        "mergedAt".into(),
        node.get("mergedAt").cloned().unwrap_or(Value::Null),
    );
    record.insert(
        "updatedAt".into(),
        json!(crate::time::format_iso(updated_ms)),
    );
    if let Some(cross) = node["isCrossRepository"].as_bool() {
        record.insert("isCrossRepository".into(), json!(cross));
    }
    if let Some(name) = name_with_owner {
        record.insert("headRepositoryNameWithOwner".into(), json!(name));
    }
    if let Some(owner) = owner_login {
        record.insert("headRepositoryOwnerLogin".into(), json!(owner));
    }
    Some(Value::Object(record))
}

/// `PullRequestListState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListState {
    Open,
    Closed,
    Merged,
    All,
}

impl ListState {
    fn graphql(self) -> &'static [&'static str] {
        match self {
            ListState::Open => &["OPEN"],
            ListState::Closed => &["CLOSED"],
            ListState::Merged => &["MERGED"],
            ListState::All => &["OPEN", "CLOSED", "MERGED"],
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            ListState::Open => "open",
            ListState::Closed => "closed",
            ListState::Merged => "merged",
            ListState::All => "all",
        }
    }
}

const OWNER_HEAD_SCAN_LIMIT: u64 = 100;

/// `restPullRequestNode`: a REST pull request reshaped into the GraphQL node.
fn rest_pull_request_node(pr: &Value) -> Option<Value> {
    let merged_at = pr.get("merged_at")?;
    let state = pr["state"].as_str()?;
    let head_repo = &pr["head"]["repo"];
    Some(json!({
        "number": pr["number"].as_u64()?,
        "title": pr["title"].as_str()?,
        "url": pr["html_url"].as_str()?,
        "baseRefName": pr["base"]["ref"].as_str()?,
        "headRefName": pr["head"]["ref"].as_str()?,
        "headRefOid": pr["head"]["sha"].as_str()?,
        "state": if merged_at.is_null() { state.to_uppercase() } else { "MERGED".to_owned() },
        "isDraft": pr["draft"] == json!(true),
        "mergedAt": merged_at,
        "closedAt": pr.get("closed_at")?,
        "updatedAt": pr["updated_at"].as_str()?,
        "isCrossRepository": head_repo["full_name"] != pr["base"]["repo"]["full_name"],
        "headRepository": if head_repo.is_null() { Value::Null } else {
            json!({"name": head_repo["name"], "nameWithOwner": head_repo["full_name"]})
        },
        "headRepositoryOwner": if head_repo.is_null() { Value::Null } else {
            json!({"__typename": head_repo["owner"]["type"], "login": head_repo["owner"]["login"]})
        },
    }))
}

/// `listByHead`: the newest pull requests whose head is `head_selector` (`owner:branch` or
/// `branch`).
pub async fn list_by_head(
    settings: &Value,
    locator: &Locator,
    head_selector: &str,
    state: ListState,
    limit: u64,
) -> Result<Vec<Value>, ReadFailure> {
    let unreadable = repository_unreadable(locator);
    let limit = limit.clamp(1, 100);
    let selector = head_selector.trim();
    let owner_match = selector.split_once(':').filter(|(owner, name)| {
        !owner.is_empty() && !owner.contains(['/', ' ', '\t', '\n', '\r']) && !name.is_empty()
    });
    if let Some((owner, head)) = owner_match {
        // GraphQL cannot filter heads by owner, and names like a fork's `main` match thousands.
        let rest_state = match state {
            ListState::All | ListState::Open => state.as_str(),
            _ => "closed",
        };
        let query = format!(
            "head={}&state={rest_state}&sort=created&direction=desc&per_page={OWNER_HEAD_SCAN_LIMIT}",
            crate::forge::remote::encode_form_component(&format!("{owner}:{head}"))
        );
        let path = format!(
            "repos/{}/{}/pulls?{query}",
            crate::forge::remote::encode_uri_component(&locator.owner),
            crate::forge::remote::encode_uri_component(&locator.name)
        );
        let body = super::rest_get(
            settings,
            &locator.host,
            "listPullRequestsByHead",
            &path,
            true,
        )
        .await
        .map_err(|e| from_github_error(&e, &unreadable))?;
        let Some(entries) = body.as_array() else {
            return Err(ReadFailure::new(
                "GitHub returned an invalid change request list.",
            ));
        };
        return Ok(entries
            .iter()
            .filter_map(rest_pull_request_node)
            .filter_map(|node| change_request(&node))
            .filter(|row| state == ListState::All || row["state"] == state.as_str())
            .take(limit as usize)
            .collect());
    }
    let head = selector;
    let states = state.graphql();
    let first = limit;
    let data = graphql(
        settings,
        &locator.host,
        "listPullRequestsByHead",
        BY_HEAD_QUERY,
        json!({"_0_owner": locator.owner, "_0_name": locator.name, "_0_head": head,
            "_0_states": states, "_0_first": first}),
        true,
    )
    .await
    .map_err(|e| from_github_error(&e, &unreadable))?;
    if data["_0_repository"].is_null() {
        let error = GitHubError::NotFound {
            host: locator.host.clone(),
            operation: "listPullRequestsByHead".into(),
            github_errors: Vec::new(),
            credential: None,
            account: None,
            repository_visible: false,
        };
        return Err(from_github_error(&error, &unreadable));
    }
    Ok(data["_0_repository"]["pullRequests"]["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(change_request)
        .collect())
}

pub fn repository_unreadable(locator: &Locator) -> String {
    format!(
        "GitHub could not find the repository {}/{} on {}, or the credential cannot see it.",
        locator.owner, locator.name, locator.host
    )
}

/// `readPullRequest`: the change request a reference names in this checkout.
pub async fn read_pull_request(
    settings: &Value,
    cwd: &str,
    reference: &str,
    host: Option<&str>,
) -> Result<Value, ReadFailure> {
    match repository::parse_pull_request_reference(reference) {
        Reference::Branch(head) => {
            let locator = repository::resolve_for_checkout(cwd, host)
                .await
                .map_err(ReadFailure::new)?;
            // `gh pr view <branch>` prefers an open pull request, then the newest of any state.
            let open = list_by_head(settings, &locator, &head, ListState::Open, 1).await?;
            if let Some(found) = open.into_iter().next() {
                return Ok(found);
            }
            let all = list_by_head(settings, &locator, &head, ListState::All, 1).await?;
            all.into_iter()
                .next()
                .ok_or_else(|| ReadFailure::not_found("No pull request has this head branch."))
        }
        parsed => {
            let (locator, number) = match parsed {
                Reference::Url(locator, number) => (locator, number),
                Reference::Number(number) => (
                    repository::resolve_for_checkout(cwd, host)
                        .await
                        .map_err(ReadFailure::new)?,
                    number,
                ),
                Reference::Branch(_) => unreachable!(),
            };
            let decode_detail = "GitHub returned an invalid pull request.";
            let data = graphql(
                settings,
                &locator.host,
                "getPullRequest",
                &by_number_query(),
                json!({"owner": locator.owner, "name": locator.name, "number": number}),
                true,
            )
            .await
            .map_err(|e| from_github_error(&e, PULL_REQUEST_NOT_FOUND))?;
            let node = &data["repository"]["pullRequest"];
            if node.is_null() {
                return Err(ReadFailure::not_found("The pull request does not exist."));
            }
            change_request(node).ok_or_else(|| ReadFailure {
                cause: Some(json!({"name": "Error", "message": "Malformed pull request."})),
                ..ReadFailure::new(decode_detail)
            })
        }
    }
}
