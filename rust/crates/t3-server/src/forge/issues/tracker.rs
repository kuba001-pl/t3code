//! The port every issue tracker implements (`source-control-core/server/IssueTracker.ts`): the
//! failure shape, the inputs, and the dispatch to each driver. Trackers answer with the neutral
//! contract shapes as JSON (`TrackerIssueSummary`, `TrackerIssueDetail`, ...).

use serde_json::{Value, json};

use super::{azure, forgejo, github, gitlab, jira, linear};
use crate::SharedState;

/// `IssueTrackerError`.
#[derive(Debug, Clone)]
pub struct TrackerError {
    pub tracker: String,
    pub operation: String,
    pub reason: &'static str,
    pub detail: String,
    pub retry_at: Option<i64>,
    /// `Schema.Defect` of what went wrong underneath.
    pub cause: Option<Box<Value>>,
}

impl TrackerError {
    pub fn new(
        tracker: &str,
        operation: &str,
        reason: &'static str,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            tracker: tracker.to_owned(),
            operation: operation.to_owned(),
            reason,
            detail: detail.into(),
            retry_at: None,
            cause: None,
        }
    }

    pub fn with_cause(mut self, cause: Value) -> Self {
        self.cause = Some(Box::new(cause));
        self
    }

    pub fn with_retry_at(mut self, retry_at: Option<i64>) -> Self {
        self.retry_at = retry_at;
        self
    }

    /// `trackerDetail`: the wire errors carry a non-empty one.
    pub fn wire_detail(&self) -> String {
        let detail = self.detail.trim();
        if detail.is_empty() {
            "The issue tracker request failed.".to_owned()
        } else {
            detail.to_owned()
        }
    }

    /// `isTrackerUnusable`.
    pub fn unusable(&self) -> bool {
        matches!(self.reason, "missing-tool" | "unauthenticated")
    }

    /// `Schema.Defect` of this error as a cause.
    pub fn defect(&self) -> Value {
        let mut defect = json!({
            "name": "IssueTrackerError",
            "message": format!("{} failed in {}: {}", self.tracker, self.operation, self.detail),
        });
        if let Some(cause) = &self.cause {
            defect["cause"] = (**cause).clone();
        }
        defect
    }

    /// `toIssueError(operation)`.
    pub fn to_issue_error(&self, operation: &str) -> Value {
        if self.unusable() {
            return json!({
                "_tag": "IssueUnavailableError",
                "reason": if self.reason == "missing-tool" { "tool-missing" } else { "unauthenticated" },
                "tracker": self.tracker,
                "cause": self.defect(),
            });
        }
        let mut error = json!({
            "_tag": "IssueOperationError",
            "operation": operation,
            "detail": self.wire_detail(),
        });
        if matches!(self.reason, "not-found" | "rate-limited") {
            error["reason"] = json!(self.reason);
        }
        if let Some(retry_at) = self.retry_at {
            error["retryAt"] = json!(retry_at);
        }
        error["cause"] = self.defect();
        error
    }
}

pub type TrackerResult<T = Value> = Result<T, TrackerError>;

/// Which driver serves a tracker kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    GitHub,
    GitLab,
    Forgejo,
    AzureDevOps,
    Linear,
    Jira,
}

impl Kind {
    /// `IssueTrackerRegistry.get`: null for a kind with no implementation here.
    pub fn of(tracker: &str) -> Option<Kind> {
        Some(match tracker {
            "github" => Kind::GitHub,
            "gitlab" => Kind::GitLab,
            "forgejo" => Kind::Forgejo,
            "azure-devops" => Kind::AzureDevOps,
            "linear" => Kind::Linear,
            "jira" => Kind::Jira,
            _ => return None,
        })
    }

    pub fn is_standalone(self) -> bool {
        matches!(self, Kind::Linear | Kind::Jira)
    }

    /// The standalone tracker's host (`standalone.host`).
    pub fn standalone_host(self) -> Option<&'static str> {
        match self {
            Kind::Linear => Some("linear.app"),
            Kind::Jira => Some("atlassian.net"),
            _ => None,
        }
    }

    pub fn capabilities(self) -> Value {
        match self {
            Kind::GitHub => github::capabilities(),
            Kind::GitLab => gitlab::capabilities(),
            Kind::Forgejo => forgejo::capabilities(),
            Kind::AzureDevOps => azure::capabilities(),
            Kind::Linear => linear::capabilities(),
            Kind::Jira => jira::capabilities(),
        }
    }

    pub fn has_templates(self) -> bool {
        !matches!(self, Kind::Jira | Kind::AzureDevOps)
    }

    pub fn has_link_read(self) -> bool {
        matches!(self, Kind::GitHub)
    }
}

