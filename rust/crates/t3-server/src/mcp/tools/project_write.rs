//! The project writes (`toolkits/project/handlers.ts` over `ProjectService`): `t3_project_create`,
//! `t3_project_update`, `t3_project_delete` and `t3_project_clone`.

use serde_json::{Map, Value, json};

use super::project::{hydrate, project_row, with_saved_settings};
use super::{access, writes};
use super::{failure, ok};
use crate::SharedState;
use crate::mcp::{Caller, ToolResult};
use crate::orchestration::runtime::ProjectFailure;
use crate::orchestration::str_field;
use crate::vcs::driver::{self, Opts};
use crate::workspace::paths;
use crate::workspace::worktree_restore::gitfile_target;

/// Projects are decided and committed one at a time, so a folder check holds for its commit.
static LANE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `PROJECT_TRACKED_FOLDERS_MAX`.
const TRACKED_FOLDERS_MAX: usize = 128;

fn invalid(message: &str) -> Value {
    failure("invalid_request", message)
}

/// `projectFailure`.
fn project_failure(error: ProjectFailure) -> Value {
    let message = match error {
        ProjectFailure::Failed | ProjectFailure::Reused(_) | ProjectFailure::Root(_) => {
            return access::unavailable();
        }
        ProjectFailure::Invalid(detail) => detail,
        ProjectFailure::NotFound => "The project was not found.".into(),
        ProjectFailure::Conflict { .. } => {
            "The workspace is already registered to a project.".into()
        }
        ProjectFailure::NotEmpty(_) => {
            "The project is not empty; force=true is required to delete it.".into()
        }
    };
    invalid(&message)
}

/// `WorkspacePaths.normalizeWorkspaceRoot`: `~` expanded, resolved, and an existing folder.
fn normalize_root(root: &str, create_if_missing: bool) -> Result<String, ProjectFailure> {
    paths::normalize_workspace_root(root.trim(), create_if_missing)
        .map_err(|error| ProjectFailure::Root(error.defect()))
}

/// `rejectWorktreeContainer`.
async fn reject_worktree_container(root: &str) -> Result<(), ProjectFailure> {
    if !is_worktree_container(root).await {
        return Ok(());
    }
    Err(ProjectFailure::Invalid(format!(
        "{root} holds a repository's worktrees but is not a checkout itself. Add one of its worktrees as the project instead."
    )))
}

/// `makeIsWorktreeContainer`: a folder whose `.git` file points at metadata inside it, with a
/// linked worktree inside, and either bare or with commits but no index. Anything this cannot
/// establish answers false.
async fn is_worktree_container(root: &str) -> bool {
    let Ok(pointer) = std::fs::read_to_string(paths::join(&[root, ".git"])) else {
        return false;
    };
    let Some(target) = gitfile_target(&pointer) else {
        return false;
    };
    let (Ok(real_root), Ok(git_dir)) = (
        std::fs::canonicalize(root),
        std::fs::canonicalize(paths::resolve(&[root, target])),
    ) else {
        return false;
    };
    let inside = |path: &std::path::Path| path != real_root && path.starts_with(&real_root);
    if !inside(&git_dir) {
        return false;
    }
    let git = async |args: &[&str]| {
        driver::exec(
            "ProjectService.isWorktreeContainer",
            root,
            args,
            Opts::lenient(),
        )
        .await
        .ok()
        .filter(|output| output.exit_code == 0)
        .map(|output| output.stdout)
    };
    let Some(bare) = git(&["rev-parse", "--is-bare-repository"]).await else {
        return false;
    };
    if bare.trim() != "true"
        && (git(&["rev-parse", "--quiet", "--verify", "HEAD^{commit}"])
            .await
            .is_none()
            || git_dir.join("index").exists())
    {
        return false;
    }
    let listed = match git(&["worktree", "list", "--porcelain", "-z"]).await {
        Some(listed) => Some(listed),
        // Git before 2.36 has no `-z` here.
        None => git(&["worktree", "list", "--porcelain"])
            .await
            .map(|lines| lines.replace('\n', "\0")),
    };
    listed.is_some_and(|listed| {
        listed
            .split('\0')
            .filter_map(|field| field.strip_prefix("worktree "))
            // The first is the main worktree, the metadata folder here.
            .skip(1)
            .any(|path| std::fs::canonicalize(path).is_ok_and(|real| inside(&real)))
    })
}

