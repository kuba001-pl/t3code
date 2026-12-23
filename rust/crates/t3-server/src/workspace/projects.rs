//! Managed project folders and workspace layout (`ManagedProjectFolders.ts`,
//! `ThreadWorkspaceService.promote`, `WorkspaceFolders.ts`, `TaskFolders.layoutCommands`,
//! `TaskFolderStore.findContaining`, `LayoutCommandApproval*.ts`).

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::paths;
use crate::SharedState;
use crate::mcp::tools::project_write;
use crate::vcs::driver::{self, Opts};
use crate::vcs::writer::fold_latin_diacritics;

const ICON_BACKGROUNDS: [&str; 15] = [
    "#dc2626", "#ea580c", "#d97706", "#16a34a", "#059669", "#0d9488", "#0891b2", "#0284c7",
    "#2563eb", "#4f46e5", "#7c3aed", "#9333ea", "#c026d3", "#db2777", "#e11d48",
];
const MAX_NAMED_FOLDER_ATTEMPTS: usize = 100;
pub(crate) const PROJECT_TRACKED_FOLDERS_MAX: usize = 128;
/// UTF-16 units, as JavaScript counts them.
const FOLDER_NAME_MAX: usize = 128;

/// `newProjectFolderName`.
pub fn new_project_folder_name(name: &str) -> String {
    let lower = fold_latin_diacritics(name).to_lowercase();
    let mut slug = String::new();
    let mut dash = false;
    for c in lower.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            slug.push(c);
            dash = false;
        } else if !dash {
            slug.push('-');
            dash = true;
        }
    }
    let slug: String = slug.trim_start_matches('-').chars().take(64).collect();
    let slug = slug.trim_end_matches('-').to_owned();
    if slug.is_empty() {
        return "project".into();
    }
    let reserved =
        regex::Regex::new(r"(?i)^(con|prn|aux|nul|com[0-9]|lpt[0-9])(\..*)?$").expect("valid");
    if reserved.is_match(&slug) {
        format!("{slug}-project")
    } else {
        slug
    }
}

fn escape_xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn icon_svg(name: &str) -> String {
    let words: Vec<&str> = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let mut initials: String = words
        .iter()
        .take(2)
        .filter_map(|w| w.chars().next())
        .collect::<String>()
        .to_uppercase();
    if initials.is_empty() {
        initials = name
            .trim()
            .chars()
            .next()
            .map_or_else(|| "?".into(), |c| c.to_string());
    }
    let mut hash: u32 = 0;
    for c in name.chars() {
        hash = hash.wrapping_mul(31).wrapping_add(c as u32);
    }
    let background = ICON_BACKGROUNDS[(hash as usize) % ICON_BACKGROUNDS.len()];
    let size = if initials.chars().count() > 1 { 26 } else { 32 };
    [
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 64 64\">".to_owned(),
        format!("  <rect width=\"64\" height=\"64\" rx=\"14\" fill=\"{background}\"/>"),
        format!("  <text x=\"32\" y=\"32\" dy=\"0.35em\" text-anchor=\"middle\" font-family=\"ui-sans-serif, system-ui, -apple-system, sans-serif\" font-size=\"{size}\" font-weight=\"600\" fill=\"#ffffff\">{}</text>", escape_xml(&initials)),
        "</svg>".to_owned(),
        String::new(),
    ]
    .join("\n")
}

fn readme(name: &str) -> String {
    format!(
        "<img src=\"assets/icon.svg\" width=\"64\" height=\"64\" alt=\"\">\n\n# {name}\n\nCreated in [T3 Code](https://t3.codes).\n"
    )
}

fn describe_commit_failure(stderr: &str) -> String {
    let re =
        regex::Regex::new(r"(?i)identity unknown|tell me who you are|no (name|email) was given")
            .expect("valid");
    if re.is_match(stderr) {
        return "Git has no name or email on this machine. Set user.name and user.email, then commit.".into();
    }
    stderr
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .map_or_else(
            || "Git could not make the first commit.".into(),
            str::to_owned,
        )
}

