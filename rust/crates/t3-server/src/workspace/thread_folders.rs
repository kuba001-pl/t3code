//! `WorkspaceFolders.forThread` and `.submodules`: the folders a thread reaches besides its own.
//! Its agent is told about and granted them, and each Git one gets checkpoints of its own.

use std::collections::HashSet;
use std::path::Path;

use serde_json::Value;

use super::{gitmodules, paths, projects, task_folders};
use crate::orchestration::engine::Engine;

/// Each one costs a status per turn.
const SUBMODULES_MAX: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadFolder {
    pub name: String,
    pub path: String,
    pub is_git_repository: bool,
    /// The folder `path` is a checkout of, when it is one.
    pub repository_path: Option<String>,
}

impl ThreadFolder {
    /// Names the same repository in every worktree.
    pub fn repository(&self) -> &str {
        self.repository_path.as_deref().unwrap_or(&self.path)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadWorkspace {
    pub folders: Vec<ThreadFolder>,
    /// Those outside the thread's own folder, which an agent needs granted to reach. Both
    /// spellings: agents are told the stored path, sandboxes check the real one.
    pub extra_roots: Vec<String>,
}

/// The folders a turn's agent works in. What cannot be read leaves the turn its own folder, as a
/// single-folder thread has.
pub(crate) async fn for_thread(
    engine: &Engine,
    project_id: &str,
    worktree_path: Option<&str>,
) -> ThreadWorkspace {
    let resolved = resolve(engine, project_id, worktree_path, |workspace, _| workspace);
    resolved.await.unwrap_or_else(|error| {
        eprintln!("provider: could not resolve the thread's tracked folders: {error}");
        ThreadWorkspace::default()
    })
}

/// The thread's repositories, submodules last; an error when they cannot be read.
pub async fn repositories(
    engine: &Engine,
    project_id: &str,
    worktree_path: Option<&str>,
) -> Result<Vec<ThreadFolder>, String> {
    let worktree = worktree_path.map(str::to_owned);
    resolve(
        engine,
        project_id,
        worktree_path,
        move |workspace, project| {
            let mut folders = workspace.folders;
            folders.retain(|folder| folder.is_git_repository);
            let submodules = submodules(worktree.as_deref(), project, &folders);
            folders.extend(submodules);
            folders
        },
    )
    .await
}

/// A thread in a task folder reaches that folder's worktrees, one in a single worktree none, since
/// the project's checkouts are shared. `then` gets the result, and the thread's project, on the
/// blocking pool.
async fn resolve<T: Send + 'static>(
    engine: &Engine,
    project_id: &str,
    worktree_path: Option<&str>,
    then: impl FnOnce(ThreadWorkspace, Option<&Value>) -> T + Send + 'static,
) -> Result<T, String> {
    let task_folder = match worktree_path {
        Some(path) => task_folders::find(engine, path)
            .await
            .map_err(|_| "Could not read task folders.".to_owned())?,
        None => None,
    };
    let project = task_folders::read_project(engine, project_id).await;
    let laid_out_for = match &task_folder {
        Some(folder) if folder.project_id != project_id => {
            task_folders::read_project(engine, &folder.project_id).await
        }
        Some(_) => project.clone(),
        None => None,
    };
    if worktree_path.is_none() && project.is_none() {
        return Err(format!("Project {project_id} was not found."));
    }
    let worktree = worktree_path.map(str::to_owned);
    tokio::task::spawn_blocking(move || {
        let workspace = match (&worktree, &task_folder) {
            (Some(worktree), Some(folder)) => {
                let cwd = task_folders::real(worktree);
                let folders = in_task_folder(&cwd, folder, laid_out_for.as_ref());
                granting(folders, &cwd)
            }
            (Some(_), None) => ThreadWorkspace::default(),
            (None, _) => project.as_ref().map(of_project).unwrap_or_default(),
        };
        then(workspace, project.as_ref())
    })
    .await
    .map_err(|error| error.to_string())
}

fn text(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_default().to_owned()
}

fn granting(folders: Vec<ThreadFolder>, cwd: &str) -> ThreadWorkspace {
    let mut extra_roots: Vec<String> = Vec::new();
    for folder in &folders {
        let real = task_folders::real(&folder.path);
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

fn of_project(project: &Value) -> ThreadWorkspace {
    let folders = projects::project_folders(project)
        .iter()
        .filter_map(|folder| {
            let path = text(folder, "path");
            let state = projects::classify(&path);
            (state != "missing").then(|| ThreadFolder {
                name: text(folder, "name"),
                path,
                is_git_repository: state == "git",
                repository_path: None,
            })
        })
        .collect();
    granting(
        folders,
        &task_folders::real(&text(project, "workspaceRoot")),
    )
}

fn has_checkout(folder: &str) -> bool {
    Path::new(folder).join(".git").exists()
}

/// The recorded worktrees, then the tracked repositories an agent checked out later where the
/// folder would have put them, inside the thread's own folder.
fn in_task_folder(
    cwd: &str,
    folder: &task_folders::TaskFolder,
    project: Option<&Value>,
) -> Vec<ThreadFolder> {
    let mut folders: Vec<ThreadFolder> = folder
        .repositories
        .iter()
        .map(|repository| ThreadFolder {
            name: text(repository, "name"),
            path: text(repository, "worktreePath"),
            is_git_repository: true,
            repository_path: Some(text(repository, "repositoryPath")),
        })
        .collect();
    let recorded: HashSet<String> = folders
        .iter()
        .flat_map(|folder| [folder.path.clone(), folder.repository().to_owned()])
        .collect();
    for tracked in project.map(projects::project_folders).unwrap_or_default() {
        let repository = text(&tracked, "path");
        if recorded.contains(&repository) || !paths::is_within_root(&repository, &folder.anchor) {
            continue;
        }
        let checkout = paths::join(&[&folder.root, &paths::relative(&folder.anchor, &repository)]);
        if recorded.contains(&checkout) || !has_checkout(&checkout) {
            continue;
        }
        let real = task_folders::real(&checkout);
        if real != cwd && paths::is_within_root(&real, cwd) {
            folders.push(ThreadFolder {
                name: text(&tracked, "name"),
                path: checkout,
                is_git_repository: true,
                repository_path: Some(repository),
            });
        }
    }
    folders
}

/// Submodules checked out inside the thread's folder or the repositories it reaches.
fn submodules(
    worktree: Option<&str>,
    project: Option<&Value>,
    folders: &[ThreadFolder],
) -> Vec<ThreadFolder> {
    // A worktree can outlive its project; its submodules are then named by where they are.
    let project_root = project.map(|project| paths::resolve(&[&text(project, "workspaceRoot")]));
    let own = worktree.map(|worktree| paths::resolve(&[worktree]));
    let Some(root) = own.or_else(|| project_root.clone()) else {
        return Vec::new();
    };
    let identity = project_root.unwrap_or_else(|| root.clone());
    let roots: Vec<(String, String)> = std::iter::once((root, identity))
        .chain(
            folders
                .iter()
                .filter(|folder| folder.is_git_repository)
                .map(|folder| (folder.path.clone(), folder.repository().to_owned())),
        )
        .collect();
    let mut walk = Walk {
        left: SUBMODULES_MAX,
        visited: roots
            .iter()
            .map(|(path, _)| task_folders::real(path))
            .collect(),
        found: Vec::new(),
    };
    for (path, identity) in &roots {
        walk.below(path, identity);
    }
    let mut found = walk.found;
    found.retain(|folder| !roots.iter().any(|(path, _)| *path == folder.path));
    found
}

/// A `.gitmodules` file is untrusted: one that repeats a path or links back to its parent would
/// otherwise be walked without end.
struct Walk {
    left: usize,
    visited: HashSet<String>,
    found: Vec<ThreadFolder>,
}

impl Walk {
    fn below(&mut self, root: &str, identity: &str) {
        let declared =
            std::fs::read_to_string(Path::new(root).join(".gitmodules")).unwrap_or_default();
        let mut seen = HashSet::new();
        for relative in gitmodules::paths(&declared) {
            if !seen.insert(relative.clone()) {
                continue;
            }
            let folder = paths::resolve(&[root, &relative]);
            if folder == root || !paths::is_within_root(&folder, root) {
                continue;
            }
            // One that was never initialized is an empty folder.
            if self.left == 0 || !has_checkout(&folder) {
                continue;
            }
            let real = task_folders::real(&folder);
            // A committed symlink on the way must not lead the thread out of its repository.
            if !paths::is_within_root(&real, &task_folders::real(root))
                || !self.visited.insert(real)
            {
                continue;
            }
            self.left -= 1;
            let repository = paths::resolve(&[identity, &relative]);
            self.found.push(ThreadFolder {
                name: paths::basename(&folder),
                path: folder.clone(),
                is_git_repository: true,
                repository_path: Some(repository.clone()),
            });
            self.below(&folder, &repository);
        }
    }
}

/// `nestedScopePaths`: per folder (named by its scope), the others inside it, relative to it, since
/// a clone inside another checkout has checkpoints of its own. A submodule stays: its gitlink is the
/// commit its repository pins.
pub fn nested(scopes: &[(String, String)]) -> std::collections::HashMap<String, Vec<String>> {
    let resolved: Vec<(&String, String)> = scopes
        .iter()
        .map(|(id, cwd)| {
            let real = std::fs::canonicalize(cwd).map_or_else(
                |_| paths::resolve(&[cwd]),
                |real| real.to_string_lossy().into_owned(),
            );
            (id, real)
        })
        .collect();
    let mut nested = std::collections::HashMap::new();
    for (id, outer) in &resolved {
        let mut inside: Vec<String> = Vec::new();
        for (_, inner) in &resolved {
            if inner != outer && paths::is_within_root(inner, outer) {
                let relative = paths::relative(outer, inner);
                if !inside.contains(&relative) {
                    inside.push(relative);
                }
            }
        }
        if inside.is_empty() {
            continue;
        }
        let declared =
            std::fs::read_to_string(Path::new(outer).join(".gitmodules")).unwrap_or_default();
        let submodules = gitmodules::paths(&declared);
        inside.retain(|relative| !submodules.contains(relative));
        if !inside.is_empty() {
            nested.insert((*id).clone(), inside);
        }
    }
    nested
}
