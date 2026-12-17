//! `sourceControl.cloneRepository` and `sourceControl.publishRepository`
//! (`SourceControlRepositoryService.cloneRepository` / `publishRepository`).

use std::sync::LazyLock;
use std::time::Duration;

use serde_json::{Value, json};

use super::github::{self, repository};
use super::source_control::{lookup, repository_error};
use crate::SharedState;
use crate::vcs::driver::{self, GitCommandError, Opts};
use crate::workspace::paths;

// Older/mobile synchronous RPCs need deadlines; tracked clones use progress and Cancel instead.
const CLONE_TIMEOUT: Duration = Duration::from_secs(120);
const CLONE_TIMEOUT_TEXT: &str = "2m";
const GENERIC_DETAIL: &str = "The source control operation could not be completed.";

fn clone_env(ssh_fallback: bool) -> Vec<(String, String)> {
    // Force piped progress immediately; refuse credential prompts that would hang without a tty.
    let mut env = vec![
        ("GIT_PROGRESS_DELAY".into(), "0".into()),
        ("GIT_TERMINAL_PROMPT".into(), "0".into()),
        ("LANGUAGE".into(), "C".into()),
    ];
    if ssh_fallback {
        env.push(("SSH_ASKPASS".into(), String::new()));
        env.push(("SSH_ASKPASS_REQUIRE".into(), "never".into()));
    }
    env
}

/// A Git failure as the `Defect` cause of a repository error.
fn git_defect(error: &GitCommandError) -> Value {
    json!({"name": "GitCommandError", "message": error.message()})
}

/// An `effect/FileSystem` failure as a `Defect`: `PlatformError` around Node's own error.
fn platform_defect(error: &std::io::Error, method: &str, syscall: &str, path: &str) -> Value {
    let reason = match crate::workspace::wire::errno_code(error) {
        Some("ENOENT") => "NotFound",
        Some("EACCES" | "EPERM") => "PermissionDenied",
        Some("EEXIST") => "AlreadyExists",
        Some("EISDIR" | "ENOTDIR") => "BadResource",
        Some("EBUSY") => "Busy",
        _ => "Unknown",
    };
    json!({
        "name": "PlatformError",
        "message": format!("{reason}: FileSystem.{method} ({path})"),
        "cause": {
            "name": "Error",
            "message": crate::workspace::wire::node_io_message(error, syscall, path),
        },
    })
}

fn clone_error(provider: &str, detail: &str, cause: Option<Value>) -> Value {
    repository_error("cloneRepository", provider, detail, cause)
}

/// `redactRemoteUrl`: a URL's credentials and query (a token) are left out of what clients see.
fn redact_remote_url(remote_url: &str) -> String {
    let Ok(mut url) = url::Url::parse(remote_url) else {
        return remote_url.to_owned();
    };
    if url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none_or(str::is_empty)
    {
        return remote_url.to_owned();
    }
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.to_string()
}

/// `redactUrlCredentials`: Git echoes the remote in some failures, which become user-facing text.
fn redact_url_credentials(text: &str) -> String {
    static QUOTED_QUERY: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
        fancy_regex::Regex::new(r#"(?i)(['"])([a-z][a-z0-9+.-]*://[^\s?]*)\?.*\1(?=[\s:]|$)"#)
            .expect("valid")
    });
    static QUERY: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)(?-u:\b)([a-z][a-z0-9+.-]*://[^\s?]*)\?[^\s]*").expect("valid")
    });
    static USERINFO: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)(?-u:\b)([a-z][a-z0-9+.-]*://)[^\s/?#]+@").expect("valid")
    });
    let quoted = QUOTED_QUERY.replace_all(text, "$1$2$1");
    let query = QUERY.replace_all(&quoted, "${1}");
    USERINFO.replace_all(&query, "${1}").into_owned()
}

/// `parseCloneUrl`'s protocol (`cloneUrlProtocol`).
fn clone_url_protocol(url: &str) -> Option<&'static str> {
    parse_clone_url(url).map(|parsed| parsed.protocol)
}

struct CloneUrl {
    protocol: &'static str,
    host: String,
    path: String,
    custom_port: bool,
    scp: bool,
}

