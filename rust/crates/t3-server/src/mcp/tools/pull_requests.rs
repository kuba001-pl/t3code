//! The thread pull request tools (`apps/server/src/mcp/toolkits/pullRequests/handlers.ts`):
//! link and unlink a thread's pull requests and list them with their stacks. Targets resolve as
//! `pullRequestTarget.ts` does for GitHub, GitLab, Forgejo, Bitbucket and Azure DevOps URLs.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Value, json};

use super::{access, ok};
use crate::SharedState;
use crate::forge::remote::canonical_repository_path;
use crate::mcp::{Caller, ToolResult};

pub(super) const CHILD_PULL_REQUEST_REPORT_NEXT: &str =
    "End your reply with: PR <full URL>, head <SHA>, checks and reviews <state>.";
const PULL_REQUEST_LIST_PAGE_SIZE: usize = 50;

fn regex(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("valid"))
}

/// `ParsedChangeRequestUrl`.
pub(crate) struct Parsed {
    pub(crate) host: String,
    pub(crate) repository: String,
    pub(crate) number: u64,
    pub(crate) authority: Option<String>,
    /// The definition that claimed the URL.
    pub(crate) kind: &'static str,
}

fn parse_path(url: &url::Url, route: &Regex) -> Option<Parsed> {
    let captures = route.captures(url.path())?;
    let number: u64 = captures.get(2)?.as_str().parse().ok()?;
    let repository = captures.get(1)?.as_str();
    (number > 0 && number <= 9_007_199_254_740_991 && !repository.is_empty()).then(|| Parsed {
        host: url.host_str().unwrap_or_default().to_lowercase(),
        repository: canonical_repository_path(repository),
        number,
        authority: None,
        kind: "",
    })
}

/// `url.host`: the hostname, with the port when it is not the scheme's default.
fn url_host(url: &url::Url) -> String {
    let host = url.host_str().unwrap_or_default();
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    }
    .to_lowercase()
}

fn is_bitbucket_host(hostname: &str) -> bool {
    let host = hostname.to_lowercase();
    host == "bitbucket.org"
        || host.ends_with(".bitbucket.org")
        || host.split('.').any(|part| part == "bitbucket")
}

fn http_url(value: &str) -> Option<url::Url> {
    url::Url::parse(value.trim())
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https"))
}

/// `parseChangeRequestUrl` over the registry's claim order (Azure DevOps and GitLab before
/// GitHub, then Forgejo and Bitbucket).
pub(crate) fn parse_change_request_url(value: &str) -> Option<Parsed> {
    static AZURE: OnceLock<Regex> = OnceLock::new();
    static GITLAB: OnceLock<Regex> = OnceLock::new();
    static GITHUB: OnceLock<Regex> = OnceLock::new();
    static FORGEJO: OnceLock<Regex> = OnceLock::new();
    static BITBUCKET: OnceLock<Regex> = OnceLock::new();
    let url = http_url(value)?;
    if let Some(mut link) = parse_path(
        &url,
        regex(
            &AZURE,
            r"^/((?:[^/]+/)*_git/[^/]+)/pullrequest/(\d+)(?:/|$)",
        ),
    ) {
        if url.port().is_some() {
            link.authority = Some(url_host(&url));
        }
        link.kind = "azure-devops";
        return Some(link);
    }
    if let Some(mut link) = parse_path(
        &url,
        regex(
            &GITLAB,
            r"^/([^/]+(?:/[^/]+)+)/-/merge_requests/(\d+)(?:/|$)",
        ),
    ) {
        link.kind = "gitlab";
        return Some(link);
    }
    if let Some(mut link) = parse_path(&url, regex(&GITHUB, r"^/([^/]+/[^/]+)/pull/(\d+)(?:/|$)")) {
        link.kind = "github";
        return Some(link);
    }
    if let Some(mut link) = parse_path(
        &url,
        regex(&FORGEJO, r"^/([^/]+(?:/[^/]+)+)/pulls/(\d+)(?:/|$)"),
    ) {
        link.authority = Some(url_host(&url));
        link.kind = "forgejo";
        return Some(link);
    }
    if is_bitbucket_host(url.host_str().unwrap_or_default()) {
        return parse_path(
            &url,
            regex(&BITBUCKET, r"^/([^/]+/[^/]+)/pull-requests/(\d+)(?:/|$)"),
        )
        .map(|link| Parsed {
            kind: "bitbucket",
            ..link
        });
    }
    None
}

/// The registry's `canonicalRepositoryKey`: one spelling for keys several hosts name.
pub(crate) fn canonical_repository_key(key: &str) -> String {
    static AZURE_SSH: OnceLock<Regex> = OnceLock::new();
    static AZURE_LEGACY: OnceLock<Regex> = OnceLock::new();
    static AZURE_SHORT: OnceLock<Regex> = OnceLock::new();
    static GITLAB_ALT: OnceLock<Regex> = OnceLock::new();
    static BITBUCKET_SSH: OnceLock<Regex> = OnceLock::new();
    let key = match key.find('/') {
        Some(slash) => format!(
            "{}/{}",
            &key[..slash],
            canonical_repository_path(&key[slash + 1..])
        ),
        None => key.to_owned(),
    };
    let azure = regex(
        &AZURE_SSH,
        r"^(?:ssh\.dev\.azure\.com|vs-ssh\.visualstudio\.com)/v3/([^/]+)/([^/]+)/([^/]+)$",
    )
    .replace(&key, "dev.azure.com/$1/$2/_git/$3");
    let azure = regex(
        &AZURE_LEGACY,
        r"^([^./]+)\.visualstudio\.com/(?:defaultcollection/)?((?:[^/]+/)?_git/[^/]+)$",
    )
    .replace(&azure, "dev.azure.com/$1/$2");
    let azure = regex(
        &AZURE_SHORT,
        r"^(dev\.azure\.com/[^/]+)/(?:defaultcollection/)?_git/([^/]+)$",
    )
    .replace(&azure, "$1/$2/_git/$2");
    if azure.starts_with("dev.azure.com/") {
        return azure.into_owned();
    }
    if let Some(captures) = regex(&GITLAB_ALT, r"^altssh\.gitlab\.com/(.+)$").captures(&key) {
        return format!("gitlab.com/{}", &captures[1]);
    }
    if let Some(captures) = regex(
        &BITBUCKET_SSH,
        r"^(?:alt)?ssh\.bitbucket\.org/([^/]+/[^/]+)$",
    )
    .captures(&key)
    {
        return format!("bitbucket.org/{}", &captures[1]);
    }
    key
}

