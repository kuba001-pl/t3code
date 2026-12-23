//! `discoverFxSkills` (`provider-fx/src/server/skills.ts`): the skills fx offers in a folder, read
//! as fx 0.0.13 reads them, so no `fx acp` session starts for a composer menu.

use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// A folder's own roots, with their place in fx's menu.
const WORKSPACE_ROOTS: [(&str, u8); 7] = [
    (".fx/skills", 1),
    ("skills", 1),
    (".opencode/skills", 2),
    (".codex/skills", 2),
    (".claude/skills", 2),
    (".agents/skills", 2),
    (".claw/skills", 2),
];
const MANAGED_ROOT: &str = ".fx/skills";
const HOME_ROOTS: [&str; 5] = [
    ".config/opencode/skills",
    ".codex/skills",
    ".claude/skills",
    ".agents/skills",
    ".claw/skills",
];
const MAX_FRONTMATTER_BYTES: usize = 64 * 1024;
const MAX_NAME_BYTES: usize = 256;

fn trim(text: &str) -> &str {
    text.trim_matches([' ', '\t'])
}

fn has_control(text: &str) -> bool {
    text.bytes().any(|byte| byte < b' ' || byte == 0x7f)
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && !has_control(name)
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\'])
}

/// fx's `parseRecognizedValue`: one quoted or bare scalar, no YAML.
fn scalar(raw: &str) -> Option<&str> {
    if raw.starts_with(['|', '>']) {
        return None;
    }
    if !raw.starts_with(['\'', '"']) && !raw.ends_with(['\'', '"']) {
        return Some(raw);
    }
    let same = raw.len() >= 2 && raw.as_bytes()[0] == raw.as_bytes()[raw.len() - 1];
    same.then(|| &raw[1..raw.len() - 1])
}

/// fx's `decode_block_description`: `|` keeps line breaks, the others join neighbouring lines.
fn block_text(lines: &[Option<&str>], keeps_breaks: bool) -> String {
    let end = lines
        .iter()
        .rposition(Option::is_some)
        .map_or(0, |at| at + 1);
    let mut text = String::new();
    for (index, line) in lines[..end].iter().enumerate() {
        if index > 0 {
            let joined = !keeps_breaks && lines[index - 1].is_some() && line.is_some();
            text.push(if joined { ' ' } else { '\n' });
        }
        text.push_str(line.unwrap_or_default());
    }
    text.trim().to_owned()
}

/// The block of space-indented lines under a description. fx refuses a tab or a shrinking
/// indent in it.
fn block<'a>(header: &[&'a str], index: &mut usize) -> Option<Vec<Option<&'a str>>> {
    let mut lines = Vec::new();
    let mut base = None;
    while let Some(next) = header.get(*index + 1) {
        if trim(next).is_empty() {
            lines.push(None);
            *index += 1;
            continue;
        }
        let indent = next.len() - next.trim_start_matches(' ').len();
        if next[indent..].starts_with('\t') {
            return None;
        }
        if indent == 0 {
            break;
        }
        let base = *base.get_or_insert(indent);
        if indent < base || has_control(&next[base..]) {
            return None;
        }
        lines.push(Some(&next[base..]));
        *index += 1;
    }
    Some(lines)
}

/// `parseSkillFile`: a line-based header, not YAML; the name and description, or `None` for a
/// file fx skips.
fn metadata(contents: &str, folder: &str) -> Option<(String, Option<String>)> {
    let opening = ["---\r\n", "---\n"]
        .into_iter()
        .find(|opening| contents.starts_with(opening))
        .map(str::len)
        .or((contents == "---").then_some(3));
    let Some(opening) = opening else {
        return valid_name(folder).then(|| (folder.to_owned(), None));
    };
    let mut header = Vec::new();
    let mut end = opening;
    let mut closed = false;
    for line in contents[opening..].split_inclusive('\n') {
        end += line.len();
        // A trailing `\r` goes only with its newline.
        let line = match line.strip_suffix('\n') {
            Some(line) => line.strip_suffix('\r').unwrap_or(line),
            None => line,
        };
        if line == "---" {
            closed = true;
            break;
        }
        header.push(line);
    }
    if !closed || end > MAX_FRONTMATTER_BYTES {
        return None;
    }
    let (mut name, mut description) = (None, None);
    let mut after_value = false;
    let mut index = 0;
    while index < header.len() {
        let line = header[index];
        let trimmed = trim(line);
        if trimmed.is_empty() || trimmed.starts_with('#') {
            index += 1;
            continue;
        }
        if after_value && line.starts_with([' ', '\t']) {
            return None;
        }
        after_value = false;
        if let Some((key, raw)) = trimmed.split_once(':') {
            let raw = trim(raw);
            match trim(key) {
                "name" => {
                    if name.replace(scalar(raw)?.to_owned()).is_some() {
                        return None;
                    }
                    after_value = true;
                }
                "description" => {
                    let text = if matches!(raw, ">" | ">-" | "|") {
                        block_text(&block(&header, &mut index)?, raw == "|")
                    } else {
                        after_value = true;
                        scalar(raw).filter(|text| !has_control(text))?.to_owned()
                    };
                    if description.replace(text).is_some() {
                        return None;
                    }
                }
                _ => {}
            }
        }
        index += 1;
    }
    let name = name.filter(|name| valid_name(name))?;
    Some((name, description.filter(|text| !text.is_empty())))
}

