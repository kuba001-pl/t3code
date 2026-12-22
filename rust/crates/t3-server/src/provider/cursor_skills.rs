//! Cursor's Agent Skills and workspace MCP servers as the Grok Build adapter reads them
//! (`packages/provider-cursor/src/server/skills.ts`, `workspaceMcpServers.ts`).

use std::collections::{BTreeMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde_json::{Map, Value, json};

use super::claude_skills::{FRONTMATTER, yaml_boolean};

const MAX_SKILL_DEPTH: usize = 10;
const MAX_SKILL_BYTES: u64 = 1_000_000;
const MAX_SCAN_ENTRIES: usize = 10_000;
const MAX_SCAN_STATS: usize = 100_000;
const MAX_SCAN_BYTES: u64 = 8_000_000;
const TRAILING_PUNCTUATION: &str = "*~.,;:!?…)]}\"'’”»";

/// A discovered skill: what invoking it by name needs (`ServerProviderSkill`).
#[derive(Clone, Debug)]
pub struct Skill {
    pub name: String,
    pub path: PathBuf,
    pub user_invocation_only: bool,
    pub user_invocable: bool,
    scope: &'static str,
    display_name: Option<String>,
    description: Option<String>,
}

struct Frontmatter {
    cli_visible: bool,
    display_name: Option<String>,
    description: Option<String>,
    user_invocation_only: bool,
    user_invocable: bool,
}

/// The frontmatter block of a SKILL.md, if it has one.
fn frontmatter_block(contents: &str) -> Option<(&str, usize)> {
    let rest = contents
        .strip_prefix("---\n")
        .or_else(|| contents.strip_prefix("---\r\n"))?;
    let offset = contents.len() - rest.len();
    let mut index = 0;
    for line in rest.split_inclusive('\n') {
        let bare = line.trim_end_matches(['\n', '\r']);
        if bare == "---" {
            let block = rest[..index].trim_end_matches(['\n', '\r']);
            return Some((block, offset + index + line.len()));
        }
        index += line.len();
    }
    None
}

/// `parseSkillFrontmatter`; `None` when it is malformed.
fn parse_frontmatter(contents: &str) -> Option<Frontmatter> {
    let parsed = match FRONTMATTER.captures(contents) {
        None => json!({}),
        Some(block) => serde_saphyr::from_str::<Value>(&block[1])
            .ok()
            .filter(|parsed| parsed.is_object() || parsed.is_array())?,
    };
    let text = |key: &str| {
        let text = parsed[key].as_str()?.trim();
        (!text.is_empty()).then(|| text.to_owned())
    };
    let surfaces: Vec<&str> = match &parsed["metadata"]["surfaces"] {
        Value::Array(surfaces) => surfaces.iter().filter_map(Value::as_str).collect(),
        Value::String(surfaces) => surfaces.split(',').collect(),
        _ => Vec::new(),
    };
    Some(Frontmatter {
        cli_visible: surfaces.is_empty()
            || surfaces
                .iter()
                .any(|surface| surface.trim().eq_ignore_ascii_case("cli")),
        display_name: text("name"),
        description: text("description"),
        user_invocation_only: yaml_boolean(&parsed["disable-model-invocation"]) == Some(true),
        user_invocable: yaml_boolean(&parsed["user-invocable"]) != Some(false),
    })
}

struct Budget {
    entries: usize,
    stats: usize,
    bytes: u64,
    exhausted: bool,
    /// A folder or file could not be read for another reason than being gone.
    incomplete: bool,
}

impl Budget {
    fn known<T>(&mut self, read: std::io::Result<T>) -> Option<T> {
        let gone = |error: &std::io::Error| {
            let is_loop = Some(rustix::io::Errno::LOOP.raw_os_error()) == error.raw_os_error();
            error.kind() == ErrorKind::NotFound || is_loop
        };
        self.incomplete |= read.as_ref().is_err_and(|error| !gone(error));
        read.ok()
    }
}

fn visit(
    directory: &Path,
    depth: usize,
    (root, scope): (&Path, &'static str),
    budget: &mut Budget,
    visited: &mut HashSet<PathBuf>,
    skills: &mut Vec<Skill>,
) {
    if budget.exhausted {
        return;
    }
    let Some(resolved) = budget.known(std::fs::canonicalize(directory)) else {
        return;
    };
    if !visited.insert(resolved.clone()) {
        return;
    }
    let inside_root = resolved.starts_with(root);
    if budget.stats == 0 {
        budget.exhausted = true;
        return;
    }
    budget.stats -= 1;
    let skill_path = directory.join("SKILL.md");
    if let Some(info) = budget.known(std::fs::metadata(&skill_path))
        && info.is_file()
    {
        let mut frontmatter = parse_frontmatter("");
        if info.len() <= MAX_SKILL_BYTES
            && info.len() <= budget.bytes
            && let Ok(contents) = std::fs::read_to_string(&skill_path)
        {
            budget.bytes -= info.len();
            frontmatter = parse_frontmatter(&contents);
        }
        let name = directory
            .file_name()
            .map(|name| name.to_string_lossy().trim().to_owned())
            .unwrap_or_default();
        if let Some(frontmatter) = frontmatter
            && frontmatter.cli_visible
            && !name.is_empty()
        {
            skills.push(Skill {
                path: skill_path,
                user_invocation_only: frontmatter.user_invocation_only,
                user_invocable: frontmatter.user_invocable,
                scope,
                display_name: frontmatter.display_name.filter(|shown| *shown != name),
                description: frontmatter.description,
                name,
            });
        }
    }
    if !inside_root {
        return;
    }
    let Some(entries) = budget.known(std::fs::read_dir(directory)) else {
        return;
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for entry in names {
        if entry == "node_modules" {
            continue;
        }
        if budget.stats == 0 {
            budget.exhausted = true;
            return;
        }
        budget.stats -= 1;
        let child = directory.join(&entry);
        let info = budget.known(std::fs::metadata(&child));
        if !info.is_some_and(|info| info.is_dir()) || depth >= MAX_SKILL_DEPTH {
            continue;
        }
        if budget.entries == 0 {
            budget.exhausted = true;
            return;
        }
        budget.entries -= 1;
        visit(&child, depth + 1, (root, scope), budget, visited, skills);
    }
}

/// `discoverCursorSkills`: project skills under `cwd`, then the user's, then Cursor's own.
fn discover(cwd: &str) -> Vec<Skill> {
    inspect(cwd).0
}

/// `probeCursorSkills`; `None` when not everything could be read.
pub(super) fn probe(cwd: &str) -> Option<Vec<Value>> {
    let (skills, complete) = inspect(cwd);
    let entry = |skill: Skill| {
        let mut entry = json!({"name": skill.name, "path": skill.path, "scope": skill.scope,
            "enabled": true});
        if let Some(name) = skill.display_name {
            entry["displayName"] = json!(name);
        }
        if let Some(description) = skill.description {
            entry["description"] = json!(description);
        }
        if skill.user_invocation_only {
            entry["userInvocationOnly"] = json!(true);
        }
        if !skill.user_invocable {
            entry["userInvocable"] = json!(false);
        }
        entry
    };
    complete.then(|| skills.into_iter().map(entry).collect())
}

/// The skills by name, and whether everything was read.
fn inspect(cwd: &str) -> (Vec<Skill>, bool) {
    let home = std::env::var("HOME")
        .ok()
        .filter(|home| !home.trim().is_empty())
        .or_else(|| {
            std::env::var("USERPROFILE")
                .ok()
                .filter(|home| !home.trim().is_empty())
        })
        .unwrap_or_default();
    let below = |base: &str, scope: &'static str| {
        [".cursor", ".agents", ".codex", ".claude"]
            .map(|dir| (Path::new(base).join(dir).join("skills"), scope))
    };
    // Project skills first, then the user's, then Cursor's built-in ones: the first name wins.
    let mut roots = Vec::from(below(cwd, "project"));
    roots.extend(below(&home, "user"));
    roots.push((
        Path::new(&home).join(".cursor").join("skills-cursor"),
        "system",
    ));
    let mut budget = Budget {
        entries: MAX_SCAN_ENTRIES,
        stats: MAX_SCAN_STATS,
        bytes: MAX_SCAN_BYTES,
        exhausted: false,
        incomplete: false,
    };
    let mut scanned = HashSet::new();
    let mut by_name: BTreeMap<String, Skill> = BTreeMap::new();
    for (directory, scope) in roots {
        if budget.exhausted {
            break;
        }
        let Some(root) = budget.known(std::fs::canonicalize(&directory)) else {
            continue;
        };
        if !scanned.insert(root.clone()) {
            continue;
        }
        let mut skills = Vec::new();
        visit(
            &root,
            0,
            (&root, scope),
            &mut budget,
            &mut HashSet::new(),
            &mut skills,
        );
        for skill in skills {
            by_name.entry(skill.name.clone()).or_insert(skill);
        }
    }
    let mut skills: Vec<Skill> = by_name.into_values().collect();
    skills.sort_by(|left, right| crate::orchestration::locale_compare(&left.name, &right.name));
    (skills, !budget.exhausted && !budget.incomplete)
}

fn script_punctuation(c: char) -> bool {
    static PATTERN: OnceLock<regex::Regex> = OnceLock::new();
    PATTERN
        .get_or_init(|| {
            regex::Regex::new(r"^[[\p{P}\p{S}]&&[\x{3000}-\x{303F}\x{FF00}-\x{FFEF}،؛؟۔]]$")
                .expect("script punctuation pattern")
        })
        .is_match(c.encode_utf8(&mut [0; 4]))
}

fn trailing_end(rest: &str) -> bool {
    rest.chars()
        .next()
        .is_none_or(|c| c.is_whitespace() || script_punctuation(c))
}

/// `SKILL_TRAILING_BOUNDARY` at the start of `rest`.
fn trailing_boundary(rest: &str) -> bool {
    if trailing_end(rest) {
        return true;
    }
    let skipped = rest.trim_start_matches(|c| TRAILING_PUNCTUATION.contains(c));
    skipped.len() < rest.len() && trailing_end(skipped)
}

fn name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// The longest skill name at the start of `text` whose end passes `boundary`, trying shorter
/// `:segment` splits as JavaScript's backtracking does.
fn skill_name(text: &str, boundary: impl Fn(&str) -> bool) -> Option<&str> {
    let first = text.chars().next()?;
    if !first.is_ascii_alphanumeric() {
        return None;
    }
    let mut ends = Vec::new();
    let mut end = text.find(|c: char| !name_char(c)).unwrap_or(text.len());
    ends.push(end);
    while text[end..].starts_with(':') {
        let segment = &text[end + 1..];
        let length = segment
            .find(|c: char| !name_char(c))
            .unwrap_or(segment.len());
        if length == 0 {
            break;
        }
        end += 1 + length;
        ends.push(end);
    }
    ends.into_iter()
        .rev()
        .find(|end| boundary(&text[*end..]))
        .map(|end| &text[..end])
}

fn prefix_ok(text: &str, at: usize) -> bool {
    text[..at]
        .chars()
        .next_back()
        .is_none_or(|c| c.is_whitespace() || script_punctuation(c))
}

/// `cursorSlashSkillNames`.
pub fn slash_skill_names(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    for (at, _) in text.match_indices('/') {
        if !prefix_ok(text, at) {
            continue;
        }
        if let Some(name) = skill_name(&text[at + 1..], trailing_boundary)
            && !names.iter().any(|known| known == name)
        {
            names.push(name.to_owned());
        }
    }
    names
}

/// An amount (`$20k`, `$40mn`, `$50-100k`) where a skill name would start.
fn is_amount(text: &str) -> bool {
    fn amount(text: &str) -> Option<usize> {
        let digits = text
            .find(|c: char| !(c.is_ascii_digit() || c == '_'))
            .unwrap_or(text.len());
        if digits == 0 || !text.starts_with(|c: char| c.is_ascii_digit()) {
            return None;
        }
        let rest = &text[digits..];
        let suffix = if rest.starts_with(['k', 'K']) {
            1
        } else if rest.starts_with(['m', 'M', 'b', 'B', 't', 'T']) {
            if rest[1..].starts_with('n') { 2 } else { 1 }
        } else if rest.starts_with(['e', 'E'])
            && rest[1..].starts_with(|c: char| c.is_ascii_digit())
        {
            1 + rest[1..]
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len() - 1)
        } else {
            0
        };
        Some(digits + suffix)
    }
    let candidates = |end: usize| {
        let after = &text[end..];
        !(after.starts_with(name_char)
            || (after.starts_with(':') && after[1..].starts_with(name_char)))
    };
    let Some(first) = amount(text) else {
        return false;
    };
    if text[first..].starts_with('-')
        && let Some(second) = amount(&text[first + 1..])
        && candidates(first + 1 + second)
    {
        return true;
    }
    candidates(first)
}

/// Each `$name` mention: (start of the currency sign, end of the name, name).
pub(super) fn mentions(text: &str) -> Vec<(usize, usize, String)> {
    let mut found = Vec::new();
    for (at, c) in text.char_indices() {
        if !is_currency(c) {
            continue;
        }
        let before = text[..at].trim_end_matches(['*', '~']);
        if !prefix_ok(text, before.len()) {
            continue;
        }
        let after = &text[at + c.len_utf8()..];
        if is_amount(after) {
            continue;
        }
        let run = after
            .find(|c: char| !(name_char(c) || c == ':'))
            .unwrap_or(after.len());
        if !after[..run].chars().any(|c| c.is_ascii_alphabetic()) {
            continue;
        }
        if let Some(name) = skill_name(after, trailing_boundary) {
            found.push((at, at + c.len_utf8() + name.len(), name.to_owned()));
        }
    }
    found
}

/// `codexSkillMentionText`: a skill typed with any currency sign (`€review`) becomes the
/// `$review` that Codex parses as a skill mention.
pub(super) fn codex_skill_mention_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (start, _, _) in mentions(text) {
        let sign_end = start + text[start..].chars().next().map_or(0, char::len_utf8);
        out.push_str(&text[last..start]);
        out.push('$');
        last = sign_end;
    }
    out.push_str(&text[last..]);
    out
}