fn parse_clone_url(url: &str) -> Option<CloneUrl> {
    static SSH: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^ssh://(?:[^/\s]*@)?(\[[^\]@/\s]+\]|[^@:/\s]+)(:\d+)?/(.+)$")
            .expect("valid")
    });
    static HTTPS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^https?://(?:[^/\s]*@)?(\[[^\]@/\s]+\]|[^@:/\s]+)(:\d+)?/(.+)$")
            .expect("valid")
    });
    static SCP: LazyLock<fancy_regex::Regex> = LazyLock::new(|| {
        fancy_regex::Regex::new(r"^(?:[^@/\s]+@)?(\[[^\]@/\s]+\]|[^:/\s\[\]]+):(?!//)(.+)$")
            .expect("valid")
    });
    let trimmed = url.trim();
    if paths::is_windows_drive_path(trimmed) {
        return None;
    }
    for (pattern, protocol) in [(&*SSH, "ssh"), (&*HTTPS, "https")] {
        if let Some(found) = pattern.captures(trimmed) {
            return Some(CloneUrl {
                protocol,
                host: found[1].to_owned(),
                path: found[3].to_owned(),
                custom_port: found.get(2).is_some(),
                scp: false,
            });
        }
    }
    let found = SCP.captures(trimmed).ok()??;
    Some(CloneUrl {
        protocol: "ssh",
        host: found[1].to_owned(),
        path: found[2].to_owned(),
        custom_port: false,
        scp: true,
    })
}

/// `cloneUrlForProtocol`: the same repository over the other protocol, when that is safe.
fn clone_url_for_protocol(url: &str, protocol: &str) -> Option<String> {
    let parsed = parse_clone_url(url)?;
    if parsed.protocol == protocol {
        return Some(url.trim().to_owned());
    }
    if parsed.custom_port || (parsed.scp && parsed.path.starts_with('/')) {
        return None;
    }
    if parsed.protocol == "https" && url.contains(['?', '#']) {
        return None;
    }
    let host_lower = parsed.host.to_lowercase();
    if parsed.protocol == "ssh" && host_lower == "ssh.dev.azure.com" {
        let azure = regex::Regex::new(r"^v3/([^/?#]+)/([^/?#]+)/([^/?#]+)$").expect("valid");
        return azure
            .captures(&parsed.path)
            .map(|c| format!("https://dev.azure.com/{}/{}/_git/{}", &c[1], &c[2], &c[3]));
    }
    if parsed.protocol == "https" && host_lower == "dev.azure.com" {
        let azure = regex::Regex::new(r"^([^/?#]+)/([^/?#]+)/_git/([^/?#]+)$").expect("valid");
        return azure
            .captures(&parsed.path)
            .map(|c| format!("git@ssh.dev.azure.com:v3/{}/{}/{}", &c[1], &c[2], &c[3]));
    }
    let bitbucket = regex::Regex::new(r"(?i)^(?:(?:alt)?ssh\.)?bitbucket\.org$").expect("valid");
    let host = if bitbucket.is_match(&parsed.host) {
        if protocol == "ssh" {
            "ssh.bitbucket.org".to_owned()
        } else {
            "bitbucket.org".to_owned()
        }
    } else {
        parsed.host.clone()
    };
    if protocol == "ssh" {
        let decoded = super::remote::decode_uri_component(&parsed.path)?;
        return Some(format!("git@{host}:{decoded}"));
    }
    let path = if parsed.scp {
        parsed
            .path
            .split('/')
            .map(super::remote::encode_uri_component)
            .collect::<Vec<_>>()
            .join("/")
    } else {
        // Git sends an ssh:// path's space, `#`, `?` and lone `%` as typed.
        let lone_percent = regex::Regex::new(r"(?i)%[\da-f]{2}").expect("valid");
        let escapes: Vec<(usize, usize)> = lone_percent
            .find_iter(&parsed.path)
            .map(|m| (m.start(), m.end()))
            .collect();
        let mut out = String::new();
        for (index, c) in parsed.path.char_indices() {
            let escaped = escapes.iter().any(|(start, _)| *start == index);
            match c {
                '%' if !escaped => out.push_str("%25"),
                '#' => out.push_str("%23"),
                '?' => out.push_str("%3F"),
                ' ' => out.push_str("%20"),
                other => out.push(other),
            }
        }
        out
    };
    Some(format!("https://{host}/{path}"))
}

