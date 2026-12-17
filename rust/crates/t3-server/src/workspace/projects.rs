//! Managed project folders and workspace layout (`ManagedProjectFolders.ts`,
//! `ThreadWorkspaceService.promote`, `WorkspaceFolders.ts`, `TaskFolders.layoutCommands`,
//! `TaskFolderStore.findContaining`, `LayoutCommandApproval*.ts`).

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::paths;
use crate::SharedState;
use crate::vcs::driver::{self, Opts};

const ICON_BACKGROUNDS: [&str; 15] = [
    "#dc2626", "#ea580c", "#d97706", "#16a34a", "#059669", "#0d9488", "#0891b2", "#0284c7",
    "#2563eb", "#4f46e5", "#7c3aed", "#9333ea", "#c026d3", "#db2777", "#e11d48",
];
const MAX_NAMED_FOLDER_ATTEMPTS: usize = 100;
const PROJECT_TRACKED_FOLDERS_MAX: usize = 128;

pub(crate) fn fold_latin(text: &str) -> String {
    use icu_normalizer::DecomposingNormalizerBorrowed;
    let nfd = DecomposingNormalizerBorrowed::new_nfd().normalize(text);
    nfd.chars()
        .filter(|c| !matches!(*c as u32, 0x0300..=0x036F))
        .collect()
}

/// `newProjectFolderName`.
pub fn new_project_folder_name(name: &str) -> String {
    let lower = fold_latin(name).to_lowercase();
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

async fn project_by_root(state: &SharedState, root: &str) -> Option<String> {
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
    let created = state
        .orchestrator
        .mutate_project(json!({"type": "project.create", "commandId": format!("scratch-project:{id}"), "projectId": id, "title": "No project", "workspaceRoot": workspace_root}))
        .await;
    match created {
        Ok(project) => {
            let project_id = project["id"].as_str().unwrap_or(&id).to_owned();
            let _ = state
                .orchestrator
                .mutate_project(json!({"type": "project.update", "commandId": format!("scratch-project-icon:{id}"), "projectId": project_id, "projectIcon": {"kind": "lucide", "name": "message-square-dashed", "color": "gray"}}))
                .await;
            Ok(json!({"projectId": project_id}))
        }
        Err(message) => match project_by_root(state, &workspace_root).await {
            Some(winner) => Ok(json!({"projectId": winner})),
            None => {
                let text = "Failed to create the project for threads without a project.";
                Err(dispatch_error(text, "ScratchProjectError", &message))
            }
        },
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
    let created = state
        .orchestrator
        .mutate_project(json!({"type": "project.create", "commandId": format!("named-project:{id}"), "projectId": id, "title": name, "workspaceRoot": workspace_root}))
        .await;
    match created {
        Ok(project) => {
            let mut result = json!({"projectId": project["id"].as_str().unwrap_or(&id), "workspaceRoot": workspace_root});
            if let Some(error) = commit_error {
                result["commitError"] = json!(error);
            }
            Ok(result)
        }
        Err(message) => {
            if project_by_root(state, &workspace_root).await.is_none() {
                remove();
            }
            Err(dispatch_error(
                "Failed to create the project.",
                "NamedProjectCreateError",
                &message,
            ))
        }
    }
}

/// `projects.createFromThread` (`ThreadWorkspaceService.promote`).
pub async fn create_from_thread(state: &SharedState, thread_id: &str) -> Result<Value, Value> {
    let workspace_error = |reason: &str| dispatch_error(reason, "ThreadWorkspaceError", reason);
    let id = thread_id.to_owned();
    let thread = state
        .read(move |connection| {
            connection
                .query_row(
                    "SELECT project_id, title, json_extract(payload_json, '$.worktreePath') FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
                    [id],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?)),
                )
                .map(Some)
                .or_else(|e| if matches!(e, rusqlite::Error::QueryReturnedNoRows) { Ok(None) } else { Err(e) })
        })
        .await
        .map_err(|_| workspace_error("Could not read the thread."))?;
    let Some((project_id, title, worktree)) = thread else {
        return Err(workspace_error("Thread not found."));
    };
    let project = project_row(state, &project_id).await;
    let folder = worktree.or_else(|| {
        project
            .as_ref()
            .and_then(|p| p["workspaceRoot"].as_str().map(str::to_owned))
    });
    let scratch_root = paths::resolve(&[&state.config.base_dir.to_string_lossy(), "scratch"]);
    let scratch_available = driver::repository_root(&state.config.base_dir.to_string_lossy())
        .await
        .is_none();
    let is_scratch = scratch_available
        && project.as_ref().is_some_and(|p| {
            p["workspaceRoot"].as_str().map(|r| paths::resolve(&[r])) == Some(scratch_root.clone())
        });
    let already = project
        .as_ref()
        .is_some_and(|p| p["workspaceRoot"].as_str() == folder.as_deref())
        && !is_scratch;
    let real = |p: &str| {
        std::fs::canonicalize(p).map_or_else(|_| p.to_owned(), |r| r.to_string_lossy().into_owned())
    };
    let Some(folder) = folder.filter(|f| {
        scratch_available
            && real(&paths::dirname(f)) == real(&scratch_root)
            && (is_scratch || already)
    }) else {
        return Err(workspace_error(
            "Only a No project thread with its own folder can become a project.",
        ));
    };
    let new_id = uuid::Uuid::new_v4().to_string();
    let created = match project_by_root(state, &folder).await {
        Some(existing) => existing,
        None => state
            .orchestrator
            .mutate_project(json!({"type": "project.create", "commandId": format!("scratch-promotion-project:{new_id}"), "projectId": new_id, "title": title, "workspaceRoot": folder}))
            .await
            .map(|p| p["id"].as_str().unwrap_or(&new_id).to_owned())
            .map_err(|_| workspace_error("Could not create the project."))?,
    };
    let command = json!({
        "type": "thread.project.adopt-folder",
        "commandId": format!("scratch-promotion:{}", uuid::Uuid::new_v4()),
        "threadId": thread_id,
        "projectId": created,
    });
    if state.orchestrator.dispatch_json(command).await.is_err() {
        return Err(workspace_error(&format!(
            "Could not move \"{title}\". Try again."
        )));
    }
    Ok(json!({"projectId": created}))
}