fn real_path(path: &str) -> String {
    std::fs::canonicalize(path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_owned())
}

/// `discoverFolders`: the repositories found inside the project's folder.
pub(crate) fn discover_folders(root: &str) -> Vec<Value> {
    let Ok(scan) = crate::workspace::projects::scan_folders(root, usize::MAX) else {
        return Vec::new();
    };
    let real_root = real_path(root);
    scan["folders"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|folder| folder["isGitRepository"] == true)
        .filter_map(|folder| {
            let path = str_field(folder, "path")?;
            let real = real_path(path);
            (real != real_root && paths::is_within_root(&real, &real_root))
                .then(|| json!({"path": path, "name": folder["name"], "discovered": true}))
        })
        .collect()
}

/// `mergeProjectFolders`.
pub(crate) fn merge_folders(discovered: Vec<Value>, tracked: &[Value]) -> Vec<Value> {
    let added: Vec<Value> = tracked
        .iter()
        .filter(|folder| {
            folder["discovered"] != true && !discovered.iter().any(|d| d["path"] == folder["path"])
        })
        .take(TRACKED_FOLDERS_MAX)
        .cloned()
        .collect();
    let room = TRACKED_FOLDERS_MAX - added.len();
    discovered.into_iter().take(room).chain(added).collect()
}

/// `normalizeTrackedFolders`.
fn normalize_tracked_folders(
    root: &str,
    folders: &[Value],
    known: &[Value],
) -> Result<Vec<Value>, ProjectFailure> {
    let invalid = |detail: String| Err(ProjectFailure::Invalid(detail));
    let real_root = real_path(root);
    let mut normalized: Vec<Value> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for folder in folders.iter().filter(|f| f["discovered"] != true) {
        let raw = str_field(folder, "path").unwrap_or_default();
        if !paths::is_absolute(raw) {
            return invalid(format!("Tracked folder '{raw}' must be an absolute path."));
        }
        let folder_path = paths::resolve(&[raw]);
        let real = real_path(&folder_path);
        if paths::is_within_root(root, &folder_path) || paths::is_within_root(&real_root, &real) {
            return invalid(if folder_path == root || real == real_root {
                "The project's own folder is always part of it; track other folders.".into()
            } else {
                format!("Tracked folder '{folder_path}' contains the project's own folder.")
            });
        }
        if seen.contains(&real) {
            return invalid(format!("Tracked folder '{folder_path}' is listed twice."));
        }
        seen.push(real);
        normalized.push(json!({"path": folder_path, "name": folder["name"]}));
    }
    if normalized.len() > TRACKED_FOLDERS_MAX {
        return invalid(format!(
            "A project tracks at most {TRACKED_FOLDERS_MAX} added folders; {} were given.",
            normalized.len()
        ));
    }
    for folder in &normalized {
        if known.iter().any(|k| k["path"] == folder["path"]) {
            continue;
        }
        let path = str_field(folder, "path").unwrap_or_default();
        if !std::path::Path::new(path).is_dir() {
            return invalid(format!("'{path}' is not a folder on this machine."));
        }
    }
    Ok(merge_folders(discover_folders(root), &normalized))
}