/// `selectRemoteUrl`.
fn select_remote_url(info: &Value, protocol: Option<&str>) -> String {
    let key = if protocol == Some("https") {
        "url"
    } else {
        "sshUrl"
    };
    info[key].as_str().unwrap_or_default().to_owned()
}

/// `normalizeDestinationPath`.
fn normalize_destination(destination: &str) -> Result<String, Value> {
    let trimmed = destination.trim();
    if trimmed.is_empty() {
        return Err(clone_error(
            "unknown",
            "Choose a destination path before cloning.",
            None,
        ));
    }
    Ok(paths::resolve(&[&paths::expand_home(trimmed)]))
}

/// `prepareDestination`: an empty or missing folder, its parent created.
fn prepare_destination(destination: &str) -> Result<String, Value> {
    let normalized = normalize_destination(destination)?;
    let path = std::path::Path::new(&normalized);
    if path.exists() {
        let entries = std::fs::read_dir(path).map_err(|error| {
            clone_error(
                "unknown",
                "Destination path already exists and is not a directory.",
                Some(platform_defect(
                    &error,
                    "readDirectory",
                    "scandir",
                    &normalized,
                )),
            )
        })?;
        if entries.count() > 0 {
            return Err(clone_error(
                "unknown",
                "Destination path already exists and is not empty.",
                None,
            ));
        }
    } else if let Some(parent) = path.parent()
        && !parent.exists()
    {
        let parent_text = parent.to_string_lossy().into_owned();
        std::fs::create_dir_all(parent).map_err(|error| {
            clone_error(
                "unknown",
                GENERIC_DETAIL,
                Some(platform_defect(
                    &error,
                    "makeDirectory",
                    "mkdir",
                    &parent_text,
                )),
            )
        })?;
    }
    Ok(normalized)
}

pub struct Prepared {
    pub destination: String,
    pub remote_url: String,
    /// What git is given; may carry credentials and never leaves the server.
    pub clone_url: String,
    pub repository: Option<Value>,
}

/// `prepareClone`: the destination checked and the URL resolved, before any clone runs.
pub async fn prepare_clone(state: &SharedState, input: &Value) -> Result<Prepared, Value> {
    let destination = prepare_destination(input["destinationPath"].as_str().unwrap_or_default())?;
    let mut repository = None;
    let mut remote_url = input["remoteUrl"].as_str().map(|url| url.trim().to_owned());
    let mut provider = input["provider"].as_str().unwrap_or("unknown").to_owned();
    if let (Some(kind), Some(name)) = (input["provider"].as_str(), input["repository"].as_str()) {
        let parent = std::path::Path::new(&destination)
            .parent()
            .map(|p| p.to_string_lossy().into_owned());
        let info = lookup(
            state,
            &json!({"provider": kind, "repository": name, "cwd": parent}),
        )
        .await
        .map_err(|mut error| {
            if error["cause"]["name"] == "SourceControlProviderError" {
                error["operation"] = json!("cloneRepository");
            }
            error
        })?;
        remote_url = Some(select_remote_url(&info, input["protocol"].as_str()));
        provider = kind.to_owned();
        repository = Some(info);
    }
    let Some(remote_url) = remote_url.filter(|url| !url.is_empty()) else {
        return Err(clone_error(
            &provider,
            "Enter a repository path or clone URL before cloning.",
            None,
        ));
    };
    Ok(Prepared {
        destination,
        remote_url: redact_remote_url(&remote_url),
        clone_url: remote_url,
        repository,
    })
}

/// One `parseGitCloneProgressLine` result: the stage, its percent and the counter detail.
#[derive(Debug, Clone, PartialEq)]
pub struct Progress {
    pub stage: &'static str,
    pub percent: Option<i64>,
    pub detail: Option<String>,
}