/// `ThreadPullRequestKey`.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    pub(crate) host: String,
    pub(crate) repository: String,
    pub(crate) number: u64,
}

impl Key {
    pub(super) fn text(&self) -> String {
        format!("{}/{}#{}", self.host, self.repository, self.number)
    }
}

/// `normalizeThreadPullRequestKey`.
pub(crate) fn normalize_key(
    host: &str,
    repository: &str,
    number: u64,
    url: Option<&str>,
    authority: Option<&str>,
) -> Key {
    let parsed = url.and_then(parse_change_request_url);
    let authority = authority.map(str::to_owned).or_else(|| {
        parsed
            .filter(|p| {
                p.repository == canonical_repository_path(repository.trim()) && p.number == number
            })
            .and_then(|p| p.authority)
    });
    let canonical = canonical_repository_key(&format!(
        "{}/{}",
        authority.as_deref().unwrap_or(host).trim().to_lowercase(),
        repository.trim().to_lowercase()
    ));
    let (host, repository) = canonical.split_once('/').unwrap_or((&canonical, ""));
    Key {
        host: host.to_owned(),
        repository: repository.to_owned(),
        number,
    }
}

/// `legacyThreadPullRequestKey`: the key of a branch pull request or an old single link, which
/// name their host only by URL.
pub(crate) fn legacy_key(linked: &Value) -> Key {
    let url = linked["url"].as_str().unwrap_or_default();
    let repository = linked["repository"].as_str().unwrap_or_default();
    let number = linked["number"].as_u64().unwrap_or_default();
    if let Some(parsed) = parse_change_request_url(url).filter(|p| p.number == number)
        && (parsed.authority.is_some()
            || canonical_repository_key(&format!("{}/{}", parsed.host, parsed.repository))
                .starts_with("dev.azure.com/"))
    {
        let authority = parsed.authority.as_deref();
        return normalize_key(&parsed.host, &parsed.repository, number, None, authority);
    }
    let host = url::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_lowercase))
        .filter(|host| !host.is_empty())
        .unwrap_or_else(|| "unknown".to_owned());
    Key {
        host,
        repository: repository.trim().to_lowercase(),
        number,
    }
}

pub(crate) fn link_key(link: &Value) -> Key {
    normalize_key(
        link["host"].as_str().unwrap_or_default(),
        link["repository"].as_str().unwrap_or_default(),
        link["number"].as_u64().unwrap_or_default(),
        link["url"].as_str(),
        link["authority"].as_str(),
    )
}

/// `ResolvedTarget`.
pub(super) struct Target {
    pub(super) key: Key,
    pub(super) url: String,
}

impl Target {
    pub(super) fn identity(&self) -> Value {
        json!({
            "host": self.key.host,
            "repository": self.key.repository,
            "number": self.key.number,
            "url": self.url,
        })
    }
}

/// `findByPublicHost`.
fn public_host_kind(host: &str) -> Option<&'static str> {
    match host {
        "github.com" => Some("github"),
        "gitlab.com" => Some("gitlab"),
        "codeberg.org" => Some("forgejo"),
        "bitbucket.org" => Some("bitbucket"),
        _ => None,
    }
}

/// `remoteWebOrigin`.
fn remote_web_origin(host: &str, remote_url: Option<&str>) -> String {
    if let Some(remote) = remote_url.and_then(http_url)
        && (remote
            .host_str()
            .unwrap_or_default()
            .eq_ignore_ascii_case(host)
            || url_host(&remote).eq_ignore_ascii_case(host))
    {
        return remote.origin().ascii_serialization();
    }
    format!("https://{host}")
}

/// The project identity's host and forge (`projectHostAndProvider`).
fn project_host(identity: Option<&Value>) -> (Option<String>, Option<String>) {
    let Some(identity) = identity else {
        return (None, None);
    };
    let Some(kind) = identity["provider"].as_str() else {
        return (None, None);
    };
    let fallback = identity["canonicalKey"]
        .as_str()
        .and_then(|key| key.split('/').next())
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .map(str::to_lowercase);
    // Forgejo's host keeps the port an HTTP remote names.
    let host = if kind == "forgejo" {
        identity["locator"]["remoteUrl"]
            .as_str()
            .and_then(http_url)
            .map(|remote| url_host(&remote))
            .or(fallback)
    } else {
        fallback
    };
    (
        Some(host.unwrap_or_else(|| kind.to_owned())),
        Some(kind.to_owned()),
    )
}

