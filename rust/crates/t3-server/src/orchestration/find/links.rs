//! File links as the chat shows them (`packages/shared/src/markdownLinks.ts`, `fileLinks.ts`): a
//! path becomes a chip with the file's name, so Find looks for the name and not for the path.

use std::collections::HashMap;
use std::sync::LazyLock;

use fancy_regex::Regex as FancyRegex;
use icu_normalizer::ComposingNormalizerBorrowed;
use regex::Regex;

use crate::host::assets::mime;

macro_rules! pattern {
    ($name:ident, $source:expr) => {
        static $name: LazyLock<Regex> =
            LazyLock::new(|| Regex::new($source).expect("valid pattern"));
    };
}

pattern!(
    RELATIVE_PATH,
    r"^(?:[\p{L}\p{M}\p{N}._$+@()\[\]&',!#%?-]+(?: +[\p{L}\p{M}\p{N}._$+@()\[\]&',!#%?-]+)*/)+(?:[\p{L}\p{M}\p{N}._$+@()\[\]&',!#%?-]+(?: +[\p{L}\p{M}\p{N}._$+@()\[\]&',!#%?-]+)*(?::[0-9]+(?::[0-9]+|-[0-9]+)?)?)?$"
);
pattern!(
    RELATIVE_NAME,
    r"^[\p{L}\p{M}\p{N}._$+()\[\]&',!#%?-]+(?: +[\p{L}\p{M}\p{N}._$+()\[\]&',!#%?-]+)*\.[\p{L}\p{M}\p{N}_-]+(?::[0-9]+(?::[0-9]+|-[0-9]+)?)?$"
);
pattern!(SCHEME, r"^([A-Za-z][A-Za-z0-9+.-]*):(.*)$");
pattern!(POSITION, r":([0-9]+)(?::([0-9]+)|-([0-9]+))?$");
pattern!(HASH_POSITION, r"(?i)^#L([0-9]+)(?:C([0-9]+)|-L?([0-9]+))?$");
pattern!(HASH_AT_END, r"(?i)#L[0-9]+(?:C[0-9]+|-L?[0-9]+)?$");
pattern!(
    CODE_POSITION,
    r"(?i)(?::[0-9]+(?::[0-9]+|-[0-9]+)?|#L[0-9]+(?:C[0-9]+|-L?[0-9]+)?)$"
);
pattern!(POSITION_ONLY, r"^[0-9]+(?::[0-9]+|-[0-9]+)?$");
pattern!(CURRENCY, r"^~?\\\$[0-9]");
pattern!(SPACED_ROOT, r"^(?:/|~/|[A-Za-z]:[\\/]|\\\\)");
pattern!(ELIDED, r"(?:^|[\\/])(?:\.{3,}|…)(?:[\\/]|$)");
pattern!(EXTENSION, r"\.[A-Za-z0-9_-]+$");
pattern!(ANY_EXTENSION, r"\.[^./\\]+$");
pattern!(VERSION, r"[0-9]\.[0-9][^.]*$");
pattern!(NUMERIC, r"^[0-9]+(?:\.[0-9]+)+$");
/// `SCRIPT_PUNCTUATION`: CJK, halfwidth and fullwidth marks, and the Arabic script's.
const SCRIPT_MARK: &str = r"[[\x{3000}-\x{303F}\x{FF00}-\x{FFEF}،؛؟۔]&&[\p{P}\p{S}]]";
static SCRIPT_MARKS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("^{SCRIPT_MARK}$")).expect("valid pattern"));
static SPACED_BODY: LazyLock<FancyRegex> = LazyLock::new(|| {
    FancyRegex::new(
        r"^(?:[\p{L}\p{M}\p{N}._$+@()\[\]-]+(?: +(?!-+\p{L})[\p{L}\p{M}\p{N}._$+@()\[\]-]+)*(?:[\\/]|$))+$",
    )
    .expect("valid pattern")
});
static BARE_PATH: LazyLock<FancyRegex> = LazyLock::new(|| {
    let quotes = "“”‘’‚‛«»„‟‹›";
    let separator = format!("[,;]|{SCRIPT_MARK}");
    FancyRegex::new(&format!(
        "(^|[\\s(\\[\"'{quotes}]|{separator})(/(?:(?!(?:{separator})/)[^\\s<>\"'{quotes}`])+)"
    ))
    .expect("valid pattern")
});

