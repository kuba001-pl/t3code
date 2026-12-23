//! `RepositoryIdentityResolver`: the repository a checkout's git remotes name.
//!
//! Gap: only GitHub refines an identity by its login. A self-hosted GitLab or Forgejo whose
//! hostname names neither stays `unknown`, and a Forgejo identity carries no `webUrl`.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use serde_json::{Map, Value, json};

use super::kinds;
use super::remote::{
    canonical_repository_path, is_ssh_remote_url, normalize_git_remote_url, parse_git_remote_host,
    parse_git_remote_repository,
};
use crate::host::settings::SettingsStore;
use crate::vcs::driver::{self, Opts};
use crate::vcs::process;

const POSITIVE_TTL_MS: i64 = 15 * 60 * 1000;
const NEGATIVE_TTL_MS: i64 = 60 * 1000;

type Held = HashMap<String, (i64, Option<Value>)>;

fn cache() -> &'static Mutex<Held> {
    static CACHE: OnceLock<Mutex<Held>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// The settings whose GitHub hosts `refine` reads; set once when the server starts.
static SETTINGS: OnceLock<SettingsStore> = OnceLock::new();

pub fn use_settings(settings: SettingsStore) {
    let _ = SETTINGS.set(settings);
}

/// `withoutRemoteUrlCredentials`.
pub fn without_credentials(url: &str) -> String {
    let trimmed = url.trim_start();
    if let Some(sep) = trimmed.find("::") {
        let scheme = &trimmed[..sep];
        if is_scheme(scheme) {
            return format!(
                "{}{}",
                &trimmed[..sep + 2],
                without_credentials(&trimmed[sep + 2..])
            );
        }
    }
    let Some(sep) = trimmed.find("://") else {
        return trimmed.to_owned();
    };
    if !is_scheme(&trimmed[..sep]) {
        return trimmed.to_owned();
    }
    let scheme = &trimmed[..sep + 3];
    let rest = &trimmed[sep + 3..];
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let (login, host) = match authority.rfind('@') {
        Some(at) => (Some(&authority[..at]), &authority[at + 1..]),
        None => (None, authority),
    };
    let address = format!("{host}{path}");
    let ssh = matches!(scheme, "ssh://" | "git+ssh://" | "ssh+git://");
    if !ssh {
        // `address.replace(/\?[^#]*/, "")`: the first query, up to a fragment.
        return match address.find('?') {
            None => format!("{scheme}{address}"),
            Some(q) => {
                let end = address[q..].find('#').map_or(address.len(), |h| q + h);
                format!("{scheme}{}{}", &address[..q], &address[end..])
            }
        };
    }
    let user = login.and_then(|l| l.split(':').next()).unwrap_or("");
    if user.is_empty() {
        format!("{scheme}{address}")
    } else {
        format!("{scheme}{user}@{address}")
    }
}

fn is_scheme(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
}

fn has_scheme(url: &str) -> bool {
    url.find("://").is_some_and(|i| is_scheme(&url[..i]))
}

fn is_local_remote_url(url: &str) -> bool {
    if url.len() >= 5 && url[..5].eq_ignore_ascii_case("file:") {
        return true;
    }
    if has_scheme(url) {
        return false;
    }
    let bytes = url.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
    {
        return true;
    }
    let colon = url.find(':');
    let slash = url.find(['/', '\\']);
    match (colon, slash) {
        (None, _) => true,
        (Some(c), Some(s)) => s < c,
        _ => false,
    }
}

fn is_instead_of_shorthand(url: &str) -> bool {
    !has_scheme(url) && parse_git_remote_host(url).is_some_and(|r| !r.hostname.contains('.'))
}

fn recognized(url: &str) -> bool {
    kinds::recognize_remote(url).is_some_and(|p| p.kind != "unknown")
}

fn configured_urls(config: &str) -> HashMap<String, String> {
    let mut urls = HashMap::new();
    for line in config.split('\n') {
        let Some(rest) = line.strip_prefix("remote.") else {
            continue;
        };
        let Some((key, url)) = rest.split_once(' ') else {
            continue;
        };
        let Some(name) = key.strip_suffix(".url") else {
            continue;
        };
        if name.is_empty() || name.contains(' ') || url.is_empty() {
            continue;
        }
        urls.entry(name.to_owned())
            .or_insert_with(|| url.to_owned());
    }
    urls
}

