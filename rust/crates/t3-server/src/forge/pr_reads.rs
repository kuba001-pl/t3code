//! Single pull request reads (`PullRequestService.routing`, `preview`, `summary`) and the
//! project routing every reference-addressed method shares (`requireProject`).

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use serde_json::{Map, Value, json};

use super::github::listing::{self, nodes_of, trimmed};
use super::github::{self, GitHubError};
use super::pr_list::ProviderError;
use super::pull_requests::{ListProject, project_rows, workspace_projects};
use crate::SharedState;

const PREVIEW_SEED_LIMIT: usize = 64;
const DETAIL_TTL_MS: i64 = 60_000;
const MERGED_DETAIL_TTL_MS: i64 = 10 * 60 * 1000;

type Held = HashMap<String, (i64, Value)>;

fn previews() -> &'static Mutex<Held> {
    static CACHE: OnceLock<Mutex<Held>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// A pull request reference (`PullRequestRef`).
#[derive(Debug, Clone)]
pub struct Ref {
    pub project_id: String,
    pub host: Option<String>,
    pub repository: String,
    pub number: u64,
    pub expected_account_id: Option<String>,
}

impl Ref {
    pub fn from_payload(payload: &Value) -> Result<Ref, crate::rpc::Reply> {
        let project_id = crate::workspace::wire::str_field(payload, "projectId")?.to_owned();
        let repository = crate::forge::non_blank_string(payload, "repository")?
            .trim()
            .to_owned();
        let Some(number) = payload["number"].as_u64().filter(|n| *n >= 1) else {
            return Err(crate::workspace::wire::die(
                "Expected a value greater than or equal to 1\n  at [\"number\"]",
            ));
        };
        let opt = |key: &str| {
            payload[key]
                .as_str()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        };
        Ok(Ref {
            project_id,
            host: opt("host"),
            repository,
            number,
            expected_account_id: opt("expectedAccountId"),
        })
    }

    /// `refCacheKey` without epochs or credential namespaces.
    pub fn key(&self) -> String {
        ref_key(
            &self.project_id,
            self.host.as_deref(),
            &self.repository,
            self.number,
        )
    }
}

pub fn ref_key(project_id: &str, host: Option<&str>, repository: &str, number: u64) -> String {
    json!([
        project_id,
        host.map(str::to_lowercase),
        repository.to_lowercase(),
        number
    ])
    .to_string()
}

fn unavailable(reason: &str) -> Value {
    json!({"_tag": "PullRequestUnavailableError", "reason": reason})
}

fn operation_error(operation: &str, detail: &str) -> Value {
    json!({"_tag": "PullRequestOperationError", "operation": operation, "detail": detail})
}

/// `requireProject`: the checkout a reference's repository routes through.
pub async fn require_project(state: &SharedState, reference: &Ref) -> Result<ListProject, Value> {
    let supported = workspace_projects(state, Some(&reference.project_id), None, None)
        .await
        .supported;
    let repository = reference.repository.trim();
    let host = reference.host.as_deref().map(|h| h.trim().to_lowercase());
    if let Some(found) = supported.iter().find(|c| {
        c.repository.eq_ignore_ascii_case(repository) && host.as_ref().is_none_or(|h| *h == c.host)
    }) {
        return Ok(found.clone());
    }
    let Some(host) = host else {
        return Err(if supported.is_empty() {
            unavailable("provider-unsupported")
        } else {
            operation_error(
                "resolveRepository",
                "The change request does not belong to the selected project.",
            )
        });
    };
    let on_host = workspace_projects(state, None, None, Some(&host))
        .await
        .supported;
    let route = on_host
        .iter()
        .find(|c| c.repository.eq_ignore_ascii_case(repository))
        .or_else(|| on_host.first());
    if let Some(route) = route {
        let mut route = route.clone();
        if !route.repository.eq_ignore_ascii_case(repository) {
            route.repository = repository.to_owned();
        }
        return Ok(route);
    }
    // GitHub reads public github.com repositories without a checkout.
    if host == "github.com" {
        if let Some(row) = project_rows(state, Some(std::slice::from_ref(&reference.project_id)))
            .await
            .into_iter()
            .next()
        {
            return Ok(ListProject {
                cursor_key: format!("{host} {}", repository.to_lowercase()),
                project_id: row.project_id,
                title: row.title,
                workspace_root: row.workspace_root,
                kind: "github".into(),
                host,
                repository: repository.to_owned(),
            });
        }
        return Err(unavailable("provider-unsupported"));
    }
    if host == "gitlab.com" {
        return Err(json!({
            "_tag": "PullRequestUnavailableError",
            "reason": "repository-without-project",
            "host": host,
        }));
    }
    Err(unavailable("provider-unsupported"))
}