const POSIX_ROOTS: &[&str] = &[
    "/Users/",
    "/home/",
    "/tmp/",
    "/var/",
    "/etc/",
    "/opt/",
    "/mnt/",
    "/Volumes/",
    "/private/",
    "/root/",
    "/usr/",
    "/bin/",
    "/sbin/",
    "/lib/",
    "/lib64/",
    "/srv/",
    "/dev/",
    "/proc/",
    "/sys/",
    "/run/",
    "/boot/",
    "/media/",
    "/workspace/",
    "/workspaces/",
];
const BARE_FILE_NAMES: &[&str] = &[
    "Makefile",
    "makefile",
    "GNUmakefile",
    "Dockerfile",
    "Containerfile",
    "Justfile",
    "justfile",
    "Rakefile",
    "Gemfile",
    "Procfile",
    "Brewfile",
    "Caddyfile",
    "Vagrantfile",
    "Jenkinsfile",
    "Podfile",
    "Fastfile",
    "BUILD",
    "WORKSPACE",
    "LICENSE",
    "LICENCE",
    "COPYING",
    "NOTICE",
    "AUTHORS",
    "CONTRIBUTORS",
    "CHANGELOG",
    "README",
    "CODEOWNERS",
];
const GENERIC_TLDS: &[&str] = &[
    "com", "net", "org", "io", "dev", "app", "ai", "co", "edu", "gov", "mil", "info", "biz", "xyz",
    "me", "tv", "gg", "chat", "cloud", "site", "online", "tech", "store", "link",
];
const COUNTRY_TLDS: &[&str] = &[
    "uk", "de", "fr", "nl", "se", "no", "fi", "dk", "pl", "ch", "at", "be", "es", "it", "pt", "eu",
    "us", "ca", "au", "nz", "jp", "kr", "cn", "br", "ru", "mx", "ie", "cz", "tr", "sg", "hk", "cc",
];

fn is_separator(character: char) -> bool {
    matches!(character, '/' | '\\')
}

fn has_drive(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\')
}

pub fn is_windows_absolute(path: &str) -> bool {
    path.starts_with("\\\\")
        || has_drive(path)
        || (path.len() == 2
            && path.ends_with(':')
            && path.starts_with(|c: char| c.is_ascii_alphabetic()))
}

/// A `//host` or `\\host` share, which a client must not reach on an agent's word.
fn is_network(path: &str) -> bool {
    let mut characters = path.chars();
    characters.next().is_some_and(is_separator) && characters.next().is_some_and(is_separator)
}

fn is_absolute(path: &str) -> bool {
    path.starts_with('/') || is_windows_absolute(path)
}

fn is_host_path(path: &str) -> bool {
    is_absolute(path) || path.starts_with("~/") || path.starts_with("~\\")
}

fn starts_relative(path: &str) -> bool {
    path.starts_with("~/") || path.starts_with("./") || path.starts_with("../")
}

/// `/C:/x`, as URL parsers write a drive path.
fn without_drive_slash(path: &str) -> &str {
    match path.strip_prefix('/') {
        Some(rest) if has_drive(rest) => rest,
        _ => path,
    }
}

fn is_posix_absolute(path: &str) -> bool {
    path.starts_with('/') && !is_network(path) && without_drive_slash(path) == path
}

pub fn basename(path: &str) -> &str {
    let separator = |c: char| c == '/' || (c == '\\' && !is_posix_absolute(path));
    let trimmed = path.trim_end_matches(separator);
    if trimmed.is_empty() {
        return path;
    }
    trimmed.rsplit(separator).next().unwrap_or(trimmed)
}

fn decode(text: &str) -> String {
    if !text.contains('%') {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] != b'%' {
            out.push(bytes[at]);
            at += 1;
            continue;
        }
        let Some(byte) = text
            .get(at + 1..at + 3)
            .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        else {
            return text.to_owned();
        };
        out.push(byte);
        at += 3;
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_owned())
}

