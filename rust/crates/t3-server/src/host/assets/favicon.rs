//! `ProjectFaviconResolver` (`apps/server/src/project/ProjectFaviconResolver.ts`): the override
//! path, `t3.json` `iconPath`, well-known locations, then icons the project's HTML/root
//! components declare, with the same positive/negative cache lifetimes.

use std::collections::HashMap;
use std::io::{ErrorKind, Read};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::Value;

use crate::workspace::paths::{self, RootError};
use crate::workspace::wire::{io_defect, tagged_defect};

const CACHE_CAPACITY: usize = 512;
const SOURCE_SCAN_BYTES: u64 = 128 * 1024;
const POSITIVE_TTL: Duration = Duration::from_secs(10 * 60);
const NEGATIVE_TTL: Duration = Duration::from_secs(60);

const CANDIDATES: &[&str] = &[
    "favicon.svg",
    "favicon.ico",
    "favicon.png",
    "public/favicon.svg",
    "public/favicon.ico",
    "public/favicon.png",
    "web/public/favicon.svg",
    "web/public/favicon.ico",
    "web/public/favicon.png",
    "app/favicon.ico",
    "app/favicon.png",
    "app/icon.svg",
    "app/icon.png",
    "app/icon.ico",
    "src/favicon.ico",
    "src/favicon.svg",
    "src/app/favicon.ico",
    "src/app/icon.svg",
    "src/app/icon.png",
    "assets/icon.svg",
    "assets/icon.png",
    "assets/logo.svg",
    "assets/logo.png",
    ".idea/icon.svg",
    "Resources/AppIcon.icns",
    "AppIcon.icns",
];

const FALLBACK_CANDIDATES: &[&str] = &["web/favicon.png"];

const SOURCE_FILES: &[&str] = &[
    "index.html",
    "public/index.html",
    "app/routes/__root.tsx",
    "src/routes/__root.tsx",
    "app/root.tsx",
    "src/root.tsx",
    "src/index.html",
    "web/index.html",
];

/// `ProjectFaviconResolutionError`, as a `Defect` cause.
#[derive(Debug, Clone)]
pub struct ResolutionError {
    operation: &'static str,
    workspace_root: String,
    cause: Value,
    missing_root: bool,
}

impl ResolutionError {
    pub fn defect(&self) -> Value {
        tagged_defect(
            "ProjectFaviconResolutionError",
            format!(
                "Failed to resolve project favicon during {} for workspace {}.",
                self.operation, self.workspace_root
            ),
            Some(self.cause.clone()),
        )
    }
}

fn stat_error(root: &str, path: &str, error: &std::io::Error) -> ResolutionError {
    ResolutionError {
        operation: "stat-candidate",
        workspace_root: root.to_owned(),
        cause: io_defect(error, "stat", path),
        missing_root: false,
    }
}

/// `optionOnMissing`: ENOENT, ENOTDIR and ELOOP name no file.
fn is_missing(error: &std::io::Error) -> bool {
    error.kind() == ErrorKind::NotFound || matches!(error.raw_os_error(), Some(20 | 40))
}

fn find_existing_file(
    root: &str,
    candidates: &[String],
    filesystem: bool,
) -> Result<Option<String>, ResolutionError> {
    for relative in candidates {
        let absolute = if filesystem && paths::is_absolute(relative) {
            relative.clone()
        } else {
            match paths::resolve_within_root(root, relative) {
                Ok((absolute, _)) => absolute,
                Err(_) => continue,
            }
        };
        match std::fs::metadata(&absolute) {
            Ok(info) if info.is_file() => return Ok(Some(absolute)),
            Ok(_) => {}
            Err(error) if is_missing(&error) => {}
            Err(error) => return Err(stat_error(root, &absolute, &error)),
        }
    }
    Ok(None)
}

/// `safeDecodeURIComponent`.
pub(crate) fn safe_decode_uri_component(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let Some(byte) = value
                .get(index + 1..index + 3)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
            else {
                return value.to_owned();
            };
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| value.to_owned())
}

fn resolve_icon_href(href: &str, source_file: &str) -> Vec<String> {
    static EXTERNAL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)^(?:[a-z][a-z\d+.-]*:|//)").expect("regex"));
    let trimmed = href.trim();
    if EXTERNAL.is_match(trimmed) {
        return Vec::new();
    }
    let clean = safe_decode_uri_component(trimmed.strip_prefix('/').unwrap_or(trimmed));
    if clean.contains('\0') {
        return Vec::new();
    }
    let mut candidates = vec![paths::join(&["public", &clean]), clean.clone()];
    let html_dir = if source_file.ends_with(".html") {
        paths::dirname(source_file)
    } else {
        ".".into()
    };
    if html_dir != "." {
        let inner = if trimmed.starts_with('/') {
            paths::join(&["public", &clean])
        } else {
            clean
        };
        candidates.push(paths::join(&[&html_dir, &inner]));
    }
    candidates
}