/// Each forge's `changeRequestUrl`, without a resolved web URL.
fn change_request_url(
    kind: &str,
    host: &str,
    repository: &str,
    number: u64,
    remote_url: Option<&str>,
) -> Option<String> {
    match kind {
        "github" => {
            let segments: Vec<&str> = repository.split('/').collect();
            let valid = segments.len() == 2
                && segments.iter().all(|segment| {
                    !segment.is_empty()
                        && segment
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                });
            valid.then(|| {
                format!(
                    "{}/{repository}/pull/{number}",
                    remote_web_origin(host, remote_url)
                )
            })
        }
        "gitlab" => {
            let web_host = if host == "altssh.gitlab.com" {
                "gitlab.com"
            } else {
                host
            };
            Some(format!(
                "{}/{repository}/-/merge_requests/{number}",
                remote_web_origin(web_host, remote_url)
            ))
        }
        "forgejo" => Some(format!(
            "{}/{repository}/pulls/{number}",
            remote_web_origin(host, remote_url)
        )),
        "bitbucket" => Some(format!(
            "https://{host}/{repository}/pull-requests/{number}"
        )),
        "azure-devops" => {
            let key = canonical_repository_key(&format!("{host}/{repository}").to_lowercase());
            let (canonical_host, path) = key.split_once('/').unwrap_or((host, ""));
            Some(format!(
                "{}/{path}/pullrequest/{number}",
                remote_web_origin(canonical_host, remote_url)
            ))
        }
        _ => None,
    }
}

fn target_error(tag: &str) -> Value {
    json!({"_tag": tag})
}

pub(super) fn text<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

/// `resolveTarget`.
pub(super) fn resolve_target(args: &Value, identity: Option<&Value>) -> Result<Target, Value> {
    let repository = text(args, "repository");
    let number = args.get("number").and_then(Value::as_u64);
    if let Some(url) = text(args, "url") {
        let Some(parsed) = parse_change_request_url(url) else {
            let known_forge = |host: &str| {
                crate::forge::kinds::recognize_remote(&format!("https://{host}"))
                    .is_some_and(|info| info.kind != "unknown")
                    || {
                        let (project_host, kind) = project_host(identity);
                        kind.as_deref() != Some("unknown")
                            && project_host.is_some_and(|h| h.to_lowercase() == host)
                    }
            };
            return match (http_url(url), repository, number) {
                (Some(parsed_url), Some(repository), Some(number))
                    if !known_forge(&url_host(&parsed_url)) =>
                {
                    Ok(Target {
                        key: normalize_key(&url_host(&parsed_url), repository, number, None, None),
                        url: url.to_owned(),
                    })
                }
                _ => Err(target_error("PullRequestUrlInvalidError")),
            };
        };
        return Ok(Target {
            key: normalize_key(
                &parsed.host,
                &parsed.repository,
                parsed.number,
                None,
                parsed.authority.as_deref(),
            ),
            url: url.to_owned(),
        });
    }
    let (Some(repository), Some(number)) = (repository, number) else {
        return Err(target_error("PullRequestTargetIncompleteError"));
    };
    let (project_host, project_kind) = project_host(identity);
    let host = text(args, "host")
        .map(str::to_owned)
        .or(project_host)
        .map(|h| h.to_lowercase());
    let Some(host) = host else {
        return Err(target_error("PullRequestHostRequiredError"));
    };
    let repository = repository.to_lowercase();
    let kind = public_host_kind(&host).map(str::to_owned).or(project_kind);
    let remote_url = identity.and_then(|i| i["locator"]["remoteUrl"].as_str());
    let url = kind
        .as_deref()
        .and_then(|kind| change_request_url(kind, &host, &repository, number, remote_url));
    let Some(url) = url else {
        return Err(target_error(match kind.as_deref() {
            None | Some("unknown") => "PullRequestUrlUnavailableError",
            Some(_) => "PullRequestRepositoryInvalidError",
        }));
    };
    Ok(Target {
        key: normalize_key(&host, &repository, number, Some(&url), None),
        url,
    })
}

/// `requireMcpCapability("pull-requests")`.
pub(super) fn require_capability(state: &SharedState, caller: &Caller) -> Result<(), Value> {
    if caller.has_capability("pull-requests") {
        return Ok(());
    }
    Err(access::missing_capability(state, caller, "pull-requests"))
}

fn failed(tag: &str, message: &str) -> Value {
    json!({"_tag": tag, "cause": {"name": "Error", "message": message}})
}

/// `requireThread`.
pub(super) async fn require_thread(
    state: &SharedState,
    caller: &Caller,
    requested: Option<&str>,
    failure: &str,
) -> Result<Value, Value> {
    require_capability(state, caller)?;
    let Some(thread_id) = requested.or(caller.thread.as_ref().map(|t| t.thread_id.as_str())) else {
        return Err(json!({"_tag": "PullRequestThreadRequiredError"}));
    };
    match access::shell(state, thread_id).await {
        Ok(Some(shell)) if shell["deletedAt"].is_null() => Ok(shell),
        Ok(_) => Err(access::thread_not_found(
            caller,
            &format!("Thread {thread_id} was not found."),
        )),
        Err(_) => Err(failed(failure, "The thread could not be read.")),
    }
}

/// The thread's project's repository identity (`addressedProject`), `None` without one.
pub(super) async fn project_identity(state: &SharedState, thread: &Value) -> Option<Value> {
    let project_id = thread["projectId"].as_str()?;
    crate::forge::pr_linked::project_identity(state, project_id)
        .await
        .flatten()
}