/// `parseGitCloneProgressLine`.
pub fn parse_progress_line(line: &str) -> Option<Progress> {
    static PERCENT: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?s):\s+(\d+)%\s+\((\d+)/(\d+)\)(.*)$").expect("valid")
    });
    const STAGES: [(&str, &str); 8] = [
        ("remote: Enumerating objects", "counting"),
        ("remote: Counting objects", "counting"),
        ("remote: Compressing objects", "counting"),
        ("Receiving objects", "receiving"),
        ("Resolving deltas", "resolving"),
        ("Updating files", "checkout"),
        ("Checking out files", "checkout"),
        ("Filtering content", "checkout"),
    ];
    let trimmed = line.trim();
    let stage = STAGES
        .iter()
        .find(|(prefix, _)| trimmed.starts_with(prefix))?
        .1;
    let bare = Progress {
        stage,
        percent: None,
        detail: None,
    };
    let Some(found) = PERCENT.captures(trimmed) else {
        return Some(bare);
    };
    let mut tail = found[4].trim_end();
    if let Some(head) = tail.strip_suffix(", done.") {
        tail = head.trim_end();
    }
    if !tail.is_empty() && !tail.starts_with(',') {
        return Some(bare);
    }
    let raw_detail = tail.get(1..).unwrap_or_default().trim();
    Some(Progress {
        stage,
        percent: found[1].parse::<i64>().ok().map(|p| p.clamp(0, 100)),
        detail: (!raw_detail.is_empty() && raw_detail != "done.").then(|| raw_detail.to_owned()),
    })
}

/// `SourceControlCloneOptions`: progress for tracked clones, and the deadline (none for agents
/// and tracked clones, which have Cancel).
#[derive(Clone, Default)]
pub struct CloneOptions {
    pub progress: Option<tokio::sync::mpsc::UnboundedSender<Progress>>,
    pub no_deadline: bool,
}

/// `runClone`: `git clone` into the destination, failing with Git's last diagnostic lines.
async fn run_clone(
    provider: &str,
    destination: &str,
    clone_url: &str,
    ssh_fallback: bool,
    options: &CloneOptions,
) -> Result<(), (Value, Option<&'static str>)> {
    static PATHLESS_QUERY: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)^([a-z][a-z0-9+.-]*://[^/?#]+)\?").expect("valid")
    });
    // Git misreads @ in a pathless URL's query as userinfo and echoes its suffix as the host.
    let url = PATHLESS_QUERY.replace(clone_url, "${1}/?").into_owned();
    let path = std::path::Path::new(destination);
    let parent = path
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (sender, mut lines) = tokio::sync::mpsc::unbounded_channel();
    let opts = Opts {
        timeout_ms: Some(u64::MAX / 4),
        max_output_bytes: Some(256 * 1024),
        append_truncation_marker: true,
        env: clone_env(ssh_fallback),
        lines: Some(sender),
        ..Opts::default()
    };
    let args = ["clone", "--progress", "--", &url, &name];
    let mut tail: Vec<String> = Vec::new();
    let mut on_line = |line: String| {
        if let Some(progress) = parse_progress_line(&line) {
            if let Some(sink) = &options.progress {
                let _ = sink.send(progress);
            }
            return;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("Cloning into") {
            return;
        }
        // Git echoes the remote in some failures; the tail becomes user-facing text.
        tail.push(redact_url_credentials(trimmed));
        if tail.len() > 4 {
            tail.remove(0);
        }
    };
    let watched = async {
        let clone = driver::exec(
            "SourceControlRepositoryService.cloneRepository",
            &parent,
            &args,
            opts,
        );
        tokio::pin!(clone);
        loop {
            tokio::select! {
                Some(line) = lines.recv() => on_line(line),
                result = &mut clone => {
                    while let Ok(line) = lines.try_recv() {
                        on_line(line);
                    }
                    break result;
                }
            }
        }
    };
    let result = if options.no_deadline {
        watched.await
    } else {
        // Interrupting the clone drops the git child, which kills it.
        match tokio::time::timeout(CLONE_TIMEOUT, watched).await {
            Ok(result) => result,
            Err(_) => {
                return Err((
                    clone_error(
                        provider,
                        &format!("The clone timed out after {CLONE_TIMEOUT_TEXT}."),
                        None,
                    ),
                    None,
                ));
            }
        }
    };
    let failure = match result {
        Ok(output) if output.exit_code == 0 => return Ok(()),
        Ok(_) => GitCommandError::new(
            "SourceControlRepositoryService.cloneRepository",
            "git",
            &parent,
            "Git command exited with a non-zero status.",
        ),
        Err(error) => error,
    };
    let detail = if tail.is_empty() {
        "The repository could not be cloned.".to_owned()
    } else {
        tail.join(" ")
    };
    Err((
        clone_error(provider, &detail, Some(git_defect(&failure))),
        failure.reason,
    ))
}