/// `parseRemoteFetchUrls`, in `git remote -v` order.
fn fetch_urls(stdout: &str, configured: &HashMap<String, String>) -> Vec<(String, String)> {
    let mut remotes: Vec<(String, String)> = Vec::new();
    for line in stdout.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let Some((name, rest)) = line.split_once('\t') else {
            continue;
        };
        // `<url> (fetch)` with an optional ` [filter]`.
        let rest = match rest.rfind(" [") {
            Some(i) if rest.ends_with(']') && rest[..i].ends_with(')') => &rest[..i],
            _ => rest,
        };
        let Some(open) = rest.rfind(" (") else {
            continue;
        };
        let direction = &rest[open + 2..];
        let Some(direction) = direction.strip_suffix(')') else {
            continue;
        };
        let fetch_url = &rest[..open];
        let url = match configured.get(name) {
            Some(c) if recognized(c) && !(is_instead_of_shorthand(c) && recognized(fetch_url)) => {
                c.as_str()
            }
            _ => fetch_url,
        };
        if direction != "fetch" || name.is_empty() || url.is_empty() || is_local_remote_url(url) {
            continue;
        }
        let url = without_credentials(url);
        match remotes.iter_mut().find(|(n, _)| n == name) {
            Some(entry) => entry.1 = url,
            None => remotes.push((name.to_owned(), url)),
        }
    }
    remotes
}

fn marked_remote(remotes: &[(String, String)], resolved: &str) -> Option<(String, String)> {
    let marks: Vec<(String, String, String)> = resolved
        .split('\n')
        .filter_map(|line| {
            let line = line.trim();
            let rest = line.strip_prefix("remote.")?;
            let at = rest.find(".gh-resolved")?;
            let name = &rest[..at];
            let value = rest[at + ".gh-resolved".len()..].trim();
            if name.is_empty() || value.is_empty() || value.contains(char::is_whitespace) {
                return None;
            }
            let url = remotes.iter().find(|(n, _)| n == name)?.1.clone();
            Some((name.to_owned(), url, value.to_owned()))
        })
        .collect();
    if marks.len() != 1 {
        return None;
    }
    let (name, url, value) = marks.into_iter().next()?;
    if value == "base" {
        return Some((name, url));
    }
    let host = parse_git_remote_host(&url)?.host;
    let marked = value.to_lowercase();
    remotes
        .iter()
        .find(|(_, u)| {
            parse_git_remote_host(u).is_some_and(|r| r.host == host)
                && normalize_git_remote_url(u)
                    .split('/')
                    .skip(1)
                    .collect::<Vec<_>>()
                    .join("/")
                    == marked
        })
        .cloned()
}

fn primary_remote(remotes: &[(String, String)], resolved: &str) -> Option<(String, String)> {
    if let Some(marked) = marked_remote(remotes, resolved) {
        return Some(marked);
    }
    for preferred in ["upstream", "origin"] {
        if let Some(found) = remotes.iter().find(|(n, _)| n == preferred) {
            return Some(found.clone());
        }
    }
    let mut sorted = remotes.to_vec();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    sorted.into_iter().next()
}

