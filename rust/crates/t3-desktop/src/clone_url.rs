//! Clone URLs (`packages/shared/src/cloneUrl.ts` and `operations/projects.ts`): what a pasted
//! address clones from, over which protocol, and into which folder.

use std::sync::LazyLock;

use regex::Regex;
use url::Url;

use crate::chips::percent_decode;

fn regex(pattern: &'static str) -> Regex {
    Regex::new(pattern).expect("a fixed pattern")
}

static SCP: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^(?:[^@/\s]+@)?(\[[^\]@/\s]+\]|[^:/\s\[\]]+):(.+)$"));
static SSH: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^ssh://(?:[^/\s]*@)?(\[[^\]@/\s]+\]|[^@:/\s]+)(:\d+)?/(.+)$"));
static HTTPS: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^https?://(?:[^/\s]*@)?(\[[^\]@/\s]+\]|[^@:/\s]+)(:\d+)?/(.+)$"));
static SHORTHAND: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^[A-Za-z0-9][A-Za-z0-9-]{0,38}/[A-Za-z0-9._-]+$"));
static GITHUB_PAGE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^/([^/]+/[^/]+)/(?:tree|blob)/[^/]"));

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Protocol {
    Ssh,
    Https,
}

struct Parsed<'a> {
    protocol: Protocol,
    host: &'a str,
    path: &'a str,
    custom_port: bool,
    scp: bool,
}

fn parse(url: &str) -> Option<Parsed<'_>> {
    let url = url.trim();
    for (pattern, protocol) in [(&SSH, Protocol::Ssh), (&HTTPS, Protocol::Https)] {
        if let Some(found) = pattern.captures(url) {
            return Some(Parsed {
                protocol,
                host: found.get(1)?.as_str(),
                path: found.get(3)?.as_str(),
                custom_port: found.get(2).is_some(),
                scp: false,
            });
        }
    }
    let found = SCP.captures(url)?;
    let path = found.get(2)?.as_str();
    (!path.starts_with("//")).then_some(Parsed {
        protocol: Protocol::Ssh,
        host: found.get(1)?.as_str(),
        path,
        custom_port: false,
        scp: true,
    })
}

/// `cloneUrlProtocol`.
pub fn protocol(url: &str) -> Option<Protocol> {
    parse(url).map(|parsed| parsed.protocol)
}

/// `cloneUrlForProtocol`: the same repository over the other protocol, because a machine may only
/// have SSH keys or only an HTTPS credential helper. `None` when that can't be known.
pub fn for_protocol(url: &str, protocol: Protocol) -> Option<String> {
    let parsed = parse(url)?;
    if parsed.protocol == protocol {
        return Some(url.trim().to_owned());
    }
    let odd = parsed.custom_port
        || (parsed.scp && parsed.path.starts_with('/'))
        || (parsed.protocol == Protocol::Https && url.contains(['?', '#']));
    // Azure's two transports differ in more than the scheme.
    let azure = ["ssh.dev.azure.com", "dev.azure.com"]
        .iter()
        .any(|host| parsed.host.eq_ignore_ascii_case(host));
    if odd || azure {
        return None;
    }
    let host = match parsed.host.to_ascii_lowercase().as_str() {
        "bitbucket.org" | "ssh.bitbucket.org" | "altssh.bitbucket.org" => match protocol {
            Protocol::Ssh => "ssh.bitbucket.org",
            Protocol::Https => "bitbucket.org",
        },
        _ => parsed.host,
    };
    Some(match protocol {
        Protocol::Ssh => {
            format!("git@{host}:{}", percent_decode(parsed.path))
        }
        Protocol::Https => {
            let mut address = Url::parse(&format!("https://{host}/")).ok()?;
            address.set_path(parsed.path);
            address.into()
        }
    })
}

/// `withoutRemoteUrlCredentials`: drops a login from an address, but the user of an SSH one.
pub fn without_credentials(url: &str) -> String {
    let url = url.trim_start();
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let (login, host) = authority.rsplit_once('@').unwrap_or(("", authority));
    if matches!(scheme, "ssh" | "git+ssh" | "ssh+git") {
        let user = login.split(':').next().filter(|user| !user.is_empty());
        let user = user.map(|user| format!("{user}@")).unwrap_or_default();
        return format!("{scheme}://{user}{host}{path}");
    }
    let path = match (path.find('?'), path.find('#')) {
        (Some(query), Some(hash)) if query < hash => {
            format!("{}{}", &path[..query], &path[hash..])
        }
        (Some(query), None) => path[..query].to_owned(),
        _ => path.to_owned(),
    };
    format!("{scheme}://{host}{path}")
}