/// Where HTML reads a numeric reference to a C1 control as Windows-1252; 0 where it does not.
const C1_REPLACEMENTS: [u16; 32] = [
    0x20ac, 0, 0x201a, 0x0192, 0x201e, 0x2026, 0x2020, 0x2021, 0x02c6, 0x2030, 0x0160, 0x2039,
    0x0152, 0, 0x017d, 0, 0, 0x2018, 0x2019, 0x201c, 0x201d, 0x2022, 0x2013, 0x2014, 0x02dc,
    0x2122, 0x0161, 0x203a, 0x0153, 0, 0x017e, 0x0178,
];

#[derive(serde::Deserialize)]
struct CharacterReferences {
    entities: HashMap<String, String>,
    /// Those HTML also reads without their `;`.
    legacy: Vec<String>,
}

/// `decodeHtmlAttribute`: HTML, unlike JSX, reads legacy names without `;` unless `=` or an
/// alphanumeric follows.
pub(crate) fn decode_html_attribute(value: &str, html: bool) -> String {
    static REFERENCES: LazyLock<CharacterReferences> = LazyLock::new(|| {
        serde_json::from_str(include_str!("../../../assets/html-entities.json")).expect("entities")
    });
    static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)&(?:([a-z][a-z\d]*)([;=]?)|#(?:(\d+)|x([a-f\d]+));?)").expect("regex")
    });
    if !value.contains('&') {
        return value.to_owned();
    }
    REFERENCE
        .replace_all(value, |captures: &regex::Captures| {
            if let Some(name) = captures.get(1).map(|name| name.as_str()) {
                let known = match &captures[2] {
                    ";" => true,
                    "" => html && REFERENCES.legacy.iter().any(|legacy| legacy == name),
                    _ => false,
                };
                let decoded = known.then(|| REFERENCES.entities.get(name)).flatten();
                return decoded.map_or_else(|| captures[0].to_owned(), String::clone);
            }
            let code = match (captures.get(3), captures.get(4)) {
                (Some(decimal), _) => decimal.as_str().parse::<u32>().ok(),
                (_, Some(hex)) => u32::from_str_radix(hex.as_str(), 16).ok(),
                _ => None,
            };
            let replaced = code
                .and_then(|code| code.checked_sub(0x80))
                .and_then(|index| C1_REPLACEMENTS.get(index as usize))
                .filter(|code| **code != 0)
                .map(|code| u32::from(*code));
            replaced
                .or(code)
                .and_then(char::from_u32)
                .filter(|c| *c != '\0')
                .unwrap_or('\u{FFFD}')
                .to_string()
        })
        .into_owned()
}

/// The `<link ...>` tags outside comments (`HTML_LINK_RE`): a quote opens a value only right
/// after `=`, so a `>` inside such a value does not end the tag.
fn link_tags(source: &str) -> Vec<&str> {
    let bytes = source.as_bytes();
    let mut tags = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'<' {
            index += 1;
            continue;
        }
        if source[index..].starts_with("<!--") {
            let rest = &source[index + 4..];
            index = if rest.starts_with('>') {
                index + 5
            } else if rest.starts_with("->") {
                index + 6
            } else {
                match (rest.find("-->"), rest.find("--!>")) {
                    (Some(a), Some(b)) if b < a => index + 4 + b + 4,
                    (Some(a), _) => index + 4 + a + 3,
                    (None, Some(b)) => index + 4 + b + 4,
                    (None, None) => bytes.len(),
                }
            };
            continue;
        }
        let is_link = source
            .get(index + 1..index + 5)
            .is_some_and(|name| name.eq_ignore_ascii_case("link"))
            && bytes
                .get(index + 5)
                .is_none_or(|b| !(b.is_ascii_alphanumeric() || *b == b'_'));
        if !is_link {
            index += 1;
            continue;
        }
        let mut cursor = index + 5;
        let mut end = None;
        while cursor < bytes.len() {
            match bytes[cursor] {
                b'>' => {
                    end = Some(cursor + 1);
                    break;
                }
                b'<' => break,
                b'=' => {
                    cursor += 1;
                    let mut probe = cursor;
                    while probe < bytes.len()
                        && matches!(bytes[probe], b'\t' | b'\n' | 0x0c | b'\r' | b' ')
                    {
                        probe += 1;
                    }
                    if let Some(&quote) = bytes.get(probe).filter(|b| **b == b'"' || **b == b'\'')
                        && let Some(close) = source[probe + 1..].find(quote as char)
                    {
                        cursor = probe + 1 + close + 1;
                    }
                }
                _ => cursor += 1,
            }
        }
        match end {
            Some(end) => {
                tags.push(&source[index..end]);
                index = end;
            }
            None => index += 1,
        }
    }
    tags
}