/// `$name` mentions of the skills an agent has, as the `/name` it runs them by.
pub(super) fn slash_mentions(raw: &str, has: impl Fn(&str) -> bool) -> String {
    let mut text = String::with_capacity(raw.len());
    let mut last = 0;
    for (start, end, name) in mentions(raw) {
        if has(&name) {
            text.push_str(&raw[last..start]);
            text.push('/');
            text.push_str(&name);
            last = end;
        }
    }
    text.push_str(&raw[last..]);
    text
}

fn is_currency(c: char) -> bool {
    static PATTERN: OnceLock<regex::Regex> = OnceLock::new();
    PATTERN
        .get_or_init(|| regex::Regex::new(r"^\p{Sc}$").expect("currency pattern"))
        .is_match(c.encode_utf8(&mut [0; 4]))
}

/// `resolveCursorSkillText`: `$skill` mentions become Cursor's `/skill`, and a skill hidden from
/// the model rides along when the user invokes it.
pub fn resolve_skill_text(raw: &str, cwd: &str) -> String {
    if mentions(raw).is_empty() && slash_skill_names(raw).is_empty() {
        return raw.to_owned();
    }
    let skills: Vec<Skill> = discover(cwd)
        .into_iter()
        .filter(|skill| skill.user_invocable)
        .collect();
    let text = slash_mentions(raw, |name| skills.iter().any(|skill| skill.name == name));
    let invoked: Vec<(String, String)> = slash_skill_names(&text)
        .into_iter()
        .filter_map(|name| {
            let skill = skills.iter().find(|skill| skill.name == name)?;
            if !skill.user_invocation_only {
                return None;
            }
            let contents = std::fs::read_to_string(&skill.path).ok()?;
            Some((name, contents))
        })
        .collect();
    if invoked.is_empty() {
        return text;
    }
    let blocks: Vec<String> = invoked
        .into_iter()
        .map(|(name, contents)| {
            let body = match frontmatter_block(&contents) {
                Some((_, end)) => &contents[end..],
                None => contents.as_str(),
            };
            format!("<skill name=\"{name}\">\n{}\n</skill>", body.trim())
        })
        .collect();
    format!(
        "{text}\n\nThe user invoked these skills. Follow their instructions:\n\n{}",
        blocks.join("\n\n")
    )
}