/// `repositoryPathFromRemoteUrl`: the path a remote spells, without `.git`.
pub fn repository_path_from_remote(url: &str) -> Option<String> {
    let remote = url.trim();
    let lower = remote.to_lowercase();
    let trimmed = if ["ssh://", "http://", "https://", "git://"]
        .iter()
        .any(|p| lower.starts_with(p))
    {
        remote.split(['?', '#']).next().unwrap_or("")
    } else {
        remote
    };
    if trimmed.is_empty() {
        return None;
    }
    static PATTERN: OnceLock<regex::Regex> = OnceLock::new();
    let pattern = PATTERN.get_or_init(|| {
        regex::Regex::new(r"(?i)^(?:[^@/:\s]+@[^:/\s]+:/?|[^@:/\\\s]{2,}:/?|(?:ssh|https?|git)://[^/\s]+/)((?:[^/\s]+(?: +[^/\s]+)*/)+[^/\s]+?(?: +[^/\s]+?)*)(?:\.git)?/?$").expect("path pattern")
    });
    let captures = pattern.captures(trimmed)?;
    // `(?!:)` after the scp-like host: the regex crate has no lookahead, so check it here.
    let whole = captures.get(0)?;
    let path = captures.get(1)?;
    let prefix = &trimmed[whole.start()..path.start()];
    if !prefix.contains('@') && !prefix.contains("://") && trimmed[prefix.len()..].starts_with(':')
    {
        return None;
    }
    let path = path.as_str().trim();
    (!path.is_empty()).then(|| path.to_owned())
}

/// `repositoryKeyFromRemote` (no host here spells its keys differently but Azure DevOps).
pub fn repository_key_from_remote(remote_url: &str) -> String {
    let key = normalize_git_remote_url(remote_url);
    if parse_git_remote_repository(remote_url, true).is_none() {
        return key;
    }
    key
}

fn repository_path_of(canonical_key: &str, remote_url: &str) -> String {
    let canonical_path = canonical_key
        .split('/')
        .skip(1)
        .collect::<Vec<_>>()
        .join("/");
    let Some(display) = repository_path_from_remote(remote_url) else {
        return canonical_path;
    };
    let target = canonical_repository_path(&canonical_path);
    [display.clone(), format!("{display}.git")]
        .into_iter()
        .find(|p| canonical_repository_path(p) == target)
        .unwrap_or(canonical_path)
}

fn origin_of(origin: Option<&Remote>, canonical_key: &str) -> Option<Value> {
    let origin_url = origin?.url.as_str();
    let origin_key = repository_key_from_remote(&origin?.key_url);
    if origin_key == canonical_key {
        return None;
    }
    let display = repository_path_of(&origin_key, origin_url);
    let mut origin = json!({"canonicalKey": origin_key, "remoteUrl": origin_url});
    if !display.is_empty() {
        origin["displayName"] = json!(display);
    }
    Some(origin)
}

/// A remote's URL, and the URL its repository is keyed by (`sshResolvedRemoteUrl`).
struct Remote {
    url: String,
    key_url: String,
}

/// `buildRepositoryIdentity`.
fn build_identity(
    remote_name: &str,
    remote: &Remote,
    origin: Option<&Remote>,
    root_path: &str,
) -> Value {
    let remote_url = remote.url.as_str();
    let canonical_key = repository_key_from_remote(&remote.key_url);
    let provider = kinds::recognize_remote(remote_url);
    let path = repository_path_of(&canonical_key, remote_url);
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let mut identity = Map::new();
    identity.insert("canonicalKey".into(), json!(canonical_key));
    identity.insert(
        "locator".into(),
        json!({"source": "git-remote", "remoteName": remote_name, "remoteUrl": remote_url}),
    );
    identity.insert("rootPath".into(), json!(root_path));
    if !path.is_empty() {
        identity.insert("displayName".into(), json!(path));
    }
    if let Some(provider) = provider {
        identity.insert("provider".into(), json!(provider.kind));
    }
    if let Some(owner) = segments.first() {
        identity.insert("owner".into(), json!(owner));
    }
    if let Some(name) = segments.last() {
        identity.insert("name".into(), json!(name));
    }
    if let Some(origin) = origin_of(origin, &canonical_key) {
        identity.insert("origin".into(), origin);
    }
    Value::Object(identity)
}

async fn git(cwd: &str, args: &[&str]) -> Option<(i32, String)> {
    let mut argv = vec!["-C", cwd];
    argv.extend_from_slice(args);
    let result = driver::exec("RepositoryIdentityResolver", cwd, &argv, Opts::lenient())
        .await
        .ok()?;
    Some((result.exit_code, result.stdout))
}