fn dispatch_error(message: &str, cause_name: &str, cause_message: &str) -> Value {
    json!({
        "_tag": "OrchestrationDispatchCommandError",
        "message": message,
        "cause": {"message": cause_message, "name": cause_name},
    })
}

pub(super) async fn project_by_root(state: &SharedState, root: &str) -> Option<String> {
    let root = root.to_owned();
    state
        .read(move |connection| {
            connection
                .query_row(
                    "SELECT project_id FROM projection_projects WHERE workspace_root = ?1 AND deleted_at IS NULL",
                    [root],
                    |row| row.get::<_, String>(0),
                )
                .map(Some)
                .or_else(|e| if matches!(e, rusqlite::Error::QueryReturnedNoRows) { Ok(None) } else { Err(e) })
        })
        .await
        .ok()
        .flatten()
}

async fn project_row(state: &SharedState, project_id: &str) -> Option<Value> {
    let id = project_id.to_owned();
    let shells = state
        .read(crate::orchestration::shell::read_project_shells)
        .await
        .ok()?;
    shells.into_iter().find(|p| p["id"] == id.as_str())
}

/// `ManagedProjectFolders`' scratch probe: `<base>/scratch`, unless the T3 home sits inside a
/// Git checkout (whose status and checkpoints the folder would inherit). Answered once.
static SCRATCH_PROBE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

pub async fn probe_scratch_root(base_dir: &std::path::Path) {
    let base = base_dir.to_string_lossy().into_owned();
    let root = match driver::repository_root(&base).await {
        Some(repository) => {
            eprintln!(
                "Threads without a project are off because the T3 home {base} is inside the Git repository {repository}."
            );
            None
        }
        None => Some(paths::resolve(&[&base, "scratch"])),
    };
    let _ = SCRATCH_PROBE.set(root);
}

/// `scratchRoot`: a symlinked scratch folder keeps the "No project" at whichever of the link or
/// its target the project was created with.
pub fn scratch_root(db: &crate::persistence::Db) -> Option<String> {
    let root = SCRATCH_PROBE.get()?.clone()?;
    let Ok(target) = std::fs::canonicalize(&root) else {
        return Some(root);
    };
    let target = target.to_string_lossy().into_owned();
    if target == root {
        return Some(root);
    }
    let lookup = target.clone();
    let known = db
        .read(move |connection| {
            connection
                .query_row(
                    "SELECT 1 FROM projection_projects WHERE workspace_root = ?1 AND deleted_at IS NULL",
                    [lookup],
                    |_| Ok(()),
                )
                .map(|()| true)
                .or_else(|error| match error {
                    rusqlite::Error::QueryReturnedNoRows => Ok(false),
                    other => Err(other),
                })
        })
        .unwrap_or(false);
    Some(if known { target } else { root })
}