/// JSON with comments and trailing commas (`jsonc-parser`), or `None` when it does not parse.
fn parse_jsonc(text: &str) -> Option<Value> {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if c == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            '/' if chars.peek() == Some(&'/') => {
                for next in chars.by_ref() {
                    if next == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut previous = ' ';
                for next in chars.by_ref() {
                    if previous == '*' && next == '/' {
                        break;
                    }
                    previous = next;
                }
            }
            _ => out.push(c),
        }
    }
    static TRAILING: OnceLock<regex::Regex> = OnceLock::new();
    let trailing = TRAILING.get_or_init(|| regex::Regex::new(r",(\s*[}\]])").expect("pattern"));
    serde_json::from_str(&trailing.replace_all(&out, "$1")).ok()
}

/// `cursorProjectSlug`.
fn project_slug(root: &str) -> String {
    let mut slug = String::new();
    for c in root.chars() {
        let c = if c.is_ascii_alphanumeric() { c } else { '-' };
        if !(c == '-' && slug.ends_with('-')) {
            slug.push(c);
        }
    }
    slug.trim_matches('-').to_owned()
}

fn needs_workspace_expansion(server: &Value) -> bool {
    static VARIABLE: OnceLock<regex::Regex> = OnceLock::new();
    static PATH: OnceLock<regex::Regex> = OnceLock::new();
    let variable = VARIABLE.get_or_init(|| {
        regex::Regex::new(
            r"\$\{(?:workspaceFolder|workspaceFolderBasename|userHome|pathSeparator|/)\}",
        )
        .expect("pattern")
    });
    let path = PATH.get_or_init(|| {
        regex::Regex::new(r"^\$\{(?:workspaceFolder|userHome)\}[\\/]").expect("pattern")
    });
    let Some(object) = server.as_object() else {
        return false;
    };
    if object.contains_key("envFile") || object.contains_key("enabledTools") {
        return false;
    }
    let command = object.get("command").and_then(Value::as_str);
    let cwd = object.get("cwd").and_then(Value::as_str);
    if [command, cwd]
        .into_iter()
        .flatten()
        .any(|text| variable.is_match(text))
    {
        return true;
    }
    let Some(command) = command else {
        return false;
    };
    let base = command.rsplit(['/', '\\']).next().unwrap_or(command);
    let base = base
        .strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".EXE"))
        .unwrap_or(base);
    ["node", "bun", "tsx", "python", "python3"].contains(&base)
        && object
            .get("args")
            .and_then(Value::as_array)
            .and_then(|args| args.first())
            .and_then(Value::as_str)
            .is_some_and(|first| path.is_match(first))
}

