//! The pull request step of `git.runStackedAction` (`GitManager.openPrFromBranch` and
//! `runPrStep`) and its check before anything is committed (`ensurePrHeadIsNotBase`), over the
//! checkout's source control provider. GitHub and GitLab run here; other forges answer as T3
//! answers for a provider it has not registered.

use serde_json::{Value, json};

use super::driver::{self, Opts, trim_ascii};
use super::push;
use super::stacked::{Details, Failure, Progress, manager};
use super::writer::{self, PrContentInput, WriterSettings};
use crate::SharedState;
use crate::forge::git_pull_requests::{context_host, provider_error, unsupported_provider};
use crate::forge::github::pulls::{self, ListState, ReadFailure};
use crate::forge::github::{self, repository};
use crate::forge::gitlab::merge_requests;
use crate::forge::identity::repository_path_from_remote;
use crate::forge::kinds;
use crate::orchestration::title_prompt::js_trim;
use crate::orchestration::{handoff, thread};

const RANGE_COMMIT_SUMMARY_MAX_OUTPUT_BYTES: usize = 19_000;
const RANGE_DIFF_SUMMARY_MAX_OUTPUT_BYTES: usize = 19_000;
const RANGE_DIFF_PATCH_MAX_OUTPUT_BYTES: usize = 59_000;
const TEMPLATE_MAX_BYTES: usize = 8_000;
const PR_THREAD_CONTEXT_BYTES: i64 = 16_000;
const TREE_LIST_MAX_BYTES: usize = 100_000;

/// `sourceControlDefinitions.get(kind).changeRequest`.
pub struct Terms {
    pub short_label: &'static str,
    pub with_article: &'static str,
    pub singular: &'static str,
}

pub fn terms_for(kind: &str) -> Terms {
    match kind {
        "gitlab" => Terms {
            short_label: "MR",
            with_article: "an MR",
            singular: "merge request",
        },
        "unknown" => Terms {
            short_label: "change request",
            with_article: "a change request",
            singular: "change request",
        },
        _ => Terms {
            short_label: "PR",
            with_article: "a PR",
            singular: "pull request",
        },
    }
}

/// The checkout's source control provider (`sourceControlProviders.resolve`).
pub struct Forge {
    pub kind: &'static str,
    host: Option<String>,
    settings: Value,
}

impl Forge {
    pub async fn detect(state: &SharedState, cwd: &str) -> Forge {
        Self::detect_with(crate::forge::settings(state), cwd).await
    }

    pub async fn detect_with(settings: Value, cwd: &str) -> Forge {
        let context = kinds::detect_provider_context(cwd).await;
        Forge {
            kind: context.as_ref().map_or("unknown", |c| c.provider.kind),
            host: context.as_ref().and_then(context_host),
            settings,
        }
    }

    fn github(&self) -> bool {
        self.kind == "github"
    }

    fn gitlab(&self) -> bool {
        self.kind == "gitlab"
    }

    fn failure(&self, operation: &str, cwd: &str, reference: &str, read: &ReadFailure) -> Failure {
        Failure {
            message: format!(
                "Source control provider {} failed in {operation}: {}",
                self.kind, read.detail
            ),
            wire: provider_error(self.kind, operation, cwd, reference, read),
        }
    }

    async fn locator(&self, cwd: &str) -> Result<repository::Locator, ReadFailure> {
        repository::resolve_for_checkout(cwd, self.host.as_deref())
            .await
            .map_err(ReadFailure::new)
    }

    /// `listChangeRequests` for open change requests; an unregistered provider has none.
    async fn list_open(
        &self,
        cwd: &str,
        head_selector: &str,
        limit: u64,
    ) -> Result<Vec<Value>, Failure> {
        self.list(cwd, head_selector, ListState::Open, limit).await
    }

    /// `listChangeRequests`; an unregistered provider has none.
    pub(super) async fn list(
        &self,
        cwd: &str,
        head_selector: &str,
        state: ListState,
        limit: u64,
    ) -> Result<Vec<Value>, Failure> {
        self.list_in(cwd, head_selector, state, limit, None).await
    }

    /// `listChangeRequests` with `repository`: `owner/name` on the checkout's own host.
    pub(super) async fn list_in(
        &self,
        cwd: &str,
        head_selector: &str,
        state: ListState,
        limit: u64,
        repository: Option<&str>,
    ) -> Result<Vec<Value>, Failure> {
        if self.gitlab() {
            let limit = usize::try_from(limit).unwrap_or(usize::MAX);
            let listed = merge_requests::list(cwd, head_selector, state, limit, repository).await;
            return listed.map_err(|error| {
                self.failure("listChangeRequests", cwd, head_selector, &error.into())
            });
        }
        if !self.github() {
            return Ok(Vec::new());
        }
        let locator = self.locator(cwd).await.map(|mut locator| {
            if let Some((owner, name)) = repository.and_then(|r| r.split_once('/')) {
                (locator.owner, locator.name) = (owner.to_owned(), name.to_owned());
            }
            locator
        });
        let listed = match locator {
            Ok(locator) => {
                pulls::list_by_head(&self.settings, &locator, head_selector, state, limit).await
            }
            Err(failure) => Err(failure),
        };
        listed.map_err(|read| self.failure("listChangeRequests", cwd, head_selector, &read))
    }

    /// `getChangeRequest` on GitHub.
    pub(super) async fn read(&self, cwd: &str, reference: &str) -> Result<Value, Failure> {
        let read = pulls::read_pull_request(&self.settings, cwd, reference, self.host.as_deref());
        read.await
            .map_err(|read| self.failure("getChangeRequest", cwd, reference, &read))
    }

    /// `getDefaultBranch`, with its failures read as no answer.
    async fn default_branch(&self, cwd: &str) -> Option<String> {
        if self.gitlab() {
            return merge_requests::default_branch(cwd).await.ok()?;
        }
        if !self.github() {
            return None;
        }
        let locator = self.locator(cwd).await.ok()?;
        let path = format!(
            "repos/{}/{}",
            crate::forge::remote::encode_uri_component(&locator.owner),
            crate::forge::remote::encode_uri_component(&locator.name)
        );
        let repository =
            github::rest_get(&self.settings, &locator.host, "getRepository", &path, true)
                .await
                .ok()?;
        let branch = repository["default_branch"]
            .as_str()
            .unwrap_or_default()
            .trim_matches(|c: char| c.is_ascii_whitespace());
        (!branch.is_empty()).then(|| branch.to_owned())
    }

