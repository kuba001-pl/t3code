//! Git remote URL parsing shared by the forge layer (`packages/shared/src/git.ts`,
//! `packages/shared/src/sourceControl.ts`, `parseGitRemoteHost` in
//! `packages/source-control-core/src/shared/definition.ts`).

use std::sync::OnceLock;

use regex::Regex;

fn regex(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("valid"))
}

/// JS `decodeURIComponent`, failing on a malformed escape or non-UTF-8 bytes.
pub fn decode_uri_component(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = value.get(index + 1..index + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// JS `encodeURIComponent`.
pub fn encode_uri_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `URLSearchParams` value encoding (`application/x-www-form-urlencoded`).
pub fn encode_form_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"*-._".contains(&byte) {
            out.push(byte as char);
        } else if byte == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn canonical_path_segment(segment: &str) -> String {
    match decode_uri_component(segment) {
        Some(decoded) => encode_uri_component(&decoded.to_lowercase()).to_lowercase(),
        None => segment.to_lowercase(),
    }
}

/// `canonicalRepositoryPath`.
pub fn canonical_repository_path(path: &str) -> String {
    path.split('/')
        .map(canonical_path_segment)
        .collect::<Vec<_>>()
        .join("/")
}

fn strip_git_suffix(path: &str) -> &str {
    if path.len() >= 4
        && path.is_char_boundary(path.len() - 4)
        && path[path.len() - 4..].eq_ignore_ascii_case(".git")
    {
        &path[..path.len() - 4]
    } else {
        path
    }
}

fn remote_helper(value: &str) -> Option<(String, String)> {
    static HELPER: OnceLock<Regex> = OnceLock::new();
    let caps = regex(&HELPER, r"(?is)^\s*([a-z][a-z0-9+.-]*)::(.*)$").captures(value)?;
    Some((caps[1].to_owned(), caps[2].to_owned()))
}

fn lower_case_remote(value: &str, drop_suffix: bool) -> String {
    let trimmed = value.trim().trim_end_matches('/');
    let path = if drop_suffix {
        strip_git_suffix(trimmed)
    } else {
        trimmed
    };
    path.to_lowercase()
}

/// `parseGitRemoteRepository`: `(host, path)`, lower case, no port.
pub fn parse_git_remote_repository(value: &str, keep_git_suffix: bool) -> Option<(String, String)> {
    if remote_helper(value).is_some() {
        return None;
    }
    let drop = |path: &str| -> String {
        if keep_git_suffix {
            path.to_owned()
        } else {
            strip_git_suffix(path).to_owned()
        }
    };
    let normalized = lower_case_remote(value, false);
    static SCHEME: OnceLock<Regex> = OnceLock::new();
    if regex(&SCHEME, r"(?i)^(?:ssh|https?|git)://").is_match(&normalized) {
        let url = url::Url::parse(&value.trim().to_lowercase()).ok()?;
        let path = canonical_repository_path(url.path().trim_end_matches('/'));
        let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        if let Some(host) = url.host_str().filter(|h| !h.is_empty())
            && segments.len() > 1
        {
            return Some((
                host.to_owned(),
                drop(&segments.join("/")).trim_end_matches('/').to_owned(),
            ));
        }
    }
    static DRIVE: OnceLock<Regex> = OnceLock::new();
    static SCP: OnceLock<Regex> = OnceLock::new();
    if regex(&DRIVE, r"(?i)^[a-z]:").is_match(&normalized) {
        return None;
    }
    let caps = regex(
        &SCP,
        r"(?i)^(?:[^-@/\\:\s][^/\\:\s]*@)?(\[[0-9a-f:.]+\]|[^@:/\\\s\[\]]+):/?((?:[^/\s]| )+(?:/+(?:[^/\s]| )+)+)$",
    )
    .captures(&normalized)?;
    let host = caps.get(1)?.as_str();
    let raw_path = caps.get(2)?.as_str();
    static SLASHES: OnceLock<Regex> = OnceLock::new();
    let collapsed = regex(&SLASHES, r"/+").replace_all(raw_path, "/");
    let path = drop(&canonical_repository_path(&collapsed))
        .trim_end_matches('/')
        .to_owned();
    if !host.starts_with('[') {
        return Some((host.to_owned(), path));
    }
    let url = url::Url::parse(&format!("ssh://{host}")).ok()?;
    Some((url.host_str()?.to_owned(), path))
}

/// `normalizeGitRemoteUrl`: `host/path` for a remote that names a host, else the remote.
pub fn normalize_git_remote_url(value: &str) -> String {
    if let Some((helper, address)) = remote_helper(value) {
        return format!(
            "{}::{}",
            helper.to_lowercase(),
            normalize_git_remote_url(&address)
        );
    }
    if let Some((host, path)) = parse_git_remote_repository(value, false) {
        return format!("{host}/{path}");
    }
    let remote = lower_case_remote(value, true);
    static URL: OnceLock<Regex> = OnceLock::new();
    let Some(caps) =
        regex(&URL, r"^([a-z][a-z0-9+.-]*)://(?:([^/?#]*)@)?([^?#]*)").captures(&remote)
    else {
        return remote;
    };
    let scheme = caps.get(1).map_or("", |m| m.as_str());
    let userinfo = caps.get(2).map_or("", |m| m.as_str());
    let rest = caps.get(3).map_or("", |m| m.as_str());
    let user = userinfo.split(':').next().unwrap_or_default();
    let login = if scheme == "ssh" && !user.is_empty() {
        format!("{user}@")
    } else {
        String::new()
    };
    lower_case_remote(&format!("{scheme}://{login}{rest}"), true)
}

/// `userlessScpRemoteHost`.
pub fn userless_scp_remote_host(remote_url: &str) -> Option<String> {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    // TS's `(?!:)` lookahead has no regex-crate equivalent; the `::` helper form is refused here.
    let trimmed = remote_url.trim();
    let caps = regex(
        &PATTERN,
        r"^([^@:/\\\s-][^@:/\\\s]+):(/?(?:[^/\s]| )+(?:/+(?:[^/\s]| )+)*/*)$",
    )
    .captures(trimmed)?;
    if caps[2].starts_with(':') {
        return None;
    }
    Some(caps[1].to_owned())
}

/// `isSshRemoteUrl`.
pub fn is_ssh_remote_url(remote_url: &str) -> bool {
    static SCP_SSH: OnceLock<Regex> = OnceLock::new();
    let trimmed = remote_url.trim();
    regex(&SCP_SSH, r"^[^-@/\\:\s][^/\\:\s]*@[^@:/]+:").is_match(trimmed)
        || trimmed.to_lowercase().starts_with("ssh://")
        || userless_scp_remote_host(trimmed).is_some()
}

fn has_bracketed_host(text: &str) -> bool {
    let host_start = text.find("@[").map_or(0, |at| at + 1);
    text[host_start..].starts_with('[')
        && text.get(host_start + 1..).is_some_and(|t| t.contains(']'))
}

fn scp_remote_host(remote: &str) -> Option<String> {
    let colon = remote.find(':')?;
    if remote.contains("://") {
        return None;
    }
    if remote.find('/').is_some_and(|slash| slash < colon) {
        return None;
    }
    let user_host = &remote[..colon];
    if has_bracketed_host(remote) || has_bracketed_host(user_host) {
        return None;
    }
    if user_host.starts_with('-') || remote[colon + 1..].starts_with('-') {
        return None;
    }
    let at = user_host.rfind('@').filter(|&at| at > 0)?;
    let host = &user_host[at + 1..];
    (!host.trim().is_empty()).then(|| host.to_owned())
}

/// `parseGitRemoteHost`: the host with its port, and the bare hostname.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteHost {
    pub remote_url: String,
    pub host: String,
    pub hostname: String,
}

pub fn parse_git_remote_host(remote_url: &str) -> Option<RemoteHost> {
    let trimmed = remote_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let host = match scp_remote_host(trimmed).or_else(|| userless_scp_remote_host(trimmed)) {
        Some(host) => host.to_lowercase(),
        None => {
            let url = url::Url::parse(trimmed).ok()?;
            let hostname = url.host_str().unwrap_or_default();
            if url.scheme() == "ssh" {
                hostname.to_lowercase()
            } else {
                match url.port() {
                    Some(port) => format!("{hostname}:{port}"),
                    None => hostname.to_owned(),
                }
                .to_lowercase()
            }
        }
    };
    if host.is_empty() {
        return None;
    }
    let hostname = match url::Url::parse(&format!("https://{host}")) {
        Ok(url) => url.host_str().unwrap_or_default().to_lowercase(),
        Err(_) => {
            static PORT: OnceLock<Regex> = OnceLock::new();
            regex(&PORT, r":\d+$").replace(&host, "").to_lowercase()
        }
    };
    Some(RemoteHost {
        remote_url: trimmed.to_owned(),
        host,
        hostname,
    })
}

/// GitHub's `isGitHubHost`.
pub fn is_github_host(hostname: &str) -> bool {
    let host = hostname.to_lowercase();
    host == "github.com" || host.ends_with(".ghe.com") || host.split('.').any(|p| p == "github")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_remotes_like_t3() {
        assert_eq!(
            normalize_git_remote_url("git@github.com:Owner/Repo.git"),
            "github.com/owner/repo"
        );
        assert_eq!(
            normalize_git_remote_url("https://github.com/Owner/Repo.git/"),
            "github.com/owner/repo"
        );
        assert_eq!(
            normalize_git_remote_url("ssh://git@github.com:22/a/b"),
            "github.com/a/b"
        );
        assert_eq!(
            normalize_git_remote_url("https://host/a%20(b)/c"),
            "host/a%20(b)/c"
        );
        assert!(is_ssh_remote_url("git@github.com:a/b"));
        assert!(is_ssh_remote_url("github.com:a/b"));
        assert!(!is_ssh_remote_url("https://github.com/a/b"));
        let remote = parse_git_remote_host("https://ghe.example.com:8443/a/b").unwrap();
        assert_eq!(remote.host, "ghe.example.com:8443");
        assert_eq!(remote.hostname, "ghe.example.com");
    }
}
