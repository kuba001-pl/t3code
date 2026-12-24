//! What T3 answers an ACP permission request without asking, and what its approval card shows.
//!
//! Ports `clientPolicy.ts`, `parsePermissionRequest` and Kiro's and fx's own rules. A thread's
//! extra folders are not known here, so edits in them ask.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::acp_flavor::FlavorKind;
use super::acp_tools::{self, ToolState};

/// More changed paths than this count as unknown.
const MAX_CHANGED_PATHS: usize = 256;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Disposition {
    Allow,
    Ask,
}

/// Every path a change touches as the agent sent it; `None` when part of it could not be read.
pub type ChangedPaths = Option<Vec<String>>;

/// `acpCheckablePath`: a path policy resolves the way the agent will.
fn checkable(value: &Value) -> Option<String> {
    let path = value.as_str()?;
    if path.trim().is_empty() || path.contains('\0') {
        return None;
    }
    if path.starts_with('/') {
        return Some(path.to_owned());
    }
    let scheme = path.split_once(':').is_some_and(|(scheme, _)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
    });
    (!path.starts_with('~') && !scheme && !path.contains('\\')).then(|| path.to_owned())
}

/// `acpChangedPathsOfToolCall`.
pub fn changed_paths(call: &Value) -> ChangedPaths {
    let mut paths: Vec<String> = Vec::new();
    let mut require = |value: &Value| {
        let path = checkable(value)?;
        if !paths.contains(&path) {
            paths.push(path);
        }
        Some(())
    };
    match &call["locations"] {
        Value::Null => {}
        Value::Array(locations) => {
            for location in locations {
                require(&location["path"])?;
            }
        }
        _ => return None,
    }
    match &call["content"] {
        Value::Null => {}
        Value::Array(content) => {
            for entry in content {
                match entry["type"].as_str() {
                    Some("content" | "terminal") => continue,
                    Some("diff") => {}
                    _ => return None,
                }
                if entry["changes"].is_null() {
                    require(&entry["path"])?;
                    continue;
                }
                if !entry["path"].is_null() {
                    require(&entry["path"])?;
                }
                for change in entry["changes"].as_array()? {
                    match change["operation"].as_str() {
                        Some("move") => {
                            require(&change["oldPath"])?;
                            require(&change["path"])?;
                        }
                        Some("add" | "delete" | "modify" | "copy") => require(&change["path"])?,
                        _ => return None,
                    }
                }
            }
        }
        _ => return None,
    }
    for key in ["path", "filePath", "file_path"] {
        if !call["rawInput"][key].is_null() {
            require(&call["rawInput"][key])?;
        }
    }
    (paths.len() <= MAX_CHANGED_PATHS).then_some(paths)
}

/// `mergeAcpChangedPaths`.
pub fn merge_paths(left: ChangedPaths, right: ChangedPaths) -> ChangedPaths {
    let mut merged = left?;
    for path in right? {
        if !merged.contains(&path) {
            merged.push(path);
        }
    }
    (merged.len() <= MAX_CHANGED_PATHS).then_some(merged)
}