#[derive(Clone, Default, PartialEq)]
pub struct Position {
    pub path: String,
    line: Option<u64>,
    column: Option<u64>,
    end_line: Option<u64>,
}

/// `splitFilePathPosition`.
fn split_position(path: &str, hash: &str) -> Position {
    let suffix = POSITION.captures(path);
    let is_suffix = suffix.is_some();
    let Some(captures) = suffix.or_else(|| HASH_POSITION.captures(hash)) else {
        return Position {
            path: path.to_owned(),
            ..Position::default()
        };
    };
    let number = |group: usize| -> Option<u64> { captures.get(group)?.as_str().parse().ok() };
    let line = number(1).filter(|line| *line > 0);
    Position {
        path: if is_suffix {
            path[..captures.get(0).map_or(path.len(), |found| found.start())].to_owned()
        } else {
            path.to_owned()
        },
        line,
        column: number(2).filter(|column| *column > 0),
        end_line: number(3).filter(|end| line.is_some_and(|line| *end > line)),
    }
}

fn split_hash(target: &str) -> (&str, &str) {
    let (with_search, hash) = match target.find('#') {
        Some(at) => target.split_at(at),
        None => (target, ""),
    };
    (with_search.split('?').next().unwrap_or(with_search), hash)
}

fn trim_ascii(text: &str) -> &str {
    text.trim_matches([' ', '\t', '\r', '\n'])
}

pub fn destination(value: &str) -> &str {
    let trimmed = trim_ascii(value);
    trimmed
        .strip_prefix('<')
        .and_then(|inner| inner.strip_suffix('>'))
        .unwrap_or(trimmed)
}

/// `parseMarkdownSandboxFileLink`: a file on the thread's host, never a share.
pub fn sandbox_file(href: &str) -> Option<Position> {
    let rest = href
        .get(..8)
        .filter(|scheme| scheme.eq_ignore_ascii_case("sandbox:"))
        .map(|_| &href[8..])
        .filter(|rest| rest.starts_with('/') || has_drive(rest))?;
    let (path, hash) = split_hash(rest);
    let path = decode(path);
    if path.len() < 2 || is_network(&path) || path.contains(['\0', '\t', '\r', '\n']) {
        return None;
    }
    let position = split_position(without_drive_slash(&path), &decode(hash));
    (!ELIDED.is_match(&position.path)).then_some(position)
}

/// `parseFileUrlHref`: a local file's encoded path, or a share for any other host.
fn file_url(href: &str) -> Option<(String, String)> {
    let url = url::Url::parse(href)
        .ok()
        .filter(|url| url.scheme() == "file")?;
    let path = match url.host_str().filter(|host| !host.is_empty()) {
        Some(host) if host != "localhost" => {
            format!("\\\\{host}{}", url.path().replace('/', "\\"))
        }
        _ => url.path().to_owned(),
    };
    let hash = url
        .fragment()
        .map(|fragment| format!("#{fragment}"))
        .unwrap_or_default();
    Some((without_drive_slash(&path).to_owned(), hash))
}

/// `parseMarkdownFileLink`.
fn parse(href: &str) -> Option<Position> {
    let target = destination(href);
    if target.is_empty() || target.starts_with('#') || target.starts_with("//") {
        return None;
    }
    if let Some(position) = sandbox_file(target) {
        return Some(position);
    }
    let from_url = target
        .get(..5)
        .filter(|scheme| scheme.eq_ignore_ascii_case("file:"))
        .and_then(|_| file_url(target));
    let is_url = from_url.is_some();
    let (path, hash) = from_url.unwrap_or_else(|| {
        let (path, hash) = split_hash(target);
        (path.to_owned(), hash.to_owned())
    });
    let decoded = decode(trim_ascii(&path));
    let visible = decoded.trim_start_matches(|c: char| {
        matches!(c, '\u{200b}'..='\u{200d}' | '\u{2060}' | '\u{feff}')
    });
    // Models sometimes put a zero-width character before an absolute path.
    let path = if (visible.starts_with('/') && !is_network(visible)) || has_drive(visible) {
        visible
    } else {
        &decoded
    };
    let path = without_drive_slash(path);
    let hash = decode(trim_ascii(&hash));
    if path.is_empty() || has_external_scheme(path) {
        return None;
    }
    let position = parse_path(path, &hash, is_url);
    if position.is_some() || path.starts_with(is_separator) || is_windows_absolute(path) {
        return position;
    }
    if CURRENCY.is_match(path) || !path.contains('\\') {
        return None;
    }
    parse_path(&path.replace('\\', "/"), &hash, false)
}