fn folders_error(operation: &str, detail: String) -> Value {
    json!({"_tag": "WorkspaceFoldersError", "detail": detail, "operation": operation})
}

fn task_folder_error(operation: &str, detail: String) -> Value {
    json!({"_tag": "TaskFolderError", "detail": detail, "operation": operation})
}

fn owns_history(folder: &str) -> bool {
    let git = paths::join(&[folder, ".git"]);
    std::fs::metadata(&git)
        .is_ok_and(|m| m.is_dir() && std::path::Path::new(&paths::join(&[&git, "HEAD"])).exists())
}

fn classify(folder: &str) -> &'static str {
    match std::fs::metadata(folder) {
        Ok(m) if m.is_dir() => {
            if std::fs::symlink_metadata(paths::join(&[folder, ".git"])).is_ok() {
                "git"
            } else {
                "plain"
            }
        }
        _ => "missing",
    }
}

fn bounded_name(name: &str) -> String {
    name.chars().take(128).collect()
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
        let Ok(text) = std::fs::read_to_string(paths::join(&[&root, name])) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let Some(folders) = parsed["folders"].as_array() else {
            continue;
        };
        for folder in folders {
            if let Some(p) = folder["path"].as_str() {
                let path = paths::resolve(&[&root, p]);
                let name = folder["name"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| paths::basename(&path));
                listed.push((path, bounded_name(&name), "code-workspace"));
            }
        }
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
        if std::fs::symlink_metadata(paths::join(&[&folder, ".git"])).is_ok()
            || !std::path::Path::new(&folder).is_dir()
        {
            continue;
        }
        let mut nested: Vec<String> = std::fs::read_dir(&folder)
            .map(|it| {
                it.filter_map(Result::ok)
                    .filter(|e| e.path().is_dir())
                    .map(|e| e.path().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        nested.sort();
        for child in nested.into_iter().filter(|c| owns_history(c)) {
            let child_name = paths::basename(&child);
            listed.push((child, bounded_name(&child_name), "child"));
        }
    }
    let submodules: Vec<String> = std::fs::read_to_string(paths::join(&[&root, ".gitmodules"]))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            l.trim()
                .strip_prefix("path")
                .map(|r| r.trim_start().trim_start_matches('=').trim().to_owned())
        })
        .collect();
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
    serde_json::from_str(&text).ok()
}