pub(super) fn links(thread: &Value) -> Vec<Value> {
    thread["pullRequests"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

pub(super) fn visible(links: &[Value]) -> Vec<&Value> {
    links
        .iter()
        .filter(|link| link["source"] != "stack-dismissed")
        .collect()
}

pub(super) fn is_linked(links: &[Value], key: &Key) -> bool {
    links
        .iter()
        .any(|link| link["source"] != "stack-dismissed" && link_key(link) == *key)
}

pub(super) fn command_id(tag: &str, thread_id: &str) -> String {
    format!("server:{tag}:{thread_id}:{}", uuid::Uuid::new_v4())
}

pub(super) async fn dispatch(
    state: &SharedState,
    command: Value,
    failure: &str,
) -> Result<(), Value> {
    state
        .orchestrator
        .dispatch_json(command)
        .await
        .map(|_| ())
        .map_err(|_| failed(failure, "The orchestrator refused the command."))
}

fn link_command(thread_id: &str, target: &Target) -> Value {
    json!({
        "type": "thread.pull-request.link",
        "commandId": command_id("mcp-pr-link", thread_id),
        "threadId": thread_id,
        "host": target.key.host,
        "repository": target.key.repository,
        "number": target.key.number,
        "url": target.url,
        "source": "agent",
    })
}

fn unlink_command(thread_id: &str, key: &Key) -> Value {
    json!({
        "type": "thread.pull-request.unlink",
        "commandId": command_id("mcp-pr-unlink", thread_id),
        "threadId": thread_id,
        "host": key.host,
        "repository": key.repository,
        "number": key.number,
    })
}

pub(super) fn is_subagent(thread: &Value) -> bool {
    thread["lineage"]["relationshipToParent"] == "subagent"
}

pub async fn link_pull_request(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let thread_id = text(args, "threadId");
    access::writes_threads(state, caller, &[thread_id]).await?;
    let thread = require_thread(state, caller, thread_id, "PullRequestLinkFailedError").await?;
    let identity = project_identity(state, &thread).await;
    let target = resolve_target(args, identity.as_ref())?;
    let id = thread["id"].as_str().unwrap_or_default().to_owned();
    let already_linked = is_linked(&links(&thread), &target.key);
    if !already_linked {
        dispatch(
            state,
            link_command(&id, &target),
            "PullRequestLinkFailedError",
        )
        .await?;
    }
    let mut out = target.identity();
    out["alreadyLinked"] = json!(already_linked);
    if is_subagent(&thread) {
        out["next"] = json!(CHILD_PULL_REQUEST_REPORT_NEXT);
    }
    ok(out)
}

/// Numbers grouped by repository, in first-seen order.
fn by_repository(targets: &[&Target]) -> Vec<Value> {
    let mut groups: Vec<(String, String, Vec<u64>)> = Vec::new();
    for target in targets {
        match groups.iter_mut().find(|(host, repository, _)| {
            *host == target.key.host && *repository == target.key.repository
        }) {
            Some(group) => group.2.push(target.key.number),
            None => groups.push((
                target.key.host.clone(),
                target.key.repository.clone(),
                vec![target.key.number],
            )),
        }
    }
    groups
        .into_iter()
        .map(|(host, repository, numbers)| {
            json!({"host": host, "repository": repository, "numbers": numbers})
        })
        .collect()
}

pub async fn link_pull_requests(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let thread_id = text(args, "threadId");
    access::writes_threads(state, caller, &[thread_id]).await?;
    let thread = require_thread(state, caller, thread_id, "PullRequestLinkFailedError").await?;
    let mut targets: Vec<Target> = Vec::new();
    let mut invalid_urls: Vec<String> = Vec::new();
    for url in args["urls"].as_array().into_iter().flatten() {
        let url = url.as_str().unwrap_or_default();
        match resolve_target(&json!({"url": url}), None) {
            Err(_) => invalid_urls.push(url.to_owned()),
            Ok(target) => {
                if !targets.iter().any(|seen| seen.key == target.key) {
                    targets.push(target);
                }
            }
        }
    }
    let current = links(&thread);
    let (already, fresh): (Vec<&Target>, Vec<&Target>) = targets
        .iter()
        .partition(|target| is_linked(&current, &target.key));
    let id = thread["id"].as_str().unwrap_or_default().to_owned();
    for target in &fresh {
        dispatch(
            state,
            link_command(&id, target),
            "PullRequestLinkFailedError",
        )
        .await?;
    }
    let mut out = json!({
        "linked": by_repository(&fresh),
        "alreadyLinked": by_repository(&already),
        "linkedCount": targets.len(),
    });
    if !invalid_urls.is_empty() {
        out["invalidUrls"] = json!(invalid_urls);
    }
    if is_subagent(&thread) {
        out["next"] = json!(CHILD_PULL_REQUEST_REPORT_NEXT);
    }
    ok(out)
}

pub async fn unlink_pull_request(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let thread_id = text(args, "threadId");
    access::writes_threads(state, caller, &[thread_id]).await?;
    let thread = require_thread(state, caller, thread_id, "PullRequestUnlinkFailedError").await?;
    let identity = project_identity(state, &thread).await;
    let target = resolve_target(args, identity.as_ref())?;
    let was_linked = is_linked(&links(&thread), &target.key);
    if was_linked {
        let id = thread["id"].as_str().unwrap_or_default().to_owned();
        dispatch(
            state,
            unlink_command(&id, &target.key),
            "PullRequestUnlinkFailedError",
        )
        .await?;
    }
    ok(json!({
        "host": target.key.host,
        "repository": target.key.repository,
        "number": target.key.number,
        "wasLinked": was_linked,
    }))
}

pub async fn unlink_pull_requests(
    state: &SharedState,
    caller: &Caller,
    args: &Value,
) -> ToolResult {
    let thread_id = text(args, "threadId");
    access::writes_threads(state, caller, &[thread_id]).await?;
    let thread = require_thread(state, caller, thread_id, "PullRequestUnlinkFailedError").await?;
    let states: Vec<&str> = args["states"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let all = links(&thread);
    let shown = visible(&all);
    let matching: Vec<(Key, String)> = shown
        .iter()
        .filter_map(|link| {
            let state = link["snapshot"]["state"].as_str()?;
            states
                .contains(&state)
                .then(|| (link_key(link), state.to_owned()))
        })
        .collect();
    let id = thread["id"].as_str().unwrap_or_default().to_owned();
    for (key, _) in &matching {
        dispatch(
            state,
            unlink_command(&id, key),
            "PullRequestUnlinkFailedError",
        )
        .await?;
    }
    let mut groups: Vec<(String, String, String, Vec<u64>)> = Vec::new();
    for (key, pr_state) in &matching {
        match groups.iter_mut().find(|(host, repository, s, _)| {
            *host == key.host && *repository == key.repository && s == pr_state
        }) {
            Some(group) => group.3.push(key.number),
            None => groups.push((
                key.host.clone(),
                key.repository.clone(),
                pr_state.clone(),
                vec![key.number],
            )),
        }
    }
    ok(json!({
        "unlinked": groups
            .into_iter()
            .map(|(host, repository, state, numbers)| json!({
                "host": host, "repository": repository, "state": state, "numbers": numbers,
            }))
            .collect::<Vec<_>>(),
        "unlinkedCount": matching.len(),
        "remaining": shown.len() - matching.len(),
    }))
}

/// `ThreadPullRequestChain`: links bottom to top, each with its depth.
struct Chain<'a> {
    native: bool,
    layers: Vec<&'a Value>,
    depths: Vec<usize>,
}

fn timestamp(value: &Value) -> Option<i64> {
    value.as_str().and_then(crate::time::parse_iso)
}

/// `landedBeforeLinked`.
fn landed_before_linked(link: &Value, parent: &Value) -> bool {
    let snapshot = &link["snapshot"];
    if snapshot.is_null() || snapshot["state"] == "open" {
        return false;
    }
    let landed = if snapshot["mergedAt"].is_string() {
        &snapshot["mergedAt"]
    } else {
        &snapshot["closedAt"]
    };
    match (timestamp(landed), timestamp(&parent["linkedAt"])) {
        (Some(landed), Some(linked)) => landed < linked,
        _ => false,
    }
}

/// `resolveThreadPullRequestChains`.
fn chains(links: &[Value]) -> Vec<Chain<'_>> {
    let shown = visible(links);
    let mut chains: Vec<Chain> = Vec::new();
    let mut placed: HashSet<String> = HashSet::new();
    let mut native: Vec<(String, Vec<&Value>)> = Vec::new();
    for link in &shown {
        if link["stack"].is_null() {
            continue;
        }
        let key = link_key(link);
        let stack_key = format!(
            "{}/{}#stack:{}",
            key.host,
            key.repository,
            match &link["stack"]["id"] {
                Value::String(id) => id.clone(),
                other => other.to_string(),
            }
        );
        match native.iter_mut().find(|(k, _)| *k == stack_key) {
            Some((_, members)) => members.push(link),
            None => native.push((stack_key, vec![link])),
        }
    }
    let layer_numbers = |link: &Value| -> Vec<u64> {
        link["stack"]["layers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|layer| layer["number"].as_u64())
            .collect()
    };
    for (_, mut members) in native {
        let member_numbers: HashSet<u64> = members
            .iter()
            .filter_map(|m| m["number"].as_u64())
            .collect();
        let mut layers = layer_numbers(members[0]);
        let mut coverage = layers.iter().filter(|n| member_numbers.contains(n)).count();
        for member in &members[1..] {
            let candidate = layer_numbers(member);
            let candidate_coverage = candidate
                .iter()
                .filter(|n| member_numbers.contains(n))
                .count();
            if candidate_coverage > coverage
                || (candidate_coverage == coverage && candidate.len() > layers.len())
            {
                layers = candidate;
                coverage = candidate_coverage;
            }
        }
        let order: HashMap<u64, usize> = layers
            .iter()
            .enumerate()
            .map(|(index, number)| (*number, index))
            .collect();
        let rank = |link: &Value| {
            link["number"]
                .as_u64()
                .and_then(|n| order.get(&n).copied())
                .unwrap_or(layers.len())
        };
        members.sort_by_key(|link| rank(link));
        for member in &members {
            placed.insert(link_key(member).text());
        }
        let depths = (0..members.len()).collect();
        chains.push(Chain {
            native: true,
            layers: members,
            depths,
        });
    }
    let remaining: Vec<&Value> = shown
        .iter()
        .copied()
        .filter(|link| !placed.contains(&link_key(link).text()))
        .collect();
    let branch_key = |link: &Value, branch: &str| {
        let key = link_key(link);
        format!("{}/{}:{branch}", key.host, key.repository)
    };
    let mut by_head: HashMap<String, Option<&Value>> = HashMap::new();
    for link in &remaining {
        if link["snapshot"].is_null() {
            continue;
        }
        let key = branch_key(
            link,
            link["snapshot"]["headBranch"].as_str().unwrap_or_default(),
        );
        let seen = by_head.contains_key(&key);
        by_head.insert(key, if seen { None } else { Some(link) });
    }
    let parent_of = |link: &Value| -> Option<&Value> {
        if link["snapshot"].is_null() {
            return None;
        }
        let parent = by_head
            .get(&branch_key(
                link,
                link["snapshot"]["baseBranch"].as_str().unwrap_or_default(),
            ))
            .copied()
            .flatten()?;
        (!std::ptr::eq(parent, link) && !landed_before_linked(link, parent)).then_some(parent)
    };
    let mut children: HashMap<String, Vec<&Value>> = HashMap::new();
    for link in &remaining {
        if let Some(parent) = parent_of(link) {
            children
                .entry(link_key(parent).text())
                .or_default()
                .push(link);
        }
    }
    for base in &remaining {
        if parent_of(base).is_some() {
            continue;
        }
        let mut layers = Vec::new();
        let mut depths = Vec::new();
        let mut pending = vec![(*base, 0usize)];
        while let Some((link, depth)) = pending.pop() {
            let key = link_key(link).text();
            if !placed.insert(key.clone()) {
                continue;
            }
            layers.push(link);
            depths.push(depth);
            for child in children.get(&key).into_iter().flatten().rev() {
                pending.push((child, depth + 1));
            }
        }
        if !layers.is_empty() {
            chains.push(Chain {
                native: false,
                layers,
                depths,
            });
        }
    }
    for link in remaining {
        if !placed.contains(&link_key(link).text()) {
            chains.push(Chain {
                native: false,
                layers: vec![link],
                depths: vec![0],
            });
        }
    }
    chains
}

fn chain_kind(chain: &Chain) -> &'static str {
    if chain.native { "native" } else { "derived" }
}

/// `entryOf`.
fn entry_of(link: &Value, chains: &[Chain]) -> Value {
    let key = link_key(link);
    let text = key.text();
    let stack = chains
        .iter()
        .filter(|chain| chain.layers.len() >= 2)
        .find_map(|chain| {
            let index = chain
                .layers
                .iter()
                .position(|layer| link_key(layer).text() == text)?;
            Some(json!({
                "kind": chain_kind(chain),
                "position": chain.depths[index] + 1,
                "size": chain.layers.len(),
            }))
        })
        .unwrap_or(Value::Null);
    let snapshot = &link["snapshot"];
    let field = |name: &str| {
        if snapshot.is_null() || snapshot[name].is_null() {
            Value::Null
        } else {
            snapshot[name].clone()
        }
    };
    json!({
        "host": key.host,
        "repository": link["repository"],
        "number": link["number"],
        "url": link["url"],
        "source": link["source"],
        "watching": !link["watch"].is_null(),
        "state": field("state"),
        "title": field("title"),
        "headBranch": field("headBranch"),
        "baseBranch": field("baseBranch"),
        "isDraft": field("isDraft"),
        "stack": stack,
    })
}

/// `pullRequestListPosition`.
fn list_position(link: &Value) -> String {
    format!(
        "{} {} {} {:0>10}",
        link["linkedAt"].as_str().unwrap_or_default(),
        link["host"].as_str().unwrap_or_default(),
        link["repository"].as_str().unwrap_or_default(),
        link["number"].as_u64().unwrap_or_default()
    )
}

pub async fn list_thread_pull_requests(
    state: &SharedState,
    caller: &Caller,
    args: &Value,
) -> ToolResult {
    let thread = require_thread(
        state,
        caller,
        text(args, "threadId"),
        "PullRequestListFailedError",
    )
    .await?;
    let all = links(&thread);
    let chains = chains(&all);
    let states: Option<Vec<&str>> = args["states"]
        .as_array()
        .map(|states| states.iter().filter_map(Value::as_str).collect());
    let cursor = text(args, "cursor");
    let mut after: Vec<(&Value, String)> = visible(&all)
        .into_iter()
        .filter(|link| match &states {
            None => true,
            Some(states) if states.is_empty() => true,
            Some(states) => states.contains(&link["snapshot"]["state"].as_str().unwrap_or("open")),
        })
        .map(|link| (link, list_position(link)))
        .filter(|(_, position)| cursor.is_none_or(|cursor| position.as_str() > cursor))
        .collect();
    after.sort_by(|left, right| left.1.cmp(&right.1));
    let page: Vec<&(&Value, String)> = after.iter().take(PULL_REQUEST_LIST_PAGE_SIZE).collect();
    let page_keys: HashSet<String> = page.iter().map(|(link, _)| link_key(link).text()).collect();
    let chain_entries: Vec<Value> = chains
        .iter()
        .filter(|chain| {
            chain
                .layers
                .iter()
                .any(|layer| page_keys.contains(&link_key(layer).text()))
        })
        .map(|chain| {
            json!({
                "kind": chain_kind(chain),
                "numbers": chain.layers.iter().map(|layer| layer["number"].clone()).collect::<Vec<_>>(),
            })
        })
        .collect();
    let next_cursor = if after.len() > page.len() {
        page.last()
            .map(|(_, position)| json!(position))
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    ok(json!({
        "pullRequests": page.iter().map(|(link, _)| entry_of(link, &chains)).collect::<Vec<_>>(),
        "chains": chain_entries,
        "nextCursor": next_cursor,
    }))
}

/// The `message` of a pull request service error.
pub(super) fn service_error_message(error: &Value) -> String {
    let field = |key: &str| error[key].as_str().map(str::to_owned);
    match error["_tag"].as_str().unwrap_or_default() {
        "PullRequestOperationError" => format!(
            "Pull request operation {} failed: {}",
            field("operation").unwrap_or_default(),
            field("detail").unwrap_or_default()
        ),
        "PullRequestUnavailableError" => match error["reason"].as_str().unwrap_or_default() {
            "cli-missing" => field("requirement").unwrap_or_else(|| {
                "The tool this host is read through is not installed or set up.".into()
            }),
            "cli-unauthenticated" => field("requirement")
                .unwrap_or_else(|| "This host has no working credentials.".into()),
            "provider-unsupported" => {
                "Change requests cannot be browsed for this project's host yet.".into()
            }
            _ => match field("host") {
                Some(host) => format!(
                    "No project in T3 Code is on {host}. Add any {host} project to read its change requests."
                ),
                None => format!(
                    "{} is not a project in T3 Code. Add it as a project to read its change requests.",
                    field("repository").unwrap_or_else(|| "This repository".into())
                ),
            },
        },
        _ => field("message")
            .or_else(|| field("detail"))
            .unwrap_or_default(),
    }
}

/// `forgeFailure`.
pub(super) fn forge_failure(error: &Value) -> Value {
    json!({"_tag": "PullRequestForgeError", "detail": service_error_message(error)})
}

/// `listCursors.decode`: base64url JSON of a record of non-blank strings.
fn decode_list_cursors(cursor: &str) -> Option<serde_json::Map<String, Value>> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cursor.trim_end_matches('='))
        .ok()?;
    let Value::Object(map) = serde_json::from_slice::<Value>(&bytes).ok()? else {
        return None;
    };
    map.iter()
        .all(|(key, value)| {
            !key.trim().is_empty()
                && key.trim() == key
                && value.as_str().is_some_and(|v| {
                    !v.trim().is_empty() && v.trim() == v && v.encode_utf16().count() <= 4096
                })
        })
        .then_some(map)
}