    /// `createChangeRequest`. GitLab opens one from a fork through `source_repository`.
    #[allow(clippy::too_many_arguments)]
    async fn create(
        &self,
        cwd: &str,
        base: &str,
        head_selector: &str,
        source_repository: Option<&str>,
        title: &str,
        body: &str,
        draft: bool,
    ) -> Result<(), Failure> {
        if self.gitlab() {
            let creation = merge_requests::Creation {
                base,
                head_selector,
                source_repository,
                title,
                body,
                draft,
            };
            return merge_requests::create(cwd, &creation)
                .await
                .map_err(|error| {
                    self.failure("createChangeRequest", cwd, head_selector, &error.into())
                });
        }
        if !self.github() {
            let wire = unsupported_provider(self.kind, "createChangeRequest", cwd, head_selector);
            return Err(Failure {
                message: format!(
                    "Source control provider {} failed in createChangeRequest: {}",
                    self.kind,
                    wire["detail"].as_str().unwrap_or_default()
                ),
                wire,
            });
        }
        let locator = self
            .locator(cwd)
            .await
            .map_err(|read| self.failure("createChangeRequest", cwd, head_selector, &read))?;
        let (base_url, _) = github::api_urls(&locator.host);
        github::send(
            &self.settings,
            github::Request {
                host: &locator.host,
                operation: "createPullRequest",
                method: reqwest::Method::POST,
                url: format!(
                    "{base_url}/repos/{}/{}/pulls",
                    crate::forge::remote::encode_uri_component(&locator.owner),
                    crate::forge::remote::encode_uri_component(&locator.name)
                ),
                // Maintainer edits are allowed explicitly, as gh does.
                body: Some({
                    let mut body = json!({
                        "base": base,
                        "head": head_selector,
                        "title": title,
                        "body": body,
                        "maintainer_can_modify": true,
                    });
                    if draft {
                        body["draft"] = json!(true);
                    }
                    body
                }),
                interactive: true,
                graphql: false,
                accept: None,
            },
        )
        .await
        .map(|_| ())
        .map_err(|error| {
            let read = pulls::from_github_error(&error, &pulls::repository_unreadable(&locator));
            self.failure("createChangeRequest", cwd, head_selector, &read)
        })
    }

    /// `headBranchProbe`: GitHub matches bare heads, so it reads a full page of them; an owner
    /// selector, when given, is the only one it reads.
    pub(super) fn probe(
        &self,
        selectors: &[String],
        all: bool,
        owner: Option<&str>,
    ) -> (Vec<String>, u64) {
        if self.github() {
            if let Some(owner) = owner {
                return (vec![owner.to_owned()], 100);
            }
            let bare = selectors
                .iter()
                .filter(|s| !s.contains(':'))
                .cloned()
                .collect();
            (bare, 100)
        } else if self.gitlab() {
            // GitLab lists by branch alone, so a page is read once per branch. The first selector
            // names a fork's owner when there is one.
            let mut branches: Vec<&str> = Vec::new();
            let first = selectors.iter().filter(|selector| {
                let branch = selector
                    .split_once(':')
                    .map_or(selector.as_str(), |(_, b)| b)
                    .trim();
                let is_new = !branches.contains(&branch);
                if is_new {
                    branches.push(branch);
                }
                is_new
            });
            (first.cloned().collect(), 100)
        } else {
            (selectors.to_vec(), if all { 20 } else { 1 })
        }
    }

    /// `recordBranchBase`: `gh pr create` in the checkout takes its base from this key.
    async fn record_branch_base(&self, cwd: &str, branch: &str, base: &str) {
        if !self.github() {
            return;
        }
        if let Err(error) =
            push::write_config(cwd, &format!("branch.{branch}.gh-merge-base"), base).await
        {
            eprintln!(
                "Could not record the branch base for gh: {}",
                error.message()
            );
        }
    }
}

/// `shareBranchBase`: hands the base T3 recorded for a pushed branch to the host's own tools.
pub async fn share_branch_base(state: &SharedState, cwd: &str, branch: &str) {
    let Some(base) = driver::read_branch_base(cwd, branch).await else {
        return;
    };
    Forge::detect(state, cwd)
        .await
        .record_branch_base(cwd, branch, &base)
        .await;
}

/// `BranchHeadContext`.
#[derive(Clone)]
pub(super) struct HeadContext {
    pub(super) local_branch: String,
    pub(super) head_branch: String,
    pub(super) head_selectors: Vec<String>,
    preferred_head_selector: String,
    pub(super) remote_name: Option<String>,
    pub(super) head_remote_url_key: Option<String>,
    pub(super) head_repository: Option<String>,
    pub(super) head_owner: Option<String>,
    pub(super) is_cross_repository: bool,
}

/// `resolveRemoteRepositoryContext`.
struct RemoteRepository {
    url: Option<String>,
    name_with_owner: Option<String>,
    owner_login: Option<String>,
}

async fn read_remote_url(cwd: &str, remote: &str) -> Option<String> {
    let result = driver::exec(
        "GitManager.readRemoteUrl",
        cwd,
        &["config", "--get-all", &format!("remote.{remote}.url")],
        Opts::lenient(),
    )
    .await
    .ok()?;
    let first = js_trim(result.stdout.split('\n').next().unwrap_or_default());
    (!first.is_empty()).then(|| first.to_owned())
}

/// `parseRepositoryOwnerLogin`: a nested path's owner is its top-level group.
fn owner_login_of(name_with_owner: Option<&str>) -> Option<String> {
    let trimmed = js_trim(name_with_owner?);
    let owner = js_trim(trimmed.split('/').next().unwrap_or_default());
    (!owner.is_empty()).then(|| owner.to_owned())
}

async fn remote_repository(cwd: &str, remote: Option<&str>) -> RemoteRepository {
    let url = match remote {
        Some(remote) => read_remote_url(cwd, remote).await,
        None => None,
    };
    let name_with_owner = url.as_deref().and_then(repository_path_from_remote);
    RemoteRepository {
        owner_login: owner_login_of(name_with_owner.as_deref()),
        url,
        name_with_owner,
    }
}

