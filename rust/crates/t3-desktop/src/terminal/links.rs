//! Links in terminal output (`terminal-links.ts`): `http(s)` URLs, and paths that the server
//! confirms exist (`filesystem.getMetadata`), with an optional `:line[:col]`. The web's pattern
//! also reads compiler positions such as `(12,3)`; this port covers the shapes shells and test
//! runners print most (`./a.ts:3:1`, `src/lib/x.rs`, `/abs/path`, `~/x`, `name.ext:3:1`).

use std::ops::Range;
use std::sync::LazyLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Url,
    Path,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub kind: Kind,
    pub text: String,
    /// Character columns in the scanned line.
    pub range: Range<usize>,
}

/// `LINK_CHAR`: anything but whitespace and the quotes that delimit links.
const LINK_CHAR: &str = r#"[^\s"'`<>“”‘’«»„‟‹›]"#;
/// `BARE_CHAR`.
const BARE_CHAR: &str = r"[\p{L}\p{M}\p{N}._$+@-]";

static URL: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(&format!(r"(?i)https?://{LINK_CHAR}+")).expect("url"));

static BARE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(&format!("^{BARE_CHAR}$")).expect("bare"));

/// A URL with any scheme (`redis://`, `file:///`): its tail is not a path.
static SCHEME_URL: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(&format!(r"[A-Za-z][A-Za-z\d+.-]+://{LINK_CHAR}+")).expect("scheme")
});

/// `FILE_PATH_PATTERN` without its lookbehinds, which [`extract`] checks by hand.
static PATH: LazyLock<regex::Regex> = LazyLock::new(|| {
    let segment = format!(r"(?:{BARE_CHAR}|\[{{1,2}}[\p{{L}}\p{{M}}\p{{N}}._-]+\]{{1,2}})");
    regex::Regex::new(&format!(
        r"(?:~[\\/]|\.{{1,2}}[\\/]|/|[A-Za-z]:[\\/]){LINK_CHAR}+|{BARE_CHAR}+(?:(?:[\\/]{segment}+)+|\.\p{{L}}[\p{{L}}\p{{M}}\p{{N}}_-]*(?::\d+:\d))(?::\d+){{0,2}}"
    ))
    .expect("path")
});

/// `TRAILING_PUNCTUATION_PATTERN`.
fn is_trailing_punctuation(c: char) -> bool {
    matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | '…')
}

/// `trimClosingDelimiters`: sentence punctuation and closers with no opener inside go.
fn trim_closing(value: &str) -> &str {
    let chars: Vec<(usize, char)> = value.char_indices().collect();
    let mut unmatched = vec![false; chars.len()];
    let mut depth = [0usize; 3];
    for (index, (_, c)) in chars.iter().enumerate() {
        let slot = match c {
            '(' | ')' => 0,
            '[' | ']' => 1,
            '{' | '}' => 2,
            _ => continue,
        };
        if matches!(c, '(' | '[' | '{') {
            depth[slot] += 1;
        } else if depth[slot] > 0 {
            depth[slot] -= 1;
        } else {
            unmatched[index] = true;
        }
    }
    let mut end = chars.len();
    while end > 0 && (unmatched[end - 1] || is_trailing_punctuation(chars[end - 1].1)) {
        end -= 1;
    }
    let byte_end = chars.get(end).map_or(value.len(), |(at, _)| *at);
    &value[..byte_end]
}

fn char_index(text: &str, byte: usize) -> usize {
    text[..byte].chars().count()
}

/// Every link in one line, left to right.
pub fn extract(line: &str) -> Vec<Link> {
    let mut links = Vec::new();
    let mut taken: Vec<Range<usize>> = Vec::new();
    for found in URL.find_iter(line) {
        let text = trim_closing(found.as_str());
        if text.len() <= "https://".len() {
            continue;
        }
        let start = found.start();
        taken.push(start..start + text.len());
        links.push(Link {
            kind: Kind::Url,
            text: text.to_owned(),
            range: char_index(line, start)..char_index(line, start + text.len()),
        });
    }
    for found in SCHEME_URL.find_iter(line) {
        taken.push(found.range());
    }
    for found in PATH.find_iter(line) {
        let start = found.start();
        // A bare path starts only at a segment boundary (the lookbehind).
        let before = line[..start].chars().next_back();
        if before.is_some_and(|c| BARE.is_match(c.encode_utf8(&mut [0; 4])) || c == '/') {
            continue;
        }
        let text = trim_closing(found.as_str());
        let end = start + text.len();
        if text.is_empty()
            || matches!(text, "/" | "./" | "../" | "~/")
            || taken
                .iter()
                .any(|range| range.start < end && start < range.end)
        {
            continue;
        }
        links.push(Link {
            kind: Kind::Path,
            text: text.to_owned(),
            range: char_index(line, start)..char_index(line, end),
        });
    }
    links.sort_by_key(|link| link.range.start);
    links
}