fn encode_list_cursors(cursors: &Value) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(cursors.to_string())
}

pub async fn pull_request_list(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let thread = require_thread(state, caller, None, "PullRequestForgeError").await?;
    let cursors = match text(args, "cursor") {
        None => None,
        Some(cursor) => Some(
            decode_list_cursors(cursor)
                .ok_or_else(|| json!({"_tag": "PullRequestCursorInvalidError"}))?,
        ),
    };
    let input = crate::forge::pr_list::ListInput {
        state: text(args, "state").unwrap_or("open").to_owned(),
        involvement: Some(text(args, "involvement").unwrap_or("all").to_owned()),
        filters: None,
        project_id: thread["projectId"].as_str().map(str::to_owned),
        project_ids: None,
        host: None,
        limit: Some(args["limit"].as_u64().unwrap_or(30)),
        query: text(args, "query").map(str::to_owned),
        cursors,
    };
    let listed = crate::forge::pr_list::list(state, input)
        .await
        .map_err(|error| forge_failure(&error))?;
    let entries = listed["entries"].as_array().cloned().unwrap_or_default();
    if entries.is_empty()
        && let Some(failure) = listed["errors"]
            .as_array()
            .and_then(|errors| errors.first())
    {
        let mut error = json!({
            "_tag": "PullRequestForgeError",
            "detail": failure["message"].as_str().unwrap_or_default(),
        });
        if failure["reason"].is_string() {
            error["reason"] = failure["reason"].clone();
        }
        return Err(error);
    }
    let null_or = |value: &Value| {
        if value.is_null() {
            Value::Null
        } else {
            value.clone()
        }
    };
    let next_cursor = match listed["nextCursors"].as_object() {
        Some(cursors) if !cursors.is_empty() => json!(encode_list_cursors(&listed["nextCursors"])),
        _ => Value::Null,
    };
    ok(json!({
        "pullRequests": entries.iter().map(|entry| json!({
            "number": entry["number"],
            "title": entry["title"],
            "url": entry["url"],
            "author": null_or(&entry["author"]["login"]),
            "headBranch": entry["headBranch"],
            "baseBranch": entry["baseBranch"],
            "state": entry["state"],
            "isDraft": entry["isDraft"],
            "reviewDecision": null_or(&entry["reviewDecision"]),
            "checksState": null_or(&entry["checksState"]),
            "updatedAt": entry["updatedAt"],
        })).collect::<Vec<_>>(),
        "truncated": listed["truncated"],
        "nextCursor": next_cursor,
    }))
}