/// `saveProjectSettings`: the project's own scripts and defaults, as settings overrides.
async fn save_project_settings(
    state: &SharedState,
    project_id: &str,
    input: &Map<String, Value>,
) -> Result<(), ProjectFailure> {
    let keys = [
        ("scripts", "defaultProjectScripts"),
        ("defaultModelSelection", "defaultModelSelection"),
        ("defaultThreadEnvMode", "defaultThreadEnvMode"),
        ("autoPull", "defaultAutoPull"),
    ];
    if keys.iter().all(|(key, _)| !input.contains_key(*key)) {
        return Ok(());
    }
    let settings = state.host.settings.get();
    let mut entry = settings
        .get("projectSettingsOverrides")
        .and_then(|o| o.get(project_id))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for (key, setting) in keys {
        match input.get(key) {
            None => {}
            // A cleared project default inherits the machine's setting again.
            Some(Value::Null) => {
                entry.shift_remove(setting);
            }
            Some(value) => {
                entry.insert(setting.into(), value.clone());
            }
        }
    }
    let mut overrides = Map::new();
    overrides.insert(project_id.to_owned(), Value::Object(entry));
    let mut patch = Map::new();
    patch.insert("projectSettingsOverrides".into(), Value::Object(overrides));
    state
        .host
        .settings
        .update(&patch, None)
        .await
        .map(|_| ())
        .map_err(|_| ProjectFailure::Failed)
}

/// `readCommitted`: the hydrated project, deleted or not. A write that changed the folder has
/// just invalidated its enrichment, so the repository identity reads as unknown until the next
/// read (`ProjectEnrichment.getAvailable` after `invalidate`).
async fn read_committed(
    state: &SharedState,
    project_id: &str,
    invalidated: bool,
) -> Result<Value, ProjectFailure> {
    let id = project_id.to_owned();
    let row = state
        .read(move |connection| crate::orchestration::runtime::read_project_row(connection, &id))
        .await
        .map_err(|_| ProjectFailure::Failed)?
        .ok_or(ProjectFailure::Failed)?;
    let stored_favicon = row["faviconPath"].clone();
    let mut project = hydrate(row).await;
    if let Some(root) = str_field(&project, "workspaceRoot") {
        project["repositoryIdentity"] = crate::forge::enrichment::available(root).0;
    }
    if invalidated {
        project["faviconPath"] = stored_favicon;
    }
    Ok(project)
}

/// `ProjectService.create`.
pub(crate) async fn create_project(
    state: &SharedState,
    input: &Map<String, Value>,
) -> Result<Value, ProjectFailure> {
    let project_id = str_field(&Value::Object(input.clone()), "projectId")
        .unwrap_or_default()
        .to_owned();
    let root = normalize_root(
        input["workspaceRoot"].as_str().unwrap_or_default(),
        input.get("createWorkspaceRootIfMissing") == Some(&json!(true)),
    )?;
    reject_worktree_container(&root).await?;
    let tracked: Vec<Value> = input
        .get("trackedFolders")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let tracked = normalize_tracked_folders(&root, &tracked, &[])?;
    let _lane = LANE.lock().await;
    let mut command = json!({
        "type": "project.create",
        "commandId": input["commandId"],
        "projectId": project_id,
        "title": input["title"],
        "workspaceRoot": root,
        "trackedFolders": tracked,
    });
    for key in ["defaultModelSelection", "scripts"] {
        if let Some(value) = input.get(key) {
            command[key] = value.clone();
        }
    }
    let mut saved = Map::new();
    for key in ["scripts", "defaultModelSelection"] {
        if let Some(value) = input.get(key) {
            saved.insert(key.into(), value.clone());
        }
    }
    commit(state, &command, &project_id, &saved).await?;
    read_committed(state, &project_id, true).await
}

/// The settings `withSavedProjectSettings` reads; a failed read keeps the project as stored.
fn with_settings(state: &SharedState, project: Value) -> Value {
    with_saved_settings(
        &crate::server_config::read_settings(&state.config.settings_path()),
        project,
    )
}