/// fx reads bytes: a line with invalid UTF-8 ends in a NUL here, which the parser refuses.
fn decode(bytes: &[u8]) -> String {
    let lines: Vec<String> = bytes
        .split(|byte| *byte == b'\n')
        .map(|line| match std::str::from_utf8(line) {
            Ok(line) => line.to_owned(),
            Err(_) => format!("{}\0", String::from_utf8_lossy(line)),
        })
        .collect();
    lines.join("\n")
}

fn is_link(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|info| info.is_symlink())
}

/// The skills of one root, each with its folder's real path. fx loads nothing through a link in
/// its managed root.
fn in_root(root: &Path, scope: &str, managed: bool) -> Vec<(PathBuf, Value)> {
    if managed && std::fs::canonicalize(root).is_ok_and(|real| real != root) {
        return Vec::new();
    }
    let entries = std::fs::read_dir(root).into_iter().flatten().flatten();
    let mut folders: Vec<String> = entries
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    folders.sort();
    let mut skills = Vec::new();
    for folder in folders {
        let directory = root.join(&folder);
        let path = directory.join("SKILL.md");
        if (managed && (is_link(&directory) || is_link(&path))) || !path.is_file() {
            continue;
        }
        // Only the metadata prefix is read, so a long body never hides a skill.
        let mut prefix = Vec::new();
        let limit = MAX_FRONTMATTER_BYTES as u64 + 1;
        let read = std::fs::File::open(&path)
            .and_then(|file| file.take(limit).read_to_end(&mut prefix))
            .is_ok();
        let Some((name, description)) = read.then(|| metadata(&decode(&prefix), &folder)).flatten()
        else {
            continue;
        };
        let mut skill = json!({"name": name, "path": path, "scope": scope, "enabled": true});
        if let Some(description) = description {
            skill["description"] = json!(description);
        }
        let real = std::fs::canonicalize(&directory).unwrap_or(directory);
        skills.push((real, skill));
    }
    skills
}

/// The skills of `cwd` in fx's menu order. fx compares real paths and needs a HOME.
pub(super) fn discover(home: Option<&str>, cwd: &Path) -> Vec<Value> {
    let Some(home) = home.map(str::trim).filter(|home| !home.is_empty()) else {
        return Vec::new();
    };
    let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let (home, cwd) = (real(Path::new(home)), real(cwd));
    let mut roots: Vec<(PathBuf, &str, u8)> = Vec::new();
    for folder in cwd.ancestors().take_while(|folder| *folder != home) {
        let own = WORKSPACE_ROOTS.iter();
        roots.extend(own.map(|(root, rank)| (folder.join(root), "project", *rank)));
    }
    roots.push((home.join(MANAGED_ROOT), "user", 0));
    roots.extend(HOME_ROOTS.iter().map(|root| (home.join(root), "user", 2)));
    let (mut folders, mut names) = (HashSet::new(), HashSet::new());
    let mut found: Vec<(u8, Value)> = Vec::new();
    for (root, scope, rank) in roots {
        for (folder, skill) in in_root(&root, scope, rank == 0) {
            if folders.insert(folder) && names.insert(skill["name"].to_string()) {
                found.push((rank, skill));
            }
        }
    }
    found.sort_by_key(|(rank, _)| *rank);
    found.into_iter().map(|(_, skill)| skill).collect()
}