/// `acpCanonicalPathForContainment`: symlinks resolve before `..`, and a path that cannot be
/// resolved is never inside a folder.
fn canonical(path: &str) -> Option<PathBuf> {
    let mut candidate = path.to_owned();
    let mut missing: Vec<String> = Vec::new();
    loop {
        match std::fs::canonicalize(&candidate) {
            Ok(mut real) => {
                for part in missing.iter().rev() {
                    match part.as_str() {
                        "" | "." => {}
                        ".." => {
                            real.pop();
                        }
                        part => real.push(part),
                    }
                }
                return Some(real);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        match std::fs::symlink_metadata(&candidate) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return None,
        }
        let short = candidate.trim_end_matches('/');
        let (parent, name) = short.rsplit_once('/')?;
        missing.push(name.to_owned());
        let parent = parent.trim_end_matches('/');
        candidate = if parent.is_empty() { "/" } else { parent }.to_owned();
    }
}

/// `acpMutationStaysInWorkspace`: every path is in the thread's folder or one of its others.
fn stays_in(cwd: &str, extra_roots: &[String], paths: &ChangedPaths) -> bool {
    let Some(paths) = paths.as_ref().filter(|paths| !paths.is_empty()) else {
        return false;
    };
    let roots: Vec<PathBuf> = std::iter::once(cwd)
        .chain(extra_roots.iter().map(String::as_str))
        .filter(|root| Path::new(root).is_absolute())
        .filter_map(canonical)
        .collect();
    paths.iter().all(|path| {
        let path = if path.starts_with('/') {
            path.clone()
        } else {
            format!("{}/{path}", cwd.trim_end_matches('/'))
        };
        canonical(&path).is_some_and(|path| roots.iter().any(|root| path.starts_with(root)))
    })
}

/// `acpPermissionDisposition` under the flavor's rule. T3 sets no sandbox or approval policy of
/// its own for these agents.
pub fn disposition(
    flavor: FlavorKind,
    runtime_mode: &str,
    (cwd, extra_roots): (&str, &[String]),
    kind: Option<&str>,
    paths: &ChangedPaths,
    options: &[Value],
) -> Disposition {
    // In automatic review fx asks only about what it refused itself.
    if flavor == FlavorKind::Fx && runtime_mode == "auto" {
        return Disposition::Ask;
    }
    let runtime_mode = if flavor == FlavorKind::Fx && runtime_mode != "full-access" {
        "approval-required"
    } else {
        runtime_mode
    };
    let allow = match (kind, runtime_mode) {
        (Some("read" | "search" | "think"), _) => true,
        (_, "approval-required") => false,
        (kind, "auto-accept-edits") => {
            matches!(kind, Some("edit" | "delete" | "move")) && stays_in(cwd, extra_roots, paths)
        }
        _ => true,
    };
    // Kiro's `allow_always` outlives the thread, so policy only ever uses its one-time choice.
    if allow && (flavor != FlavorKind::Kiro || has_option(options, "allow_once")) {
        Disposition::Allow
    } else {
        Disposition::Ask
    }
}

fn has_option(options: &[Value], kind: &str) -> bool {
    options.iter().any(|option| {
        option["kind"] == kind
            && option["optionId"]
                .as_str()
                .is_some_and(|id| !id.trim().is_empty())
    })
}

/// `kiroApprovalOptions`.
pub fn approval_options(flavor: FlavorKind, options: &[Value]) -> Option<Value> {
    if flavor == FlavorKind::Antigravity {
        return Some(super::antigravity::approval_options(options));
    }
    if flavor != FlavorKind::Kiro {
        return None;
    }
    let mut shown = Vec::new();
    if has_option(options, "allow_once") {
        shown.push(json!({"decision": "accept", "label": "Allow once"}));
    } else if has_option(options, "allow_always") {
        shown.push(json!({"decision": "acceptForSession", "label": "Always allow"}));
    }
    if has_option(options, "reject_once") {
        shown.push(json!({"decision": "decline", "label": "Deny"}));
    }
    shown.push(json!({"decision": "cancel", "label": "Cancel"}));
    Some(Value::Array(shown))
}

/// `withTrackedPermissionToolCall`: a request may name its call by id only; what it leaves out
/// comes from the call the agent already sent.
pub fn with_tracked_call(params: &Value, tracked: Option<&ToolState>) -> Value {
    let Some(tracked) = tracked else {
        return params.clone();
    };
    let mut call = params["toolCall"].clone();
    let data = &tracked.data;
    if call.get("title").is_none()
        && let Some(title) = data.get("title").filter(|title| title.is_string())
    {
        call["title"] = title.clone();
    }
    if call.get("kind").is_none()
        && let Some(kind) = &tracked.kind
        && (params["subject"]["type"] != "command" || kind == "execute")
    {
        call["kind"] = json!(kind);
    }
    let empty = |value: &Value| value.as_object().is_some_and(Map::is_empty);
    if let Some(input) = data.get("rawInput")
        && call
            .get("rawInput")
            .is_none_or(|own| empty(own) && !empty(input))
    {
        call["rawInput"] = input.clone();
    }
    for key in ["locations", "content"] {
        if call.get(key).is_none()
            && let Some(value) = data
                .get(key)
                .filter(|value| value.as_array().is_some_and(|items| !items.is_empty()))
        {
            call[key] = value.clone();
        }
    }
    let mut params = params.clone();
    params["toolCall"] = call;
    params
}

fn path_key(path: &str) -> &str {
    path.strip_prefix("file://").unwrap_or(path)
}

/// `extractPermissionFilePaths`.
pub(super) fn file_paths(call: &Value) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    let mut entries: Vec<String> = Vec::new();
    let path_of = |value: &Value| {
        value
            .as_str()
            .filter(|path| !path.trim().is_empty())
            .map(str::to_owned)
    };
    let moves = call["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["type"] == "diff")
        .flat_map(|entry| entry["changes"].as_array().into_iter().flatten())
        .filter(|change| change["operation"] == "move")
        .map(|change| (&change["oldPath"], &change["path"]))
        .chain(
            (call["kind"] == "move")
                .then(|| (&call["rawInput"]["oldPath"], &call["rawInput"]["newPath"])),
        );
    for (old, new) in moves {
        if let (Some(old), Some(new)) = (path_of(old), path_of(new)) {
            let keys = [path_key(&old).to_owned(), path_key(&new).to_owned()];
            if !keys.iter().any(|key| seen.contains(key)) {
                seen.extend(keys);
                entries.push(format!("{old} -> {new}"));
            }
        }
    }
    let mut add = |value: &Value| {
        if let Some(path) = path_of(value) {
            let key = path_key(&path).to_owned();
            if !seen.contains(&key) {
                seen.push(key);
                entries.push(path);
            }
        }
    };
    for location in call["locations"].as_array().into_iter().flatten() {
        add(&location["path"]);
    }
    for entry in call["content"].as_array().into_iter().flatten() {
        if entry["type"] != "diff" {
            continue;
        }
        match entry["changes"].as_array() {
            Some(changes) => {
                for change in changes {
                    if change["operation"] == "move" {
                        add(&change["oldPath"]);
                    }
                    add(&change["path"]);
                }
            }
            None => add(&entry["path"]),
        }
    }
    for key in [
        "path",
        "filePath",
        "file_path",
        "relativePath",
        "filename",
        "fileName",
        "newPath",
        "oldPath",
    ] {
        add(&call["rawInput"][key]);
    }
    entries
}

/// `titleNamesReadPath`.
fn title_names_path(title: &str, path: &str) -> bool {
    let generic = title.trim().to_lowercase();
    let key = path_key(path);
    if generic == "read file"
        || generic == "read files"
        || key.is_empty()
        || path != path.trim()
        || key != key.trim()
    {
        return false;
    }
    title.match_indices(key).any(|(index, _)| {
        let before = title[..index].chars().next_back();
        let mut rest = title[index + key.len()..].chars();
        let (after, next) = (rest.next(), rest.next());
        let closes = |c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | ')' | ']');
        before.is_none_or(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '(' | '['))
            && match after {
                None => true,
                Some('.') => next.is_none_or(closes),
                Some(c) => closes(c) || matches!(c, ':' | ',' | ';' | '?' | '!'),
            }
    })
}