/// `toPullRequestError(operation)` over a GitHub failure.
pub fn github_failure(operation: &str, provider_operation: &str, error: &GitHubError) -> Value {
    ProviderError::github(provider_operation, error).to_pull_request_error(operation)
}

/// Whose credential it is: the account's ID and login.
pub struct Verified {
    pub credential: github::Credential,
    pub account_id: String,
}

/// `captureVerifiedCredential`: the credential that reaches `repository`, or the host's, and the
/// account it belongs to, verified once per ten minutes.
pub async fn verified_credential(
    settings: &Value,
    host: &str,
    repository: Option<&str>,
) -> Result<Verified, GitHubError> {
    type Known = HashMap<String, (i64, String, String)>;
    static KNOWN: OnceLock<tokio::sync::Mutex<Known>> = OnceLock::new();
    const KNOWN_MS: i64 = 10 * 60_000;
    // A pinned credential is never handed on to another, so pick one that reaches the repository.
    let mut credential = match repository {
        None => github::credential(settings, host).await?,
        Some(repository) => github::app::credential_for(settings, host, repository).await?,
    };
    let mut known = KNOWN.get_or_init(Default::default).lock().await;
    let now = crate::time::now_ms();
    known.retain(|_, (at, _, _)| now - *at < KNOWN_MS);
    let (account_id, viewer) = match known.get(&credential.fingerprint) {
        Some((_, id, login)) => (id.clone(), login.clone()),
        None => {
            let (id, login) =
                github::pinned(Some(credential.clone()), read_identity(settings, host)).await?;
            let entry = (now, id.clone(), login.clone());
            known.insert(credential.fingerprint.clone(), entry);
            (id, login)
        }
    };
    // Verified, so a not-found under this credential can name the account exactly.
    credential.account = Some(viewer);
    Ok(Verified {
        credential,
        account_id,
    })
}

async fn read_identity(settings: &Value, host: &str) -> Result<(String, String), GitHubError> {
    let read = github::rest_get(settings, host, "getRoutingIdentity", "user", true).await;
    let (id, login) = match read {
        Ok(user) => (user["id"].clone(), user["login"].clone()),
        // A workflow's own token may not read `user`, but GraphQL names its account.
        Err(GitHubError::Response { status: 403, .. }) => {
            let query = "query RoutingIdentityViewer { viewer { databaseId login } }";
            let data =
                github::graphql(settings, host, "getRoutingIdentity", query, json!({}), true)
                    .await
                    .map_err(|_| unverified())?;
            let viewer = &data["viewer"];
            (viewer["databaseId"].clone(), viewer["login"].clone())
        }
        Err(error) => return Err(error),
    };
    let login = login.as_str().map(str::trim).filter(|l| !l.is_empty());
    match (id.as_u64().filter(|id| *id > 0), login) {
        (Some(id), Some(login)) => Ok((id.to_string(), login.to_owned())),
        _ => Err(unverified()),
    }
}

fn unverified() -> GitHubError {
    GitHubError::Other {
        tag: "GitHubViewerLoginUnavailableError",
        message: "The signed-in account could not be verified.".into(),
        cause: None,
    }
}

/// `withRoutingCredential`: a reference naming an account reads only as that account, whose
/// credential the caller pins.
pub async fn verify_account(
    state: &SharedState,
    reference: &Ref,
) -> Result<Option<github::Credential>, Value> {
    let Some(expected) = &reference.expected_account_id else {
        return Ok(None);
    };
    let rejected = || {
        operation_error(
            "routeIdentity",
            "The signed-in account could not be verified before starting the operation.",
        )
    };
    let project = require_project(state, reference)
        .await
        .map_err(|_| rejected())?;
    if project.kind != "github"
        || reference
            .host
            .as_deref()
            .is_none_or(|h| !h.eq_ignore_ascii_case(&project.host))
    {
        return Err(rejected());
    }
    let settings = crate::forge::settings(state);
    match verified_credential(&settings, &project.host, Some(&project.repository)).await {
        Ok(verified) if verified.account_id == *expected => Ok(Some(verified.credential)),
        _ => Err(rejected()),
    }
}