/// `targetsRemote`: whether the remote's host creates change requests in that remote's
/// repository.
async fn targets_remote(cwd: &str, remote: &RemoteRepository) -> bool {
    let Some(url) = &remote.url else {
        return true;
    };
    let Some(provider) = kinds::recognize_remote(url) else {
        return true;
    };
    if provider.kind == "gitlab" {
        let repository = remote.name_with_owner.as_deref();
        return merge_requests::creates_change_requests_in(cwd, repository).await;
    }
    if provider.kind != "github" {
        return true;
    }
    let host = reqwest::Url::parse(&provider.base_url)
        .ok()
        .and_then(|url| {
            url.host_str()
                .map(|h| url.port().map_or(h.to_owned(), |p| format!("{h}:{p}")))
        });
    repository::creates_change_requests_in(cwd, host.as_deref(), remote.name_with_owner.as_deref())
        .await
}

fn append_unique(values: &mut Vec<String>, next: Option<&str>) {
    let trimmed = next.map(js_trim).unwrap_or_default();
    if !trimmed.is_empty() && !values.iter().any(|v| v == trimmed) {
        values.push(trimmed.to_owned());
    }
}

/// `resolveBranchHeadContext`: which head a branch's change request has, and the selectors that
/// find it.
pub(super) async fn branch_head_context(
    cwd: &str,
    branch: &str,
    upstream_ref: Option<&str>,
    remote_name: Option<&str>,
) -> HeadContext {
    let branch_remote = match remote_name {
        Some(name) => Some(name.to_owned()),
        None => driver::read_config_value(cwd, &format!("branch.{branch}.remote")).await,
    };
    // A branch remote of "." tracks another local branch, which no change request has as head.
    let remote_name = branch_remote.clone().filter(|r| r != ".");
    let from_upstream = match upstream_ref {
        Some(upstream) if branch_remote.as_deref() != Some(".") => {
            let remotes: Vec<String> = remote_name.iter().cloned().collect();
            push::extract_branch_name_from_remote_ref(upstream, &remotes)
        }
        _ => String::new(),
    };
    let head_branch = if from_upstream.is_empty() {
        branch.to_owned()
    } else {
        from_upstream.clone()
    };
    let probe_local = from_upstream.is_empty() || head_branch == branch;
    let (remote, origin) = if remote_name.as_deref() == Some("origin") {
        let origin = remote_repository(cwd, Some("origin")).await;
        let copy = RemoteRepository {
            url: origin.url.clone(),
            name_with_owner: origin.name_with_owner.clone(),
            owner_login: origin.owner_login.clone(),
        };
        (copy, origin)
    } else {
        tokio::join!(
            remote_repository(cwd, remote_name.as_deref()),
            remote_repository(cwd, Some("origin"))
        )
    };
    let is_only_remote = match remote_name.as_deref() {
        Some(name) if name != "origin" && origin.url.is_none() => {
            driver::list_remote_names(cwd, &[]).await.len() == 1
                && targets_remote(cwd, &remote).await
        }
        _ => false,
    };
    let is_foreign_remote =
        remote_name.as_deref().is_some_and(|n| n != "origin") && !is_only_remote;
    let names_differ = match (&remote.name_with_owner, &origin.name_with_owner) {
        (Some(head), Some(origin)) => head.to_lowercase() != origin.to_lowercase(),
        _ => is_foreign_remote && remote.name_with_owner.is_some(),
    };
    let is_cross_repository = names_differ
        || (remote_name.is_some()
            && !is_only_remote
            && remote.name_with_owner.is_some()
            && !targets_remote(cwd, &remote).await);
    let owner_selector = remote
        .owner_login
        .as_ref()
        .filter(|_| !head_branch.is_empty())
        .map(|owner| format!("{owner}:{head_branch}"));
    let alias_selector = remote_name
        .as_ref()
        .filter(|_| !head_branch.is_empty())
        .map(|name| format!("{name}:{head_branch}"));
    let alias_if_distinct = alias_selector.filter(|alias| Some(alias) != owner_selector.as_ref());
    let probe_remote_owned = is_cross_repository || is_foreign_remote;
    let mut selectors = Vec::new();
    if is_cross_repository && probe_remote_owned {
        append_unique(&mut selectors, owner_selector.as_deref());
        append_unique(&mut selectors, alias_if_distinct.as_deref());
    }
    if probe_local {
        append_unique(&mut selectors, Some(branch));
    }
    append_unique(
        &mut selectors,
        (head_branch != branch).then_some(head_branch.as_str()),
    );
    if !is_cross_repository && probe_remote_owned {
        append_unique(&mut selectors, owner_selector.as_deref());
        append_unique(&mut selectors, alias_if_distinct.as_deref());
    }
    let url_key = |repository: &RemoteRepository| {
        repository
            .url
            .as_deref()
            .map(crate::forge::identity::repository_key_from_remote)
    };
    HeadContext {
        preferred_head_selector: match (&owner_selector, is_cross_repository) {
            (Some(owner), true) => owner.clone(),
            _ => head_branch.clone(),
        },
        local_branch: branch.to_owned(),
        head_remote_url_key: url_key(&remote).or_else(|| {
            if remote_name.is_none() {
                url_key(&origin)
            } else {
                None
            }
        }),
        remote_name,
        head_branch,
        head_selectors: selectors,
        head_repository: remote.name_with_owner,
        head_owner: remote.owner_login,
        is_cross_repository,
    }
}

fn normalized(value: Option<&str>) -> Option<String> {
    value
        .map(js_trim)
        .filter(|v| !v.is_empty())
        .map(str::to_lowercase)
}