pub async fn create(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    writes::environment_adder(state, caller).await?;
    let mut input = args.as_object().cloned().unwrap_or_default();
    let model_given = input
        .get("defaultModelSelection")
        .is_some_and(|v| !v.is_null());
    let Some(root) = input.remove("workspaceRoot") else {
        let listed = |key: &str| {
            input
                .get(key)
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
        };
        if listed("scripts")
            || listed("trackedFolders")
            || input.contains_key("createWorkspaceRootIfMissing")
            || model_given
        {
            return Err(invalid(
                "A project started from its title takes only a title; set scripts or defaultModelSelection afterwards with t3_project_update.",
            ));
        }
        let title = str_field(args, "title")
            .unwrap_or_default()
            .trim()
            .to_owned();
        let created = crate::workspace::projects::create_new(state, &title)
            .await
            .map_err(|error| {
                let message = error["message"]
                    .as_str()
                    .or_else(|| error["error"]["message"].as_str())
                    .unwrap_or("The project could not be created.");
                failure("orchestration_error", message)
            })?;
        let project_id = str_field(&created, "projectId")
            .unwrap_or_default()
            .to_owned();
        if let Some(scripts) = input.get("scripts") {
            let mut saved = Map::new();
            saved.insert("scripts".into(), scripts.clone());
            save_project_settings(state, &project_id, &saved)
                .await
                .map_err(project_failure)?;
        }
        // Creating the folder invalidated its enrichment, as on the workspace-root path.
        let committed = read_committed(state, &project_id, true)
            .await
            .map_err(project_failure)?;
        let mut project = with_settings(state, committed);
        if let Some(error) = created.get("commitError") {
            project["commitError"] = error.clone();
        }
        return ok(project);
    };
    if model_given {
        return Err(invalid(
            "Creating a project does not set its default model; set defaultModelSelection afterwards with t3_project_update.",
        ));
    }
    let command_id = access::new_command_id();
    input.insert("workspaceRoot".into(), root);
    input.insert("commandId".into(), json!(command_id));
    input.insert("projectId".into(), json!(command_id));
    if let Some(Value::String(title)) = input.get_mut("title") {
        *title = title.trim().to_owned();
    }
    let created = create_project(state, &input)
        .await
        .map_err(project_failure)?;
    ok(with_settings(state, created))
}