/// `routing`.
pub async fn routing(state: &SharedState, reference: &Ref) -> Result<Value, Value> {
    let project = require_project(state, reference).await?;
    if project.kind != "github" {
        return Err(unavailable("provider-unsupported"));
    }
    let settings = crate::forge::settings(state);
    let verified = verified_credential(&settings, &project.host, None)
        .await
        .map_err(|error| github_failure("routeIdentity", "routeIdentity", &error))?;
    Ok(json!({
        "host": project.host,
        "provider": project.kind,
        "accountId": verified.account_id,
        "viewer": verified.credential.account,
        "projectTitle": project.title,
        "workspaceRoot": project.workspace_root,
    }))
}

/// `previewFields`.
fn preview_fields(value: &Value) -> Value {
    let mut preview = Map::new();
    for key in [
        "projectId",
        "repository",
        "number",
        "title",
        "url",
        "author",
        "state",
        "isDraft",
        "createdAt",
    ] {
        if let Some(field) = value.get(key) {
            preview.insert(key.to_owned(), field.clone());
        }
    }
    Value::Object(preview)
}

fn preview_ttl(value: &Value) -> i64 {
    if value["state"] == "merged" {
        MERGED_DETAIL_TTL_MS
    } else {
        DETAIL_TTL_MS
    }
}

/// Seeds hover-card previews from a listing, keeping entries already held.
pub fn seed_previews(entries: &[Value]) {
    let now = crate::time::now_ms();
    let mut cache = previews().lock().expect("previews");
    for entry in entries.iter().take(PREVIEW_SEED_LIMIT).rev() {
        let key = ref_key(
            entry["projectId"].as_str().unwrap_or_default(),
            entry["host"].as_str(),
            entry["repository"].as_str().unwrap_or_default(),
            entry["number"].as_u64().unwrap_or_default(),
        );
        let fresh = cache
            .get(&key)
            .is_some_and(|(at, value)| now - at < preview_ttl(value));
        if !fresh {
            cache.insert(key, (now, preview_fields(entry)));
        }
    }
}

pub fn forget_previews() {
    previews().lock().expect("previews").clear();
}

const PREVIEW_QUERY: &str = github::documents::PULL_REQUEST_PREVIEW;

fn lookup_or_fail(
    project: &ListProject,
    number: u64,
    operation: &str,
) -> Result<(String, String, u64), Value> {
    listing::lookup(&project.repository, number).ok_or_else(|| {
        json!({
            "_tag": "PullRequestOperationError",
            "operation": operation,
            "detail": "The repository could not be resolved.",
        })
    })
}

fn not_found(host: &str, operation: &str, repository_visible: bool) -> GitHubError {
    GitHubError::NotFound {
        host: github::normalize_host(host),
        operation: operation.to_owned(),
        github_errors: Vec::new(),
        credential: None,
        account: None,
        repository_visible,
    }
}

/// `preview`: a listed row's fields, else one small read.
pub async fn preview(state: &SharedState, reference: &Ref) -> Result<Value, Value> {
    let project = require_project(state, reference).await?;
    let key = ref_key(
        &project.project_id,
        Some(&project.host),
        &project.repository,
        reference.number,
    );
    let now = crate::time::now_ms();
    if let Some((at, value)) = previews().lock().expect("previews").get(&key).cloned()
        && now - at < preview_ttl(&value)
    {
        return Ok(value);
    }
    let (owner, name, number) = lookup_or_fail(&project, reference.number, "preview")?;
    let settings = crate::forge::settings(state);
    let operation = "getPullRequestPreview";
    let data = github::graphql(
        &settings,
        &project.host,
        operation,
        PREVIEW_QUERY,
        json!({"owner": owner, "name": name, "number": number}),
        false,
    )
    .await
    .map_err(|e| github_failure("preview", "getChangeRequestPreview", &e))?;
    let node = &data["repository"]["pullRequest"];
    if node.is_null() {
        return Err(github_failure(
            "preview",
            "getChangeRequestPreview",
            &not_found(&project.host, operation, false),
        ));
    }
    let mut value = json!({
        "projectId": project.project_id,
        "repository": project.repository,
        "number": node["number"],
        "title": node["title"],
        "url": node["url"],
        "author": listing_actor(&node["author"]),
        "state": listing::to_state(node),
        "isDraft": node["isDraft"],
        "createdAt": node["createdAt"],
    });
    value = preview_fields(&value);
    previews()
        .lock()
        .expect("previews")
        .insert(key, (crate::time::now_ms(), value.clone()));
    Ok(value)
}