/// The `message` of a `resolveTarget` failure.
pub(super) fn target_error_message(error: &Value) -> String {
    match error["_tag"].as_str().unwrap_or_default() {
        "PullRequestUrlInvalidError" => "This is not a recognised pull request URL. For other HTTP(S) URLs, also pass repository and number.".into(),
        "PullRequestTargetIncompleteError" => "Pass either url, or both repository and number.".into(),
        "PullRequestHostRequiredError" => "This thread's project has no recognised remote. Pass host or url.".into(),
        "PullRequestUrlUnavailableError" => "This thread's project is on a host with no known pull request URL shape. Pass url.".into(),
        _ => "Pass repository as owner/repo, without the host.".into(),
    }
}

/// A project as `projectForPullRequest` reads it.
pub(super) struct Project {
    pub(super) id: String,
    pub(super) identity: Option<Value>,
}

/// `ownPullRequestRepositories` keys: the primary repository, then an `origin` fork on its host.
fn own_repositories(identity: &Value) -> Vec<Key> {
    let (host, _) = project_host(Some(identity));
    let Some(host) = host else {
        return Vec::new();
    };
    let path_of = |key: &str| key.split_once('/').map(|(_, path)| path.to_owned());
    let mut keys = Vec::new();
    if let Some(path) = identity["canonicalKey"].as_str().and_then(path_of) {
        keys.push(normalize_key(&host, &path, 1, None, None));
    }
    let primary_host = identity["canonicalKey"]
        .as_str()
        .and_then(|key| key.split('/').next());
    if let Some(origin) = identity["origin"].as_object()
        && origin.get("remoteUrl").is_some_and(Value::is_string)
        && let Some(key) = origin.get("canonicalKey").and_then(Value::as_str)
        && key.split('/').next() == primary_host
        && let Some(path) = path_of(key).filter(|path| !path.is_empty())
    {
        keys.push(normalize_key(&host, &path, 1, None, None));
    }
    keys
}