/// `resolveRepositoryIdentityCacheKey`: the work tree root, or a bare repository's git dir.
async fn root_of(cwd: &str) -> Option<(String, bool)> {
    if !std::path::Path::new(cwd).is_dir() {
        return None;
    }
    let (code, stdout) = git(cwd, &["rev-parse", "--show-toplevel"]).await?;
    if code == 0 {
        let root = stdout.strip_suffix('\n').unwrap_or(&stdout).to_owned();
        return (!root.is_empty()).then_some((root, false));
    }
    for (git_dir, entry) in [(".", "HEAD"), (".git", ".git")] {
        let target = std::path::Path::new(cwd).join(entry);
        if std::fs::symlink_metadata(&target).is_err() {
            continue;
        }
        let flag = format!("--git-dir={git_dir}");
        let (code, stdout) = git(
            cwd,
            &[
                &flag,
                "rev-parse",
                "--is-bare-repository",
                "--absolute-git-dir",
            ],
        )
        .await?;
        if code != 0 {
            continue;
        }
        let mut lines = stdout.split('\n');
        let is_bare = lines.next() == Some("true");
        let root = lines.collect::<Vec<_>>().join("\n");
        let root = root.strip_suffix('\n').unwrap_or(&root).to_owned();
        return (is_bare && !root.is_empty()).then_some((root, true));
    }
    None
}

async fn resolve_root(root: &str, bare: bool) -> Option<Value> {
    let prefix: &[&str] = if bare { &["--git-dir=."] } else { &[] };
    let with = |args: &[&'static str]| -> Vec<&str> {
        let mut out: Vec<&str> = prefix.to_vec();
        out.extend_from_slice(args);
        out
    };
    let remote_args = with(&["remote", "-v"]);
    let config_args = with(&[
        "config",
        "--get-regexp",
        "^remote\\..*\\.(url|gh-resolved)$",
    ]);
    let (remotes, config) = tokio::join!(git(root, &remote_args), git(root, &config_args));
    let (code, stdout) = remotes?;
    if code != 0 {
        return None;
    }
    let resolved = config
        .filter(|(code, _)| *code == 0)
        .map(|(_, s)| s)
        .unwrap_or_default();
    let remotes = fetch_urls(&stdout, &configured_urls(&resolved));
    let (name, url) = primary_remote(&remotes, &resolved)?;
    let remote = Remote {
        key_url: ssh_resolved_url(root, &url).await,
        url,
    };
    let origin = match remotes.iter().find(|(n, _)| n == "origin") {
        None => None,
        Some((_, url)) => Some(Remote {
            key_url: if *url == remote.url {
                remote.key_url.clone()
            } else {
                ssh_resolved_url(root, url).await
            },
            url: url.clone(),
        }),
    };
    Some(refine(build_identity(&name, &remote, origin.as_ref(), root)).await)
}

/// `sshResolvedRemoteUrl`: the remote under the host its ssh config alias (`Host
/// github.com-personal`) points at. A dotted host may be a forge whose SSH endpoint has another
/// name, so only a public forge replaces it. `ssh -G` opens no connection.
async fn ssh_resolved_url(cwd: &str, url: &str) -> String {
    static SSH_REMOTE: OnceLock<regex::Regex> = OnceLock::new();
    static SSH_HOST_NAME: OnceLock<regex::Regex> = OnceLock::new();
    // A leading `-` on the user or host would be read by ssh as an option.
    let pattern = SSH_REMOTE.get_or_init(|| {
        regex::Regex::new(
            r"(?s)^((?:ssh://)?)((?:[^-@/:][^@/:]*@)?)([A-Za-z0-9][A-Za-z0-9._-]*)([:/].*)$",
        )
        .expect("ssh remote pattern")
    });
    let host_name =
        SSH_HOST_NAME.get_or_init(|| regex::Regex::new(r"^[a-z0-9][a-z0-9.-]*$").expect("host"));
    let Some(parts) = is_ssh_remote_url(url)
        .then(|| pattern.captures(url.trim()))
        .flatten()
    else {
        return url.to_owned();
    };
    let (scheme, user, host, rest) = (&parts[1], &parts[2], &parts[3], &parts[4]);
    if kinds::is_public_host(host) {
        return url.to_owned();
    }
    let result = process::run(process::Run {
        operation: "RepositoryIdentityResolver.sshResolvedRemoteUrl",
        command: "ssh",
        args: vec!["-G".into(), format!("{user}{host}")],
        cwd,
        timeout_ms: Some(5_000),
        max_output_bytes: Some(64_000),
        ..process::Run::default()
    })
    .await;
    let resolved = result.ok().and_then(|output| {
        let line = output
            .stdout
            .split('\n')
            .find(|l| l.starts_with("hostname "));
        line.map(|l| l["hostname ".len()..].trim().to_lowercase())
    });
    match resolved {
        Some(name)
            if host_name.is_match(&name)
                && !name.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                && name != host.to_lowercase()
                && (!host.contains('.') || kinds::is_public_host(&name)) =>
        {
            format!("{scheme}{user}{name}{rest}")
        }
        _ => url.to_owned(),
    }
}