fn parse_path(path: &str, hash: &str, is_url: bool) -> Option<Position> {
    let position = split_position(path, hash);
    (!ELIDED.is_match(&position.path) && (is_url || looks_like_file(&position.path, path)))
        .then_some(position)
}

fn looks_like_file(path: &str, authored: &str) -> bool {
    if is_windows_absolute(path) || starts_relative(path) {
        return true;
    }
    if path.starts_with('/') {
        let name = authored.rsplit('/').next().unwrap_or_default();
        return POSIX_ROOTS.iter().any(|root| authored.starts_with(root))
            || POSITION.is_match(authored)
            || BARE_FILE_NAMES.contains(&name)
            || EXTENSION.is_match(name.trim_end());
    }
    BARE_FILE_NAMES.contains(&path)
        || RELATIVE_PATH.is_match(authored)
        || RELATIVE_NAME.is_match(path)
}

fn has_external_scheme(path: &str) -> bool {
    if is_windows_absolute(path) {
        return false;
    }
    SCHEME.captures(path).is_some_and(|captures| {
        let rest = captures.get(2).map_or("", |rest| rest.as_str());
        rest.starts_with("//") || !POSITION_ONLY.is_match(rest)
    })
}

/// Whether `path` is the folder `root` or inside it.
fn is_within(path: &str, root: &str) -> bool {
    let normal = |text: &str| {
        without_drive_slash(&text.replace('\\', "/"))
            .to_lowercase()
            .trim_end_matches('/')
            .to_owned()
    };
    let (path, root) = (normal(path), normal(root));
    let Some(rest) = path.strip_prefix(&root) else {
        return false;
    };
    let mut depth = 0_i32;
    (rest.is_empty() || rest.starts_with('/'))
        && rest.split('/').all(|segment| {
            depth += match segment {
                ".." => -1,
                "" | "." => 0,
                _ => 1,
            };
            depth >= 0
        })
}

/// Whether `parseMarkdownFileLink` takes `href` for a file.
pub fn is_file(href: &str) -> bool {
    parse(href).is_some()
}

/// `resolveMarkdownFileLink`: the file a link opens from `cwd`, or none for any other link.
pub fn resolve(href: &str, cwd: Option<&str>) -> Option<Position> {
    let source = parse(href)?;
    let path = &source.path;
    if is_absolute(path) {
        // Opening a share makes Windows sign in to its host, so only the project's own counts.
        return (!is_network(path) || cwd.is_some_and(|cwd| is_within(path, cwd)))
            .then_some(source);
    }
    let cwd = cwd?;
    let path = match path.strip_prefix("~/") {
        Some(rest) => home_of(cwd).map_or_else(|| path.clone(), |home| format!("{home}/{rest}")),
        None => join(path, cwd),
    };
    Some(Position { path, ..source })
}

fn home_of(cwd: &str) -> Option<String> {
    for root in ["/Users/", "/home/"] {
        if let Some(name) = cwd
            .strip_prefix(root)
            .and_then(|rest| rest.split('/').next())
            .filter(|name| !name.is_empty())
        {
            return Some(format!("{root}{name}"));
        }
    }
    (cwd == "/root" || cwd.starts_with("/root/")).then(|| "/root".to_owned())
}

