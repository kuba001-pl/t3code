//! Forgejo's issue tracker (`ForgejoIssueTracker.ts`, `forgejoIssueJson.ts`) over the API calls
//! `ForgejoCli.api` makes: with an `fj` login, straight to the server with its stored token; with
//! a `gt` login, through `gt api`. Either way the login is found from the checkout's remote.

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Map, Value, json};

use super::tracker::{Api, ListInput, Target, TrackerError, TrackerResult, UpdateInput};
use crate::forge::remote::encode_uri_component;
use crate::vcs::process::{self, VcsError};

const KIND: &str = "forgejo";
/// Forgejo's own ceiling on a page, which a self-hosted server may lower.
const PAGE_SIZE: usize = 50;
/// How many pages of a listing with no cursor of its own are read before giving up on the rest.
const MAX_PAGES: usize = 10;
const API_MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const NO_LOGIN: &str = "No matching Forgejo login. Use `fj auth login`, `fj auth add-token`, or `gt auth login` for this server. For a server under a URL subpath, use `gt auth login`. When several servers match, specify the repository's full server URL.";
const NO_DEFAULT_GT_SERVER: &str = "Several gt servers are signed in and gt's default server has no account. Choose one with `gt config set default_host <server-url>`.";

const REACTIONS: [(&str, &str); 8] = [
    ("thumbs-up", "+1"),
    ("thumbs-down", "-1"),
    ("laugh", "laugh"),
    ("hooray", "hooray"),
    ("confused", "confused"),
    ("heart", "heart"),
    ("rocket", "rocket"),
    ("eyes", "eyes"),
];

pub fn capabilities() -> Value {
    json!({
        "create": true,
        "edit": true,
        "comment": true,
        "labels": true,
        "assignees": true,
        "reactions": true,
        "templates": true,
        "linkedPullRequests": true,
        "events": true,
        "search": true,
    })
}

fn issue_states() -> Value {
    json!([{"category": "open", "name": "Open"}, {"category": "closed", "name": "Closed"}])
}

// ----- ForgejoCli -----

/// `ForgejoCliError`.
#[derive(Debug, Clone)]
struct CliError {
    reason: Option<&'static str>,
    detail: String,
    cause: Option<Value>,
}

impl CliError {
    fn new(reason: Option<&'static str>, detail: impl Into<String>) -> Self {
        Self {
            reason,
            detail: detail.into(),
            cause: None,
        }
    }

    fn defect(&self) -> Value {
        let mut defect = json!({"name": "ForgejoCliError", "message": ""});
        if let Some(cause) = &self.cause {
            defect["cause"] = cause.clone();
        }
        defect
    }
}

struct Output {
    exit_code: i32,
    stdout: String,
    stderr: String,
}

/// `ForgejoCli.execute`.
async fn execute(
    command: &'static str,
    cwd: &str,
    args: &[&str],
    stdin: Option<String>,
    allow_non_zero_exit: bool,
    max_output_bytes: Option<usize>,
) -> Result<Output, CliError> {
    let result = process::run(process::Run {
        operation: "ForgejoCli.execute",
        command,
        args: args.iter().map(|a| (*a).to_owned()).collect(),
        cwd,
        stdin,
        allow_non_zero_exit,
        timeout_ms: Some(30_000),
        max_output_bytes,
        ..Default::default()
    })
    .await;
    match result {
        Ok(output) => Ok(Output {
            exit_code: output.exit_code,
            stdout: output.stdout,
            stderr: output.stderr,
        }),
        Err(error) => Err(execute_failure(command, &error)),
    }
}

fn execute_failure(command: &str, error: &VcsError) -> CliError {
    let authentication = error.tag() == "VcsProcessExitError"
        && error.fields["failureKind"].as_str() == Some("authentication");
    let (reason, detail) = if error.tag() == "VcsProcessSpawnError" {
        (
            Some("missing-cli"),
            "Install Forgejo CLI (`fj` 0.6 or later) or Gitea CLI (`gt` 2.0 or later) and retry.",
        )
    } else if authentication {
        (
            Some("authentication"),
            "Authenticate this server with `fj auth login`, `fj auth add-token`, or `gt auth login`.",
        )
    } else {
        (None, "Forgejo CLI command failed.")
    };
    CliError {
        reason,
        detail: detail.to_owned(),
        // fj's own failures keep no cause: its output can carry the token.
        cause: (command != "fj").then(|| error.as_defect()),
    }
}

/// `parseForgejoRemote`.
#[derive(Debug, Clone, PartialEq)]
struct Remote {
    host: String,
    hostname: String,
    ssh: bool,
    path: String,
}

fn parse_remote(value: &str) -> Option<Remote> {
    static SCHEME: OnceLock<Regex> = OnceLock::new();
    static SCP: OnceLock<Regex> = OnceLock::new();
    if SCHEME
        .get_or_init(|| Regex::new(r"(?i)^(?:https?|ssh)://").expect("valid"))
        .is_match(value)
    {
        let url = url::Url::parse(value).ok()?;
        let hostname = url.host_str().unwrap_or_default().to_lowercase();
        let host = match url.port() {
            Some(port) => format!("{hostname}:{port}"),
            None => hostname.clone(),
        };
        let path = url.path().trim_matches('/');
        let path = path.strip_suffix(".git").unwrap_or(path);
        return Some(Remote {
            host,
            hostname,
            ssh: url.scheme() == "ssh",
            path: path.to_owned(),
        });
    }
    let caps = SCP
        .get_or_init(|| Regex::new(r"^(?:[^@/]+@)?([^:/]+):([^/].*)$").expect("valid"))
        .captures(value)?;
    let host = caps[1].to_lowercase();
    let path = &caps[2];
    Some(Remote {
        hostname: host.clone(),
        host,
        ssh: true,
        path: path.strip_suffix(".git").unwrap_or(path).to_owned(),
    })
}

#[derive(Debug, Clone)]
struct Login {
    name: String,
    url: String,
    ssh_host: Option<String>,
    user: String,
    default: bool,
}

/// `matchForgejoLogin`.
fn match_login(
    logins: &[Login],
    remote: &Remote,
    requested_host: Option<&str>,
    host_only: bool,
) -> Option<Login> {
    let mut matches: Vec<&Login> = Vec::new();
    let mut seen = HashSet::new();
    for login in logins {
        let Some(url) = parse_remote(&login.url) else {
            continue;
        };
        if requested_host.is_some_and(|h| url.host != h.to_lowercase()) {
            continue;
        }
        let ok = if remote.ssh {
            let ssh_host = login.ssh_host.as_deref().map(str::to_lowercase);
            ssh_host.as_deref() == Some(remote.host.as_str())
                || ssh_host.as_deref() == Some(remote.hostname.as_str())
                || url.hostname == remote.hostname
        } else {
            url.host == remote.host
                && ((host_only && remote.path.is_empty())
                    || url.path.is_empty()
                    || remote.path == url.path
                    || remote.path.starts_with(&format!("{}/", url.path)))
        };
        if ok && seen.insert(format!("{}\n{}", login.url, login.name)) {
            matches.push(login);
        }
    }
    if !remote.ssh && !remote.path.is_empty() {
        // A root login matches every path on its host; the instance mounted deepest owns it.
        let depth = |login: &Login| parse_remote(&login.url).map_or(0, |u| u.path.len());
        let deepest = matches.iter().map(|l| depth(l)).max().unwrap_or(0);
        matches.retain(|l| depth(l) == deepest);
    }
    if matches.len() == 1 {
        return Some(matches[0].clone());
    }
    let urls: HashSet<&str> = matches.iter().map(|l| l.url.as_str()).collect();
    if urls.len() == 1 {
        return matches.iter().find(|l| l.default).map(|l| (*l).clone());
    }
    None
}

/// `forgejoKeysPaths` on Linux.
fn keys_path() -> std::path::PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    let data_home = std::env::var("XDG_DATA_HOME")
        .ok()
        .filter(|d| std::path::Path::new(d).is_absolute())
        .unwrap_or_else(|| format!("{home}/.local/share"));
    std::path::Path::new(&data_home).join("forgejo-cli/keys.json")
}

/// fj's stored logins: `(hosts → token, aliases)`.
struct Keys {
    hosts: Vec<(String, String)>,
    aliases: Vec<(String, String)>,
}

fn read_keys() -> Result<Keys, CliError> {
    let path = keys_path();
    let unreadable = || {
        CliError::new(
            Some("authentication"),
            "Could not read fj authentication storage.",
        )
    };
    if !path.exists() {
        return Ok(Keys {
            hosts: Vec::new(),
            aliases: Vec::new(),
        });
    }
    let raw = std::fs::read_to_string(&path).map_err(|_| unreadable())?;
    let invalid = || {
        CliError::new(
            Some("authentication"),
            "fj authentication storage is invalid. Authenticate again with fj.",
        )
    };
    let value: Value = serde_json::from_str(&raw).map_err(|_| invalid())?;
    let hosts = value["hosts"].as_object().ok_or_else(invalid)?;
    let mut keys = Keys {
        hosts: Vec::new(),
        aliases: Vec::new(),
    };
    for (host, entry) in hosts {
        let kind = entry["type"].as_str();
        let token = entry["token"].as_str();
        match (kind, token) {
            (Some("Application" | "OAuth"), Some(token)) => {
                keys.hosts.push((host.clone(), token.to_owned()));
            }
            _ => return Err(invalid()),
        }
    }
    match value.get("aliases") {
        None => {}
        Some(Value::Object(aliases)) => {
            for (alias, target) in aliases {
                keys.aliases.push((
                    alias.clone(),
                    target.as_str().ok_or_else(invalid)?.to_owned(),
                ));
            }
        }
        Some(_) => return Err(invalid()),
    }
    Ok(keys)
}