/// The hosts' `refineRepositoryIdentity`: a GitHub login confirms a GitHub Enterprise Server whose
/// hostname does not name it, and Cursor Origin's pages live on cursor.com, not on its git host.
async fn refine(mut identity: Value) -> Value {
    let url = identity["locator"]["remoteUrl"]
        .as_str()
        .unwrap_or_default();
    match identity["provider"].as_str() {
        Some("cursor-origin") => {
            if let Some(path) = repository_path_from_remote(url) {
                identity["webUrl"] = json!(format!("https://cursor.com/codebase/{path}"));
            }
        }
        Some("unknown") => {
            let Some(settings) = SETTINGS.get() else {
                return identity;
            };
            let Some(host) = parse_git_remote_host(url).map(|remote| remote.host) else {
                return identity;
            };
            let settings = Value::Object(settings.saved_hydrated());
            if super::github::knows_host(&settings, &host).await {
                identity["provider"] = json!("github");
            }
        }
        _ => {}
    }
    identity
}

/// `resolve(cwd, { refresh: true })`: reads the remotes again instead of the cached identity.
pub async fn resolve_fresh(cwd: &str) -> Option<Value> {
    cache().lock().expect("identity cache").remove(cwd);
    resolve(cwd).await
}

/// `resolve(cwd)`: cached 15 minutes when found, a minute when not.
pub async fn resolve(cwd: &str) -> Option<Value> {
    let now = crate::time::now_ms();
    if let Some((at, value)) = cache().lock().expect("identity cache").get(cwd).cloned() {
        let ttl = if value.is_some() {
            POSITIVE_TTL_MS
        } else {
            NEGATIVE_TTL_MS
        };
        if now - at < ttl {
            return value;
        }
    }
    let value = match root_of(cwd).await {
        Some((root, bare)) => resolve_root(&root, bare).await,
        None => None,
    };
    cache()
        .lock()
        .expect("identity cache")
        .insert(cwd.to_owned(), (crate::time::now_ms(), value.clone()));
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_matches_node() {
        let remote = Remote {
            url: "https://github.com/octocat/Hello-World.git".into(),
            key_url: "https://github.com/octocat/Hello-World.git".into(),
        };
        let identity = build_identity("origin", &remote, Some(&remote), "/r");
        assert_eq!(identity["canonicalKey"], "github.com/octocat/hello-world");
        assert_eq!(identity["displayName"], "octocat/Hello-World");
        assert_eq!(identity["provider"], "github");
        assert_eq!(identity["owner"], "octocat");
        assert_eq!(identity["name"], "Hello-World");
        assert!(identity.get("origin").is_none());
    }

    #[test]
    fn remotes_parse_like_node() {
        let out = "origin\thttps://user:pw@github.com/a/b.git (fetch)\norigin\thttps://user:pw@github.com/a/b.git (push)\nlocal\t../x (fetch)\n";
        let remotes = fetch_urls(out, &HashMap::new());
        assert_eq!(
            remotes,
            vec![("origin".to_owned(), "https://github.com/a/b.git".to_owned())]
        );
        assert_eq!(without_credentials("ssh://me:pw@host/x"), "ssh://me@host/x");
        assert_eq!(
            repository_path_from_remote("git@github.com:a/b.git").as_deref(),
            Some("a/b")
        );
    }
}