/// `matchesBranchHeadContext`: whether a listed change request has this head.
pub(super) fn matches_head(pr: &Value, head: &HeadContext) -> bool {
    if pr["headRefName"].as_str() != Some(head.head_branch.as_str()) {
        return false;
    }
    let expected_repository = normalized(head.head_repository.as_deref());
    let expected_owner = normalized(head.head_owner.as_deref())
        .or_else(|| owner_login_of(expected_repository.as_deref()));
    let pr_repository = normalized(pr["headRepositoryNameWithOwner"].as_str());
    let pr_owner = normalized(pr["headRepositoryOwnerLogin"].as_str())
        .or_else(|| owner_login_of(pr_repository.as_deref()));
    let pr_cross = pr["isCrossRepository"].as_bool();
    let same_repository = !head.is_cross_repository && pr_cross == Some(false);
    if expected_repository.is_some()
        && pr_repository.is_some()
        && !same_repository
        && expected_repository != pr_repository
    {
        return false;
    }
    if let (Some(expected), Some(actual)) = (&expected_owner, &pr_owner)
        && expected != actual
    {
        return false;
    }
    let expected_any = expected_repository.is_some() || expected_owner.is_some();
    let actual_any = pr_repository.is_some() || pr_owner.is_some();
    if head.is_cross_repository {
        return pr_cross != Some(false) && !(expected_any && !actual_any);
    }
    !(pr_cross == Some(true) && (!expected_any || !actual_any))
}