fn listing_actor(raw: &Value) -> Value {
    let Some(login) = trimmed(&raw["login"]) else {
        return Value::Null;
    };
    let mut actor = json!({
        "login": login,
        "name": trimmed(&raw["name"]),
        "avatarUrl": trimmed(&raw["avatarUrl"]),
    });
    if raw["__typename"] == "Bot" {
        actor["isBot"] = json!(true);
    }
    actor
}

/// `summary` (`toSummary` over `toPullRequestSummary`).
/// The state each pull request's last good summary held (`lastGoodSummary.peek(key)?.state`),
/// which sets how long its activity stays cached.
fn known_states() -> &'static Mutex<HashMap<String, String>> {
    static STATES: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    STATES.get_or_init(Default::default)
}

/// `noteDetailReading`: a detail read whose state or draft flag differs from the last reading
/// it supersedes asks the sync reactor to reread the pull request.
pub fn note_detail_reading(scope: &str, reference: &Ref, detail: &Value) {
    type Reading = (Value, Value, Value, i64);
    type Readings = (HashMap<String, Reading>, Vec<String>);
    static READINGS: OnceLock<Mutex<Readings>> = OnceLock::new();
    let next: Reading = (
        detail["state"].clone(),
        detail.get("isDraft").cloned().unwrap_or(Value::Null),
        detail["updatedAt"].clone(),
        detail["observedAt"].as_i64().unwrap_or(i64::MIN),
    );
    let changed = {
        let mut held = READINGS
            .get_or_init(Default::default)
            .lock()
            .expect("detail readings");
        let (readings, order) = &mut *held;
        let current = readings.get(scope).cloned();
        let supersedes = match &current {
            None => true,
            Some(current) if current.0 == "merged" && next.0 != "merged" => false,
            Some(current) if current.2 != next.2 => {
                next.2.as_str().unwrap_or_default() > current.2.as_str().unwrap_or_default()
            }
            Some(current) => next.3 >= current.3,
        };
        if !supersedes {
            return;
        }
        order.retain(|k| k != scope);
        if order.len() >= 2_048 {
            let oldest = order.remove(0);
            readings.remove(&oldest);
        }
        order.push(scope.to_owned());
        readings.insert(scope.to_owned(), next.clone());
        current.is_none_or(|c| c.0 != next.0 || c.1 != next.1)
    };
    if changed && let Some(host) = &reference.host {
        super::pr_sync::request_sync(super::pr_sync::link_key(&json!({
            "host": host,
            "repository": reference.repository,
            "number": reference.number,
        })));
    }
}

/// `noteLookupState`: a branch lookup whose pull request changed state or draft flag since the
/// last one (a first one counts as open) asks the sync reactor to reread it.
pub fn note_lookup_state(pull_request: &Value) {
    type States = (HashMap<String, (String, bool)>, Vec<String>);
    static STATES: OnceLock<Mutex<States>> = OnceLock::new();
    let url = pull_request["url"].as_str().unwrap_or_default();
    let Some(parsed) = crate::mcp::tools::pull_requests::parse_change_request_url(url) else {
        return;
    };
    if Some(parsed.number) != pull_request["number"].as_u64() {
        return;
    }
    let authority = parsed.authority.as_deref().unwrap_or(&parsed.host);
    let canonical = crate::mcp::tools::pull_requests::canonical_repository_key(&format!(
        "{}/{}",
        authority.trim().to_lowercase(),
        parsed.repository.trim().to_lowercase()
    ));
    let id = format!("{canonical}#{}", parsed.number);
    let state = pull_request["state"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let draft = pull_request["isDraft"] == true;
    let changed = {
        let mut held = STATES
            .get_or_init(Default::default)
            .lock()
            .expect("lookup states");
        let (states, order) = &mut *held;
        let previous = states.remove(&id);
        order.retain(|k| k != &id);
        if order.len() >= 2_048 {
            let oldest = order.remove(0);
            states.remove(&oldest);
        }
        order.push(id.clone());
        states.insert(id.clone(), (state.clone(), draft));
        previous.as_ref().map_or("open", |(s, _)| s.as_str()) != state
            || previous.is_some_and(|(_, d)| d) != draft
    };
    if changed {
        super::pr_sync::request_sync(id);
    }
}

pub fn note_state(key: &str, state: &Value) {
    if let Some(state) = state.as_str() {
        let mut held = known_states().lock().expect("known states");
        if held.len() >= 256 && !held.contains_key(key) {
            held.clear();
        }
        held.insert(key.to_owned(), state.to_owned());
    }
}

/// `detailTimeToLive`: ten minutes once merged, else a minute.
pub fn detail_ttl_for(key: &str) -> i64 {
    match known_states().lock().expect("known states").get(key) {
        Some(state) if state == "merged" => MERGED_DETAIL_TTL_MS,
        _ => DETAIL_TTL_MS,
    }
}

/// How `summary` may answer (`PullRequestService.summary`'s input and options).
#[derive(Clone, Copy)]
pub struct SummaryOptions {
    /// Serve the last good summary instead of reading; only a merged one when false.
    pub recover_transient_failure: bool,
    /// Read the host past the minute-long read cache and the held summary.
    pub bypass_cache: bool,
    pub allow_stale: bool,
}

impl Default for SummaryOptions {
    fn default() -> Self {
        Self {
            recover_transient_failure: true,
            bypass_cache: false,
            allow_stale: true,
        }
    }
}

const SUMMARY_READ_TTL_MS: i64 = 60_000;
const HELD_CAPACITY: usize = 2_048;

#[derive(Default)]
struct SummaryCaches {
    /// `refEpoch`: bumped by `invalidate`, so held and cached reads of the old epoch miss.
    epochs: HashMap<String, u64>,
    /// Added to each reference's own, for refreshes that reach all of them.
    epoch: u64,
    /// `readCache`: summaries read in the last minute, by epoch and reference.
    reads: HashMap<String, (i64, Value)>,
    /// `lastGoodSummary`: the newest summary read, by epoch and reference, oldest first.
    held: Vec<(String, Value)>,
}

fn summary_caches() -> &'static Mutex<SummaryCaches> {
    static CACHES: OnceLock<Mutex<SummaryCaches>> = OnceLock::new();
    CACHES.get_or_init(Default::default)
}