fn error_detail(error: &Value) -> String {
    error["detail"].as_str().unwrap_or_default().to_owned()
}

/// `cloneRepository`: the clone, retried over the other protocol when the first is refused.
pub async fn clone_repository(
    state: &SharedState,
    input: &Value,
    options: &CloneOptions,
) -> Result<Value, Value> {
    let prepared = prepare_clone(state, input).await?;
    let provider = input["provider"].as_str().unwrap_or("unknown").to_owned();
    let requested = input["protocol"].as_str();
    let fallback = fallback_clone(requested, &prepared);
    let mut remote_url = prepared.remote_url.clone();
    let primary = run_clone(
        &provider,
        &prepared.destination,
        &prepared.clone_url,
        false,
        options,
    )
    .await;
    if let Err((primary, reason)) = primary {
        let Some((protocol, url)) = fallback else {
            return Err(primary);
        };
        let retry = if protocol == "https" {
            matches!(
                reason,
                Some("authentication_failed" | "host_key_unverified")
            )
        } else {
            reason == Some("authentication_failed")
        };
        if !retry {
            return Err(primary);
        }
        match run_clone(
            &provider,
            &prepared.destination,
            &url,
            protocol == "ssh",
            options,
        )
        .await
        {
            Ok(()) => remote_url = redact_remote_url(&url),
            Err((second, _)) => {
                let detail = fallback_failure_detail(
                    protocol,
                    &error_detail(&primary),
                    &error_detail(&second),
                );
                let cause = second.get("cause").cloned();
                return Err(clone_error(
                    primary["provider"].as_str().unwrap_or(&provider),
                    &detail,
                    cause,
                ));
            }
        }
    }
    Ok(json!({
        "cwd": prepared.destination,
        "remoteUrl": remote_url,
        "repository": prepared.repository,
    }))
}

/// `discardClone`: a partial clone's files removed, its (now empty) folder kept.
pub async fn discard_clone(destination: &str) -> Result<(), Value> {
    let discard_error = |detail: &str, cause: Option<Value>| {
        repository_error("discardClone", "unknown", detail, cause)
    };
    let normalized = normalize_destination(destination)?;
    // Only .git-bearing partial clones may be deleted; other files arrived after the empty check.
    let entries: Vec<String> = match std::fs::read_dir(&normalized) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => {
            return Err(discard_error(
                "The clone destination could not be inspected.",
                Some(platform_defect(
                    &error,
                    "readDirectory",
                    "scandir",
                    &normalized,
                )),
            ));
        }
    };
    if !entries.is_empty() && !entries.iter().any(|name| name == ".git") {
        return Err(discard_error(
            "Destination path contains files that are not from the clone.",
            None,
        ));
    }
    // Interrupted git may still be closing files; retry a few times.
    let mut last = None;
    for attempt in 0..6 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let removed = match std::fs::remove_dir_all(&normalized) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => std::fs::create_dir_all(&normalized),
        };
        match removed {
            Ok(()) => return Ok(()),
            Err(error) => last = Some(error),
        }
    }
    let cause = last.map(|error| platform_defect(&error, "remove", "rm", &normalized));
    Err(discard_error(
        "The partial clone could not be removed.",
        cause,
    ))
}

/// `fallbackClone`.
fn fallback_clone(requested: Option<&str>, prepared: &Prepared) -> Option<(&'static str, String)> {
    match clone_url_protocol(&prepared.clone_url) {
        Some("ssh") => {
            if requested == Some("ssh") {
                return None;
            }
            let url = match &prepared.repository {
                Some(info) if info["sshUrl"].as_str() == Some(prepared.clone_url.as_str()) => {
                    info["url"].as_str().map(str::to_owned)
                }
                _ => clone_url_for_protocol(&prepared.clone_url, "https"),
            }?;
            (url != prepared.clone_url).then_some(("https", url))
        }
        Some("https")
            if requested != Some("https")
                && prepared.clone_url.to_lowercase().starts_with("https://")
                && prepared.remote_url == prepared.clone_url
                && super::kinds::recognize_remote(&prepared.clone_url)
                    .is_some_and(|info| info.kind == "github") =>
        {
            let url = clone_url_for_protocol(&prepared.clone_url, "ssh")?;
            (url != prepared.clone_url).then_some(("ssh", url))
        }
        _ => None,
    }
}