/// `findOpenPr`: the open change request with this head, into `base` when one is named.
pub(super) async fn find_open_pr(
    forge: &Forge,
    cwd: &str,
    head: &HeadContext,
    owner_selector: Option<&str>,
    base: Option<&str>,
) -> Result<Option<Value>, Failure> {
    let (selectors, limit) = forge.probe(&head.head_selectors, false, owner_selector);
    for selector in selectors {
        // Filtering by base happens after the host's limit, so one result can hide the match.
        let limit = if base.is_some() { limit.max(20) } else { limit };
        let listed = forge.list_open(cwd, &selector, limit).await?;
        if let Some(found) = listed.into_iter().find(|pr| {
            matches_head(pr, head) && base.is_none_or(|b| pr["baseRefName"].as_str() == Some(b))
        }) {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// `resolveBranchBase(...).branchName`: the branch a ref names, local or remote-tracking.
async fn resolve_branch_name(cwd: &str, ref_name: &str) -> Option<String> {
    let result = driver::exec(
        "GitVcsDriver.resolveBranchName.resolveRef",
        cwd,
        &[
            "rev-parse",
            "--symbolic-full-name",
            "--verify",
            "--end-of-options",
            ref_name,
        ],
        Opts::lenient(),
    )
    .await
    .ok()?;
    if result.exit_code != 0 {
        if driver::is_non_repository_stderr(&result.stderr)
            || ref_name == "HEAD"
            || ref_name == "@"
            || ref_name.starts_with("refs/")
        {
            return None;
        }
        let remote = driver::find_primary_remote_name(cwd).await?;
        return driver::remote_branch_exists(cwd, &remote, ref_name)
            .await
            .then(|| ref_name.to_owned());
    }
    let full = trim_ascii(&result.stdout);
    if let Some(branch) = full.strip_prefix("refs/heads/") {
        return Some(branch.to_owned());
    }
    let remote_ref = full.strip_prefix("refs/remotes/")?;
    let remotes = push::remote_names(cwd).await;
    push::parse_remote_ref(remote_ref, &remotes).map(|(_, branch)| branch)
}

/// `resolvePrBase`: `(baseBranch, baseRef)`.
async fn resolve_pr_base(
    forge: &Forge,
    cwd: &str,
    branch: &str,
    upstream_ref: Option<&str>,
    head: &HeadContext,
    remote_name: Option<&str>,
) -> (String, String) {
    let configured_ref =
        driver::read_config_value(cwd, &format!("branch.{branch}.t3-merge-base-ref")).await;
    if let Some(configured) =
        configured_ref.filter(|r| r.starts_with("refs/heads/") || r.starts_with("refs/remotes/"))
        && let Some(name) = resolve_branch_name(cwd, &configured).await
    {
        return (name, configured);
    }
    if let Some(configured) = driver::read_branch_base(cwd, branch).await {
        let is_ref = configured.starts_with("refs/");
        let local_ref = if is_ref {
            configured.clone()
        } else {
            format!("refs/heads/{configured}")
        };
        if let Some(local) = resolve_branch_name(cwd, &local_ref).await {
            let shadows_remote = configured.contains('/')
                && !is_ref
                && resolve_branch_name(cwd, &format!("refs/remotes/{configured}"))
                    .await
                    .is_some();
            let base_ref = if is_ref || shadows_remote {
                local_ref
            } else {
                local.clone()
            };
            return (local, base_ref);
        }
        if configured.contains('/') && !is_ref {
            let remote_ref = format!("refs/remotes/{configured}");
            if let Some(remote) = resolve_branch_name(cwd, &remote_ref).await {
                return (remote, remote_ref);
            }
        }
        if let Some(name) = resolve_branch_name(cwd, &configured).await {
            return (name.clone(), name);
        }
    }
    if let Some(upstream) = upstream_ref
        && !head.is_cross_repository
    {
        let remotes: Vec<String> = remote_name.into_iter().map(str::to_owned).collect();
        let upstream_branch = push::extract_branch_name_from_remote_ref(upstream, &remotes);
        if !upstream_branch.is_empty() && upstream_branch != branch {
            return (upstream_branch.clone(), upstream_branch);
        }
    }
    if let Some(default) = forge.default_branch(cwd).await {
        return (default.clone(), default);
    }
    if let Some(remote) = driver::find_primary_remote_name(cwd).await
        && let Some(default) = driver::resolve_default_branch_name(cwd, &remote, &[]).await
    {
        return (default.clone(), default);
    }
    ("main".into(), "main".into())
}

/// `ensurePrHeadIsNotBase`: refuses to open a change request from the base branch itself,
/// before anything is committed or pushed to it.
pub async fn ensure_head_is_not_base(
    state: &SharedState,
    cwd: &str,
    initial: &Details,
    branch: &str,
) -> Result<(), Failure> {
    let Some((remote, target_branch, _)) =
        push::resolve_push_target(cwd, branch, initial.has_upstream).await
    else {
        return Ok(());
    };
    let forge = Forge::detect(state, cwd).await;
    let upstream = format!("{remote}/{target_branch}");
    let head = branch_head_context(cwd, branch, Some(&upstream), Some(&remote)).await;
    if head.is_cross_repository {
        return Ok(());
    }
    let (base, _) = resolve_pr_base(
        &forge,
        cwd,
        branch,
        initial.upstream_ref.as_deref(),
        &head,
        Some(&remote),
    )
    .await;
    if base != target_branch
        || find_open_pr(&forge, cwd, &head, None, None)
            .await?
            .is_some()
    {
        return Ok(());
    }
    Err(manager(
        "runStackedAction",
        cwd,
        Some("head-is-base"),
        &format!(
            "{base} is the base branch. Check out a feature branch to create {}.",
            terms_for(forge.kind).with_article
        ),
    ))
}

/// `verifyPublishedPrHead`: with no upstream, the remote branch must hold exactly HEAD.
async fn verify_published_head(
    cwd: &str,
    branch: &str,
    target: Option<(String, String)>,
) -> Result<(String, String), Failure> {
    if let Some((remote, target_branch)) = target {
        let remote_ref = format!("refs/heads/{target_branch}");
        let head = driver::stdout(
            "GitVcsDriver.resolveCommit",
            cwd,
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("refs/heads/{branch}^{{commit}}"),
            ],
            false,
        )
        .await?;
        let head = trim_ascii(&head).to_owned();
        let result = driver::exec(
            "GitManager.verifyPublishedPrHead",
            cwd,
            &[
                "ls-remote",
                "--refs",
                "--exit-code",
                "--",
                &remote,
                &remote_ref,
            ],
            Opts {
                timeout_ms: Some(20_000),
                ..Opts::lenient()
            },
        )
        .await?;
        if result.stdout_truncated || (result.exit_code != 0 && result.exit_code != 2) {
            return Err(manager(
                "runPrStep",
                cwd,
                None,
                "Could not verify the remote branch for the pull request.",
            ));
        }
        // Git can also return refs with the same suffix. Only the exact branch is the PR head.
        let published = result.stdout.split('\n').find_map(|line| {
            let mut parts = line.split('\t');
            let sha = parts.next()?;
            (parts.next() == Some(remote_ref.as_str())).then_some(sha)
        });
        if published == Some(head.as_str()) {
            return Ok((remote.clone(), format!("{remote}/{target_branch}")));
        }
        if published.is_some() {
            return Err(manager(
                "runPrStep",
                cwd,
                Some("unpushed-commits"),
                "The remote branch points to a different commit. Push before opening the pull request.",
            ));
        }
    }
    Err(manager(
        "runPrStep",
        cwd,
        Some("not-pushed"),
        "Current branch has not been pushed. Push before creating a PR.",
    ))
}

/// `resolveBaseRangeRef`: the remote-tracking commit of the base when there is one.
async fn resolve_base_range_ref(cwd: &str, base: &str) -> String {
    if base.starts_with("refs/") {
        return base.to_owned();
    }
    let Some(remote) = driver::find_primary_remote_name(cwd).await else {
        return base.to_owned();
    };
    let remotes = push::remote_names(cwd).await;
    let remote_ref = push::parse_remote_ref(base, &remotes)
        .map_or_else(|| format!("{remote}/{base}"), |(r, b)| format!("{r}/{b}"));
    match driver::stdout(
        "GitVcsDriver.resolveRemoteTrackingCommit",
        cwd,
        &[
            "rev-parse",
            "--verify",
            &format!("refs/remotes/{remote_ref}^{{commit}}"),
        ],
        false,
    )
    .await
    {
        Ok(sha) => trim_ascii(&sha).to_owned(),
        Err(_) => base.to_owned(),
    }
}

async fn capped(operation: &str, cwd: &str, args: &[&str], max: usize) -> Result<String, Failure> {
    let output = driver::exec(
        operation,
        cwd,
        args,
        Opts {
            max_output_bytes: Some(max),
            append_truncation_marker: true,
            ..Opts::default()
        },
    )
    .await?;
    Ok(output.stdout)
}

/// `readRangeContext`: the commits, diff stat and patch from `base` to HEAD.
async fn read_range_context(cwd: &str, base: &str) -> Result<(String, String, String), Failure> {
    let commits = format!("{base}..HEAD");
    let diff = format!("{base}...HEAD");
    let log_args = [
        "log",
        "--oneline",
        "--no-color",
        "--no-decorate",
        "--no-show-signature",
        "--end-of-options",
        commits.as_str(),
    ];
    let stat_args = [
        "-c",
        "diff.relative=false",
        "diff",
        "--stat",
        "--no-color",
        "--end-of-options",
        diff.as_str(),
    ];
    let patch_args = [
        "-c",
        "diff.relative=false",
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--patch",
        "--minimal",
        "--end-of-options",
        diff.as_str(),
    ];
    let (summary, stat, patch) = tokio::join!(
        capped(
            "GitVcsDriver.readRangeContext.log",
            cwd,
            &log_args,
            RANGE_COMMIT_SUMMARY_MAX_OUTPUT_BYTES,
        ),
        capped(
            "GitVcsDriver.readRangeContext.diffStat",
            cwd,
            &stat_args,
            RANGE_DIFF_SUMMARY_MAX_OUTPUT_BYTES,
        ),
        capped(
            "GitVcsDriver.readRangeContext.diffPatch",
            cwd,
            &patch_args,
            RANGE_DIFF_PATCH_MAX_OUTPUT_BYTES,
        ),
    );
    Ok((
        summary?,
        stat?,
        super::binary_format::collapse_binary_format_patches(&patch?),
    ))
}

const TEMPLATE_PATHS: [&str; 12] = [
    ".github/pull_request_template.md",
    ".github/PULL_REQUEST_TEMPLATE.md",
    ".github/pull_request_template.txt",
    ".github/PULL_REQUEST_TEMPLATE.txt",
    "pull_request_template.md",
    "PULL_REQUEST_TEMPLATE.md",
    "pull_request_template.txt",
    "PULL_REQUEST_TEMPLATE.txt",
    "docs/pull_request_template.md",
    "docs/PULL_REQUEST_TEMPLATE.md",
    "docs/pull_request_template.txt",
    "docs/PULL_REQUEST_TEMPLATE.txt",
];

const TEMPLATE_DIRECTORIES: [&str; 6] = [
    ".github/PULL_REQUEST_TEMPLATE",
    ".github/pull_request_template",
    "PULL_REQUEST_TEMPLATE",
    "pull_request_template",
    "docs/PULL_REQUEST_TEMPLATE",
    "docs/pull_request_template",
];

/// `parseTemplateTreeEntries`: `(objectId, path)` of each regular blob.
fn template_entries(output: &str) -> Vec<(String, String)> {
    output
        .split('\0')
        .filter_map(|record| {
            let (meta, path) = record.split_once('\t')?;
            let mut parts = meta.split(' ');
            let (mode, kind, id) = (parts.next()?, parts.next()?, parts.next()?);
            let valid_id = (40..=64).contains(&id.len())
                && id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            (kind == "blob" && (mode == "100644" || mode == "100755") && valid_id)
                .then(|| (id.to_owned(), path.to_owned()))
        })
        .collect()
}

async fn read_template_blob(cwd: &str, id: &str) -> Result<Option<String>, ()> {
    let output = driver::exec(
        "gitHubChangeRequestTemplate.readTemplateBlob",
        cwd,
        &["cat-file", "blob", id],
        Opts {
            max_output_bytes: Some(TEMPLATE_MAX_BYTES),
            append_truncation_marker: true,
            ..Opts::default()
        },
    )
    .await
    .map_err(|_| ())?;
    let template = js_trim(&output.stdout);
    if template.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        if output.stdout_truncated && !template.ends_with("[truncated]") {
            format!("{template}\n\n[truncated]")
        } else {
            template.to_owned()
        },
    ))
}

