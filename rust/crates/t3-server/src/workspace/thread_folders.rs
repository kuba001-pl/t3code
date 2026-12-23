//! The tracked folders a thread's agent works in besides its own (`WorkspaceFolders.forThread`).

use rusqlite::OptionalExtension as _;
use serde_json::{Value, json};

use super::{paths, projects, task_folders};
use crate::orchestration::engine::Engine;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ThreadFolder {
    pub name: String,
    pub path: String,
    pub is_git_repository: bool,
    /// The folder `path` is a checkout of, when it is one.
    pub repository_path: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ThreadWorkspace {
    pub folders: Vec<ThreadFolder>,
    /// Those outside the thread's own folder, which an agent needs granted to reach. Both
    /// spellings: agents are told the stored path, sandboxes check the real one.
    pub extra_roots: Vec<String>,
}

fn exists(path: &str) -> bool {
    std::path::Path::new(path).exists()
}

fn real_path(path: &str) -> String {
    std::fs::canonicalize(path).map_or_else(
        |_| path.to_owned(),
        |real| real.to_string_lossy().into_owned(),
    )
}

fn granting(folders: Vec<ThreadFolder>, cwd: &str) -> ThreadWorkspace {
    let mut extra_roots: Vec<String> = Vec::new();
    for folder in &folders {
        let real = real_path(&folder.path);
        if !paths::is_within_root(&real, cwd) {
            for root in [folder.path.clone(), real] {
                if !extra_roots.contains(&root) {
                    extra_roots.push(root);
                }
            }
        }
    }
    ThreadWorkspace {
        folders,
        extra_roots,
    }
}

/// `checkedOutSince`: a tracked repository an agent checked out where the task folder would have
/// put it. Only those inside the thread's own folder count: they need no grant.
fn checked_out_since(
    cwd: &str,
    task: &task_folders::TaskFolder,
    recorded: &[ThreadFolder],
    project: &Value,
) -> Vec<ThreadFolder> {
    let is_recorded = |path: &str| {
        recorded
            .iter()
            .any(|one| one.path == path || one.repository_path.as_deref() == Some(path))
    };
    projects::project_folders(project)
        .into_iter()
        .filter_map(|folder| {
            let path = folder["path"].as_str()?;
            if is_recorded(path) || !paths::is_within_root(path, &task.anchor) {
                return None;
            }
            let checkout = paths::join(&[&task.root, &paths::relative(&task.anchor, path)]);
            if is_recorded(&checkout) || !exists(&paths::join(&[&checkout, ".git"])) {
                return None;
            }
            let real = real_path(&checkout);
            (real != cwd && paths::is_within_root(&real, cwd)).then(|| ThreadFolder {
                name: folder["name"].as_str().unwrap_or_default().to_owned(),
                path: checkout,
                is_git_repository: true,
                repository_path: Some(path.to_owned()),
            })
        })
        .collect()
}

/// `forTaskFolder`: the worktrees stand in for the tracked folders they were made from.
fn of_task_folder(
    worktree: &str,
    task: &task_folders::TaskFolder,
    project: Option<&Value>,
) -> ThreadWorkspace {
    let cwd = real_path(worktree);
    let mut folders: Vec<ThreadFolder> = task
        .repositories
        .iter()
        .map(|repository| {
            let text = |key: &str| repository[key].as_str().unwrap_or_default().to_owned();
            ThreadFolder {
                name: text("name"),
                path: text("worktreePath"),
                is_git_repository: true,
                repository_path: Some(text("repositoryPath")),
            }
        })
        .collect();
    if let Some(project) = project {
        let since = checked_out_since(&cwd, task, &folders, project);
        folders.extend(since);
    }
    granting(folders, &cwd)
}

fn of_project(project: &Value) -> ThreadWorkspace {
    let folders: Vec<ThreadFolder> = projects::project_folders(project)
        .into_iter()
        .filter_map(|folder| {
            let path = folder["path"].as_str()?;
            let is_git = exists(&paths::join(&[path, ".git"]));
            (is_git || exists(path)).then(|| ThreadFolder {
                name: folder["name"].as_str().unwrap_or_default().to_owned(),
                path: path.to_owned(),
                is_git_repository: is_git,
                repository_path: None,
            })
        })
        .collect();
    let root = project["workspaceRoot"].as_str().unwrap_or_default();
    granting(folders, &real_path(root))
}

async fn project(engine: &Engine, project_id: &str) -> rusqlite::Result<Option<Value>> {
    let id = project_id.to_owned();
    engine
        .read(move |connection| {
            connection
                .query_row(
                    "SELECT workspace_root, tracked_folders_json FROM projection_projects
                     WHERE project_id = ?1 AND deleted_at IS NULL",
                    [&id],
                    |row| {
                        let tracked: Option<String> = row.get(1)?;
                        let tracked = tracked.and_then(|text| serde_json::from_str(&text).ok());
                        Ok(json!({"workspaceRoot": row.get::<_, String>(0)?,
                            "trackedFolders": tracked.unwrap_or_else(|| json!([]))}))
                    },
                )
                .optional()
        })
        .await
}

/// A thread in a task folder reaches that folder's worktrees; one in a single worktree reaches
/// none, since the project's checkouts are shared. What cannot be read leaves the turn its own
/// folder, as a single-folder thread has.
pub(crate) async fn for_thread(
    engine: &Engine,
    project_id: &str,
    worktree: Option<&str>,
) -> ThreadWorkspace {
    let read = async {
        let task = match worktree {
            Some(worktree) => match task_folders::find(engine, worktree).await? {
                Some(task) => Some((worktree.to_owned(), task)),
                None => return Ok(ThreadWorkspace::default()),
            },
            None => None,
        };
        let owner = task
            .as_ref()
            .map_or(project_id, |(_, task)| &task.project_id);
        let project = project(engine, owner).await?;
        let resolved = tokio::task::spawn_blocking(move || match (task, project) {
            (Some((worktree, task)), project) => of_task_folder(&worktree, &task, project.as_ref()),
            (None, Some(project)) => of_project(&project),
            (None, None) => ThreadWorkspace::default(),
        });
        Ok::<_, rusqlite::Error>(resolved.await.unwrap_or_default())
    };
    read.await.unwrap_or_else(|error| {
        eprintln!("provider: could not resolve the thread's tracked folders: {error}");
        ThreadWorkspace::default()
    })
}