/// `publicLogins`.
fn public_logins(keys: &Keys, remote_url: Option<&str>) -> Vec<Login> {
    static HTTP: OnceLock<Regex> = OnceLock::new();
    let remote = remote_url.and_then(parse_remote);
    keys.hosts
        .iter()
        .flat_map(|(host, _)| {
            let Some(url) = parse_remote(&format!("https://{host}")) else {
                return Vec::new();
            };
            // fj drops URL mounts during whoami and OAuth renewal; gt supports them.
            if !url.path.is_empty() {
                return Vec::new();
            }
            // fj omits the scheme in storage. Only an explicit matching HTTP remote opts into HTTP.
            let http = remote
                .as_ref()
                .is_some_and(|r| !r.ssh && r.host == url.host)
                && HTTP
                    .get_or_init(|| Regex::new(r"(?i)^http://").expect("valid"))
                    .is_match(remote_url.unwrap_or_default());
            let login = Login {
                name: host.clone(),
                url: format!("{}://{host}", if http { "http" } else { "https" }),
                ssh_host: None,
                user: String::new(),
                default: false,
            };
            let aliases: Vec<Login> = keys
                .aliases
                .iter()
                .filter(|(_, target)| target == host)
                .map(|(alias, _)| Login {
                    ssh_host: Some(alias.clone()),
                    ..login.clone()
                })
                .collect();
            if aliases.is_empty() {
                vec![login]
            } else {
                aliases
            }
        })
        .collect()
}

async fn list_fj_logins(cwd: &str, remote_url: Option<&str>) -> Result<Vec<Login>, CliError> {
    match read_keys() {
        Ok(keys) => Ok(public_logins(&keys, remote_url)),
        Err(error) => {
            // Stale credentials from an uninstalled fj must not disable an available gt login.
            match execute("fj", cwd, &["version"], None, false, None).await {
                Err(available) if available.reason == Some("missing-cli") => Ok(Vec::new()),
                _ => Err(error),
            }
        }
    }
}

async fn list_gt_logins(cwd: &str, remote_url: Option<&str>) -> Result<Vec<Login>, CliError> {
    let accounts = execute(
        "gt",
        cwd,
        &["auth", "status", "--json", "host,user,active"],
        None,
        true,
        None,
    )
    .await?;
    if accounts.exit_code != 0 {
        // With --json gt exits 0 even signed out. One that also rejects `version` is another
        // program of that name; a Gitea CLI that answers it is broken.
        let version = process::run(process::Run {
            operation: "ForgejoCli.execute",
            command: "gt",
            args: vec!["version".into()],
            cwd,
            timeout_ms: Some(30_000),
            ..Default::default()
        })
        .await;
        return Err(match version {
            Ok(_) => CliError::new(
                None,
                "`gt auth status` failed. Run it on the T3 Code server to see what gt reports.",
            ),
            Err(error) if error.tag() == "VcsProcessExitError" => CliError::new(
                Some("wrong-cli"),
                "The `gt` on this server's PATH is not the Gitea CLI. Install Forgejo CLI (`fj` 0.6 or later) or Gitea CLI (`gt` 2.0 or later) and retry.",
            ),
            Err(error) => execute_failure("gt", &error),
        });
    }
    let logins: Vec<Login> = serde_json::from_str::<Value>(&accounts.stdout)
        .ok()
        .and_then(|v| {
            v.as_array()?
                .iter()
                .map(|a| {
                    let host = a["host"].as_str()?;
                    let user = a["user"].as_str()?;
                    let active = a["active"].as_bool()?;
                    if !matches!(a.get("verified"), None | Some(Value::Null | Value::Bool(_)))
                        || !matches!(a.get("error"), None | Some(Value::Null | Value::String(_)))
                    {
                        return None;
                    }
                    Some(Login {
                        name: user.to_owned(),
                        url: host.to_owned(),
                        ssh_host: None,
                        user: user.to_owned(),
                        default: active,
                    })
                })
                .collect::<Option<Vec<_>>>()
        })
        .unwrap_or_default();
    let Some(remote) = remote_url.and_then(parse_remote).filter(|r| r.ssh) else {
        return Ok(logins);
    };
    // Only an instance's `ssh_host` setting maps an SSH alias to it.
    let mut urls: Vec<String> = Vec::new();
    for login in &logins {
        if parse_remote(&login.url).is_some_and(|u| u.hostname != remote.hostname)
            && !urls.contains(&login.url)
        {
            urls.push(login.url.clone());
        }
    }
    let mut ssh_hosts = Vec::new();
    for url in urls {
        let answer = execute(
            "gt",
            cwd,
            &["config", "get", "ssh_host", "--host", &url],
            None,
            true,
            None,
        )
        .await?;
        let host = if answer.exit_code == 0 {
            answer.stdout.trim().to_owned()
        } else {
            String::new()
        };
        ssh_hosts.push((url, host));
    }
    Ok(logins
        .into_iter()
        .map(|mut login| {
            if let Some((_, host)) = ssh_hosts
                .iter()
                .find(|(u, h)| *u == login.url && !h.is_empty())
            {
                login.ssh_host = Some(host.clone());
            }
            login
        })
        .collect())
}

fn authenticated() -> &'static Mutex<Vec<(String, String, Instant)>> {
    static CACHE: OnceLock<Mutex<Vec<(String, String, Instant)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

fn auth_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// `authenticateFj`: fj renews an OAuth token on `whoami`, so its storage is read after.
async fn authenticate_fj(login: &Login) -> Result<String, CliError> {
    let _guard = auth_lock().lock().await;
    let token_of = |keys: &Keys| {
        keys.hosts
            .iter()
            .find(|(host, _)| *host == login.name)
            .map(|(_, token)| token.clone())
    };
    let token = token_of(&read_keys()?);
    let cached = authenticated()
        .lock()
        .expect("cache")
        .iter()
        .find(|(url, ..)| *url == login.url)
        .cloned();
    if let (Some(token), Some((_, cached_token, at))) = (&token, &cached)
        && token == cached_token
        && at.elapsed() < Duration::from_secs(30)
    {
        return Ok(token.clone());
    }
    // fj reads the cwd repository even with --host and fails on an unborn branch.
    let home = std::env::var("HOME").unwrap_or_else(|_| "/".into());
    execute(
        "fj",
        &home,
        &["--host", &login.url, "whoami"],
        None,
        false,
        None,
    )
    .await?;
    let refreshed = token_of(&read_keys()?).ok_or_else(|| {
        CliError::new(
            Some("authentication"),
            "fj has no credentials for this server. Authenticate again with fj.",
        )
    })?;
    let mut cache = authenticated().lock().expect("cache");
    cache.retain(|(url, ..)| *url != login.url);
    cache.push((login.url.clone(), refreshed.clone(), Instant::now()));
    Ok(refreshed)
}

/// `requestFj`: straight to the server's API with the stored token.
async fn request_fj(
    base_url: &str,
    token: &str,
    path: &str,
    method: &str,
    body: Option<String>,
) -> Result<Output, CliError> {
    let failed = |detail: &str| CliError::new(None, detail);
    let base = url::Url::parse(&format!("{base_url}/api/v1/"))
        .map_err(|_| failed("Invalid Forgejo API path."))?;
    let api_url = |path: &str, from: &url::Url| {
        let url = from.join(path).ok()?;
        (url.origin() == base.origin()
            && url.path().starts_with(base.path())
            && url.username().is_empty()
            && url.password().is_none())
        .then_some(url)
    };
    let mut url = api_url(path, &base).ok_or_else(|| failed("Invalid Forgejo API path."))?;
    let client = crate::http_client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|_| failed("Forgejo API request failed."))?;
    let method = reqwest::Method::from_bytes(method.as_bytes()).unwrap_or(reqwest::Method::GET);
    let send = |target: url::Url| {
        let mut request = client
            .request(method.clone(), target.as_str())
            .header("Authorization", format!("token {token}"));
        if let Some(body) = &body {
            request = request
                .header("Content-Type", "application/json")
                .body(body.clone());
        }
        request.send()
    };
    let transport = |error: reqwest::Error| {
        if error.is_timeout() {
            failed("Forgejo API request timed out.")
        } else {
            failed("Forgejo API request failed.")
        }
    };
    let mut response = send(url.clone()).await.map_err(transport)?;
    // Forgejo redirects a renamed repository's API paths before running the handler, so the
    // same method and body are re-sent. The token never leaves the API base.
    for _ in 0..5 {
        let next = response
            .headers()
            .get("location")
            .and_then(|l| l.to_str().ok())
            .filter(|_| [301, 302, 307, 308].contains(&response.status().as_u16()))
            .and_then(|location| api_url(location, &url));
        let Some(next) = next else { break };
        url = next;
        response = send(url.clone()).await.map_err(transport)?;
    }
    let status = response.status().as_u16();
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let link = header("link");
    let total = header("x-total-count");
    let text = if status == 204 || status == 205 {
        String::new()
    } else {
        let bytes = response.bytes().await.map_err(transport)?;
        if bytes.len() > API_MAX_OUTPUT_BYTES {
            return Err(CliError::new(
                Some("invalid-response"),
                "Forgejo returned an oversized or invalid response.",
            ));
        }
        String::from_utf8(bytes.to_vec()).map_err(|_| {
            CliError::new(
                Some("invalid-response"),
                "Forgejo returned an oversized or invalid response.",
            )
        })?
    };
    if !(200..300).contains(&status) {
        let detail = if status == 404 {
            "Forgejo repository or pull request was not found.".to_owned()
        } else if text.is_empty() {
            format!(
                "Forgejo API request failed (HTTP {status}). Check this server's fj credentials and permissions."
            )
        } else {
            format!("Forgejo API request failed (HTTP {status}): {text}")
        };
        return Err(CliError::new(status_reason(status, false), detail));
    }
    let mut stderr = format!("HTTP/1.1 {status}\n");
    if let Some(link) = link {
        stderr.push_str(&format!("link: {link}\n"));
    }
    if let Some(total) = total {
        stderr.push_str(&format!("x-total-count: {total}\n"));
    }
    Ok(Output {
        exit_code: 0,
        stdout: text,
        stderr,
    })
}