/// `normalizePastedCloneUrl`: `owner/name` is on GitHub, and a page of a repository there stands
/// for the repository.
pub fn normalize(input: &str) -> String {
    let input = input.trim();
    if SHORTHAND.is_match(input) {
        return format!("https://github.com/{}.git", input.trim_end_matches(".git"));
    }
    let page = Url::parse(input).ok().and_then(|mut url| {
        let host = url.host_str()?.to_owned();
        let github = matches!(url.scheme(), "http" | "https")
            && (host.ends_with(".ghe.com") || host.split('.').any(|part| part == "github"));
        let path = GITHUB_PAGE
            .captures(url.path())?
            .get(1)?
            .as_str()
            .to_owned();
        url.set_path(&path);
        url.set_query(None);
        url.set_fragment(None);
        github.then(|| url.to_string())
    });
    page.unwrap_or_else(|| input.to_owned())
}

/// `getCloneDirectoryPath`: the folder a clone gets below its base, `<repo>`, or
/// `<host>/<owner>/<repo>` with the ghq layout.
pub fn directory(remote: &str, ghq: bool, repository: &str) -> String {
    ghq.then(|| ghq_directory(remote))
        .flatten()
        .unwrap_or_else(|| directory_name(repository))
}

fn ghq_directory(url: &str) -> Option<String> {
    let parsed = parse(url)?;
    let path = parsed.path.split(['?', '#']).next()?;
    let path = percent_decode(path);
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut parts = vec![parsed.host];
    parts.extend(path.split('/').filter(|part| !part.is_empty()));
    let unsafe_part = |part: &&str| {
        *part == "."
            || *part == ".."
            || part.ends_with([' ', '.'])
            || part.contains(|c: char| c.is_control() || r#"\:*?"<>|"#.contains(c))
    };
    (parts.len() > 1 && !parts.iter().any(unsafe_part)).then(|| parts.join("/"))
}

/// `getCloneDirectoryName`.
fn directory_name(remote: &str) -> String {
    let remote = remote.trim();
    let local = ["/", "~/", "./", "../"]
        .iter()
        .any(|start| remote.starts_with(start));
    let address = match protocol(remote) {
        _ if local => remote,
        Some(Protocol::Ssh) => remote.split('?').next().unwrap_or_default(),
        _ => remote.split(['?', '#']).next().unwrap_or_default(),
    };
    let hosted = !local
        && !address.starts_with("file:///")
        && (address.contains("://") || parse(address).is_some());
    let path = address.split_once("://").map_or(address, |(_, rest)| rest);
    let parts: Vec<&str> = path
        .split(['/', '\\', ':'])
        .filter(|part| !part.trim().is_empty())
        .collect();
    let last = parts.last().map_or("", |part| part.trim());
    let port = parts.len() == 2 && last.chars().all(|c| c.is_ascii_digit());
    if hosted && (parts.len() < 2 || port) {
        return String::new();
    }
    let name = last.strip_suffix(".git").unwrap_or(last);
    if matches!(name, "." | "..") {
        String::new()
    } else {
        name.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_pasted_addresses() {
        assert_eq!(
            normalize("acme/widgets"),
            "https://github.com/acme/widgets.git"
        );
        assert_eq!(
            normalize("https://github.com/acme/widgets/tree/main/src?x=1"),
            "https://github.com/acme/widgets"
        );
        assert_eq!(normalize("/srv/git/widgets.git"), "/srv/git/widgets.git");
        for (url, name) in [
            ("https://github.com/acme/widgets.git", "widgets"),
            ("git@github.com:acme/widgets.git", "widgets"),
            ("/srv/git/widgets.git", "widgets"),
            ("https://github.com", ""),
            ("ssh://host:22", ""),
        ] {
            assert_eq!(directory(url, false, url), name, "{url}");
        }
        let url = "git@github.com:acme/widgets.git";
        assert_eq!(directory(url, true, url), "github.com/acme/widgets");
        let url = "https://evil.example/a/%2e%2e/b";
        assert_eq!(directory(url, true, url), "b");
    }

    #[test]
    fn swaps_protocols_and_drops_logins() {
        let https = "https://github.com/acme/widgets.git";
        let ssh = "git@github.com:acme/widgets.git";
        assert_eq!(for_protocol(https, Protocol::Ssh).as_deref(), Some(ssh));
        assert_eq!(for_protocol(ssh, Protocol::Https).as_deref(), Some(https));
        assert_eq!(
            for_protocol("ssh://git@host:2222/a/b", Protocol::Https),
            None
        );
        assert_eq!(
            without_credentials("https://me:secret@host.example/a/b?token=1#c"),
            "https://host.example/a/b#c"
        );
        assert_eq!(
            without_credentials("ssh://git:pw@host/a"),
            "ssh://git@host/a"
        );
        assert_eq!(without_credentials(ssh), ssh);
    }
}
