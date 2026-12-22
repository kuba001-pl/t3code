//! `parseGitmodulesPaths`: the submodule paths a `.gitmodules` file declares.

use std::sync::LazyLock;

use indexmap::IndexMap;
use regex::Regex;

static SECTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?s)^\s*\[((?:"(?:\\.|[^"\\])*"|[^\]"])*)\]"#).expect("valid"));
static SUBMODULE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)^submodule(?:\.([a-z0-9.-]*))?(?:\s+"((?:\\.|[^"\\])*)")?$"#).expect("valid")
});
static ENTRY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)^\s*([a-z][a-z0-9-]*)\s*=(.*)$").expect("valid"));
static ESCAPED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)\\(.)").expect("valid"));

/// Relative to the file's folder, with `/` separators.
pub fn paths(text: &str) -> Vec<String> {
    let mut lines = text
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line));
    let mut paths: IndexMap<String, String> = IndexMap::new();
    let mut submodule: Option<String> = None;
    while let Some(line) = lines.next() {
        // Git allows a key, or another section, on the same line after a section header.
        let mut rest = line;
        while let Some(header) = SECTION.captures(rest) {
            let name = SUBMODULE.captures(&header[1]);
            let dotted = name
                .as_ref()
                .and_then(|name| name.get(1))
                .map(|name| name.as_str().to_lowercase());
            let quoted = name
                .as_ref()
                .and_then(|name| name.get(2))
                .map(|name| ESCAPED.replace_all(name.as_str(), "$1").into_owned());
            submodule = match (dotted, quoted) {
                (Some(dotted), Some(quoted)) => Some(format!("{dotted}.{quoted}")),
                (dotted, quoted) => dotted.or(quoted),
            };
            rest = &rest[header[0].len()..];
        }
        let Some((_, [key, first])) = ENTRY.captures(rest).map(|entry| entry.extract()) else {
            continue;
        };
        // Every value is read to its end: one can continue onto the next line.
        let value = value(first, &mut lines);
        if let Some(name) = &submodule
            && key.eq_ignore_ascii_case("path")
        {
            paths.insert(name.clone(), value.trim_end_matches('/').to_owned());
        }
    }
    paths
        .into_values()
        .filter(|path| !path.is_empty())
        .collect()
}

/// Git's value syntax: unquoted whitespace at either end is dropped, `#` or `;` outside quotes
/// starts a comment, and a backslash escapes a character or continues onto the next line.
fn value<'a>(first: &'a str, lines: &mut impl Iterator<Item = &'a str>) -> String {
    let mut raw = first.chars();
    let (mut value, mut blank, mut quoted) = (String::new(), String::new(), false);
    while let Some(char) = raw.next() {
        if !quoted && matches!(char, ' ' | '\t' | '\r') {
            if !value.is_empty() {
                blank.push(char);
            }
            continue;
        }
        if !quoted && matches!(char, '#' | ';') {
            break;
        }
        value.push_str(&std::mem::take(&mut blank));
        match char {
            '"' => quoted = !quoted,
            '\\' => match raw.next() {
                None => raw = lines.next().unwrap_or_default().chars(),
                Some('n') => value.push('\n'),
                Some('t') => value.push('\t'),
                Some('b') => value.push('\u{8}'),
                Some(other) => value.push(other),
            },
            other => value.push(other),
        }
    }
    value
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_what_git_reads() {
        let text = "[submodule \"a\"]\n\tpath = libs/a/ ; note\n[Submodule.B] path=\"b # c\"\r\n[submodule \"c\"]\n\turl = x\\\ny\n\tPATH = one\\\ntwo\n[core]\n\tpath = no\n";
        assert_eq!(super::paths(text), ["libs/a", "b # c", "onetwo"]);
    }
}