/// `resolveMarkdownLinkPath`: `.` and `..` collapse as they do in a URL.
fn join(path: &str, base: &str) -> String {
    let windows = is_windows_absolute(base);
    let separator = if windows { '\\' } else { '/' };
    let is_base_separator = |c: char| c == '/' || (windows && c == '\\');
    let mut relative = path;
    while let Some(rest) = relative.strip_prefix("./") {
        relative = rest;
    }
    let joined = format!(
        "{}{separator}{}",
        base.trim_end_matches(is_base_separator),
        relative
            .trim_start_matches('/')
            .replace('/', separator.encode_utf8(&mut [0; 4]))
    );
    if windows || !path.split('/').any(|part| part == "." || part == "..") {
        return joined;
    }
    let mut parts: Vec<&str> = base
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_none_or(|last| *last == "..") {
                    return joined;
                }
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    let trailing = if !parts.is_empty() && path.ends_with('/') {
        "/"
    } else {
        ""
    };
    format!("/{}{trailing}", parts.join("/"))
}

/// `inlineCodeFilePathCandidate`: inline code that names a file.
pub fn code_candidate(code: &str) -> Option<String> {
    let trimmed = crate::mcp_oauth::js_trim(code);
    if trimmed.is_empty() || trimmed.contains(['`', '<', '>']) {
        return None;
    }
    if trimmed.contains(super::matches::is_space) && !is_spaced_path(trimmed) {
        return None;
    }
    if CURRENCY.is_match(trimmed) {
        return None;
    }
    let candidate = if is_windows_absolute(trimmed) {
        trimmed.to_owned()
    } else {
        trimmed.replace('\\', "/")
    };
    let position = CODE_POSITION.find(&candidate);
    let has_position = position.is_some();
    let bare = position.map_or(candidate.as_str(), |found| &candidate[..found.start()]);
    if (position.is_some_and(|found| found.as_str().starts_with('#')) && bare.contains('#'))
        || (!has_position && !candidate.contains(is_separator))
        || ELIDED.is_match(bare)
    {
        return None;
    }
    if starts_relative(&candidate) || candidate.starts_with('/') || is_windows_absolute(&candidate)
    {
        return Some(candidate);
    }
    if bare.ends_with('/')
        || decode(split_hash(bare).0).contains(['&', '\'', ',', '!', '#', '%', '?'])
    {
        return None;
    }
    if looks_like_host(bare.split('/').next().unwrap_or(bare), has_position) {
        return None;
    }
    let name = bare
        .trim_end_matches(is_separator)
        .rsplit(is_separator)
        .next()
        .unwrap_or_default();
    let is_bare_file = BARE_FILE_NAMES.contains(&name);
    let is_file = !VERSION.is_match(name)
        && (EXTENSION.is_match(name)
            || is_bare_file
            || (has_position && (!bare.contains('/') || ANY_EXTENSION.is_match(name))));
    is_file.then_some(candidate)
}

fn is_spaced_path(text: &str) -> bool {
    let Some(root) = SPACED_ROOT.find(text) else {
        return false;
    };
    let body = CODE_POSITION.replace(&text[root.end()..], "").into_owned();
    if !SPACED_BODY.is_match(&body).unwrap_or(false) {
        return false;
    }
    let Some(space) = body.find(' ') else {
        return false;
    };
    let mut folders: Vec<&str> = body[..space].split(is_separator).collect();
    folders.pop();
    if folders
        .iter()
        .any(|folder| matches!(*folder, "bin" | "sbin"))
    {
        return false;
    }
    let space_in_folder = body[space..].contains(is_separator);
    if root.as_str() == "\\\\" && folders.len() < if space_in_folder { 1 } else { 2 } {
        return false;
    }
    let under_user = ["Users", "home"].iter().any(|name| {
        body.strip_prefix(name)
            .is_some_and(|rest| rest.starts_with(is_separator))
    });
    if !space_in_folder && root.as_str() == "/" && !under_user {
        return false;
    }
    let name = body.rsplit(is_separator).next().unwrap_or_default();
    name.is_empty() || EXTENSION.is_match(name) || BARE_FILE_NAMES.contains(&name)
}

fn looks_like_host(segment: &str, has_position: bool) -> bool {
    if segment.starts_with('.') {
        return false;
    }
    let lowered = segment.to_lowercase();
    if lowered == "localhost" || NUMERIC.is_match(segment) {
        return true;
    }
    match lowered.rsplit_once('.') {
        Some((_, last)) => {
            GENERIC_TLDS.contains(&last) || (!has_position && COUNTRY_TLDS.contains(&last))
        }
        None => false,
    }
}

