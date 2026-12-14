//! Which GitHub repository a checkout means (`gitHubRepositoryResolution.ts`): `GH_REPO`, a
//! `gh repo set-default` mark, then gh's remote-name priority.

use std::sync::OnceLock;

use regex::Regex;

use crate::forge::remote::{
    is_github_host, is_ssh_remote_url, normalize_git_remote_url, parse_git_remote_host,
};
use crate::vcs::driver::{self, Opts};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Locator {
    pub host: String,
    pub owner: String,
    pub name: String,
}

impl Locator {
    pub fn repository(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

fn fetch_remote_line() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"^(\S+)\s+(\S+)\s+\(fetch\)(?:\s+\[[^\]]+\])?$").expect("valid")
    })
}

/// `parseFetchRemotes`: `(name, url)` per fetch remote.
pub fn parse_fetch_remotes(remotes: &str) -> Vec<(String, String)> {
    remotes
        .split('\n')
        .filter_map(|line| fetch_remote_line().captures(line.trim()))
        .map(|caps| (caps[1].to_owned(), caps[2].to_owned()))
        .collect()
}

fn github_dot_com_ssh_alias(host: &str) -> bool {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN
        .get_or_init(|| Regex::new(r"^github\.com-[a-z0-9_-]+$").expect("valid"))
        .is_match(host)
}

/// `Some(None)`: a dotless alias that is not GitHub's; `None`: no opinion.
fn api_host_for_ssh_alias(host: &str) -> Option<Option<String>> {
    if !host.contains('.') {
        return Some(host.contains("github").then(|| "github.com".to_owned()));
    }
    github_dot_com_ssh_alias(host).then(|| Some("github.com".to_owned()))
}

/// `gitHubApiHostForRemote`.
pub fn api_host_for_remote(remote_url: &str) -> Option<String> {
    let remote = parse_git_remote_host(remote_url)?;
    let parsed = url::Url::parse(&format!("https://{}", remote.host)).ok()?;
    let host = match parsed.port() {
        Some(port) => format!("{}:{port}", parsed.host_str()?),
        None => parsed.host_str()?.to_owned(),
    }
    .to_lowercase();
    if is_ssh_remote_url(remote_url)
        && let Some(aliased) = api_host_for_ssh_alias(&host)
    {
        return aliased;
    }
    is_github_host(&remote.hostname).then_some(host)
}

fn api_host_for_hint(host: &str, remotes: &[(String, String, Option<String>)]) -> String {
    let normalized = host.to_lowercase();
    if github_dot_com_ssh_alias(&normalized) {
        let matching: Vec<_> = remotes
            .iter()
            .filter(|(_, url, _)| {
                normalize_git_remote_url(url).split('/').next() == Some(normalized.as_str())
            })
            .collect();
        if matching.is_empty() || matching.iter().any(|(_, url, _)| !is_ssh_remote_url(url)) {
            return normalized;
        }
    }
    match api_host_for_ssh_alias(&normalized) {
        Some(Some(aliased)) => aliased,
        _ => normalized,
    }
}

/// `selectGitHubBaseRepository`.
fn select_base_repository(remotes: &str, resolved: &str, host: &str) -> Option<(String, String)> {
    let host = host.to_lowercase();
    let mut repositories: Vec<(String, (String, String))> = Vec::new();
    for (name, url) in parse_fetch_remotes(remotes) {
        let normalized = normalize_git_remote_url(&url);
        let parts: Vec<&str> = normalized.split('/').collect();
        let normalized_host = parts.first().copied().unwrap_or_default();
        let remote_host = if !normalized_host.is_empty() && is_ssh_remote_url(&url) {
            match api_host_for_ssh_alias(normalized_host) {
                Some(Some(aliased)) => aliased,
                Some(None) => return None,
                None => normalized_host.to_owned(),
            }
        } else {
            normalized_host.to_owned()
        };
        let (Some(owner), Some(repo)) = (parts.get(1), parts.get(2)) else {
            return None;
        };
        if remote_host != host || owner.is_empty() || repo.is_empty() || parts.len() > 3 {
            return None;
        }
        let entry = ((*owner).to_owned(), (*repo).to_owned());
        match repositories.iter_mut().find(|(n, _)| n == &name) {
            Some(existing) => existing.1 = entry,
            None => repositories.push((name, entry)),
        }
    }
    static MARK: OnceLock<Regex> = OnceLock::new();
    let mark =
        MARK.get_or_init(|| Regex::new(r"^remote\.(.+)\.gh-resolved\s+(\S+)$").expect("valid"));
    let marks: Vec<(String, String)> = resolved
        .split('\n')
        .filter_map(|line| mark.captures(line.trim()))
        .map(|caps| (caps[1].to_owned(), caps[2].to_owned()))
        .filter(|(name, _)| repositories.iter().any(|(n, _)| n == name))
        .collect();
    if marks.len() > 1 {
        return None;
    }
    if let Some((name, value)) = marks.first() {
        if value == "base" {
            return repositories
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, r)| r.clone());
        }
        let lower = value.to_lowercase();
        let parts: Vec<&str> = lower.split('/').collect();
        return match parts.as_slice() {
            [owner, name] if !owner.is_empty() && !name.is_empty() => {
                Some(((*owner).to_owned(), (*name).to_owned()))
            }
            _ => None,
        };
    }
    let score = |name: &str| {
        ["origin", "github", "upstream"]
            .iter()
            .position(|n| *n == name.to_lowercase())
            .map_or(0, |p| p + 1)
    };
    let mut ranked = repositories.clone();
    // Stable, like `toSorted`.
    ranked.sort_by_key(|(name, _)| std::cmp::Reverse(score(name)));
    match ranked.as_slice() {
        [top] => Some(top.1.clone()),
        [top, next, ..] if score(&top.0) > score(&next.0) => Some(top.1.clone()),
        _ => None,
    }
}