fn status_reason(status: u16, signed_out: bool) -> Option<&'static str> {
    match status {
        401 => Some("authentication"),
        _ if signed_out => Some("authentication"),
        403 => Some("forbidden"),
        404 => Some("not-found"),
        429 => Some("rate-limit"),
        _ => None,
    }
}

/// The login a call goes through: `(command, login name, repository, base URL)`.
struct Resolved {
    command: &'static str,
    login: Login,
    repository: String,
    base_url: String,
}

/// `ForgejoCli.resolveTarget` for a tracker's call: the repository is the issue scope.
async fn resolve_target(
    cwd: &str,
    repository: &str,
    host: &str,
    host_only: bool,
) -> Result<Resolved, CliError> {
    static FETCH: OnceLock<Regex> = OnceLock::new();
    let named = (!repository.is_empty())
        .then(|| parse_remote(repository))
        .flatten();
    let mut remote_url = named.as_ref().map(|_| repository.to_owned());
    let mut remote = named.clone();
    if remote.is_none() && (repository.is_empty() || !host.is_empty()) {
        let args: &[&str] = if host.is_empty() {
            &["remote", "get-url", "origin"]
        } else {
            &["remote", "-v"]
        };
        let result = process::run(process::Run {
            operation: "ForgejoCli.remote",
            command: "git",
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            cwd,
            allow_non_zero_exit: true,
            ..Default::default()
        })
        .await
        .map_err(|error| CliError {
            reason: None,
            detail: "Could not resolve the Forgejo repository remote.".into(),
            cause: Some(error.as_defect()),
        })?;
        if host.is_empty() {
            remote_url = Some(result.stdout.trim().to_owned()).filter(|u| !u.is_empty());
        } else {
            let mut matching: Vec<String> = Vec::new();
            for line in result.stdout.split('\n') {
                let url = FETCH
                    .get_or_init(|| {
                        Regex::new(r"^\S+\s+(https?://\S+)\s+\(fetch\)(?:\s+\[[^\]]+\])?$")
                            .expect("valid")
                    })
                    .captures(line.trim())
                    .map(|c| c[1].to_owned());
                if let Some(url) = url
                    && parse_remote(&url).is_some_and(|r| r.host == host.to_lowercase())
                    && !matching.contains(&url)
                {
                    matching.push(url);
                }
            }
            let mut origins: Vec<String> = Vec::new();
            for url in &matching {
                if let Ok(parsed) = url::Url::parse(url) {
                    let origin = parsed.origin().ascii_serialization();
                    if !origins.contains(&origin) {
                        origins.push(origin);
                    }
                }
            }
            remote_url = if matching.len() == 1 {
                Some(matching[0].clone())
            } else if origins.len() == 1 {
                Some(origins[0].clone())
            } else {
                None
            };
        }
        remote = remote_url.as_deref().and_then(parse_remote);
    }
    if !host.is_empty()
        && !remote.as_ref().is_some_and(|r| r.ssh)
        && remote.as_ref().map(|r| r.host.as_str()) != Some(host.to_lowercase().as_str())
        && remote.as_ref().map(|r| r.hostname.as_str()) != Some(host.to_lowercase().as_str())
    {
        remote = Some(Remote {
            host: host.to_lowercase(),
            hostname: host.split(':').next().unwrap_or(host).to_owned(),
            ssh: false,
            path: remote.map(|r| r.path).unwrap_or_default(),
        });
    }
    // A repository URL names the host; the project's own remote decides the scheme.
    let scheme_source = if named.is_some() {
        None
    } else {
        remote_url.clone()
    };
    let scheme_remote_url = scheme_source.filter(|s| !parse_remote(s).is_some_and(|r| r.ssh));
    let fj_logins = list_fj_logins(cwd, scheme_remote_url.as_deref()).await?;
    let requested_host = (!host.is_empty()).then_some(host);
    let match_host_only =
        host_only || (!host.is_empty() && remote.as_ref().is_none_or(|r| r.path.is_empty()));
    let select = |logins: &[Login]| match &remote {
        Some(remote) => match_login(
            logins,
            remote,
            if remote.ssh { requested_host } else { None },
            match_host_only,
        ),
        None => {
            let urls: HashSet<&str> = logins.iter().map(|l| l.url.as_str()).collect();
            (urls.len() == 1)
                .then(|| {
                    logins
                        .iter()
                        .find(|l| l.default)
                        .or(logins.first())
                        .cloned()
                })
                .flatten()
        }
    };
    let mut login = select(&fj_logins);
    let mut command = "fj";
    if login.is_none()
        && fj_logins.iter().any(|item| {
            remote.as_ref().is_none_or(|remote| {
                match_login(
                    std::slice::from_ref(item),
                    remote,
                    if remote.ssh { requested_host } else { None },
                    match_host_only,
                )
                .is_some()
            })
        })
    {
        match execute("fj", cwd, &["version"], None, false, None).await {
            Ok(_) => {
                return Err(CliError::new(
                    Some("authentication"),
                    "Multiple fj logins match this repository. Specify its full server URL.",
                ));
            }
            Err(error) if error.reason != Some("missing-cli") => return Err(error),
            Err(_) => {}
        }
    }
    if let Some(found) = &login {
        match authenticate_fj(found).await {
            Ok(_) => {}
            Err(error) if error.reason == Some("missing-cli") => login = None,
            Err(error) => return Err(error),
        }
    }
    if login.is_none() {
        command = "gt";
        let ssh_remote = remote.as_ref().is_some_and(|r| r.ssh);
        let gt_logins = list_gt_logins(
            cwd,
            if ssh_remote {
                remote_url.as_deref()
            } else {
                None
            },
        )
        .await?;
        login = select(&gt_logins);
        if login.is_none() && remote.is_none() && !gt_logins.is_empty() {
            let answer = execute(
                "gt",
                cwd,
                &["config", "get", "default_host"],
                None,
                true,
                None,
            )
            .await?;
            let default_host = if answer.exit_code == 0 {
                answer.stdout.trim().to_owned()
            } else {
                String::new()
            };
            login = default_gt_login(&gt_logins, &default_host);
            if login.is_none() {
                return Err(CliError::new(Some("authentication"), NO_DEFAULT_GT_SERVER));
            }
        }
    }
    let Some(mut login) = login else {
        return Err(CliError::new(Some("authentication"), NO_LOGIN));
    };
    let base_url = login.url.trim_end_matches('/').to_owned();
    if host_only {
        return Ok(Resolved {
            command,
            login,
            repository: String::new(),
            base_url,
        });
    }
    let path = if !repository.is_empty() && named.is_none() {
        repository.to_owned()
    } else {
        named
            .as_ref()
            .or(remote.as_ref())
            .map(|r| r.path.clone())
            .unwrap_or_default()
    };
    let base_path = url::Url::parse(&login.url)
        .map(|u| u.path().trim_matches('/').to_owned())
        .unwrap_or_default();
    let relative = if !base_path.is_empty()
        && path.split('/').count() > 2
        && path.starts_with(&format!("{base_path}/"))
    {
        path[base_path.len() + 1..].to_owned()
    } else {
        path
    };
    static PULLS: OnceLock<Regex> = OnceLock::new();
    let repository_path = PULLS
        .get_or_init(|| Regex::new(r"/pulls/\d+.*$").expect("valid"))
        .replace(&relative, "")
        .into_owned();
    let repository_path = repository_path
        .strip_suffix(".git")
        .unwrap_or(&repository_path)
        .to_owned();
    if command == "fj" && !repository_path.contains('/') {
        login.user = fj_account(cwd, &login.url).await?;
    }
    let full = if repository_path.contains('/') {
        repository_path
    } else {
        format!("{}/{repository_path}", login.user)
    };
    static OWNER_NAME: OnceLock<Regex> = OnceLock::new();
    if !OWNER_NAME
        .get_or_init(|| Regex::new(r"^[^/\s]+/[^/\s]+$").expect("valid"))
        .is_match(&full)
    {
        return Err(CliError::new(
            None,
            "Specify a Forgejo repository as owner/repository or its full server URL.",
        ));
    }
    Ok(Resolved {
        command,
        login,
        repository: full,
        base_url,
    })
}

/// `defaultGtLogin`.
fn default_gt_login(logins: &[Login], default_host: &str) -> Option<Login> {
    let server = |url: &str| url.trim_end_matches('/').to_lowercase();
    let on_default: Vec<&Login> = logins
        .iter()
        .filter(|l| server(&l.url) == server(default_host))
        .collect();
    let candidates: Vec<&Login> = if on_default.is_empty() {
        logins.iter().collect()
    } else {
        on_default
    };
    let servers: HashSet<String> = candidates.iter().map(|l| server(&l.url)).collect();
    (servers.len() == 1)
        .then(|| {
            candidates
                .iter()
                .find(|l| l.default)
                .or(candidates.first())
                .map(|l| (*l).clone())
        })
        .flatten()
}