/// `invalidate({ reference })`: the reference's held and cached reads are read again.
pub fn invalidate(key: &str) {
    let mut caches = summary_caches().lock().expect("summaries");
    *caches.epochs.entry(key.to_owned()).or_default() += 1;
    let now = crate::time::now_ms();
    caches
        .reads
        .retain(|_, (at, _)| now - *at < SUMMARY_READ_TTL_MS);
    drop(caches);
    forget_stacks(Some(key));
    super::pr_detail::forget(Some(key));
}

/// `refreshProjectState`: every reference's reads are read again.
pub fn invalidate_all() {
    let mut caches = summary_caches().lock().expect("summaries");
    caches.epoch += 1;
    caches.reads.clear();
}

/// The reference's current epoch, for caches keyed like `refCacheKey`.
pub fn ref_epoch(key: &str) -> u64 {
    let caches = summary_caches().lock().expect("summaries");
    caches.epoch + caches.epochs.get(key).copied().unwrap_or(0)
}

/// `supersedesReading`.
fn supersedes(current: Option<&Value>, next: &Value) -> bool {
    let Some(current) = current else {
        return true;
    };
    if current["state"] == "merged" && next["state"] != "merged" {
        return false;
    }
    if current["updatedAt"] != next["updatedAt"] {
        return next["updatedAt"].as_str().unwrap_or_default()
            > current["updatedAt"].as_str().unwrap_or_default();
    }
    next["observedAt"].as_i64().unwrap_or(i64::MIN)
        >= current["observedAt"].as_i64().unwrap_or(i64::MIN)
}

pub async fn summary(state: &SharedState, reference: &Ref) -> Result<Value, Value> {
    summary_with(state, reference, SummaryOptions::default()).await
}

pub async fn summary_with(
    state: &SharedState,
    reference: &Ref,
    options: SummaryOptions,
) -> Result<Value, Value> {
    let project = require_project(state, reference).await?;
    let held_key = ref_key(
        &project.project_id,
        Some(&project.host),
        &project.repository,
        reference.number,
    );
    let key = format!("{}:{held_key}", ref_epoch(&held_key));
    let now = crate::time::now_ms();
    let (held, cached) = {
        let caches = summary_caches().lock().expect("summaries");
        (
            caches
                .held
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.clone()),
            caches
                .reads
                .get(&key)
                .filter(|(at, _)| now - at < SUMMARY_READ_TTL_MS)
                .map(|(_, v)| v.clone()),
        )
    };
    if !options.bypass_cache
        && options.allow_stale
        && let Some(held) = held
        && (options.recover_transient_failure || held["state"] == "merged")
    {
        return Ok(held);
    }
    let read = match cached.filter(|_| !options.bypass_cache) {
        Some(cached) => cached,
        None => {
            let read = summary_read(state, reference, &project).await?;
            if !options.bypass_cache {
                summary_caches()
                    .lock()
                    .expect("summaries")
                    .reads
                    .insert(key.clone(), (crate::time::now_ms(), read.clone()));
            }
            read
        }
    };
    note_state(&held_key, &read["state"]);
    let mut caches = summary_caches().lock().expect("summaries");
    let position = caches.held.iter().position(|(k, _)| *k == key);
    if supersedes(position.map(|i| &caches.held[i].1), &read) {
        if let Some(i) = position {
            caches.held.remove(i);
        }
        if caches.held.len() >= HELD_CAPACITY {
            caches.held.remove(0);
        }
        caches.held.push((key, read.clone()));
    }
    Ok(read)
}