/// `isMarkdownFileLinkLabel`: whether a link's label is only its path, which a chip replaces.
pub fn is_path_label(label: &str, href: &str) -> bool {
    let Some(target) = parse(href) else {
        return false;
    };
    let windows = is_windows_absolute(&target.path);
    let normal = |path: &str| {
        let path = path.replace('\\', "/");
        let path = path
            .strip_prefix("./")
            .unwrap_or(&path)
            .trim_end_matches('/');
        if windows {
            path.to_lowercase()
        } else {
            path.to_owned()
        }
    };
    let path = normal(&target.path);
    let matches = |label: &Position| {
        let same = |label: Option<u64>, target: Option<u64>| label.is_none() || label == target;
        let name = normal(&label.path);
        same(label.line, target.line)
            && same(label.column, target.column)
            && same(label.end_line, target.end_line)
            && (name.is_empty() || path == name || path.ends_with(&format!("/{name}")))
    };
    let trimmed = crate::mcp_oauth::js_trim(label);
    if let Some(hash) = trimmed.rfind('#') {
        let anchored = split_position(&trimmed[..hash], &trimmed[hash..]);
        if anchored.line.is_some() && anchored.path == trimmed[..hash] && matches(&anchored) {
            return true;
        }
    }
    matches(&split_position(trimmed, ""))
        || (!trimmed.is_empty() && matches(&split_position(label, "")))
}

/// The folders that tell apart the same-named files one message mentions.
pub struct Suffixes(HashMap<String, String>);

fn key(path: &str) -> String {
    if is_posix_absolute(path) {
        path.to_owned()
    } else {
        path.replace('\\', "/")
    }
}

fn compose(text: &str) -> String {
    ComposingNormalizerBorrowed::new_nfc()
        .normalize(text)
        .into_owned()
}

impl Suffixes {
    /// `buildFileLinkParentSuffixByPath`.
    pub fn new(paths: &[String]) -> Self {
        let mut groups: HashMap<String, Vec<String>> = HashMap::new();
        for path in paths {
            let key = key(path);
            let Some(name) = key.rsplit('/').find(|part| !part.is_empty()) else {
                continue;
            };
            let group = groups.entry(compose(name)).or_default();
            if !group.contains(&key) {
                group.push(key);
            }
        }
        let mut suffixes = HashMap::new();
        for group in groups.into_values().filter(|group| group.len() > 1) {
            let parents: Vec<Vec<String>> = group
                .iter()
                .map(|path| {
                    let mut parts: Vec<String> = compose(path)
                        .split('/')
                        .filter(|part| !part.is_empty())
                        .map(str::to_owned)
                        .collect();
                    parts.pop();
                    parts
                })
                .collect();
            let ending = |parts: &[String], depth: usize| parts[parts.len() - depth..].join("/");
            let mut counts: HashMap<String, usize> = HashMap::new();
            for parts in &parents {
                for depth in 1..=parts.len() {
                    *counts.entry(ending(parts, depth)).or_default() += 1;
                }
            }
            for (path, parts) in group.iter().zip(&parents) {
                if parts.is_empty() {
                    continue;
                }
                let unique = (1..=parts.len())
                    .find(|depth| counts.get(&ending(parts, *depth)) == Some(&1))
                    .unwrap_or(parts.len());
                suffixes.insert(path.clone(), ending(parts, unique.max(2).min(parts.len())));
            }
        }
        Self(suffixes)
    }

    /// `fileLinkLabel`: `name · folder · L12`.
    pub fn label(&self, file: &Position) -> String {
        let mut label = basename(&file.path).to_owned();
        if let Some(folder) = self.0.get(&key(&file.path)) {
            label.push_str(&format!(" · {folder}"));
        }
        if let Some(line) = file.line {
            label.push_str(&format!(" · L{line}"));
            if let Some(end) = file.end_line {
                label.push_str(&format!("–{end}"));
            } else if let Some(column) = file.column {
                label.push_str(&format!(":C{column}"));
            }
        }
        compose(&label)
    }
}