/// `cursorWorkspaceMcpServers`: stdio servers whose file copy cannot start without the
/// workspace variables the SDK leaves literal, expanded and pinned to the project root.
pub fn workspace_mcp_servers(cwd: &str, include_project: bool) -> Map<String, Value> {
    let project_root = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| {
            String::from_utf8_lossy(&output.stdout)
                .trim_end_matches('\n')
                .to_owned()
        })
        .unwrap_or_else(|| cwd.to_owned());
    let home = std::env::var("HOME").unwrap_or_default();
    let data_dir = std::env::var("CURSOR_DATA_DIR")
        .ok()
        .filter(|dir| !dir.is_empty())
        .unwrap_or_else(|| format!("{home}/.cursor"));
    let basename = Path::new(&project_root)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let variables: [(&str, &str); 5] = [
        ("workspaceFolder", &project_root),
        ("workspaceFolderBasename", &basename),
        ("userHome", &home),
        ("pathSeparator", "/"),
        ("/", "/"),
    ];
    static PLACEHOLDER: OnceLock<regex::Regex> = OnceLock::new();
    let placeholder = PLACEHOLDER.get_or_init(|| {
        regex::Regex::new(r"\$\{(?:env:([A-Za-z_][A-Za-z0-9_]*)|([^:}]+)(?::-([^}]*))?)\}")
            .expect("pattern")
    });
    let resolve = |text: &str| -> String {
        placeholder
            .replace_all(text, |captures: &regex::Captures<'_>| {
                if let Some(name) = captures.get(1) {
                    return std::env::var(name.as_str()).unwrap_or_default();
                }
                let name = captures.get(2).map_or("", |m| m.as_str());
                variables
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
                    .or_else(|| std::env::var(name).ok())
                    .or_else(|| captures.get(3).map(|m| m.as_str().to_owned()))
                    .unwrap_or_else(|| captures[0].to_owned())
            })
            .into_owned()
    };
    fn expand(value: &Value, resolve: &dyn Fn(&str) -> String) -> Value {
        match value {
            Value::String(text) => json!(resolve(text)),
            Value::Array(items) => {
                Value::Array(items.iter().map(|item| expand(item, resolve)).collect())
            }
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(key, item)| (key.clone(), expand(item, resolve)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }
    let mut files = Vec::new();
    if include_project {
        files.push(Path::new(&project_root).join(".cursor").join("mcp.json"));
    }
    files.push(Path::new(&home).join(".cursor").join("mcp.json"));
    let mut seen = HashSet::new();
    let mut disabled: Option<HashSet<String>> = None;
    let mut servers = Map::new();
    for file in files {
        let Some(contents) = std::fs::read_to_string(&file)
            .ok()
            .and_then(|text| parse_jsonc(&text))
        else {
            continue;
        };
        let expanded = expand(&contents, &resolve);
        let Some(entries) = expanded["mcpServers"].as_object() else {
            continue;
        };
        let valid = entries.values().all(|server| {
            server["command"].is_string()
                && server["type"].as_str().is_none_or(|kind| kind == "stdio")
                || server["url"].is_string()
                    && server["type"]
                        .as_str()
                        .is_none_or(|kind| kind == "http" || kind == "sse")
        });
        if !valid {
            continue;
        }
        for (name, server) in entries {
            if !seen.insert(name.clone()) {
                continue;
            }
            if server.get("command").is_some()
                && !name.starts_with("plugin-")
                && needs_workspace_expansion(&contents["mcpServers"][name])
            {
                let disabled = disabled.get_or_insert_with(|| {
                    std::fs::read_to_string(
                        Path::new(&data_dir)
                            .join("projects")
                            .join(project_slug(&project_root))
                            .join("mcp-disabled.json"),
                    )
                    .ok()
                    .and_then(|text| serde_json::from_str::<Vec<String>>(&text).ok())
                    .unwrap_or_default()
                    .into_iter()
                    .collect()
                });
                if disabled.contains(name) {
                    continue;
                }
                let mut server = server.clone();
                if server.get("cwd").is_none_or(Value::is_null) {
                    server["cwd"] = json!(project_root);
                }
                servers.insert(name.clone(), server);
            }
        }
    }
    servers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slash_skills_need_a_boundary() {
        assert_eq!(slash_skill_names("/review README.md"), vec!["review"]);
        assert_eq!(slash_skill_names("see a/b and /fix."), vec!["fix"]);
        assert!(slash_skill_names("http://x").is_empty());
    }

    #[test]
    fn mentions_skip_amounts() {
        assert_eq!(mentions("use $review now").len(), 1);
        assert!(mentions("costs $20k today").is_empty());
        assert!(mentions("$50-100k").is_empty());
    }

    #[test]
    fn frontmatter_reads_flags_and_surfaces() {
        let parsed = parse_frontmatter(
            "---\nname: Review\ndescription: Check it\ndisable-model-invocation: true\nmetadata:\n  surfaces: [ide]\n---\nbody",
        )
        .unwrap();
        assert!(parsed.user_invocation_only);
        assert!(!parsed.cli_visible);
    }

    #[test]
    fn jsonc_allows_comments_and_trailing_commas() {
        let value = parse_jsonc("{\n // c\n \"a\": [1,2,], /* x */ \"b\": \"//no\",\n}").unwrap();
        assert_eq!(value, json!({"a": [1, 2], "b": "//no"}));
        assert_eq!(project_slug("/home/u/my repo"), "home-u-my-repo");
    }
}