/// `ForgejoCli.getAccount`.
async fn fj_account(cwd: &str, base_url: &str) -> Result<String, CliError> {
    let logins = list_fj_logins(cwd, Some(base_url)).await?;
    let login = logins
        .iter()
        .find(|l| l.url.trim_end_matches('/') == base_url.trim_end_matches('/'))
        .ok_or_else(|| {
            CliError::new(
                Some("authentication"),
                "fj has no credentials for this server.",
            )
        })?;
    let token = authenticate_fj(login).await?;
    let current = request_fj(login.url.trim_end_matches('/'), &token, "user", "GET", None).await?;
    serde_json::from_str::<Value>(&current.stdout)
        .ok()
        .and_then(|v| v["login"].as_str().map(str::to_owned))
        .filter(|l| !l.trim().is_empty())
        .ok_or_else(|| {
            CliError::new(
                Some("invalid-response"),
                "Forgejo returned an invalid account response.",
            )
        })
}

fn repo_path(scope: &str) -> String {
    format!(
        "repos/{}",
        scope
            .split('/')
            .map(encode_uri_component)
            .collect::<Vec<_>>()
            .join("/")
    )
}

fn org_path(scope: &str) -> String {
    let parts: Vec<&str> = scope.split('/').collect();
    let owner = if parts.len() >= 2 {
        parts[parts.len() - 2]
    } else {
        ""
    };
    format!("orgs/{}", encode_uri_component(owner))
}

/// `ForgejoCli.api`.
async fn cli_api(
    cwd: &str,
    repository: &str,
    host: &str,
    path: &str,
    method: Option<&str>,
    body: Option<&Value>,
) -> Result<Output, CliError> {
    let trimmed_path = path.trim_start_matches('/');
    let resolved = resolve_target(
        cwd,
        repository,
        host,
        trimmed_path == "user" && method.is_none_or(|m| m == "GET"),
    )
    .await?;
    let stdin = body.map(Value::to_string);
    let mut path = trimmed_path.to_owned();
    if !repository.is_empty() && repository != resolved.repository {
        // Repository identities retain the server mount path; API routes do not.
        let prefix = repo_path(repository);
        if path == prefix
            || path.starts_with(&format!("{prefix}/"))
            || path.starts_with(&format!("{prefix}?"))
        {
            path = format!(
                "{}{}",
                repo_path(&resolved.repository),
                &path[prefix.len()..]
            );
        }
    }
    if resolved.command == "fj" {
        let token = read_keys()?
            .hosts
            .into_iter()
            .find(|(h, _)| *h == resolved.login.name)
            .map(|(_, t)| t)
            .ok_or_else(|| {
                CliError::new(
                    Some("authentication"),
                    "fj has no credentials for this server.",
                )
            })?;
        return request_fj(
            &resolved.base_url,
            &token,
            &path,
            method.unwrap_or("GET"),
            stdin,
        )
        .await;
    }
    let url = format!("{}/api/v1/{path}", resolved.base_url);
    let mut args = vec!["api", "--include", "--host", resolved.base_url.as_str()];
    if !resolved.login.name.is_empty() {
        args.extend(["--user", resolved.login.name.as_str()]);
    }
    args.extend(["--method", method.unwrap_or("GET")]);
    if body.is_some() {
        args.extend(["--input", "-"]);
    }
    args.push(&url);
    let result = execute("gt", cwd, &args, stdin, true, Some(API_MAX_OUTPUT_BYTES)).await?;
    static STATUS: OnceLock<Regex> = OnceLock::new();
    let status: u16 = STATUS
        .get_or_init(|| Regex::new(r"(?m)^HTTP/\S+ (\d{3})").expect("valid"))
        .captures(&result.stderr)
        .and_then(|c| c[1].parse().ok())
        .unwrap_or(0);
    // Exit code 4 without a response: gt holds no usable credential for this server.
    let signed_out = status == 0 && result.exit_code == 4;
    if status == 0 || !(200..300).contains(&status) || result.exit_code != 0 {
        let body = result.stdout.trim();
        let detail = if status == 401 || status == 403 || signed_out {
            "Forgejo denied access. Check this server's `gt auth status` credentials and permissions.".to_owned()
        } else if status == 404 {
            "Forgejo repository or pull request was not found.".to_owned()
        } else if status == 429 {
            "Forgejo API rate limit exceeded.".to_owned()
        } else if status == 0 {
            "Forgejo API request failed without an HTTP status.".to_owned()
        } else if status < 300 {
            format!("Forgejo CLI failed after the server answered (HTTP {status}).")
        } else if !body.is_empty() {
            format!("Forgejo API request failed (HTTP {status}): {body}")
        } else {
            format!("Forgejo API request failed (HTTP {status}).")
        };
        return Err(CliError::new(status_reason(status, signed_out), detail));
    }
    Ok(result)
}

// ----- decoding -----

fn opt<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    object.get(key).filter(|v| !v.is_null())
}

/// `Schema.optional(Schema.NullOr(Schema.String))`.
fn opt_str<'a>(object: &'a Map<String, Value>, key: &str) -> Option<Option<&'a str>> {
    match object.get(key) {
        None | Some(Value::Null) => Some(None),
        Some(Value::String(s)) => Some(Some(s)),
        Some(_) => None,
    }
}

/// `Schema.optional(Schema.Boolean)`.
fn opt_bool(object: &Map<String, Value>, key: &str) -> Option<Option<bool>> {
    match object.get(key) {
        None => Some(None),
        Some(Value::Bool(b)) => Some(Some(*b)),
        Some(_) => None,
    }
}

fn int(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| {
        value
            .as_f64()
            .filter(|f| f.fract() == 0.0)
            .map(|f| f as i64)
    })
}

fn req_int(object: &Map<String, Value>, key: &str) -> Option<i64> {
    int(object.get(key)?)
}

fn req_str<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    object.get(key)?.as_str()
}

/// `ForgejoUser`.
fn valid_user(value: &Value) -> bool {
    value.as_object().is_some_and(|o| {
        req_str(o, "login").is_some()
            && opt_str(o, "full_name").is_some()
            && opt_str(o, "avatar_url").is_some()
    })
}

/// `Schema.NullOr(ForgejoUser)` (required) or, with `optional`, also absent.
fn user_field<'a>(
    object: &'a Map<String, Value>,
    key: &str,
    optional: bool,
) -> Option<Option<&'a Value>> {
    match object.get(key) {
        None if optional => Some(None),
        None => None,
        Some(Value::Null) => Some(None),
        Some(user) if valid_user(user) => Some(Some(user)),
        Some(_) => None,
    }
}

/// `ForgejoLabel`.
fn valid_label(value: &Value) -> bool {
    value.as_object().is_some_and(|o| {
        req_int(o, "id").is_some()
            && req_str(o, "name").is_some()
            && opt_str(o, "color").is_some()
            && opt_str(o, "description").is_some()
    })
}

fn opt_array_of(object: &Map<String, Value>, key: &str, valid: fn(&Value) -> bool) -> bool {
    match object.get(key) {
        None | Some(Value::Null) => true,
        Some(Value::Array(rows)) => rows.iter().all(valid),
        Some(_) => false,
    }
}

fn valid_issue(value: &Value) -> bool {
    let Some(o) = value.as_object() else {
        return false;
    };
    req_int(o, "number").is_some()
        && req_str(o, "title").is_some()
        && opt_str(o, "body").is_some()
        && req_str(o, "html_url").is_some()
        && user_field(o, "user", false).is_some()
        && req_str(o, "state").is_some()
        && req_str(o, "created_at").is_some()
        && req_str(o, "updated_at").is_some()
        && opt_str(o, "closed_at").is_some()
        && opt_array_of(o, "assignees", valid_user)
        && opt_array_of(o, "labels", valid_label)
        && o.get("comments").is_none_or(|c| int(c).is_some())
        && opt_bool(o, "is_locked").is_some()
        && match o.get("pull_request") {
            None | Some(Value::Null) => true,
            Some(Value::Object(p)) => p.get("merged").is_some_and(Value::is_boolean),
            Some(_) => false,
        }
}

fn valid_comment(value: &Value) -> bool {
    value.as_object().is_some_and(|o| {
        req_int(o, "id").is_some()
            && req_str(o, "body").is_some()
            && user_field(o, "user", false).is_some()
            && req_str(o, "created_at").is_some()
            && opt_str(o, "updated_at").is_some()
            && o.get("html_url").is_none_or(Value::is_string)
    })
}

fn valid_reaction(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|o| req_str(o, "content").is_some() && user_field(o, "user", false).is_some())
}

fn valid_repository(value: &Value) -> bool {
    let Some(o) = value.as_object() else {
        return false;
    };
    let bools = [
        "archived",
        "allow_merge_commits",
        "allow_squash_merge",
        "allow_rebase",
        "allow_fast_forward_only_merge",
        "allow_rebase_update",
        "default_delete_branch_after_merge",
        "has_issues",
    ];
    req_str(o, "full_name").is_some()
        && match o.get("permissions") {
            None => true,
            Some(Value::Object(p)) => {
                p.get("push").is_some_and(Value::is_boolean)
                    && p.get("admin").is_some_and(Value::is_boolean)
            }
            Some(_) => false,
        }
        && bools.iter().all(|key| opt_bool(o, key).is_some())
        && matches!(
            o.get("external_tracker"),
            None | Some(Value::Null | Value::Object(_))
        )
}