/// `fallbackFailureDetail`.
fn fallback_failure_detail(protocol: &str, primary: &str, fallback: &str) -> String {
    if protocol == "https" {
        return format!("{primary} Cloning over HTTPS instead also failed: {fallback}");
    }
    let sentence = |text: &str| {
        if text.ends_with(['.', '!', '?']) {
            text.to_owned()
        } else {
            format!("{text}.")
        }
    };
    format!(
        "{} Cloning over SSH instead also failed: {} Run `gh auth setup-git` on the server or add an SSH key to your GitHub account, then retry.",
        sentence(primary),
        sentence(fallback)
    )
}

fn publish_error(provider: &str, detail: &str, cause: Option<Value>) -> Value {
    repository_error("publishRepository", provider, detail, cause)
}

/// `GitHubSourceControlProvider.createRepository`: the new repository's clone URLs.
async fn create_github_repository(
    state: &SharedState,
    cwd: &str,
    requested: &str,
    private: bool,
) -> Result<Value, Value> {
    let settings = super::settings(state);
    let default_host = std::env::var("GH_HOST")
        .unwrap_or_else(|_| "github.com".into())
        .to_lowercase();
    let locator = repository::parse_repository_selector(requested, &default_host);
    // The provider's own text is not user-facing here, so clients see the generic detail.
    let provider_failure = |detail: &str, cause: Value| {
        let message =
            format!("Source control provider github failed in createRepository: {detail}");
        publish_error(
            "github",
            GENERIC_DETAIL,
            Some(json!({"name": "SourceControlProviderError", "message": message, "cause": cause})),
        )
    };
    let viewer = match &locator {
        Some(locator) => Some(
            github::rest_get(&settings, &locator.host, "getViewerLogin", "user", true)
                .await
                .map(|user| user["login"].as_str().unwrap_or_default().trim().to_owned())
                .map_err(|error| {
                    let failure = github::pulls::from_github_error(&error, GENERIC_DETAIL);
                    provider_failure(&failure.detail, failure.cause.unwrap_or(Value::Null))
                })?,
        ),
        None => None,
    };
    let owner = locator.as_ref().map(|l| l.owner.clone()).or(viewer.clone());
    let name = locator
        .as_ref()
        .map_or_else(|| requested.trim().to_owned(), |l| l.name.clone());
    let host = match &locator {
        Some(locator) => locator.host.clone(),
        None => std::env::var("GH_HOST")
            .ok()
            .map(|h| h.trim().to_lowercase())
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| "github.com".into()),
    };
    let is_viewer = match (&viewer, &owner) {
        (Some(viewer), Some(owner)) => viewer.to_lowercase() == owner.to_lowercase(),
        _ => false,
    };
    let path = match &owner {
        Some(owner) if !is_viewer => {
            format!("orgs/{}/repos", super::remote::encode_uri_component(owner))
        }
        _ => "user/repos".to_owned(),
    };
    let (base, _) = github::api_urls(&host);
    let not_found = format!(
        "No organization named {} that this account can create repositories in.",
        owner.as_deref().unwrap_or("that")
    );
    let answer = github::send(
        &settings,
        github::Request {
            host: &host,
            operation: "createRepository",
            method: reqwest::Method::POST,
            url: format!("{base}/{path}"),
            body: Some(json!({"name": name, "private": private})),
            interactive: true,
            graphql: false,
            accept: None,
        },
    )
    .await
    .map_err(|error| {
        let failure = github::pulls::from_github_error(&error, &not_found);
        let _ = cwd;
        provider_failure(&failure.detail, failure.cause.unwrap_or(Value::Null))
    })?;
    let raw = answer.body;
    let complaint = ["full_name", "html_url", "ssh_url"]
        .into_iter()
        .find_map(|key| match raw.get(key) {
            Some(Value::String(_)) => None,
            None => Some(format!("Missing key\n  at [\"{key}\"]")),
            Some(other) => Some(format!(
                "Expected string, got {}\n  at [\"{key}\"]",
                if other.is_null() {
                    "null".to_owned()
                } else {
                    other.to_string()
                }
            )),
        });
    if let Some(message) = complaint {
        return Err(provider_failure(
            "GitHub returned an invalid repository.",
            json!({"_id": "Cause", "reasons": [
                {"_tag": "Fail", "error": {"_tag": "SchemaError", "message": message}}
            ]}),
        ));
    }
    Ok(json!({
        "provider": "github",
        "nameWithOwner": raw["full_name"],
        "url": raw["html_url"],
        "sshUrl": raw["ssh_url"],
    }))
}