fn is_script_mark(character: char) -> bool {
    !character.is_ascii() && SCRIPT_MARKS.is_match(character.encode_utf8(&mut [0; 4]))
}

/// The file a bare path in prose names, without the punctuation that ends its sentence.
fn bare_file(source: &str) -> Option<&str> {
    let count = |mark: char| source.matches(mark).count() as i64;
    let mut parentheses = count('(') - count(')');
    let mut brackets = count('[') - count(']');
    let mut path = source;
    while let Some(last) = path.chars().next_back() {
        if last == ')' && parentheses < 0 {
            parentheses += 1;
        } else if last == ']' && brackets < 0 {
            brackets += 1;
        } else if !".,;!?:…".contains(last) && !is_script_mark(last) {
            break;
        }
        path = &path[..path.len() - last.len_utf8()];
    }
    if path.ends_with('/') && source[path.len()..].starts_with("...") {
        return None;
    }
    let has_position = POSITION.is_match(path);
    if !has_position && !POSIX_ROOTS.iter().any(|root| path.starts_with(root)) {
        return None;
    }
    let hash = HASH_AT_END.find(path);
    let file = hash.map_or(path, |hash| &path[..hash.start()]);
    let name = file.rsplit('/').next().unwrap_or_default();
    if !has_position && !EXTENSION.is_match(name) && !BARE_FILE_NAMES.contains(&name) {
        return None;
    }
    if hash.is_some() && file.contains(['?', '#']) {
        return None;
    }
    let parsed = parse(path)?;
    (hash.is_none() || parsed.line.is_some()).then_some(path)
}

/// `absoluteFilePathMatches`: where prose names a file by its full path.
pub fn bare_paths(text: &str) -> Vec<(usize, &str)> {
    let mut found = Vec::new();
    if !text.contains('/') {
        return found;
    }
    for captures in BARE_PATH.captures_iter(text).flatten() {
        let Some(path) = captures.get(2) else {
            continue;
        };
        let mut source = path.as_str();
        // ASCII text that runs into a CJK mark ends there.
        if let Some((at, _)) = source
            .char_indices()
            .find(|(_, character)| !character.is_ascii_graphic())
            .filter(|(at, character)| *at > 0 && is_script_mark(*character))
        {
            source = &source[..at];
        }
        let name = source.rfind('/').map_or(0, |at| at + 1);
        // A name may hold a dash, so prose after one is cut off only when the whole is no file.
        let file = bare_file(source).or_else(|| {
            source[name..]
                .match_indices(['\u{2013}', '\u{2014}'])
                .map(|(at, _)| name + at)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .take(9)
                .find_map(|at| bare_file(&source[..at]))
        });
        if let Some(file) = file {
            found.push((path.start(), file));
        }
    }
    found
}

/// `shouldRenderMarkdownImageAsFileLink`: a workspace file that is no picture, video or sound.
pub fn image_is_file(source: &str, cwd: Option<&str>) -> bool {
    let source = destination(source);
    let lowered = source.to_ascii_lowercase();
    if source.is_empty()
        || source.starts_with(['#', '?'])
        || ["http:", "https:", "data:", "blob:", "//"]
            .iter()
            .any(|direct| lowered.starts_with(direct))
    {
        return false;
    }
    let path = if lowered.starts_with("file:") {
        match file_url(source) {
            Some((path, _)) => decode(&path),
            None => return false,
        }
    } else {
        without_drive_slash(&decode(split_hash(source).0)).to_owned()
    };
    let is_host_file = lowered.starts_with("file:") || is_absolute(&path);
    let is_workspace_file = if is_host_file {
        !is_network(&path) || cwd.is_some_and(|cwd| is_within(&path, cwd))
    } else {
        !path.is_empty() && !SCHEME.is_match(&path) && !is_host_path(&path) && cwd.is_some()
    };
    let name = basename(&path);
    let extension = name.rfind('.').map_or("", |dot| &name[dot..]);
    is_workspace_file
        && mime::media_mime_type_from_extension(extension).is_none()
        && mime::audio_mime_type_from_extension(extension).is_none()
}
