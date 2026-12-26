//! `service.env` in a T3 home: what the background service adds to its environment. Read as
//! Node's `util.parseEnv` reads it, and changed line by line (`upsertServiceEnv` in
//! `cli/service.ts`).

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use crate::cli::Failure;

pub const FILE: &str = "service.env";
const SPACE: [char; 3] = [' ', '\t', '\n'];

/// The entries, where a later line for the same name wins.
pub fn parse(text: &str) -> Vec<(String, String)> {
    let text = text.replace('\r', "");
    let mut rest = text.trim_matches(SPACE);
    let mut entries: Vec<(String, String)> = Vec::new();
    let after_line = |rest: &str| rest.find('\n').map_or(rest.len(), |end| end + 1);
    while !rest.is_empty() {
        let equals = rest
            .find(['=', '\n'])
            .filter(|&at| rest[at..].starts_with('='));
        let Some(equals) = equals.filter(|_| !rest.starts_with(['#', '\n'])) else {
            rest = rest[after_line(rest)..].trim_start_matches(SPACE);
            continue;
        };
        let key = rest[..equals].trim_matches(SPACE);
        let key = key
            .strip_prefix("export ")
            .unwrap_or(key)
            .trim_matches(SPACE);
        rest = &rest[equals + 1..];
        let value;
        if rest.starts_with('\n') {
            value = String::new();
        } else {
            // This also skips a line end, so a value of spaces takes the next line.
            rest = rest.trim_start_matches(SPACE);
            let quote = rest.chars().next().filter(|c| "\"'`".contains(*c));
            let closing = quote.and_then(|quote| Some((quote, rest[1..].find(quote)?)));
            if let Some((quote, length)) = closing {
                let quoted = &rest[1..=length];
                value = if quote == '"' {
                    quoted.replace("\\n", "\n")
                } else {
                    quoted.to_owned()
                };
                rest = &rest[length + 2..];
            } else {
                let line = rest.split('\n').next().unwrap_or_default();
                let plain = match quote {
                    Some(_) => line,
                    None => line.split('#').next().unwrap_or_default(),
                };
                value = plain.trim_matches(SPACE).to_owned();
            }
        }
        rest = rest[after_line(rest)..].trim_start_matches(SPACE);
        if key.is_empty() {
            continue;
        }
        match entries.iter_mut().find(|(known, _)| known == key) {
            Some(entry) => entry.1 = value,
            None => entries.push((key.to_owned(), value)),
        }
    }
    entries
}

/// `text` with `name` set, or removed, and every other line as the user wrote it.
fn upsert(text: &str, name: &str, value: Option<&str>) -> String {
    static KEY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\s*(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*=").expect("key pattern")
    });
    let source: Vec<&str> = text.split('\n').collect();
    let mut lines: Vec<String> = Vec::new();
    let mut written = false;
    let (mut index, mut offset) = (0, 0);
    while let Some(line) = source.get(index) {
        let mut end = index + 1;
        let key = KEY.captures(line);
        if let Some(key) = &key {
            // A quoted value runs to its closing quote across lines.
            let rest = line[key[0].len()..].trim_start_matches([' ', '\t', '\r']);
            if let Some(quote) = rest.chars().next().filter(|c| "\"'`".contains(*c))
                && !rest[1..].contains(quote)
            {
                let after = &text[offset + line.len()..];
                if let Some(closing) = after.find(quote) {
                    end += after[..closing].matches('\n').count();
                }
            }
        }
        let span = source[index..end].join("\n");
        offset += span.len() + 1;
        index = end;
        if key.is_none_or(|key| &key[1] != name) {
            lines.push(span);
        } else if let Some(value) = value.filter(|_| !written) {
            written = true;
            lines.push(format!("{name}={value}"));
        }
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    if let Some(value) = value.filter(|_| !written) {
        lines.push(format!("{name}={value}"));
    }
    if lines.is_empty() {
        return String::new();
    }
    lines.join("\n") + "\n"
}

pub struct ServiceEnv {
    path: PathBuf,
    text: String,
    entries: Vec<(String, String)>,
}

impl ServiceEnv {
    pub fn read(base_dir: &Path) -> Result<Self, Failure> {
        let path = base_dir.join(FILE);
        let text = match std::fs::read(&path) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(Failure::error("PlatformError", error)),
        };
        Ok(Self {
            entries: parse(&text),
            path,
            text,
        })
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        let entry = self.entries.iter().find(|(known, _)| known == name);
        entry.map(|(_, value)| &**value)
    }

    pub fn set(&self, name: &str, value: Option<&str>) -> Result<(), Failure> {
        let next = upsert(&self.text, name, value);
        if next == self.text {
            return Ok(());
        }
        std::fs::write(&self.path, next).map_err(|error| Failure::error("PlatformError", error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each answer is what `util.parseEnv` of Node 26 gives.
    #[test]
    fn env_files_read_as_node_reads_them() {
        for (text, expected) in [
            ("A=  \nB=1", &[("A", "B=1")][..]),
            ("A=\nB=1", &[("A", ""), ("B", "1")]),
            ("A= # c\nB=1", &[("A", ""), ("B", "1")]),
            ("A=\"x\\ny\" z\nB=1", &[("A", "x\ny"), ("B", "1")]),
            ("A='x\ny'\nB=1", &[("A", "x\ny"), ("B", "1")]),
            ("A=\"x\nB=1", &[("A", "\"x"), ("B", "1")]),
            ("=5\nexport  A =1\r\nnothing\n#c\nA=2#", &[("A", "2")]),
        ] {
            let entries = parse(text);
            let entries: Vec<_> = entries.iter().map(|(k, v)| (&**k, &**v)).collect();
            assert_eq!(entries, expected, "{text:?}");
        }
    }

    #[test]
    fn setting_an_entry_keeps_the_users_lines() {
        let text = "# mine\nexport T3CODE_LAN=\"a\nb\" # c\nKEY='x\nT3CODE_LAN=no'\n\n";
        let set = upsert(text, "T3CODE_LAN", Some("true"));
        assert_eq!(set, "# mine\nT3CODE_LAN=true\nKEY='x\nT3CODE_LAN=no'\n");
        assert_eq!(
            upsert(&set, "T3CODE_LAN", None),
            "# mine\nKEY='x\nT3CODE_LAN=no'\n"
        );
        assert_eq!(upsert("", "T3CODE_LAN", Some("true")), "T3CODE_LAN=true\n");
    }
}