/// The link covering character column `column`, if any.
pub fn at(line: &str, column: usize) -> Option<Link> {
    extract(line)
        .into_iter()
        .find(|link| link.range.contains(&column))
}

/// `splitFilePathPosition`: the path and its `:line[:col]`.
pub fn split_position(text: &str) -> (&str, Option<&str>) {
    static POSITION: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?::\d+){1,2}$").expect("position"));
    match POSITION.find(text) {
        Some(found) if found.start() > 0 => (&text[..found.start()], Some(found.as_str())),
        _ => (text, None),
    }
}

/// `resolvePathLinkTarget`: the absolute path a terminal path names, keeping its position.
pub fn resolve(text: &str, cwd: &str, home: Option<&str>) -> String {
    let (path, position) = split_position(text);
    let resolved = if let Some(rest) = path.strip_prefix("~/") {
        match home {
            Some(home) => format!("{}/{rest}", home.trim_end_matches('/')),
            None => path.to_owned(),
        }
    } else if path.starts_with('/') {
        path.to_owned()
    } else {
        let mut rest = path;
        while let Some(stripped) = rest.strip_prefix("./") {
            rest = stripped;
        }
        format!("{}/{rest}", cwd.trim_end_matches('/'))
    };
    format!("{resolved}{}", position.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(line: &str) -> Vec<(Kind, String)> {
        extract(line)
            .into_iter()
            .map(|link| (link.kind, link.text))
            .collect()
    }

    #[test]
    fn urls_drop_trailing_punctuation_and_wrappers() {
        assert_eq!(
            texts("see (https://example.com/docs)."),
            vec![(Kind::Url, "https://example.com/docs".into())]
        );
        assert_eq!(
            texts("Local: http://localhost:5173/, network"),
            vec![(Kind::Url, "http://localhost:5173/".into())]
        );
        assert_eq!(
            texts("a https://en.wikipedia.org/wiki/Rust_(language) b"),
            vec![(
                Kind::Url,
                "https://en.wikipedia.org/wiki/Rust_(language)".into()
            )]
        );
    }

    #[test]
    fn paths_like_shells_print_them() {
        assert_eq!(
            texts("error at ./src/main.ts:12:4: boom"),
            vec![(Kind::Path, "./src/main.ts:12:4".into())]
        );
        assert_eq!(
            texts(" M src/lib/math.ts"),
            vec![(Kind::Path, "src/lib/math.ts".into())]
        );
        assert_eq!(
            texts("cd /home/me/repo && ls"),
            vec![(Kind::Path, "/home/me/repo".into())]
        );
        assert_eq!(
            texts("main.rs:4:2 warning"),
            vec![(Kind::Path, "main.rs:4:2".into())]
        );
        assert!(texts("just words and a.b here").is_empty());
        assert!(texts("redis://host/0").is_empty());
        assert_eq!(texts("a/b/c")[0].1, "a/b/c");
    }

    #[test]
    fn columns_are_characters() {
        let link = at("✓ ./a.rs ok", 4).expect("link");
        assert_eq!(link.range, 2..8);
        assert!(at("✓ ./a.rs ok", 9).is_none());
    }

    #[test]
    fn targets_resolve_against_the_cwd() {
        assert_eq!(
            resolve("./src/a.ts:3:1", "/repo", None),
            "/repo/src/a.ts:3:1"
        );
        assert_eq!(
            resolve("~/x.md", "/repo", Some("/home/me")),
            "/home/me/x.md"
        );
        assert_eq!(resolve("/etc/hosts", "/repo", None), "/etc/hosts");
    }
}