/// `folderForThread`: a new folder of the thread's own under the No project folder, or `None`
/// for a project that is not No project.
pub fn folder_for_thread(
    db: &crate::persistence::Db,
    project_id: &str,
    thread_id: &str,
    text: &str,
) -> std::io::Result<Option<String>> {
    let Some(root) = scratch_root(db) else {
        return Ok(None);
    };
    let id = project_id.to_owned();
    let workspace_root = db
        .read(move |connection| crate::orchestration::runtime::read_project_row(connection, &id))
        .ok()
        .flatten()
        .filter(|project| project["deletedAt"].is_null())
        .and_then(|project| project["workspaceRoot"].as_str().map(str::to_owned));
    if workspace_root.is_none_or(|own| paths::resolve(&[&own]) != paths::resolve(&[&root])) {
        return Ok(None);
    }
    let date = crate::time::now_iso()[..10].to_owned();
    let words = folder_words(text);
    let id: String = thread_id
        .to_lowercase()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    let folder_for = |part: &str| {
        let name = [date.as_str(), &words, part]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("-");
        paths::join(&[&root, &name])
    };
    std::fs::create_dir_all(&root)?;
    let full = folder_for(&id);
    // Creating the folder claims its name; a racer moves on to the next one.
    for attempt in 1.. {
        let folder = match attempt {
            1 => folder_for(&id[id.len().saturating_sub(8)..]),
            2 => full.clone(),
            _ => format!("{full}-{}", &uuid::Uuid::new_v4().to_string()[..8]),
        };
        match std::fs::create_dir(&folder) {
            Ok(()) => return Ok(Some(folder)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

fn folder_words(text: &str) -> String {
    let lower = fold_latin_diacritics(text).to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit()))
        .filter(|word| !word.is_empty())
        .take(5)
        .collect();
    let joined: String = words.join("-").chars().take(48).collect();
    joined.trim_end_matches('-').to_owned()
}

/// `projects.ensureScratch`.
pub async fn ensure_scratch(state: &SharedState) -> Result<Value, Value> {
    let base = state.config.base_dir.to_string_lossy().into_owned();
    if let Some(repository) = driver::repository_root(&base).await {
        let message = format!(
            "Threads without a project are off because the T3 home {base} is inside the Git repository {repository}. If that repository was created by mistake, move {repository}/.git out of the way; otherwise point T3CODE_HOME (or --base-dir) at a folder outside it. Then restart T3 Code."
        );
        return Err(dispatch_error(
            &message,
            "ScratchUnavailableError",
            &message,
        ));
    }
    let root = paths::resolve(&[&base, "scratch"]);
    if let Err(error) = std::fs::create_dir_all(&root) {
        let message = "Failed to create the folder for threads without a project.";
        return Err(dispatch_error(
            message,
            "ScratchFolderError",
            &error.to_string(),
        ));
    }
    let workspace_root = match std::fs::canonicalize(&root) {
        Ok(target)
            if target.to_string_lossy() != root
                && project_by_root(state, &target.to_string_lossy())
                    .await
                    .is_some() =>
        {
            target.to_string_lossy().into_owned()
        }
        _ => root,
    };
    if let Some(existing) = project_by_root(state, &workspace_root).await {
        return Ok(json!({"projectId": existing}));
    }
    let id = uuid::Uuid::new_v4().to_string();
    let created = project_write::create_project(
        state,
        &object(json!({"commandId": format!("scratch-project:{id}"), "projectId": id, "title": "No project", "workspaceRoot": workspace_root})),
    )
    .await;
    match created {
        Ok(project) => {
            let project_id = project["id"].as_str().unwrap_or(&id).to_owned();
            let _ = project_write::update_project(
                state,
                &object(json!({"commandId": format!("scratch-project-icon:{id}"), "projectId": project_id, "projectIcon": {"kind": "lucide", "name": "message-square-dashed", "color": "gray"}})),
            )
            .await;
            Ok(json!({"projectId": project_id}))
        }
        Err(failure) => match project_by_root(state, &workspace_root).await {
            Some(winner) => Ok(json!({"projectId": winner})),
            None => {
                let text = "Failed to create the project for threads without a project.";
                Err(dispatch_error(
                    text,
                    "ScratchProjectError",
                    &failure.message(),
                ))
            }
        },
    }
}

fn object(value: Value) -> serde_json::Map<String, Value> {
    match value {
        Value::Object(fields) => fields,
        _ => serde_json::Map::new(),
    }
}

/// `projects.createNew`.
pub async fn create_new(state: &SharedState, name: &str) -> Result<Value, Value> {
    let folder_error = |folder: &str, cause: String| {
        let _ = folder;
        dispatch_error(
            "Failed to create the project folder.",
            "NamedProjectFolderError",
            &cause,
        )
    };
    let projects_root = paths::resolve(&[&state.config.base_dir.to_string_lossy(), "projects"]);
    std::fs::create_dir_all(&projects_root)
        .map_err(|e| folder_error(&projects_root, e.to_string()))?;
    let folder_name = new_project_folder_name(name);
    let mut workspace_root = None;
    for attempt in 1..=MAX_NAMED_FOLDER_ATTEMPTS {
        let candidate = paths::join(&[
            &projects_root,
            &if attempt == 1 {
                folder_name.clone()
            } else {
                format!("{folder_name}-{attempt}")
            },
        ]);
        match std::fs::create_dir(&candidate) {
            Ok(()) => {
                workspace_root = Some(candidate);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(folder_error(&candidate, e.to_string())),
        }
    }
    let Some(workspace_root) = workspace_root else {
        return Err(folder_error(
            &folder_name,
            format!("Every folder name for \"{folder_name}\" is taken."),
        ));
    };
    let remove = || {
        let _ = std::fs::remove_dir_all(&workspace_root);
    };
    let branch = driver::read_config_value(&workspace_root, "init.defaultBranch")
        .await
        .unwrap_or_else(|| "main".into());
    let scaffold = async {
        driver::exec(
            "ManagedProjectFolders.init",
            &workspace_root,
            &["init", &format!("--initial-branch={branch}")],
            Opts {
                timeout_ms: Some(10_000),
                ..Opts::default()
            },
        )
        .await
        .map_err(|e| e.message())?;
        std::fs::write(paths::join(&[&workspace_root, "README.md"]), readme(name))
            .map_err(|e| e.to_string())?;
        std::fs::create_dir(paths::join(&[&workspace_root, "assets"]))
            .map_err(|e| e.to_string())?;
        std::fs::write(
            paths::join(&[&workspace_root, "assets", "icon.svg"]),
            icon_svg(name),
        )
        .map_err(|e| e.to_string())?;
        driver::exec(
            "ManagedProjectFolders.add",
            &workspace_root,
            &[
                "-c",
                "core.safecrlf=false",
                "add",
                "--force",
                "--",
                "README.md",
                "assets/icon.svg",
            ],
            Opts {
                timeout_ms: Some(10_000),
                ..Opts::default()
            },
        )
        .await
        .map_err(|e| e.message())?;
        let commit = driver::exec(
            "ManagedProjectFolders.commit",
            &workspace_root,
            &["commit", "--message", "Initial commit"],
            Opts {
                timeout_ms: Some(30_000),
                ..Opts::lenient()
            },
        )
        .await;
        Ok::<Option<String>, String>(match commit {
            Ok(r) if r.exit_code == 0 => None,
            Ok(r) => Some(describe_commit_failure(&r.stderr)),
            Err(e) => Some(e.message()),
        })
    };
    let commit_error = match scaffold.await {
        Ok(commit_error) => commit_error,
        Err(cause) => {
            remove();
            return Err(folder_error(&workspace_root, cause));
        }
    };
    let id = uuid::Uuid::new_v4().to_string();
    let created = project_write::create_project(
        state,
        &object(json!({"commandId": format!("named-project:{id}"), "projectId": id, "title": name, "workspaceRoot": workspace_root})),
    )
    .await;
    match created {
        Ok(project) => {
            let mut result = json!({"projectId": project["id"].as_str().unwrap_or(&id), "workspaceRoot": workspace_root});
            if let Some(error) = commit_error {
                result["commitError"] = json!(error);
            }
            Ok(result)
        }
        Err(failure) => {
            if project_by_root(state, &workspace_root).await.is_none() {
                remove();
            }
            Err(dispatch_error(
                "Failed to create the project.",
                "NamedProjectCreateError",
                &failure.message(),
            ))
        }
    }
}

fn folders_error(operation: &str, detail: String) -> Value {
    json!({"_tag": "WorkspaceFoldersError", "detail": detail, "operation": operation})
}

fn task_folder_error(operation: &str, detail: String) -> Value {
    json!({"_tag": "TaskFolderError", "detail": detail, "operation": operation})
}

fn owns_history(folder: &str) -> bool {
    let git = paths::join(&[folder, ".git"]);
    std::fs::metadata(&git).is_ok_and(|m| m.is_dir())
}

pub(super) fn classify(folder: &str) -> &'static str {
    let exists = |path: &str| std::path::Path::new(path).exists();
    if exists(&paths::join(&[folder, ".git"])) {
        "git"
    } else if exists(folder) {
        "plain"
    } else {
        "missing"
    }
}

/// A folder's name within `ProjectTrackedFolder.name`, cut between grapheme clusters.
fn bounded_name(name: &str) -> String {
    use unicode_segmentation::UnicodeSegmentation as _;
    let name = name.trim();
    let mut length = 0;
    let end = name
        .grapheme_indices(true)
        .find(|(_, cluster)| {
            length += driver::js_len(cluster);
            length > FOLDER_NAME_MAX
        })
        .map_or(name.len(), |(start, _)| start);
    name[..end].trim_end().to_owned()
}

/// Only a regular file is read: a FIFO with no writer would block the read forever.
fn read_regular_file(path: &str) -> Option<String> {
    std::fs::metadata(path)
        .is_ok_and(|info| info.is_file())
        .then(|| std::fs::read_to_string(path).ok())
        .flatten()
}

/// The folders a `.code-workspace` file lists; `None` when it does not read as one.
fn code_workspace_folders(root: &str, file: &str) -> Option<Vec<(String, String)>> {
    let text = read_regular_file(&paths::join(&[root, file]))?;
    let parsed = crate::host::settings_file::parse_lenient(&text).ok()?;
    let mut listed = Vec::new();
    for folder in parsed["folders"].as_array()? {
        let folder = folder.as_object()?;
        let text = |key: &str| match folder.get(key) {
            None => Some(""),
            Some(value) => value.as_str(),
        };
        let (path, name) = (text("path")?, text("name")?);
        let resolved = paths::resolve(&[root, path]);
        if path.is_empty() || resolved != resolved.trim() {
            continue;
        }
        let name = match bounded_name(name) {
            name if name.is_empty() => bounded_name(&paths::basename(&resolved)),
            name => name,
        };
        listed.push((resolved, name));
    }
    Some(listed)
}

/// `isSubmodule`: the repository that pins a submodule owns its checkout.
pub fn is_submodule(folder: &str, is_repository: impl Fn(&str) -> bool) -> bool {
    let mut owner = paths::dirname(folder);
    while paths::dirname(&owner) != owner {
        if is_repository(&owner) {
            let declared =
                std::fs::read_to_string(paths::join(&[&owner, ".gitmodules"])).unwrap_or_default();
            return super::gitmodules::paths(&declared).contains(&paths::relative(&owner, folder));
        }
        owner = paths::dirname(&owner);
    }
    false
}

/// `workspace.scanFolders`.
pub fn scan_folders(workspace_root: &str, limit: usize) -> Result<Value, Value> {
    let root = paths::resolve(&[&paths::expand_home(workspace_root.trim())]);
    let mut names: Vec<String> = std::fs::read_dir(&root)
        .map_err(|_| folders_error("scan", format!("Could not read {root}.")))?
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let mut code_workspace_file = None;
    let mut listed: Vec<(String, String, &'static str)> = Vec::new();
    for name in names.iter().filter(|n| n.ends_with(".code-workspace")) {
        let Some(folders) = code_workspace_folders(&root, name) else {
            continue;
        };
        listed.extend(
            folders
                .into_iter()
                .map(|(path, name)| (path, name, "code-workspace")),
        );
        code_workspace_file = Some(paths::join(&[&root, name]));
        break;
    }
    let is_mix = names.iter().any(|n| n == "mix.exs");
    for name in names
        .iter()
        .filter(|n| !n.starts_with('.') && *n != "node_modules" && !(is_mix && *n == "deps"))
    {
        let folder = paths::join(&[&root, name]);
        if owns_history(&folder) {
            listed.push((folder, bounded_name(name), "child"));
            continue;
        }
        if std::path::Path::new(&paths::join(&[&folder, ".git"])).exists() {
            continue;
        }
        let mut nested: Vec<String> = std::fs::read_dir(&folder)
            .map(|it| {
                it.filter_map(Result::ok)
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|name| !name.starts_with('.') && name != "node_modules")
                    .map(|name| paths::join(&[&folder, &name]))
                    .collect()
            })
            .unwrap_or_default();
        nested.sort();
        for child in nested.into_iter().filter(|c| owns_history(c)) {
            let child_name = paths::basename(&child);
            listed.push((child, bounded_name(&child_name), "child"));
        }
    }
    let submodules = super::gitmodules::paths(
        &read_regular_file(&paths::join(&[&root, ".gitmodules"])).unwrap_or_default(),
    );
    let real_root = std::fs::canonicalize(&root)
        .map_or_else(|_| root.clone(), |p| p.to_string_lossy().into_owned());
    let mut seen = std::collections::HashSet::new();
    let mut folders = Vec::new();
    for (path, name, source) in listed {
        let real = std::fs::canonicalize(&path)
            .map_or_else(|_| path.clone(), |p| p.to_string_lossy().into_owned());
        if seen.contains(&real) || paths::is_within_root(&real_root, &real) {
            continue;
        }
        seen.insert(real);
        if submodules.contains(&paths::relative(&root, &path)) {
            continue;
        }
        let state = classify(&path);
        if state == "missing" {
            continue;
        }
        folders.push(json!({"path": path, "name": name, "isGitRepository": state == "git", "source": source}));
    }
    folders.truncate(limit);
    Ok(json!({
        "workspaceRoot": root,
        "isGitRepository": std::path::Path::new(&paths::join(&[&root, ".git"])).exists(),
        "codeWorkspaceFile": code_workspace_file,
        "folders": folders,
    }))
}

fn t3_project_file(root: &str) -> Option<Value> {
    let text = std::fs::read_to_string(paths::join(&[root, "t3.json"])).ok()?;
    crate::host::settings_file::parse_lenient(&text).ok()
}

pub struct WorktreeLayout {
    pub create: String,
    pub remove: Option<String>,
}

/// The commands a project lays its own thread folders out with (`worktreeLayout` in `t3.json`).
pub fn worktree_layout(root: &str) -> Option<WorktreeLayout> {
    const COMMAND_MAX_LENGTH: usize = 4096;
    let layout = t3_project_file(root)?["worktreeLayout"].take();
    // A command the schema refuses voids the file.
    let command = |kind: &str| {
        let text = layout[kind].as_str()?.trim();
        (!text.is_empty() && driver::js_len(text) <= COMMAND_MAX_LENGTH).then(|| text.to_owned())
    };
    let remove = command("remove");
    if remove.is_none() && !layout["remove"].is_null() {
        return None;
    }
    Some(WorktreeLayout {
        create: command("create")?,
        remove,
    })
}

/// Whether someone approved exactly this text: one changed character asks again.
pub fn layout_command_approved(
    connection: &rusqlite::Connection,
    project_id: &str,
    kind: &str,
    command: &str,
) -> rusqlite::Result<bool> {
    use rusqlite::OptionalExtension;
    let stored: Option<String> = connection
        .query_row(
            "SELECT command_hash FROM layout_command_approvals WHERE project_id = ?1 AND kind = ?2",
            [project_id, kind],
            |row| row.get(0),
        )
        .optional()?;
    Ok(stored.is_some_and(|hash| hash == command_hash(command)))
}

/// The folders a project's `t3.json` leaves out.
pub fn ignored_repositories(root: &str) -> Vec<String> {
    t3_project_file(root)
        .and_then(|file| file["ignoreRepositories"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(Value::as_str)
        .map(|entry| paths::resolve(&[root, entry]))
        .collect()
}

/// `discoverFolders`: the repositories inside a project folder now, less those its `t3.json`
/// leaves out. A link to one elsewhere is not inside it, whatever its name says.
pub(crate) fn discover_folders(workspace_root: &str) -> Vec<Value> {
    let root = paths::resolve(&[&paths::expand_home(workspace_root.trim())]);
    let ignored = ignored_repositories(&root);
    let left_out = |path: &str| {
        ignored
            .iter()
            .any(|entry| path == entry || paths::is_within_root(path, entry))
    };
    // Everything the scan could find would be dropped, so skip the walk.
    if left_out(&root) {
        return Vec::new();
    }
    let Ok(scan) = scan_folders(workspace_root, usize::MAX) else {
        return Vec::new();
    };
    let real = |path: &str| {
        std::fs::canonicalize(path)
            .map_or_else(|_| path.to_owned(), |p| p.to_string_lossy().into_owned())
    };
    let real_root = real(&root);
    let inside = |folder: &&Value| {
        let path = folder["path"].as_str().unwrap_or_default();
        let real = real(path);
        folder["isGitRepository"] == true
            && !left_out(path)
            && owns_history(path)
            && real != real_root
            && paths::is_within_root(&real, &real_root)
    };
    scan["folders"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(inside)
        .map(|folder| json!({"path": folder["path"], "name": folder["name"], "discovered": true}))
        .collect()
}

/// `mergeProjectFolders`: the found repositories, then the folders someone added. Someone chose
/// the added ones, so the found ones give way when both do not fit.
pub(crate) fn merge_folders(mut discovered: Vec<Value>, tracked: &[Value]) -> Vec<Value> {
    let added: Vec<Value> = tracked
        .iter()
        .filter(|folder| {
            folder["discovered"] != true && !discovered.iter().any(|d| d["path"] == folder["path"])
        })
        .take(PROJECT_TRACKED_FOLDERS_MAX)
        .cloned()
        .collect();
    discovered.truncate(PROJECT_TRACKED_FOLDERS_MAX - added.len());
    discovered.extend(added);
    discovered
}

/// `projectFolders`: every folder a project works in besides its own.
pub fn project_folders(project: &Value) -> Vec<Value> {
    let tracked = project["trackedFolders"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    merge_folders(
        discover_folders(project["workspaceRoot"].as_str().unwrap_or_default()),
        tracked,
    )
}

/// `workspace.listFolders`.
pub async fn list_folders(state: &SharedState, project_id: &str) -> Result<Value, Value> {
    let project = project_row(state, project_id)
        .await
        .ok_or_else(|| folders_error("list", format!("Project {project_id} was not found.")))?;
    let mut folders = tokio::task::spawn_blocking(move || {
        let mut folders = Vec::new();
        for folder in project_folders(&project) {
            let mut listed = json!({
                "name": folder["name"],
                "path": folder["path"],
                "state": classify(folder["path"].as_str().unwrap_or_default()),
            });
            if folder["discovered"] == true {
                listed["discovered"] = json!(true);
            }
            folders.push(listed);
        }
        folders
    })
    .await
    .map_err(|_| folders_error("list", "The folders could not be read.".into()))?;
    for folder in &mut folders {
        if folder["state"] == "git" {
            let path = folder["path"].as_str().unwrap_or_default().to_owned();
            let head = driver::exec(
                "WorkspaceFolders.list.hasCommits",
                &path,
                &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
                Opts::lenient(),
            )
            .await;
            if head.is_ok_and(|r| r.exit_code == 1) {
                folder["hasCommits"] = json!(false);
            }
        }
    }
    Ok(json!({"folders": folders}))
}

/// `workspace.taskFolder` (`TaskFolderStore.findContaining`).
pub async fn task_folder(state: &SharedState, worktree_path: &str) -> Result<Value, Value> {
    let path = worktree_path.to_owned();
    let row = state
        .read(move |connection| find_task_folder(connection, &path))
        .await
        .map_err(|_| task_folder_error("read", "Could not read task folders.".into()))?;
    Ok(json!({"taskFolder": row}))
}

/// The recorded task folder that holds `path`, as written or once links are resolved.
pub fn find_task_folder(
    connection: &rusqlite::Connection,
    path: &str,
) -> rusqlite::Result<Option<Value>> {
    if !paths::is_absolute(path) {
        return Ok(None);
    }
    let named = paths::resolve(&[path]);
    let ancestors = |p: &str| {
        let mut out = vec![p.to_owned()];
        let mut current = p.to_owned();
        while paths::dirname(&current) != current {
            current = paths::dirname(&current);
            out.push(current.clone());
        }
        out
    };
    let mut candidates = ancestors(&named);
    candidates.extend(ancestors(&paths::real_location(&named)));
    // The deepest folder first, whichever spelling found it.
    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.len()));
    let mut statement = connection.prepare(
                "SELECT root, project_id, project_root, anchor, project_path, project_is_worktree, repositories_json FROM task_folders WHERE root = ?1 OR real_root = ?1",
            )?;
    for candidate in &candidates {
        let mut rows = statement.query([candidate])?;
        if let Some(row) = rows.next()? {
            return Ok(Some(json!({
                "root": row.get::<_, String>(0)?,
                "projectId": row.get::<_, String>(1)?,
                "projectRoot": row.get::<_, String>(2)?,
                "anchor": row.get::<_, String>(3)?,
                "projectPath": row.get::<_, String>(4)?,
                "projectIsWorktree": row.get::<_, i64>(5)? != 0,
                "repositories": serde_json::from_str::<Value>(&row.get::<_, String>(6)?).unwrap_or(json!([])),
            })));
        }
    }
    Ok(None)
}

fn command_hash(command: &str) -> String {
    Sha256::digest(command.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `workspace.layoutCommands`.
pub async fn layout_commands(state: &SharedState, project_id: &str) -> Result<Value, Value> {
    let project = project_row(state, project_id)
        .await
        .ok_or_else(|| task_folder_error("read", format!("Project {project_id} was not found.")))?;
    let root = paths::resolve(&[project["workspaceRoot"].as_str().unwrap_or_default()]);
    let layout = worktree_layout(&root);
    let declared =
        layout.map(|layout| [("create", Some(layout.create)), ("remove", layout.remove)]);
    let mut commands = Vec::new();
    for (kind, command) in declared.into_iter().flatten() {
        let Some(command) = command else { continue };
        let (id, wanted) = (project_id.to_owned(), command.clone());
        let approved = state
            .read(move |connection| layout_command_approved(connection, &id, kind, &wanted))
            .await
            .map_err(|_| {
                task_folder_error(
                    "approve",
                    "Could not read the worktree layout command approvals.".into(),
                )
            })?;
        commands.push(json!({"kind": kind, "command": command, "approved": approved}));
    }
    Ok(json!({"commands": commands}))
}

/// `workspace.approveLayoutCommands`.
pub async fn approve_layout_commands(
    state: &SharedState,
    project_id: &str,
    approvals: &[Value],
) -> Result<Value, Value> {
    for approval in approvals {
        let kind = approval["kind"].as_str().unwrap_or_default().to_owned();
        let id = project_id.to_owned();
        let command = approval["command"].as_str().map(str::to_owned);
        state
            .write(move |connection| match command {
                None => connection.execute("DELETE FROM layout_command_approvals WHERE project_id = ?1 AND kind = ?2", [id, kind]).map(|_| ()),
                Some(command) => connection
                    .execute(
                        "INSERT INTO layout_command_approvals (project_id, kind, command_hash, approved_at) VALUES (?1, ?2, ?3, ?4)
                         ON CONFLICT (project_id, kind) DO UPDATE SET command_hash = excluded.command_hash, approved_at = excluded.approved_at",
                        [id, kind, command_hash(&command), crate::time::now_iso()],
                    )
                    .map(|_| ()),
            })
            .await
            .map_err(|_| task_folder_error("approve", "Could not read the worktree layout command approvals.".into()))?;
    }
    layout_commands(state, project_id).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_names_like_ts() {
        assert_eq!(new_project_folder_name("My New Project"), "my-new-project");
        assert_eq!(new_project_folder_name("Café  Déjà vu!"), "cafe-deja-vu");
        assert_eq!(new_project_folder_name("!!!"), "project");
        assert_eq!(new_project_folder_name("con"), "con-project");
    }

    #[test]
    fn icon_initials() {
        assert!(icon_svg("My Project").contains(">MP</text>"));
        assert!(icon_svg("x").contains("font-size=\"32\""));
    }
}