async fn summary_read(
    state: &SharedState,
    reference: &Ref,
    project: &ListProject,
) -> Result<Value, Value> {
    if project.kind == "gitlab" {
        return super::gitlab::summary::summary(project, reference.number)
            .await
            .map_err(|error| {
                error
                    .provider_error("getChangeRequestSummary")
                    .to_pull_request_error("summary")
            });
    }
    let project = project.clone();
    let (owner, name, number) = lookup_or_fail(&project, reference.number, "summary")?;
    let stacks = project.host.eq_ignore_ascii_case("github.com");
    let settings = crate::forge::settings(state);
    let operation = "getPullRequestSummary";
    let template = if stacks {
        &github::aliased::SUMMARY_WITH_STACKS
    } else {
        &github::aliased::SUMMARY
    };
    let data = github::aliased::request(
        &settings,
        &project.host,
        operation,
        template,
        github::aliased::Delay::Window,
        json!({"owner": owner, "name": name, "number": number}),
    )
    .await
    .map_err(|e| github_failure("summary", "getChangeRequestSummary", &e))?;
    let node = &data["repository"]["pullRequest"];
    if node.is_null() {
        return Err(github_failure(
            "summary",
            "getChangeRequestSummary",
            &not_found(&project.host, operation, !data["repository"].is_null()),
        ));
    }
    let observed_at = crate::time::now_ms();
    let rollups: Vec<&str> = nodes_of(&node["commits"])
        .iter()
        .filter_map(|c| trimmed(&c["commit"]["statusCheckRollup"]["state"]))
        .map(|state| listing::check_status(&json!({ "state": state })))
        .collect();
    let mut out = Map::new();
    out.insert("provider".into(), json!(project.kind));
    out.insert("projectId".into(), json!(project.project_id));
    out.insert("repository".into(), json!(project.repository));
    out.insert("number".into(), node["number"].clone());
    out.insert("title".into(), node["title"].clone());
    out.insert("url".into(), node["url"].clone());
    out.insert("state".into(), json!(listing::to_state(node)));
    out.insert("headBranch".into(), node["headRefName"].clone());
    out.insert("baseBranch".into(), node["baseRefName"].clone());
    out.insert("closedAt".into(), json!(trimmed(&node["closedAt"])));
    out.insert("mergedAt".into(), json!(trimmed(&node["mergedAt"])));
    out.insert("updatedAt".into(), node["updatedAt"].clone());
    out.insert("observedAt".into(), json!(observed_at));
    out.insert("isDraft".into(), node["isDraft"].clone());
    out.insert(
        "author".into(),
        listing::with_avatar(listing_actor(&node["author"]), &project.host),
    );
    out.insert("additions".into(), node["additions"].clone());
    out.insert("deletions".into(), node["deletions"].clone());
    out.insert("changedFiles".into(), node["changedFiles"].clone());
    out.insert(
        "reviewDecision".into(),
        json!(listing::to_review_decision_with_reviews(
            &node["reviewDecision"],
            &nodes_of(&node["latestReviews"])
        )),
    );
    out.insert(
        "checksState".into(),
        json!(listing::rollup_check_statuses(&rollups)),
    );
    out.insert(
        "mergeability".into(),
        json!(listing::to_mergeability(&node["mergeable"])),
    );
    if stacks {
        let stack = match (node["stack"].as_object(), node["stackEntry"].as_object()) {
            (Some(stack), Some(entry)) => json!({
                "number": stack.get("number"),
                "position": entry.get("position"),
                "size": stack.get("size"),
                "base": stack.get("baseRefName"),
            }),
            _ => Value::Null,
        };
        out.insert("stack".into(), stack);
    }
    Ok(Value::Object(out))
}