/// A tracker as one account sees it (`asIssueTrackerAccount`), with what its calls need.
#[derive(Clone)]
pub struct Api {
    pub kind: Kind,
    pub state: SharedState,
    pub settings: Value,
    /// The standalone tracker account; `None` is its first.
    pub account: Option<String>,
    /// `SourceControlRateLimit.Interactive`: someone is waiting on this call.
    pub interactive: bool,
}

/// `IssueScopeTarget` / `IssueTarget`.
#[derive(Debug, Clone)]
pub struct Target {
    pub cwd: String,
    pub host: String,
    pub scope: String,
    pub key: String,
}

/// The `listIssues` input.
#[derive(Debug, Clone)]
pub struct ListInput {
    pub involvement: String,
    pub viewer: Option<String>,
    pub state: String,
    pub limit: u64,
    pub query: Option<String>,
    pub labels: Vec<String>,
    pub assignee: Option<String>,
    pub sort: String,
    pub cursor: Option<String>,
    /// Whether to re-read tracker metadata for a first page.
    pub refresh: bool,
}

/// `update`'s present fields.
#[derive(Debug, Clone, Default)]
pub struct UpdateInput {
    pub title: Option<String>,
    pub body: Option<String>,
    pub labels: Option<Vec<String>>,
    pub assignees: Option<Vec<String>>,
}

impl Api {
    pub async fn get_viewer(&self, target: &Target) -> TrackerResult<String> {
        match self.kind {
            Kind::GitHub => github::get_viewer(self, target).await,
            Kind::GitLab => gitlab::get_viewer(self, target).await,
            Kind::Forgejo => forgejo::get_viewer(self, target).await,
            Kind::AzureDevOps => azure::get_viewer(self, target).await,
            Kind::Linear => linear::get_viewer(self).await,
            Kind::Jira => jira::get_viewer(self).await,
        }
    }

    /// `{items, nextCursor}`.
    pub async fn list_issues(&self, target: &Target, input: &ListInput) -> TrackerResult {
        match self.kind {
            Kind::GitHub => github::list_issues(self, target, input).await,
            Kind::GitLab => gitlab::list_issues(self, target, input).await,
            Kind::Forgejo => forgejo::list_issues(self, target, input).await,
            Kind::AzureDevOps => azure::list_issues(self, target, input).await,
            Kind::Linear => linear::list_issues(self, target, input).await,
            Kind::Jira => jira::list_issues(self, target, input).await,
        }
    }

    pub async fn get_issue(&self, target: &Target) -> TrackerResult {
        // Boxed: the detail reads are large futures, and holding every tracker's inline
        // overflowed a worker's stack in debug builds.
        match self.kind {
            Kind::GitHub => Box::pin(github::get_issue(self, target)).await,
            Kind::GitLab => Box::pin(gitlab::get_issue(self, target)).await,
            Kind::Forgejo => Box::pin(forgejo::get_issue(self, target)).await,
            Kind::AzureDevOps => Box::pin(azure::get_issue(self, target)).await,
            Kind::Linear => Box::pin(linear::get_issue(self, target)).await,
            Kind::Jira => Box::pin(jira::get_issue(self, target)).await,
        }
    }

    /// `getIssueLink ?? getIssue`, as `{title, url, displayKey}`.
    pub async fn get_issue_link(&self, target: &Target) -> TrackerResult {
        let issue = match self.kind {
            Kind::GitHub => github::get_issue_link(self, target).await?,
            _ => self.get_issue(target).await?,
        };
        Ok(json!({"title": issue["title"], "url": issue["url"], "displayKey": issue["displayKey"]}))
    }

    pub async fn get_comments(&self, target: &Target, cursor: &str) -> TrackerResult {
        match self.kind {
            Kind::GitHub => github::get_comments(self, target, cursor).await,
            Kind::GitLab => gitlab::get_comments(self, target, cursor).await,
            Kind::Forgejo => forgejo::get_comments(self, target, cursor).await,
            Kind::AzureDevOps => azure::get_comments(self, target, cursor).await,
            Kind::Linear => linear::get_comments(self, target, cursor).await,
            Kind::Jira => jira::get_comments(self, target, cursor).await,
        }
    }

