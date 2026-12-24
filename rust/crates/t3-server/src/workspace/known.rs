//! `KnownWorkspaces` (`apps/server/src/workspace/KnownWorkspaces.ts`) and the managed worktree
//! directories (`apps/server/src/worktreesDirectory.ts`): where client writes may land.

use std::collections::HashMap;

use serde_json::Value;

use super::paths::{self, is_within_root};
use crate::SharedState;

/// `config.worktreesDir`.
pub fn default_worktrees_dir(state: &SharedState) -> String {
    default_directory(&state.config)
}

fn default_directory(config: &crate::config::ServerConfig) -> String {
    config
        .base_dir
        .join("worktrees")
        .to_string_lossy()
        .into_owned()
}

fn is_filesystem_root(directory: &str) -> bool {
    paths::dirname(directory) == directory
}

/// `resolveWorktreesDirectory`.
pub fn resolve_worktrees_directory(setting: &str, default_dir: &str) -> Option<String> {
    if setting.is_empty() {
        return Some(default_dir.to_owned());
    }
    let expanded = paths::expand_home(setting);
    if !paths::is_absolute(&expanded) {
        return None;
    }
    let resolved = paths::resolve(&[&expanded]);
    (!is_filesystem_root(&resolved)).then_some(resolved)
}

/// `managedWorktreesDirectories`.
pub fn managed_worktrees_directories(state: &SharedState) -> Vec<String> {
    managed_directories(&state.config)
}

pub fn managed_directories(config: &crate::config::ServerConfig) -> Vec<String> {
    let settings = crate::server_config::read_settings(&config.settings_path());
    let default_dir = default_directory(config);
    let mut directories = vec![default_dir.clone()];
    let current = settings
        .get("worktreesDirectory")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let previous = settings
        .get("previousWorktreesDirectories")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    for setting in std::iter::once(current).chain(previous) {
        if let Some(directory) = resolve_worktrees_directory(&setting, &default_dir)
            && !directories.contains(&directory)
        {
            directories.push(directory);
        }
    }
    directories
}

/// The configured worktrees directory (`resolveWorktreesDirectory` of the current setting).
pub fn worktrees_directory(state: &SharedState) -> String {
    let settings = crate::server_config::read_settings(&state.config.settings_path());
    let default_dir = default_worktrees_dir(state);
    let setting = settings
        .get("worktreesDirectory")
        .and_then(Value::as_str)
        .unwrap_or_default();
    resolve_worktrees_directory(setting, &default_dir).unwrap_or(default_dir)
}

fn resolve_root(value: &str, allow_missing: bool) -> Option<String> {
    let resolved = paths::resolve(&[value]);
    let root = match std::fs::canonicalize(&resolved) {
        Ok(real) => real.to_string_lossy().into_owned(),
        Err(error) if allow_missing && error.kind() == std::io::ErrorKind::NotFound => resolved,
        Err(_) => return None,
    };
    (!is_filesystem_root(&root)).then_some(root)
}