fn stack_cache() -> &'static Mutex<Held> {
    static CACHE: OnceLock<Mutex<Held>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Drops held stacks: one pull request's, or all of them.
pub fn forget_stacks(key: Option<&str>) {
    let mut cache = stack_cache().lock().expect("stacks");
    match key {
        Some(key) => {
            cache.remove(key);
        }
        None => cache.clear(),
    }
}

fn schema_at(path: &str, expected: &str, value: &Value) -> String {
    if value.is_null() {
        format!("Missing key\n  at {path}")
    } else {
        format!("Expected {expected}\n  at {path}")
    }
}

fn int_at(value: &Value, path: &str) -> Result<i64, String> {
    value.as_i64().ok_or_else(|| match value {
        Value::Null => format!("Missing key\n  at {path}"),
        _ => format!("Expected number\n  at {path}"),
    })
}

fn str_at<'a>(value: &'a Value, path: &str) -> Result<&'a str, String> {
    value
        .as_str()
        .ok_or_else(|| schema_at(path, "string", value))
}

/// `decodePullRequestStacksJson`: the first stack a stacks read lists; an unreadable answer
/// carries the schema's complaint.
pub(super) fn decode_stack(raw: &Value) -> Result<Value, String> {
    let stacks = raw.as_array().ok_or_else(|| "Expected array".to_owned())?;
    let Some(stack) = stacks.first() else {
        return Ok(Value::Null);
    };
    let number = int_at(&stack["number"], "[0][\"number\"]")?;
    let url = str_at(&stack["url"], "[0][\"url\"]")?;
    let base = match &stack["base"] {
        Value::String(base) => base.clone(),
        other => str_at(&other["ref"], "[0][\"base\"][\"ref\"]")?.to_owned(),
    };
    let id = match &stack["id"] {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        _ => trimmed(&stack["node_id"]).unwrap_or_else(|| number.to_string()),
    };
    let rows = stack["pull_requests"]
        .as_array()
        .ok_or_else(|| schema_at("[0][\"pull_requests\"]", "array", &stack["pull_requests"]))?;
    let mut layers = Vec::new();
    for (index, pr) in rows.iter().enumerate() {
        let at = |key: &str| format!("[0][\"pull_requests\"][{index}][\"{key}\"]");
        let mut layer = Map::new();
        if let Some(title) = pr["title"].as_str() {
            layer.insert("title".into(), json!(title));
        }
        if let Some(draft) = pr["draft"].as_bool() {
            layer.insert("isDraft".into(), json!(draft));
        }
        if let Some(sha) = pr["head"]["sha"].as_str() {
            layer.insert("headSha".into(), json!(sha));
        }
        layer.insert(
            "number".into(),
            json!(int_at(&pr["number"], &at("number"))?),
        );
        let head_ref = format!("{}[\"ref\"]", at("head"));
        layer.insert(
            "headBranch".into(),
            json!(str_at(&pr["head"]["ref"], &head_ref)?),
        );
        layer.insert(
            "state".into(),
            json!(listing::to_state(
                &json!({"state": pr["state"], "mergedAt": pr["merged_at"]})
            )),
        );
        layers.push(Value::Object(layer));
    }
    Ok(json!({
        "id": id,
        "number": number,
        "url": trimmed(&stack["html_url"]).unwrap_or_else(|| url.to_owned()),
        "base": base,
        "layers": layers,
    }))
}

/// `getPullRequestStack` with details: a host without stacks (404) has none.
async fn read_stack(
    settings: &Value,
    project: &ListProject,
    number: u64,
) -> Result<Value, GitHubError> {
    let operation = "getPullRequestStack";
    let (owner, name) = project
        .repository
        .split_once('/')
        .map(|(o, n)| (o.to_owned(), n.to_owned()))
        .unwrap_or_default();
    let host = project.host.as_str();
    let read = async {
        let listed = github::rest_get(
            settings,
            host,
            operation,
            &format!("repos/{owner}/{name}/stacks?pull_request={number}"),
            false,
        )
        .await?;
        let stack = decode_stack(&listed).map_err(|m| GitHubError::unreadable(operation, &m))?;
        if stack.is_null() {
            return Ok(stack);
        }
        let detailed = github::rest_get(
            settings,
            host,
            operation,
            &format!("repos/{owner}/{name}/stacks/{}", stack["number"]),
            false,
        )
        .await?;
        decode_stack(&json!([detailed])).map_err(|m| GitHubError::unreadable(operation, &m))
    };
    match read.await {
        Err(GitHubError::NotFound { .. }) => Ok(Value::Null),
        other => other,
    }
}

