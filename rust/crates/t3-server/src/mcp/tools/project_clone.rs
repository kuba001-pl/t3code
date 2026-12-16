//! `t3_project_clone` (`SourceControlRepositoryService.cloneRepository`): clones a repository into
//! a new or empty folder. Agents' calls have no clone deadline.

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use super::{failure, ok, writes};
use crate::SharedState;
use crate::mcp::{Caller, ToolResult};
use crate::orchestration::str_field;
use crate::workspace::paths;

const STAGE_PREFIXES: &[&str] = &[
    "remote: Enumerating objects",
    "remote: Counting objects",
    "remote: Compressing objects",
    "Receiving objects",
    "Resolving deltas",
    "Updating files",
    "Checking out files",
    "Filtering content",
];

static URL_WITH_USERINFO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b([a-z][a-z0-9+.-]*://)[^\s/?#]+@").expect("userinfo"));
static URL_QUERY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b([a-z][a-z0-9+.-]*://[^\s?]*)\?[^\s]*").expect("query"));
static QUERY_BEFORE_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^([a-z][a-z0-9+.-]*://[^/?#]+)\?").expect("pathless"));

fn clone_failure(detail: &str) -> Value {
    failure("orchestration_error", detail)
}

/// Git leaves quotes inside query tokens unescaped; consume through the closing quote.
static QUOTED_URL_QUERY: LazyLock<[Regex; 2]> = LazyLock::new(|| {
    ["'", "\""].map(|quote| {
        Regex::new(&format!(
            r#"(?i)({quote})([a-z][a-z0-9+.-]*://[^\s?]*)\?.*{quote}([\s:]|$)"#
        ))
        .expect("quoted query")
    })
});

/// `redactUrlCredentials`.
fn redact_url_credentials(text: &str) -> String {
    let mut text = text.to_owned();
    for quoted in QUOTED_URL_QUERY.iter() {
        text = quoted.replace_all(&text, "$1$2$1$3").into_owned();
    }
    let text = URL_QUERY.replace_all(&text, "$1");
    URL_WITH_USERINFO.replace_all(&text, "$1").into_owned()
}

/// `redactRemoteUrl`: credentials and query dropped from a URL a client is shown.
fn redact_remote_url(remote: &str) -> String {
    match url::Url::parse(remote) {
        Ok(mut url)
            if !url.username().is_empty() || url.password().is_some() || url.query().is_some() =>
        {
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.set_query(None);
            url.to_string()
        }
        _ => remote.to_owned(),
    }
}

/// `prepareDestination`: a new or empty folder, its parent created.
fn prepare_destination(home: &str, destination: &str) -> Result<String, Value> {
    let trimmed = destination.trim();
    if trimmed.is_empty() {
        return Err(clone_failure("Choose a destination path before cloning."));
    }
    let expanded = if trimmed == "~" {
        home.to_owned()
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        format!("{home}/{rest}")
    } else {
        trimmed.to_owned()
    };
    let resolved = paths::resolve(&[&expanded]);
    let path = Path::new(&resolved);
    if path.exists() {
        let entries = std::fs::read_dir(path).map_err(|_| {
            clone_failure("Destination path already exists and is not a directory.")
        })?;
        if entries.count() > 0 {
            return Err(clone_failure(
                "Destination path already exists and is not empty.",
            ));
        }
    } else if let Some(parent) = path.parent()
        && !parent.exists()
    {
        std::fs::create_dir_all(parent).map_err(|_| access_failure())?;
    }
    Ok(resolved)
}

fn access_failure() -> Value {
    super::access::unavailable()
}

fn is_progress_line(line: &str) -> bool {
    let trimmed = line.trim();
    STAGE_PREFIXES
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
}

/// `runClone` without a deadline: git's last non-progress lines are the failure detail.
async fn run_clone(destination: &str, clone_url: &str) -> Result<(), Value> {
    let url = QUERY_BEFORE_PATH.replace(clone_url, "$1/?").into_owned();
    let path = Path::new(destination);
    let parent = path
        .parent()
        .map_or_else(|| "/".into(), |p| p.to_string_lossy().into_owned());
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let output = tokio::process::Command::new("git")
        .args(["clone", "--progress", "--", &url, &name])
        .current_dir(&parent)
        .env("GIT_PROGRESS_DELAY", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LANGUAGE", "C")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|_| clone_failure("The repository could not be cloned."))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut tail: Vec<String> = Vec::new();
    for line in stderr.split(['\n', '\r']) {
        if is_progress_line(line) {
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("Cloning into") {
            continue;
        }
        tail.push(redact_url_credentials(trimmed));
        if tail.len() > 4 {
            tail.remove(0);
        }
    }
    Err(clone_failure(&if tail.is_empty() {
        "The repository could not be cloned.".to_owned()
    } else {
        tail.join(" ")
    }))
}

pub async fn clone(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    writes::environment_writer(state, caller).await?;
    let home = std::env::var("HOME").unwrap_or_default();
    let destination = prepare_destination(
        &home,
        str_field(args, "destinationPath").unwrap_or_default(),
    )?;
    let mut repository = Value::Null;
    let mut remote_url = str_field(args, "remoteUrl").map(|u| u.trim().to_owned());
    if let (Some(provider), Some(name)) =
        (str_field(args, "provider"), str_field(args, "repository"))
    {
        let parent = Path::new(&destination)
            .parent()
            .map(|p| p.to_string_lossy().into_owned());
        let lookup = json!({"provider": provider, "repository": name.trim(), "cwd": parent});
        let found = crate::forge::source_control::lookup(state, &lookup)
            .await
            .map_err(|error| clone_failure(error["detail"].as_str().unwrap_or_default()))?;
        remote_url = match str_field(args, "protocol") {
            Some("https") => str_field(&found, "url").map(str::to_owned),
            _ => str_field(&found, "sshUrl").map(str::to_owned),
        };
        repository = found;
    }
    let Some(clone_url) = remote_url.filter(|u| !u.is_empty()) else {
        return Err(clone_failure(
            "Enter a repository path or clone URL before cloning.",
        ));
    };
    run_clone(&destination, &clone_url).await?;
    ok(json!({
        "cwd": destination,
        "remoteUrl": redact_remote_url(&clone_url),
        "repository": repository,
    }))
}