/// `sanitizeRemoteName`.
fn sanitize_remote_name(value: &str) -> String {
    static UNSAFE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"[^A-Za-z0-9._-]+").expect("valid"));
    let replaced = UNSAFE.replace_all(value.trim(), "-");
    let sanitized = replaced.trim_matches('-');
    if sanitized.is_empty() {
        "fork".into()
    } else {
        sanitized.to_owned()
    }
}

/// `parseRemoteFetchUrls`: each remote's fetch URL, in listing order.
fn parse_remote_fetch_urls(stdout: &str) -> Vec<(String, String)> {
    static LINE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^([^\t]+)\t(.+) \((fetch|push)\)(?:\s+\[[^\]]+\])?$").expect("valid")
    });
    let mut remotes: Vec<(String, String)> = Vec::new();
    for line in stdout.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let Some(found) = LINE.captures(line) else {
            continue;
        };
        if &found[3] != "fetch" {
            continue;
        }
        let (name, url) = (found[1].to_owned(), found[2].to_owned());
        match remotes.iter_mut().find(|(existing, _)| *existing == name) {
            Some(entry) => entry.1 = url,
            None => remotes.push((name, url)),
        }
    }
    remotes
}

/// `GitVcsDriver.ensureRemote`: the remote already pointing at the repository, or a new one.
#[allow(clippy::result_large_err)]
pub(crate) async fn ensure_remote(
    cwd: &str,
    preferred: &str,
    url: &str,
) -> Result<String, GitCommandError> {
    let preferred = sanitize_remote_name(preferred);
    let target = super::identity::repository_key_from_remote(url);
    let list = || async {
        driver::stdout(
            "GitVcsDriver.ensureRemote.listRemoteUrls",
            cwd,
            &["remote", "-v"],
            false,
        )
        .await
        .map(|stdout| parse_remote_fetch_urls(&stdout))
    };
    let matching = |remotes: &[(String, String)]| {
        remotes
            .iter()
            .find(|(_, remote)| super::identity::repository_key_from_remote(remote) == target)
            .map(|(name, _)| name.clone())
    };
    let remotes = list().await?;
    if let Some(existing) = matching(&remotes) {
        return Ok(existing);
    }
    let mut name = preferred.clone();
    let mut suffix = 1;
    while remotes.iter().any(|(existing, _)| *existing == name) {
        name = format!("{preferred}-{suffix}");
        suffix += 1;
    }
    match driver::exec(
        "GitVcsDriver.ensureRemote.add",
        cwd,
        &["remote", "add", "--", &name, url],
        Opts::default(),
    )
    .await
    {
        Ok(_) => Ok(name),
        Err(error) => match list().await.ok().and_then(|current| matching(&current)) {
            Some(added) => Ok(added),
            None => Err(error),
        },
    }
}

/// `publishPushFailureDetail`: fixed text, since Git's stderr can carry credentials.
fn push_failure_detail(
    urls: &Value,
    remote_name: &str,
    remote_url: &str,
    reason: Option<&str>,
) -> String {
    let name_with_owner = urls["nameWithOwner"].as_str().unwrap_or_default();
    let https = urls["url"].as_str().unwrap_or_default();
    let created = format!(
        "Created {name_with_owner} and added it as remote \"{remote_name}\", but the push failed"
    );
    let switch = format!("git remote set-url {remote_name} {https}");
    let uses_ssh = urls["sshUrl"].as_str() == Some(remote_url);
    match reason {
        Some("authentication_failed") if uses_ssh => format!(
            "{created} because SSH authentication was rejected. Add an SSH key to your account, or switch the remote to HTTPS with \"{switch}\", then push again."
        ),
        Some("authentication_failed") => format!(
            "{created} because Git could not authenticate. Check your Git credentials, then push again."
        ),
        Some("host_key_unverified") => format!(
            "{created} because the host's SSH key is not trusted yet. Verify it by connecting once with ssh, or switch the remote to HTTPS with \"{switch}\", then push again."
        ),
        _ => format!("{created}. Fix the problem, then push again."),
    }
}