/// The folders an update leaves tracked; none when it changes neither them nor the root. Moving
/// the project's folder re-checks the folders it keeps.
fn tracked_folders(
    input: &Map<String, Value>,
    root: &str,
    current: &Value,
) -> Result<Option<Vec<Value>>, ProjectFailure> {
    let listed = |key: &str| input.get(key).and_then(Value::as_array);
    let resolved = |folder: &Value| paths::resolve(&[folder.as_str().unwrap_or_default()]);
    let untracked: Vec<String> = listed("untrackFolders")
        .into_iter()
        .flatten()
        .map(resolved)
        .collect();
    let tracking = listed("trackFolders").map_or(&[][..], Vec::as_slice);
    if listed("trackedFolders").is_none()
        && untracked.is_empty()
        && tracking.is_empty()
        && current["workspaceRoot"] == *root
    {
        return Ok(None);
    }
    let held = current["trackedFolders"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let mut kept: Vec<Value> = listed("trackedFolders")
        .map_or(held, Vec::as_slice)
        .iter()
        .filter(|f| f["discovered"] != true && !untracked.contains(&resolved(&f["path"])))
        .cloned()
        .collect();
    let added: Vec<Value> = tracking
        .iter()
        .filter(|f| {
            !kept
                .iter()
                .any(|entry| resolved(&entry["path"]) == resolved(&f["path"]))
        })
        .cloned()
        .collect();
    kept.extend(added);
    normalize_tracked_folders(root, &kept, held).map(Some)
}

/// `ProjectService.commit` with `saveProjectSettings` before it: a failed settings write commits
/// nothing, and a retry of a committed command leaves the settings alone. Runs under [`LANE`].
async fn commit(
    state: &SharedState,
    command: &Value,
    project_id: &str,
    settings: &Map<String, Value>,
) -> Result<(), ProjectFailure> {
    if state.orchestrator.project_command_commits(command).await {
        save_project_settings(state, project_id, settings).await?;
    }
    state.orchestrator.commit_project_mutation(command).await
}

/// `ProjectService.update`.
pub(crate) async fn update_project(
    state: &SharedState,
    input: &Map<String, Value>,
) -> Result<Value, ProjectFailure> {
    let project_id = input["projectId"].as_str().unwrap_or_default().to_owned();
    let id = project_id.clone();
    let existing = state
        .read(move |connection| crate::orchestration::runtime::read_project_row(connection, &id))
        .await
        .map_err(|_| ProjectFailure::Failed)?
        .filter(|row| row["deletedAt"].is_null())
        .ok_or(ProjectFailure::NotFound)?;
    let previous_root = existing["workspaceRoot"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let root = match input.get("workspaceRoot").and_then(Value::as_str) {
        None => previous_root.clone(),
        Some(root) => normalize_root(root, false)?,
    };
    if root != previous_root {
        reject_worktree_container(&root).await?;
    }
    let _lane = LANE.lock().await;
    // Read again under the lane: an update that ran meanwhile may have changed what it tracks.
    let id = project_id.clone();
    let current = state
        .read(move |connection| crate::orchestration::runtime::read_project_row(connection, &id))
        .await
        .map_err(|_| ProjectFailure::Failed)?
        .filter(|row| row["deletedAt"].is_null());
    let held_root = current
        .as_ref()
        .and_then(|row| str_field(row, "workspaceRoot"))
        .unwrap_or_default();
    if let Some(expected) = input
        .get("expectedMissingWorkspaceRoot")
        .filter(|_| current.is_some())
    {
        let present = match std::fs::metadata(held_root) {
            Ok(found) => found.is_dir(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => {
                return Err(ProjectFailure::Invalid(format!(
                    "Could not check the project directory: {held_root}"
                )));
            }
        };
        if present || expected != held_root {
            return Err(ProjectFailure::Invalid(
                "The project directory is available. Reopen the thread and try again.".into(),
            ));
        }
    }
    let mut command = Map::new();
    command.insert("type".into(), json!("project.update"));
    command.insert("commandId".into(), input["commandId"].clone());
    command.insert("projectId".into(), json!(project_id));
    if let Some(title) = input.get("title") {
        command.insert("title".into(), title.clone());
    }
    if root != previous_root {
        command.insert("workspaceRoot".into(), json!(root));
    }
    for key in [
        "defaultModelSelection",
        "autoPull",
        "projectIcon",
        "faviconPath",
        "defaultThreadEnvMode",
        "scripts",
        "pinned",
        "archived",
    ] {
        if let Some(value) = input.get(key) {
            command.insert(key.into(), value.clone());
        }
    }
    if let Some(current) = &current {
        let root = if root == previous_root {
            held_root
        } else {
            &root
        };
        if let Some(tracked) = tracked_folders(input, root, current)? {
            command.insert("trackedFolders".into(), json!(tracked));
        }
    }
    commit(state, &Value::Object(command), &project_id, input).await?;
    let invalidated = root != previous_root || input.contains_key("faviconPath");
    read_committed(state, &project_id, invalidated).await
}

pub async fn update(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    writes::environment_writer(state, caller).await?;
    let mut input = args.as_object().cloned().unwrap_or_default();
    input.insert("commandId".into(), json!(access::new_command_id()));
    if let Some(Value::String(title)) = input.get_mut("title") {
        *title = title.trim().to_owned();
    }
    let updated = update_project(state, &input)
        .await
        .map_err(project_failure)?;
    ok(with_settings(state, updated))
}

/// `ManagedProjectFolders.isScratchProject`: the project at the "No project" folder.
pub(crate) async fn is_scratch_project(state: &SharedState, project_id: &str) -> bool {
    let Ok(Some(row)) = project_row(state, project_id).await else {
        return false;
    };
    let scratch = paths::resolve(&[&state.config.base_dir.to_string_lossy(), "scratch"]);
    let root = paths::resolve(&[row["workspaceRoot"].as_str().unwrap_or_default()]);
    root == scratch || root == real_path(&scratch)
}

/// `ProjectService.delete` up to the project itself: its threads go first (with `force`). Says
/// whether this is the project's first delete.
async fn delete_project_threads(
    state: &SharedState,
    project_id: &str,
    command_id: &str,
    force: bool,
) -> Result<bool, ProjectFailure> {
    let id = project_id.to_owned();
    let existing = state
        .read(move |connection| crate::orchestration::runtime::read_project_row(connection, &id))
        .await
        .map_err(|_| ProjectFailure::Failed)?
        .ok_or(ProjectFailure::NotFound)?;
    let first_delete = existing["deletedAt"].is_null();
    if first_delete {
        let id = project_id.to_owned();
        let threads: Vec<String> = state
            .read(move |connection| {
                let mut statement = connection.prepare(
                    "SELECT thread_id FROM orchestration_v2_projection_threads
                     WHERE project_id = ?1 AND deleted_at IS NULL
                     ORDER BY json_extract(payload_json, '$.createdAt') DESC",
                )?;
                statement
                    .query_map([id], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()
            })
            .await
            .map_err(|_| ProjectFailure::Failed)?;
        if !threads.is_empty() && !force {
            return Err(ProjectFailure::NotEmpty(project_id.to_owned()));
        }
        for thread_id in threads {
            let command = json!({
                "type": "thread.delete",
                "commandId": format!("{command_id}:delete-thread:{thread_id}"),
                "threadId": thread_id,
            });
            state
                .orchestrator
                .dispatch_json(command)
                .await
                .map_err(|_| ProjectFailure::Failed)?;
        }
    }
    Ok(first_delete)
}

/// `ProjectService.delete`.
pub(crate) async fn delete_project(
    state: &SharedState,
    project_id: &str,
    command_id: &str,
    force: bool,
) -> Result<Value, ProjectFailure> {
    let first_delete = delete_project_threads(state, project_id, command_id, force).await?;
    state
        .orchestrator
        .commit_project_mutation(&json!({
            "type": "project.delete",
            "commandId": command_id,
            "projectId": project_id,
        }))
        .await?;
    if first_delete {
        clear_project_settings_overrides(state, project_id).await;
    }
    read_committed(state, project_id, true).await
}

/// `clearProjectSettingsOverrides` (`deletedProjectOverridePatch`), best effort.
async fn clear_project_settings_overrides(state: &SharedState, project_id: &str) {
    let settings = state.host.settings.get();
    let entry = settings
        .get("projectSettingsOverrides")
        .and_then(|o| o.get(project_id));
    let patch_entry = match entry.and_then(|e| e.get("worktreeCleanup")) {
        Some(cleanup) => json!({"worktreeCleanup": cleanup, "providerInstances": {}}),
        None => Value::Null,
    };
    let mut overrides = Map::new();
    overrides.insert(project_id.to_owned(), patch_entry);
    let mut patch = Map::new();
    patch.insert("projectSettingsOverrides".into(), Value::Object(overrides));
    let _ = state.host.settings.update(&patch, None).await;
}

pub async fn delete(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    writes::environment_writer(state, caller).await?;
    let project_id = str_field(args, "projectId").unwrap_or_default();
    if is_scratch_project(state, project_id).await {
        return Err(invalid(
            "\"No project\" is the built-in scratch project and cannot be deleted through MCP. The user can remove it in Settings.",
        ));
    }
    let deleted = delete_project(
        state,
        project_id,
        &access::new_command_id(),
        args["force"] == true,
    )
    .await
    .map_err(project_failure)?;
    crate::forge::project_clone::discard(project_id).await;
    ok(deleted)
}