fn valid_timeline_entry(value: &Value) -> bool {
    let Some(o) = value.as_object() else {
        return false;
    };
    req_int(o, "id").is_some()
        && req_str(o, "type").is_some()
        && opt_str(o, "body").is_some()
        && user_field(o, "user", true).is_some()
        && req_str(o, "created_at").is_some()
        && opt_str(o, "html_url").is_some()
        && user_field(o, "assignee", true).is_some()
        && opt_bool(o, "removed_assignee").is_some()
        && opt_str(o, "new_title").is_some()
        && o.get("label").is_none_or(|l| l.is_null() || valid_label(l))
        && match o.get("ref_issue") {
            None | Some(Value::Null) => true,
            Some(Value::Object(r)) => {
                req_int(r, "number").is_some()
                    && req_str(r, "html_url").is_some()
                    && match r.get("repository") {
                        None | Some(Value::Null) => true,
                        Some(Value::Object(repo)) => req_str(repo, "full_name").is_some(),
                        Some(_) => false,
                    }
                    && match r.get("pull_request") {
                        None | Some(Value::Null) => true,
                        Some(Value::Object(p)) => p.get("merged").is_some_and(Value::is_boolean),
                        Some(_) => false,
                    }
            }
            Some(_) => false,
        }
}

fn valid_template(value: &Value) -> bool {
    let Some(o) = value.as_object() else {
        return false;
    };
    let strings = |key: &str| match o.get(key) {
        None | Some(Value::Null) => true,
        Some(Value::Array(items)) => items.iter().all(Value::is_string),
        Some(_) => false,
    };
    req_str(o, "file_name").is_some()
        && ["name", "about", "title", "content"]
            .iter()
            .all(|key| opt_str(o, key).is_some())
        && strings("labels")
        && strings("assignees")
}

/// `forgejoActor`.
fn actor(user: Option<&Value>) -> Value {
    let Some(user) = user else {
        return Value::Null;
    };
    let login = user["login"].as_str().unwrap_or_default();
    if login.is_empty() {
        return Value::Null;
    }
    let or_null = |key: &str| {
        user[key]
            .as_str()
            .filter(|s| !s.is_empty())
            .map_or(Value::Null, |s| json!(s))
    };
    json!({"login": login, "name": or_null("full_name"), "avatarUrl": or_null("avatar_url")})
}

fn iso(text: &str) -> String {
    crate::time::normalize_iso(text)
}

/// `forgejoIssue`.
fn summary(issue: &Value) -> Value {
    let number = issue["number"].as_i64().unwrap_or_default();
    let closed_at = issue["closed_at"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map_or(Value::Null, |s| json!(iso(s)));
    json!({
        "key": number.to_string(),
        "displayKey": format!("#{number}"),
        "title": issue["title"],
        "url": issue["html_url"],
        "author": actor(issue.get("user").filter(|u| !u.is_null())),
        "state": if issue["state"] == "closed" { json!({"category": "closed", "name": "Closed"}) } else { json!({"category": "open", "name": "Open"}) },
        "createdAt": iso(issue["created_at"].as_str().unwrap_or_default()),
        "updatedAt": iso(issue["updated_at"].as_str().unwrap_or_default()),
        "closedAt": closed_at,
        "assignees": issue["assignees"].as_array().into_iter().flatten().map(|u| actor(Some(u))).filter(|a| !a.is_null()).collect::<Vec<_>>(),
        "labels": issue["labels"].as_array().into_iter().flatten().map(|l| json!({"name": l["name"], "color": l.get("color").cloned().unwrap_or(Value::Null)})).collect::<Vec<_>>(),
        "commentCount": issue["comments"].as_i64().unwrap_or(0).max(0),
    })
}

/// `forgejoIssueComment`.
fn comment_json(comment: &Value) -> Value {
    json!({
        "id": comment["id"].as_i64().unwrap_or_default().to_string(),
        "author": actor(comment.get("user").filter(|u| !u.is_null())),
        "body": comment["body"],
        "createdAt": iso(comment["created_at"].as_str().unwrap_or_default()),
        "url": comment["html_url"].as_str().filter(|s| !s.is_empty()).map_or(Value::Null, |s| json!(s)),
    })
}

/// `forgejoIssueEvent`.
fn event_json(entry: &Value) -> Option<Value> {
    let event = |kind: &str, detail: Option<String>| {
        json!({
            "id": entry["id"].as_i64().unwrap_or_default().to_string(),
            "kind": kind,
            "actor": actor(entry.get("user").filter(|u| !u.is_null())),
            "createdAt": iso(entry["created_at"].as_str().unwrap_or_default()),
            "detail": detail,
        })
    };
    let non_empty = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
    Some(match entry["type"].as_str()? {
        "close" => event("closed", None),
        "reopen" => event("reopened", None),
        "assignees" => event(
            if entry["removed_assignee"] == true {
                "unassigned"
            } else {
                "assigned"
            },
            non_empty(&entry["assignee"]["login"]),
        ),
        "change_title" => event("renamed", non_empty(&entry["new_title"])),
        // Forgejo writes `1` into the body of a labelling and nothing into a removal.
        "label" => event(
            if entry["body"] == "1" {
                "labeled"
            } else {
                "unlabeled"
            },
            non_empty(&entry["label"]["name"]),
        ),
        "issue_ref" | "commit_ref" | "comment_ref" | "pull_ref" => event(
            "referenced",
            entry["ref_issue"]["number"]
                .as_i64()
                .map(|n| format!("#{n}")),
        ),
        _ => return None,
    })
}

/// `forgejoReactions`.
fn reactions_json(reactions: &[Value], viewer: &str) -> Vec<Value> {
    REACTIONS
        .iter()
        .filter_map(|(content, emoji)| {
            let matching: Vec<&Value> = reactions
                .iter()
                .filter(|r| r["content"] == *emoji)
                .collect();
            if matching.is_empty() {
                return None;
            }
            let login = |r: &Value| r["user"]["login"].as_str().map(str::to_owned);
            Some(json!({
                "content": content,
                "count": matching.len(),
                "actors": matching.iter().filter_map(|r| login(r).filter(|l| !l.is_empty() && l != viewer)).collect::<Vec<_>>(),
                "viewerHasReacted": matching.iter().any(|r| login(r).as_deref() == Some(viewer)),
            }))
        })
        .collect()
}

// ----- the tracker -----

fn reason_for(error: &CliError) -> &'static str {
    match error.reason {
        Some("missing-cli" | "wrong-cli") => "missing-tool",
        Some("authentication") => "unauthenticated",
        Some("rate-limit") => "rate-limited",
        Some("not-found") => "not-found",
        _ => "failed",
    }
}

fn refused(operation: &str, detail: impl Into<String>) -> TrackerError {
    TrackerError::new(KIND, operation, "failed", detail)
}

/// `refused(operation, "Forgejo returned an invalid response.", decoded.failure)`.
fn invalid(operation: &str, raw: &str) -> TrackerError {
    let message = match serde_json::from_str::<Value>(raw) {
        Err(_) => "Expected a valid JSON string".to_owned(),
        Ok(Value::Object(object)) if object.contains_key("number") => issue_failure(&object),
        Ok(_) => "Expected array | null".to_owned(),
    };
    refused(operation, "Forgejo returned an invalid response.").with_cause(json!({
        "_id": "Cause",
        "reasons": [{"_tag": "Fail", "error": {"_tag": "SchemaError", "message": message}}],
    }))
}

/// The first schema issue Effect reports for a `ForgejoIssue` row: its leading scalar fields.
fn issue_failure(object: &Map<String, Value>) -> String {
    let fields: [(&str, bool); 7] = [
        ("number", true),
        ("title", false),
        ("html_url", false),
        ("user", false),
        ("state", false),
        ("created_at", false),
        ("updated_at", false),
    ];
    for (key, is_int) in fields {
        let at = format!("\n  at [\"{key}\"]");
        match object.get(key) {
            None => return format!("Missing key{at}"),
            Some(value) if is_int && int(value).is_none() => return format!("Expected number{at}"),
            Some(Value::Null) if key == "user" => {}
            Some(value) if key != "user" && !is_int && !value.is_string() => {
                return format!("Expected string{at}");
            }
            _ => {}
        }
    }
    "Expected array | null".to_owned()
}

fn not_found(operation: &str) -> TrackerError {
    TrackerError::new(
        KIND,
        operation,
        "not-found",
        "Forgejo could not find the requested issue.",
    )
}

/// A tracker failure that remembers whether Forgejo refused it as forbidden (`isNoOrg`).
struct Failure {
    error: TrackerError,
    forbidden: bool,
}

impl From<Failure> for TrackerError {
    fn from(failure: Failure) -> Self {
        failure.error
    }
}

async fn request(
    target: &Target,
    operation: &str,
    path: &str,
    method: Option<&str>,
    body: Option<&Value>,
) -> Result<Output, Failure> {
    cli_api(&target.cwd, &target.scope, &target.host, path, method, body)
        .await
        .map_err(|error| Failure {
            forbidden: error.reason == Some("forbidden"),
            error: TrackerError::new(KIND, operation, reason_for(&error), error.detail.clone())
                .with_cause(error.defect()),
        })
}

async fn read(
    target: &Target,
    operation: &str,
    path: &str,
    method: Option<&str>,
    body: Option<&Value>,
    valid: impl Fn(&Value) -> bool,
) -> TrackerResult<Value> {
    let result = request(target, operation, path, method, body).await?;
    match serde_json::from_str::<Value>(&result.stdout) {
        Ok(value) if valid(&value) => Ok(value),
        _ => Err(invalid(operation, &result.stdout)),
    }
}

fn nullable_array_of(valid: fn(&Value) -> bool) -> impl Fn(&Value) -> bool {
    move |value: &Value| {
        value.is_null() || value.as_array().is_some_and(|rows| rows.iter().all(valid))
    }
}