    pub async fn create(
        &self,
        target: &Target,
        title: &str,
        body: &str,
        labels: &[String],
        assignees: &[String],
    ) -> TrackerResult {
        match self.kind {
            Kind::GitHub => github::create(self, target, title, body, labels, assignees).await,
            Kind::GitLab => gitlab::create(self, target, title, body, labels, assignees).await,
            Kind::Forgejo => forgejo::create(self, target, title, body, labels, assignees).await,
            Kind::AzureDevOps => azure::create(self, target, title, body, labels, assignees).await,
            Kind::Linear => linear::create(self, target, title, body, labels, assignees).await,
            Kind::Jira => jira::create(self, target, title, body, labels, assignees).await,
        }
    }

    pub async fn comment(
        &self,
        target: &Target,
        body: &str,
        audience: Option<&str>,
    ) -> TrackerResult<()> {
        match self.kind {
            Kind::GitHub => github::comment(self, target, body).await,
            Kind::GitLab => gitlab::comment(self, target, body).await,
            Kind::Forgejo => forgejo::comment(self, target, body).await,
            Kind::AzureDevOps => azure::comment(self, target, body).await,
            Kind::Linear => linear::comment(self, target, body).await,
            Kind::Jira => jira::comment(self, target, body, audience).await,
        }
    }

    pub async fn update(&self, target: &Target, input: &UpdateInput) -> TrackerResult<()> {
        match self.kind {
            Kind::GitHub => github::update(self, target, input).await,
            Kind::GitLab => gitlab::update(self, target, input).await,
            Kind::Forgejo => forgejo::update(self, target, input).await,
            Kind::AzureDevOps => azure::update(self, target, input).await,
            Kind::Linear => linear::update(self, target, input).await,
            Kind::Jira => jira::update(self, target, input).await,
        }
    }

    pub async fn set_state(&self, target: &Target, state: &str) -> TrackerResult<()> {
        match self.kind {
            Kind::GitHub => github::set_state(self, target, state).await,
            Kind::GitLab => gitlab::set_state(self, target, state).await,
            Kind::Forgejo => forgejo::set_state(self, target, state).await,
            Kind::AzureDevOps => azure::set_state(self, target, state).await,
            Kind::Linear => linear::set_state(self, target, state).await,
            Kind::Jira => jira::set_state(self, target, state).await,
        }
    }

    /// `setReaction`; only called when `capabilities.reactions` is true.
    pub async fn set_reaction(
        &self,
        target: &Target,
        subject_id: Option<&str>,
        content: &str,
        reacted: bool,
    ) -> TrackerResult<()> {
        match self.kind {
            Kind::GitHub => github::set_reaction(self, target, subject_id, content, reacted).await,
            Kind::GitLab => gitlab::set_reaction(self, target, subject_id, content, reacted).await,
            Kind::Forgejo => {
                forgejo::set_reaction(self, target, subject_id, content, reacted).await
            }
            Kind::AzureDevOps => {
                azure::set_reaction(self, target, subject_id, content, reacted).await
            }
            Kind::Linear => linear::set_reaction(self, target, subject_id, content, reacted).await,
            Kind::Jira => Err(TrackerError::new("jira", "setReaction", "failed", "")),
        }
    }

    pub async fn list_templates(&self, target: &Target) -> TrackerResult {
        match self.kind {
            Kind::GitHub => github::list_templates(self, target).await,
            Kind::GitLab => gitlab::list_templates(self, target).await,
            Kind::Forgejo => forgejo::list_templates(self, target).await,
            Kind::AzureDevOps => Err(TrackerError::new(
                "azure-devops",
                "listTemplates",
                "failed",
                "",
            )),
            Kind::Linear => linear::list_templates(self, target).await,
            Kind::Jira => Err(TrackerError::new("jira", "listTemplates", "failed", "")),
        }
    }

    pub async fn list_candidates(&self, target: &Target, query: Option<&str>) -> TrackerResult {
        match self.kind {
            Kind::GitHub => github::list_candidates(self, target).await,
            Kind::GitLab => gitlab::list_candidates(self, target).await,
            Kind::Forgejo => forgejo::list_candidates(self, target).await,
            Kind::AzureDevOps => azure::list_candidates(self, target).await,
            Kind::Linear => linear::list_candidates(self, target).await,
            Kind::Jira => jira::list_candidates(self, target, query).await,
        }
    }
}

/// `trimmed`: a non-blank string, trimmed.
pub fn trimmed(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// A connection's non-null `nodes`.
pub fn nodes(connection: &Value) -> Vec<&Value> {
    connection["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|n| !n.is_null())
        .collect()
}