/// `stack`: the stack a pull request is a layer of, with each layer's details, held a minute
/// as `persistedRead` holds it.
pub async fn stack(state: &SharedState, reference: &Ref) -> Result<Value, Value> {
    let project = require_project(state, reference).await?;
    if project.kind != "github" {
        return Ok(Value::Null);
    }
    let key = ref_key(
        &project.project_id,
        Some(&project.host),
        &project.repository,
        reference.number,
    );
    let now = crate::time::now_ms();
    if let Some((at, value)) = stack_cache().lock().expect("stacks").get(&key).cloned()
        && now - at < DETAIL_TTL_MS
    {
        return Ok(value);
    }
    let settings = crate::forge::settings(state);
    let value = read_stack(&settings, &project, reference.number)
        .await
        .map_err(|e| github_failure("stack", "getChangeRequestStack", &e))?;
    stack_cache()
        .lock()
        .expect("stacks")
        .insert(key, (now, value.clone()));
    Ok(value)
}

const LIST_STATS_TTL_MS: i64 = 60_000;

fn stats_cache() -> &'static Mutex<Held> {
    static CACHE: OnceLock<Mutex<Held>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

pub fn forget_stats() {
    stats_cache().lock().expect("stats").clear();
}

/// `listStats`: additions and deletions for listed rows, held a minute; a row the host cannot
/// find is left out, and a failed read leaves out its whole host.
pub async fn list_stats(state: &SharedState, refs: &[Ref]) -> Value {
    let now = crate::time::now_ms();
    let mut held = Vec::new();
    let mut wanted: Vec<(String, ListProject, u64)> = Vec::new();
    for reference in refs {
        let Ok(project) = require_project(state, reference).await else {
            continue;
        };
        let key = ref_key(
            &project.project_id,
            Some(&project.host),
            &project.repository,
            reference.number,
        );
        if let Some((at, stat)) = stats_cache().lock().expect("stats").get(&key).cloned()
            && now - at < LIST_STATS_TTL_MS
        {
            held.push(stat);
            continue;
        }
        if project.kind == "github" && !wanted.iter().any(|(k, ..)| *k == key) {
            wanted.push((key, project, reference.number));
        }
    }
    // `statsBatchKey` orders the batch by `localeCompare` of each reference's words.
    let words = |(_, p, n): &(String, ListProject, u64)| {
        let text = format!("{} {} {} {n}", p.project_id, p.host, p.repository);
        (text.to_lowercase(), text)
    };
    wanted.sort_by_key(words);
    let settings = crate::forge::settings(state);
    let mut hosts: Vec<String> = Vec::new();
    for (_, project, _) in &wanted {
        if !hosts.contains(&project.host) {
            hosts.push(project.host.clone());
        }
    }
    let mut stats = Vec::new();
    for host in hosts {
        let on_host: Vec<&(String, ListProject, u64)> =
            wanted.iter().filter(|(_, p, _)| p.host == host).collect();
        let reads = futures_util::future::join_all(on_host.iter().map(|(_, project, number)| {
            let settings = &settings;
            async move {
                let (owner, name, number) = listing::lookup(&project.repository, *number)?;
                Some(
                    github::aliased::request(
                        settings,
                        &project.host,
                        "listPullRequestStats",
                        &github::aliased::STATS,
                        github::aliased::Delay::Yield,
                        json!({"owner": owner, "name": name, "number": number}),
                    )
                    .await,
                )
            }
        }))
        .await;
        let mut rows = Vec::new();
        let mut failed = false;
        for ((key, project, number), read) in on_host.iter().zip(reads) {
            match read {
                Some(Ok(data)) => {
                    let pr = &data["repository"]["pullRequest"];
                    if pr.is_object() {
                        rows.push((
                            key.clone(),
                            json!({
                                "projectId": project.project_id,
                                "host": project.host,
                                "repository": project.repository,
                                "number": number,
                                "additions": pr["additions"],
                                "deletions": pr["deletions"],
                            }),
                        ));
                    }
                }
                Some(Err(GitHubError::NotFound {
                    repository_visible: true,
                    ..
                })) => {}
                _ => failed = true,
            }
        }
        if failed {
            continue;
        }
        let at = crate::time::now_ms();
        let mut cache = stats_cache().lock().expect("stats");
        for (key, row) in rows {
            cache.insert(key, (at, row.clone()));
            stats.push(row);
        }
    }
    held.extend(stats);
    json!({ "stats": held })
}