/// `projectForPullRequest`.
pub(super) fn project_for<'a>(
    projects: &'a [Project],
    host: &str,
    repository: &str,
    preferred: Option<&'a Project>,
) -> Option<&'a Project> {
    let wanted = normalize_key(host, repository, 1, None, None);
    let matches = |project: &Project| {
        project.identity.as_ref().is_some_and(|identity| {
            own_repositories(identity)
                .iter()
                .any(|key| key.host == wanted.host && key.repository == wanted.repository)
        })
    };
    if let Some(preferred) = preferred
        && matches(preferred)
    {
        return Some(preferred);
    }
    projects.iter().find(|project| matches(project))
}

pub(super) async fn known_projects(state: &SharedState) -> Vec<Project> {
    let rows = crate::forge::pull_requests::project_rows(state, None).await;
    let mut projects = Vec::with_capacity(rows.len());
    for row in rows {
        projects.push(Project {
            identity: crate::forge::identity::resolve(&row.workspace_root).await,
            id: row.project_id,
        });
    }
    projects
}

pub async fn read_pull_request_guide(
    state: &SharedState,
    caller: &Caller,
    args: &Value,
) -> ToolResult {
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
    let url_project = match (
        text(args, "url"),
        text(args, "host"),
        text(args, "repository"),
    ) {
        (None, Some(host), Some(repository)) => {
            project_for(&known, host, repository, caller_project).or(caller_project)
        }
        _ => caller_project,
    };
    let target = resolve_target(args, url_project.and_then(|p| p.identity.as_ref())).map_err(
        |error| json!({"_tag": "PullRequestGuideFailedError", "detail": target_error_message(&error)}),
    )?;
    let own = project_for(
        &known,
        &target.key.host,
        &target.key.repository,
        caller_project,
    );
    let Some(project) = own.or(caller_project) else {
        return Err(json!({
            "_tag": "PullRequestProjectNotFoundError",
            "repository": target.key.repository,
        }));
    };
    let reference = crate::forge::pr_reads::Ref {
        project_id: project.id.clone(),
        host: Some(target.key.host.clone()),
        repository: target.key.repository.clone(),
        number: target.key.number,
        expected_account_id: None,
    };
    let result = crate::forge::pr_dispatch::review_guide(state, &reference)
        .await
        .map_err(|error| {
            let unreadable = error["_tag"] == "PullRequestUnavailableError"
                && matches!(
                    error["reason"].as_str(),
                    Some("provider-unsupported" | "repository-without-project")
                );
            if own.is_none() && unreadable {
                json!({"_tag": "PullRequestProjectNotFoundError", "repository": target.key.repository})
            } else {
                let detail = error["detail"]
                    .as_str()
                    .map_or_else(|| service_error_message(&error), str::to_owned);
                json!({"_tag": "PullRequestGuideFailedError", "detail": detail})
            }
        })?;
    let stale = !result["guide"].is_null()
        && !result["currentHeadSha"].is_null()
        && result["guide"]["headSha"] != result["currentHeadSha"];
    let mut out = target.identity();
    out["guide"] = result["guide"].clone();
    out["run"] = result["run"].clone();
    out["currentHeadSha"] = result["currentHeadSha"].clone();
    out["stale"] = json!(stale);
    ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_change_request_urls_like_the_registry() {
        let github = parse_change_request_url("https://github.com/Acme/Widgets/pull/7/files")
            .expect("github");
        assert_eq!(
            (
                github.host.as_str(),
                github.repository.as_str(),
                github.number
            ),
            ("github.com", "acme/widgets", 7)
        );
        let gitlab =
            parse_change_request_url("https://gitlab.com/g/sub/p/-/merge_requests/3").expect("gl");
        assert_eq!(gitlab.repository, "g/sub/p");
        let forgejo =
            parse_change_request_url("https://code.example:3000/o/r/pulls/5").expect("forgejo");
        assert_eq!(forgejo.authority.as_deref(), Some("code.example:3000"));
        let azure =
            parse_change_request_url("https://dev.azure.com/o/p/_git/r/pullrequest/9").expect("az");
        assert_eq!(azure.repository, "o/p/_git/r");
        assert!(parse_change_request_url("https://example.com/o/r/pull-requests/1").is_none());
        assert!(parse_change_request_url("ftp://github.com/o/r/pull/1").is_none());
    }

    #[test]
    fn resolves_targets_from_the_project() {
        let identity = json!({
            "canonicalKey": "github.com/acme/widgets",
            "provider": "github",
            "locator": {"remoteUrl": "git@github.com:acme/widgets.git"},
        });
        let target = resolve_target(
            &json!({"repository": "Acme/Widgets", "number": 4}),
            Some(&identity),
        )
        .unwrap_or_else(|_| panic!("resolves"));
        assert_eq!(target.url, "https://github.com/acme/widgets/pull/4");
        assert_eq!(target.key.text(), "github.com/acme/widgets#4");
        let error = resolve_target(&json!({"repository": "a/b", "number": 1}), None)
            .err()
            .expect("host required");
        assert_eq!(error["_tag"], "PullRequestHostRequiredError");
        let error = resolve_target(&json!({"url": "https://github.com/a/b"}), None)
            .err()
            .expect("invalid");
        assert_eq!(error["_tag"], "PullRequestUrlInvalidError");
    }
}