/// `workspace.listFolders`.
pub async fn list_folders(state: &SharedState, project_id: &str) -> Result<Value, Value> {
    let project = project_row(state, project_id)
        .await
        .ok_or_else(|| folders_error("list", format!("Project {project_id} was not found.")))?;
    let root = project["workspaceRoot"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let ignored: Vec<String> = t3_project_file(&root)
        .and_then(|f| f["ignoreRepositories"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(Value::as_str)
        .map(|e| paths::resolve(&[&root, e]))
        .collect();
    let mut folders: Vec<Value> = Vec::new();
    if !ignored.iter().any(|e| paths::is_within_root(&root, e))
        && let Ok(scan) = scan_folders(&root, usize::MAX)
    {
        for folder in scan["folders"].as_array().into_iter().flatten() {
            let path = folder["path"].as_str().unwrap_or_default();
            if folder["source"] != "child"
                || !paths::is_within_root(path, &root)
                || ignored.iter().any(|i| paths::is_within_root(path, i))
            {
                continue;
            }
            folders.push(json!({"name": folder["name"], "path": path, "state": if folder["isGitRepository"] == true { "git" } else { "plain" }, "discovered": true}));
        }
    }
    folders.truncate(PROJECT_TRACKED_FOLDERS_MAX);
    for tracked in project["trackedFolders"].as_array().into_iter().flatten() {
        if tracked["discovered"] == true {
            continue;
        }
        let path = tracked["path"].as_str().unwrap_or_default();
        if folders.iter().any(|f| f["path"] == path) {
            continue;
        }
        folders.push(json!({"name": tracked["name"], "path": path, "state": classify(path)}));
    }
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
    if !paths::is_absolute(worktree_path) {
        return Ok(json!({"taskFolder": null}));
    }
    let named = paths::resolve(&[worktree_path]);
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
    if let Ok(real) = std::fs::canonicalize(&named) {
        candidates.extend(ancestors(&real.to_string_lossy()));
    }
    let row = state
        .read(move |connection| {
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
        })
        .await
        .map_err(|_| task_folder_error("read", "Could not read task folders.".into()))?;
    Ok(json!({"taskFolder": row}))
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
    let layout = t3_project_file(&root)
        .map(|f| f["worktreeLayout"].clone())
        .unwrap_or(Value::Null);
    let mut commands = Vec::new();
    for kind in ["create", "remove"] {
        let Some(command) = layout[kind]
            .as_str()
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(str::to_owned)
        else {
            continue;
        };
        let (id, kind_owned) = (project_id.to_owned(), kind.to_owned());
        let stored = state
            .read(move |connection| {
                connection
                    .query_row("SELECT command_hash FROM layout_command_approvals WHERE project_id = ?1 AND kind = ?2", [id, kind_owned], |row| row.get::<_, String>(0))
                    .map(Some)
                    .or_else(|e| if matches!(e, rusqlite::Error::QueryReturnedNoRows) { Ok(None) } else { Err(e) })
            })
            .await
            .map_err(|_| task_folder_error("approve", "Could not read the worktree layout command approvals.".into()))?;
        let approved = stored.is_some_and(|h| h == command_hash(&command));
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

/// `workspace.addTaskFolderRepository`: the checks that come before any worktree is made.
pub async fn add_task_folder_repository(
    state: &SharedState,
    thread_id: &str,
    repository_path: &str,
) -> Result<Value, Value> {
    let id = thread_id.to_owned();
    let thread = state
        .read(move |connection| {
            connection
                .query_row(
                    "SELECT json_extract(payload_json, '$.worktreePath'), json_extract(payload_json, '$.branch') FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
                    [id],
                    |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?)),
                )
                .map(Some)
                .or_else(|e| if matches!(e, rusqlite::Error::QueryReturnedNoRows) { Ok(None) } else { Err(e) })
        })
        .await
        .map_err(|_| task_folder_error("add-repository", "Could not read the thread".into()))?;
    let Some((Some(worktree), Some(_branch))) = thread else {
        return Err(task_folder_error(
            "add-repository",
            "This thread does not work in a worktree.".into(),
        ));
    };
    let found = task_folder(state, &worktree).await?;
    if found["taskFolder"].is_null() {
        return Err(task_folder_error(
            "add-repository",
            "This thread's worktree is not a task folder.".into(),
        ));
    }
    let _ = repository_path;
    Err(task_folder_error(
        "add-repository",
        "Adding a repository to a task folder is not available on this server yet.".into(),
    ))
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