/// `resolveGitHubRepository`: the host, and the repository when one is found.
pub fn resolve_repository(
    remotes: &str,
    resolved: &str,
    host_hint: Option<&str>,
    default_host: &str,
) -> (String, Option<Locator>) {
    let fetch: Vec<(String, String, Option<String>)> = parse_fetch_remotes(remotes)
        .into_iter()
        .map(|(name, url)| {
            let host = api_host_for_remote(&url);
            (name, url, host)
        })
        .collect();
    let host = host_hint
        .map(|hint| api_host_for_hint(hint, &fetch))
        .or_else(|| {
            fetch
                .iter()
                .find(|(name, _, host)| name == "origin" && host.is_some())
                .and_then(|(_, _, host)| host.clone())
        })
        .or_else(|| fetch.iter().find_map(|(_, _, host)| host.clone()))
        .unwrap_or_else(|| default_host.to_owned());
    if let Some((owner, name)) = select_base_repository(remotes, resolved, &host) {
        return (host.clone(), Some(Locator { host, owner, name }));
    }
    let rank = |name: &str| {
        ["upstream", "github", "origin"]
            .iter()
            .position(|n| *n == name.to_lowercase())
            .unwrap_or(99)
    };
    let mut candidates: Vec<&(String, String, Option<String>)> = fetch
        .iter()
        .filter(|(_, url, remote_host)| {
            remote_host.as_deref() == Some(host.as_str())
                || (remote_host.is_none()
                    && normalize_git_remote_url(url).split('/').next() == Some(host.as_str()))
        })
        .collect();
    candidates.sort_by_key(|(name, _, _)| rank(name));
    for (_, url, _) in candidates {
        let normalized = normalize_git_remote_url(url);
        let parts: Vec<&str> = normalized.split('/').skip(1).collect();
        if let [owner, name] = parts.as_slice()
            && !owner.is_empty()
            && !name.is_empty()
        {
            return (
                host.clone(),
                Some(Locator {
                    host: host.clone(),
                    owner: (*owner).to_owned(),
                    name: (*name).to_owned(),
                }),
            );
        }
    }
    (host, None)
}

fn strip_git_suffix_path(path: &str) -> String {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN
        .get_or_init(|| Regex::new(r"(?i)\.git/*$").expect("valid"))
        .replace(path, "")
        .into_owned()
}

/// `parseGitHubRepositorySelector`.
pub fn parse_repository_selector(selector: &str, default_host: &str) -> Option<Locator> {
    let trimmed = selector.trim();
    let lower = trimmed.to_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        let url = url::Url::parse(trimmed).ok()?;
        let path = strip_git_suffix_path(url.path());
        let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        let host = match url.port() {
            Some(port) => format!("{}:{port}", url.host_str()?),
            None => url.host_str()?.to_owned(),
        };
        return match parts.as_slice() {
            [owner, name] => Some(Locator {
                host: host.to_lowercase(),
                owner: (*owner).to_owned(),
                name: (*name).to_owned(),
            }),
            _ => None,
        };
    }
    let path = strip_git_suffix_path(trimmed);
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match parts.as_slice() {
        [owner, name] => Some(Locator {
            host: default_host.to_owned(),
            owner: (*owner).to_owned(),
            name: (*name).to_owned(),
        }),
        [host, owner, name] if is_github_host(&host.to_lowercase()) => Some(Locator {
            host: host.to_lowercase(),
            owner: (*owner).to_owned(),
            name: (*name).to_owned(),
        }),
        _ => None,
    }
}

pub enum Reference {
    Number(u64),
    Url(Locator, u64),
    Branch(String),
}