fn extract_icon_hrefs(text: &str, html: bool) -> Vec<String> {
    static ATTRIBUTE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"([^\t\n\x0c\r "'<>/=]+)(?:[\t\n\x0c\r ]*=[\t\n\x0c\r ]*(?:"([^"]*)"|'([^']*)'|([^\t\n\x0c\r >]+)))?"#)
            .expect("regex")
    });
    static ICON_REL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?i)(?:^|[\s,{]|\*/)(?:"rel"|'rel'|rel)\s*:\s*(?:"(?:[^"]*[\t\n\x0c\r ])?icon[\t\n\x0c\r "]|'(?:[^']*[\t\n\x0c\r ])?icon[\t\n\x0c\r '])"#,
        )
        .expect("regex")
    });
    static HREF_DOUBLE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)(?:^|[\s,{]|\*/)(?:"href"|'href'|href)\s*:\s*"((?:\\[^?#]|[^"\\?#])+)"#)
            .expect("regex")
    });
    static HREF_SINGLE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)(?:^|[\s,{]|\*/)(?:"href"|'href'|href)\s*:\s*'((?:\\[^?#]|[^'\\?#])+)"#)
            .expect("regex")
    });
    static ESCAPE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\\([\s\S])").expect("regex"));
    let mut hrefs = Vec::new();
    for tag in link_tags(text) {
        let mut attributes: HashMap<String, (String, bool)> = HashMap::new();
        for captures in ATTRIBUTE.captures_iter(&tag[5..]) {
            let key = captures[1].to_lowercase();
            if attributes.contains_key(&key) {
                continue;
            }
            let quoted = captures.get(2).or(captures.get(3));
            let value = quoted
                .or(captures.get(4))
                .map_or(String::new(), |m| m.as_str().to_owned());
            attributes.insert(key, (value, quoted.is_some()));
        }
        let Some((raw_rel, _)) = attributes.get("rel") else {
            continue;
        };
        let rel = if html {
            decode_html_attribute(raw_rel, true)
        } else {
            raw_rel.clone()
        }
        .to_lowercase();
        if !rel
            .split(['\t', '\n', '\x0c', '\r', ' '])
            .any(|t| t == "icon")
        {
            continue;
        }
        let Some((href, quoted)) = attributes.get("href") else {
            continue;
        };
        if !quoted && href.starts_with('{') {
            continue;
        }
        let decoded = if html {
            decode_html_attribute(href, true)
        } else {
            href.clone()
        };
        let path = decoded.split(['?', '#']).next().unwrap_or_default();
        if !path.is_empty() {
            hrefs.push(path.to_owned());
        }
    }
    for run in text.split('}') {
        if !ICON_REL.is_match(run) {
            continue;
        }
        let double = HREF_DOUBLE
            .captures(run)
            .map(|c| (c.get(0).map_or(0, |m| m.start()), c[1].to_owned(), '"'));
        let single = HREF_SINGLE
            .captures(run)
            .map(|c| (c.get(0).map_or(0, |m| m.start()), c[1].to_owned(), '\''));
        let found = match (double, single) {
            (Some(a), Some(b)) => Some(if b.0 < a.0 { b } else { a }),
            (a, b) => a.or(b),
        };
        if let Some((_, href, quote)) = found {
            hrefs.push(
                ESCAPE
                    .replace_all(&href, |c: &regex::Captures| {
                        if c[1].starts_with(quote) {
                            c[1].to_owned()
                        } else {
                            c[0].to_owned()
                        }
                    })
                    .into_owned(),
            );
        }
    }
    hrefs
}

fn find_icon_from_source(root: &str, source_file: &str) -> Result<Option<String>, ResolutionError> {
    let Ok((absolute, _)) = paths::resolve_within_root(root, source_file) else {
        return Ok(None);
    };
    match std::fs::metadata(&absolute) {
        Ok(info) if info.is_file() => {}
        Ok(_) => return Ok(None),
        Err(error) if is_missing(&error) => return Ok(None),
        Err(error) => return Err(stat_error(root, &absolute, &error)),
    }
    let mut bytes = Vec::new();
    let read = std::fs::File::open(&absolute)
        .and_then(|file| file.take(SOURCE_SCAN_BYTES).read_to_end(&mut bytes));
    match read {
        Ok(_) => {}
        Err(error) if is_missing(&error) => return Ok(None),
        Err(error) => {
            return Err(ResolutionError {
                operation: "read-source",
                workspace_root: root.to_owned(),
                cause: io_defect(&error, "open", &absolute),
                missing_root: false,
            });
        }
    }
    let text = String::from_utf8_lossy(&bytes);
    let candidates: Vec<String> = extract_icon_hrefs(&text, source_file.ends_with(".html"))
        .iter()
        .flat_map(|href| resolve_icon_href(href, source_file))
        .collect();
    find_existing_file(root, &candidates, false)
}

