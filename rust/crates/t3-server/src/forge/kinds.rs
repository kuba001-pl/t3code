//! Which forge a checkout's remotes belong to (`builtInSourceControlDefinitions.recognizeRemote`
//! and `SourceControlProviderRegistry.detectProviderContext`).

use super::remote::{RemoteHost, parse_git_remote_host};
use crate::vcs::driver::{self, Opts};

/// `SourceControlProviderInfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderInfo {
    pub kind: &'static str,
    pub name: String,
    pub base_url: String,
}

/// `SourceControlProviderContext`.
#[derive(Debug, Clone)]
pub struct ProviderContext {
    pub provider: ProviderInfo,
    pub remote_name: String,
    pub remote_url: String,
}

const GITCAFE_HOSTS: &[&str] = &["git.cafe", "staging.git.cafe"];
const TANSTACK_SOURCE_HOST: &str = "source.tanstack.com";
const CURSOR_ORIGIN_GIT_HOST: &str = "origin.cursor.com";

/// The registry's `findByPublicHost`.
pub fn is_public_host(hostname: &str) -> bool {
    matches!(
        hostname.to_lowercase().as_str(),
        "github.com"
            | "gitlab.com"
            | "bitbucket.org"
            | "codeberg.org"
            | "git.cafe"
            | TANSTACK_SOURCE_HOST
            | CURSOR_ORIGIN_GIT_HOST
    )
}

fn labels(hostname: &str) -> impl Iterator<Item = &str> {
    hostname.split('.')
}

fn info(kind: &'static str, name: impl Into<String>, base_url: impl Into<String>) -> ProviderInfo {
    ProviderInfo {
        kind,
        name: name.into(),
        base_url: base_url.into(),
    }
}

fn http_origin(remote_url: &str) -> Option<String> {
    let lower = remote_url.to_ascii_lowercase();
    if !(lower.starts_with("http:") || lower.starts_with("https:")) {
        return None;
    }
    let url = reqwest::Url::parse(remote_url).ok()?;
    Some(url.origin().ascii_serialization())
}

/// Recognition in `recognizeRemotesIn` order: GitCafe, TanStack Source, Cursor Origin, Forgejo,
/// GitHub, GitLab, Azure DevOps, Bitbucket.
fn recognize_host(remote: &RemoteHost) -> Option<ProviderInfo> {
    let RemoteHost {
        remote_url,
        host,
        hostname,
    } = remote;
    if GITCAFE_HOSTS.contains(&hostname.as_str()) {
        return Some(info("gitcafe", "GitCafe", format!("https://{hostname}")));
    }
    if hostname == TANSTACK_SOURCE_HOST {
        return Some(info(
            "tanstack-source",
            "TanStack Source",
            format!("https://{TANSTACK_SOURCE_HOST}"),
        ));
    }
    if hostname == CURSOR_ORIGIN_GIT_HOST {
        return Some(info(
            "cursor-origin",
            "Cursor Origin",
            "https://cursor.com/codebase",
        ));
    }
    if hostname == "codeberg.org" || labels(hostname).any(|l| l == "forgejo" || l == "gitea") {
        let base = http_origin(remote_url).unwrap_or_else(|| format!("https://{host}"));
        return Some(info("forgejo", "Forgejo", base));
    }
    if hostname == "github.com"
        || hostname.ends_with(".ghe.com")
        || labels(hostname).any(|l| l == "github")
    {
        let name = if hostname == "github.com" {
            "GitHub"
        } else {
            "GitHub Self-Hosted"
        };
        return Some(info("github", name, format!("https://{host}")));
    }
    if hostname == "altssh.gitlab.com" {
        return Some(info("gitlab", "GitLab", "https://gitlab.com"));
    }
    if hostname == "gitlab.com" || labels(hostname).any(|l| l == "gitlab") {
        let name = if hostname == "gitlab.com" {
            "GitLab"
        } else {
            "GitLab Self-Hosted"
        };
        return Some(info("gitlab", name, format!("https://{host}")));
    }
    if hostname == "dev.azure.com"
        || hostname.ends_with(".dev.azure.com")
        || hostname.ends_with(".visualstudio.com")
    {
        return Some(info(
            "azure-devops",
            "Azure DevOps",
            format!("https://{host}"),
        ));
    }
    if hostname == "bitbucket.org" || hostname.ends_with(".bitbucket.org") {
        return Some(info("bitbucket", "Bitbucket", "https://bitbucket.org"));
    }
    if labels(hostname).any(|l| l == "bitbucket") {
        return Some(info(
            "bitbucket",
            "Bitbucket Self-Hosted",
            format!("https://{host}"),
        ));
    }
    None
}

/// `recognizeRemote`: `None` for a URL that names no host, an `unknown` provider for one no
/// forge claims.
pub fn recognize_remote(remote_url: &str) -> Option<ProviderInfo> {
    let remote = parse_git_remote_host(remote_url)?;
    Some(recognize_host(&remote).unwrap_or_else(|| {
        info(
            "unknown",
            remote.host.clone(),
            format!("https://{}", remote.host),
        )
    }))
}

/// `selectProviderContext`: origin first, then any recognized forge, then the first remote.
pub fn select_provider_context(remotes: &[(String, String)]) -> Option<ProviderContext> {
    let candidates: Vec<ProviderContext> = remotes
        .iter()
        .filter_map(|(name, url)| {
            recognize_remote(url).map(|provider| ProviderContext {
                provider,
                remote_name: name.clone(),
                remote_url: url.clone(),
            })
        })
        .collect();
    candidates
        .iter()
        .find(|c| c.remote_name == "origin")
        .or_else(|| candidates.iter().find(|c| c.provider.kind != "unknown"))
        .or_else(|| candidates.first())
        .cloned()
}

/// `detectProviderContext` for a checkout already known to be a repository. Unknown hosts are not
/// probed with forge CLIs (a GitHub Enterprise Server on a bare hostname stays `unknown`).
pub async fn detect_provider_context(cwd: &str) -> Option<ProviderContext> {
    let remotes = driver::exec(
        "GitVcsDriver.listRemotes",
        cwd,
        &["remote", "-v"],
        Opts {
            timeout_ms: Some(5_000),
            max_output_bytes: Some(64 * 1024),
            ..Opts::lenient()
        },
    )
    .await
    .ok()
    .filter(|r| r.exit_code == 0)
    .map(|r| r.stdout)
    .unwrap_or_default();
    select_provider_context(&super::github::repository::parse_fetch_remotes(&remotes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_forges_like_t3() {
        let kind = |url: &str| recognize_remote(url).map(|p| p.kind);
        assert_eq!(kind("git@github.com:a/b.git"), Some("github"));
        assert_eq!(kind("https://gitlab.com/a/b"), Some("gitlab"));
        assert_eq!(kind("https://codeberg.org/a/b"), Some("forgejo"));
        assert_eq!(kind("git@ssh.dev.azure.com:v3/o/p/r"), Some("azure-devops"));
        assert_eq!(kind("https://example.invalid/a/b.git"), Some("unknown"));
        let remotes = vec![
            ("upstream".to_owned(), "git@github.com:a/b.git".to_owned()),
            (
                "origin".to_owned(),
                "https://example.invalid/me/x.git".to_owned(),
            ),
        ];
        let chosen = select_provider_context(&remotes).unwrap();
        assert_eq!(chosen.provider.kind, "unknown");
        assert_eq!(chosen.provider.name, "example.invalid");
    }
}