/// `parsePullRequestReference`.
pub fn parse_pull_request_reference(reference: &str) -> Reference {
    let trimmed = reference.trim();
    static NUMBER: OnceLock<Regex> = OnceLock::new();
    static PATH: OnceLock<Regex> = OnceLock::new();
    if let Some(caps) = NUMBER
        .get_or_init(|| Regex::new(r"^#?([1-9]\d*)$").expect("valid"))
        .captures(trimmed)
        && let Ok(number) = caps[1].parse()
    {
        return Reference::Number(number);
    }
    let lower = trimmed.to_lowercase();
    if (lower.starts_with("http://") || lower.starts_with("https://"))
        && let Ok(url) = url::Url::parse(trimmed)
        && let Some(caps) = PATH
            .get_or_init(|| {
                Regex::new(r"^/([^/]+)/([^/]+)/pull/([1-9]\d*)(?:/.*)?$").expect("valid")
            })
            .captures(url.path())
        && let Some(host) = url.host_str()
        && let Ok(number) = caps[3].parse()
    {
        let host = match url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        };
        return Reference::Url(
            Locator {
                host: host.to_lowercase(),
                owner: caps[1].to_owned(),
                name: caps[2].to_owned(),
            },
            number,
        );
    }
    Reference::Branch(trimmed.to_owned())
}

async fn git_read(cwd: &str, args: &[&str]) -> String {
    driver::exec(
        "GitHubSourceControlProvider.resolveRepository",
        cwd,
        args,
        Opts {
            timeout_ms: Some(5_000),
            ..Opts::lenient()
        },
    )
    .await
    .ok()
    .filter(|r| r.exit_code == 0)
    .map(|r| r.stdout)
    .unwrap_or_default()
}

/// `GitHubSourceControlProvider.resolveRepository` for a checkout.
pub async fn resolve_for_checkout(cwd: &str, host_hint: Option<&str>) -> Result<Locator, String> {
    let env_repository = std::env::var("GH_REPO").ok().map(|v| v.trim().to_owned());
    let default_host = host_hint
        .map(str::to_owned)
        .or_else(|| std::env::var("GH_HOST").ok())
        .unwrap_or_else(|| "github.com".into())
        .to_lowercase();
    if let Some(selector) = env_repository.filter(|v| !v.is_empty())
        && let Some(locator) = parse_repository_selector(&selector, &default_host)
    {
        return Ok(locator);
    }
    let (remotes, resolved) = tokio::join!(
        git_read(cwd, &["remote", "-v"]),
        git_read(
            cwd,
            &["config", "--get-regexp", "^remote\\..*\\.gh-resolved$"]
        )
    );
    let (host, locator) = resolve_repository(&remotes, &resolved, host_hint, &default_host);
    locator.ok_or_else(|| {
        format!("No GitHub repository on {host} was found among this checkout's git remotes.")
    })
}

/// `GitHubSourceControlProvider.createsChangeRequestsIn`: whether change requests opened here go
/// to `repository`. A GH_REPO naming another spelling of a renamed repository is not looked up.
pub async fn creates_change_requests_in(
    cwd: &str,
    host: Option<&str>,
    repository: Option<&str>,
) -> bool {
    let target = repository.map(str::to_lowercase);
    if let Ok(selector) = std::env::var("GH_REPO")
        && let Some(selected) = parse_repository_selector(&selector, host.unwrap_or_default())
    {
        let (Some(host), Some(target)) = (host, target) else {
            return false;
        };
        let same_host = url::Url::parse(&format!("https://{}", selected.host))
            .ok()
            .and_then(|url| {
                url.host_str()
                    .map(|h| url.port().map_or(h.to_owned(), |p| format!("{h}:{p}")))
            })
            .is_some_and(|selected_host| selected_host == host);
        return same_host && selected.repository().to_lowercase() == target;
    }
    let (remotes, resolved) = tokio::join!(
        git_read(cwd, &["remote", "-v"]),
        git_read(
            cwd,
            &["config", "--get-regexp", "^remote\\..*\\.gh-resolved$"]
        )
    );
    let (_, locator) = resolve_repository(
        &remotes,
        &resolved,
        host,
        host.unwrap_or("github.com"),
    );
    match locator {
        None => true,
        Some(locator) => Some(locator.repository().to_lowercase()) == target,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_repositories_like_gh() {
        let remotes = "origin\tgit@github.com:me/fork.git (fetch)\norigin\tgit@github.com:me/fork.git (push)\nupstream\thttps://github.com/org/repo.git (fetch)\n";
        let (host, locator) = resolve_repository(remotes, "", None, "github.com");
        assert_eq!(host, "github.com");
        assert_eq!(locator.unwrap().repository(), "org/repo");
        let marked = "remote.origin.gh-resolved base\n";
        let (_, locator) = resolve_repository(remotes, marked, None, "github.com");
        assert_eq!(locator.unwrap().repository(), "me/fork");
        assert!(matches!(
            parse_pull_request_reference("https://github.com/a/b/pull/12/files"),
            Reference::Url(_, 12)
        ));
        assert!(matches!(
            parse_pull_request_reference("#7"),
            Reference::Number(7)
        ));
    }
}