async fn read_array(
    target: &Target,
    operation: &str,
    path: &str,
    valid: fn(&Value) -> bool,
) -> TrackerResult<Vec<Value>> {
    let value = read(
        target,
        operation,
        path,
        None,
        None,
        nullable_array_of(valid),
    )
    .await?;
    Ok(value.as_array().cloned().unwrap_or_default())
}

struct Page {
    rows: Vec<Value>,
    next_cursor: Option<String>,
}

/// One page of a listing, and whether another page follows.
async fn read_page(
    target: &Target,
    operation: &str,
    path: &str,
    page: usize,
    valid: fn(&Value) -> bool,
    seen: Option<usize>,
    assume_more_without_link: bool,
) -> Result<Page, Failure> {
    static LINK: OnceLock<Regex> = OnceLock::new();
    static NEXT: OnceLock<Regex> = OnceLock::new();
    static TOTAL: OnceLock<Regex> = OnceLock::new();
    let seen = seen.unwrap_or((page - 1) * PAGE_SIZE);
    let separator = if path.contains('?') { '&' } else { '?' };
    let result = request(
        target,
        operation,
        &format!("{path}{separator}limit={PAGE_SIZE}&page={page}"),
        None,
        None,
    )
    .await?;
    let rows = match serde_json::from_str::<Value>(&result.stdout) {
        Ok(value) if nullable_array_of(valid)(&value) => {
            value.as_array().cloned().unwrap_or_default()
        }
        _ => {
            return Err(Failure {
                error: invalid(operation, &result.stdout),
                forbidden: false,
            });
        }
    };
    let links = LINK
        .get_or_init(|| Regex::new(r"(?im)^link:\s*(.*)$").expect("valid"))
        .captures(&result.stderr)
        .map(|c| c[1].to_owned());
    let total = TOTAL
        .get_or_init(|| Regex::new(r"(?im)^x-total-count:\s*(\d+)\s*$").expect("valid"))
        .captures(&result.stderr)
        .and_then(|c| c[1].parse::<usize>().ok());
    let more = !rows.is_empty()
        && match links {
            Some(links) => NEXT
                .get_or_init(|| Regex::new(r#"(?i)rel="?next"?"#).expect("valid"))
                .is_match(&links),
            None => {
                assume_more_without_link
                    || total.map_or(rows.len() >= PAGE_SIZE, |t| seen + rows.len() < t)
            }
        };
    Ok(Page {
        rows,
        next_cursor: more.then(|| (page + 1).to_string()),
    })
}

/// A personal owner answers 404 and a token without the organization scope 403: no org labels.
async fn org_labels_page(
    target: &Target,
    operation: &str,
    page: usize,
    seen: usize,
) -> TrackerResult<Page> {
    match read_page(
        target,
        operation,
        &format!("{}/labels", org_path(&target.scope)),
        page,
        valid_label,
        Some(seen),
        false,
    )
    .await
    {
        Ok(page) => Ok(page),
        Err(failure) if failure.error.reason == "not-found" || failure.forbidden => Ok(Page {
            rows: Vec::new(),
            next_cursor: None,
        }),
        Err(failure) => Err(failure.error),
    }
}

async fn get_viewer_login(target: &Target, operation: &str) -> TrackerResult<String> {
    let viewer_target = Target {
        scope: String::new(),
        ..target.clone()
    };
    let user = read(&viewer_target, operation, "user", None, None, valid_user).await?;
    Ok(user["login"].as_str().unwrap_or_default().to_owned())
}

async fn get_repository(target: &Target, operation: &str) -> TrackerResult<Value> {
    read(
        target,
        operation,
        &repo_path(&target.scope),
        None,
        None,
        valid_repository,
    )
    .await
}

fn issue_target(target: &Target, operation: &str) -> TrackerResult<(i64, String)> {
    let key = &target.key;
    if key.is_empty() || key.starts_with('0') || !key.bytes().all(|b| b.is_ascii_digit()) {
        return Err(not_found(operation));
    }
    let number: i64 = key.parse().map_err(|_| not_found(operation))?;
    Ok((
        number,
        format!("{}/issues/{number}", repo_path(&target.scope)),
    ))
}

/// The issues API answers for a pull request's number too; that is not an issue here.
async fn read_issue(target: &Target, operation: &str, path: &str) -> TrackerResult<Value> {
    let issue = read(target, operation, path, None, None, valid_issue).await?;
    if issue.get("pull_request").is_some_and(|p| !p.is_null()) {
        return Err(not_found(operation));
    }
    Ok(issue)
}

async fn read_every_page(
    target: &Target,
    operation: &str,
    path: &str,
    valid: fn(&Value) -> bool,
) -> TrackerResult<Vec<Value>> {
    let mut rows = Vec::new();
    for page in 1..=MAX_PAGES {
        // Forgejo /timeline omits Link and sets X-Total-Count to the page length.
        let next = read_page(target, operation, path, page, valid, None, true).await?;
        rows.extend(next.rows);
        if next.next_cursor.is_none() {
            break;
        }
    }
    Ok(rows)
}

/// Names resolve to repository labels first, then org labels; an unknown name refuses the write.
async fn label_ids(target: &Target, operation: &str, names: &[String]) -> TrackerResult<Vec<i64>> {
    let wanted: HashSet<&String> = names.iter().collect();
    let mut ids: Vec<(String, i64)> = Vec::new();
    let mut seen = 0;
    let mut page = 1;
    while ids.len() < wanted.len() && page <= MAX_PAGES {
        let next = read_page(
            target,
            operation,
            &format!("{}/labels", repo_path(&target.scope)),
            page,
            valid_label,
            Some(seen),
            false,
        )
        .await?;
        seen += next.rows.len();
        for label in &next.rows {
            let name = label["name"].as_str().unwrap_or_default();
            if names.iter().any(|n| n == name) {
                let id = label["id"].as_i64().unwrap_or_default();
                match ids.iter_mut().find(|(n, _)| n == name) {
                    Some(entry) => entry.1 = id,
                    None => ids.push((name.to_owned(), id)),
                }
            }
        }
        if next.next_cursor.is_none() {
            break;
        }
        page += 1;
    }
    seen = 0;
    page = 1;
    while ids.len() < wanted.len() && page <= MAX_PAGES {
        let next = org_labels_page(target, operation, page, seen).await?;
        seen += next.rows.len();
        for label in &next.rows {
            let name = label["name"].as_str().unwrap_or_default();
            if names.iter().any(|n| n == name) && !ids.iter().any(|(n, _)| n == name) {
                ids.push((name.to_owned(), label["id"].as_i64().unwrap_or_default()));
            }
        }
        if next.next_cursor.is_none() {
            break;
        }
        page += 1;
    }
    if names.iter().any(|name| !ids.iter().any(|(n, _)| n == name)) {
        return Err(refused(
            operation,
            "Forgejo found no label by one of the names given.",
        ));
    }
    Ok(ids.into_iter().map(|(_, id)| id).collect())
}

/// A comments cursor is `<epoch ms>.<id>` of the oldest comment a page showed.
#[derive(Clone, Copy)]
struct CommentKey {
    at: i64,
    id: i64,
}

fn comment_key(comment: &Value) -> CommentKey {
    CommentKey {
        at: crate::time::parse_iso(comment["created_at"].as_str().unwrap_or_default()).unwrap_or(0),
        id: comment["id"].as_i64().unwrap_or_default(),
    }
}

fn is_before(a: CommentKey, b: CommentKey) -> bool {
    a.at < b.at || (a.at == b.at && a.id < b.id)
}

fn parse_comments_cursor(cursor: &str) -> Option<CommentKey> {
    static CURSOR: OnceLock<Regex> = OnceLock::new();
    let caps = CURSOR
        .get_or_init(|| Regex::new(r"^(0|-?[1-9]\d{0,15})\.([1-9]\d{0,15})$").expect("valid"))
        .captures(cursor)?;
    let at: i64 = caps[1].parse().ok()?;
    let id: i64 = caps[2].parse().ok()?;
    const SAFE: i64 = 9_007_199_254_740_991;
    (at.abs() <= SAFE && id <= SAFE).then_some(CommentKey { at, id })
}

/// `/comments` takes no page and answers with every comment, oldest first; pages are cut here.
async fn comments_page(
    target: &Target,
    operation: &str,
    path: &str,
    before: Option<CommentKey>,
    viewer: &str,
) -> TrackerResult<(Vec<Value>, Option<String>)> {
    let rows = read_array(
        target,
        operation,
        &format!("{path}/comments"),
        valid_comment,
    )
    .await?;
    let earlier: Vec<&Value> = match before {
        None => rows.iter().collect(),
        Some(before) => match rows
            .iter()
            .position(|r| r["id"].as_i64() == Some(before.id))
        {
            Some(boundary) => rows[..boundary].iter().collect(),
            None => rows
                .iter()
                .filter(|r| is_before(comment_key(r), before))
                .collect(),
        },
    };
    let selected = &earlier[earlier.len().saturating_sub(PAGE_SIZE)..];
    let next_cursor = selected
        .first()
        .filter(|_| earlier.len() > selected.len())
        .map(|oldest| {
            let key = comment_key(oldest);
            format!("{}.{}", key.at, key.id)
        });
    let reads = selected.iter().map(|comment| async move {
        let id = comment["id"].as_i64().unwrap_or_default();
        let reactions = read_array(
            target,
            operation,
            &format!(
                "{}/issues/comments/{id}/reactions",
                repo_path(&target.scope)
            ),
            valid_reaction,
        )
        .await?;
        let mut json = comment_json(comment);
        json["reactions"] = json!(reactions_json(&reactions, viewer));
        Ok::<_, TrackerError>(json)
    });
    let comments = futures_util::future::try_join_all(reads).await?;
    Ok((comments, next_cursor))
}

/// Pull requests the timeline shows citing this issue, each read once for its state.
async fn linked_pull_requests(target: &Target, timeline: &[Value]) -> TrackerResult<Vec<Value>> {
    let mut cited: Vec<(String, (String, i64))> = Vec::new();
    for entry in timeline {
        let reference = &entry["ref_issue"];
        if entry["type"] != "pull_ref"
            || reference.is_null()
            || reference.get("pull_request").is_none_or(Value::is_null)
        {
            continue;
        }
        let named = reference["repository"]["full_name"].as_str();
        // The scope may carry the server's mount path in front of the same repository.
        let repository = match named {
            None => target.scope.clone(),
            Some(named) if target.scope.ends_with(&format!("/{named}")) => target.scope.clone(),
            Some(named) => named.to_owned(),
        };
        let number = reference["number"].as_i64().unwrap_or_default();
        let key = format!("{repository}#{number}");
        match cited.iter_mut().find(|(k, _)| *k == key) {
            Some(entry) => entry.1 = (repository, number),
            None => cited.push((key, (repository, number))),
        }
    }
    let reads = cited.into_iter().map(|(_, (repository, number))| async move {
        let pull = read(
            target,
            "getIssue",
            &format!("{}/pulls/{number}", repo_path(&repository)),
            None,
            None,
            |v| {
                v.as_object().is_some_and(|o| {
                    req_int(o, "number").is_some()
                        && req_str(o, "title").is_some()
                        && req_str(o, "html_url").is_some()
                        && req_str(o, "state").is_some()
                        && o.get("merged").is_some_and(Value::is_boolean)
                        && opt_bool(o, "draft").is_some()
                })
            },
        )
        .await;
        match pull {
            Ok(pull) => Ok(Some(json!({
                "repository": repository,
                "number": pull["number"],
                "title": pull["title"],
                "url": pull["html_url"],
                "state": if pull["merged"] == true { "merged" } else if pull["state"] == "closed" { "closed" } else { "open" },
                "isDraft": pull["draft"].as_bool().unwrap_or(false),
                // Forgejo's timeline cites the pull request without saying whether it closes it.
                "closesIssue": false,
            }))),
            Err(error) if error.reason == "not-found" => Ok(None),
            Err(error) => Err(error),
        }
    });
    Ok(futures_util::future::try_join_all(reads)
        .await?
        .into_iter()
        .flatten()
        .collect())
}

/// What the signed-in account may do on this issue.
fn permissions(repository: &Value, issue: &Value, viewer: &str) -> Value {
    let active = repository["archived"] != true;
    let can_write = repository["permissions"]["push"] == true;
    let can_edit = can_write || issue["user"]["login"].as_str() == Some(viewer);
    json!({
        "setState": active && can_edit,
        "comment": active && (issue["is_locked"] != true || can_write),
        "edit": active && can_edit,
        "labels": active && can_write,
        "assignees": active && can_write,
    })
}

pub async fn get_viewer(_api: &Api, target: &Target) -> TrackerResult<String> {
    get_viewer_login(target, "getViewer").await
}

/// `URLSearchParams.set`: replaces the value in place, or appends.
fn set_param(params: &mut Vec<(&'static str, String)>, key: &'static str, value: String) {
    match params.iter_mut().find(|(k, _)| *k == key) {
        Some(entry) => entry.1 = value,
        None => params.push((key, value)),
    }
}

pub async fn list_issues(_api: &Api, target: &Target, input: &ListInput) -> TrackerResult {
    static CURSOR: OnceLock<Regex> = OnceLock::new();
    let cursor = match &input.cursor {
        None => Some((1, 0)),
        Some(cursor) => CURSOR
            .get_or_init(|| Regex::new(r"^([1-9]\d{0,6})(?::(\d{1,9}))?$").expect("valid"))
            .captures(cursor)
            .map(|c| {
                let page: usize = c[1].parse().unwrap_or(1);
                let seen = c
                    .get(2)
                    .map_or((page - 1) * PAGE_SIZE, |s| s.as_str().parse().unwrap_or(0));
                (page, seen)
            }),
    };
    let Some((page, seen)) = cursor else {
        return Err(refused(
            "listIssues",
            "The cursor was not one Forgejo handed out.",
        ));
    };
    let viewer = input.viewer.clone().unwrap_or_default();
    let mut params: Vec<(&'static str, String)> = vec![
        ("type", "issues".into()),
        ("state", input.state.clone()),
        (
            "sort",
            if input.sort == "created" {
                "latest"
            } else {
                "recentupdate"
            }
            .into(),
        ),
    ];
    if !input.labels.is_empty() {
        set_param(&mut params, "labels", input.labels.join(","));
    }
    let text = input.query.as_deref().map(str::trim).unwrap_or_default();
    if !text.is_empty() {
        set_param(&mut params, "q", text.to_owned());
    }
    match input.involvement.as_str() {
        "assigned" => set_param(&mut params, "assigned_by", viewer.clone()),
        "authored" => set_param(&mut params, "created_by", viewer.clone()),
        "mentioned" => set_param(&mut params, "mentioned_by", viewer.clone()),
        _ => {}
    }
    if let Some(assignee) = &input.assignee {
        set_param(&mut params, "assigned_by", assignee.clone());
    }
    let also_assigned_to = (input.involvement == "assigned" && input.assignee.is_some())
        .then(|| viewer.to_lowercase());
    let query = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(params.iter().map(|(k, v)| (*k, v.as_str())))
        .finish();
    let listed = read_page(
        target,
        "listIssues",
        &format!("{}/issues?{query}", repo_path(&target.scope)),
        page,
        valid_issue,
        Some(seen),
        false,
    )
    .await;
    let Page { rows, next_cursor } = match listed {
        Ok(page) => page,
        // A repository whose issues live elsewhere answers 404 for its issue listing.
        Err(failure) if failure.error.reason == "not-found" => {
            let repository = get_repository(target, "listIssues")
                .await
                .map_err(|_| failure.error.clone())?;
            if repository["has_issues"] == false
                || repository
                    .get("external_tracker")
                    .is_some_and(|t| !t.is_null())
            {
                Page {
                    rows: Vec::new(),
                    next_cursor: None,
                }
            } else {
                return Err(failure.error);
            }
        }
        Err(failure) => return Err(failure.error),
    };
    let items: Vec<Value> = rows
        .iter()
        .filter(|issue| issue.get("pull_request").is_none_or(Value::is_null))
        .map(summary)
        // Forgejo documents `labels` as matching any of them; every one is what was asked.
        .filter(|issue| {
            input.labels.iter().all(|label| {
                issue["labels"]
                    .as_array()
                    .is_some_and(|carried| carried.iter().any(|c| c["name"] == *label))
            }) && also_assigned_to.as_ref().is_none_or(|login| {
                issue["assignees"].as_array().is_some_and(|assignees| {
                    assignees
                        .iter()
                        .any(|a| a["login"].as_str().unwrap_or_default().to_lowercase() == *login)
                })
            })
        })
        .collect();
    Ok(json!({
        "items": items,
        "nextCursor": next_cursor.map(|next| format!("{next}:{}", seen + rows.len())),
    }))
}

/// `Effect.all(tasks, { concurrency: limit })`: started in order, at most `limit` at a time; a
/// failure starts nothing more, and the lowest-index failure is the one reported.
async fn all_limited<'a, T>(
    tasks: Vec<futures_util::future::BoxFuture<'a, TrackerResult<T>>>,
    limit: usize,
) -> TrackerResult<Vec<T>> {
    use futures_util::stream::{FuturesUnordered, StreamExt};
    let total = tasks.len();
    let mut pending = tasks.into_iter().enumerate();
    let mut running = FuturesUnordered::new();
    let mut running_indexes = std::collections::BTreeSet::new();
    let mut results: Vec<Option<T>> = (0..total).map(|_| None).collect();
    let mut failure: Option<(usize, TrackerError)> = None;
    for _ in 0..limit {
        if let Some((index, task)) = pending.next() {
            running_indexes.insert(index);
            running.push(indexed(index, task));
        }
    }
    while let Some((index, result)) = running.next().await {
        running_indexes.remove(&index);
        match result {
            Ok(value) => {
                results[index] = Some(value);
                if failure.is_none()
                    && let Some((next, task)) = pending.next()
                {
                    running_indexes.insert(next);
                    running.push(indexed(next, task));
                }
            }
            Err(error) => {
                if failure.as_ref().is_none_or(|(at, _)| index < *at) {
                    failure = Some((index, error));
                }
            }
        }
        if let Some((at, _)) = &failure
            && running_indexes.range(..*at).next().is_none()
        {
            break;
        }
    }
    if let Some((_, error)) = failure {
        return Err(error);
    }
    Ok(results
        .into_iter()
        .map(|r| r.expect("every task finished"))
        .collect())
}

async fn indexed<T>(
    index: usize,
    task: futures_util::future::BoxFuture<'_, TrackerResult<T>>,
) -> (usize, TrackerResult<T>) {
    (index, task.await)
}

pub async fn get_issue(_api: &Api, target: &Target) -> TrackerResult {
    let (_, path) = issue_target(target, "getIssue")?;
    let timeline_path = format!("{path}/timeline");
    let reactions_path = format!("{path}/reactions");
    let mut reads = all_limited(
        vec![
            Box::pin(read_issue(target, "getIssue", &path)),
            Box::pin(get_repository(target, "getIssue")),
            Box::pin(async {
                get_viewer_login(target, "getIssue")
                    .await
                    .map(Value::String)
            }),
            Box::pin(async {
                read_every_page(target, "getIssue", &timeline_path, valid_timeline_entry)
                    .await
                    .map(Value::Array)
            }),
            Box::pin(async {
                read_array(target, "getIssue", &reactions_path, valid_reaction)
                    .await
                    .map(Value::Array)
            }),
        ],
        3,
    )
    .await?
    .into_iter();
    let mut next = || reads.next().unwrap_or_default();
    let (issue, repository) = (next(), next());
    let viewer = next().as_str().unwrap_or_default().to_owned();
    let timeline = next().as_array().cloned().unwrap_or_default();
    let reactions = next().as_array().cloned().unwrap_or_default();
    let number = issue["number"].as_i64().unwrap_or_default();
    let (comments, comments_cursor) = comments_page(
        target,
        "getIssue",
        &format!("{}/issues/{number}", repo_path(&target.scope)),
        None,
        &viewer,
    )
    .await?;
    let links = linked_pull_requests(target, &timeline).await?;
    let mut detail = summary(&issue);
    detail["body"] = json!(issue["body"].as_str().unwrap_or_default());
    detail["viewer"] = json!(viewer);
    detail["viewerPermissions"] = permissions(&repository, &issue, &viewer);
    detail["states"] = issue_states();
    detail["reactions"] = json!(reactions_json(&reactions, &viewer));
    detail["comments"] = json!(comments);
    detail["commentsCursor"] = json!(comments_cursor);
    detail["events"] = json!(timeline.iter().filter_map(event_json).collect::<Vec<_>>());
    detail["linkedPullRequests"] = json!(links);
    Ok(detail)
}

pub async fn get_comments(_api: &Api, target: &Target, cursor: &str) -> TrackerResult {
    let Some(before) = parse_comments_cursor(cursor) else {
        return Err(refused(
            "getComments",
            "The cursor was not one Forgejo handed out.",
        ));
    };
    let (_, path) = issue_target(target, "getComments")?;
    let viewer = get_viewer_login(target, "getComments").await?;
    let (comments, next_cursor) =
        comments_page(target, "getComments", &path, Some(before), &viewer).await?;
    Ok(json!({"comments": comments, "nextCursor": next_cursor}))
}

pub async fn create(
    _api: &Api,
    target: &Target,
    title: &str,
    body: &str,
    labels: &[String],
    assignees: &[String],
) -> TrackerResult {
    let ids = label_ids(target, "create", labels).await?;
    let issue = read(
        target,
        "create",
        &format!("{}/issues", repo_path(&target.scope)),
        Some("POST"),
        Some(&json!({"title": title, "body": body, "labels": ids, "assignees": assignees})),
        valid_issue,
    )
    .await?;
    let number = issue["number"].as_i64().unwrap_or_default();
    Ok(
        json!({"key": number.to_string(), "displayKey": format!("#{number}"), "url": issue["html_url"]}),
    )
}

async fn write(
    target: &Target,
    operation: &str,
    path: &str,
    method: &str,
    body: &Value,
) -> TrackerResult<()> {
    request(target, operation, path, Some(method), Some(body))
        .await
        .map(|_| ())
        .map_err(Into::into)
}

pub async fn comment(_api: &Api, target: &Target, body: &str) -> TrackerResult<()> {
    let (_, path) = issue_target(target, "comment")?;
    write(
        target,
        "comment",
        &format!("{path}/comments"),
        "POST",
        &json!({"body": body}),
    )
    .await
}

pub async fn update(_api: &Api, target: &Target, input: &UpdateInput) -> TrackerResult<()> {
    let (_, path) = issue_target(target, "update")?;
    // Resolved before anything is written, so an unknown label changes nothing.
    let labels = match &input.labels {
        None => None,
        Some(labels) => Some(label_ids(target, "update", labels).await?),
    };
    if input.title.is_some() || input.body.is_some() || input.assignees.is_some() {
        let mut body = Map::new();
        if let Some(title) = &input.title {
            body.insert("title".into(), json!(title));
        }
        if let Some(text) = &input.body {
            body.insert("body".into(), json!(text));
        }
        if let Some(assignees) = &input.assignees {
            body.insert("assignees".into(), json!(assignees));
        }
        write(target, "update", &path, "PATCH", &Value::Object(body)).await?;
    }
    if let Some(labels) = labels {
        write(
            target,
            "update",
            &format!("{path}/labels"),
            "PUT",
            &json!({"labels": labels}),
        )
        .await?;
    }
    Ok(())
}

pub async fn set_state(_api: &Api, target: &Target, state: &str) -> TrackerResult<()> {
    let category = match state {
        "Open" => "open",
        "Closed" => "closed",
        _ => {
            return Err(refused(
                "setState",
                format!("A Forgejo issue has no \"{state}\" state."),
            ));
        }
    };
    let (_, path) = issue_target(target, "setState")?;
    write(
        target,
        "setState",
        &path,
        "PATCH",
        &json!({"state": category}),
    )
    .await
}

pub async fn set_reaction(
    _api: &Api,
    target: &Target,
    subject_id: Option<&str>,
    content: &str,
    reacted: bool,
) -> TrackerResult<()> {
    let (_, path) = issue_target(target, "setReaction")?;
    let numeric =
        |id: &str| !id.is_empty() && !id.starts_with('0') && id.bytes().all(|b| b.is_ascii_digit());
    if subject_id.is_some_and(|id| !numeric(id)) {
        return Err(refused(
            "setReaction",
            "The comment id names no Forgejo comment.",
        ));
    }
    let emoji = REACTIONS
        .iter()
        .find(|(c, _)| *c == content)
        .map_or("", |(_, e)| e);
    let subject = match subject_id {
        None => format!("{path}/reactions"),
        Some(id) => format!(
            "{}/issues/comments/{id}/reactions",
            repo_path(&target.scope)
        ),
    };
    write(
        target,
        "setReaction",
        &subject,
        if reacted { "POST" } else { "DELETE" },
        &json!({"content": emoji}),
    )
    .await
}

pub async fn list_templates(_api: &Api, target: &Target) -> TrackerResult {
    let templates_path = format!("{}/issue_templates", repo_path(&target.scope));
    let templates = read_array(target, "listTemplates", &templates_path, valid_template);
    // A repository with no config leaves the blank issue where Forgejo puts it.
    let config = async {
        match read(
            target,
            "listTemplates",
            &format!("{}/issue_config", repo_path(&target.scope)),
            None,
            None,
            |v| {
                v.as_object()
                    .is_some_and(|o| opt_bool(o, "blank_issues_enabled").is_some())
            },
        )
        .await
        {
            Ok(config) => Ok(config["blank_issues_enabled"] != false),
            Err(error) if matches!(error.reason, "not-found" | "failed") => Ok(true),
            Err(error) => Err(error),
        }
    };
    let (templates, blank) = tokio::try_join!(templates, config)?;
    static MD: OnceLock<Regex> = OnceLock::new();
    let templates: Vec<Value> = templates
        .iter()
        .filter_map(|template| {
            let key = template["file_name"].as_str()?.trim();
            if key.is_empty()
                || !MD
                    .get_or_init(|| Regex::new(r"(?i)\.md$").expect("valid"))
                    .is_match(key)
            {
                return None;
            }
            let text = |field: &str| template[field].as_str().unwrap_or_default().to_owned();
            let name = template["name"]
                .as_str()
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .unwrap_or(key);
            Some(json!({
                "key": key,
                "name": name,
                "about": text("about"),
                "title": text("title"),
                "body": text("content"),
                "labels": template["labels"].as_array().cloned().unwrap_or_default(),
                "assignees": template["assignees"].as_array().cloned().unwrap_or_default(),
            }))
        })
        .collect();
    Ok(json!({"templates": templates, "blankIssuesEnabled": blank}))
}

pub async fn list_candidates(_api: &Api, target: &Target) -> TrackerResult {
    let repo = async {
        read_page(
            target,
            "listCandidates",
            &format!("{}/labels", repo_path(&target.scope)),
            1,
            valid_label,
            None,
            false,
        )
        .await
        .map_err(TrackerError::from)
    };
    let assignees_path = format!("{}/assignees", repo_path(&target.scope));
    let (repo, org, assignees) = tokio::try_join!(
        repo,
        org_labels_page(target, "listCandidates", 1, 0),
        read_array(target, "listCandidates", &assignees_path, valid_user),
    )?;
    let mut names = HashSet::new();
    let labels: Vec<Value> = repo
        .rows
        .iter()
        .chain(&org.rows)
        .filter(|label| names.insert(label["name"].as_str().unwrap_or_default().to_owned()))
        .map(|label| {
            json!({
                "name": label["name"],
                "color": opt(label.as_object().expect("validated"), "color").cloned().unwrap_or(Value::Null),
                "description": opt(label.as_object().expect("validated"), "description").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    let assignees: Vec<Value> = assignees
        .iter()
        .filter_map(|user| {
            let mut actor = actor(Some(user));
            if actor.is_null() {
                return None;
            }
            actor["id"] = actor["login"].clone();
            Some(actor)
        })
        .collect();
    Ok(json!({
        "labels": labels,
        "assignees": assignees,
        "truncated": repo.next_cursor.is_some() || org.next_cursor.is_some(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_remotes_like_node() {
        let remote = parse_remote("https://codeberg.org/acme/widgets.git").expect("url");
        assert_eq!(
            (remote.host.as_str(), remote.path.as_str(), remote.ssh),
            ("codeberg.org", "acme/widgets", false)
        );
        let scp = parse_remote("git@codeberg.org:acme/widgets.git").expect("scp");
        assert_eq!(
            (scp.host.as_str(), scp.path.as_str(), scp.ssh),
            ("codeberg.org", "acme/widgets", true)
        );
        assert!(parse_remote("acme/widgets").is_none());
    }
}