fn sent(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
}

/// The approval card: its kind and prompt.
pub struct Card {
    pub request_kind: &'static str,
    pub prompt: Option<String>,
}

/// `parsePermissionRequest` with `kiroApprovalPresentation`.
pub fn card(flavor: FlavorKind, params: &Value) -> Card {
    let call = &params["toolCall"];
    let tool = acp_tools::parse(call, Some("pending"));
    let subject = (params["subject"]["type"] == "command")
        .then(|| sent(&params["subject"]["command"]))
        .flatten();
    let kind = if params["subject"]["type"] == "command" {
        Some("execute")
    } else {
        call["kind"]
            .as_str()
            .map(str::trim)
            .filter(|k| !k.is_empty())
    };
    let title =
        sent(&call["title"]).or_else(|| call["title"].is_null().then(|| sent(&params["title"]))?);
    let paths = file_paths(call);
    let changes = matches!(kind, Some("edit" | "delete" | "move"));
    let command = tool.as_ref().and_then(|tool| tool.command.clone());
    let prompt = subject
        .clone()
        // The person approves the command as the agent sent it, edges included.
        .or_else(|| {
            command.clone().map(|command| {
                sent(&call["rawInput"]["command"])
                    .filter(|sent| sent.trim() == command)
                    .unwrap_or(command)
            })
        })
        .or_else(|| (changes && !paths.is_empty()).then(|| paths.join("\n")))
        .or_else(|| {
            if kind != Some("read") || paths.is_empty() {
                return None;
            }
            if let ([path], Some(title)) = (paths.as_slice(), &title)
                && title_names_path(title, path)
            {
                return Some(title.clone());
            }
            Some(
                paths
                    .iter()
                    .map(|path| format!("Read {path}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        })
        .or_else(|| {
            let shown = tool.as_ref()?.title.clone()?;
            if matches!(
                shown.as_str(),
                "Ran command" | "Changed files" | "Read file" | "Searched files" | "Tool"
            ) {
                return None;
            }
            Some(match &title {
                Some(title) if title.trim() == shown => title.clone(),
                _ => shown,
            })
        })
        .or_else(|| title.clone())
        .or_else(|| tool.as_ref()?.detail.clone())
        .or_else(|| tool.as_ref()?.title.clone())
        .or_else(|| {
            params["sessionId"]
                .as_str()
                .map(|session| format!("Session {session}"))
        });
    let mut card = Card {
        request_kind: match kind {
            Some("read" | "search" | "fetch") => "file-read",
            Some("edit" | "delete" | "move") => "file-change",
            _ => "command",
        },
        prompt,
    };
    let kiro = &params["_meta"]["kiro"];
    if flavor != FlavorKind::Kiro || !kiro.is_object() {
        return card;
    }
    if kiro["type"] == "turn_approval" {
        let mut files: Vec<String> = Vec::new();
        for entry in kiro["files"].as_array().into_iter().flatten() {
            let path = sent(entry).or_else(|| sent(&entry["path"]));
            if let Some(path) = path
                && !files.iter().any(|known| path_key(known) == path_key(&path))
            {
                files.push(path);
            }
        }
        card.request_kind = "file-change";
        if !files.is_empty() {
            card.prompt = Some(files.join("\n"));
        }
        return card;
    }
    let Some(resource) = sent(&kiro["consent"]["resource"]) else {
        return card;
    };
    let capability = kiro["consent"]["capability"]
        .as_str()
        .or_else(|| kiro["toolId"].as_str());
    let request_kind = match (kind, capability) {
        (None, Some("fs_write")) => Some("file-change"),
        (None, Some("fs_read")) => Some("file-read"),
        _ => None,
    };
    let detailed = subject.is_some()
        || command.is_some()
        || ((changes || kind == Some("read")) && !paths.is_empty());
    if !detailed {
        card.prompt = Some(
            if request_kind == Some("file-read") || kind == Some("read") {
                format!("Read {resource}")
            } else {
                resource
            },
        );
    }
    if let Some(request_kind) = request_kind {
        card.request_kind = request_kind;
    }
    card
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_accept_covers_only_edits_inside_the_folder() {
        let dir = tempfile::tempdir().expect("dir");
        let root = dir.path().join("repo");
        std::fs::create_dir(&root).expect("repo");
        std::os::unix::fs::symlink("/etc", root.join("out")).expect("link");
        let cwd = root.to_str().expect("utf-8");
        let asked = |kind: &str, path: &str| {
            let paths = changed_paths(&json!({"locations": [{"path": path}]}));
            disposition(
                FlavorKind::Generic,
                "auto-accept-edits",
                (cwd, &["/opt/other".to_owned()]),
                Some(kind),
                &paths,
                &[],
            ) == Disposition::Ask
        };
        assert!(!asked("edit", "src/new/a.txt"));
        assert!(!asked("edit", &format!("{cwd}/a.txt")));
        assert!(!asked("edit", "/opt/other/a.txt"));
        assert!(asked("edit", "/opt/another/a.txt"));
        assert!(asked("execute", "a.txt"));
        assert!(asked("edit", "../a.txt"));
        assert!(asked("edit", "missing/../../a.txt"));
        assert!(asked("edit", "out/passwd"));
        assert!(asked("edit", "~/a.txt"));
        assert!(asked("edit", "file:///etc/passwd"));
        assert!(!asked("read", "/etc/passwd"));
    }
}