/// `GitHubChangeRequestTemplate.detect`: the repository's pull request template at `treeish`.
/// `gitLabChangeRequestTemplate.detect`: the project's default template, as it was committed.
async fn detect_gitlab_template(cwd: &str, treeish: &str) -> Option<String> {
    const DIRECTORY: &str = ".gitlab/merge_request_templates/";
    let listing = driver::exec(
        "gitLabChangeRequestTemplate.listTemplates",
        cwd,
        &["ls-tree", "-z", "--full-tree", treeish, "--", DIRECTORY],
        Opts {
            max_output_bytes: Some(TREE_LIST_MAX_BYTES),
            append_truncation_marker: true,
            ..Opts::default()
        },
    )
    .await
    .ok()?;
    if listing.stdout_truncated {
        return None;
    }
    let default = format!("{DIRECTORY}default.md");
    let entries = template_entries(&listing.stdout);
    let (id, _) = entries
        .iter()
        .find(|(_, path)| path.to_lowercase() == default)?;
    read_template_blob(cwd, id).await.ok()?
}

async fn detect_template(cwd: &str, treeish: &str) -> Option<String> {
    let mut grep_args: Vec<String> = [
        "grep",
        "-G",
        "--no-color",
        "-l",
        "-z",
        "--full-name",
        "--no-recurse-submodules",
        "-e",
        "^",
        treeish,
        "--",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    grep_args.extend(
        TEMPLATE_PATHS
            .iter()
            .map(|p| format!(":(top,icase,literal){p}")),
    );
    let grep_refs: Vec<&str> = grep_args.iter().map(String::as_str).collect();
    let found: Vec<String> = match driver::exec(
        "gitHubChangeRequestTemplate.findTemplatePaths",
        cwd,
        &grep_refs,
        Opts {
            max_output_bytes: Some(TREE_LIST_MAX_BYTES),
            ..Opts::default()
        },
    )
    .await
    {
        Ok(output) if !output.stdout_truncated => {
            let prefix = format!("{treeish}:");
            output
                .stdout
                .split('\0')
                .filter_map(|p| p.strip_prefix(&prefix))
                .map(str::to_owned)
                .collect()
        }
        _ => Vec::new(),
    };
    let mut paths: Vec<String> = Vec::new();
    for path in TEMPLATE_PATHS.iter().map(|p| (*p).to_owned()).chain(found) {
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    let mut args: Vec<&str> = vec!["ls-tree", "-r", "-z", "--full-tree", treeish, "--"];
    args.extend(paths.iter().map(String::as_str));
    args.extend(TEMPLATE_DIRECTORIES);
    let listing = driver::exec(
        "gitHubChangeRequestTemplate.listTemplates",
        cwd,
        &args,
        Opts {
            max_output_bytes: Some(TREE_LIST_MAX_BYTES),
            append_truncation_marker: true,
            ..Opts::default()
        },
    )
    .await
    .ok()?;
    if listing.stdout_truncated {
        return None;
    }
    let entries = template_entries(&listing.stdout);
    let mut candidates: Vec<&(String, String)> = Vec::new();
    for location in [".github/", "", "docs/"] {
        let located: Vec<&str> = TEMPLATE_PATHS
            .iter()
            .copied()
            .filter(|p| &p[..p.rfind('/').map_or(0, |i| i + 1)] == location)
            .collect();
        for path in &located {
            candidates.extend(entries.iter().filter(|(_, p)| p == path));
        }
        candidates.extend(entries.iter().filter(|(_, p)| {
            !located.contains(&p.as_str())
                && located.iter().any(|l| l.to_lowercase() == p.to_lowercase())
        }));
    }
    for (id, _) in candidates {
        if let Some(template) = read_template_blob(cwd, id).await.ok()? {
            return Some(template);
        }
    }
    for directory in TEMPLATE_DIRECTORIES {
        let prefix = format!("{directory}/");
        let mut templates = Vec::new();
        for (id, path) in &entries {
            let Some(relative) = path.strip_prefix(&prefix) else {
                continue;
            };
            let lower = relative.to_lowercase();
            if relative.contains('/') || !(lower.ends_with(".md") || lower.ends_with(".txt")) {
                continue;
            }
            if let Some(template) = read_template_blob(cwd, id).await.ok()? {
                templates.push(template);
                if templates.len() > 1 {
                    return None;
                }
            }
        }
        if let Some(template) = templates.pop() {
            return Some(template);
        }
    }
    None
}

/// `runPrStep` (`openPrFromBranch` with generated content).
pub async fn run(
    state: &SharedState,
    settings: &WriterSettings,
    progress: &Progress,
    cwd: &str,
    fallback_branch: Option<&str>,
    push_remote: Option<(String, String)>,
    expected_branch: Option<&str>,
) -> Result<Value, Failure> {
    open_from_branch(
        state,
        settings,
        progress,
        cwd,
        fallback_branch,
        push_remote,
        expected_branch,
        &Opening::default(),
    )
    .await
}

/// What `openPrFromBranch` is given instead of generating: `createPullRequest`'s base, draft and
/// the agent's title and body.
#[derive(Default)]
pub struct Opening {
    pub base_branch: Option<String>,
    pub draft: bool,
    pub content: Option<(String, String)>,
}

/// `openPrFromBranch`.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub async fn open_from_branch(
    state: &SharedState,
    settings: &WriterSettings,
    progress: &Progress,
    cwd: &str,
    fallback_branch: Option<&str>,
    push_remote: Option<(String, String)>,
    expected_branch: Option<&str>,
    opening: &Opening,
) -> Result<Value, Failure> {
    let forge = Forge::detect(state, cwd).await;
    let terms = terms_for(forge.kind);
    let details = super::stacked::status_details(cwd, true).await?;
    if let Some(expected) = expected_branch
        && details.branch.as_deref() != Some(expected)
    {
        return Err(manager(
            "createPullRequest",
            cwd,
            Some("head-moved"),
            &format!(
                "{expected} is no longer checked out at {cwd}. No pull request was opened. Try again."
            ),
        ));
    }
    let Some(branch) = details
        .branch
        .clone()
        .or(fallback_branch.map(str::to_owned))
    else {
        return Err(manager(
            "runPrStep",
            cwd,
            Some("detached-head"),
            "Cannot create a pull request from detached HEAD.",
        ));
    };
    // A restricted fetch refspec can leave a published branch without a local upstream; then
    // Git's ahead count is against the base, so the actual head is verified instead.
    let head_ref = if details.has_upstream {
        push_remote.clone()
    } else {
        let target = match &push_remote {
            Some((remote, upstream)) => Some((
                remote.clone(),
                push::extract_branch_name_from_remote_ref(upstream, std::slice::from_ref(remote)),
            )),
            None => push::resolve_push_target(cwd, &branch, false)
                .await
                .map(|(remote, branch, _)| (remote, branch)),
        };
        Some(verify_published_head(cwd, &branch, target).await?)
    };
    // A separate push remote receives the commits while the branch keeps tracking its upstream.
    let head = match &head_ref {
        Some((remote, upstream)) => {
            branch_head_context(cwd, &branch, Some(upstream), Some(remote)).await
        }
        None => branch_head_context(cwd, &branch, details.upstream_ref.as_deref(), None).await,
    };
    if let Some(existing) = find_open_pr(&forge, cwd, &head, None, None).await? {
        return Ok(json!({
            "status": "opened_existing",
            "url": existing["url"],
            "number": existing["number"],
            "baseBranch": existing["baseRefName"],
            "headBranch": existing["headRefName"],
            "title": existing["title"],
        }));
    }
    // A change request opened from the remote branch would leave out commits not pushed yet.
    if details.has_upstream && push_remote.is_none() && details.ahead > 0 {
        let count = details.ahead;
        return Err(manager(
            "runPrStep",
            cwd,
            Some("unpushed-commits"),
            &format!(
                "The branch has {count} unpushed commit{}. Push before opening the PR.",
                if count == 1 { "" } else { "s" }
            ),
        ));
    }
    let remote_name = match &head_ref {
        Some((remote, _)) => Some(remote.clone()),
        None => driver::read_config_value(cwd, &format!("branch.{branch}.remote"))
            .await
            .filter(|r| r != "."),
    };
    let (base_branch, base_ref) = match &opening.base_branch {
        Some(base) => (base.clone(), base.clone()),
        None => {
            resolve_pr_base(
                &forge,
                cwd,
                &branch,
                details.upstream_ref.as_deref(),
                &head,
                remote_name.as_deref(),
            )
            .await
        }
    };
    let (title, body) = match &opening.content {
        Some(content) => content.clone(),
        None => {
            generated_content(
                state,
                settings,
                progress,
                cwd,
                &forge,
                &terms,
                &base_branch,
                &base_ref,
                &head.head_branch,
            )
            .await?
        }
    };
    progress
        .emit(
            "phase_started",
            json!({"phase": "pr", "label": format!("Creating {}...", terms.singular)}),
        )
        .await;
    forge
        .create(
            cwd,
            &base_branch,
            &head.preferred_head_selector,
            head.head_repository
                .as_deref()
                .filter(|_| head.is_cross_repository),
            &title,
            &body,
            opening.draft,
        )
        .await?;
    // The change request exists now, so a failed lookup only loses its metadata.
    let created = match find_open_pr(&forge, cwd, &head, None, Some(&base_branch)).await {
        Ok(created) => created,
        Err(error) => {
            eprintln!(
                "GitManager.runPrStep lookup after create failed: {}",
                error.message
            );
            None
        }
    };
    Ok(match created {
        Some(created) => json!({
            "status": "created",
            "url": created["url"],
            "number": created["number"],
            "baseBranch": created["baseRefName"],
            "headBranch": created["headRefName"],
            "title": created["title"],
        }),
        None => json!({
            "status": "created",
            "baseBranch": base_branch,
            "headBranch": head.head_branch,
            "title": title,
        }),
    })
}

#[allow(clippy::too_many_arguments)]
async fn generated_content(
    state: &SharedState,
    settings: &WriterSettings,
    progress: &Progress,
    cwd: &str,
    forge: &Forge,
    terms: &Terms,
    base_branch: &str,
    base_ref: &str,
    head_branch: &str,
) -> Result<(String, String), Failure> {
    progress
        .emit(
            "phase_started",
            json!({"phase": "pr", "label": format!("Generating {} content...", terms.short_label)}),
        )
        .await;
    let range_ref = resolve_base_range_ref(cwd, base_ref).await;
    let (commit_summary, diff_summary, diff_patch) = read_range_context(cwd, &range_ref).await?;
    let template = if settings.follow_templates && forge.github() {
        detect_template(cwd, &range_ref).await
    } else if settings.follow_templates && forge.gitlab() {
        detect_gitlab_template(cwd, &range_ref).await
    } else {
        None
    };
    let (thread_context, produced_by) = match &settings.thread_id {
        Some(thread_id) => read_thread_context(state, thread_id).await,
        None => (None, Vec::new()),
    };
    writer::generate_pr_content(
        state,
        settings,
        cwd,
        &PrContentInput {
            base_branch,
            head_branch,
            commit_summary: &writer::limit_context(&commit_summary, 20_000),
            diff_summary: &writer::limit_context(&diff_summary, 20_000),
            diff_patch: &writer::limit_context(&diff_patch, 60_000),
            template: template.as_deref(),
            thread_context: thread_context.as_deref(),
            produced_by: &produced_by,
        },
    )
    .await
    .map_err(|(wire, message)| Failure { wire, message })
}

/// `readThreadContext`: a digest of the thread that made the change, and every model (with its
/// harness) behind a turn still visible in it.
async fn read_thread_context(
    state: &SharedState,
    thread_id: &str,
) -> (Option<String>, Vec<(String, Option<String>)>) {
    let id = thread_id.to_owned();
    let read = state.orchestrator.engine.read(move |connection| {
        let projection = match thread::read_thread_projection(connection, &id) {
            Ok(projection) => projection,
            Err(thread::ThreadReadError::Sqlite(error)) => return Err(error),
            Err(_) => return Ok(None),
        };
        let rows = |key: &str| projection[key].as_array().cloned().unwrap_or_default();
        let mut runs = rows("runs");
        let mut ancestors: Vec<String> = Vec::new();
        for row in rows("visibleTurnItems") {
            let source = row["item"]["threadId"].as_str().unwrap_or_default();
            if source != id && !ancestors.iter().any(|known| known == source) {
                ancestors.push(source.to_owned());
            }
        }
        for ancestor in ancestors {
            let mut statement = connection.prepare_cached(
                "SELECT payload_json FROM orchestration_v2_projection_runs
                 WHERE thread_id = ?1 ORDER BY ordinal",
            )?;
            let payloads = statement.query_map([ancestor], |row| row.get::<_, String>(0))?;
            for payload in payloads {
                runs.extend(serde_json::from_str::<Value>(&payload?));
            }
        }
        Ok(Some((projection, runs)))
    });
    let (projection, runs) = match read.await {
        Ok(Some(found)) => found,
        Ok(None) => return (None, Vec::new()),
        Err(error) => {
            eprintln!("GitManager.readThreadContext failed for {thread_id}: {error}");
            return (None, Vec::new());
        }
    };
    let visible = projection["visibleTurnItems"].as_array();
    let items: Vec<&Value> = visible
        .into_iter()
        .flatten()
        .map(|row| &row["item"])
        .collect();
    let messages: Vec<Value> = items
        .iter()
        .filter_map(|item| handoff::historical_message(&handoff::limit_command_output(item)))
        .collect();
    let selected = handoff::select_history(
        &messages,
        "Digest of the thread that made this change, oldest first.",
        0,
        &[],
        PR_THREAD_CONTEXT_BYTES,
    );
    let mut selections: Vec<&Value> = runs
        .iter()
        .filter(|run| {
            !run["startedAt"].is_null() && items.iter().any(|item| item["runId"] == run["id"])
        })
        .map(|run| &run["modelSelection"])
        .collect();
    if selections.is_empty() {
        selections.push(&projection["thread"]["modelSelection"]);
    }
    let settings = crate::server_config::read_settings(&state.config.settings_path());
    let mut produced_by: Vec<(String, Option<String>)> = Vec::new();
    for selection in selections {
        let instance = selection["instanceId"].as_str().unwrap_or_default();
        // The instance's own name is a user label (often an account), not the harness.
        let driver = settings
            .get("providerInstances")
            .and_then(|instances| instances.get(instance)?.get("driver")?.as_str())
            .unwrap_or(instance);
        let maker = (
            selection["model"].as_str().unwrap_or_default().to_owned(),
            crate::server_config::driver_name(driver).map(str::to_owned),
        );
        if !produced_by.contains(&maker) {
            produced_by.push(maker);
        }
    }
    let history = (!selected.messages.is_empty())
        .then(|| handoff::render_history(&selected.messages, &selected.context));
    (history, produced_by)
}

/// `createPrNeedsPush`: a create without commits pushes first when the remote lacks HEAD.
pub async fn create_needs_push(cwd: &str, details: &Details) -> bool {
    let Some(branch) = &details.branch else {
        return false;
    };
    if !details.has_upstream || details.ahead > 0 {
        return true;
    }
    // A current upstream says nothing about a separate push remote, which may lack HEAD.
    push::resolve_push_target(cwd, branch, true)
        .await
        .is_some_and(|(_, _, via_push_remote)| via_push_remote)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(cross: bool) -> HeadContext {
        HeadContext {
            local_branch: "work".into(),
            head_branch: "work".into(),
            remote_name: Some("origin".into()),
            head_remote_url_key: None,
            head_selectors: vec!["work".into()],
            preferred_head_selector: "work".into(),
            head_repository: Some("Octo/Repo".into()),
            head_owner: Some("octo".into()),
            is_cross_repository: cross,
        }
    }

    #[test]
    fn heads_match_like_t3() {
        let same = json!({"headRefName": "work", "isCrossRepository": false,
            "headRepositoryNameWithOwner": "octo/renamed", "headRepositoryOwnerLogin": "octo"});
        assert!(matches_head(&same, &head(false)));
        let fork = json!({"headRefName": "work", "isCrossRepository": true,
            "headRepositoryNameWithOwner": "other/repo", "headRepositoryOwnerLogin": "other"});
        assert!(!matches_head(&fork, &head(false)));
        assert!(!matches_head(&same, &head(true)));
        assert!(!matches_head(&json!({"headRefName": "else"}), &head(false)));
    }

    #[test]
    fn template_entries_keep_regular_blobs() {
        let id = "a".repeat(40);
        let listing = format!(
            "100644 blob {id}\t.github/pull_request_template.md\0120000 blob {id}\tlink.md\0040000 tree {id}\tdocs\0"
        );
        assert_eq!(
            template_entries(&listing),
            vec![(id, ".github/pull_request_template.md".to_owned())]
        );
    }
}