/// `KnownWorkspaces.contains` for a symlink-resolved path.
pub async fn contains(state: &SharedState, real_path: &str) -> bool {
    let within = |root: &Option<String>| {
        root.as_deref()
            .is_some_and(|r| is_within_root(real_path, r))
    };
    let managed_dirs = managed_worktrees_directories(state);
    if managed_dirs
        .iter()
        .map(|dir| resolve_root(dir, true))
        .any(|root| within(&root))
    {
        return true;
    }
    let projects = state
        .read(crate::orchestration::shell::read_project_shells)
        .await
        .unwrap_or_default();
    for project in &projects {
        if let Some(root) = project["workspaceRoot"].as_str()
            && within(&resolve_root(root, true))
        {
            return true;
        }
    }
    for project in &projects {
        for folder in project["trackedFolders"].as_array().into_iter().flatten() {
            if let Some(path) = folder["path"].as_str()
                && within(&resolve_root(path, true))
            {
                return true;
            }
        }
    }
    let threads = state
        .read(|connection| {
            let mut statement = connection.prepare(
                "SELECT DISTINCT json_extract(payload_json, '$.worktreePath'), project_id
                 FROM orchestration_v2_projection_threads
                 WHERE deleted_at IS NULL AND json_extract(payload_json, '$.worktreePath') IS NOT NULL",
            )?;
            let rows = statement.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })
        .await
        .unwrap_or_default();
    let mut listed: HashMap<String, Vec<String>> = Default::default();
    for (worktree_path, project_id) in threads {
        if !paths::is_absolute(&worktree_path) {
            continue;
        }
        let Some(real) = resolve_root(&worktree_path, false) else {
            continue;
        };
        if !is_within_root(real_path, &real) {
            continue;
        }
        let lexical = paths::resolve(&[&worktree_path]);
        if managed_dirs.iter().any(|dir| is_within_root(&lexical, dir)) {
            return true;
        }
        let Some(project) = projects.iter().find(|p| p["id"] == project_id.as_str()) else {
            continue;
        };
        if !listed.contains_key(&project_id) {
            let root = project["workspaceRoot"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let paths = crate::vcs::git::list_worktree_paths(&root)
                .await
                .unwrap_or_default()
                .into_iter()
                .filter_map(|p| resolve_root(&p, false))
                .collect();
            listed.insert(project_id.clone(), paths);
        }
        if listed[&project_id].contains(&real) {
            return true;
        }
    }
    false
}

/// `UnknownWorkspaceError` message.
pub fn unknown_message(cwd: &str) -> String {
    format!(
        "'{cwd}' is not a registered project, a tracked folder, a managed worktree, or a thread's worktree."
    )
}

/// `KnownWorkspaces.assertContains`: `Err(cause)` (the realpath failure, if any) when unknown.
pub async fn assert_contains(state: &SharedState, cwd: &str) -> Result<(), Option<Value>> {
    let resolved = paths::resolve(&[cwd]);
    let real = std::fs::canonicalize(&resolved)
        .map_err(|error| Some(super::wire::io_defect(&error, "realpath", &resolved)))?;
    if contains(state, &real.to_string_lossy()).await {
        Ok(())
    } else {
        Err(None)
    }
}

/// `normalizeProjectPathForComparison` for this host's paths.
pub(crate) fn comparable(path: &str) -> &str {
    let path = path.trim();
    match path.trim_end_matches('/') {
        "" => path,
        trimmed => trimmed,
    }
}

/// `isSameOrInsideProjectPath`.
pub fn is_same_or_inside_project(root: &str, target: &str) -> bool {
    let (root, target) = (comparable(root), comparable(target));
    target
        .strip_prefix(root)
        .is_some_and(|rest| rest.is_empty() || root.ends_with('/') || rest.starts_with('/'))
}

/// `worktreeThreadIds`: threads, archived ones included, on a worktree path or in a folder inside
/// it, as written or once links are resolved.
pub fn worktree_threads(
    connection: &rusqlite::Connection,
    worktree: &str,
) -> rusqlite::Result<Vec<String>> {
    let real = |path: &str| {
        std::fs::canonicalize(path).map_or_else(
            |_| path.to_owned(),
            |real| real.to_string_lossy().into_owned(),
        )
    };
    let mut statement = connection.prepare_cached(
        "SELECT thread_id, json_extract(payload_json, '$.worktreePath')
         FROM orchestration_v2_projection_threads
         WHERE deleted_at IS NULL AND json_extract(payload_json, '$.worktreePath') IS NOT NULL",
    )?;
    let bindings: Vec<(String, String)> = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let worktree_real = real(worktree);
    let mut resolved: HashMap<&str, String> = HashMap::new();
    Ok(bindings
        .iter()
        .filter(|(_, path)| {
            is_same_or_inside_project(worktree, path)
                || is_same_or_inside_project(
                    &worktree_real,
                    resolved.entry(path).or_insert_with(|| real(path)),
                )
        })
        .map(|(id, _)| id.clone())
        .collect())
}