/// `t3.json` `iconPath`, when the file names one.
fn project_file_icon_path(root: &str) -> Option<String> {
    let text = std::fs::read_to_string(paths::join(&[root, "t3.json"])).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let icon = value.get("iconPath")?.as_str()?.trim();
    (!icon.is_empty()).then(|| icon.to_owned())
}

fn resolve_uncached(
    cwd: &str,
    favicon_path: Option<&str>,
) -> Result<Option<String>, ResolutionError> {
    let root = paths::normalize_workspace_root(cwd, false).map_err(|error| ResolutionError {
        operation: "normalize-workspace",
        workspace_root: cwd.to_owned(),
        missing_root: matches!(error, RootError::NotExists { .. }),
        cause: error.defect(),
    })?;
    if let Some(path) = favicon_path
        && let Some(found) = find_existing_file(&root, &[path.to_owned()], true)?
    {
        return Ok(Some(found));
    }
    if let Some(icon) = project_file_icon_path(&root)
        && let Some(found) = find_existing_file(&root, &[icon], false)?
    {
        return Ok(Some(found));
    }
    for candidate in CANDIDATES {
        if let Some(found) = find_existing_file(&root, &[(*candidate).to_owned()], false)? {
            return Ok(Some(found));
        }
    }
    for source in SOURCE_FILES {
        if let Some(found) = find_icon_from_source(&root, source)? {
            return Ok(Some(found));
        }
    }
    let fallback: Vec<String> = FALLBACK_CANDIDATES
        .iter()
        .map(|c| (*c).to_owned())
        .collect();
    find_existing_file(&root, &fallback, false)
}

type Entry = (Instant, Result<Option<String>, ResolutionError>);

static CACHE: LazyLock<Mutex<HashMap<String, Entry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn cached(
    key: &str,
    cwd: &str,
    favicon_path: Option<&str>,
) -> Result<Option<String>, ResolutionError> {
    let now = Instant::now();
    if let Some((expires, result)) = CACHE.lock().expect("favicon cache").get(key)
        && *expires > now
    {
        return result.clone();
    }
    let result = resolve_uncached(cwd, favicon_path);
    let ttl = match &result {
        Ok(Some(_)) => Some(POSITIVE_TTL),
        Ok(None) => Some(NEGATIVE_TTL),
        Err(error) if error.missing_root => Some(NEGATIVE_TTL),
        Err(_) => None,
    };
    let mut cache = CACHE.lock().expect("favicon cache");
    if let Some(ttl) = ttl {
        if cache.len() >= CACHE_CAPACITY {
            cache.retain(|_, (expires, _)| *expires > now);
            if cache.len() >= CACHE_CAPACITY
                && let Some(oldest) = cache
                    .iter()
                    .min_by_key(|(_, (e, _))| *e)
                    .map(|(k, _)| k.clone())
            {
                cache.remove(&oldest);
            }
        }
        cache.insert(key.to_owned(), (now + ttl, result.clone()));
    } else {
        cache.remove(key);
    }
    result
}

/// `ProjectFaviconResolver.resolvePath`: a cached hit is re-checked, and looked up again once gone.
pub fn resolve_path(
    cwd: &str,
    favicon_path: Option<&str>,
) -> Result<Option<String>, ResolutionError> {
    let key = format!("{}\0{cwd}", favicon_path.unwrap_or_default());
    let Some(path) = cached(&key, cwd, favicon_path)? else {
        return Ok(None);
    };
    match std::fs::metadata(&path) {
        Ok(info) if info.is_file() => return Ok(Some(path)),
        Ok(_) => {}
        Err(error) if is_missing(&error) => {}
        Err(error) => return Err(stat_error(cwd, &path, &error)),
    }
    CACHE.lock().expect("favicon cache").remove(&key);
    cached(&key, cwd, favicon_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_declared_icons_and_skips_comments() {
        let html = r#"<!-- <link rel="icon" href="/old.png"> --><link rel="shortcut icon" href="/fav.svg?v=2"><link rel=stylesheet href=x.css>"#;
        assert_eq!(extract_icon_hrefs(html, true), vec!["/fav.svg".to_owned()]);
        let tsx = r#"links: () => [{ rel: "icon", href: "/logo.png" }]"#;
        assert_eq!(extract_icon_hrefs(tsx, false), vec!["/logo.png".to_owned()]);
        assert_eq!(
            resolve_icon_href("/fav.svg", "src/index.html"),
            vec!["public/fav.svg", "fav.svg", "src/public/fav.svg"]
        );
        assert!(resolve_icon_href("https://x/y.png", "index.html").is_empty());
    }
}