/// `publishRepository`: create the repository, add it as a remote, push the current branch.
pub async fn publish_repository(state: &SharedState, input: &Value) -> Result<Value, Value> {
    let provider = input["provider"].as_str().unwrap_or("unknown");
    let cwd = input["cwd"].as_str().unwrap_or_default().trim().to_owned();
    let requested = input["repository"].as_str().unwrap_or_default().trim();
    let protocol = input["protocol"].as_str();
    let urls = match provider {
        "unknown" => {
            return Err(publish_error(
                provider,
                "Choose a source control provider before continuing.",
                None,
            ));
        }
        "github" => {
            create_github_repository(state, &cwd, requested, input["visibility"] == "private")
                .await?
        }
        // Other hosts create repositories through their CLIs or APIs, which are not ported.
        other => return Err(publish_error(other, GENERIC_DETAIL, None)),
    };
    let generic =
        |error: GitCommandError| publish_error(provider, GENERIC_DETAIL, Some(git_defect(&error)));
    let remote_url = select_remote_url(&urls, protocol);
    let preferred = input["remoteName"]
        .as_str()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("origin");
    let remote_name = ensure_remote(&cwd, preferred, &remote_url)
        .await
        .map_err(generic)?;
    let has_commits = driver::exec(
        "SourceControlRepositoryService.publishRepository.headCheck",
        &cwd,
        &["rev-parse", "--verify", "HEAD"],
        Opts::default(),
    )
    .await
    .is_ok();
    if !has_commits {
        let branch = crate::vcs::stacked::status_details(&cwd, false)
            .await
            .ok()
            .and_then(|details| details.branch)
            .unwrap_or_else(|| "main".into());
        return Ok(json!({
            "repository": urls,
            "remoteName": remote_name,
            "remoteUrl": remote_url,
            "branch": branch,
            "status": "remote_added",
        }));
    }
    let push = |push_url: String| {
        let (cwd, remote_name, urls) = (cwd.clone(), remote_name.clone(), urls.clone());
        async move {
            crate::vcs::push::push_current_branch(&cwd, None, None, Some(&remote_name))
                .await
                .map(|result| {
                    (
                        result["branch"].as_str().unwrap_or_default().to_owned(),
                        push_url.clone(),
                    )
                })
                .map_err(|error| {
                    let detail = push_failure_detail(&urls, &remote_name, &push_url, error.reason);
                    (
                        error.reason,
                        publish_error(provider, &detail, Some(git_defect(&error))),
                    )
                })
        }
    };
    // Like clone, an auto-selected SSH remote switches to HTTPS when SSH is refused.
    let can_switch =
        protocol != Some("ssh") && urls["sshUrl"].as_str() == Some(remote_url.as_str());
    let https = urls["url"].as_str().unwrap_or_default().to_owned();
    let (branch, pushed_url) = match push(remote_url.clone()).await {
        Ok(pushed) => pushed,
        Err((reason, ssh_error))
            if can_switch
                && matches!(
                    reason,
                    Some("authentication_failed" | "host_key_unverified")
                ) =>
        {
            driver::exec(
                "SourceControlRepositoryService.publishRepository.switchToHttps",
                &cwd,
                &["remote", "set-url", &remote_name, &https],
                Opts::default(),
            )
            .await
            .map_err(|_| ssh_error.clone())?;
            push(https.clone()).await.map_err(|(_, error)| error)?
        }
        Err((_, error)) => return Err(error),
    };
    Ok(json!({
        "repository": urls,
        "remoteName": remote_name,
        "remoteUrl": pushed_url,
        "branch": branch,
        "status": "pushed",
    }))
}
